use crate::environment_protocol as wire;
use crate::node_client::Client;
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::windows::{
    ffi::OsStringExt,
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
    process::CommandExt,
};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, GetFinalPathNameByHandleW,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

pub(crate) const CONFIG_FILE: &str = "environment.json";

fn system_binary(name: &str) -> io::Result<PathBuf> {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| io::Error::other("SystemRoot is missing"))?;
    Ok(root.join("System32").join(name))
}

pub(crate) fn plain(path: &Path, dir: bool) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (if dir { !meta.is_dir() } else { !meta.is_file() })
    {
        return Err(io::Error::other(
            "node paths must use ordinary directories and files without reparse points",
        ));
    }
    Ok(())
}

fn open_input(root: &Path, path: &Path) -> io::Result<File> {
    let root = fs::canonicalize(root)?.to_string_lossy().to_lowercase();
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other("node input is not a regular file"));
    }
    let mut buffer = vec![0u16; 32768];
    // The open file owns the handle and the buffer is valid through the call.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle() as _,
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            0,
        )
    } as usize;
    if len == 0 || len >= buffer.len() {
        return Err(io::Error::last_os_error());
    }
    let opened = std::ffi::OsString::from_wide(&buffer[..len]);
    if !opened
        .to_string_lossy()
        .to_lowercase()
        .starts_with(&(root + "\\"))
    {
        return Err(io::Error::other(
            "opened file is outside the node inputs directory",
        ));
    }
    Ok(file)
}

pub(crate) fn configure(dir: &Path, metadata: Option<serde_json::Value>) -> io::Result<()> {
    plain(dir, true)?;
    let config = dir.join(CONFIG_FILE);
    let root = dir.join("inputs");
    if let Some(value) = metadata {
        let metadata: wire::Metadata = serde_json::from_value(value)?;
        if !metadata.valid() {
            return Err(io::Error::other("invalid environment metadata"));
        }
        match fs::create_dir(&root) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => plain(&root, true)?,
            Err(e) => return Err(e),
        }
        set_inputs_access(&root, true)?;
        let mut staging = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut staging, &metadata)?;
        staging.as_file().sync_all()?;
        staging.persist(&config).map_err(|e| e.error)?;
    } else {
        match fs::remove_file(config) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        if root.try_exists()? {
            plain(&root, true)?;
            set_inputs_access(&root, false)?;
        }
    }
    Ok(())
}

fn set_inputs_access(root: &Path, enabled: bool) -> io::Result<()> {
    let grant = if enabled {
        "*S-1-5-19:(OI)(CI)M"
    } else {
        "*S-1-5-19:(OI)(CI)RX"
    };
    let result = Command::new(system_binary("icacls.exe")?)
        .arg(root)
        .args(["/grant:r", grant])
        .output()?;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "cannot configure access to node inputs: {}",
            String::from_utf8_lossy(&result.stderr)
        )));
    }
    Ok(())
}

pub(crate) struct Agent {
    stop: mpsc::Sender<()>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Agent {
    pub(crate) fn start(dir: &Path, client: &Client) -> Option<Self> {
        let config = dir.join(CONFIG_FILE);
        plain(&config, false).ok()?;
        let metadata: wire::Metadata = serde_json::from_reader(File::open(config).ok()?).ok()?;
        let root = dir.join("inputs");
        plain(&root, true).ok()?;
        if !metadata.valid() {
            return None;
        }
        let client = client.clone();
        let (stop, receiver) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("environment-operations".into())
            .spawn(move || {
                let mut agent = Worker {
                    client,
                    root,
                    stop: Stop {
                        receiver,
                        requested: false,
                    },
                    instance: Uuid::new_v4(),
                };
                agent.poll(metadata);
            })
            .ok()?;
        Some(Self {
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Stop {
    receiver: mpsc::Receiver<()>,
    requested: bool,
}

impl Stop {
    fn wait(&mut self, time: Duration) -> bool {
        self.requested |= !matches!(
            self.receiver.recv_timeout(time),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        self.requested
    }
}

struct Worker {
    client: Client,
    root: PathBuf,
    instance: Uuid,
    stop: Stop,
}

impl Worker {
    fn poll(&mut self, metadata: wire::Metadata) {
        let mut poll = wire::Poll {
            identity: self.client.identity.clone(),
            instance: self.instance,
            metadata,
            receipt: None,
        };
        while !self.stop.wait(Duration::ZERO) {
            let delivery: io::Result<wire::Delivery> = (|| {
                let body = self
                    .client
                    .post(wire::POLL_PATH, &serde_json::to_vec(&poll)?, 200)?;
                Ok(serde_json::from_slice(&body)?)
            })();
            let delay = match delivery {
                Ok(delivery) => {
                    if poll
                        .receipt
                        .as_ref()
                        .is_some_and(|r| delivery.acknowledged.as_ref() == Some(&r.id))
                    {
                        poll.receipt = None;
                    }
                    if let Some(request) = delivery.request.filter(|_| poll.receipt.is_none()) {
                        let outcome =
                            self.run(&request)
                                .unwrap_or_else(|error| wire::Outcome::Failed {
                                    message: error.to_string().chars().take(1800).collect(),
                                });
                        poll.receipt = Some(wire::Receipt {
                            id: request.id,
                            outcome,
                        });
                        Duration::ZERO
                    } else {
                        Duration::from_millis(500)
                    }
                }
                Err(_) => Duration::from_secs(1),
            };
            if self.stop.wait(delay) {
                break;
            }
        }
    }

    fn run(&mut self, request: &wire::Request) -> io::Result<wire::Outcome> {
        match &request.action {
            wire::Action::Exec { spec } => self.exec(spec),
            wire::Action::Upload {
                remote_path,
                size,
                sha256,
            } => {
                let dst = self.resolve(remote_path, true)?;
                if dst.try_exists()? {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "remote destination already exists",
                    ));
                }
                let mut staging = tempfile::NamedTempFile::new_in(dst.parent().unwrap())?;
                let mut hash = Sha256::new();
                let mut offset = 0;
                if *size > wire::MAX_FILE_BYTES {
                    return Err(io::Error::other("file exceeds the 256 MiB transfer limit"));
                }
                let deadline = Instant::now() + Duration::from_secs(1800);
                while offset < *size {
                    let chunk = self
                        .file(request, offset, None, deadline)?
                        .ok_or_else(|| io::Error::other("controller returned no upload data"))?;
                    let bytes = STANDARD.decode(chunk).map_err(io::Error::other)?;
                    if bytes.len() != (*size - offset).min(wire::CHUNK_BYTES as u64) as usize {
                        return Err(io::Error::other(
                            "controller returned an invalid upload chunk",
                        ));
                    }
                    staging.write_all(&bytes)?;
                    hash.update(&bytes);
                    offset += bytes.len() as u64;
                }
                let staged_hash = format!("{:x}", hash.finalize());
                if &staged_hash != sha256 {
                    return Err(io::Error::other("upload digest does not match"));
                }
                self.resolve(remote_path, false)?;
                staging.as_file().sync_all()?;
                staging.persist_noclobber(dst).map_err(|e| e.error)?;
                Ok(wire::Outcome::File {
                    size: offset,
                    sha256: staged_hash,
                })
            }
            wire::Action::Download { remote_path } => {
                let path = self.resolve(remote_path, false)?;
                let mut input = open_input(&self.root, &path)?;
                if input.metadata()?.len() > wire::MAX_FILE_BYTES {
                    return Err(io::Error::other("file exceeds the 256 MiB transfer limit"));
                }
                let mut hash = Sha256::new();
                let mut offset = 0;
                let mut data = vec![0; wire::CHUNK_BYTES];
                let deadline = Instant::now() + Duration::from_secs(1800);
                loop {
                    let len = input.read(&mut data)?;
                    if len == 0 {
                        break;
                    }
                    if offset + len as u64 > wire::MAX_FILE_BYTES {
                        return Err(io::Error::other("file exceeds the 256 MiB transfer limit"));
                    }
                    self.file(
                        request,
                        offset,
                        Some(STANDARD.encode(&data[..len])),
                        deadline,
                    )?;
                    hash.update(&data[..len]);
                    offset += len as u64;
                }
                Ok(wire::Outcome::File {
                    size: offset,
                    sha256: format!("{:x}", hash.finalize()),
                })
            }
        }
    }

    fn file(
        &mut self,
        request: &wire::Request,
        offset: u64,
        data: Option<String>,
        deadline: Instant,
    ) -> io::Result<Option<String>> {
        let message = serde_json::to_vec(&wire::FileRequest {
            identity: self.client.identity.clone(),
            instance: self.instance,
            id: request.id.clone(),
            offset,
            data,
        })?;
        let reconcile = (Instant::now() + Duration::from_secs(170)).min(deadline);
        while Instant::now() < reconcile && !self.stop.wait(Duration::ZERO) {
            match self.client.post(wire::FILE_PATH, &message, 200) {
                Ok(bytes) => {
                    let response: wire::FileResponse = serde_json::from_slice(&bytes)?;
                    return match response.error {
                        Some(error) => Err(io::Error::other(error)),
                        None => Ok(response.data),
                    };
                }
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Err(error),
                Err(_) if self.stop.wait(Duration::from_millis(500)) => break,
                Err(_) => {}
            }
        }
        Err(io::Error::other(
            "file transfer stopped or connection expired",
        ))
    }

    fn resolve(&self, path: &str, create: bool) -> io::Result<PathBuf> {
        plain(&self.root, true)?;
        let mut parts = wire::file_components(path)
            .ok_or_else(|| io::Error::other("invalid node file path"))?;
        let leaf = parts.pop().unwrap();
        let mut path = self.root.clone();
        for part in parts {
            path.push(part);
            if create {
                match fs::create_dir(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
            }
            plain(&path, true)?;
        }
        Ok(path.join(leaf))
    }

    fn exec(&mut self, spec: &wire::CommandSpec) -> io::Result<wire::Outcome> {
        if !spec.valid() {
            return Err(io::Error::other("invalid remote command"));
        }
        let cwd = match spec.cwd.as_ref().map(Path::new) {
            Some(path) if path.is_absolute() => path.to_owned(),
            Some(path) => self.resolve(&path.to_string_lossy(), false)?,
            None => self.root.clone(),
        };
        let input = serde_json::to_vec(spec)?;
        let mut child = Command::new(std::env::current_exe()?)
            .args(["node", "run-environment-command"])
            .current_dir(cwd)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let deadline = Instant::now() + Duration::from_millis(spec.timeout_ms);
        thread::scope(|scope| {
            let out = scope.spawn(move || read_output(stdout));
            let err = scope.spawn(move || read_output(stderr));
            let mut stdin = child.stdin.take().unwrap();
            let sent = stdin.write_all(&input);
            drop(stdin);
            let wait = (|| -> io::Result<_> {
                sent?;
                loop {
                    if let Some(status) = child.try_wait()? {
                        return Ok((status, false));
                    }
                    if Instant::now() >= deadline || self.stop.wait(Duration::from_millis(25)) {
                        let _ = child.kill();
                        return Ok((child.wait()?, true));
                    }
                }
            })();
            if wait.is_err() {
                let _ = child.kill();
                let _ = child.wait();
            }
            let (status, timed_out) = wait?;
            let (stdout, stdout_truncated) = out.join().unwrap()?;
            let (stderr, stderr_truncated) = err.join().unwrap()?;
            Ok(wire::Outcome::Exec {
                exit_code: status.code().unwrap_or(1),
                timed_out,
                stdout,
                stderr,
                stdout_truncated,
                stderr_truncated,
            })
        })
    }
}

fn read_output(mut input: impl Read) -> io::Result<(String, bool)> {
    let mut bytes = Vec::with_capacity(wire::OUTPUT_BYTES);
    let mut chunk = [0; 8192];
    let mut truncated = false;
    loop {
        let len = input.read(&mut chunk)?;
        if len == 0 {
            break;
        }
        let retained = (wire::OUTPUT_BYTES - bytes.len()).min(len);
        bytes.extend_from_slice(&chunk[..retained]);
        truncated |= retained != len;
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), truncated))
}

/// The helper joins its own kill-on-close job before launching the shell.
/// Exiting the helper (including on timeout) closes the job and stops descendants.
pub fn run_command_helper() -> io::Result<i32> {
    let spec: wire::CommandSpec = serde_json::from_reader(io::stdin().take(32 * 1024))?;
    if !spec.valid() {
        return Err(io::Error::other("invalid remote command"));
    }
    let job = crate::service::EnvironmentCommandJob::create()?;
    let mut shell = match spec.shell {
        wire::Shell::Powershell => {
            let script = format!(
                "$OutputEncoding = [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)\r\n$ProgressPreference = 'SilentlyContinue'\r\n{}\r\nif (-not $?) {{ if ($LASTEXITCODE) {{ exit $LASTEXITCODE }}; exit 1 }}",
                spec.command
            );
            let utf16 = script
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>();
            let mut shell = Command::new(system_binary("WindowsPowerShell/v1.0/powershell.exe")?);
            shell
                .args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-EncodedCommand",
                ])
                .arg(STANDARD.encode(utf16));
            shell
        }
        wire::Shell::Cmd => {
            let chcp = system_binary("chcp.com")?;
            let mut shell = Command::new(system_binary("cmd.exe")?);
            shell.args(["/D", "/S", "/C"]).raw_arg(format!(
                r#"""{}" 65001 >nul & {}""#,
                chcp.display(),
                spec.command
            ));
            shell
        }
    };
    let result = shell
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
    match result {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => {
            eprintln!("{error}");
            drop(job);
            Err(error)
        }
    }
}
