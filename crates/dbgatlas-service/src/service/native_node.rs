//! Run node requests through the same execution coordinator used by the local service.
use super::*;
use crate::dump_protocol::{
    Action, MAX_OUTPUT, MAX_SESSIONS, NativeOutcome, NativeOutput, Observation, Outcome, Poll,
    Receipt, Request,
};
use dbgatlas_model::Session;
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};

pub(crate) const ENABLED_FILE: &str = "native-debug.enabled";

pub(crate) struct NativeNode {
    host: ServiceHost,
    workspace: Workspace,
    scratch: Arc<tempfile::TempDir>,
    inputs: PathBuf,
    sessions: HashSet<SessionRef>,
    pending: HashMap<OperationRef, SessionRef>,
    receipts: VecDeque<Receipt>,
}

impl NativeNode {
    pub(crate) fn new(dir: &Path) -> Result<Self, ServiceError> {
        let scratch = Arc::new(
            tempfile::Builder::new()
                .prefix("dbgatlas-node-")
                .tempdir()?,
        );
        let mut host = ServiceHost::with_process_worker_exe(dir.join("dbgatlas-worker.exe"))?;
        if dir.join("dbgeng/dbgeng.dll").is_file() {
            host.capabilities.dbgeng_dirs.insert(0, dir.join("dbgeng"));
        }
        host.history = HistoryStore::new(scratch.path().join("history.sqlite3"));
        host.node_scratch = Some(scratch.clone());
        let workspace = host.ensure_project_workspace(scratch.path())?;
        Ok(Self {
            host,
            workspace,
            scratch,
            inputs: dir.join("inputs"),
            sessions: Default::default(),
            pending: Default::default(),
            receipts: Default::default(),
        })
    }

    pub(crate) fn start(&mut self, request: Request) {
        if self.pending.contains_key(&request.execution_id)
            || self
                .receipts
                .iter()
                .any(|r| r.execution_id == request.execution_id)
        {
            return;
        }
        let result = self.submit(&request);
        let sid = request.session_id;
        let id = request.execution_id;
        if let Err(error) = result {
            self.receipts.push_back(Receipt {
                session_id: sid,
                execution_id: id,
                outcome: Outcome::Failed {
                    message: bounded_message(error.to_string()),
                },
            });
        } else {
            self.sessions.insert(sid.clone());
            self.pending.insert(id, sid);
        }
    }

    fn submit(&self, request: &Request) -> Result<(), ServiceError> {
        if !request.valid() {
            return Err(ServiceError::Rpc("invalid node debug request".into()));
        }
        let sid = &request.session_id;
        let mut params = json!({"session_id":sid,"wait_ms":0});
        let method = match &request.action {
            Action::NativeOpen {
                target,
                startup_timeout_ms,
            } => {
                if self.sessions.contains(sid) || self.sessions.len() >= MAX_SESSIONS {
                    return Err(ServiceError::Rpc(
                        "node debug session limit or duplicate session".into(),
                    ));
                }
                let target = match target {
                    DebugTarget::File { path } => DebugTarget::File {
                        path: crate::dump_node::dump_path(&self.inputs, path.to_str().unwrap())?,
                    },
                    target => target.clone(),
                };
                params["project_root"] = json!(self.scratch.path());
                params["target"] = json!(target);
                params["startup_timeout_ms"] = json!(startup_timeout_ms.unwrap_or(10_000));
                "session.open"
            }
            Action::NativeCommand { command } => {
                params["command"] = json!(command);
                "session.exec"
            }
            Action::NativeInterrupt { expected_epoch } => {
                params["expected_epoch"] = json!(expected_epoch);
                "session.interrupt"
            }
            Action::NativeCancel { operation_id } => {
                params["execution_id"] = json!(operation_id);
                "execution.cancel"
            }
            Action::NativeClose => "session.close",
            Action::NativeKill => "session.kill",
            _ => return Err(ServiceError::Rpc("invalid native action".into())),
        };
        let scope = execution::Scope {
            session_id: sid.clone(),
            operation_id: request.execution_id.clone(),
        };
        // An observation failure after the coordinator accepted the request cannot
        // turn a scheduled operation into a rejection.
        let result = self
            .host
            .submit_execution_scoped(method, Some(params), false, Some(scope));
        if self.host.execution_job(&request.execution_id).is_ok() {
            return Ok(());
        }
        result.and(Err(ServiceError::Worker(
            "node execution was not registered".into(),
        )))
    }

    pub(crate) fn acknowledge(&mut self, id: &OperationRef) {
        if self.receipts.front().is_some_and(|r| r.execution_id == *id) {
            self.receipts.pop_front();
        }
    }

    pub(crate) fn defer_receipt(&mut self, id: &OperationRef) {
        if self.receipts.front().is_some_and(|r| r.execution_id == *id) {
            self.receipts.rotate_left(1);
        }
    }

    pub(crate) fn prepare_poll(&mut self, poll: &mut Poll) {
        let finished: Vec<_> = self
            .pending
            .keys()
            .filter_map(|id| {
                let job = self.host.execution_job(id).ok()?;
                let state = job.state.lock().unwrap();
                state.finished.then(|| (id.clone(), state.result.clone()))
            })
            .collect();
        let mut observations: HashMap<_, _> = self
            .sessions
            .iter()
            .filter_map(|sid| {
                let observation = self.observe(sid)?;
                Some((sid.clone(), observation))
            })
            .collect();
        for (id, control) in finished {
            let sid = self.pending.remove(&id).unwrap();
            let result = self.finished(&id, observations.get(&sid).cloned(), control);
            self.receipts.push_back(Receipt {
                session_id: sid,
                execution_id: id,
                outcome: Outcome::Native {
                    result: Box::new(result),
                },
            });
        }
        self.sessions.retain(|sid| {
            !observations
                .get(sid)
                .is_some_and(|o| o.lifecycle.is_terminal() && o.cleanup.complete)
                || self.pending.values().any(|pending| pending == sid)
        });
        poll.observations = observations
            .drain()
            .map(|(_, observation)| observation)
            .collect();
        poll.accepted = self
            .pending
            .keys()
            .cloned()
            .chain(self.receipts.iter().map(|r| r.execution_id.clone()))
            .collect();
        if poll.receipt.is_none() {
            poll.receipt = self.receipts.front().cloned();
        }
    }

    fn observe(&self, sid: &SessionRef) -> Option<Observation> {
        let value = self
            .host
            .session_get(Some(json!({"session_id":sid})))
            .ok()?;
        let session: Session = serde_json::from_value(value).ok()?;
        let mut context = json!({});
        for field in [
            "engine",
            "last_event",
            "input_required",
            "target_control",
            "output",
            "thread_id",
            "frame_index",
        ] {
            let value = &session.context[field];
            if !value.is_null() && value.to_string().len() <= 1024 {
                context[field] = value.clone();
            }
        }
        let process_confirmed = session.target.process.as_ref().is_some_and(|process| {
            process
                .history_identity()
                .is_some_and(|identity| session.target.history_identity.as_ref() == Some(&identity))
        });
        Some(Observation {
            file_sha256: session.target.history_file_sha256().map(str::to_owned),
            process_confirmed,
            session_id: session.session_id,
            lifecycle: session.lifecycle,
            worker: session.worker,
            target_process: session.target.process,
            target_state: session.target_state,
            cleanup: session.cleanup,
            context,
        })
    }

    fn finished(
        &self,
        id: &OperationRef,
        observation: Option<Observation>,
        result: Option<Value>,
    ) -> NativeOutcome {
        let record = self
            .host
            .lock_state()
            .ok()
            .and_then(|state| state.operations.get(id.id.as_str()).cloned());
        let mut output_error = None;
        let mut output = None;
        let mut status = OperationStatus::Unknown;
        let mut summary = "node execution record unavailable".into();
        if let Some(record) = record {
            status = record.status;
            summary = bounded_message(record.summary);
            output_error = record.details.output_error.map(bounded_message);
            if let Some(reference) = record.raw_output {
                match self.read_output(&reference) {
                    Ok(raw) => output = Some(raw),
                    Err(error) => output_error = Some(bounded_message(error.to_string())),
                }
            }
        }
        let control = result
            .filter(|r| r.get("accepted").is_some() || r.get("cancellation_requested").is_some())
            .map(|result| {
                let mut control = json!({});
                for field in [
                    "accepted",
                    "code",
                    "epoch",
                    "native_hresult",
                    "cancellation_requested",
                ] {
                    if let Some(value) = result.get(field) {
                        control[field] = value.clone();
                    }
                }
                control
            });
        NativeOutcome {
            status,
            summary,
            output,
            output_error,
            control,
            observation,
        }
    }

    fn read_output(&self, reference: &ArtifactRef) -> Result<NativeOutput, ServiceError> {
        let meta = self
            .workspace
            .get_artifact(reference)?
            .ok_or_else(|| ServiceError::Worker("node output artifact unavailable".into()))?;
        let mut bytes = Vec::new();
        self.workspace
            .open_artifact_read(&meta.relative_path)?
            .take(MAX_OUTPUT as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_OUTPUT || meta.byte_len.is_some_and(|len| len != bytes.len() as u64) {
            return Err(ServiceError::Worker(
                "node output length mismatch or transfer limit exceeded".into(),
            ));
        }
        let sha256 = format!("{:x}", Sha256::digest(&bytes));
        let text = String::from_utf8(bytes).map_err(|e| ServiceError::Worker(e.to_string()))?;
        Ok(NativeOutput { text, sha256 })
    }

    pub(crate) fn shutdown(self) {
        let host = self.host;
        for id in self.pending.keys() {
            if let Ok(job) = host.execution_job(id) {
                if job.action == "session.open" {
                    let state = job.state.lock().unwrap();
                    drop(job.changed.wait_while(state, |s| !s.finished));
                }
            }
        }
        host.shutdown_workers_gracefully(Duration::from_secs(2));
    }
}

fn bounded_message(message: String) -> String {
    message.chars().take(512).collect()
}
