use super::*;
use crate::dump_protocol::{self, Action, Observation, Outcome, Request, View};
use dbgatlas_model::{
    ConnectionState, ExecutionContext, ProcessOwnership, Session, SessionLifecycle, WorkerBinding,
};
use sha2::{Digest, Sha256};

pub(super) fn is_native(session: &Session) -> bool {
    session.backend_environment.id != "local" && session.context["node_native"] == true
}

pub(super) fn action(method: &str, p: &Value, native: bool) -> Result<Action, ServiceError> {
    if native {
        return native_action(method, p);
    }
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

fn native_action(method: &str, p: &Value) -> Result<Action, ServiceError> {
    let invalid = |msg: &str| ServiceError::Rpc(msg.into());
    Ok(match method {
        "debug.session.create" => {
            if p["target"].get("artifact_ref").is_some()
                || p.get("input_artifact_ref").is_some()
                || !(p["worker_identity"].is_null() || p["worker_identity"] == "default")
            {
                return Err(invalid(
                    "remote sessions use node-local inputs and the node service account",
                ));
            }
            let params = parse_debug_session_create_params(Some(p.clone()))?;
            match &params.target {
                DebugTarget::File { path }
                    if path.to_str().is_some_and(dump_protocol::valid_file) => {}
                DebugTarget::Launch { executable, .. } if executable.is_absolute() => {}
                DebugTarget::Attach { .. } => {}
                _ => {
                    return Err(invalid(
                        "select a provisioned .dmp filename, node PID or absolute node executable path",
                    ));
                }
            }
            if params
                .startup_timeout_ms
                .is_some_and(|value| !(1..=30_000).contains(&value))
            {
                return Err(invalid(
                    "remote startup_timeout_ms must be from 1 through 30000",
                ));
            }
            Action::NativeOpen {
                target: params.target,
                startup_timeout_ms: params.startup_timeout_ms,
            }
        }
        "debug.eval" => Action::NativeCommand {
            command: p["command"]
                .as_str()
                .ok_or_else(|| invalid("command is required"))?
                .into(),
        },
        "debug.stack" => Action::NativeCommand {
            command: "k".into(),
        },
        "debug.threads" => Action::NativeCommand {
            command: "~".into(),
        },
        "debug.modules" => Action::NativeCommand {
            command: "lm".into(),
        },
        "session.interrupt" => Action::NativeInterrupt {
            expected_epoch: serde_json::from_value(
                p.get("expected_epoch")
                    .unwrap_or(&p["expected_run_epoch"])
                    .clone(),
            )?,
        },
        "operation.cancel" => Action::NativeCancel {
            operation_id: serde_json::from_value(p["operation_id"].clone())?,
        },
        "debug.session.close" => Action::NativeClose,
        "debug.session.kill" => Action::NativeKill,
        _ => {
            return Err(invalid(
                "action is unavailable for remote user-mode debugging",
            ));
        }
    })
}

pub(super) fn apply_observation(session: &mut Session, mut observation: Observation) -> bool {
    if (session.lifecycle.is_terminal()
        && (!observation.lifecycle.is_terminal() || session.cleanup.complete))
        || observation.session_id != session.session_id
    {
        return false;
    }
    // The first node observation uses the node clock. Only compare observations from that clock.
    if session.target_state.source == "node_backend_api"
        && observation.target_state.observed_at.unix_millis
            < session.target_state.observed_at.unix_millis
        && !observation.lifecycle.is_terminal()
    {
        return false;
    }
    let mut context = observation.context;
    context["node_instance"] = session.context["node_instance"].clone();
    context["node_native"] = json!(true);
    if let Some(worker) = &mut observation.worker {
        worker.environment = session.backend_environment.clone();
        worker.execution_identity = "local_service".into();
        if let Some(process) = &mut worker.process {
            process.environment_id = session.backend_environment.id.clone();
        }
    }
    if let Some(process) = &mut observation.target_process {
        process.environment_id = session.backend_environment.id.clone();
    }
    let changed = session.lifecycle != observation.lifecycle
        || session.worker != observation.worker
        || session.target.process != observation.target_process
        || session.target_state.state != observation.target_state.state
        || session.cleanup != observation.cleanup
        || session.context != context;
    if !changed {
        return false;
    }
    if session.target.process.is_some() && session.target.process != observation.target_process {
        session.target.revision += 1;
        session.target.created_by_session = false;
    }
    session.target.process = observation.target_process;
    if session.lifecycle == SessionLifecycle::Opening
        && observation.lifecycle == SessionLifecycle::Active
    {
        session.target.confirm_history_identity(
            observation.file_sha256.as_deref(),
            observation.process_confirmed,
        );
    }
    session.lifecycle = observation.lifecycle;
    session.connection = if session.lifecycle.is_terminal() {
        ConnectionState::Disconnected
    } else if session.lifecycle == SessionLifecycle::Active {
        ConnectionState::Connected
    } else {
        ConnectionState::Unknown
    };
    session.worker = observation.worker;
    session.cleanup = observation.cleanup;
    observation.target_state.source = "node_backend_api".into();
    session.target_state = observation.target_state;
    session.context = context;
    if session.worker.is_some() && session.capabilities.is_empty() {
        session.capabilities = vec![
            dump_protocol::NATIVE_CAPABILITY.into(),
            "exec".into(),
            "close".into(),
        ];
        if session.target.kind == "process" {
            session.capabilities.push("interrupt".into());
        }
    }
    session.updated_at = Timestamp::now();
    true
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
        let action = action(method, &params, is_native(&session))?;
        if action.is_native() {
            return self.run_native_node_action(session, method, action);
        }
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
                    file_sha256,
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
                session
                    .target
                    .confirm_history_identity(file_sha256.as_deref(), false);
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
        if let Action::Inspect { view } = self::action(method, &params, false)? {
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

    fn run_native_node_action(
        &self,
        session: Session,
        method: &str,
        action: Action,
    ) -> Result<Value, ServiceError> {
        let sid = &session.session_id;
        let id = self.action_operation_id();
        let workspace = self.history.lookup(&session.workspace.root)?;
        let close = matches!(action, Action::NativeClose);
        let open = matches!(action, Action::NativeOpen { .. });
        let retired = self.dump_binding_retired(&session)?;
        if close && session.cleanup.complete {
            return Ok(json!({"code":"already_closed"}));
        }
        let request = Request {
            session_id: sid.clone(),
            execution_id: id.clone(),
            action,
        };
        let outcome = if close && retired {
            Outcome::Closed
        } else if !request.valid()
            || serde_json::to_vec(&request)?.len() > dump_protocol::MAX_NODE_REQUEST - 512
        {
            Outcome::Failed {
                message: "invalid or oversized native node request".into(),
            }
        } else {
            self.node_gateway.dumps.submit(
                &session.backend_environment.id,
                serde_json::from_value(session.context["node_instance"].clone())?,
                request.clone(),
                workspace.clone(),
            )
        };
        if matches!(request.action, Action::NativeClose | Action::NativeKill) {
            self.await_remote_predecessor(sid)?;
        }
        let mut gap = None;
        let mut observation = None;
        let mut response = json!({"session_id":sid,"operation_id":id});
        let mut raw = None;
        let (status, summary) = match outcome {
            Outcome::Native { result } if super::execution::terminal(&result.status) => {
                gap = result.output_error;
                observation = result.observation;
                if let Some(control) = result.control {
                    if let Some(fields) = control.as_object() {
                        for field in [
                            "accepted",
                            "code",
                            "epoch",
                            "native_hresult",
                            "cancellation_requested",
                        ] {
                            if let Some(value) = fields.get(field) {
                                response[field] = value.clone();
                            }
                        }
                    }
                }
                if let Some(output) = result.output {
                    match archive_node_output(&workspace, sid, &id, &output) {
                        Ok(reference) => {
                            raw = Some(reference);
                            response["result"] = json!({"command":request.action.command(),"output":output.text.chars().take(4096).collect::<String>(),"full_byte_len":output.text.len(),"sha256":output.sha256});
                            if let Err(error) = super::dump_receipt::publish(
                                &workspace,
                                &session_relative_path(sid, "session-output.log"),
                                output.text.as_bytes(),
                                true,
                            ) {
                                gap = Some(error.to_string());
                            }
                        }
                        Err(error) => gap = Some(error.to_string()),
                    }
                }
                (result.status, result.summary)
            }
            Outcome::Closed if close && retired => (
                OperationStatus::Success,
                "closed retired node session".into(),
            ),
            Outcome::Failed { message } => (OperationStatus::Failed, message),
            Outcome::Unknown { message } => (OperationStatus::Unknown, message),
            _ => (
                OperationStatus::Unknown,
                "unexpected native node receipt".into(),
            ),
        };
        let refs: Vec<_> = raw.iter().cloned().collect();
        if let Some(command) = request.action.command() {
            if let Err(error) = workspace.append_command_audit(&CommandAuditRecord {
                operation_id: id.clone(),
                session_id: Some(sid.clone()),
                capability: method.into(),
                command: command.into(),
                created_at: Timestamp::now(),
                status: status.clone(),
                artifacts: refs.clone(),
                raw_output: raw.clone(),
            }) {
                gap = Some(error.to_string());
            }
        }
        self.finish_operation_in_memory(&id, status.clone(), summary.clone(), refs, raw)?;
        {
            let mut state = self.lock_state()?;
            let current = state
                .summaries
                .get_mut(sid.id.as_str())
                .ok_or_else(|| ServiceError::SessionNotFound(sid.to_string()))?;
            if let Some(observation) = observation {
                apply_observation(current, observation);
            }
            if close && retired {
                current.lifecycle = SessionLifecycle::Closed;
                current.connection = ConnectionState::Disconnected;
                current.cleanup.complete = false;
                current.cleanup.errors =
                    vec!["previous node instance unavailable; worker cleanup unconfirmed".into()];
            } else if open && status != OperationStatus::Success {
                current.lifecycle = SessionLifecycle::Failed;
                current.connection = ConnectionState::Disconnected;
                current.error = Some(summary.clone());
            }
            current.updated_at = Timestamp::now();
            if let Err(error) = self.persist_session(current) {
                gap = Some(error.to_string());
            }
            let context = ExecutionContext {
                worker: current.worker.clone(),
                target: current.target.clone(),
                context: current.context.clone(),
            };
            if let Some(op) = state.operations.get_mut(id.id.as_str()) {
                op.details.output_error = gap;
                op.details.execution_context = Some(context);
            }
        }
        if status != OperationStatus::Success && response.get("accepted").is_none() {
            return Err(ServiceError::Worker(summary));
        }
        Ok(response)
    }
}

fn archive_node_output(
    workspace: &Workspace,
    sid: &SessionRef,
    id: &OperationRef,
    output: &dump_protocol::NativeOutput,
) -> Result<ArtifactRef, ServiceError> {
    let bytes = output.text.as_bytes();
    if bytes.len() > dump_protocol::MAX_OUTPUT
        || format!("{:x}", Sha256::digest(bytes)) != output.sha256
    {
        return Err(ServiceError::Worker(
            "invalid node output length or digest".into(),
        ));
    }
    let relative = session_relative_path(sid, &format!("raw/{}.txt", id.id));
    super::dump_receipt::publish(workspace, &relative, bytes, false)?;
    let reference = next_artifact_ref();
    workspace.register_artifact(&ArtifactMetadata {
        artifact_id: reference.clone(),
        kind: "debug.raw_output".into(),
        relative_path: relative,
        created_at: Timestamp::now(),
        operation_id: Some(id.clone()),
        producer_session_id: Some(sid.clone()),
        producer_execution_id: Some(id.clone()),
        byte_len: Some(bytes.len() as u64),
        description: Some(output.sha256.clone()),
    })?;
    Ok(reference)
}
