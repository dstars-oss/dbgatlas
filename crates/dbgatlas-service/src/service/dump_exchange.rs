//! One outstanding delivery per node. HTTP retries carry the same execution id.
use super::*;
use crate::dump_protocol::{Delivery, Outcome, Poll, Request};
use std::{collections::VecDeque, sync::mpsc};
use uuid::Uuid;

struct Pending {
    request: Request,
    result: mpsc::Sender<Outcome>,
    delivered: bool,
    workspace: Workspace,
}
struct Node {
    instance: Uuid,
    seen: Instant,
    pending: VecDeque<Pending>,
}
pub(super) struct Exchange {
    controller: Uuid,
    nodes: Mutex<HashMap<String, Node>>,
}
impl Default for Exchange {
    fn default() -> Self {
        Self {
            controller: Uuid::new_v4(),
            nodes: Default::default(),
        }
    }
}
impl Exchange {
    pub(super) fn active(&self, id: &str) -> Option<Uuid> {
        self.nodes
            .lock()
            .unwrap()
            .get(id)
            .filter(|n| n.seen.elapsed() < Duration::from_secs(30))
            .map(|n| n.instance)
    }
    pub(super) fn retire(&self, id: &str) {
        if let Some(node) = self.nodes.lock().unwrap().remove(id) {
            for job in node.pending {
                let _ = job.result.send(if job.delivered {
                    Outcome::Unknown {
                        message: "node registration revoked after delivery".into(),
                    }
                } else {
                    Outcome::Failed {
                        message: "node registration revoked before delivery".into(),
                    }
                });
            }
        }
    }
    pub(super) fn instance(&self, id: &str) -> Option<Uuid> {
        self.nodes.lock().unwrap().get(id).map(|n| n.instance)
    }
    pub(super) fn poll(&self, p: Poll) -> Result<Delivery, ServiceError> {
        let mut nodes = self.nodes.lock().unwrap();
        let node = nodes
            .entry(p.identity.environment_id)
            .or_insert_with(|| Node {
                instance: p.instance,
                seen: Instant::now(),
                pending: VecDeque::new(),
            });
        if node.instance != p.instance {
            for old in node.pending.drain(..) {
                let outcome = if old.delivered {
                    Outcome::Unknown {
                        message: "node restarted after delivery".into(),
                    }
                } else {
                    Outcome::Failed {
                        message: "node restarted before delivery".into(),
                    }
                };
                let _ = old.result.send(outcome);
            }
            node.instance = p.instance;
        }
        node.seen = Instant::now();
        let mut reply = Delivery {
            controller: self.controller,
            acknowledged: None,
            request: None,
        };
        if p.controller != Some(self.controller) {
            return Ok(reply);
        }
        if let Some(receipt) = p.receipt {
            if node.pending.front().is_some_and(|j| {
                j.delivered
                    && j.request.execution_id == receipt.execution_id
                    && j.request.session_id == receipt.session_id
            }) {
                // Publish the receipt durably before acknowledging it or releasing the waiter.
                // A lost reply or a failed disk write is retried without executing again.
                let job = node.pending.front().unwrap();
                super::dump_receipt::archive(&job.workspace, &receipt)?;
                let job = node.pending.pop_front().unwrap();
                let _ = job.result.send(receipt.outcome);
            }
            reply.acknowledged = Some(receipt.execution_id);
        }
        if let Some(job) = node.pending.front_mut() {
            job.delivered = true;
            reply.request = Some(job.request.clone())
        }
        Ok(reply)
    }
    pub(super) fn submit(
        &self,
        id: &str,
        instance: Uuid,
        request: Request,
        workspace: Workspace,
    ) -> Outcome {
        let (tx, rx) = mpsc::channel();
        let execution_id = request.execution_id.clone();
        {
            let mut nodes = self.nodes.lock().unwrap();
            let Some(node) = nodes.get_mut(id).filter(|n| n.instance == instance) else {
                return Outcome::Failed {
                    message: "node instance changed; reopen the dump".into(),
                };
            };
            node.pending.push_back(Pending {
                request,
                result: tx,
                delivered: false,
                workspace,
            });
        }
        match rx.recv_timeout(crate::dump_protocol::RECONCILE_WINDOW) {
            Ok(outcome) => outcome,
            Err(_) => {
                let mut nodes = self.nodes.lock().unwrap();
                if let Some(node) = nodes.get_mut(id) {
                    if let Some(pos) = node
                        .pending
                        .iter()
                        .position(|j| j.request.execution_id == execution_id)
                    {
                        let job = node.pending.remove(pos).unwrap();
                        return if job.delivered {
                            Outcome::Unknown {
                                message: "receipt reconciliation window expired after delivery"
                                    .into(),
                            }
                        } else {
                            Outcome::Failed {
                                message: "node unavailable before delivery".into(),
                            }
                        };
                    }
                }
                drop(nodes);
                rx.try_recv().unwrap_or_else(|_| Outcome::Unknown {
                    message: "node exchange ended after delivery".into(),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dump_protocol::{Action, Receipt, View};
    use crate::node_client::NodeIdentity;
    fn poll(controller: Uuid, instance: Uuid, receipt: Option<Receipt>) -> Poll {
        Poll {
            controller: Some(controller),
            instance,
            identity: NodeIdentity {
                environment_id: "test-node".into(),
                computer: "host".into(),
                key: "".into(),
                ticket: "".into(),
                version: "test".into(),
            },
            receipt,
        }
    }
    #[test]
    fn dump_receipt_retries_until_durable_and_survives_lost_ack() {
        let root = tempfile::tempdir().unwrap();
        let workspace = HistoryStore::new(root.path().join("history.sqlite3"))
            .init_workspace(root.path().join("case"), Default::default())
            .unwrap();
        let exchange = Exchange::default();
        let instance = Uuid::new_v4();
        let request = Request {
            session_id: next_session_ref(),
            execution_id: next_operation_ref(),
            action: Action::Inspect {
                view: View::Modules,
            },
        };
        let id = request.execution_id.clone();
        let sid = request.session_id.clone();
        let dir = workspace
            .ensure_session_artifact_dir(&sid.id)
            .unwrap()
            .join("node-receipts");
        let p = |receipt| poll(exchange.controller, instance, receipt);
        exchange.poll(p(None)).unwrap();
        std::thread::scope(|scope| {
            let pending =
                scope.spawn(|| exchange.submit("test-node", instance, request, workspace));
            let deadline = Instant::now() + Duration::from_secs(5);
            while exchange.poll(p(None)).unwrap().request.is_none() {
                assert!(Instant::now() < deadline);
                std::thread::yield_now()
            }
            assert_eq!(
                exchange
                    .poll(p(None))
                    .unwrap()
                    .request
                    .unwrap()
                    .execution_id,
                id
            );
            let receipt = Receipt {
                execution_id: id.clone(),
                session_id: sid.clone(),
                outcome: Outcome::Output {
                    text: "one".into(),
                    sha256: format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(b"one")),
                },
            };
            fs::write(&dir, b"simulate unavailable receipt directory").unwrap();
            assert!(exchange.poll(p(Some(receipt.clone()))).is_err());
            assert!(!pending.is_finished());
            fs::remove_file(&dir).unwrap();
            assert_eq!(
                exchange
                    .poll(p(Some(receipt.clone())))
                    .unwrap()
                    .acknowledged
                    .as_ref(),
                Some(&id)
            );
            let retry = exchange.poll(p(Some(receipt))).unwrap();
            assert!(retry.request.is_none());
            assert_eq!(retry.acknowledged, Some(id.clone()));
            assert!(matches!(pending.join().unwrap(),Outcome::Output{text,..} if text=="one"));
            assert!(dir.join(format!("{}.json", id.id)).is_file());
        });
    }
    #[test]
    fn dump_node_restart_settles_delivered_and_queued_jobs_separately() {
        let root = tempfile::tempdir().unwrap();
        let workspace = HistoryStore::new(root.path().join("history.sqlite3"))
            .init_workspace(root.path().join("case"), Default::default())
            .unwrap();
        let exchange = Exchange::default();
        let instance = Uuid::new_v4();
        exchange
            .poll(poll(exchange.controller, instance, None))
            .unwrap();
        let (a, ar) = mpsc::channel();
        let (b, br) = mpsc::channel();
        for (tx, delivered) in [(a, true), (b, false)] {
            let request = Request {
                session_id: next_session_ref(),
                execution_id: next_operation_ref(),
                action: Action::Close,
            };
            exchange
                .nodes
                .lock()
                .unwrap()
                .get_mut("test-node")
                .unwrap()
                .pending
                .push_back(Pending {
                    request,
                    result: tx,
                    delivered,
                    workspace: workspace.clone(),
                });
        }
        assert!(
            exchange
                .poll(poll(exchange.controller, Uuid::new_v4(), None))
                .unwrap()
                .request
                .is_none()
        );
        assert!(matches!(ar.recv().unwrap(), Outcome::Unknown { .. }));
        assert!(matches!(br.recv().unwrap(), Outcome::Failed { .. }));
    }
}
