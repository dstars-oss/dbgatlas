//! Outbound registration and liveness for Windows analysis environments.
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{fs, io};
use uuid::Uuid;

/// Keep a TLS handshake or request bounded even when bytes arrive intermittently.
pub(crate) struct TimedSocket {
    tcp: TcpStream,
    until: Instant,
}

impl TimedSocket {
    pub(crate) fn new(tcp: TcpStream, budget: Duration) -> Self {
        Self {
            tcp,
            until: Instant::now() + budget,
        }
    }
    pub(crate) fn allow_transfer(&mut self, budget: Duration) {
        self.until = Instant::now() + budget;
    }
    pub(crate) fn into_tcp(self) -> TcpStream {
        self.tcp
    }
    fn remaining(&self) -> io::Result<Duration> {
        self.until
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::TimedOut, "node transport deadline expired")
            })
    }
}

impl Read for TimedSocket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.tcp.set_read_timeout(Some(self.remaining()?))?;
        self.tcp.read(buf)
    }
}
impl Write for TimedSocket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tcp.set_write_timeout(Some(self.remaining()?))?;
        self.tcp.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Pairing {
    pub endpoint: SocketAddr,
    pub certificate: Vec<u8>,
    pub environment_id: String,
    pub ticket: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NodeIdentity {
    pub environment_id: String,
    pub ticket: String,
    pub key: String,
    pub computer: String,
    pub version: String,
}

impl NodeIdentity {
    pub(crate) fn valid(&self) -> bool {
        self.environment_id
            .strip_prefix("node-")
            .is_some_and(|id| Uuid::try_parse(id).is_ok())
            && Uuid::try_parse(&self.key).is_ok()
            && Uuid::try_parse(&self.ticket).is_ok()
            && !self.computer.is_empty()
            && self.computer.len() <= 255
            && self.computer.chars().all(|c| !c.is_control())
            && !self.version.is_empty()
            && self.version.len() <= 64
            && self.version.is_ascii()
    }
}

#[derive(Clone)]
pub(crate) struct Client {
    endpoint: SocketAddr,
    tls: Arc<ClientConfig>,
    pub(crate) identity: NodeIdentity,
}

impl Client {
    fn load(dir: &Path) -> io::Result<Self> {
        let p: Pairing = serde_json::from_slice(&fs::read(dir.join("pairing.json"))?)?;
        let mut roots = RootCertStore::empty();
        roots.add(p.certificate.into()).map_err(io::Error::other)?;
        let tls = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let identity = NodeIdentity {
            environment_id: p.environment_id,
            ticket: p.ticket,
            key: fs::read_to_string(dir.join("node.key"))?,
            computer: std::env::var("COMPUTERNAME").map_err(io::Error::other)?,
            version: env!("CARGO_PKG_VERSION").into(),
        };
        if !identity.valid() {
            return Err(io::Error::other("invalid node configuration"));
        }
        Ok(Self {
            endpoint: p.endpoint,
            tls: Arc::new(tls),
            identity,
        })
    }

    fn heartbeat(&self) -> io::Result<()> {
        self.post("/v1/heartbeat", &serde_json::to_vec(&self.identity)?, 204)
            .map(|_| ())
    }
    fn poll(
        &self,
        poll: &crate::dump_protocol::Poll,
    ) -> io::Result<crate::dump_protocol::Delivery> {
        Ok(serde_json::from_slice(&self.post(
            "/v1/dumps",
            &serde_json::to_vec(poll)?,
            200,
        )?)?)
    }
    fn begin_post(
        &self,
        path: &str,
        body: &[u8],
        upgrade: bool,
    ) -> io::Result<StreamOwned<ClientConnection, TimedSocket>> {
        let deadline = Duration::from_secs(4);
        let tcp = TcpStream::connect_timeout(&self.endpoint, deadline)?;
        let session = ClientConnection::new(
            self.tls.clone(),
            ServerName::IpAddress(self.endpoint.ip().into()),
        )
        .map_err(io::Error::other)?;
        let mut stream = StreamOwned::new(session, TimedSocket::new(tcp, deadline));
        let connection = if upgrade {
            "Upgrade\r\nUpgrade: dbgatlas-tunnel"
        } else {
            "close"
        };
        write!(
            stream,
            "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {connection}\r\n\r\n",
            self.endpoint,
            body.len()
        )?;
        stream.write_all(body)?;
        stream.flush()?;
        Ok(stream)
    }

    #[cfg(windows)]
    pub(crate) fn open_tunnel(
        &self,
        body: &[u8],
    ) -> io::Result<StreamOwned<ClientConnection, TimedSocket>> {
        let mut stream = self.begin_post(crate::tunnel_transport::CONNECT_PATH, body, true)?;
        let expected = crate::tunnel_transport::UPGRADE;
        let mut response = vec![0; expected.len()];
        stream.read_exact(&mut response)?;
        if response != expected {
            return Err(io::Error::other("tunnel upgrade rejected"));
        }
        Ok(stream)
    }

    pub(crate) fn post(&self, path: &str, body: &[u8], expected: u16) -> io::Result<Vec<u8>> {
        let stream = self.begin_post(path, body, false)?;
        let max_response = crate::dump_protocol::MAX_NODE_REQUEST;
        let mut reader = BufReader::new(stream.take((max_response + 8192) as u64));
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if line.split_whitespace().nth(1) == Some("403") {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "node authentication rejected",
            ));
        }
        if line
            .split_whitespace()
            .nth(1)
            .and_then(|v| v.parse::<u16>().ok())
            != Some(expected)
        {
            return Err(io::Error::other("node request rejected"));
        }
        let mut len = None;
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Err(io::Error::other("incomplete node response"));
            }
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("Content-Length") {
                    len = value.trim().parse::<usize>().ok();
                }
            }
        }
        let len = len
            .filter(|&n| n <= max_response)
            .ok_or_else(|| io::Error::other("invalid node response length"))?;
        let mut bytes = vec![0; len];
        reader.read_exact(&mut bytes)?;
        Ok(bytes)
    }
}

fn binary_dir() -> io::Result<PathBuf> {
    std::env::current_exe()?
        .parent()
        .map(Path::to_owned)
        .ok_or_else(|| io::Error::other("missing executable directory"))
}

#[cfg(windows)]
pub use crate::environment_node::run_command_helper as run_environment_command;
#[cfg(windows)]
pub use windows::{
    check, configure_environment, configure_tunnels, dispatch, install, install_with_native_debug,
    uninstall,
};
#[cfg(windows)]
mod windows {
    use super::*;
    use crate::service::native_node::{ENABLED_FILE, NativeNode};
    use std::ffi::OsString;
    use std::sync::mpsc;
    use windows_service::service::*;
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

    const NAME: &str = "DbgAtlasNode";
    const STOP_BUDGET: Duration = Duration::from_secs(120);

    fn install_dir() -> io::Result<PathBuf> {
        let root = std::env::var_os("ProgramFiles")
            .ok_or_else(|| io::Error::other("ProgramFiles is missing"))?;
        Ok(PathBuf::from(root).join(NAME))
    }

    fn remove_files(dir: &Path) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(8);
        for name in crate::WINDOWS_SERVICE_REQUIRED_PAYLOAD_FILES
            .iter()
            .copied()
            .chain([
                "node.key",
                "pairing.json",
                ENABLED_FILE,
                crate::environment_node::CONFIG_FILE,
                crate::tunnel_node::CONFIG_FILE,
            ])
        {
            let file = dir.join(name);
            loop {
                match fs::remove_file(&file) {
                    Ok(()) => break,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                    // SCM can report Stopped just before the executable image is unmapped.
                    Err(e)
                        if matches!(e.raw_os_error(), Some(5 | 32))
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(150));
                    }
                    Err(e) => {
                        return Err(io::Error::new(
                            e.kind(),
                            format!("remove {}: {e}", file.display()),
                        ));
                    }
                }
            }
        }
        match fs::remove_dir(dir.join("inputs")) {
            Err(e)
                if !matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                ) =>
            {
                return Err(e);
            }
            _ => {}
        }
        match fs::remove_dir(dir) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                ) =>
            {
                Ok(())
            }
            other => other,
        }
    }

    fn installation_lock(dir: &Path) -> io::Result<fs::File> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(dir.with_file_name(".DbgAtlasNode.install.lock"))
    }

    fn create_install_dir(dir: &Path) -> io::Result<()> {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        match fs::create_dir(dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let plain = |path: &Path| -> io::Result<bool> {
                    let m = fs::symlink_metadata(path)?;
                    Ok(m.is_dir() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
                };
                let entries = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
                if plain(dir)?
                    && entries.len() == 1
                    && entries[0].file_name() == "inputs"
                    && plain(&entries[0].path())?
                {
                    Ok(())
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }

    pub fn configure_environment(metadata: Option<serde_json::Value>) -> io::Result<()> {
        let dir = install_dir()?;
        let _lock = installation_lock(&dir)?;
        if !dir.join("pairing.json").is_file() {
            return Err(io::Error::other("DbgAtlasNode is not installed"));
        }
        crate::environment_node::configure(&dir, metadata)
    }

    pub fn configure_tunnels(targets: Vec<SocketAddr>) -> io::Result<()> {
        let dir = install_dir()?;
        let _lock = installation_lock(&dir)?;
        if !dir.join("pairing.json").is_file() {
            return Err(io::Error::other("DbgAtlasNode is not installed"));
        }
        crate::tunnel_node::configure(&dir, targets)
    }

    pub fn install() -> io::Result<()> {
        install_with_native_debug(false)
    }

    pub fn install_with_native_debug(native_debug: bool) -> io::Result<()> {
        let source = binary_dir()?;
        let pairing = fs::read(source.join("pairing.json"))?;
        serde_json::from_slice::<Pairing>(&pairing)?;
        let manager = ServiceManager::local_computer(
            None::<&str>,
            ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
        )
        .map_err(io::Error::other)?;
        let dir = install_dir()?;
        let _lock = installation_lock(&dir)?;
        match manager.open_service(NAME, ServiceAccess::QUERY_STATUS) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "DbgAtlasNode is already installed",
                ));
            }
            Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(1060) => {}
            Err(e) => return Err(io::Error::other(e)),
        }
        create_install_dir(&dir).map_err(|e| {
            io::Error::new(e.kind(), format!("cannot create {}: {e}", dir.display()))
        })?;
        let result = (|| {
            let system = std::env::var_os("SystemRoot")
                .ok_or_else(|| io::Error::other("SystemRoot is missing"))?;
            let acl = std::process::Command::new(PathBuf::from(system).join("System32/icacls.exe"))
                .arg(&dir)
                .args([
                    "/inheritance:r",
                    "/grant:r",
                    "*S-1-5-18:(OI)(CI)F",
                    "*S-1-5-32-544:(OI)(CI)F",
                    "*S-1-5-19:(OI)(CI)RX",
                ])
                .status()?;
            if !acl.success() {
                return Err(io::Error::other(
                    "cannot secure node installation directory",
                ));
            }
            for name in crate::WINDOWS_SERVICE_REQUIRED_PAYLOAD_FILES {
                fs::copy(source.join(name), dir.join(name))?;
            }
            fs::create_dir_all(dir.join("inputs"))?;
            fs::write(dir.join("pairing.json"), pairing)?;
            fs::write(dir.join("node.key"), Uuid::new_v4().to_string())?;
            if native_debug {
                fs::write(dir.join(ENABLED_FILE), b"debug.user_mode.v1\n")?;
            }
            Client::load(&dir)?;
            let info = ServiceInfo {
                name: NAME.into(),
                display_name: "DbgAtlas Windows Node".into(),
                service_type: ServiceType::OWN_PROCESS,
                start_type: ServiceStartType::AutoStart,
                error_control: ServiceErrorControl::Normal,
                executable_path: dir.join("dbgatlas.exe"),
                launch_arguments: vec!["node".into(), "service".into()],
                dependencies: vec![],
                account_name: Some(r"NT AUTHORITY\LocalService".into()),
                account_password: None,
            };
            let svc = manager
                .create_service(&info, ServiceAccess::START | ServiceAccess::DELETE)
                .map_err(io::Error::other)?;
            if let Err(e) = svc.start::<OsString>(&[]) {
                svc.delete().map_err(io::Error::other)?;
                return Err(io::Error::other(e));
            }
            Ok(())
        })();
        if result.is_err() {
            remove_files(&dir)?;
        }
        result
    }

    pub fn uninstall() -> io::Result<()> {
        let dir = install_dir()?;
        let _lock = installation_lock(&dir)?;
        if dir.exists() && fs::canonicalize(binary_dir()?)? == fs::canonicalize(&dir)? {
            return Err(io::Error::other(
                "run Uninstall.cmd from the extracted installation package",
            ));
        }
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .map_err(io::Error::other)?;
        let svc = match manager.open_service(
            NAME,
            ServiceAccess::QUERY_CONFIG
                | ServiceAccess::QUERY_STATUS
                | ServiceAccess::STOP
                | ServiceAccess::DELETE,
        ) {
            Ok(svc) => svc,
            Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(1060) => {
                if !dir.exists() {
                    return Ok(());
                }
                if !dir.join("pairing.json").try_exists()?
                    && fs::read_dir(&dir)?
                        .all(|e| e.is_ok_and(|entry| entry.file_name() == "inputs"))
                {
                    return Ok(());
                }
                // Recover a previous uninstall that already removed the SCM entry.
                let _: Pairing = serde_json::from_slice(&fs::read(dir.join("pairing.json"))?)?;
                return remove_files(&dir);
            }
            Err(e) => return Err(io::Error::other(e)),
        };
        let binary = dir.join("dbgatlas.exe");
        let command = svc
            .query_config()
            .map_err(io::Error::other)?
            .executable_path;
        let command = command.to_string_lossy();
        if ![
            format!("\"{}\" node service", binary.display()),
            format!("{} node service", binary.display()),
        ]
        .iter()
        .any(|expected| command.eq_ignore_ascii_case(expected))
        {
            return Err(io::Error::other(
                "installed service path does not match node installation",
            ));
        }
        let state = svc.query_status().map_err(io::Error::other)?.current_state;
        if state != ServiceState::Stopped {
            if state != ServiceState::StopPending {
                if let Err(error) = svc.stop() {
                    let current = svc.query_status().map_err(io::Error::other)?.current_state;
                    if !matches!(current, ServiceState::Stopped | ServiceState::StopPending) {
                        return Err(io::Error::other(error));
                    }
                }
            }
            let limit = std::time::Instant::now() + STOP_BUDGET;
            while svc.query_status().map_err(io::Error::other)?.current_state
                != ServiceState::Stopped
            {
                if std::time::Instant::now() >= limit {
                    return Err(io::Error::other("node did not stop"));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        remove_files(&dir)?;
        svc.delete().map_err(io::Error::other)
    }

    pub fn check() -> io::Result<()> {
        Client::load(&install_dir()?)?.heartbeat()
    }

    #[test]
    fn dump_inputs_survive_reinstall_and_empty_inputs_are_removed() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(NAME);
        create_install_dir(&dir).unwrap();
        fs::create_dir(dir.join("inputs")).unwrap();
        fs::write(dir.join("inputs/crash.dmp"), b"operator input").unwrap();
        remove_files(&dir).unwrap();
        create_install_dir(&dir).unwrap();
        assert_eq!(
            fs::read(dir.join("inputs/crash.dmp")).unwrap(),
            b"operator input"
        );
        fs::remove_file(dir.join("inputs/crash.dmp")).unwrap();
        remove_files(&dir).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn uninstall_waits_for_an_in_use_payload_and_preserves_other_files() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(NAME);
        fs::create_dir(&dir).unwrap();
        let exe = dir.join("dbgatlas.exe");
        fs::write(&exe, b"fixture").unwrap();
        fs::write(dir.join("unrelated.txt"), b"preserve").unwrap();
        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&exe)
            .unwrap();
        std::thread::scope(|scope| {
            let removal = scope.spawn(|| remove_files(&dir));
            std::thread::sleep(Duration::from_millis(250));
            drop(locked);
            removal.join().unwrap().unwrap();
        });
        assert!(!exe.exists());
        assert_eq!(fs::read(dir.join("unrelated.txt")).unwrap(), b"preserve");
    }

    windows_service::define_windows_service!(entry, service_main);
    pub fn dispatch() -> io::Result<()> {
        windows_service::service_dispatcher::start(NAME, entry).map_err(io::Error::other)
    }

    fn service_main(_: Vec<OsString>) {
        let (stop, rx) = mpsc::channel();
        let Ok(handle) = service_control_handler::register(NAME, move |event| match event {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                let _ = stop.send(());
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }) else {
            return;
        };
        let report = |current_state, code| {
            handle.set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state,
                controls_accepted: if current_state == ServiceState::Running {
                    ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
                } else {
                    ServiceControlAccept::empty()
                },
                exit_code: ServiceExitCode::Win32(code),
                checkpoint: u32::from(current_state == ServiceState::StopPending),
                wait_hint: if current_state == ServiceState::StopPending {
                    STOP_BUDGET
                } else {
                    Duration::ZERO
                },
                process_id: None,
            })
        };
        let Ok(dir) = binary_dir() else {
            let _ = report(ServiceState::Stopped, 13);
            return;
        };
        let Ok(client) = Client::load(&dir) else {
            let _ = report(ServiceState::Stopped, 13);
            return;
        };
        if report(ServiceState::Running, 0).is_err() {
            return;
        }
        let Ok(mut node) = crate::dump_node::DumpNode::new(&dir) else {
            let _ = report(ServiceState::Stopped, 13);
            return;
        };
        let environment = crate::environment_node::Agent::start(&dir, &client);
        let tunnels = crate::tunnel_node::Agent::start(&dir, &client);
        let native_enabled = dir.join(ENABLED_FILE).is_file();
        let mut native = None;
        let mut last_contact = Instant::now();
        let mut poll = crate::dump_protocol::Poll {
            identity: client.identity.clone(),
            instance: Uuid::new_v4(),
            controller: None,
            receipt: None,
            native: false,
            accepted: Vec::new(),
            observations: Vec::new(),
        };
        loop {
            if native_enabled && native.is_none() {
                native = NativeNode::new(&dir).ok();
            }
            poll.native = native.is_some();
            if let Some(native) = &mut native {
                native.prepare_poll(&mut poll);
            }
            let delay = match client.poll(&poll) {
                Ok(delivery) => {
                    last_contact = Instant::now();
                    if poll.controller != Some(delivery.controller) {
                        node.reset();
                        if poll.controller.is_some() {
                            reset_native(&mut native, &mut poll);
                            poll.instance = Uuid::new_v4();
                        }
                        poll.receipt = None;
                        poll.controller = Some(delivery.controller);
                    }
                    if poll
                        .receipt
                        .as_ref()
                        .is_some_and(|r| Some(&r.execution_id) == delivery.acknowledged.as_ref())
                    {
                        if let (Some(id), Some(native)) = (&delivery.acknowledged, &mut native) {
                            native.acknowledge(id);
                        }
                        poll.receipt = None;
                    }
                    if let (Some(id), Some(native)) = (&delivery.deferred_receipt, &mut native) {
                        native.defer_receipt(id);
                        poll.receipt = None;
                    }
                    if let Some(req) = delivery.request {
                        if req.action.is_native() {
                            if let Some(native) = &mut native {
                                native.start(req);
                            }
                        } else if poll.receipt.is_none() {
                            let outcome = node.run(&req);
                            poll.receipt = Some(crate::dump_protocol::Receipt {
                                execution_id: req.execution_id,
                                session_id: req.session_id,
                                outcome,
                            });
                        }
                        Duration::from_millis(30)
                    } else if delivery.deferred_receipt.is_some() {
                        Duration::from_millis(250)
                    } else if !poll.accepted.is_empty() {
                        Duration::from_millis(100)
                    } else {
                        Duration::from_secs(1)
                    }
                }
                Err(e) => {
                    if poll.controller.is_some()
                        && (e.kind() == io::ErrorKind::PermissionDenied
                            || last_contact.elapsed() >= crate::dump_protocol::RECONCILE_WINDOW)
                    {
                        node.reset();
                        reset_native(&mut native, &mut poll);
                        poll.receipt = None;
                        poll.instance = Uuid::new_v4();
                        poll.controller = None;
                    }
                    Duration::from_secs(2)
                }
            };
            if rx.recv_timeout(delay) != Err(mpsc::RecvTimeoutError::Timeout) {
                break;
            }
        }
        let _ = report(ServiceState::StopPending, 0);
        drop(tunnels);
        drop(environment);
        drop(node);
        if let Some(native) = native {
            native.shutdown();
        }
        let _ = report(ServiceState::Stopped, 0);
    }

    fn reset_native(native: &mut Option<NativeNode>, poll: &mut crate::dump_protocol::Poll) {
        if let Some(native) = native.take() {
            native.shutdown();
        }
        poll.accepted.clear();
        poll.observations.clear();
    }
}
