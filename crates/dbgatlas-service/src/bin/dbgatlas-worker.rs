#![cfg_attr(windows, windows_subsystem = "windows")]

use dbgatlas_dbgeng::DbgEngSession;
use dbgatlas_debug::{DebugCommandResult, DebugMemoryResult, DebugSessionState, DebugTarget};
use dbgatlas_model::{
    DEFAULT_INLINE_RESULT_BYTE_LIMIT, OperationRef, ResultPreview, SessionRef, Timestamp,
};
use dbgatlas_runtime::RuntimeConfig;
use dbgatlas_service::worker_tcp::{WORKER_HEARTBEAT, connect_worker_channel, read_jsonl_line};
use dbgatlas_worker_protocol::{
    WorkerArtifactRole, WorkerArtifactWrite, WorkerEnvelope, WorkerRequest, WorkerResponse,
    decode_jsonl, encode_jsonl,
};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

const LIFETIME_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(10);

#[path = "dbgatlas-worker/interaction.rs"]
mod interaction;

fn main() {
    if let Err(error) = run() {
        eprintln!("dbgatlas-worker error: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut special = std::env::args_os().skip(1);
    if special.next().as_deref() == Some(std::ffi::OsStr::new("--cleanup-recording")) {
        let directory = special
            .next()
            .ok_or("missing recording cleanup directory")?;
        dbgatlas_service::recover_recording_resources(Path::new(&directory))?;
        return Ok(());
    }
    let args = WorkerArgs::parse()?;
    let [commands_port, control_port, lifetime_port] = args.worker_ports;
    let deadline = Instant::now() + LIFETIME_WATCHDOG_TIMEOUT;
    let commands = connect_worker_channel(commands_port, args.service_pid, deadline)?;
    let control = connect_worker_channel(control_port, args.service_pid, deadline)?;
    let lifetime = connect_worker_channel(lifetime_port, args.service_pid, deadline)?;
    lifetime.set_read_timeout(Some(LIFETIME_WATCHDOG_TIMEOUT))?;
    let ownership_file = std::sync::Arc::new(std::sync::Mutex::new(None));
    let _watchdog = start_lifetime_watchdog(lifetime, ownership_file.clone());
    let mut state = WorkerState::new(args.session_id.clone(), args.dbgeng_dirs.clone());
    state.ownership_file = ownership_file;
    interaction::run(args, state, commands, control)
}

#[derive(Debug)]
struct WorkerArgs {
    worker_ports: [u16; 3],
    service_pid: u32,
    session_id: String,
    dbgeng_dirs: Vec<PathBuf>,
}

impl WorkerArgs {
    fn parse() -> Result<Self, String> {
        Self::parse_from(std::env::args().skip(1))
    }

    fn parse_from<I>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = String>,
    {
        let mut args = args.into_iter();
        let mut worker_ports = None;
        let mut service_pid = None;
        let mut session_id = None;
        let mut dbgeng_dirs = Vec::new();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--worker-ports" => {
                    let ports = args.next().ok_or("missing --worker-ports value")?;
                    let parsed = ports
                        .split(',')
                        .map(str::parse::<std::num::NonZeroU16>)
                        .map(|port| port.map(std::num::NonZeroU16::get))
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|_| "invalid --worker-ports")?;
                    worker_ports = Some(
                        parsed
                            .try_into()
                            .map_err(|_| "expected three --worker-ports")?,
                    );
                }
                "--service-pid" => {
                    service_pid = Some(
                        args.next()
                            .ok_or("missing --service-pid value")?
                            .parse()
                            .map_err(|_| "invalid --service-pid")?,
                    );
                }
                "--session-id" => session_id = args.next(),
                "--dbgeng-dir" => {
                    dbgeng_dirs.push(
                        args.next()
                            .map(PathBuf::from)
                            .ok_or_else(|| "missing --dbgeng-dir value".to_string())?,
                    );
                }
                other => return Err(format!("unsupported argument `{other}`")),
            }
        }
        Ok(Self {
            worker_ports: worker_ports.ok_or("missing --worker-ports")?,
            service_pid: service_pid
                .filter(|pid| *pid > 0)
                .ok_or("missing or zero --service-pid")?,
            session_id: session_id.ok_or_else(|| "missing --session-id".to_string())?,
            dbgeng_dirs,
        })
    }
}

fn start_lifetime_watchdog(
    mut stream: TcpStream,
    ownership_file: std::sync::Arc<std::sync::Mutex<Option<PathBuf>>>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut heartbeat = [0];
        while stream.read_exact(&mut heartbeat).is_ok() && heartbeat[0] == WORKER_HEARTBEAT {}
        if let Ok(path) = ownership_file.lock() {
            if let Some(path) = path.as_ref() {
                let _ = dbgatlas_service::process_identity::cleanup(path);
                if let Some(directory) = path.parent() {
                    let _ = dbgatlas_service::recover_recording_resources(directory);
                }
            }
        }
        std::process::exit(0);
    })
}

struct WorkerState {
    interaction: std::sync::Arc<std::sync::Mutex<interaction::Shared>>,
    recording: Option<dbgatlas_service::RecordingExecutor>,
    ownership_file: std::sync::Arc<std::sync::Mutex<Option<PathBuf>>>,
    file_target: bool,
    history_file_sha256: Option<String>,
    kdnet_target: bool,
    kdnet_wait_failed: bool,
    observation_only: bool,
    normal_exit: bool,
    expected_session_id: String,
    dbgeng_dirs: Vec<PathBuf>,
    session: Option<DbgEngSession>,
}

impl Drop for WorkerState {
    fn drop(&mut self) {
        if self.normal_exit {
            return;
        }
        // Detach before waiting for owned targets to exit: a pending debug event can otherwise hold termination.
        self.session.take();
        if let Ok(path) = self.ownership_file.lock() {
            if let Some(path) = path.as_ref() {
                if let Err(error) = dbgatlas_service::process_identity::cleanup(path) {
                    eprintln!("abnormal worker cleanup: {error}");
                }
                if let Some(directory) = path.parent() {
                    if let Err(error) = dbgatlas_service::recover_recording_resources(directory) {
                        eprintln!("abnormal recording cleanup: {error}");
                    }
                }
            }
        }
    }
}

impl WorkerState {
    fn new(expected_session_id: String, mut dbgeng_dirs: Vec<PathBuf>) -> Self {
        if dbgeng_dirs.is_empty() {
            dbgeng_dirs = RuntimeConfig::default()
                .resolve_tool_paths()
                .dbgeng_candidates
                .into_iter()
                .map(|location| location.dir)
                .collect();
        }
        Self {
            interaction: std::sync::Arc::new(std::sync::Mutex::new(interaction::Shared::default())),
            recording: None,
            ownership_file: std::sync::Arc::new(std::sync::Mutex::new(None)),
            file_target: false,
            history_file_sha256: None,
            kdnet_target: false,
            kdnet_wait_failed: false,
            observation_only: false,
            normal_exit: false,
            expected_session_id,
            dbgeng_dirs,
            session: None,
        }
    }

    fn handle_request(&mut self, request: WorkerRequest) -> WorkerResponse {
        if request.session_id().id.as_str() != self.expected_session_id {
            return WorkerResponse::failed(
                "session_mismatch",
                format!(
                    "worker session is {}, request was for {}",
                    self.expected_session_id,
                    request.session_id().id.as_str()
                ),
            );
        }

        match request {
            WorkerRequest::Recording {
                session_id,
                operation_id,
                action,
                params,
                ttd_dir,
            } => {
                if self.session.is_some() {
                    return WorkerResponse::failed(
                        "backend_mismatch",
                        "worker already bound to debug",
                    );
                }
                if let Some(root) = params
                    .get("project_root")
                    .and_then(serde_json::Value::as_str)
                {
                    *self.ownership_file.lock().unwrap() = Some(
                        PathBuf::from(root)
                            .join("dbgatlas/artifacts/recordings")
                            .join(session_id.id.as_str())
                            .join("owned-processes.json"),
                    );
                }
                let executor = self.recording.get_or_insert_with(|| {
                    dbgatlas_service::RecordingExecutor::new(session_id, ttd_dir)
                });
                executor.execute(operation_id, &action, params)
            }
            WorkerRequest::StartDebugSession {
                target,
                artifact_dir,
                kdnet_attach_timeout_ms,
                ..
            } => self.start_session(target, &artifact_dir, kdnet_attach_timeout_ms),
            WorkerRequest::EvalDebugCommand {
                session_id,
                operation_id,
                command,
                artifact_dir,
            } => self.with_session(|session| {
                let raw_path = artifact_dir
                    .join("raw")
                    .join(format!("{}.txt", operation_id.id.as_str()));
                let captured = session
                    .execute_to_artifact(&command, &raw_path, DEFAULT_INLINE_RESULT_BYTE_LIMIT)
                    .map_err(std::io::Error::other)?;
                Ok(write_captured_command_response(
                    session_id,
                    operation_id,
                    command,
                    captured,
                    &artifact_dir,
                    "debug raw command output",
                ))
            }),
            WorkerRequest::AddSymbols {
                session_id,
                operation_id,
                symbol_path,
                reload,
                artifact_dir,
            } => self.with_session(|session| {
                let raw_path = artifact_dir
                    .join("raw")
                    .join(format!("{}.txt", operation_id.id.as_str()));
                let captured = session
                    .add_symbols_to_artifact(
                        &symbol_path,
                        reload,
                        &raw_path,
                        DEFAULT_INLINE_RESULT_BYTE_LIMIT,
                    )
                    .map_err(std::io::Error::other)?;
                let command = if reload {
                    format!("add_symbols {symbol_path} --reload")
                } else {
                    format!("add_symbols {symbol_path}")
                };
                Ok(write_captured_command_response(
                    session_id,
                    operation_id,
                    command,
                    captured,
                    &artifact_dir,
                    "debug add_symbols output",
                ))
            }),
            WorkerRequest::ReadMemory {
                session_id,
                operation_id,
                address,
                length,
                artifact_dir,
            } => self.with_session(|session| {
                let length = u32::try_from(length).map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "memory read length exceeds u32",
                    )
                })?;
                let bytes = session
                    .read_memory(address, length)
                    .map_err(std::io::Error::other)?;
                write_memory_response(
                    session_id,
                    operation_id,
                    address,
                    length,
                    bytes,
                    &artifact_dir,
                )
            }),
            WorkerRequest::CloseSession { .. } => {
                if let Ok(path) = self.ownership_file.lock() {
                    if let Some(path) = path.as_ref() {
                        if let Err(error) =
                            dbgatlas_service::process_identity::release_targets(path)
                        {
                            return WorkerResponse::failed(
                                "target_release_failed",
                                error.to_string(),
                            );
                        }
                    }
                }
                if let Some(session) = self.session.as_mut() {
                    if let Err(error) = session.close() {
                        return WorkerResponse::failed("detach_failed", error.to_string());
                    }
                }
                self.session = None;
                self.normal_exit = true;
                WorkerResponse::ok("debug session closed")
            }
            WorkerRequest::KillSession { .. } => {
                self.session = None;
                WorkerResponse::ok("debug session killed")
            }
            WorkerRequest::CancelOperation { .. } => WorkerResponse::failed(
                "control_channel_required",
                "cancellation requires the independent control channel",
            ),
        }
    }

    fn snapshot(&self) -> Option<dbgatlas_worker_protocol::WorkerSnapshot> {
        let session = self.session.as_ref()?;
        let engine = session.engine_state().ok()?;
        let (status, pid) = (engine.target_state, engine.process_id);
        if status == 3 && !self.kdnet_target {
            if let Ok(path) = self.ownership_file.lock() {
                if let Some(path) = path.as_ref() {
                    let _ = dbgatlas_service::process_identity::release_targets(path);
                }
            }
        }
        use dbgatlas_model::TargetState;
        let process_instance = if !self.file_target && !self.kdnet_target && pid != 0 {
            session.process_instance().ok().flatten()
        } else {
            None
        }
        .filter(|(actual, _)| *actual == pid)
        .map(|(_, creation_time)| dbgatlas_model::ProcessInstance {
            environment_id: "local".into(),
            pid,
            creation_time_100ns: Some(creation_time),
            linux_start: None,
        });
        let mut context = serde_json::json!({
            "thread_id": engine.thread_id,
            "frame_index": engine.frame_index,
            "target_control": !self.observation_only && !self.file_target && (!self.kdnet_wait_failed || status == 1),
        });
        if let Some(sha256) = &self.history_file_sha256 {
            context["history_file_sha256"] = serde_json::json!(sha256);
        }
        if process_instance.is_some() {
            context["history_process_confirmed"] = serde_json::json!(true);
        }
        if self.kdnet_target {
            context["kdnet_connection"] = serde_json::json!(match status {
                3 => "disconnected",
                _ if self.kdnet_wait_failed => "unknown",
                _ => "connected",
            });
        }
        Some(dbgatlas_worker_protocol::WorkerSnapshot {
            sequence: 0,
            target_process: if self.file_target || self.kdnet_target || pid == 0 {
                None
            } else {
                process_instance.or_else(|| dbgatlas_service::process_identity::inspect(pid).ok())
            },
            target_state: if self.file_target {
                TargetState::Offline
            } else if self.observation_only || self.kdnet_wait_failed {
                TargetState::Unknown
            } else {
                match status {
                    1 => TargetState::Running,
                    2 => TargetState::Stopped,
                    _ => TargetState::Unknown,
                }
            },
            observed_at: Timestamp::now(),
            context,
        })
    }

    fn start_session(
        &mut self,
        target: DebugTarget,
        artifact_dir: &Path,
        kdnet_attach_timeout_ms: Option<u32>,
    ) -> WorkerResponse {
        if self.session.is_some() || self.recording.is_some() {
            return WorkerResponse::failed("already_open", "worker is already bound");
        }
        self.file_target = matches!(target, DebugTarget::File { .. });
        self.kdnet_target = matches!(target, DebugTarget::Kdnet(_));
        self.observation_only = matches!(
            target,
            DebugTarget::Attach {
                mode: dbgatlas_debug::AttachMode::Noninvasive,
                ..
            }
        );
        let created = matches!(target, DebugTarget::Launch { .. });
        let ownership_path = artifact_dir.join("owned-processes.json");
        *self.ownership_file.lock().unwrap() = Some(ownership_path.clone());
        if created {
            if let Err(error) = dbgatlas_worker_protocol::write_atomic_bytes(
                &artifact_dir.join("unconfirmed-launch.json"),
                b"{\"ownership\":\"unconfirmed\"}",
            ) {
                return WorkerResponse::failed("launch_intent_failed", error.to_string());
            }
        }
        let opened = match target {
            DebugTarget::File { path } => self.open_file(&path),
            DebugTarget::Attach { pid, mode } => DbgEngSession::attach_mode_with_runtimes(
                pid,
                mode == dbgatlas_debug::AttachMode::Invasive,
                &self.dbgeng_dirs,
            ),
            DebugTarget::Launch { executable, args } => {
                DbgEngSession::launch_with_runtimes(executable, &args, &self.dbgeng_dirs)
            }
            DebugTarget::Kdnet(target) => DbgEngSession::open_kdnet(
                target.port,
                &target.key_file,
                kdnet_attach_timeout_ms.unwrap_or(60_000),
                &self.dbgeng_dirs,
            ),
        };

        match opened {
            Ok(session) => {
                if created {
                    let result = session
                        .state()
                        .map_err(|e| e.to_string())
                        .and_then(|(_, pid)| {
                            dbgatlas_service::process_identity::register(
                                &ownership_path,
                                pid,
                                "target",
                            )
                            .map_err(|e| e.to_string())
                        });
                    if let Err(error) = result {
                        return WorkerResponse::failed("ownership_registration_failed", error);
                    }
                    if let Err(error) =
                        std::fs::remove_file(artifact_dir.join("unconfirmed-launch.json"))
                    {
                        return WorkerResponse::failed(
                            "ownership_commit_failed",
                            error.to_string(),
                        );
                    }
                    if let Err(error) = session.commit_launch() {
                        return WorkerResponse::failed("launch_commit_failed", error.to_string());
                    }
                }
                match session.enable_interaction(&artifact_dir.join("session-output.log")) {
                    Ok(control) => {
                        let mut interaction = self.interaction.lock().unwrap();
                        interaction.control = Some(control);
                        interaction.artifact_dir = Some(artifact_dir.to_path_buf());
                    }
                    Err(error) => {
                        return WorkerResponse::failed(
                            "interaction_setup_failed",
                            error.to_string(),
                        );
                    }
                }
                self.session = Some(session);
                let writes = write_session_event(artifact_dir, &self.expected_session_id, "ready")
                    .map(|write| vec![write])
                    .unwrap_or_default();
                WorkerResponse::ok_with_writes("debug session started", writes)
            }
            Err(error) => WorkerResponse::failed("start_failed", error.to_string()),
        }
    }

    fn open_file(&mut self, path: &Path) -> Result<DbgEngSession, dbgatlas_dbgeng::DbgEngError> {
        #[cfg(windows)]
        if let Ok(file) = open_history_input(path) {
            if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("run"))
            {
                if let Ok(input) = reopen_debug_input(&file) {
                    if let Ok(session) = DbgEngSession::open_input_with_runtimes(
                        path,
                        Some(&input),
                        &self.dbgeng_dirs,
                    ) {
                        self.history_file_sha256 = history_input_digest(file).ok();
                        return Ok(session);
                    }
                }
            }
            if let Ok(session) = DbgEngSession::open_file_with_runtimes(path, &self.dbgeng_dirs) {
                if session.matches_input_file(&file).unwrap_or(false) {
                    self.history_file_sha256 = history_input_digest(file).ok();
                }
                return Ok(session);
            }
            // Restore the ordinary open if the read guard prevented access.
        }
        DbgEngSession::open_file_with_runtimes(path, &self.dbgeng_dirs)
    }

    fn with_session<F>(&mut self, f: F) -> WorkerResponse
    where
        F: FnOnce(&DbgEngSession) -> Result<WorkerResponse, std::io::Error>,
    {
        let Some(session) = self.session.as_ref() else {
            return WorkerResponse::failed("session_not_started", "debug session has not started");
        };
        match f(session) {
            Ok(response) => response,
            Err(error) => {
                let code = match error
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<dbgatlas_dbgeng::DbgEngError>())
                {
                    Some(dbgatlas_dbgeng::DbgEngError::OutputAfterExecution(_))
                    | Some(dbgatlas_dbgeng::DbgEngError::Native { status: 501, .. }) => {
                        "execution_succeeded_output_failed"
                    }
                    Some(dbgatlas_dbgeng::DbgEngError::Native { status: 502, .. }) => {
                        "execution_failed_output_failed"
                    }
                    _ => "operation_failed",
                };
                WorkerResponse::failed(code, error.to_string())
            }
        }
    }
}

// Keep the input stable while DbgEng opens it and the worker hashes it. A
// sharing conflict leaves the usual debug open path available without evidence.
#[cfg(windows)]
fn open_history_input(path: &Path) -> std::io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("expected a regular debug input file"));
    }
    Ok(file)
}

#[cfg(windows)]
fn reopen_debug_input(file: &fs::File) -> std::io::Result<fs::File> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, ReOpenFile};

    // Give the debugger a separate file position on the same kernel file.
    let handle = unsafe { ReOpenFile(file.as_raw_handle(), GENERIC_READ, FILE_SHARE_READ, 0) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { fs::File::from_raw_handle(handle) })
}

#[cfg(windows)]
fn history_input_digest(mut file: fs::File) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn append_command_transcript(path: &Path, raw_path: &Path, command: &str) -> std::io::Result<u64> {
    let mut transcript = OpenOptions::new().create(true).append(true).open(path)?;
    let prefix = format!("> {}\n", command);
    transcript.write_all(prefix.as_bytes())?;
    let copied = std::io::copy(&mut fs::File::open(raw_path)?, &mut transcript)?;
    transcript.write_all(b"\n")?;
    Ok(prefix.len() as u64 + copied + 1)
}

fn write_captured_command_response(
    session_id: SessionRef,
    operation_id: OperationRef,
    command: String,
    captured: dbgatlas_dbgeng::ArtifactCommandOutput,
    artifact_dir: &Path,
    description: &str,
) -> WorkerResponse {
    let raw_relative_path = session_relative_path(
        &session_id,
        &format!("raw/{}.txt", operation_id.id.as_str()),
    );
    let transcript_relative_path = session_relative_path(&session_id, "transcript.log");
    let events_relative_path = session_relative_path(&session_id, "events.jsonl");
    let raw_path = artifact_dir
        .join("raw")
        .join(format!("{}.txt", operation_id.id.as_str()));
    let transcript_path = artifact_dir.join("transcript.log");
    let events_path = artifact_dir.join("events.jsonl");
    // The raw file has already been published by DbgEng. Report each completed
    // write even if a later session log cannot be appended.
    let mut writes = vec![WorkerArtifactWrite {
        relative_path: raw_relative_path,
        kind: "debug.raw_output".to_string(),
        role: Some(WorkerArtifactRole::FullResult),
        byte_len: captured.full_byte_len,
        description: Some(description.to_string()),
    }];
    let transcript_len = match append_command_transcript(&transcript_path, &raw_path, &command) {
        Ok(len) => len,
        Err(error) => {
            return WorkerResponse::Failed {
                code: "execution_succeeded_output_failed".into(),
                message: format!("{}: {error}", transcript_path.display()),
                writes,
            };
        }
    };
    writes.push(WorkerArtifactWrite {
        relative_path: transcript_relative_path,
        kind: "debug.transcript".to_string(),
        role: None,
        byte_len: transcript_len,
        description: Some("debug session transcript".to_string()),
    });
    if let Err(error) = append_event(
        &events_path,
        &serde_json::json!({
            "event": "output",
            "session_id": session_id,
            "operation_id": operation_id,
            "command": command,
            "timestamp": Timestamp::now(),
            "byte_len": captured.full_byte_len,
        }),
    ) {
        return WorkerResponse::Failed {
            code: "execution_succeeded_output_failed".into(),
            message: format!("{}: {error}", events_path.display()),
            writes,
        };
    }
    writes.push(WorkerArtifactWrite {
        relative_path: events_relative_path,
        kind: "debug.events".to_string(),
        role: None,
        byte_len: captured.full_byte_len,
        description: Some("debug session events".to_string()),
    });
    let bounded = ResultPreview::utf8(&captured.preview, DEFAULT_INLINE_RESULT_BYTE_LIMIT);
    let preview_byte_len = bounded.value.len() as u64;
    let preview = ResultPreview {
        value: bounded.value,
        truncated: captured.truncated || captured.full_byte_len > preview_byte_len,
        full_byte_len: captured.full_byte_len,
        inline_byte_limit: captured.inline_byte_limit,
    };
    WorkerResponse::DebugCommand {
        result: DebugCommandResult {
            session_id,
            operation_id: None,
            command,
            result: preview,
            final_state: Some(DebugSessionState::Ready),
            warnings: Vec::new(),
            error: None,
        },
        writes,
    }
}

fn write_memory_response(
    session_id: SessionRef,
    operation_id: OperationRef,
    address: u64,
    requested_length: u32,
    bytes: Vec<u8>,
    artifact_dir: &Path,
) -> Result<WorkerResponse, std::io::Error> {
    let relative_path = session_relative_path(
        &session_id,
        &format!("memory/{}.bin", operation_id.id.as_str()),
    );
    let memory_path = artifact_dir
        .join("memory")
        .join(format!("{}.bin", operation_id.id.as_str()));
    if let Some(parent) = memory_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&memory_path, &bytes)?;

    Ok(WorkerResponse::DebugMemory {
        result: DebugMemoryResult {
            session_id,
            operation_id: None,
            address,
            requested_length: requested_length as u64,
            bytes_read: bytes.len() as u64,
            memory: None,
            warnings: Vec::new(),
            error: None,
        },
        writes: vec![WorkerArtifactWrite {
            relative_path,
            kind: "debug.memory".to_string(),
            role: None,
            byte_len: bytes.len() as u64,
            description: Some("debug memory read".to_string()),
        }],
    })
}

fn write_session_event(
    artifact_dir: &Path,
    session_id: &str,
    state: &str,
) -> Result<WorkerArtifactWrite, std::io::Error> {
    let events_path = artifact_dir.join("events.jsonl");
    append_event(
        &events_path,
        &serde_json::json!({
            "event": "state_changed",
            "session_id": { "id": session_id },
            "state": state,
            "timestamp": Timestamp::now(),
        }),
    )?;
    Ok(WorkerArtifactWrite {
        relative_path: PathBuf::from("artifacts")
            .join("sessions")
            .join(session_id)
            .join("events.jsonl"),
        kind: "debug.events".to_string(),
        role: None,
        byte_len: 0,
        description: Some("debug session events".to_string()),
    })
}

fn session_relative_path(session_id: &SessionRef, suffix: &str) -> PathBuf {
    PathBuf::from("artifacts")
        .join("sessions")
        .join(session_id.id.as_str())
        .join(suffix)
}

fn append_event(path: &Path, event: &serde_json::Value) -> Result<(), std::io::Error> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    serde_json::to_writer(&mut file, event)?;
    file.write_all(b"\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbgatlas_model::Id;

    fn session_ref(id: &str) -> SessionRef {
        SessionRef::new(Id::new(id).unwrap())
    }

    #[test]
    fn worker_rejects_session_mismatch() {
        let mut state = WorkerState::new("session-expected".to_string(), Vec::new());
        let response = state.handle_request(WorkerRequest::CloseSession {
            session_id: session_ref("session-other"),
        });

        match response {
            WorkerResponse::Failed { code, message, .. } => {
                assert_eq!(code, "session_mismatch");
                assert!(message.contains("session-expected"));
            }
            other => panic!("expected failed response, got {other:?}"),
        }
    }
}
