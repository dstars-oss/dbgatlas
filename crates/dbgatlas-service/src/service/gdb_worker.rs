//! Linux-native per-session GDB process driven over GDB/MI.
use super::gdb_mi::{self, Record};
use super::*;
use dbgatlas_model::{ProcessInstance, TargetState};
use dbgatlas_worker_protocol::{WorkerControlResponse, WorkerSnapshot};
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::process::{ChildStdin, Stdio};
use std::sync::Condvar;

const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
const MI_INTERRUPT_ACK: Duration = Duration::from_millis(500);
const MAX_MI_LINE: u64 = 1024 * 1024;

#[derive(Default)]
pub(super) struct Supervisor {
    workers: Mutex<HashMap<Id, Arc<Gdb>>>,
}

impl Supervisor {
    fn worker(&self, handle: &WorkerHandle) -> Result<Arc<Gdb>, ServiceError> {
        let workers = self.workers.lock().unwrap();
        let worker = workers
            .get(&handle.worker_id)
            .filter(|worker| worker.session_id == handle.session_id)
            .ok_or_else(|| ServiceError::Worker("GDB worker is unavailable".into()))?;
        Ok(Arc::clone(worker))
    }
}

impl WorkerSupervisor for Supervisor {
    fn debug_backend(&self) -> &'static str {
        "gdb"
    }

    fn create_worker(&self, request: WorkerCreateRequest) -> Result<WorkerHandle, ServiceError> {
        let worker_id = Id::new(format!("gdb-{}", uuid::Uuid::new_v4())).expect("generated id");
        let session_id = request.session_id.clone();
        let worker = Gdb::spawn(request)?;
        self.workers
            .lock()
            .unwrap()
            .insert(worker_id.clone(), Arc::new(worker));
        Ok(WorkerHandle {
            worker_id,
            session_id,
            identity: WorkerIdentity::CurrentUserDevMode,
        })
    }

    fn snapshot(&self, handle: &WorkerHandle) -> Option<WorkerSnapshot> {
        let worker = self.worker(handle).ok()?;
        Some(worker.shared.state.lock().unwrap().snapshot.clone())
    }

    fn process_instance(&self, handle: &WorkerHandle) -> Option<ProcessInstance> {
        let worker = self.worker(handle).ok()?;
        crate::process_identity::inspect(worker.pid).ok()
    }

    fn is_alive(&self, handle: &WorkerHandle) -> Result<Option<bool>, ServiceError> {
        let worker = self.worker(handle)?;
        Ok(Some(worker.child.lock().unwrap().try_wait()?.is_none()))
    }

    fn request_worker(
        &self,
        handle: &WorkerHandle,
        request: WorkerRequest,
    ) -> Result<WorkerResponse, ServiceError> {
        if request.session_id() != &handle.session_id {
            return Err(ServiceError::Worker("GDB worker session mismatch".into()));
        }
        let worker = self.worker(handle)?;
        match request {
            WorkerRequest::StartDebugSession { target, .. } => {
                worker.open(target)?;
                Ok(WorkerResponse::ok("GDB session started"))
            }
            WorkerRequest::EvalDebugCommand {
                operation_id,
                command,
                ..
            } => worker.execute(operation_id, command),
            WorkerRequest::CloseSession { .. } => {
                worker.close()?;
                Ok(WorkerResponse::ok("GDB session closed"))
            }
            _ => Ok(WorkerResponse::failed(
                "unsupported",
                "use GDB native commands through session.exec",
            )),
        }
    }

    fn interrupt_worker(
        &self,
        handle: &WorkerHandle,
        expected_epoch: u64,
    ) -> Result<WorkerControlResponse, ServiceError> {
        let worker = self.worker(handle)?;
        worker.interrupt_run(expected_epoch)
    }

    fn cancel_worker_operation(
        &self,
        handle: &WorkerHandle,
        session_id: &SessionRef,
        id: &OperationRef,
    ) -> Result<WorkerCancelOutcome, ServiceError> {
        let worker = self.worker(handle)?;
        if session_id != &worker.session_id {
            return Err(ServiceError::Worker("GDB worker session mismatch".into()));
        }
        worker.cancel(id)?;
        Ok(WorkerCancelOutcome::Notified)
    }

    fn close_worker(&self, handle: &WorkerHandle) -> Result<(), ServiceError> {
        let worker = self.worker(handle)?;
        worker.reap(false)?;
        self.workers.lock().unwrap().remove(&handle.worker_id);
        Ok(())
    }

    fn kill_worker(&self, handle: &WorkerHandle) -> Result<(), ServiceError> {
        let worker = self.worker(handle)?;
        worker.force_close()?;
        self.workers.lock().unwrap().remove(&handle.worker_id);
        Ok(())
    }
}

struct Gdb {
    session_id: SessionRef,
    pid: u32,
    child: Mutex<Child>,
    stdin: Mutex<ChildStdin>,
    control: Mutex<()>,
    reader: Mutex<Option<std::thread::JoinHandle<()>>>,
    shared: Arc<Shared>,
    artifact_dir: PathBuf,
    startup_timeout: Duration,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    connected: bool,
    token: u64,
    epoch: u64,
    group: Option<String>,
    target_pid: Option<u32>,
    ownership_pending: bool,
    owned: Option<ProcessInstance>,
    other_live_groups: std::collections::HashSet<String>,
    run_observation: u64,
    awaiting_run_event: bool,
    interrupted_epoch: Option<u64>,
    pending: HashMap<u64, Pending>,
    capture_token: Option<u64>,
    snapshot: WorkerSnapshot,
}

struct Pending {
    replies: mpsc::Sender<Reply>,
    capture: Option<(OperationRef, Capture)>,
    run_observation: u64,
    cancel_requested: bool,
}

struct Reply {
    class: String,
    fields: String,
    capture: Option<Capture>,
    cancel_requested: bool,
}

impl Reply {
    fn success(&self) -> bool {
        matches!(
            self.class.as_str(),
            "done" | "running" | "connected" | "exit"
        )
    }

    fn message(&self) -> String {
        gdb_mi::string_field(&self.fields, "msg")
            .map(|message| message.into_owned())
            .unwrap_or_else(|| format!("GDB reported {}", self.class))
    }

    fn check(self) -> Result<Self, ServiceError> {
        if self.success() {
            Ok(self)
        } else {
            Err(ServiceError::Worker(self.message()))
        }
    }
}

impl Gdb {
    fn spawn(request: WorkerCreateRequest) -> Result<Self, ServiceError> {
        let stream = OpenOptions::new()
            .create(true)
            .append(true)
            .open(request.artifact_dir.join("session-output.log"))?;
        let events = OpenOptions::new()
            .create(true)
            .append(true)
            .open(request.artifact_dir.join("engine-events.jsonl"))?;
        let mut command = Command::new("gdb");
        command
            .args(["--nx", "--quiet", "--interpreter=mi2"])
            .current_dir(&request.project_root)
            .env("SHELL", "/bin/sh")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stream.try_clone()?))
            .process_group(0);
        let mut child = command.spawn().map_err(|error| {
            ServiceError::Worker(format!("cannot start gdb from PATH: {error}"))
        })?;
        let pid = child.id();
        let stdin = child.stdin.take().expect("piped GDB stdin");
        let stdout = child.stdout.take().expect("piped GDB stdout");
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                connected: true,
                token: 0,
                epoch: 0,
                group: None,
                target_pid: None,
                ownership_pending: false,
                owned: None,
                other_live_groups: Default::default(),
                run_observation: 0,
                awaiting_run_event: false,
                interrupted_epoch: None,
                pending: HashMap::new(),
                capture_token: None,
                snapshot: WorkerSnapshot {
                    sequence: 0,
                    target_process: None,
                    target_state: TargetState::Unknown,
                    observed_at: Timestamp::now(),
                    context: json!({"target_control":true,"engine":{"state":"idle","backend":"gdb"}}),
                },
            }),
            changed: Condvar::new(),
        });
        let receiver = shared.clone();
        let reader = std::thread::spawn(move || receiver.consume(pid, stdout, stream, events));
        Ok(Self {
            session_id: request.session_id,
            pid,
            child: Mutex::new(child),
            stdin: Mutex::new(stdin),
            control: Mutex::new(()),
            reader: Mutex::new(Some(reader)),
            shared,
            artifact_dir: request.artifact_dir,
            startup_timeout: Duration::from_millis(request.startup_timeout_ms),
        })
    }

    fn open(&self, target: DebugTarget) -> Result<(), ServiceError> {
        let deadline = Instant::now() + self.startup_timeout;
        for setting in [
            "-gdb-set confirm off",
            "-gdb-set pagination off",
            "-gdb-set auto-load off",
            "-gdb-set mi-async on",
            "-gdb-set startup-with-shell on",
            "-gdb-set disable-randomization off",
            "-inferior-tty-set /dev/null",
        ] {
            self.setup_command(setting, deadline)?;
        }
        match target {
            DebugTarget::Launch { executable, args } => {
                let executable = executable.to_str().ok_or_else(|| {
                    ServiceError::Worker("GDB executable path must use UTF-8".into())
                })?;
                self.setup_command(
                    &format!("-file-exec-and-symbols {}", gdb_mi::quote(executable)),
                    deadline,
                )?;
                if !args.is_empty() {
                    if args.iter().any(|arg| arg.contains(['\0', '\r', '\n'])) {
                        return Err(ServiceError::Worker(
                            "GDB launch arguments must be single-line strings".into(),
                        ));
                    }
                    let args = args
                        .iter()
                        .map(|value| format!("'{}'", value.replace('\'', "'\\''")))
                        .collect::<Vec<_>>()
                        .join(" ");
                    // Quote each POSIX argument before quoting the MI command.
                    let command = gdb_mi::quote(&format!("set args {args}"));
                    self.setup_command(&format!("-interpreter-exec console {command}"), deadline)?;
                }
                self.shared.state.lock().unwrap().ownership_pending = true;
                self.setup_command("-exec-run", deadline)?;
                self.wait_state(deadline, |state| {
                    state.snapshot.target_state != TargetState::Unknown
                })?;
            }
            DebugTarget::Attach { pid, .. } => {
                self.setup_command(&format!("-target-attach {pid}"), deadline)?;
                self.wait_state(deadline, |state| {
                    state.snapshot.target_state == TargetState::Stopped
                })?;
            }
            _ => {
                return Err(ServiceError::Worker(
                    "GDB supports launch and attach targets".into(),
                ));
            }
        }
        Ok(())
    }

    fn setup_command(&self, command: &str, deadline: Instant) -> Result<(), ServiceError> {
        self.exchange(
            command,
            None,
            None,
            Some(deadline.saturating_duration_since(Instant::now())),
        )?
        .expect("setup has no run gate")
        .check()?;
        Ok(())
    }

    fn execute(
        &self,
        operation_id: OperationRef,
        command: String,
    ) -> Result<WorkerResponse, ServiceError> {
        let capture = Capture::new(&self.artifact_dir, &operation_id)?;
        let wire = format!("-interpreter-exec console {}", gdb_mi::quote(&command));
        let reply = self
            .exchange(&wire, Some((operation_id.clone(), capture)), None, None)?
            .expect("native exec has no run gate");
        let success = reply.success();
        let message = reply.message();
        let canceled = !success && reply.cancel_requested && message == "Quit";
        let capture = reply.capture.expect("native exec capture existed");
        Ok(capture.response(
            self.session_id.clone(),
            operation_id,
            command,
            success,
            canceled,
            message,
        ))
    }

    fn exchange(
        &self,
        command: &str,
        capture: Option<(OperationRef, Capture)>,
        epoch: Option<u64>,
        timeout: Option<Duration>,
    ) -> Result<Option<Reply>, ServiceError> {
        let (responses, token) = {
            // Keep gate checks and sending ordered against other MI writers.
            let mut input = self.stdin.lock().unwrap();
            let mut state = self.shared.state.lock().unwrap();
            if !state.connected {
                return Err(ServiceError::Worker("GDB/MI connection is closed".into()));
            }
            if let Some(epoch) = epoch {
                if state.epoch != epoch || state.snapshot.target_state != TargetState::Running {
                    return Ok(None);
                }
            }
            state.token += 1;
            let token = state.token;
            let (tx, rx) = mpsc::channel();
            if let Some((id, _)) = &capture {
                if state.capture_token.is_some() || state.awaiting_run_event {
                    return Err(ServiceError::Worker(
                        "GDB is already capturing a command".into(),
                    ));
                }
                state.capture_token = Some(token);
                state.snapshot.context["execution_start"] = json!({
                    "operation_id":id,
                    "observed_at":state.snapshot.observed_at,
                    "target_process":state.snapshot.target_process,
                    "context": {
                        "thread_id":state.snapshot.context["thread_id"],
                        "last_event":state.snapshot.context["last_event"],
                        "engine":state.snapshot.context["engine"],
                    },
                });
            }
            let run_observation = state.run_observation;
            state.pending.insert(
                token,
                Pending {
                    replies: tx,
                    capture,
                    run_observation,
                    cancel_requested: false,
                },
            );
            state.engine_state();
            drop(state);
            if let Err(error) = writeln!(input, "{token}{command}").and_then(|()| input.flush()) {
                self.shared.state.lock().unwrap().discard(token);
                return Err(error.into());
            }
            (rx, token)
        };
        let result = match timeout {
            Some(budget) => responses.recv_timeout(budget).map_err(|error| {
                let kind = match error {
                    mpsc::RecvTimeoutError::Timeout => std::io::ErrorKind::TimedOut,
                    mpsc::RecvTimeoutError::Disconnected => std::io::ErrorKind::BrokenPipe,
                };
                std::io::Error::new(kind, format!("GDB/MI reply unavailable: {error}"))
            }),
            None => responses.recv().map_err(|error| {
                std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    format!("GDB/MI reply unavailable: {error}"),
                )
            }),
        };
        match result {
            Ok(reply) => Ok(Some(reply)),
            Err(error) => {
                self.shared.state.lock().unwrap().discard(token);
                Err(error.into())
            }
        }
    }

    fn wait_state(
        &self,
        deadline: Instant,
        accept: impl Fn(&State) -> bool,
    ) -> Result<(), ServiceError> {
        let mut state = self.shared.state.lock().unwrap();
        while !accept(&state) {
            let budget = deadline.saturating_duration_since(Instant::now());
            if !state.connected || budget.is_zero() {
                return Err(ServiceError::Worker(
                    "GDB/MI did not report the target state".into(),
                ));
            }
            (state, _) = self.shared.changed.wait_timeout(state, budget).unwrap();
        }
        Ok(())
    }

    fn cancel(&self, id: &OperationRef) -> Result<(), ServiceError> {
        let mut state = self.shared.state.lock().unwrap();
        let token = state.capture_token;
        let matches = token
            .and_then(|token| state.pending.get(&token))
            .and_then(|pending| pending.capture.as_ref())
            .is_some_and(|(active, _)| active == id);
        if !matches
            || state.awaiting_run_event
            || state.snapshot.target_state == TargetState::Running
        {
            return Err(ServiceError::Worker(
                "GDB command is no longer cancelable; interrupt a running target separately".into(),
            ));
        }
        self.send_sigint()?;
        if let Some(pending) = token.and_then(|token| state.pending.get_mut(&token)) {
            pending.cancel_requested = true;
        }
        Ok(())
    }

    fn send_sigint(&self) -> Result<(), ServiceError> {
        // The unreaped debugger child cannot have a recycled PID.
        let mut child = self.child.lock().unwrap();
        if child.try_wait()?.is_some() {
            return Err(ServiceError::Worker("GDB process already exited".into()));
        }
        let status = Command::new("/bin/kill")
            .args(["-s", "INT", &self.pid.to_string()])
            .status()?;
        if !status.success() {
            return Err(ServiceError::Worker(
                "failed to signal the GDB process".into(),
            ));
        }
        Ok(())
    }

    fn interrupt_run(&self, epoch: u64) -> Result<WorkerControlResponse, ServiceError> {
        let _control = self.control.lock().unwrap();
        if self.shared.state.lock().unwrap().interrupted_epoch == Some(epoch) {
            return Ok(WorkerControlResponse {
                accepted: false,
                code: "interrupt_already_requested".into(),
                epoch: Some(epoch),
                native_hresult: None,
            });
        }
        let (accepted, code) = match self.exchange(
            "-exec-interrupt --all",
            None,
            Some(epoch),
            Some(MI_INTERRUPT_ACK),
        ) {
            Ok(Some(reply)) if reply.success() => (true, "interrupt_requested".into()),
            Ok(Some(reply)) => (false, reply.message()),
            Ok(None) => (false, "stale_execution".into()),
            Err(ServiceError::Io(error)) if error.kind() == std::io::ErrorKind::TimedOut => {
                // A foreground CLI command can stop GDB from reading MI until
                // the inferior stops. Signal only the pinned debugger child.
                let state = self.shared.state.lock().unwrap();
                if state.connected
                    && state.epoch == epoch
                    && state.snapshot.target_state == TargetState::Running
                    && state.other_live_groups.is_empty()
                {
                    self.send_sigint()?;
                    (true, "interrupt_requested_sigint".into())
                } else {
                    (false, "stale_execution".into())
                }
            }
            Err(error) => return Err(error),
        };
        if accepted {
            self.shared.state.lock().unwrap().interrupted_epoch = Some(epoch);
        }
        Ok(WorkerControlResponse {
            accepted,
            code,
            epoch: Some(epoch),
            native_hresult: None,
        })
    }

    fn close(&self) -> Result<(), ServiceError> {
        let deadline = Instant::now() + CONTROL_TIMEOUT;
        self.wait_state(deadline, |state| {
            !state.awaiting_run_event || !state.other_live_groups.is_empty()
        })?;
        let (target_state, epoch) = {
            let state = self.shared.state.lock().unwrap();
            state.check_closeable()?;
            (state.snapshot.target_state, state.epoch)
        };
        if target_state == TargetState::Running {
            self.interrupt_run(epoch)?;
            self.wait_state(deadline, |state| {
                state.snapshot.target_state != TargetState::Running
            })?;
        }
        let pid = {
            let state = self.shared.state.lock().unwrap();
            state.check_closeable()?;
            state.target_pid
        };
        if let Some(pid) = pid {
            self.setup_command(&format!("-target-detach {pid}"), deadline)?;
        }
        self.wait_state(deadline, |state| {
            state.target_pid.is_none() && state.other_live_groups.is_empty()
        })?;
        if pid.is_some() {
            self.shared.state.lock().unwrap().ownership_pending = false;
        }
        self.setup_command("-gdb-exit", deadline)
    }

    fn reap(&self, force: bool) -> Result<(), ServiceError> {
        let mut child = self.child.lock().unwrap();
        let deadline = Instant::now() + CONTROL_TIMEOUT;
        loop {
            if child.try_wait()?.is_some() {
                break;
            }
            if force {
                child.kill()?;
                child.wait()?;
                break;
            }
            if Instant::now() >= deadline {
                return Err(ServiceError::Worker("GDB did not exit after detach".into()));
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        drop(child);
        let mut reader = self.reader.lock().unwrap();
        while reader.as_ref().is_some_and(|thread| !thread.is_finished()) {
            if Instant::now() >= deadline {
                self.shared.state.lock().unwrap().snapshot.context["engine"]["event_gap"] =
                    json!(1);
                return Err(ServiceError::Worker(
                    "GDB exited before its output stream finished draining".into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        if let Some(thread) = reader.take() {
            thread
                .join()
                .map_err(|_| ServiceError::Worker("GDB output reader failed".into()))?;
        }
        Ok(())
    }

    fn force_close(&self) -> Result<(), ServiceError> {
        let owned = self.shared.state.lock().unwrap().owned.clone();
        if let Some(owned) = &owned {
            // Let GDB terminate only the original, still-bound launch. If it
            // cannot cooperate, reap the debugger and report any target left.
            let _ = self.stop_and_kill_owned(owned);
        }
        self.reap(true)?;
        let (ownership_pending, owned) = {
            let state = self.shared.state.lock().unwrap();
            (state.ownership_pending, state.owned.clone())
        };
        if ownership_pending {
            return Err(ServiceError::Worker(
                "GDB exited before the launched process could be identified".into(),
            ));
        }
        if let Some(owned) = owned {
            match crate::process_identity::inspect(owned.pid) {
                Ok(current) if current.same_instance(&owned) => {
                    return Err(ServiceError::Worker(
                        "GDB exited; the verified launched process remains alive".into(),
                    ));
                }
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(ServiceError::Worker(format!(
                        "GDB exited; launched process cleanup unconfirmed: {error}"
                    )));
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn stop_and_kill_owned(&self, owned: &ProcessInstance) -> Result<(), ServiceError> {
        let (state, epoch) = {
            let state = self.shared.state.lock().unwrap();
            if !state.has_bound_instance(owned) {
                return Ok(());
            }
            (state.snapshot.target_state, state.epoch)
        };
        let deadline = Instant::now() + CONTROL_TIMEOUT;
        if state == TargetState::Running {
            self.interrupt_run(epoch)?;
            self.wait_state(deadline, |state| {
                state.snapshot.target_state != TargetState::Running
            })?;
        }
        let stopped = {
            let state = self.shared.state.lock().unwrap();
            state.has_bound_instance(owned) && state.snapshot.target_state == TargetState::Stopped
        };
        if stopped {
            self.setup_command("-interpreter-exec console \"kill\"", deadline)?;
        }
        Ok(())
    }
}

impl Drop for Gdb {
    fn drop(&mut self) {
        let _ = self.reap(true);
    }
}

impl State {
    fn append_output(&mut self, text: &str, stream: &mut fs::File) {
        if let Some((_, capture)) = self
            .capture_token
            .and_then(|token| self.pending.get_mut(&token))
            .and_then(|pending| pending.capture.as_mut())
        {
            capture.write(text);
        }
        if stream.write_all(text.as_bytes()).is_err() {
            self.snapshot.context["output"]["error"] = json!(1);
        }
    }

    fn check_closeable(&self) -> Result<(), ServiceError> {
        if !self.connected || (self.ownership_pending && self.target_pid.is_none()) {
            return Err(ServiceError::Worker(
                "cannot confirm the GDB target for detach".into(),
            ));
        }
        if !self.other_live_groups.is_empty() {
            return Err(ServiceError::SessionBusy(
                "detach extra inferiors in GDB before closing this session".into(),
            ));
        }
        Ok(())
    }

    fn has_bound_instance(&self, expected: &ProcessInstance) -> bool {
        self.capture_token.is_none()
            && self.other_live_groups.is_empty()
            && self.target_pid == Some(expected.pid)
            && self
                .snapshot
                .target_process
                .as_ref()
                .is_some_and(|process| process.same_instance(expected))
    }

    fn discard(&mut self, token: u64) -> Option<Pending> {
        if self.capture_token == Some(token) {
            self.capture_token = None;
            self.engine_state();
        }
        self.pending.remove(&token)
    }

    fn engine_state(&mut self) {
        self.snapshot.context["engine"]["state"] = json!(if self.snapshot.target_state
            == TargetState::Running
            || self.awaiting_run_event
        {
            "waiting_for_event"
        } else if self.capture_token.is_some() {
            "executing"
        } else {
            "idle"
        });
        self.snapshot.context["engine"]["epoch"] = json!(self.epoch);
        self.snapshot.context["engine"]["active_operation_id"] = json!(
            self.capture_token
                .and_then(|token| self.pending.get(&token))
                .and_then(|pending| pending.capture.as_ref())
                .map(|(operation_id, _)| operation_id)
        );
    }

    fn observe(&mut self, debugger: u32, kind: u8, class: &str, fields: &str) -> Option<Value> {
        let get = |name| gdb_mi::string_field(fields, name);
        match (kind, class) {
            (b'=', "thread-group-added") => {
                if self.group.is_none() {
                    self.group = Some(get("id")?.into_owned());
                }
                return None;
            }
            (b'=', "thread-group-started") => {
                let group = get("id")?;
                let pid = get("pid")?.parse::<u32>().ok()?;
                let primary = self.group.get_or_insert_with(|| group.to_string());
                if primary.as_str() == group.as_ref() {
                    self.target_pid = Some(pid);
                } else {
                    self.other_live_groups.insert(group.into_owned());
                    self.snapshot.target_state = TargetState::Unknown;
                    self.awaiting_run_event = false;
                }
                self.snapshot.target_process = None;
            }
            (b'=', "thread-group-exited" | "thread-group-removed") => {
                let group = get("id")?;
                if self.group.as_deref() == Some(group.as_ref()) {
                    self.target_pid = None;
                    self.snapshot.target_state = if get("exit-code").is_some() {
                        self.ownership_pending = false;
                        TargetState::Exited
                    } else {
                        TargetState::Unknown
                    };
                    if class == "thread-group-removed" {
                        self.group = None;
                    }
                } else {
                    self.other_live_groups.remove(group.as_ref());
                }
                self.run_observation += 1;
                self.awaiting_run_event = false;
            }
            _ if !self.other_live_groups.is_empty() => return None,
            (b'*', "running") => {
                get("thread-id")?;
                if self.snapshot.target_state != TargetState::Running {
                    self.epoch += 1;
                }
                self.snapshot.target_state = TargetState::Running;
                self.run_observation += 1;
                self.awaiting_run_event = false;
            }
            (b'*', "stopped") => {
                let reason = get("reason");
                if reason.is_none() && get("thread-id").is_none() {
                    return None;
                }
                if reason.is_some_and(|reason| reason.starts_with("exited")) {
                    self.snapshot.target_state = TargetState::Exited;
                    self.ownership_pending = false;
                } else {
                    self.snapshot.target_state = TargetState::Stopped;
                }
                self.snapshot.context["thread_id"] = json!(get("thread-id"));
                self.run_observation += 1;
                self.awaiting_run_event = false;
            }
            _ => return None,
        }
        if self.snapshot.target_process.is_none() && self.other_live_groups.is_empty() {
            self.snapshot.target_process = self
                .target_pid
                .and_then(|pid| inspect_traced(pid, debugger));
        }
        if self.ownership_pending && self.snapshot.target_process.is_some() {
            self.owned = self.snapshot.target_process.clone();
            self.ownership_pending = false;
        }
        self.snapshot.context["history_process_confirmed"] =
            json!(self.snapshot.target_process.is_some());
        self.snapshot.context["target_control"] = json!(self.other_live_groups.is_empty());
        self.snapshot.sequence += 1;
        self.snapshot.observed_at = Timestamp::now();
        self.engine_state();
        let event = json!({
            "backend":"gdb", "event":class, "observed_at":self.snapshot.observed_at,
            "run_epoch":self.epoch, "target_state":self.snapshot.target_state, "thread_id":get("thread-id"),
            "reason":get("reason"), "signal_name":get("signal-name"), "signal_meaning":get("signal-meaning"),
            "exit_code":get("exit-code"), "stopped_threads":get("stopped-threads"),
            "pid":get("pid"), "thread_group":get("id"),
        });
        self.snapshot.context["last_event"] = event.clone();
        Some(event)
    }
}

fn inspect_traced(pid: u32, debugger: u32) -> Option<ProcessInstance> {
    let before = crate::process_identity::inspect(pid).ok()?;
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let tracer = status
        .lines()
        .find_map(|line| line.strip_prefix("TracerPid:"))?;
    let after = crate::process_identity::inspect(pid).ok()?;
    (tracer.trim().parse::<u32>().ok()? == debugger && before.same_instance(&after))
        .then_some(after)
}

impl Shared {
    fn consume(
        &self,
        debugger: u32,
        stdout: impl Read,
        mut stream: fs::File,
        mut events: fs::File,
    ) {
        let mut reader = BufReader::new(stdout);
        let mut input = Vec::new();
        loop {
            input.clear();
            match (&mut reader)
                .take(MAX_MI_LINE + 1)
                .read_until(b'\n', &mut input)
            {
                Ok(0) | Err(_) => break,
                Ok(_) if input.len() as u64 > MAX_MI_LINE => break,
                _ => {}
            }
            let line = String::from_utf8_lossy(&input);
            let mut state = self.state.lock().unwrap();
            match gdb_mi::parse(&line) {
                Record::Result {
                    token,
                    class,
                    fields,
                } => {
                    if let Some(pending) = state.discard(token) {
                        if class == "running"
                            && pending.run_observation == state.run_observation
                            && state.other_live_groups.is_empty()
                        {
                            state.awaiting_run_event = true;
                            state.engine_state();
                        }
                        let _ = pending.replies.send(Reply {
                            class: class.into(),
                            fields: fields.into(),
                            capture: pending.capture.map(|(_, capture)| capture),
                            cancel_requested: pending.cancel_requested,
                        });
                    }
                }
                Record::Stream(text) => state.append_output(&text, &mut stream),
                Record::Async {
                    kind,
                    class,
                    fields,
                } => {
                    if let Some(event) = state.observe(debugger, kind, class, fields) {
                        if serde_json::to_writer(&mut events, &event).is_err()
                            || events.write_all(b"\n").is_err()
                        {
                            state.snapshot.context["engine"]["event_gap"] = json!(1);
                        }
                        self.changed.notify_all();
                    }
                }
                Record::Other if line.trim() == "(gdb)" => {}
                Record::Other => state.append_output(&line, &mut stream),
            }
        }
        let mut state = self.state.lock().unwrap();
        state.connected = false;
        state.pending.clear();
        state.capture_token = None;
        state.awaiting_run_event = false;
        if state.snapshot.target_state != TargetState::Exited {
            state.snapshot.target_state = TargetState::Unknown;
        }
        state.engine_state();
        state.snapshot.context["engine"]["connection"] = json!("disconnected");
        self.changed.notify_all();
    }
}

struct Capture {
    path: PathBuf,
    part: PathBuf,
    file: fs::File,
    preview: String,
    preview_complete: bool,
    total_bytes: u64,
    error: Option<std::io::Error>,
}

impl Capture {
    fn new(root: &Path, id: &OperationRef) -> std::io::Result<Self> {
        let directory = root.join("raw");
        fs::create_dir_all(&directory)?;
        let path = directory.join(format!("{}.txt", id.id));
        let part = path.with_extension("txt.part");
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)?;
        Ok(Self {
            path,
            part,
            file,
            preview: String::new(),
            preview_complete: false,
            total_bytes: 0,
            error: None,
        })
    }

    fn write(&mut self, text: &str) {
        self.total_bytes += text.len() as u64;
        if self.error.is_none() {
            self.error = self.file.write_all(text.as_bytes()).err();
        }
        let remaining =
            dbgatlas_model::DEFAULT_INLINE_RESULT_BYTE_LIMIT.saturating_sub(self.preview.len());
        if !self.preview_complete && remaining > 0 {
            let part = dbgatlas_model::ResultPreview::utf8(text, remaining);
            self.preview.push_str(&part.value);
            self.preview_complete = part.truncated;
        }
    }

    fn response(
        self,
        sid: SessionRef,
        id: OperationRef,
        command: String,
        success: bool,
        canceled: bool,
        message: String,
    ) -> WorkerResponse {
        let mut writes = Vec::new();
        drop(self.file);
        let published = match self.error {
            Some(error) => Err(error),
            None => fs::rename(&self.part, &self.path),
        };
        if let Err(error) = published {
            let code = if success {
                "execution_succeeded_output_failed"
            } else {
                "execution_failed_output_failed"
            };
            return WorkerResponse::failed(code, format!("GDB output unavailable: {error}"));
        }
        writes.push(WorkerArtifactWrite {
            relative_path: session_relative_path(&sid, &format!("raw/{}.txt", id.id)),
            kind: "debug.raw_output".into(),
            role: Some(WorkerArtifactRole::FullResult),
            byte_len: self.total_bytes,
            description: Some("GDB console output".into()),
        });
        if !success {
            return WorkerResponse::Failed {
                code: if canceled {
                    "execution_canceled"
                } else {
                    "gdb_command_failed"
                }
                .into(),
                message,
                writes,
            };
        }
        WorkerResponse::DebugCommand {
            result: dbgatlas_debug::DebugCommandResult {
                session_id: sid,
                operation_id: None,
                command,
                result: dbgatlas_model::ResultPreview {
                    truncated: self.total_bytes > self.preview.len() as u64,
                    value: self.preview,
                    full_byte_len: self.total_bytes,
                    inline_byte_limit: dbgatlas_model::DEFAULT_INLINE_RESULT_BYTE_LIMIT as u64,
                },
                final_state: Some(DebugSessionState::Ready),
                warnings: Vec::new(),
                error: None,
            },
            writes,
        }
    }
}
