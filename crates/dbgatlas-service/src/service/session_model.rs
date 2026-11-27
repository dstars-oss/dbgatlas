use super::*;
use dbgatlas_model::{
    CleanupResult, ClosePolicy, ConnectionState, Environment, EnvironmentPath, ExecutionContext,
    OperationDetails, ProcessOwnership, Session, SessionKind, SessionLifecycle, StateObservation,
    TargetBinding, TargetState, WorkerBinding, WorkspaceRef,
};
use dbgatlas_worker_protocol::KDNET_TARGET_OBSERVATION_MAX_AGE_MS;

impl ServiceHost {
    pub(super) fn open_session_record(
        &self,
        session_id: &SessionRef,
        workspace: &Workspace,
        kind: SessionKind,
        target: Value,
        operation_id: &OperationRef,
        capability: &str,
        input: Value,
    ) -> Result<(), ServiceError> {
        let control = Environment::local(&self.service_instance);
        let selected = input["environment_id"].as_str().unwrap_or("local");
        let (env, context) = if selected == "local" {
            (control.clone(), json!({}))
        } else {
            let (instance, native) = self
                .node_gateway
                .active_debug_node(selected)
                .ok_or_else(|| ServiceError::Rpc("debug node unavailable".into()))?;
            (
                Environment {
                    id: selected.into(),
                    system_instance: None,
                    os: Some("windows".into()),
                    architecture: None,
                },
                json!({"node_instance":instance,"node_native":native}),
            )
        };
        let target_kind = target
            .get("kind")
            .or_else(|| target.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let file = target_kind == "file";
        let location = target
            .get("path")
            .and_then(Value::as_str)
            .map(|path| EnvironmentPath {
                environment_id: env.id.clone(),
                path: path.into(),
            });
        let now = Timestamp::now();
        let session = Session {
            input_artifacts: vec![],
            schema_version: 1,
            session_id: session_id.clone(),
            kind,
            workspace: WorkspaceRef::new(workspace.root()),
            service_instance: self.service_instance.clone(),
            control_environment: control,
            backend_environment: env.clone(),
            lifecycle: SessionLifecycle::Opening,
            connection: ConnectionState::Unknown,
            worker: None,
            target: TargetBinding {
                revision: 1,
                kind: match target_kind.as_str() {
                    "file" => "file",
                    "monitor" => "monitor",
                    "kdnet" => "kernel",
                    _ => "process",
                }
                .into(),
                environment: (!file && target_kind != "kdnet").then_some(env),
                process: None,
                location,
                created_by_session: target_kind == "launch",
                open_request: target,
                history_identity: None,
            },
            target_state: StateObservation {
                state: if file {
                    TargetState::Offline
                } else {
                    TargetState::Unknown
                },
                last_known: None,
                source: "open_request".into(),
                observed_at: now,
            },
            context,
            capabilities: vec![],
            policy: ClosePolicy::default(),
            cleanup: CleanupResult::default(),
            created_at: now,
            updated_at: now,
            last_operation_id: Some(operation_id.clone()),
            artifacts: vec![],
            error: None,
            warnings: vec![],
        };
        self.persist_session(&session)?;
        self.lock_state()?
            .summaries
            .insert(session_id.to_string(), session);
        self.begin_operation_record(workspace, operation_id, session_id, capability, input)
    }

    pub(super) fn begin_operation_record(
        &self,
        workspace: &Workspace,
        operation_id: &OperationRef,
        session_id: &SessionRef,
        capability: &str,
        input: Value,
    ) -> Result<(), ServiceError> {
        if self
            .execution_scope
            .as_ref()
            .is_some_and(|s| &s.operation_id == operation_id)
            && self
                .lock_state()?
                .operations
                .contains_key(operation_id.id.as_str())
        {
            return Ok(());
        }
        // Refresh backend facts before capturing the immutable operation context.
        if self
            .lock_state()?
            .sessions
            .contains_key(session_id.id.as_str())
        {
            self.session_get(Some(json!({"session_id":session_id})))?;
        }
        let snapshot = {
            let mut state = self.lock_state()?;
            if let Some(session) = state.summaries.get_mut(session_id.id.as_str()) {
                session.last_operation_id = Some(operation_id.clone());
                session.updated_at = Timestamp::now();
            }
            state.summaries.get(session_id.id.as_str()).cloned()
        };
        let details = OperationDetails {
            session_id: Some(session_id.clone()),
            input: Some(input),
            execution_context: snapshot
                .filter(|s| {
                    s.worker.is_some()
                        && (s.backend_environment.id != "local"
                            || !capability.starts_with("debug."))
                })
                .map(|s| ExecutionContext {
                    worker: s.worker,
                    target: s.target,
                    context: s.context,
                }),
            ..Default::default()
        };
        let accepted_at = Timestamp::now();
        workspace.append_operation(&OperationRecord {
            details: details.clone(),
            operation_id: operation_id.clone(),
            adapter_id: "service".into(),
            capability: capability.into(),
            status: if details.execution_context.is_some() {
                OperationStatus::Running
            } else {
                OperationStatus::Pending
            },
            created_at: accepted_at,
            summary: format!("{capability} accepted"),
            artifacts: vec![],
            raw_output: None,
        })?;
        let mut operation = ServiceOperation::running(
            operation_id.clone(),
            capability,
            Some(session_id.clone()),
            "accepted",
        );
        operation.created_at = accepted_at;
        operation.details = details;
        self.lock_state()?
            .operations
            .insert(operation_id.to_string(), operation);
        Ok(())
    }

    pub(super) fn start_open_operation(
        &self,
        workspace: &Workspace,
        operation_id: &OperationRef,
        session_id: &SessionRef,
        worker: &WorkerHandle,
        backend: &str,
    ) -> Result<(), ServiceError> {
        let session = self
            .lock_state()?
            .summaries
            .get(session_id.id.as_str())
            .cloned()
            .ok_or_else(|| ServiceError::SessionNotFound(session_id.to_string()))?;
        let binding = WorkerBinding {
            worker_id: worker.worker_id.clone(),
            environment: session.backend_environment.clone(),
            process: self.supervisor.process_instance(worker),
            backend: backend.into(),
            execution_identity: serde_json::to_value(&worker.identity)?
                .as_str()
                .unwrap_or("unknown")
                .into(),
            ownership: ProcessOwnership::Managed,
        };
        let mut record = workspace
            .get_operation(operation_id)?
            .ok_or_else(|| ServiceError::OperationNotFound(operation_id.to_string()))?;
        record.status = OperationStatus::Running;
        record.details.execution_context = Some(ExecutionContext {
            worker: Some(binding),
            target: session.target,
            context: session.context,
        });
        self.append_operation_result(workspace, &record)
    }

    pub(super) fn append_operation_result(
        &self,
        workspace: &Workspace,
        record: &OperationRecord,
    ) -> Result<(), ServiceError> {
        self.finish_operation_in_memory(
            &record.operation_id,
            record.status.clone(),
            record.summary.clone(),
            record.artifacts.clone(),
            record.raw_output.clone(),
        )?;
        if let Err(error) = workspace.append_operation(record) {
            let message = format!(
                "operation {} execution {:?}; journal write failed: {error}; do not replay",
                record.operation_id, record.status
            );
            if let Some(op) = self
                .lock_state()?
                .operations
                .get_mut(record.operation_id.id.as_str())
            {
                op.details.output_error = Some(message.clone());
            }
            return Err(ServiceError::Worker(message));
        }
        if let Some(saved) = workspace.get_operation(&record.operation_id)? {
            if let Some(op) = self
                .lock_state()?
                .operations
                .get_mut(record.operation_id.id.as_str())
            {
                op.details = saved.details;
            }
        }
        Ok(())
    }

    pub(super) fn bind_session_worker(
        &self,
        session_id: &SessionRef,
        worker: &WorkerHandle,
        backend: &str,
    ) -> Result<(), ServiceError> {
        let mut state = self.lock_state()?;
        let session = state
            .summaries
            .get_mut(session_id.id.as_str())
            .ok_or_else(|| ServiceError::SessionNotFound(session_id.to_string()))?;
        if session
            .worker
            .as_ref()
            .is_some_and(|old| old.worker_id != worker.worker_id)
        {
            return Err(ServiceError::Worker(
                "an active session cannot replace its worker".into(),
            ));
        }
        let mut process = self.supervisor.process_instance(worker);
        if let Some(process) = &mut process {
            process.environment_id = session.backend_environment.id.clone();
        }
        session.worker = Some(WorkerBinding {
            worker_id: worker.worker_id.clone(),
            environment: session.backend_environment.clone(),
            process,
            backend: backend.into(),
            execution_identity: serde_json::to_value(&worker.identity)?
                .as_str()
                .unwrap_or("unknown")
                .into(),
            ownership: ProcessOwnership::Managed,
        });
        if session.kind == SessionKind::Debug {
            session.lifecycle = SessionLifecycle::Active;
        }
        session.connection = if session.target.kind == "kernel" {
            ConnectionState::Unknown
        } else {
            ConnectionState::Connected
        };
        session.updated_at = Timestamp::now();
        session.capabilities = if backend == "gdb" {
            vec![
                "exec".into(),
                "close".into(),
                "force_close".into(),
                "interrupt".into(),
            ]
        } else if backend == "dbgeng" {
            vec!["exec".into(), "close".into(), "force_close".into()]
        } else if backend == "ttd" {
            vec!["status".into(), "force_close".into()]
        } else {
            vec!["status".into(), "stop".into(), "force_close".into()]
        };
        if let Some(snapshot) = self.supervisor.snapshot(worker) {
            let file_sha256 = snapshot.context["history_file_sha256"]
                .as_str()
                .map(str::to_owned);
            let process_confirmed = snapshot.context["history_process_confirmed"] == true;
            apply_snapshot(session, snapshot);
            if session.kind == SessionKind::Debug {
                session
                    .target
                    .confirm_history_identity(file_sha256.as_deref(), process_confirmed);
            }
        }
        self.persist_session(session)
    }

    pub(super) fn set_session_terminal(
        &self,
        session_id: &SessionRef,
        failed: bool,
        cleanup_complete: bool,
        error: Option<String>,
    ) -> Result<(), ServiceError> {
        let mut state = self.lock_state()?;
        if let Some(session) = state.summaries.get_mut(session_id.id.as_str()) {
            session.lifecycle = if failed {
                SessionLifecycle::Failed
            } else {
                SessionLifecycle::Closed
            };
            session.connection = ConnectionState::Disconnected;
            if session.target_state.state != TargetState::Offline {
                if session.target_state.state != TargetState::Unknown {
                    session.target_state.last_known = Some(session.target_state.state);
                }
                session.target_state.state = TargetState::Unknown;
                session.target_state.source = "worker_disconnected".into();
                if session.target.kind != "kernel" {
                    session.target_state.observed_at = Timestamp::now();
                }
            }
            session.updated_at = Timestamp::now();
            session.cleanup.complete = cleanup_complete;
            session.cleanup.errors = if cleanup_complete {
                vec![]
            } else {
                error.clone().into_iter().collect()
            };
            session.error = error;
            self.persist_session(session)?;
        }
        Ok(())
    }

    pub(super) fn persist_session(&self, session: &Session) -> Result<(), ServiceError> {
        self.history
            .lookup(&session.workspace.root)?
            .save_session(session)?;
        Ok(())
    }

    fn record_worker_exit(&self, session_id: &SessionRef) -> Result<(), ServiceError> {
        let (session, operations) = {
            let state = self.lock_state()?;
            (
                state.summaries.get(session_id.id.as_str()).cloned(),
                state
                    .operations
                    .values()
                    .filter(|op| {
                        op.session_id.as_ref() == Some(session_id)
                            && op.status == OperationStatus::Running
                    })
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        };
        if let Some(session) = session {
            let workspace = self.history.lookup(&session.workspace.root)?;
            let event = json!({"schema_version":1,"session_id":session_id,"event":"worker_exited","observed_at":Timestamp::now(),"source":"process_monitor","cleanup":session.cleanup});
            workspace.session_event(session_id.id.as_str(), "worker_exited", &event)?;
            let domain = if session.kind == SessionKind::Debug {
                "sessions"
            } else {
                "recordings"
            };
            // The durable observation survives loss of the optional session stream.
            if workspace.verify_files().is_ok() {
                let path = Path::new("artifacts")
                    .join(domain)
                    .join(session_id.id.as_str())
                    .join("session-events.jsonl");
                if let Err(error) = workspace.append_event_jsonl(path, &event) {
                    append_service_diagnostic_log(&error.to_string());
                }
            }
            for operation in operations {
                self.finish_operation_in_memory(
                    &operation.operation_id,
                    OperationStatus::Unknown,
                    "worker exited; execution outcome unknown".into(),
                    operation.artifacts.clone(),
                    operation.raw_output.clone(),
                )?;
                workspace.append_operation(&OperationRecord {
                    details: operation.details,
                    operation_id: operation.operation_id,
                    adapter_id: "service".into(),
                    capability: operation.capability,
                    status: OperationStatus::Unknown,
                    created_at: operation.created_at,
                    summary: "worker exited; execution outcome unknown".into(),
                    artifacts: operation.artifacts,
                    raw_output: operation.raw_output,
                })?;
            }
        }
        Ok(())
    }

    pub(super) fn session_get(&self, params: Option<Value>) -> Result<Value, ServiceError> {
        let params: SessionParams = parse_params(params)?;
        let worker = {
            let state = self.lock_state()?;
            let teardown = state
                .summaries
                .get(params.session_id.id.as_str())
                .is_some_and(|s| {
                    s.lifecycle.is_terminal() || s.lifecycle == SessionLifecycle::Closing
                });
            if teardown {
                None
            } else {
                state
                    .sessions
                    .get(params.session_id.id.as_str())
                    .map(|s| s.worker.clone())
                    .or_else(|| {
                        state
                            .remote_recordings
                            .get(params.session_id.id.as_str())
                            .map(|s| s.worker.clone())
                    })
            }
        };
        if let Some(worker) = worker {
            if self.supervisor.is_alive(&worker)? == Some(false) {
                self.mark_debug_session_error(&params.session_id)?;
                let cleanup = self.supervisor.kill_worker(&worker);
                self.set_session_terminal(
                    &params.session_id,
                    true,
                    cleanup.is_ok(),
                    Some(format!("worker exited; cleanup: {cleanup:?}")),
                )?;
                let recording = self
                    .lock_state()?
                    .remote_recordings
                    .get(params.session_id.id.as_str())
                    .cloned();
                if let Some(recording) = recording {
                    if let Some(remote) = self
                        .lock_state()?
                        .remote_recordings
                        .get_mut(params.session_id.id.as_str())
                    {
                        remote.terminal = true;
                    }
                    if cleanup.is_ok() {
                        self.release_recording_slot(&recording)?;
                    }
                }
                self.record_worker_exit(&params.session_id)?;
            } else {
                let mut state = self.lock_state()?;
                if let Some(session) = state.summaries.get_mut(params.session_id.id.as_str()) {
                    let process_exit_observed =
                        session.target.process.as_ref().is_some_and(|process| {
                            crate::process_identity::is_alive(process).ok() == Some(false)
                        });
                    if let Some(mut snapshot) = self.supervisor.snapshot(&worker) {
                        if process_exit_observed {
                            snapshot.target_state = TargetState::Exited;
                        }
                        apply_snapshot(session, snapshot);
                    }
                    if process_exit_observed {
                        session.target_state.last_known = Some(session.target_state.state);
                        session.target_state.state = TargetState::Exited;
                        session.target_state.observed_at = Timestamp::now();
                        session.target_state.source = "process_monitor".into();
                        session.updated_at = Timestamp::now();
                    }
                    self.persist_session(session)?;
                }
            }
        }
        let mut state = self.lock_state()?;
        let session = state
            .summaries
            .get_mut(params.session_id.id.as_str())
            .ok_or_else(|| ServiceError::SessionNotFound(params.session_id.to_string()))?;
        if session.backend_environment.id != "local"
            && !session.lifecycle.is_terminal()
            && self.dump_binding_retired(session)?
        {
            session.lifecycle = SessionLifecycle::Failed;
            session.connection = ConnectionState::Disconnected;
            session.error = Some("node instance ended; previous worker cleanup unconfirmed".into());
            session.updated_at = Timestamp::now();
            self.persist_session(session)?;
        }
        if super::dump_session::is_native(session) && !session.lifecycle.is_terminal() {
            if let Some(observation) = self.node_gateway.dumps.observation(
                &session.backend_environment.id,
                serde_json::from_value(session.context["node_instance"].clone())?,
                &session.session_id,
            ) {
                if observation.lifecycle != SessionLifecycle::Closed
                    && super::dump_session::apply_observation(session, observation)
                {
                    self.persist_session(session)?;
                }
            }
        }
        let mut value = serde_json::to_value(&*session)?;
        if session.backend_environment.id != "local" && !session.lifecycle.is_terminal() {
            let instance = self
                .node_gateway
                .active_debug_node(&session.backend_environment.id)
                .map(|(id, _)| id);
            value["connection"] = json!(if instance.is_some()
                && json!(instance) == session.context["node_instance"]
            {
                "connected"
            } else {
                "disconnected"
            });
        }
        if super::dump_session::is_native(session)
            && value["connection"] == "disconnected"
            && value["target_state"]["state"] != "offline"
            && value["target_state"]["state"] != "unknown"
            && value["target_state"]["state"] != "exited"
        {
            value["target_state"]["last_known"] = value["target_state"]["state"].clone();
            value["target_state"]["state"] = json!("unknown");
        }
        Ok(value)
    }
}

const KDNET_STALE_SOURCE: &str = "kdnet_observation_stale";

pub(super) fn kdnet_target_event_is_recent(
    snapshot: &dbgatlas_worker_protocol::WorkerSnapshot,
    now: Timestamp,
) -> bool {
    snapshot.context["kdnet_target_event_at"]["unix_millis"]
        .as_u64()
        .and_then(|time| now.unix_millis.checked_sub(time))
        .is_some_and(|age| age < KDNET_TARGET_OBSERVATION_MAX_AGE_MS)
}

fn kdnet_observation(
    snapshot: &dbgatlas_worker_protocol::WorkerSnapshot,
    previous: &StateObservation,
    now: Timestamp,
) -> (ConnectionState, StateObservation) {
    let confirmation = snapshot
        .context
        .get("kdnet_target_observation")
        .and_then(|value| serde_json::from_value::<StateObservation>(value.clone()).ok());
    let engine_connected = snapshot.context["kdnet_connection"] == "connected";
    let recent_target_event = kdnet_target_event_is_recent(snapshot, now);
    if let Some(confirmed) = confirmation.as_ref().filter(|confirmed| {
        engine_connected
            && recent_target_event
            && snapshot.target_state == confirmed.state
            && !(previous.source == KDNET_STALE_SOURCE
                && previous.observed_at == confirmed.observed_at)
    }) {
        return (ConnectionState::Connected, confirmed.clone());
    }

    let connection = if snapshot.context["kdnet_connection"] == "disconnected" {
        ConnectionState::Disconnected
    } else {
        ConnectionState::Unknown
    };
    let (last_known, observed_at) = confirmation
        .map(|confirmed| (Some(confirmed.state), confirmed.observed_at))
        .unwrap_or((previous.last_known, previous.observed_at));
    let source = if engine_connected {
        KDNET_STALE_SOURCE
    } else {
        "backend_api"
    };
    (
        connection,
        StateObservation {
            state: TargetState::Unknown,
            observed_at,
            source: source.into(),
            last_known,
        },
    )
}

pub(super) fn apply_snapshot(
    session: &mut Session,
    mut snapshot: dbgatlas_worker_protocol::WorkerSnapshot,
) {
    if session.lifecycle.is_terminal() {
        return;
    }
    if let Some(context) = snapshot.context.as_object_mut() {
        context.remove("history_file_sha256");
        context.remove("history_process_confirmed");
    }
    if let Some(process) = &mut snapshot.target_process {
        process.environment_id = session.backend_environment.id.clone();
        if session
            .target
            .process
            .as_ref()
            .is_some_and(|old| !old.same_instance(process))
        {
            session.target.revision += 1;
            // A target selected by an arbitrary debugger command is not thereby owned.
            session.target.created_by_session = false;
        }
        session.target.kind = "process".into();
        session.target.process = Some(process.clone());
    } else if snapshot.target_state == TargetState::Unknown && session.target.process.is_some() {
        session.target.revision += 1;
        session.target.process = None;
        session.target.created_by_session = false;
    }
    let now = Timestamp::now();
    if session.target.kind == "kernel" {
        (session.connection, session.target_state) =
            kdnet_observation(&snapshot, &session.target_state, now);
        snapshot.context["kdnet_connection"] = json!(session.connection);
        snapshot.context["engine"]["observed_at"] = json!(snapshot.observed_at);
    } else {
        if snapshot.context["engine"]["backend"] == "gdb"
            && snapshot.context["engine"]["connection"] == "disconnected"
        {
            session.connection = ConnectionState::Disconnected;
        }
        session.target_state = StateObservation {
            state: snapshot.target_state,
            observed_at: snapshot.observed_at,
            source: "backend_api".into(),
            last_known: if session.target_state.state == TargetState::Unknown {
                session.target_state.last_known
            } else {
                Some(session.target_state.state)
            },
        };
    }
    session.context = snapshot.context;
    session.updated_at = now;
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbgatlas_worker_protocol::WorkerSnapshot;

    #[test]
    fn kdnet_ages_the_target_confirmation_and_recovers_on_a_new_one() {
        let at = |unix_millis| Timestamp { unix_millis };
        let running = StateObservation {
            state: TargetState::Running,
            observed_at: at(100),
            source: "backend_api".into(),
            last_known: Some(TargetState::Running),
        };
        let mut snapshot = WorkerSnapshot {
            sequence: 2,
            target_process: None,
            target_state: TargetState::Running,
            observed_at: at(100),
            context: json!({"kdnet_connection":"connected","kdnet_target_observation":running,
                            "kdnet_target_event_at":at(100)}),
        };
        assert_eq!(
            kdnet_observation(&snapshot, &running, at(100)),
            (ConnectionState::Connected, running.clone())
        );
        snapshot.context["kdnet_target_observation"]["observed_at"] = json!(at(9_100));
        assert_eq!(
            kdnet_observation(&snapshot, &running, at(10_100)).0,
            ConnectionState::Unknown
        );
        snapshot.context["kdnet_target_observation"]["observed_at"] = json!(at(100));

        // A new worker message with unchanged target evidence cannot refresh KDNET.
        snapshot.sequence += 1;
        snapshot.observed_at = at(10_100);
        let (connection, stale) = kdnet_observation(&snapshot, &running, at(10_100));
        assert_eq!(connection, ConnectionState::Unknown);
        assert_eq!(stale.state, TargetState::Unknown);
        assert_eq!(stale.last_known, Some(TargetState::Running));
        assert_eq!(stale.observed_at, at(100));
        assert_eq!(stale.source, KDNET_STALE_SOURCE);
        assert_eq!(
            kdnet_observation(&snapshot, &stale, at(5_100)).0,
            ConnectionState::Unknown
        );

        snapshot.context["kdnet_connection"] = json!("disconnected");
        let (connection, disconnected) = kdnet_observation(&snapshot, &stale, at(10_101));
        assert_eq!(connection, ConnectionState::Disconnected);
        assert_eq!(disconnected.last_known, Some(TargetState::Running));
        assert_eq!(disconnected.observed_at, at(100));

        let stopped = StateObservation {
            state: TargetState::Stopped,
            observed_at: at(11_000),
            last_known: Some(TargetState::Stopped),
            ..running
        };
        snapshot.target_state = TargetState::Stopped;
        snapshot.context = json!({"kdnet_connection":"connected","kdnet_target_observation":stopped,
                                  "kdnet_target_event_at":at(11_000)});
        assert_eq!(
            kdnet_observation(&snapshot, &disconnected, at(11_000)),
            (ConnectionState::Connected, stopped.clone())
        );
        let (connection, stale) = kdnet_observation(&snapshot, &stopped, at(21_000));
        assert_eq!(connection, ConnectionState::Unknown);
        assert_eq!(stale.last_known, Some(TargetState::Stopped));
        assert_eq!(stale.observed_at, at(11_000));
    }
}
