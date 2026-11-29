use super::*;
use crate::environment_protocol as env_wire;
use crate::node_client::{NodeIdentity, Pairing, TimedSocket};
use crate::tunnel_transport as tunnel_wire;
use rcgen::generate_simple_self_signed;
use rustls::{ServerConfig, ServerConnection, StreamOwned, pki_types::PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};
use std::io::Cursor;
use zip::{ZipWriter, write::SimpleFileOptions};

const INVITE_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_CLIENTS: u64 = 16;

#[derive(Serialize, Deserialize)]
struct Config {
    bind: SocketAddr,
    cert: Vec<u8>,
    key: Vec<u8>,
    enabled: bool,
}

struct Listener {
    heartbeats: HashMap<String, Instant>,
    socket: TcpListener,
    tls: Arc<ServerConfig>,
    config: Config,
    invites: HashMap<String, (Instant, Pairing)>,
}

#[derive(Default)]
struct State {
    listener: Option<Listener>,
    error: Option<String>,
    retry_at: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Gateway {
    pub(super) dumps: super::dump_exchange::Exchange,
    pub(super) environments: super::host_environment::Exchange,
    pub(super) batches: super::host_environment_batch::Runs,
    pub(super) tunnels: super::host_tunnel::Hub,
    config_path: Option<PathBuf>,
    state: Mutex<State>,
    clients: AtomicU64,
}

fn invalid(msg: impl std::fmt::Display) -> ServiceError {
    ServiceError::Rpc(msg.to_string())
}

fn now_ms() -> i64 {
    Timestamp::now().unix_millis as i64
}

fn fingerprint(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) fn matches_group_tags(node: &Value, group: Option<&str>, tags: &[String]) -> bool {
    group.is_none_or(|wanted| {
        node["group"]
            .as_str()
            .is_some_and(|actual| actual.eq_ignore_ascii_case(wanted))
    }) && tags.iter().all(|wanted| {
        node["tags"].as_array().is_some_and(|actual| {
            actual
                .iter()
                .any(|tag| tag.as_str().is_some_and(|s| s.eq_ignore_ascii_case(wanted)))
        })
    })
}

// Windows DPAPI binds the persisted key to the controller's account. Developer
// configurations on Unix are created by NamedTempFile with mode 0600.
#[cfg(windows)]
fn private_key(bytes: &[u8], protect: bool) -> Result<Vec<u8>, ServiceError> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::*;
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(bytes.len()).map_err(invalid)?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    // Both calls borrow the input only for the call and allocate the result with LocalAlloc.
    let ok = unsafe {
        if protect {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        }
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let value = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec() };
    unsafe { LocalFree(out.pbData.cast()) };
    Ok(value)
}
#[cfg(not(windows))]
fn private_key(bytes: &[u8], _: bool) -> Result<Vec<u8>, ServiceError> {
    Ok(bytes.to_vec())
}

impl Listener {
    fn open(config: Config) -> Result<Self, ServiceError> {
        let tls = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![config.cert.clone().into()],
                PrivatePkcs8KeyDer::from(private_key(&config.key, false)?).into(),
            )
            .map_err(invalid)?;
        let socket = TcpListener::bind(config.bind)?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            heartbeats: HashMap::new(),
            socket,
            tls: Arc::new(tls),
            config,
            invites: HashMap::new(),
        })
    }
}

impl Gateway {
    pub(super) fn installed(path: PathBuf) -> Self {
        Self {
            config_path: Some(path),
            ..Default::default()
        }
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, State>, ServiceError> {
        self.state
            .lock()
            .map_err(|_| invalid("node listener lock poisoned"))
    }

    fn path(&self, history: &HistoryStore) -> PathBuf {
        self.config_path
            .clone()
            .unwrap_or_else(|| history.database_path().with_extension("node-gateway.json"))
    }

    fn read_config(&self, history: &HistoryStore) -> Result<Option<Config>, ServiceError> {
        match fs::read(self.path(history)) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn save(&self, history: &HistoryStore, config: &Config) -> Result<(), ServiceError> {
        let path = self.path(history);
        let parent = path
            .parent()
            .ok_or_else(|| invalid("node config directory missing"))?;
        fs::create_dir_all(parent)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&mut tmp, config)?;
        tmp.as_file().sync_all()?;
        tmp.persist(path).map_err(|e| e.error)?;
        Ok(())
    }

    pub(super) fn restore(&self, history: &HistoryStore) {
        let Ok(mut state) = self.lock() else {
            return;
        };
        if state.listener.is_some() {
            return;
        }
        let result = self
            .read_config(history)
            .and_then(|c| c.filter(|x| x.enabled).map(Listener::open).transpose());
        match result {
            Ok(listener) => {
                state.listener = listener;
                state.error = None;
                state.retry_at = None;
            }
            Err(e) => {
                state.error = Some(e.to_string());
                state.retry_at = Some(Instant::now() + Duration::from_secs(5));
            }
        }
    }

    pub(super) fn active_debug_node(&self, id: &str) -> Option<(uuid::Uuid, bool)> {
        self.lock().ok()?.listener.as_ref()?.heartbeats.get(id)?;
        self.dumps.active(id)
    }
    pub(super) fn revoke(&self, history: &HistoryStore, id: &str) -> Result<bool, ServiceError> {
        let mut state = self.lock()?;
        let revoked = history.revoke_node(id)?;
        if revoked {
            if let Some(listener) = state.listener.as_mut() {
                listener.heartbeats.remove(id);
            }
            self.dumps.retire(id);
            self.tunnels.retire(id);
            self.environments.retire(id)?;
        }
        Ok(revoked)
    }
    pub(super) fn status(&self, history: &HistoryStore) -> Result<Value, ServiceError> {
        self.filtered_status(history, &Value::Null)
    }

    pub(super) fn environment_online(&self, id: &str) -> Result<bool, ServiceError> {
        let state = self.lock()?;
        Ok(state
            .listener
            .as_ref()
            .and_then(|listener| listener.heartbeats.get(id))
            .is_some_and(|seen| seen.elapsed() < Duration::from_secs(30)))
    }

    pub(super) fn filtered_status(
        &self,
        history: &HistoryStore,
        params: &Value,
    ) -> Result<Value, ServiceError> {
        #[derive(Default, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        struct Filter {
            search: Option<String>,
            group: Option<String>,
            tags: Vec<String>,
            online: Option<bool>,
        }
        let filter: Filter = if params.is_null() {
            Filter::default()
        } else {
            serde_json::from_value(params.clone())?
        };
        let state = self.lock()?;
        let mut nodes = history.remote_environments()?;
        for node in &mut nodes {
            let last = state
                .listener
                .as_ref()
                .and_then(|l| l.heartbeats.get(node["environment_id"].as_str()?));
            node["online"] = json!(last.is_some_and(|t| t.elapsed() < Duration::from_secs(30)));
            let mut capabilities = vec!["heartbeat"];
            if node["online"] == true {
                if let Some((_, native)) = self
                    .dumps
                    .active(node["environment_id"].as_str().unwrap_or(""))
                {
                    capabilities.push(crate::dump_protocol::CAPABILITY);
                    if native {
                        capabilities.push(crate::dump_protocol::NATIVE_CAPABILITY);
                    }
                }
                if self
                    .environments
                    .is_enabled(node["environment_id"].as_str().unwrap_or_default())
                {
                    capabilities.extend(env_wire::CAPABILITIES);
                    node["shells"] = json!(["powershell", "cmd"]);
                }
                if let Some(targets) = self
                    .tunnels
                    .targets(node["environment_id"].as_str().unwrap_or_default())
                {
                    capabilities.push(tunnel_wire::CAPABILITY);
                    node["tunnel_targets"] = json!(targets);
                }
            }
            node["capabilities"] = json!(capabilities);
            let metadata = node
                .as_object_mut()
                .unwrap()
                .remove("metadata")
                .unwrap_or_default();
            node["alias"] = metadata["alias"]
                .as_str()
                .map_or_else(|| node["computer"].clone(), |s| json!(s));
            node["group"] = metadata["group"].clone();
            node["tags"] = metadata["tags"]
                .as_array()
                .map_or_else(|| json!([]), |tags| json!(tags));
            node["description"] = metadata["description"].clone();
            node["os"] = json!("windows");
            node["authentication"] = json!("node_tls");
        }
        let search = filter.search.as_deref().map(str::to_lowercase);
        nodes.retain(|node| {
            let tags = node["tags"].as_array().unwrap();
            let searchable = [
                "environment_id",
                "alias",
                "computer",
                "peer",
                "group",
                "description",
            ]
            .into_iter()
            .filter_map(|name| node[name].as_str())
            .chain(tags.iter().filter_map(Value::as_str));
            filter.online.is_none_or(|online| node["online"] == online)
                && matches_group_tags(node, filter.group.as_deref(), &filter.tags)
                && search.as_ref().is_none_or(|needle| {
                    searchable
                        .into_iter()
                        .any(|s| s.to_lowercase().contains(needle))
                })
        });
        Ok(
            json!({"bind":state.listener.as_ref().map(|l| l.config.bind),"error":state.error,"environments":nodes}),
        )
    }

    pub(super) fn invite(
        &self,
        history: &HistoryStore,
        bind: SocketAddr,
    ) -> Result<Value, ServiceError> {
        if bind.ip().is_unspecified() || bind.ip().is_multicast() || bind.port() == 0 {
            return Err(invalid("select a specific local IP address and port"));
        }
        let mut state = self.lock()?;
        if state.listener.is_none() {
            let config = match self.read_config(history)? {
                Some(mut c) if c.bind.ip() == bind.ip() => {
                    c.bind = bind;
                    c.enabled = true;
                    c
                }
                _ => {
                    let identity = generate_simple_self_signed(vec![bind.ip().to_string()])
                        .map_err(invalid)?;
                    Config {
                        bind,
                        cert: identity.cert.der().to_vec(),
                        key: private_key(&identity.key_pair.serialize_der(), true)?,
                        enabled: true,
                    }
                }
            };
            let listener = Listener::open(config)?;
            self.save(history, &listener.config)?;
            state.listener = Some(listener);
            state.error = None;
            state.retry_at = None;
        }
        let listener = state.listener.as_mut().expect("listener initialized");
        if listener.config.bind != bind {
            return Err(invalid(
                "stop the active node listener before changing its address",
            ));
        }
        listener
            .invites
            .retain(|_, (created, _)| created.elapsed() < INVITE_TTL);
        if listener.invites.len() >= 64 {
            return Err(invalid("too many outstanding enrollment packages"));
        }
        let ticket = uuid::Uuid::new_v4().to_string();
        let pairing = Pairing {
            endpoint: bind,
            certificate: listener.config.cert.clone(),
            environment_id: format!("node-{}", uuid::Uuid::new_v4()),
            ticket: ticket.clone(),
        };
        listener
            .invites
            .insert(ticket.clone(), (Instant::now(), pairing));
        Ok(
            json!({"download":format!("/node-package/{ticket}"),"remote_download":format!("https://{bind}/node-package/{ticket}"),
            "certificate_sha256":fingerprint(&listener.config.cert), "expires_in_seconds":INVITE_TTL.as_secs()}),
        )
    }

    pub(super) fn disable(&self, history: &HistoryStore) -> Result<Value, ServiceError> {
        let mut state = self.lock()?;
        if let Some(mut c) = self.read_config(history)? {
            c.enabled = false;
            self.save(history, &c)?;
        }
        state.listener = None;
        self.tunnels.reset();
        state.error = None;
        state.retry_at = None;
        Ok(json!({"disabled":true}))
    }

    pub(super) fn package(&self, path: &str) -> Result<Vec<u8>, ServiceError> {
        let ticket = path
            .strip_prefix("/node-package/")
            .ok_or_else(|| invalid("invalid package path"))?;
        let pairing = self
            .lock()?
            .listener
            .as_ref()
            .and_then(|l| l.invites.get(ticket))
            .filter(|(created, _)| created.elapsed() < INVITE_TTL)
            .map(|(_, p)| p.clone())
            .ok_or_else(|| invalid("enrollment package expired or consumed"))?;
        let dir = std::env::current_exe()?
            .parent()
            .ok_or_else(|| invalid("missing executable directory"))?
            .to_path_buf();
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for name in WINDOWS_SERVICE_REQUIRED_PAYLOAD_FILES {
            writer.start_file(*name, options).map_err(invalid)?;
            std::io::copy(&mut fs::File::open(dir.join(name))?, &mut writer)?;
        }
        writer
            .start_file("pairing.json", options)
            .map_err(invalid)?;
        serde_json::to_writer(&mut writer, &pairing)?;
        writer.start_file("Install.cmd", options).map_err(invalid)?;
        writer.write_all(
            b"@echo off\r\n\"%~dp0dbgatlas.exe\" node install\r\nif errorlevel 1 pause\r\n",
        )?;
        writer
            .start_file("Uninstall.cmd", options)
            .map_err(invalid)?;
        writer.write_all(
            b"@echo off\r\n\"%~dp0dbgatlas.exe\" node uninstall\r\nif errorlevel 1 pause\r\n",
        )?;
        Ok(writer.finish().map_err(invalid)?.into_inner())
    }

    fn authenticate(
        &self,
        history: &HistoryStore,
        peer: IpAddr,
        node: &NodeIdentity,
    ) -> Result<bool, ServiceError> {
        if !node.valid() {
            return Ok(false);
        }
        let key_hash = fingerprint(node.key.as_bytes());
        let mut state = self.lock()?;
        let Some(listener) = &mut state.listener else {
            return Ok(false);
        };
        let peer = peer.to_string();
        let now = now_ms();
        if history.touch_node(
            &node.environment_id,
            &key_hash,
            &node.computer,
            &node.version,
            &peer,
            now,
        )? {
            listener
                .heartbeats
                .insert(node.environment_id.clone(), Instant::now());
            return Ok(true);
        }
        let Some((created, pairing)) = listener.invites.get(&node.ticket) else {
            return Ok(false);
        };
        if created.elapsed() >= INVITE_TTL || pairing.environment_id != node.environment_id {
            return Ok(false);
        }
        history.register_node(
            &node.environment_id,
            &key_hash,
            &node.computer,
            &node.version,
            &peer,
            now,
        )?;
        listener.invites.remove(&node.ticket);
        listener
            .heartbeats
            .insert(node.environment_id.clone(), Instant::now());
        Ok(true)
    }

    pub(super) fn accept(self: &Arc<Self>, history: &HistoryStore, shutdown: &ServiceShutdown) {
        self.tunnels.tick();
        if self
            .lock()
            .is_ok_and(|s| s.retry_at.is_some_and(|t| Instant::now() >= t))
        {
            self.restore(history);
        }
        if self.clients.load(Ordering::Relaxed) >= MAX_CLIENTS {
            return;
        }
        let accepted = self.lock().ok().and_then(|s| {
            let l = s.listener.as_ref()?;
            l.socket
                .accept()
                .ok()
                .map(|(tcp, peer)| (tcp, peer, l.tls.clone()))
        });
        let Some((tcp, peer, tls)) = accepted else {
            return;
        };
        let gateway = self.clone();
        let history = history.clone();
        self.clients.fetch_add(1, Ordering::Relaxed);
        shutdown.handler_started();
        let shutdown = shutdown.clone();
        std::thread::spawn(move || {
            let _ = gateway.serve(tcp, peer.ip(), tls, &history);
            gateway.clients.fetch_sub(1, Ordering::Relaxed);
            shutdown.handler_finished();
        });
    }

    fn serve(
        &self,
        tcp: TcpStream,
        peer: IpAddr,
        tls: Arc<ServerConfig>,
        history: &HistoryStore,
    ) -> Result<(), ServiceError> {
        tcp.set_nonblocking(false)?;
        let mut stream = StreamOwned::new(
            ServerConnection::new(tls).map_err(invalid)?,
            TimedSocket::new(tcp, Duration::from_secs(5)),
        );
        let request = rpc_http::read_http_request_bounded(
            &mut stream,
            crate::dump_protocol::MAX_NODE_MESSAGE,
        )?;
        if request.method == "POST"
            && matches!(
                request.path.as_str(),
                tunnel_wire::POLL_PATH | tunnel_wire::CONNECT_PATH
            )
        {
            return self.serve_tunnel(stream, history, peer, &request);
        }
        if request.method == "GET" && request.path.starts_with("/node-package/") {
            match self.package(&request.path) {
                Ok(bytes) => {
                    stream.sock.allow_transfer(Duration::from_secs(90));
                    write_package(&mut stream, &bytes)?;
                }
                Err(_) => stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )?,
            }
        } else if request.method == "POST"
            && matches!(
                request.path.as_str(),
                env_wire::POLL_PATH | env_wire::FILE_PATH
            )
        {
            self.serve_environment(&mut stream, history, peer, &request.path, &request.body)?;
        } else if request.method == "POST" && request.path == "/v1/dumps" {
            let poll: crate::dump_protocol::Poll = serde_json::from_slice(&request.body)?;
            if poll.observations.len() > crate::dump_protocol::MAX_SESSIONS
                || poll.accepted.len() > 128
            {
                return Err(invalid(
                    "node poll exceeds observation or acknowledgement limits",
                ));
            }
            let authenticated = self.authenticate(history, peer, &poll.identity)?;
            // Serialize revocation/disable with selection of work for this connection.
            let state = self.lock()?;
            if authenticated
                && state
                    .listener
                    .as_ref()
                    .is_some_and(|l| l.heartbeats.contains_key(&poll.identity.environment_id))
            {
                let bytes = serde_json::to_vec(&self.dumps.poll(poll)?)?;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                )?;
                drop(state);
                stream.write_all(&bytes)?;
            } else {
                stream.write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )?;
            }
        } else {
            let ok = if request.method == "POST" && request.path == "/v1/heartbeat" {
                match serde_json::from_slice(&request.body) {
                    Ok(node) => self.authenticate(history, peer, &node)?,
                    Err(_) => false,
                }
            } else {
                false
            };
            let status = if ok {
                "204 No Content"
            } else {
                "403 Forbidden"
            };
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )?;
        }
        stream.conn.send_close_notify();
        stream.flush()?;
        Ok(())
    }

    pub(super) fn start_tunnel(
        &self,
        id: String,
        target: SocketAddr,
        port: u16,
    ) -> Result<Value, ServiceError> {
        let state = self.lock()?;
        if state.listener.is_none() {
            return Err(invalid("node listener is disabled"));
        }
        self.tunnels.start(id, target, port)
    }

    fn serve_tunnel(
        &self,
        mut stream: StreamOwned<ServerConnection, TimedSocket>,
        history: &HistoryStore,
        peer: IpAddr,
        request: &rpc_http::HttpRequest,
    ) -> Result<(), ServiceError> {
        fn finish(
            mut stream: StreamOwned<ServerConnection, TimedSocket>,
            status: &str,
            body: &[u8],
        ) -> Result<(), ServiceError> {
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )?;
            stream.write_all(body)?;
            stream.conn.send_close_notify();
            stream.flush()?;
            Ok(())
        }
        if request.path == tunnel_wire::POLL_PATH {
            let poll: tunnel_wire::Poll = serde_json::from_slice(&request.body)?;
            if !self.authenticate(history, peer, &poll.identity)? {
                return finish(stream, "403 Forbidden", &[]);
            }
            let offers = {
                let state = self.lock()?;
                state
                    .listener
                    .as_ref()
                    .filter(|listener| {
                        listener
                            .heartbeats
                            .contains_key(&poll.identity.environment_id)
                    })
                    .map(|_| self.tunnels.poll(poll))
                    .transpose()?
            };
            return match offers {
                Some(offers) => finish(stream, "200 OK", &serde_json::to_vec(&offers)?),
                None => finish(stream, "403 Forbidden", &[]),
            };
        }
        let connect: tunnel_wire::Connect = serde_json::from_slice(&request.body)?;
        if request.headers.get("upgrade").map(String::as_str) != Some("dbgatlas-tunnel") {
            return finish(stream, "400 Bad Request", &[]);
        }
        if !self.authenticate(history, peer, &connect.identity)? {
            return finish(stream, "403 Forbidden", &[]);
        }
        let pending = {
            let state = self.lock()?;
            if state.listener.as_ref().is_none_or(|listener| {
                !listener
                    .heartbeats
                    .contains_key(&connect.identity.environment_id)
            }) {
                Err(invalid("node is not active"))
            } else {
                self.tunnels.connect(connect)
            }
        };
        let pending = match pending {
            Ok(pending) => pending,
            Err(_) => return finish(stream, "404 Not Found", &[]),
        };
        let super::host_tunnel::Connection { stream: tcp, lease } = pending;
        stream.write_all(tunnel_wire::UPGRADE)?;
        stream.flush()?;
        stream.sock.allow_transfer(Duration::from_secs(4));
        std::thread::Builder::new()
            .name("controller-tunnel-stream".into())
            .spawn(move || {
                let mut ready = [0];
                if stream.read_exact(&mut ready).is_err() || ready != [1] {
                    if !lease.stop.load(Ordering::Relaxed) {
                        lease.record_failure();
                    }
                    return;
                }
                let _ = tunnel_wire::relay(
                    tcp,
                    stream.sock.into_tcp(),
                    rustls::Connection::Server(stream.conn),
                    &lease.stop,
                );
            })?;
        Ok(())
    }

    fn serve_environment(
        &self,
        mut stream: impl Write,
        history: &HistoryStore,
        peer: IpAddr,
        path: &str,
        body: &[u8],
    ) -> Result<(), ServiceError> {
        let authentic = |identity: &NodeIdentity| self.authenticate(history, peer, identity);
        let response = if path == env_wire::POLL_PATH {
            let poll: env_wire::Poll = serde_json::from_slice(body)?;
            if !poll.metadata.valid() || !authentic(&poll.identity)? {
                None
            } else {
                // Serialize selection of work with administrative revocation.
                let state = self.lock()?;
                if state
                    .listener
                    .as_ref()
                    .is_some_and(|l| l.heartbeats.contains_key(&poll.identity.environment_id))
                {
                    history.save_environment_metadata(
                        &poll.identity.environment_id,
                        &serde_json::to_value(&poll.metadata)?,
                    )?;
                    Some(serde_json::to_vec(&self.environments.poll(poll)?)?)
                } else {
                    None
                }
            }
        } else {
            let file: env_wire::FileRequest = serde_json::from_slice(body)?;
            if !authentic(&file.identity)? {
                None
            } else {
                let state = self.lock()?;
                if state
                    .listener
                    .as_ref()
                    .is_some_and(|l| l.heartbeats.contains_key(&file.identity.environment_id))
                {
                    let response = match self.environments.file(file) {
                        Ok(data) => env_wire::FileResponse { data, error: None },
                        Err(error) => env_wire::FileResponse {
                            data: None,
                            error: Some(error.to_string()),
                        },
                    };
                    Some(serde_json::to_vec(&response)?)
                } else {
                    None
                }
            }
        };
        if let Some(response) = response {
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len()
            )?;
            stream.write_all(&response)?;
        } else {
            stream.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )?;
        }
        Ok(())
    }
}

pub(super) fn write_package(stream: &mut impl Write, bytes: &[u8]) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Disposition: attachment; filename=\"DbgAtlas-Node-Windows.zip\"\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        bytes.len()
    )?;
    stream.write_all(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> SocketAddr {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
    }

    #[test]
    fn environment_batch_limits_concurrency_and_retains_partial_results() {
        let temp = tempfile::tempdir().unwrap();
        let mut host = ServiceHost::with_mock_workers();
        host.history = HistoryStore::new(temp.path().join("history.sqlite3"));
        let bind = endpoint();
        let enroll = |name: &str| {
            let invite = host.node_gateway.invite(&host.history, bind).unwrap();
            let ticket = invite["download"]
                .as_str()
                .unwrap()
                .rsplit('/')
                .next()
                .unwrap();
            let environment_id = host
                .node_gateway
                .lock()
                .unwrap()
                .listener
                .as_ref()
                .unwrap()
                .invites[ticket]
                .1
                .environment_id
                .clone();
            let identity = NodeIdentity {
                environment_id,
                ticket: ticket.into(),
                key: uuid::Uuid::new_v4().to_string(),
                computer: name.into(),
                version: "test".into(),
            };
            assert!(
                host.node_gateway
                    .authenticate(&host.history, bind.ip(), &identity)
                    .unwrap()
            );
            identity
        };
        let a = enroll("A");
        let b = enroll("B");
        let c = enroll("C");
        let offline = enroll("Offline");
        host.node_gateway
            .lock()
            .unwrap()
            .listener
            .as_mut()
            .unwrap()
            .heartbeats
            .remove(&offline.environment_id);
        let generation = uuid::Uuid::new_v4();
        let poll = |node: &NodeIdentity, receipt| {
            host.node_gateway
                .environments
                .poll(env_wire::Poll {
                    identity: node.clone(),
                    instance: generation,
                    metadata: Default::default(),
                    receipt,
                })
                .unwrap()
                .request
        };
        for node in [&a, &b, &c] {
            assert!(poll(node, None).is_none());
        }
        let batch = host.submit_environment_batch(Some(json!({
            "project_root":temp.path().join("project"),"command":"Write-Output batch",
            "aliases":["A","B","C","Offline"],"environment_ids":[a.environment_id],"max_parallel":2
        }))).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        let receive = |node: &NodeIdentity| loop {
            if let Some(request) = poll(node, None) {
                break request.id;
            }
            assert!(Instant::now() < deadline, "child was not dispatched");
            std::thread::sleep(Duration::from_millis(10));
        };
        let aid = receive(&a);
        let bid = receive(&b);
        assert!(poll(&c, None).is_none());
        let finish = |node: &NodeIdentity, id: OperationRef| {
            assert!(
                poll(
                    node,
                    Some(env_wire::Receipt {
                        id,
                        outcome: env_wire::Outcome::Exec {
                            exit_code: 0,
                            timed_out: false,
                            stdout: "batch".into(),
                            stderr: String::new(),
                            stdout_truncated: false,
                            stderr_truncated: false,
                        }
                    })
                )
                .is_none()
            );
        };
        finish(&a, aid.clone());
        let cid = receive(&c);
        finish(&b, bid);
        finish(&c, cid);
        let id = batch["execution_id"].clone();
        let result = host
            .execution_get(Some(json!({"execution_id":id,"wait_ms":3000})))
            .unwrap();
        assert_eq!(result["summary"], "3/4 environments succeeded");
        assert_eq!(result["result"]["targets"][3]["status"], "failed");
        assert_eq!(
            result["result"]["targets"][3]["summary"],
            "json-rpc error: environment is offline"
        );
        let child = host
            .execution_get(Some(json!({"execution_id":aid})))
            .unwrap();
        assert_eq!(child["parent_execution_id"], id);
        assert_eq!(child["result"]["stdout"], "batch");
        let mut restarted = ServiceHost::with_mock_workers();
        restarted.history = host.history.clone();
        assert_eq!(
            restarted
                .execution_get(Some(json!({"execution_id":id})))
                .unwrap(),
            result
        );
    }

    #[test]
    fn enrollment_is_single_use_and_reconnection_requires_the_original_key() {
        let temp = tempfile::tempdir().unwrap();
        let db = HistoryStore::new(temp.path().join("history.sqlite3"));
        let gateway = Gateway::default();
        let bind = endpoint();
        let invite = gateway.invite(&db, bind).unwrap();
        let ticket = invite["download"]
            .as_str()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap();
        let id = gateway.lock().unwrap().listener.as_ref().unwrap().invites[ticket]
            .1
            .environment_id
            .clone();
        let mut node = NodeIdentity {
            environment_id: id.clone(),
            ticket: ticket.into(),
            key: uuid::Uuid::new_v4().to_string(),
            computer: "test-machine".into(),
            version: "1".into(),
        };
        let key = node.key.clone();
        assert!(gateway.authenticate(&db, bind.ip(), &node).unwrap());
        assert!(
            gateway
                .package(invite["download"].as_str().unwrap())
                .is_err()
        );
        node.key = uuid::Uuid::new_v4().to_string();
        assert!(!gateway.authenticate(&db, bind.ip(), &node).unwrap());
        drop(gateway);
        let restored = Gateway::default();
        restored.restore(&db);
        assert_eq!(
            restored.status(&db).unwrap()["environments"][0]["online"],
            false
        );
        node.key = key;
        assert!(restored.authenticate(&db, bind.ip(), &node).unwrap());
        let status = restored.status(&db).unwrap();
        assert_eq!(status["environments"][0]["online"], true);
        assert!(!status.to_string().contains(&node.key));
        assert!(db.revoke_node(&id).unwrap());
        assert!(!restored.authenticate(&db, bind.ip(), &node).unwrap());
    }

    #[test]
    fn expired_packages_and_stopped_listeners_do_not_register_nodes() {
        let temp = tempfile::tempdir().unwrap();
        let db = HistoryStore::new(temp.path().join("history.sqlite3"));
        let gateway = Gateway::default();
        let bind = endpoint();
        let offer = gateway.invite(&db, bind).unwrap();
        let path = offer["download"].as_str().unwrap();
        let ticket = path.rsplit('/').next().unwrap();
        let id = {
            let mut s = gateway.lock().unwrap();
            let entry = s
                .listener
                .as_mut()
                .unwrap()
                .invites
                .get_mut(ticket)
                .unwrap();
            entry.0 = Instant::now() - INVITE_TTL;
            entry.1.environment_id.clone()
        };
        let node = NodeIdentity {
            environment_id: id,
            ticket: ticket.into(),
            key: uuid::Uuid::new_v4().to_string(),
            computer: "expired".into(),
            version: "1".into(),
        };
        assert!(gateway.package(path).is_err());
        assert!(!gateway.authenticate(&db, bind.ip(), &node).unwrap());
        gateway.disable(&db).unwrap();
        gateway.restore(&db);
        assert!(gateway.status(&db).unwrap()["bind"].is_null());
        assert!(db.remote_environments().unwrap().is_empty());
    }

    #[test]
    fn enabled_listener_recovers_from_temporary_bind_failure() {
        let temp = tempfile::tempdir().unwrap();
        let db = HistoryStore::new(temp.path().join("history.sqlite3"));
        let gateway = Gateway::default();
        let bind = endpoint();
        gateway.invite(&db, bind).unwrap();
        drop(gateway);
        let busy = TcpListener::bind(bind).unwrap();
        let restored = Arc::new(Gateway::default());
        restored.restore(&db);
        assert!(restored.lock().unwrap().retry_at.is_some());
        drop(busy);
        restored.lock().unwrap().retry_at = Some(Instant::now());
        restored.accept(&db, &ServiceShutdown::new());
        assert_eq!(restored.status(&db).unwrap()["bind"], bind.to_string());
    }

    #[test]
    fn remote_selector_cannot_fall_back_to_a_local_worker() {
        let host = ServiceHost::with_mock_workers();
        for method in [
            "session.open",
            "debug.session.create",
            "recording.start",
            "recording.ttd",
        ] {
            let err = host
                .dispatch_registered_method(
                    method_spec(method).unwrap(),
                    Some(json!({"environment_id":"node-unavailable"})),
                )
                .unwrap_err();
            assert!(err.to_string().contains("remote"));
        }
        assert!(host.lock_state().unwrap().sessions.is_empty());
    }
}
