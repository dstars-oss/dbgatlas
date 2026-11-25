use super::*;
use crate::worker_tcp::{DeadlineReader, read_jsonl_line};

pub(super) fn next_worker_request_id() -> String {
    static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);
    format!(
        "worker-request-{}",
        NEXT_REQUEST.fetch_add(1, Ordering::Relaxed)
    )
}

pub(super) fn request_worker_control(
    stream: &mut TcpStream,
    request: dbgatlas_worker_protocol::WorkerControlRequest,
) -> Result<dbgatlas_worker_protocol::WorkerControlResponse, ServiceError> {
    let request_id = next_worker_request_id();
    let outgoing = encode_jsonl(&WorkerEnvelope::new(&request_id, request))?;
    let timeout = Duration::from_secs(3);
    let deadline = Instant::now() + timeout;
    stream.set_write_timeout(Some(timeout))?;
    stream.write_all(outgoing.as_bytes())?;
    let line = read_jsonl_line(&mut BufReader::new(DeadlineReader { stream, deadline }))?;
    let incoming = decode_jsonl::<dbgatlas_worker_protocol::WorkerControlResponse>(&line)?;
    if incoming.request_id != request_id {
        return Err(ServiceError::Worker(
            "worker control response ID mismatch".into(),
        ));
    }
    Ok(incoming.message)
}
