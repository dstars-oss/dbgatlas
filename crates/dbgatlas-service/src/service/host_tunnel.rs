use super::*;
use crate::tunnel_transport as wire;
use std::collections::{HashSet, VecDeque};
use uuid::Uuid;

const MAX_TUNNELS: usize = 16;
const MAX_CONNECTIONS_PER_TUNNEL: usize = 8;
const OFFER_TIMEOUT: Duration = Duration::from_secs(10);
use wire::NODE_TTL;

#[derive(Default)]
pub(super) struct Hub(Mutex<State>);

#[derive(Default)]
struct State {
    nodes: HashMap<String, Node>,
    entries: HashMap<Uuid, Tunnel>,
}

struct Node {
    instance: Uuid,
    seen: Instant,
    targets: HashSet<SocketAddr>,
}

struct Tunnel {
    environment_id: String,
    target: SocketAddr,
    listener: TcpListener,
    local_address: SocketAddr,
    pending: VecDeque<Pending>,
    live: Arc<Mutex<HashSet<Uuid>>>,
    stop: Arc<AtomicBool>,
    connection_failures: Arc<AtomicU64>,
}

struct Pending {
    id: Uuid,
    stream: TcpStream,
    accepted: Instant,
    offered: bool,
}

pub(super) struct Connection {
    pub(super) stream: TcpStream,
    pub(super) lease: Lease,
}

pub(super) struct Lease {
    pub(super) stop: Arc<AtomicBool>,
    live: Arc<Mutex<HashSet<Uuid>>>,
    id: Uuid,
    connection_failures: Arc<AtomicU64>,
}

impl Lease {
    pub(super) fn record_failure(&self) {
        self.connection_failures.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.live.lock().unwrap().remove(&self.id);
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Tunnel {
    fn view(&self, id: &Uuid) -> Value {
        json!({
            "tunnel_id":id,"environment_id":self.environment_id,"local_address":self.local_address,
            "remote_address":self.target,"active_connections":self.live.lock().unwrap().len(),
            "pending_connections":self.pending.len(),"connection_failures":self.connection_failures.load(Ordering::Relaxed),
        })
    }
}

fn invalid(message: impl Into<String>) -> ServiceError {
    ServiceError::Rpc(message.into())
}

impl Hub {
    pub(super) fn targets(&self, id: &str) -> Option<Vec<SocketAddr>> {
        let state = self.0.lock().unwrap();
        let node = state
            .nodes
            .get(id)
            .filter(|node| node.seen.elapsed() < NODE_TTL)?;
        let mut targets = node.targets.iter().copied().collect::<Vec<_>>();
        targets.sort_unstable();
        (!targets.is_empty()).then_some(targets)
    }

    pub(super) fn reset(&self) {
        *self.0.lock().unwrap() = State::default();
    }

    pub(super) fn retire(&self, id: &str) {
        let mut state = self.0.lock().unwrap();
        state.nodes.remove(id);
        state
            .entries
            .retain(|_, tunnel| tunnel.environment_id != id);
    }

    pub(super) fn start(
        &self,
        environment_id: String,
        target: SocketAddr,
        port: u16,
    ) -> Result<Value, ServiceError> {
        let mut state = self.0.lock().unwrap();
        let node = state
            .nodes
            .get(&environment_id)
            .filter(|n| n.seen.elapsed() < NODE_TTL)
            .ok_or_else(|| invalid("environment is offline or TCP forwarding is disabled"))?;
        if !node.targets.contains(&target) {
            return Err(invalid(
                "remote address is not allowed by the node's forwarding configuration",
            ));
        }
        if state.entries.len() >= MAX_TUNNELS {
            return Err(invalid("too many active tunnels"));
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
        listener.set_nonblocking(true)?;
        let entry = Tunnel {
            environment_id,
            target,
            local_address: listener.local_addr()?,
            listener,
            pending: VecDeque::new(),
            live: Arc::default(),
            stop: Arc::new(AtomicBool::new(false)),
            connection_failures: Arc::default(),
        };
        let id = Uuid::new_v4();
        let view = entry.view(&id);
        state.entries.insert(id, entry);
        Ok(view)
    }

    pub(super) fn list(&self, environment_id: Option<&str>) -> Value {
        let state = self.0.lock().unwrap();
        let mut entries = state
            .entries
            .iter()
            .filter(|(_, entry)| environment_id.is_none_or(|id| entry.environment_id == id))
            .map(|(id, entry)| entry.view(id))
            .collect::<Vec<_>>();
        entries.sort_by_key(|value| value["tunnel_id"].as_str().unwrap().to_string());
        json!({"tunnels": entries})
    }

    pub(super) fn stop(&self, id: Option<Uuid>) -> Value {
        let mut state = self.0.lock().unwrap();
        match id {
            Some(id) => json!({"stopped":usize::from(state.entries.remove(&id).is_some())}),
            None => {
                let stopped = state.entries.len();
                state.entries.clear();
                json!({"stopped":stopped})
            }
        }
    }

    pub(super) fn tick(&self) {
        let mut state = self.0.lock().unwrap();
        let State { nodes, entries } = &mut *state;
        nodes.retain(|_, node| node.seen.elapsed() < NODE_TTL);
        entries.retain(|_, tunnel| nodes.contains_key(&tunnel.environment_id));
        for tunnel in entries.values_mut() {
            expire(tunnel);
            if tunnel.pending.len() + tunnel.live.lock().unwrap().len()
                >= MAX_CONNECTIONS_PER_TUNNEL
            {
                continue;
            }
            if let Ok((stream, _)) = tunnel.listener.accept() {
                tunnel.pending.push_back(Pending {
                    id: Uuid::new_v4(),
                    stream,
                    accepted: Instant::now(),
                    offered: false,
                });
            }
        }
    }

    pub(super) fn poll(&self, poll: wire::Poll) -> Result<wire::Delivery, ServiceError> {
        if poll.targets.is_empty()
            || poll.targets.len() > wire::MAX_TARGETS
            || !poll.targets.iter().all(wire::valid_target)
        {
            return Err(invalid("invalid node forwarding configuration"));
        }
        let mut state = self.0.lock().unwrap();
        let id = poll.identity.environment_id;
        let targets: HashSet<_> = poll.targets.into_iter().collect();
        let same_instance = state
            .nodes
            .get(&id)
            .is_some_and(|node| node.instance == poll.instance && node.seen.elapsed() < NODE_TTL);
        state.entries.retain(|_, tunnel| {
            tunnel.environment_id != id || (same_instance && targets.contains(&tunnel.target))
        });
        state.nodes.insert(
            id.clone(),
            Node {
                instance: poll.instance,
                seen: Instant::now(),
                targets,
            },
        );
        let mut delivery = wire::Delivery {
            offers: vec![],
            connections: vec![],
        };
        for tunnel in state
            .entries
            .values_mut()
            .filter(|tunnel| tunnel.environment_id == id)
        {
            expire(tunnel);
            delivery
                .connections
                .extend(tunnel.live.lock().unwrap().iter().copied());
            delivery
                .connections
                .extend(tunnel.pending.iter().map(|p| p.id));
            for pending in tunnel.pending.iter_mut().filter(|pending| !pending.offered) {
                pending.offered = true;
                delivery.offers.push(wire::Offer {
                    connection_id: pending.id,
                    target: tunnel.target,
                });
            }
        }
        Ok(delivery)
    }

    pub(super) fn connect(&self, offer: wire::Connect) -> Result<Connection, ServiceError> {
        let mut state = self.0.lock().unwrap();
        let id = offer.identity.environment_id;
        if !state
            .nodes
            .get(&id)
            .is_some_and(|node| node.instance == offer.instance && node.seen.elapsed() < NODE_TTL)
        {
            return Err(invalid(
                "forwarding connection belongs to a different node instance",
            ));
        }
        for tunnel in state
            .entries
            .values_mut()
            .filter(|tunnel| tunnel.environment_id == id)
        {
            expire(tunnel);
            if let Some(index) = tunnel
                .pending
                .iter()
                .position(|p| p.id == offer.connection_id && p.offered)
            {
                let pending = tunnel.pending.remove(index).unwrap();
                tunnel.live.lock().unwrap().insert(pending.id);
                let lease = Lease {
                    stop: tunnel.stop.clone(),
                    live: tunnel.live.clone(),
                    id: pending.id,
                    connection_failures: tunnel.connection_failures.clone(),
                };
                return Ok(Connection {
                    stream: pending.stream,
                    lease,
                });
            }
        }
        Err(invalid("no pending forwarding connection"))
    }
}

fn expire(tunnel: &mut Tunnel) {
    let size = tunnel.pending.len();
    tunnel
        .pending
        .retain(|p| p.accepted.elapsed() < OFFER_TIMEOUT);
    tunnel
        .connection_failures
        .fetch_add((size - tunnel.pending.len()) as u64, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_client::NodeIdentity;

    fn node() -> NodeIdentity {
        NodeIdentity {
            environment_id: format!("node-{}", Uuid::new_v4()),
            ticket: Uuid::new_v4().to_string(),
            key: Uuid::new_v4().to_string(),
            computer: "test".into(),
            version: "test".into(),
        }
    }

    #[test]
    fn tunnel_claim_is_single_use_and_bound_to_node_and_instance() {
        let hub = Hub::default();
        let a = node();
        let b = node();
        let instance = Uuid::new_v4();
        let target: SocketAddr = "127.0.0.1:8181".parse().unwrap();
        let poll = |node: &NodeIdentity, instance| {
            hub.poll(wire::Poll {
                identity: node.clone(),
                instance,
                targets: vec![target],
            })
            .unwrap()
        };
        poll(&a, instance);
        poll(&b, instance);
        assert!(
            hub.start(
                a.environment_id.clone(),
                "127.0.0.1:8182".parse().unwrap(),
                0
            )
            .is_err()
        );
        let value = hub.start(a.environment_id.clone(), target, 0).unwrap();
        let port: SocketAddr = serde_json::from_value(value["local_address"].clone()).unwrap();
        let stream = TcpStream::connect(port).unwrap();
        hub.tick();
        let offer = poll(&a, instance).offers.pop().unwrap();
        let claim = |node: &NodeIdentity, instance| {
            hub.connect(wire::Connect {
                identity: node.clone(),
                instance,
                connection_id: offer.connection_id,
            })
        };
        assert!(claim(&b, instance).is_err());
        assert!(claim(&a, Uuid::new_v4()).is_err());
        let active = claim(&a, instance).unwrap();
        assert!(claim(&a, instance).is_err());
        assert_eq!(hub.list(None)["tunnels"][0]["active_connections"], 1);
        poll(&a, Uuid::new_v4());
        assert!(active.lease.stop.load(Ordering::Relaxed));
        assert_eq!(hub.list(None)["tunnels"], json!([]));
        drop(active);
        drop(stream);
        assert!(TcpStream::connect_timeout(&port, Duration::from_millis(250)).is_err());
    }
}

impl ServiceHost {
    pub(super) fn environment_tunnel(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, ServiceError> {
        match method {
            "environment.tunnel.start" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Start {
                    environment_id: String,
                    remote_address: SocketAddr,
                    local_port: Option<u16>,
                }
                let p: Start = serde_json::from_value(params)?;
                self.node_gateway.start_tunnel(
                    p.environment_id,
                    p.remote_address,
                    p.local_port.unwrap_or(0),
                )
            }
            "environment.tunnel.list" => {
                #[derive(Default, Deserialize)]
                #[serde(deny_unknown_fields)]
                struct List {
                    environment_id: Option<String>,
                }
                let p: List = if params.is_null() {
                    List::default()
                } else {
                    serde_json::from_value(params)?
                };
                Ok(self.node_gateway.tunnels.list(p.environment_id.as_deref()))
            }
            "environment.tunnel.stop" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Stop {
                    tunnel_id: Option<Uuid>,
                    #[serde(default)]
                    all: bool,
                }
                let p: Stop = serde_json::from_value(params)?;
                if p.tunnel_id.is_some() == p.all {
                    return Err(invalid("choose tunnel_id or all=true"));
                }
                Ok(self.node_gateway.tunnels.stop(p.tunnel_id))
            }
            _ => Err(invalid("unknown tunnel method")),
        }
    }
}
