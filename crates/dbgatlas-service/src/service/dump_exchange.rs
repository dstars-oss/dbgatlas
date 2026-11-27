//! Node work delivery and durable result acknowledgement, keyed by execution ID.
use super::*;
use crate::dump_protocol::{Action, Delivery, Observation, Outcome, Poll, Request};
use std::{collections::VecDeque, sync::mpsc};
use uuid::Uuid;

struct Pending {
    request: Request,
    result: mpsc::Sender<Outcome>,
    delivered: bool,
    accepted: bool,
    last_active: Instant,
    archive_blocked: bool,
    workspace: Workspace,
}
struct Node {
    instance: Uuid,
    seen: Instant,
    native: bool,
    ready: bool,
    observations: Vec<Observation>,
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
    pub(super) fn active(&self, id: &str) -> Option<(Uuid, bool)> {
        self.nodes
            .lock()
            .unwrap()
            .get(id)
            .filter(|n| n.ready && n.seen.elapsed() < Duration::from_secs(30))
            .map(|n| (n.instance, n.native))
    }
    pub(super) fn observation(
        &self,
        id: &str,
        instance: Uuid,
        sid: &SessionRef,
    ) -> Option<Observation> {
        self.nodes
            .lock()
            .unwrap()
            .get(id)
            .filter(|node| node.instance == instance && node.native)?
            .observations
            .iter()
            .find(|item| item.session_id == *sid)
            .cloned()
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
                native: p.native,
                ready: false,
                observations: Vec::new(),
                pending: VecDeque::new(),
            });
        if node.instance != p.instance || node.native != p.native {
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
            node.native = p.native;
            node.observations.clear();
        }
        node.seen = Instant::now();
        let mut reply = Delivery {
            controller: self.controller,
            acknowledged: None,
            request: None,
            deferred_receipt: None,
        };
        if p.controller != Some(self.controller) {
            node.ready = false;
            return Ok(reply);
        }
        node.ready = true;
        if node.native {
            node.observations = p.observations;
            for job in &mut node.pending {
                if job.delivered && p.accepted.contains(&job.request.execution_id) {
                    job.accepted = true;
                    if !job.archive_blocked {
                        job.last_active = node.seen;
                    }
                }
            }
        }
        if let Some(receipt) = p.receipt {
            if let Some(index) = node.pending.iter().position(|j| {
                j.delivered
                    && j.request.execution_id == receipt.execution_id
                    && j.request.session_id == receipt.session_id
            }) {
                // Publish the receipt durably before acknowledging it or releasing the waiter.
                // A lost reply or a failed disk write is retried without executing again.
                let job = &mut node.pending[index];
                let open = matches!(
                    job.request.action,
                    Action::Open { .. } | Action::NativeOpen { .. }
                );
                match super::dump_receipt::archive(&job.workspace, &receipt, open) {
                    Ok(()) => {
                        let job = node.pending.remove(index).unwrap();
                        let _ = job.result.send(receipt.outcome);
                    }
                    Err(_) if node.native => {
                        job.archive_blocked = true;
                        reply.deferred_receipt = Some(receipt.execution_id.clone());
                    }
                    Err(error) => return Err(error),
                }
            }
            if reply.deferred_receipt.is_none() {
                reply.acknowledged = Some(receipt.execution_id);
            }
        }
        if let Some(job) = node.pending.iter_mut().find(|j| !j.accepted) {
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
            let Some(node) = nodes
                .get_mut(id)
                .filter(|n| n.instance == instance && n.native == request.action.is_native())
            else {
                return Outcome::Failed {
                    message: "node instance or debug capability changed; reopen the session".into(),
                };
            };
            node.pending.push_back(Pending {
                request,
                result: tx,
                delivered: false,
                accepted: false,
                last_active: Instant::now(),
                archive_blocked: false,
                workspace,
            });
        }
        let window = crate::dump_protocol::RECONCILE_WINDOW;
        let mut wait = window;
        loop {
            match rx.recv_timeout(wait) {
                Ok(outcome) => return outcome,
                Err(_) => {
                    let mut nodes = self.nodes.lock().unwrap();
                    if let Some(node) = nodes.get_mut(id) {
                        if let Some(pos) = node
                            .pending
                            .iter()
                            .position(|j| j.request.execution_id == execution_id)
                        {
                            if let Some(remaining) = window
                                .checked_sub(node.pending[pos].last_active.elapsed())
                                .filter(|time| !time.is_zero())
                            {
                                wait = remaining;
                                continue;
                            }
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
                    return rx.try_recv().unwrap_or_else(|_| Outcome::Unknown {
                        message: "node exchange ended after delivery".into(),
                    });
                }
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
            native: false,
            accepted: vec![],
            observations: vec![],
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
                    accepted: false,
                    last_active: Instant::now(),
                    archive_blocked: false,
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

    #[test]
    fn native_receipt_failure_does_not_block_other_deliveries() {
        let root = tempfile::tempdir().unwrap();
        let workspace = HistoryStore::new(root.path().join("history.sqlite3"))
            .init_workspace(root.path().join("case"), Default::default())
            .unwrap();
        let exchange = Exchange::default();
        let instance = Uuid::new_v4();
        let poll_native = |receipt, accepted| {
            let mut poll = poll(exchange.controller, instance, receipt);
            poll.native = true;
            poll.accepted = accepted;
            poll
        };
        exchange.poll(poll_native(None, vec![])).unwrap();
        let sid = next_session_ref();
        let id = next_operation_ref();
        let control = next_operation_ref();
        let mut receivers = Vec::new();
        for (execution_id, action) in [
            (
                id.clone(),
                Action::NativeCommand {
                    command: "k".into(),
                },
            ),
            (
                control.clone(),
                Action::NativeCancel {
                    operation_id: id.clone(),
                },
            ),
        ] {
            let (result, rx) = mpsc::channel();
            receivers.push(rx);
            exchange
                .nodes
                .lock()
                .unwrap()
                .get_mut("test-node")
                .unwrap()
                .pending
                .push_back(Pending {
                    request: Request {
                        session_id: sid.clone(),
                        execution_id,
                        action,
                    },
                    result,
                    delivered: false,
                    accepted: false,
                    last_active: Instant::now(),
                    archive_blocked: false,
                    workspace: workspace.clone(),
                });
        }
        let dir = workspace
            .ensure_session_artifact_dir(&sid.id)
            .unwrap()
            .join("node-receipts");
        fs::write(&dir, b"unavailable").unwrap();
        let first = exchange.poll(poll_native(None, vec![])).unwrap();
        assert_eq!(first.request.unwrap().execution_id, id);
        let receipt = Receipt {
            execution_id: id.clone(),
            session_id: sid,
            outcome: Outcome::Failed {
                message: "test receipt".into(),
            },
        };
        let second = exchange
            .poll(poll_native(Some(receipt.clone()), vec![id.clone()]))
            .unwrap();
        assert_eq!(second.deferred_receipt, Some(id.clone()));
        assert!(second.acknowledged.is_none());
        assert_eq!(second.request.unwrap().execution_id, control);
        assert!(receivers[0].try_recv().is_err());
        fs::remove_file(dir).unwrap();
        let third = exchange
            .poll(poll_native(Some(receipt), vec![id.clone(), control]))
            .unwrap();
        assert_eq!(third.acknowledged, Some(id));
        assert!(third.request.is_none());
        assert!(matches!(
            receivers[0].try_recv().unwrap(),
            Outcome::Failed { .. }
        ));
    }
}
