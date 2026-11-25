//! Loopback transport between a Windows service and its local worker.
use dbgatlas_worker_protocol::WORKER_PROTOCOL_VERSION;
use std::io::{self, BufRead, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

const MAX_JSONL_BYTES: usize = 1024 * 1024;
const PEER_CHECK_TIMEOUT: Duration = Duration::from_millis(500);
pub const WORKER_HEARTBEAT: u8 = 1;

pub fn connect_worker_channel(
    port: u16,
    service_pid: u32,
    deadline: Instant,
) -> io::Result<TcpStream> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let stream = TcpStream::connect_timeout(&addr, remaining(deadline)?)?;
    verify_peer(&stream, service_pid, deadline)?;
    let mut version = [0; 4];
    DeadlineReader {
        stream: &stream,
        deadline,
    }
    .read_exact(&mut version)?;
    if u32::from_be_bytes(version) != WORKER_PROTOCOL_VERSION {
        return Err(io::Error::other("worker TCP protocol version mismatch"));
    }
    stream.set_read_timeout(None)?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

pub(crate) struct WorkerTcpListener(TcpListener);

impl WorkerTcpListener {
    pub(crate) fn bind() -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        Ok(Self(listener))
    }

    pub(crate) fn port(&self) -> io::Result<u16> {
        Ok(self.0.local_addr()?.port())
    }

    pub(crate) fn accept(self, worker_pid: u32, deadline: Instant) -> io::Result<TcpStream> {
        loop {
            let budget = remaining(deadline)?;
            match self.0.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false)?;
                    match verify_peer(
                        &stream,
                        worker_pid,
                        deadline.min(Instant::now() + PEER_CHECK_TIMEOUT),
                    ) {
                        Ok(()) => {}
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::PermissionDenied
                                    | io::ErrorKind::TimedOut
                                    | io::ErrorKind::NotConnected
                                    | io::ErrorKind::ConnectionReset
                                    | io::ErrorKind::ConnectionAborted
                            ) =>
                        {
                            continue;
                        }
                        Err(error) => return Err(error),
                    }
                    stream.set_nodelay(true)?;
                    stream.set_write_timeout(Some(remaining(deadline)?))?;
                    stream.write_all(&WORKER_PROTOCOL_VERSION.to_be_bytes())?;
                    stream.set_write_timeout(None)?;
                    return Ok(stream);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(budget.min(Duration::from_millis(5)));
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(windows)]
fn verify_peer(stream: &TcpStream, expected_pid: u32, deadline: Instant) -> io::Result<()> {
    let (SocketAddr::V4(local), SocketAddr::V4(peer)) = (stream.local_addr()?, stream.peer_addr()?)
    else {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "worker TCP requires IPv4 loopback",
        ));
    };
    if *local.ip() != Ipv4Addr::LOCALHOST || *peer.ip() != Ipv4Addr::LOCALHOST {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "worker TCP requires IPv4 loopback",
        ));
    }

    // Match the peer's established socket, with the endpoints reversed.
    loop {
        let budget = remaining(deadline)?;
        if let Some(pid) = tcp_connection_owner(peer, local, deadline)? {
            return if pid == expected_pid {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "worker TCP peer PID mismatch",
                ))
            };
        }
        std::thread::sleep(budget.min(Duration::from_millis(5)));
    }
}

#[cfg(windows)]
fn tcp_connection_owner(
    local: std::net::SocketAddrV4,
    remote: std::net::SocketAddrV4,
    deadline: Instant,
) -> io::Result<Option<u32>> {
    use std::mem::{align_of, offset_of, size_of, size_of_val};
    use windows_sys::Win32::{
        Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR},
        NetworkManagement::IpHelper::{
            GetTcpTable2, MIB_TCP_STATE_ESTAB, MIB_TCPROW2, MIB_TCPTABLE2,
        },
    };

    const _: () = assert!(align_of::<u32>() >= align_of::<MIB_TCPTABLE2>());
    const ROW_OFFSET: usize = offset_of!(MIB_TCPTABLE2, table);
    let mut buffer = vec![0u32; 1024];
    loop {
        remaining(deadline)?;
        let mut bytes = size_of_val(buffer.as_slice()) as u32;
        let result = unsafe { GetTcpTable2(buffer.as_mut_ptr().cast(), &mut bytes, 0) };
        if result == ERROR_INSUFFICIENT_BUFFER {
            let words = (bytes as usize).div_ceil(size_of::<u32>());
            buffer
                .try_reserve(words.saturating_sub(buffer.len()))
                .map_err(io::Error::other)?;
            buffer.resize(words, 0);
            continue;
        }
        if result != NO_ERROR {
            return Err(io::Error::from_raw_os_error(result as i32));
        }
        let count = buffer[0] as usize;
        let available = (bytes as usize)
            .min(size_of_val(buffer.as_slice()))
            .checked_sub(ROW_OFFSET);
        if available.is_none_or(|size| count > size / size_of::<MIB_TCPROW2>()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Windows TCP connection table",
            ));
        }
        // The buffer has the required alignment and the table's count fits its returned size.
        let rows = unsafe {
            let start = buffer
                .as_ptr()
                .cast::<u8>()
                .add(ROW_OFFSET)
                .cast::<MIB_TCPROW2>();
            std::slice::from_raw_parts(start, count)
        };
        return Ok(rows.iter().find_map(|row| {
            (row.dwState == MIB_TCP_STATE_ESTAB as u32
                && row.dwLocalAddr.to_ne_bytes() == local.ip().octets()
                && row.dwRemoteAddr.to_ne_bytes() == remote.ip().octets()
                && u16::from_be(row.dwLocalPort as u16) == local.port()
                && u16::from_be(row.dwRemotePort as u16) == remote.port())
            .then_some(row.dwOwningPid)
        }));
    }
}

#[cfg(not(windows))]
fn verify_peer(_stream: &TcpStream, _expected_pid: u32, _deadline: Instant) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "worker TCP peer verification requires Windows",
    ))
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "worker TCP deadline expired"))
}

pub(crate) struct DeadlineReader<'a> {
    pub(crate) stream: &'a TcpStream,
    pub(crate) deadline: Instant,
}

impl Read for DeadlineReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream
            .set_read_timeout(Some(remaining(self.deadline)?))?;
        self.stream.read(buffer)
    }
}

pub fn read_jsonl_line(reader: &mut impl BufRead) -> io::Result<String> {
    let mut bytes = Vec::new();
    reader
        .take((MAX_JSONL_BYTES + 1) as u64)
        .read_until(b'\n', &mut bytes)?;
    if bytes.last() == Some(&b'\n') {
        return String::from_utf8(bytes).map_err(io::Error::other);
    }
    if bytes.len() > MAX_JSONL_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "worker frame is too large",
        ));
    }
    Err(io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "worker TCP connection closed before a complete frame",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn authenticates_the_owning_process_of_the_established_loopback_socket() {
        let listener = WorkerTcpListener::bind().unwrap();
        let port = listener.port().unwrap();
        let pid = std::process::id();
        let deadline = Instant::now() + Duration::from_secs(3);
        let worker =
            std::thread::spawn(move || connect_worker_channel(port, pid, deadline).unwrap());
        let service = listener.accept(pid, deadline).unwrap();
        let peer = worker.join().unwrap();
        verify_peer(&service, pid, deadline).unwrap();
        assert_eq!(
            verify_peer(&peer, pid ^ 1, deadline).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn rejects_a_truncated_or_oversized_jsonl_frame() {
        let mut stream = &b"first\npartial"[..];
        assert_eq!(read_jsonl_line(&mut stream).unwrap(), "first\n");
        assert_eq!(
            read_jsonl_line(&mut stream).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        let oversized = vec![b'x'; MAX_JSONL_BYTES + 1];
        assert_eq!(
            read_jsonl_line(&mut oversized.as_slice())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }
}
