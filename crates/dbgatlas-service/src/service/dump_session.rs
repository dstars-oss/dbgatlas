use super::*;
use crate::dump_protocol::{self, Action, Outcome, Request, View};
use dbgatlas_model::{
    ConnectionState, ExecutionContext, ProcessOwnership, Session, SessionLifecycle, WorkerBinding,
};
use sha2::{Digest, Sha256};

pub(super) fn action(method: &str, p: &Value) -> Result<Action, ServiceError> {
    let invalid = |msg: &str| ServiceError::Rpc(msg.into());
    Ok(match method {
        "debug.session.create" => {
            let target = &p["target"];
            if target["kind"] != "file"
                || target.get("artifact_ref").is_some()
                || p.get("input_artifact_ref").is_some()
                || !(p["worker_identity"].is_null() || p["worker_identity"] == "default")
                || !p["startup_timeout_ms"].is_null()
            {
                return Err(invalid(
                    "remote dump sessions require a node-provisioned file and the node worker identity",
                ));
            }
            let file = target["path"]
                .as_str()
                .filter(|s| dump_protocol::valid_file(s))
                .ok_or_else(|| invalid("expected a .dmp filename in the node inputs directory"))?;
            Action::Open { file: file.into() }
        }
        "debug.eval" => Action::Inspect {
            view: p["command"]
                .as_str()
                .and_then(View::parse)
                .ok_or_else(|| invalid("supported node dump diagnostics: r, r rip, k, lm, ~"))?,
        },
        "debug.stack" => Action::Inspect { view: View::Stack },
        "debug.threads" => Action::Inspect {
            view: View::Threads,
        },
        "debug.modules" => Action::Inspect {
            view: View::Modules,
        },
        "debug.session.close" => Action::Close,
        _ => return Err(invalid("action is unavailable for remote dump sessions")),
    })
}
impl ServiceHost {
    pub(super) fn dump_binding_retired(&self, session: &Session) -> Result<bool, ServiceError> {
        if session.service_instance != self.service_instance {
            return Ok(true);
        }
        let env = &session.backend_environment.id;
        if let Some(instance) = self.node_gateway.dumps.instance(env) {
            return Ok(json!(instance) != session.context["node_instance"]);
        }
        Ok(!self
            .history
            .remote_environments()?
            .iter()
            .any(|n| n["environment_id"] == *env))
    }
    pub(super) fn run_dump_action(
        &self,
        mut session: Session,
        method: &str,
        params: Value,
    ) -> Result<Value, ServiceError> {
        let sid = session.session_id.clone();
        let id = self.action_operation_id();
        let action = action(method, &params)?;
        if matches!(action, Action::Close) && session.cleanup.complete {
            return Ok(json!({"code":"already_closed"}));
        }
        let instance = serde_json::from_value(session.context["node_instance"].clone())?;
        let workspace = self.history.lookup(&session.workspace.root)?;
        let retired = self.dump_binding_retired(&session)?;
        let outcome = if retired && matches!(action, Action::Close) {
            Outcome::Closed
        } else {
            self.node_gateway.dumps.submit(
                &session.backend_environment.id,
                instance,
                Request {
                    session_id: sid.clone(),
                    execution_id: id.clone(),
                    action: action.clone(),
                },
                workspace.clone(),
            )
        };
        let mut raw = None;
        let mut result = Value::Null;
        let mut gap = None;
        let (status, summary) = match (action, outcome) {
            (
                Action::Open { .. },
                Outcome::Opened {
                    worker_id,
                    mut process,
                },
            ) => {
                process.environment_id = session.backend_environment.id.clone();
                session.worker = Some(WorkerBinding {
                    worker_id,
                    environment: session.backend_environment.clone(),
                    process: Some(process),
                    backend: "dbgeng".into(),
                    execution_identity: "local_service".into(),
                    ownership: ProcessOwnership::Managed,
                });
                session.lifecycle = SessionLifecycle::Active;
                session.connection = ConnectionState::Connected;
                session.capabilities = vec![dump_protocol::CAPABILITY.into(), "close".into()];
                (OperationStatus::Success, "dump opened on node".into())
            }
            (Action::Inspect { view }, Outcome::Output { text, sha256 }) => {
                let archived = (|| -> Result<(), ServiceError> {
                    if text.len() > dump_protocol::MAX_OUTPUT
                        || format!("{:x}", Sha256::digest(text.as_bytes())) != sha256
                    {
                        return Err(ServiceError::Worker(
                            "invalid diagnostic output length or digest".into(),
                        ));
                    }
                    let path = super::dump_receipt::publish(
                        &workspace,
                        &session_relative_path(&sid, &format!("raw/{}.txt", id.id)),
                        text.as_bytes(),
                        false,
                    )?;
                    let reference = next_artifact_ref();
                    workspace.register_artifact(&ArtifactMetadata {
                        artifact_id: reference.clone(),
                        kind: "debug.raw_output".into(),
                        relative_path: path.strip_prefix(workspace.root()).unwrap().into(),
                        created_at: Timestamp::now(),
                        operation_id: Some(id.clone()),
                        producer_session_id: Some(sid.clone()),
                        producer_execution_id: Some(id.clone()),
                        byte_len: Some(text.len() as u64),
                        description: Some(format!(
                            "{} on {} (sha256 {sha256})",
                            view.command(),
                            session.backend_environment.id
                        )),
                    })?;
                    raw = Some(reference);
                    super::dump_receipt::publish(
                        &workspace,
                        &session_relative_path(&sid, "session-output.log"),
                        text.as_bytes(),
                        true,
                    )?;
                    result = json!({"command":view.command(),"output":text.chars().take(4096).collect::<String>(),"full_byte_len":text.len(),"sha256":sha256});
                    Ok(())
                })();
                if let Err(e) = archived {
                    gap = Some(e.to_string());
                }
                (
                    OperationStatus::Success,
                    if gap.is_some() {
                        "node diagnostic returned; output archive incomplete"
                    } else {
                        "node diagnostic output verified"
                    }
                    .into(),
                )
            }
            (Action::Inspect { .. }, Outcome::OutputUnavailable { message }) => {
                gap = Some(message);
                (
                    OperationStatus::Success,
                    "node diagnostic returned; output unavailable".into(),
                )
            }
            (Action::Close, Outcome::Closed) => {
                session.lifecycle = SessionLifecycle::Closed;
                session.connection = ConnectionState::Disconnected;
                session.cleanup.complete = !retired;
                if retired {
                    session.cleanup.errors = vec![
                        "previous node instance unavailable; worker cleanup unconfirmed".into(),
                    ];
                }
                (
                    OperationStatus::Success,
                    if retired {
                        "closed retired node session"
                    } else {
                        "node released dump worker"
                    }
                    .into(),
                )
            }
            (action, outcome) => {
                let (status, reason) = match outcome {
                    Outcome::Failed { message } => (OperationStatus::Failed, message),
                    Outcome::Unknown { message } => (OperationStatus::Unknown, message),
                    _ => (OperationStatus::Unknown, "unexpected node receipt".into()),
                };
                if matches!(action, Action::Open { .. }) {
                    session.lifecycle = SessionLifecycle::Failed;
                    session.connection = ConnectionState::Disconnected;
                    session.cleanup.complete = status == OperationStatus::Failed;
                }
                session.error = Some(reason.clone());
                (status, reason)
            }
        };
        let refs: Vec<_> = raw.iter().cloned().collect();
        if let Action::Inspect { view } = self::action(method, &params)? {
            if let Err(e) = workspace.append_command_audit(&CommandAuditRecord {
                operation_id: id.clone(),
                session_id: Some(sid.clone()),
                capability: method.into(),
                command: view.command().into(),
                created_at: Timestamp::now(),
                status: status.clone(),
                artifacts: refs.clone(),
                raw_output: raw.clone(),
            }) {
                gap = Some(e.to_string());
            }
        }
        self.finish_operation_in_memory(&id, status.clone(), summary.clone(), refs, raw)?;
        {
            let mut state = self.lock_state()?;
            let current = state
                .summaries
                .get_mut(sid.id.as_str())
                .ok_or_else(|| ServiceError::SessionNotFound(sid.to_string()))?;
            session.last_operation_id = current.last_operation_id.clone();
            session.updated_at = Timestamp::now();
            *current = session.clone();
            if let Err(e) = self.persist_session(&session) {
                gap = Some(e.to_string());
            }
            if let Some(op) = state.operations.get_mut(id.id.as_str()) {
                op.details.output_error = gap;
                op.details.execution_context = Some(ExecutionContext {
                    worker: session.worker.clone(),
                    target: session.target.clone(),
                    context: session.context.clone(),
                });
            }
        }
        if status != OperationStatus::Success {
            return Err(ServiceError::Worker(summary));
        }
        Ok(json!({"session_id":sid,"operation_id":id,"result":result}))
    }
}
