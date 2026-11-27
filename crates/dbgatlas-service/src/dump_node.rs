//! Node-local worker ownership for operator-provisioned minidumps.
use crate::dump_protocol::{Action, MAX_OUTPUT, Outcome, Request};
use crate::{
    ProcessWorkerSupervisor, ServiceCapabilities, WorkerCreateRequest, WorkerHandle,
    WorkerSupervisor,
};
use dbgatlas_debug::DebugTarget;
use dbgatlas_worker_protocol::{WorkerRequest, WorkerResponse};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    time::Duration,
};

struct Session {
    worker: WorkerHandle,
    scratch: tempfile::TempDir,
}

pub(crate) struct DumpNode {
    supervisor: ProcessWorkerSupervisor,
    inputs: PathBuf,
    sessions: HashMap<String, Session>,
    dbgeng_dirs: Vec<PathBuf>,
}
pub(crate) fn dump_path(inputs: &Path, file: &str) -> io::Result<PathBuf> {
    if !crate::dump_protocol::valid_file(file) {
        return Err(io::Error::other("invalid dump name"));
    }
    let root = inputs.canonicalize()?;
    if root
        != inputs
            .parent()
            .ok_or_else(|| io::Error::other("inputs directory missing parent"))?
            .canonicalize()?
            .join("inputs")
    {
        return Err(io::Error::other("inputs directory is redirected"));
    }
    let path = root.join(file).canonicalize()?;
    if path.parent() != Some(root.as_path()) {
        return Err(io::Error::other("dump is outside inputs"));
    }
    let mut signature = [0; 4];
    fs::File::open(&path)?.read_exact(&mut signature)?;
    if &signature != b"MDMP" {
        return Err(io::Error::other("expected a Windows minidump"));
    }
    Ok(path)
}
impl DumpNode {
    pub(crate) fn new(dir: &Path) -> io::Result<Self> {
        let supervisor =
            ProcessWorkerSupervisor::new_with_worker_exe(dir.join("dbgatlas-worker.exe"))
                .map_err(io::Error::other)?;
        let mut dbgeng_dirs =
            ServiceCapabilities::from_runtime_config(&Default::default()).dbgeng_dirs;
        if dir.join("dbgeng/dbgeng.dll").is_file() {
            dbgeng_dirs.insert(0, dir.join("dbgeng"))
        }
        Ok(Self {
            supervisor,
            inputs: dir.join("inputs"),
            sessions: HashMap::new(),
            dbgeng_dirs,
        })
    }
    pub(crate) fn run(&mut self, req: &Request) -> Outcome {
        if !req.valid() {
            return Outcome::Failed {
                message: "invalid dump request".into(),
            };
        }
        self.execute(req).unwrap_or_else(|err| Outcome::Failed {
            message: err.to_string(),
        })
    }
    fn execute(&mut self, req: &Request) -> Result<Outcome, Box<dyn std::error::Error>> {
        let sid = &req.session_id;
        let key = sid.id.as_str();
        let timeout = Duration::from_secs(120);
        match &req.action {
            Action::Open { file } => {
                if self.sessions.len() >= 8 || self.sessions.contains_key(key) {
                    return Err("node dump session limit or duplicate session".into());
                }
                let path = dump_path(&self.inputs, file)?;
                let scratch = tempfile::Builder::new()
                    .prefix("dbgatlas-dump-")
                    .tempdir()?;
                let dir = scratch.path().join("artifacts/sessions").join(key);
                fs::create_dir_all(dir.join("raw"))?;
                let worker = self.supervisor.create_worker(WorkerCreateRequest {
                    session_id: sid.clone(),
                    project_root: scratch.path().into(),
                    internal_workspace_root: scratch.path().into(),
                    artifact_dir: dir.clone(),
                    startup_timeout_ms: 10_000,
                    dbgeng_dirs: self.dbgeng_dirs.clone(),
                    identity: None,
                })?;
                let started = self.supervisor.request_worker_with_timeout(
                    &worker,
                    WorkerRequest::StartDebugSession {
                        session_id: sid.clone(),
                        target: DebugTarget::File { path },
                        kdnet_attach_timeout_ms: None,
                        artifact_dir: dir,
                    },
                    timeout,
                );
                let result = match started {
                    Ok(WorkerResponse::Ok { .. }) => self
                        .supervisor
                        .process_instance(&worker)
                        .ok_or_else(|| "cannot identify dump worker".to_string()),
                    Ok(WorkerResponse::Failed { message, .. }) => Err(message),
                    Err(e) => Err(e.to_string()),
                    _ => Err("unexpected worker response opening dump".into()),
                };
                let process = match result {
                    Ok(p) => p,
                    Err(e) => {
                        self.supervisor.kill_worker(&worker)?;
                        return Err(e.into());
                    }
                };
                let worker_id = worker.worker_id.clone();
                let file_sha256 = self.supervisor.snapshot(&worker).and_then(|snapshot| {
                    snapshot.context["history_file_sha256"]
                        .as_str()
                        .map(str::to_owned)
                });
                self.sessions
                    .insert(key.into(), Session { worker, scratch });
                Ok(Outcome::Opened {
                    worker_id,
                    process,
                    file_sha256,
                })
            }
            Action::Inspect { view } => {
                let session = self.sessions.get(key).ok_or("dump session is not open")?;
                let dir = session.scratch.path().join("artifacts/sessions").join(key);
                let response = self.supervisor.request_worker_with_timeout(
                    &session.worker,
                    WorkerRequest::EvalDebugCommand {
                        session_id: sid.clone(),
                        operation_id: req.execution_id.clone(),
                        command: view.command().into(),
                        artifact_dir: dir.clone(),
                    },
                    timeout,
                );
                match response {
                    Ok(WorkerResponse::DebugCommand { .. }) => {}
                    Ok(WorkerResponse::Failed { message, .. }) => return Err(message.into()),
                    Err(e) => {
                        return Ok(Outcome::Unknown {
                            message: e.to_string(),
                        });
                    }
                    _ => return Err("unexpected diagnostic response".into()),
                }
                let read_output = (|| -> Result<Outcome, Box<dyn std::error::Error>> {
                    let mut bytes = Vec::new();
                    fs::File::open(dir.join("raw").join(format!("{}.txt", req.execution_id.id)))?
                        .take(MAX_OUTPUT as u64 + 1)
                        .read_to_end(&mut bytes)?;
                    if bytes.len() > MAX_OUTPUT {
                        return Err("diagnostic output exceeds transfer limit".into());
                    }
                    let sha256 = format!("{:x}", Sha256::digest(&bytes));
                    Ok(Outcome::Output {
                        text: String::from_utf8(bytes)?,
                        sha256,
                    })
                })();
                Ok(read_output.unwrap_or_else(|e| Outcome::OutputUnavailable {
                    message: e.to_string(),
                }))
            }
            Action::Close => {
                if let Some(s) = self.sessions.get(key) {
                    let closed = self.supervisor.request_worker_with_timeout(
                        &s.worker,
                        WorkerRequest::CloseSession {
                            session_id: sid.clone(),
                        },
                        timeout,
                    );
                    if !matches!(closed, Ok(WorkerResponse::Ok { .. }))
                        || self.supervisor.close_worker(&s.worker).is_err()
                    {
                        self.supervisor.kill_worker(&s.worker)?;
                    }
                    self.sessions.remove(key);
                }
                Ok(Outcome::Closed)
            }
            _ => Err("native debugging is disabled on this node".into()),
        }
    }
    pub(crate) fn reset(&mut self) {
        self.sessions
            .retain(|_, s| self.supervisor.kill_worker(&s.worker).is_err());
    }
}
impl Drop for DumpNode {
    fn drop(&mut self) {
        self.reset()
    }
}
