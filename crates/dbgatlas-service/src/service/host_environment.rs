use super::*;
use crate::environment_protocol as wire;
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom};
use tempfile::NamedTempFile;
use uuid::Uuid;

#[cfg(test)]
#[path = "tests/environment.rs"]
mod tests;

const CONTACT_TTL: Duration = Duration::from_secs(30);
const RECEIPT_GRACE: Duration = Duration::from_secs(180);
const TRANSFER_BUDGET: Duration = Duration::from_secs(1800);

#[derive(Default)]
pub(super) struct Exchange(Mutex<HashMap<String, Node>>);

struct Node {
    instance: Uuid,
    seen: Instant,
    task: Option<Task>,
}

enum Transfer {
    None,
    Upload {
        file: fs::File,
        size: u64,
    },
    Download {
        file: Option<NamedTempFile>,
        path: PathBuf,
        size: u64,
        hash: Sha256,
        artifact: Option<PathBuf>,
    },
}

struct Task {
    request: wire::Request,
    workspace: Workspace,
    record: OperationRecord,
    transfer: Transfer,
    queued: Instant,
    delivered: Option<Instant>,
    result: Option<wire::Outcome>,
}

fn invalid(message: impl Into<String>) -> ServiceError {
    ServiceError::Rpc(message.into())
}

fn receipt_path(id: &OperationRef) -> PathBuf {
    Path::new("artifacts/environment").join(format!("{}.json", id.id))
}

fn result_id(id: &OperationRef) -> Result<ArtifactRef, ServiceError> {
    Ok(ArtifactRef::new(
        Id::new(format!("environment-result-{}", id.id)).map_err(|e| invalid(e.to_string()))?,
    ))
}

fn artifact(
    task: &Task,
    id: ArtifactRef,
    relative_path: PathBuf,
    kind: &str,
    byte_len: u64,
) -> ArtifactMetadata {
    ArtifactMetadata {
        artifact_id: id,
        kind: kind.into(),
        relative_path,
        created_at: task.record.created_at,
        producer_session_id: None,
        producer_execution_id: Some(task.request.id.clone()),
        operation_id: Some(task.request.id.clone()),
        byte_len: Some(byte_len),
        description: None,
    }
}

impl Task {
    fn update(&mut self, status: OperationStatus, summary: &str) -> Result<(), ServiceError> {
        let mut next = self.record.clone();
        next.status = status;
        next.summary = summary.into();
        self.commit(next, &[])
    }

    fn commit(
        &mut self,
        mut next: OperationRecord,
        artifacts: &[ArtifactMetadata],
    ) -> Result<(), ServiceError> {
        next.details.update_seq += 1;
        self.workspace
            .append_operation_with_artifacts(&next, artifacts)?;
        self.record = next;
        Ok(())
    }

    fn finish(&mut self, outcome: &wire::Outcome) -> Result<(), ServiceError> {
        if self.result.is_none() {
            self.result =
                Some(
                    self.prepare_result(outcome)
                        .unwrap_or_else(|e| wire::Outcome::Failed {
                            message: e.to_string(),
                        }),
                );
        }
        let result = self.result.as_ref().unwrap();
        let mut artifacts = Vec::new();
        if let (
            wire::Outcome::File { size, .. },
            Transfer::Download {
                artifact: Some(relative),
                ..
            },
        ) = (result, &self.transfer)
        {
            let id = ArtifactRef::new(
                Id::new(format!("environment-file-{}", self.request.id.id))
                    .map_err(|e| invalid(e.to_string()))?,
            );
            artifacts.push(artifact(
                self,
                id.clone(),
                relative.clone(),
                "environment.download",
                *size,
            ));
        }
        let bytes = serde_json::to_vec(result)?;
        let relative = receipt_path(&self.request.id);
        let id = result_id(&self.request.id)?;
        super::dump_receipt::publish(&self.workspace, &relative, &bytes, false)?;
        let mut receipt = artifact(
            self,
            id.clone(),
            relative,
            "environment.receipt",
            bytes.len() as u64,
        );
        receipt.description = Some(format!("{:x}", Sha256::digest(&bytes)));
        artifacts.push(receipt);
        let mut next = self.record.clone();
        next.raw_output = Some(id);
        next.artifacts = artifacts
            .iter()
            .map(|item| item.artifact_id.clone())
            .collect();
        let (status, summary) = match result {
            wire::Outcome::Exec {
                timed_out: true, ..
            } => (
                OperationStatus::Failed,
                "remote command timed out".to_owned(),
            ),
            wire::Outcome::Exec { exit_code: 0, .. } => (
                OperationStatus::Success,
                "remote command exited with code 0".into(),
            ),
            wire::Outcome::Exec { exit_code, .. } => (
                OperationStatus::Failed,
                format!("remote command exited with code {exit_code}"),
            ),
            wire::Outcome::File { .. } => (
                OperationStatus::Success,
                "file transferred and verified".into(),
            ),
            wire::Outcome::Failed { message } => (OperationStatus::Failed, message.clone()),
        };
        next.status = status;
        next.summary = summary;
        self.commit(next, &artifacts)
    }

    fn prepare_result(&mut self, result: &wire::Outcome) -> Result<wire::Outcome, ServiceError> {
        match (&self.request.action, &mut self.transfer, result) {
            (_, _, wire::Outcome::Failed { message }) if message.len() <= 8192 => {}
            (wire::Action::Exec { .. }, _, wire::Outcome::Exec { stdout, stderr, .. })
                if stdout.len() <= wire::OUTPUT_BYTES * 3
                    && stderr.len() <= wire::OUTPUT_BYTES * 3 => {}
            (
                wire::Action::Upload { size, sha256, .. },
                _,
                wire::Outcome::File {
                    size: actual,
                    sha256: hash,
                },
            ) if size == actual && sha256 == hash => {}
            (
                wire::Action::Download { .. },
                Transfer::Download {
                    file,
                    path,
                    size,
                    hash,
                    ..
                },
                wire::Outcome::File {
                    size: actual,
                    sha256,
                },
            ) if size == actual && &format!("{:x}", hash.clone().finalize()) == sha256 => {
                let tmp = file
                    .take()
                    .ok_or_else(|| invalid("missing staged download"))?;
                tmp.as_file().sync_all()?;
                tmp.persist_noclobber(&*path).map_err(|e| e.error)?;
            }
            _ => {
                return Err(invalid(
                    "node receipt does not match the requested operation",
                ));
            }
        }
        Ok(result.clone())
    }

    fn chunk(&mut self, request: wire::FileRequest) -> Result<Option<String>, ServiceError> {
        if self.delivered.is_none() || self.result.is_some() || request.id != self.request.id {
            return Err(invalid("file transfer is not active"));
        }
        match (&mut self.transfer, request.data) {
            (Transfer::Upload { file, size }, None) if request.offset < *size => {
                file.seek(SeekFrom::Start(request.offset))?;
                let len = (*size - request.offset).min(wire::CHUNK_BYTES as u64) as usize;
                let mut bytes = vec![0; len];
                file.read_exact(&mut bytes)?;
                Ok(Some(STANDARD.encode(bytes)))
            }
            (
                Transfer::Download {
                    file: Some(file),
                    size,
                    hash,
                    ..
                },
                Some(data),
            ) => {
                let bytes = STANDARD
                    .decode(data)
                    .map_err(|_| invalid("invalid encoded file chunk"))?;
                let end = request
                    .offset
                    .checked_add(bytes.len() as u64)
                    .ok_or_else(|| invalid("invalid file offset"))?;
                if bytes.is_empty()
                    || bytes.len() > wire::CHUNK_BYTES
                    || end > wire::MAX_FILE_BYTES
                    || request.offset > *size
                {
                    return Err(invalid("invalid file chunk size or offset"));
                }
                file.seek(SeekFrom::Start(request.offset))?;
                if request.offset == *size {
                    if let Err(error) = file.write_all(&bytes) {
                        file.as_file().set_len(*size)?;
                        return Err(error.into());
                    }
                    hash.update(&bytes);
                    *size = end;
                } else {
                    if end > *size {
                        return Err(invalid("file chunk overlaps committed data"));
                    }
                    let mut previous = vec![0; bytes.len()];
                    file.read_exact(&mut previous)?;
                    if previous != bytes {
                        return Err(invalid("file chunk conflicts with committed data"));
                    }
                }
                Ok(None)
            }
            _ => Err(invalid("file request does not match the transfer")),
        }
    }
}

impl Exchange {
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, HashMap<String, Node>>, ServiceError> {
        self.0
            .lock()
            .map_err(|_| invalid("environment exchange unavailable"))
    }

    pub(super) fn is_enabled(&self, id: &str) -> bool {
        self.lock().is_ok_and(|nodes| {
            nodes.get(id).is_some_and(|node| {
                node.seen.elapsed() < CONTACT_TTL
                    || node.task.as_ref().is_some_and(|t| t.delivered.is_some())
            })
        })
    }

    pub(super) fn retire(&self, id: &str) -> Result<(), ServiceError> {
        if let Some(node) = self.lock()?.remove(id) {
            if let Some(mut task) = node.task {
                task.update(
                    OperationStatus::Unknown,
                    "environment registration was revoked before a result was confirmed",
                )?;
            }
        }
        Ok(())
    }

    fn submit(&self, id: &str, task: Task) -> Result<(), ServiceError> {
        let mut nodes = self.lock()?;
        let node = nodes.get_mut(id).ok_or_else(|| {
            invalid("environment is offline or environment operations are disabled")
        })?;
        Self::expire(node)?;
        if node.task.is_some() {
            return Err(invalid("environment already has an active operation"));
        }
        if node.seen.elapsed() >= CONTACT_TTL {
            return Err(invalid(
                "environment is offline or environment operations are disabled",
            ));
        }
        task.workspace.append_operation(&task.record)?;
        node.task = Some(task);
        Ok(())
    }

    fn expire(node: &mut Node) -> Result<(), ServiceError> {
        if let Some(task) = &mut node.task {
            let reason = if let Some(delivered) = task.delivered {
                let budget = match &task.request.action {
                    wire::Action::Exec { spec } => Duration::from_millis(spec.timeout_ms),
                    _ => TRANSFER_BUDGET,
                };
                (delivered.elapsed() >= budget + RECEIPT_GRACE).then_some((
                    OperationStatus::Unknown,
                    "node receipt did not arrive before the reconciliation deadline",
                ))
            } else {
                (task.queued.elapsed() >= CONTACT_TTL).then_some((
                    OperationStatus::Failed,
                    "operation expired before delivery to the node",
                ))
            };
            if let Some((status, message)) = reason {
                task.update(status, message)?;
                node.task = None;
            }
        }
        Ok(())
    }

    pub(super) fn active(&self, id: &OperationRef) -> Result<bool, ServiceError> {
        let mut nodes = self.lock()?;
        for node in nodes.values_mut() {
            if node.task.as_ref().is_some_and(|t| &t.request.id == id) {
                Self::expire(node)?;
                return Ok(node.task.is_some());
            }
        }
        Ok(false)
    }

    pub(super) fn poll(&self, poll: wire::Poll) -> Result<wire::Delivery, ServiceError> {
        let mut nodes = self.lock()?;
        let node = nodes.entry(poll.identity.environment_id).or_insert(Node {
            instance: poll.instance,
            seen: Instant::now(),
            task: None,
        });
        let restarted = node.instance != poll.instance;
        if restarted {
            if let Some(task) = &mut node.task {
                let (status, message) = if task.delivered.is_some() {
                    (
                        OperationStatus::Unknown,
                        "node restarted before confirming the execution",
                    )
                } else {
                    (
                        OperationStatus::Failed,
                        "node restarted before the operation was delivered",
                    )
                };
                task.update(status, message)?;
            }
            node.task = None;
            node.instance = poll.instance;
        }
        node.seen = Instant::now();
        Self::expire(node)?;
        if let Some(receipt) = poll.receipt {
            if let Some(task) = &mut node.task {
                if task.request.id == receipt.id && task.delivered.is_some() {
                    task.finish(&receipt.outcome)?;
                    node.task = None;
                }
            }
            // When acknowledgement is lost, the idle node presents the receipt again.
            return Ok(wire::Delivery {
                request: None,
                acknowledged: Some(receipt.id),
            });
        }
        let mut request = None;
        if let Some(task) = &mut node.task {
            if task.delivered.is_some() {
                // The node polls for work only when idle. A lost delivery response
                // is ambiguous. Record the gap and never send the request again.
                task.update(
                    OperationStatus::Unknown,
                    "node returned without a receipt after dispatch",
                )?;
                node.task = None;
            } else {
                task.update(OperationStatus::Running, "dispatched to the node")?;
                task.delivered = Some(Instant::now());
                request = Some(task.request.clone());
            }
        }
        Ok(wire::Delivery {
            request,
            acknowledged: None,
        })
    }

    pub(super) fn file(&self, request: wire::FileRequest) -> Result<Option<String>, ServiceError> {
        let mut nodes = self.lock()?;
        let node = nodes
            .get_mut(&request.identity.environment_id)
            .filter(|n| n.instance == request.instance)
            .ok_or_else(|| invalid("file transfer belongs to a different node instance"))?;
        Self::expire(node)?;
        node.task
            .as_mut()
            .ok_or_else(|| invalid("file transfer is not active"))?
            .chunk(request)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecParams {
    project_root: PathBuf,
    environment_id: String,
    command: String,
    #[serde(default)]
    shell: wire::Shell,
    cwd: Option<String>,
    timeout_ms: Option<u64>,
    wait_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileParams {
    project_root: PathBuf,
    environment_id: String,
    local_path: Option<PathBuf>,
    remote_path: String,
    #[serde(default)]
    as_artifact: bool,
    wait_ms: Option<u64>,
}

fn require_absolute(path: &Path, label: &str) -> Result<(), ServiceError> {
    if !path.is_absolute() {
        return Err(invalid(format!(
            "{label} must be absolute on the controller"
        )));
    }
    Ok(())
}

impl ServiceHost {
    pub(super) fn submit_environment(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, ServiceError> {
        self.submit_environment_operation(method, params, next_operation_ref(), None)
    }

    pub(super) fn submit_environment_operation(
        &self,
        method: &str,
        params: Option<Value>,
        id: OperationRef,
        parent: Option<&OperationRef>,
    ) -> Result<Value, ServiceError> {
        let mut input = params.clone().unwrap_or_default();
        if let Some(parent) = parent {
            input["parent_execution_id"] = json!(parent);
        }
        let wait_ms;
        let (environment_id, workspace, action, transfer) = if method == "environment.exec" {
            let p: ExecParams = parse_params(params)?;
            wait_ms = observation_budget(p.wait_ms)?;
            let spec = wire::CommandSpec {
                command: p.command,
                shell: p.shell,
                cwd: p.cwd,
                timeout_ms: p.timeout_ms.unwrap_or(60_000),
            };
            if !spec.valid() {
                return Err(invalid(
                    "invalid remote command, working directory or timeout",
                ));
            }
            require_absolute(&p.project_root, "project_root")?;
            let workspace = self.ensure_project_workspace(&p.project_root)?;
            (
                p.environment_id,
                workspace,
                wire::Action::Exec { spec },
                Transfer::None,
            )
        } else {
            let p: FileParams = parse_params(params)?;
            wait_ms = observation_budget(p.wait_ms)?;
            if wire::file_components(&p.remote_path).is_none() {
                return Err(invalid(
                    "remote_path must name a file relative to the node inputs directory",
                ));
            }
            require_absolute(&p.project_root, "project_root")?;
            if let Some(path) = &p.local_path {
                require_absolute(path, "local_path")?;
            }
            let workspace = self.ensure_project_workspace(&p.project_root)?;
            let (action, transfer) = if method == "environment.upload" {
                let path = p
                    .local_path
                    .ok_or_else(|| invalid("local_path is required for upload"))?;
                if p.as_artifact || !fs::metadata(&path)?.is_file() {
                    return Err(invalid("upload requires a regular local file"));
                }
                let mut input = fs::File::open(path)?;
                let dir = workspace.allocate_artifact_path("environment", "upload-staging")?;
                let mut file = tempfile::tempfile_in(dir.parent().unwrap())?;
                let (size, sha256) = snapshot(&mut input, &mut file)?;
                (
                    wire::Action::Upload {
                        remote_path: p.remote_path,
                        size,
                        sha256,
                    },
                    Transfer::Upload { file, size },
                )
            } else {
                let (path, artifact) = match (p.local_path, p.as_artifact) {
                    (Some(path), false) => (path, None),
                    (None, true) => {
                        let leaf = wire::file_components(&p.remote_path)
                            .unwrap()
                            .pop()
                            .unwrap();
                        let relative = Path::new("artifacts/environment")
                            .join(id.id.as_str())
                            .join(leaf);
                        (
                            workspace.resolve_artifact_relative_path(&relative)?,
                            Some(relative),
                        )
                    }
                    _ => {
                        return Err(invalid(
                            "download requires exactly one of local_path or as_artifact=true",
                        ));
                    }
                };
                if path.try_exists()? {
                    return Err(invalid("download destination already exists"));
                }
                let parent = path
                    .parent()
                    .ok_or_else(|| invalid("download destination must have a parent"))?;
                fs::create_dir_all(parent)?;
                let file = Some(NamedTempFile::new_in(parent)?);
                (
                    wire::Action::Download {
                        remote_path: p.remote_path,
                    },
                    Transfer::Download {
                        file,
                        path,
                        size: 0,
                        hash: Sha256::new(),
                        artifact,
                    },
                )
            };
            (p.environment_id, workspace, action, transfer)
        };
        let record = OperationRecord {
            details: dbgatlas_model::OperationDetails {
                input: Some(input),
                ..Default::default()
            },
            operation_id: id.clone(),
            adapter_id: "environment".into(),
            capability: method.into(),
            status: OperationStatus::Pending,
            created_at: Timestamp::now(),
            summary: "waiting for node delivery".into(),
            artifacts: Vec::new(),
            raw_output: None,
        };
        self.node_gateway.environments.submit(
            &environment_id,
            Task {
                request: wire::Request {
                    id: id.clone(),
                    action,
                },
                workspace,
                record,
                transfer,
                queued: Instant::now(),
                delivered: None,
                result: None,
            },
        )?;
        let mut accepted =
            json!({"execution_id": id, "environment_id": environment_id, "status": "pending"});
        if wait_ms != 0 {
            match self.environment_execution_get(&json!({"execution_id": id, "wait_ms": wait_ms})) {
                Ok(Some(observed)) => return Ok(observed),
                Ok(None) => {}
                Err(error) => accepted["observation_error"] = json!(error.to_string()),
            }
        }
        Ok(accepted)
    }

    pub(super) fn environment_execution_get(
        &self,
        params: &Value,
    ) -> Result<Option<Value>, ServiceError> {
        let id: OperationRef = serde_json::from_value(params["execution_id"].clone())?;
        let Some(mut record) = self.history.environment_execution(&id)? else {
            return Ok(None);
        };
        if record.capability == super::host_environment_batch::METHOD {
            return self.observe_environment_batch(record, params).map(Some);
        }
        let budget = super::execution::wait_budget(params, 0)?;
        let deadline = Instant::now() + Duration::from_millis(budget);
        let after = params["after_seq"].as_u64();
        loop {
            if super::execution::terminal(&record.status) {
                break;
            }
            if !self.node_gateway.environments.active(&id)? {
                record = self
                    .history
                    .environment_execution(&id)?
                    .ok_or_else(|| invalid("environment operation record disappeared"))?;
                if !super::execution::terminal(&record.status) {
                    record.status = OperationStatus::Unknown;
                    record.summary =
                        "controller ended before the node outcome was confirmed".into();
                }
                break;
            }
            if Instant::now() >= deadline
                || after.is_some_and(|seq| record.details.update_seq > seq)
            {
                break;
            }
            std::thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(50)),
            );
            record = self
                .history
                .environment_execution(&id)?
                .ok_or_else(|| invalid("environment operation record disappeared"))?;
        }
        let (result, output_error) = match &record.raw_output {
            Some(raw) => match self.read_environment_result(&id, raw) {
                Ok(result) => (Some(result), None),
                Err(error) => (None, Some(error.to_string())),
            },
            None => (None, None),
        };
        let finalized = super::execution::terminal(&record.status);
        let output_complete = result.is_some()
            && !matches!(
                &result,
                Some(
                    wire::Outcome::Exec {
                        stdout_truncated: true,
                        ..
                    } | wire::Outcome::Exec {
                        stderr_truncated: true,
                        ..
                    }
                )
            );
        let environment_id = record
            .details
            .input
            .as_ref()
            .and_then(|v| v["environment_id"].as_str());
        Ok(Some(json!({
            "execution_id": id, "action": record.capability, "environment_id": environment_id,
            "input": record.details.input, "status": record.status, "summary": record.summary,
            "session_id": null, "sequence": record.details.update_seq, "finalized": finalized,
            "parent_execution_id": record.details.input.as_ref().and_then(|input| input.get("parent_execution_id")),
            "result": result, "output_complete": output_complete, "raw_output_ref": record.raw_output,
            "output_error": output_error, "artifact_refs": record.artifacts, "created_at": record.created_at,
        })))
    }

    fn read_environment_result(
        &self,
        id: &OperationRef,
        raw: &ArtifactRef,
    ) -> Result<wire::Outcome, ServiceError> {
        let workspace = self
            .history
            .workspace_for_artifact(raw)?
            .ok_or_else(|| invalid("environment receipt is not registered"))?;
        let metadata = workspace
            .get_artifact(raw)?
            .ok_or_else(|| invalid("environment receipt is not registered"))?;
        let mut bytes = Vec::new();
        const MAX_RECEIPT_BYTES: u64 = 512 * 1024;
        workspace
            .open_artifact_read(receipt_path(id))?
            .take(MAX_RECEIPT_BYTES + 1)
            .read_to_end(&mut bytes)?;
        let digest = format!("{:x}", Sha256::digest(&bytes));
        if bytes.len() as u64 > MAX_RECEIPT_BYTES
            || metadata.byte_len != Some(bytes.len() as u64)
            || metadata.description.as_deref() != Some(digest.as_str())
        {
            return Err(invalid("environment receipt failed integrity checks"));
        }
        Ok(serde_json::from_slice(&bytes)?)
    }
}

fn observation_budget(wait_ms: Option<u64>) -> Result<u64, ServiceError> {
    super::execution::wait_budget(&json!({"wait_ms": wait_ms.unwrap_or(0)}), 0)
}

fn snapshot(input: &mut fs::File, file: &mut fs::File) -> Result<(u64, String), ServiceError> {
    let mut input = input.take(wire::MAX_FILE_BYTES + 1);
    let mut hash = Sha256::new();
    let mut buffer = vec![0; wire::CHUNK_BYTES];
    let mut size = 0;
    loop {
        let len = input.read(&mut buffer)?;
        if len == 0 {
            break;
        }
        size += len as u64;
        if size > wire::MAX_FILE_BYTES {
            return Err(invalid("file exceeds the 256 MiB transfer limit"));
        }
        hash.update(&buffer[..len]);
        file.write_all(&buffer[..len])?;
    }
    Ok((size, format!("{:x}", hash.finalize())))
}
