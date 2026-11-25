//! Authenticated loopback channels for a service and its local worker.
use dbgatlas_worker_protocol::WORKER_PROTOCOL_VERSION;
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};
use uuid::Uuid;

const MAX_JSONL_BYTES: usize = 1024 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(500);

/// Sent over the existing lifetime pipe, after both sides check its peer PID.
#[derive(Serialize, Deserialize)]
pub struct WorkerTcpBootstrap {
    pub version: u32,
    pub commands: WorkerTcpEndpoint,
    pub control: WorkerTcpEndpoint,
}

impl WorkerTcpBootstrap {
    pub fn connect(self, deadline: Instant) -> io::Result<(TcpStream, TcpStream)> {
        if self.version != WORKER_PROTOCOL_VERSION {
            return Err(io::Error::other(
                "worker bootstrap protocol version mismatch",
            ));
        }
        Ok((
            self.commands.connect(deadline)?,
            self.control.connect(deadline)?,
        ))
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct WorkerTcpEndpoint {
    port: u16,
    worker_proof: [u8; 16],
    service_proof: [u8; 16],
}

impl WorkerTcpEndpoint {
    fn connect(&self, deadline: Instant) -> io::Result<TcpStream> {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        let mut stream = TcpStream::connect_timeout(&addr, remaining(deadline)?)?;
        stream.set_write_timeout(Some(remaining(deadline)?))?;
        stream.write_all(&self.worker_proof)?;
        verify_proof(&stream, deadline, &self.service_proof)?;
        finish_handshake(&stream)?;
        Ok(stream)
    }
}

pub(crate) struct WorkerTcpListener {
    listener: TcpListener,
    endpoint: WorkerTcpEndpoint,
}

impl WorkerTcpListener {
    pub(crate) fn bind() -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let endpoint = WorkerTcpEndpoint {
            port: listener.local_addr()?.port(),
            worker_proof: *Uuid::new_v4().as_bytes(),
            service_proof: *Uuid::new_v4().as_bytes(),
        };
        Ok(Self { listener, endpoint })
    }

    pub(crate) fn endpoint(&self) -> WorkerTcpEndpoint {
        self.endpoint.clone()
    }

    pub(crate) fn accept(self, deadline: Instant) -> io::Result<TcpStream> {
        loop {
            let budget = remaining(deadline)?;
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false)?;
                    let handshake_deadline = Instant::now() + budget.min(HANDSHAKE_TIMEOUT);
                    if verify_proof(&stream, handshake_deadline, &self.endpoint.worker_proof)
                        .is_err()
                    {
                        continue;
                    }
                    stream.set_write_timeout(Some(remaining(handshake_deadline)?))?;
                    stream.write_all(&self.endpoint.service_proof)?;
                    finish_handshake(&stream)?;
                    return Ok(stream);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(budget.min(Duration::from_millis(5)));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }
}

fn verify_proof(stream: &TcpStream, deadline: Instant, expected: &[u8; 16]) -> io::Result<()> {
    let mut received = [0; 16];
    DeadlineReader { stream, deadline }.read_exact(&mut received)?;
    if &received != expected {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "worker TCP handshake rejected",
        ));
    }
    Ok(())
}

fn finish_handshake(stream: &TcpStream) -> io::Result<()> {
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    stream.set_nodelay(true)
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

    #[test]
    fn accepts_the_worker_after_rejecting_a_proof_for_another_channel() {
        let commands = WorkerTcpListener::bind().unwrap();
        let control = WorkerTcpListener::bind().unwrap();
        let commands_endpoint = commands.endpoint();
        let control_endpoint = control.endpoint();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut wrong = TcpStream::connect((Ipv4Addr::LOCALHOST, commands_endpoint.port)).unwrap();
        wrong
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        wrong.write_all(&control_endpoint.worker_proof).unwrap();

        let worker = std::thread::spawn(move || {
            let mut commands = commands_endpoint.connect(deadline).unwrap();
            let mut control = control_endpoint.connect(deadline).unwrap();
            commands.write_all(b"command\n").unwrap();
            control.write_all(b"control\n").unwrap();
        });

        let commands = commands.accept(deadline).unwrap();
        let control = control.accept(deadline).unwrap();
        assert!(!matches!(wrong.read(&mut [0; 16]), Ok(1..)));
        let mut commands = std::io::BufReader::new(commands);
        let mut control = std::io::BufReader::new(control);
        assert_eq!(read_jsonl_line(&mut commands).unwrap(), "command\n");
        assert_eq!(read_jsonl_line(&mut control).unwrap(), "control\n");
        worker.join().unwrap();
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
