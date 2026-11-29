use crate::node_client::NodeIdentity;
use rustls::Connection;
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use uuid::Uuid;

pub(crate) const POLL_PATH: &str = "/v1/tunnels/poll";
pub(crate) const CONNECT_PATH: &str = "/v1/tunnels/connect";
pub(crate) const CAPABILITY: &str = "environment.tunnel.v1";
pub(crate) const UPGRADE: &[u8] =
    b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: dbgatlas-tunnel\r\n\r\n";
pub(crate) const MAX_TARGETS: usize = 32;
pub(crate) const NODE_TTL: Duration = Duration::from_secs(12);

pub(crate) fn valid_target(addr: &SocketAddr) -> bool {
    let ip = addr.ip();
    addr.port() != 0
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !matches!(ip, std::net::IpAddr::V4(ip) if ip.is_broadcast())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Poll {
    pub identity: NodeIdentity,
    pub instance: Uuid,
    pub targets: Vec<SocketAddr>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Offer {
    pub connection_id: Uuid,
    pub target: SocketAddr,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Delivery {
    pub offers: Vec<Offer>,
    /// Outstanding offers and active leases from the same controller snapshot.
    pub connections: Vec<Uuid>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Connect {
    pub identity: NodeIdentity,
    pub instance: Uuid,
    pub connection_id: Uuid,
}

/// After the authenticated HTTP upgrade, relay bytes and TCP half-closes.
/// Only one thread owns the TLS state, and both directions apply backpressure.
pub(crate) fn relay(
    mut tcp: TcpStream,
    mut network: TcpStream,
    tls: Connection,
    stop: &AtomicBool,
) -> io::Result<()> {
    let result = relay_streams(&mut tcp, &mut network, tls, stop);
    if result.is_err() || stop.load(Ordering::Relaxed) {
        abort_tcp(&tcp);
        abort_tcp(&network);
    }
    result
}

fn relay_streams(
    tcp: &mut TcpStream,
    network: &mut TcpStream,
    mut tls: Connection,
    stop: &AtomicBool,
) -> io::Result<()> {
    tcp.set_nonblocking(true)?;
    network.set_nonblocking(true)?;
    tcp.set_nodelay(true)?;
    network.set_nodelay(true)?;
    tls.set_buffer_limit(Some(64 * 1024));
    let mut inbound = Buffer::default();
    let mut outbound = Buffer::default();
    let mut tcp_eof = false;
    let mut tls_eof = false;
    while !stop.load(Ordering::Relaxed) {
        let mut progress = false;
        if !tcp_eof && outbound.empty() && !tls.wants_write() {
            match nonblocking(tcp.read(&mut outbound.bytes))? {
                Some(0) => {
                    tcp_eof = true;
                    tls.send_close_notify();
                    progress = true;
                }
                Some(n) => {
                    outbound.filled(n);
                    progress = true;
                }
                None => {}
            }
        }
        if !outbound.empty() {
            if let Some(n) = nonblocking(tls.writer().write(outbound.pending()))? {
                outbound.consume(n);
                progress |= n != 0;
            }
        }
        if tls.wants_write() {
            progress |= nonblocking(tls.write_tls(network))?.is_some_and(|n| n != 0);
        }
        if !tls_eof && inbound.empty() {
            match nonblocking(tls.reader().read(&mut inbound.bytes))? {
                Some(0) => {
                    tls_eof = true;
                    tcp.shutdown(Shutdown::Write)?;
                    progress = true;
                }
                Some(n) => {
                    inbound.filled(n);
                    progress = true;
                }
                None => {
                    if nonblocking(tls.read_tls(network))?.is_some() {
                        tls.process_new_packets().map_err(io::Error::other)?;
                        progress = true;
                    }
                }
            }
        }
        if !inbound.empty() {
            if let Some(n) = nonblocking(tcp.write(inbound.pending()))? {
                if n == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                inbound.consume(n);
                progress = true;
            }
        }
        if tcp_eof && tls_eof && !tls.wants_write() {
            return Ok(());
        }
        if !progress {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    Ok(())
}

fn abort_tcp(stream: &TcpStream) {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{LINGER, SO_LINGER, SOL_SOCKET, setsockopt};
        let value = LINGER {
            l_onoff: 1,
            l_linger: 0,
        };
        // An administratively canceled, half-closed socket must not linger
        // waiting for a peer that is deliberately holding its write side open.
        let result = unsafe {
            setsockopt(
                stream.as_raw_socket() as _,
                SOL_SOCKET,
                SO_LINGER,
                (&value as *const LINGER).cast(),
                std::mem::size_of::<LINGER>() as i32,
            )
        };
        if result == 0 {
            return;
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

fn nonblocking<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

struct Buffer {
    bytes: [u8; 16 * 1024],
    offset: usize,
    end: usize,
}

impl Default for Buffer {
    fn default() -> Self {
        Self {
            bytes: [0; 16 * 1024],
            offset: 0,
            end: 0,
        }
    }
}

impl Buffer {
    fn empty(&self) -> bool {
        self.offset == self.end
    }
    fn filled(&mut self, end: usize) {
        self.offset = 0;
        self.end = end;
    }
    fn pending(&self) -> &[u8] {
        &self.bytes[self.offset..self.end]
    }
    fn consume(&mut self, count: usize) {
        self.offset += count;
    }
}
