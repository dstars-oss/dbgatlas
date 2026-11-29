use crate::environment_node::plain;
use crate::node_client::Client;
use crate::tunnel_transport as wire;
use std::fs::{self, File};
use std::io::{self, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub(crate) const CONFIG_FILE: &str = "forwarding.json";
const DIAL_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) fn configure(dir: &Path, mut targets: Vec<SocketAddr>) -> io::Result<()> {
    plain(dir, true)?;
    let config = dir.join(CONFIG_FILE);
    if targets.is_empty() {
        return match fs::remove_file(&config) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        };
    }
    targets.sort_unstable();
    targets.dedup();
    if targets.len() > wire::MAX_TARGETS || !targets.iter().all(wire::valid_target) {
        return Err(io::Error::other(
            "configure 1 to 32 explicit IP:port targets",
        ));
    }
    let mut staging = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut staging, &targets)?;
    staging.as_file().sync_all()?;
    staging.persist(config).map_err(|e| e.error)?;
    Ok(())
}

pub(crate) struct Agent {
    stop: Arc<AtomicBool>,
    supervisor: Option<JoinHandle<()>>,
}

struct Worker {
    id: Uuid,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Agent {
    pub(crate) fn start(dir: &Path, client: &Client) -> Option<Self> {
        let path = dir.join(CONFIG_FILE);
        plain(&path, false).ok()?;
        let file = File::open(path).ok()?;
        if file.metadata().ok()?.len() > 8192 {
            return None;
        }
        let targets: Vec<SocketAddr> = serde_json::from_reader(file).ok()?;
        if targets.is_empty()
            || targets.len() > wire::MAX_TARGETS
            || !targets.iter().all(wire::valid_target)
        {
            return None;
        }
        let client = client.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let signal = stop.clone();
        let supervisor = thread::Builder::new()
            .name("tunnel-node".into())
            .spawn(move || {
                let instance = Uuid::new_v4();
                let mut workers: Vec<Worker> = Vec::new();
                let poll = wire::Poll {
                    identity: client.identity.clone(),
                    instance,
                    targets,
                };
                let Ok(body) = serde_json::to_vec(&poll) else {
                    return;
                };
                let mut last_contact = Instant::now();
                while !signal.load(Ordering::Relaxed) {
                    workers.retain(|worker| !worker.thread.is_finished());
                    match client
                        .post(wire::POLL_PATH, &body, 200)
                        .and_then(|bytes| Ok(serde_json::from_slice::<wire::Delivery>(&bytes)?))
                    {
                        Ok(delivery) => {
                            last_contact = Instant::now();
                            // Control polling cancels a lease even if the data relay
                            // is half-closed or both sockets are backpressured.
                            for worker in &workers {
                                if !delivery.connections.contains(&worker.id) {
                                    worker.stop.store(true, Ordering::Relaxed);
                                }
                            }
                            for offer in delivery
                                .offers
                                .into_iter()
                                .filter(|offer| poll.targets.contains(&offer.target))
                            {
                                if workers.len() >= 128 || signal.load(Ordering::Relaxed) {
                                    break;
                                }
                                let client = client.clone();
                                let id = offer.connection_id;
                                let stop = Arc::new(AtomicBool::new(false));
                                let signal = stop.clone();
                                if let Ok(worker) = thread::Builder::new()
                                    .name("tunnel-stream".into())
                                    .spawn(move || {
                                        let _ = connect(&client, instance, offer, &signal);
                                    })
                                {
                                    workers.push(Worker {
                                        id,
                                        stop,
                                        thread: worker,
                                    });
                                }
                            }
                        }
                        Err(error)
                            if error.kind() == io::ErrorKind::PermissionDenied
                                || last_contact.elapsed() >= wire::NODE_TTL =>
                        {
                            for worker in &workers {
                                worker.stop.store(true, Ordering::Relaxed);
                            }
                        }
                        Err(_) => {}
                    }
                    thread::sleep(Duration::from_millis(400));
                }
                for worker in &workers {
                    worker.stop.store(true, Ordering::Relaxed);
                }
                for worker in workers {
                    let _ = worker.thread.join();
                }
            })
            .ok()?;
        Some(Self {
            stop,
            supervisor: Some(supervisor),
        })
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(supervisor) = self.supervisor.take() {
            let _ = supervisor.join();
        }
    }
}

fn connect(
    client: &Client,
    instance: Uuid,
    offer: wire::Offer,
    stop: &AtomicBool,
) -> io::Result<()> {
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    let body = serde_json::to_vec(&wire::Connect {
        identity: client.identity.clone(),
        instance,
        connection_id: offer.connection_id,
    })?;
    let mut stream = client.open_tunnel(&body)?;
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    stream.sock.allow_transfer(Duration::from_secs(4));
    let target = TcpStream::connect_timeout(&offer.target, DIAL_TIMEOUT);
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    stream.write_all(&[u8::from(target.is_ok())])?;
    stream.flush()?;
    match target {
        Ok(tcp) => wire::relay(
            tcp,
            stream.sock.into_tcp(),
            rustls::Connection::Client(stream.conn),
            stop,
        ),
        Err(_) => Ok(()),
    }
}
