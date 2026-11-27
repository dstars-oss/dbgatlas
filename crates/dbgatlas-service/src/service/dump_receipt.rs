use super::*;
use crate::dump_protocol::{MAX_OUTPUT, Outcome, Receipt};
use sha2::{Digest, Sha256};

fn artifact_id(id: &OperationRef) -> Result<ArtifactRef, ServiceError> {
    Id::new(format!("receipt-{}", id.id))
        .map(ArtifactRef::new)
        .map_err(|e| ServiceError::Rpc(e.to_string()))
}

pub(super) fn publish(
    workspace: &Workspace,
    relative: &Path,
    bytes: &[u8],
    append: bool,
) -> Result<PathBuf, ServiceError> {
    let path = workspace.resolve_artifact_relative_path(relative)?;
    let parent = path.parent().unwrap();
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    if append && path.try_exists()? {
        std::io::copy(
            &mut workspace.open_artifact_read(relative)?,
            temp.as_file_mut(),
        )?;
    }
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(&path).map_err(|e| e.error)?;
    Ok(path)
}

pub(super) fn archive(
    workspace: &Workspace,
    receipt: &Receipt,
    open: bool,
) -> Result<(), ServiceError> {
    let id = artifact_id(&receipt.execution_id)?;
    let bytes = serde_json::to_vec(receipt)?;
    let digest = format!("{:x}", Sha256::digest(&bytes));
    if let Some(meta) = workspace.get_artifact(&id)? {
        if meta.description.as_deref() != Some(&digest) {
            return Err(ServiceError::Worker("conflicting node receipt".into()));
        }
        return Ok(());
    }
    let relative = session_relative_path(
        &receipt.session_id,
        &format!("node-receipts/{}.json", receipt.execution_id.id),
    );
    publish(workspace, &relative, &bytes, false)?;
    let artifact = ArtifactMetadata {
        artifact_id: id,
        kind: "node.dump_receipt".into(),
        relative_path: relative,
        created_at: Timestamp::now(),
        producer_execution_id: Some(receipt.execution_id.clone()),
        producer_session_id: Some(receipt.session_id.clone()),
        operation_id: Some(receipt.execution_id.clone()),
        byte_len: Some(bytes.len() as u64),
        description: Some(digest),
    };
    let identity = if open {
        opening_identity(workspace, receipt)?
    } else {
        None
    };
    if let Some(identity) = identity {
        workspace.register_open_receipt(&artifact, &receipt.session_id, &identity)?;
    } else {
        workspace.register_artifact(&artifact)?;
    }
    Ok(())
}

fn opening_identity(
    workspace: &Workspace,
    receipt: &Receipt,
) -> Result<Option<String>, ServiceError> {
    let (file_sha256, process) = match &receipt.outcome {
        Outcome::Opened { file_sha256, .. } => (file_sha256.as_deref(), None),
        Outcome::Native { result } if result.status == OperationStatus::Success => {
            let Some(observation) = result.observation.as_ref().filter(|observation| {
                observation.session_id == receipt.session_id
                    && observation.lifecycle == dbgatlas_model::SessionLifecycle::Active
            }) else {
                return Ok(None);
            };
            let process = observation
                .target_process
                .as_ref()
                .filter(|_| observation.process_confirmed);
            (observation.file_sha256.as_deref(), process)
        }
        _ => return Ok(None),
    };
    if file_sha256.is_none() && process.is_none() {
        return Ok(None);
    }
    let mut session = workspace
        .get_session(&receipt.session_id)?
        .ok_or_else(|| ServiceError::SessionNotFound(receipt.session_id.to_string()))?;
    let mut process = process.cloned();
    if let Some(process) = &mut process {
        process.environment_id = session.backend_environment.id.clone();
    }
    session.target.process = process;
    session
        .target
        .confirm_history_identity(file_sha256, session.target.process.is_some());
    Ok(session.target.history_identity)
}

pub(super) struct Archived {
    record: OperationRecord,
    receipt: Receipt,
    reference: ArtifactRef,
}
impl Archived {
    pub(super) fn find(history: &HistoryStore, id: &OperationRef) -> Result<Self, ServiceError> {
        let missing = || ServiceError::OperationNotFound(id.to_string());
        let reference = artifact_id(id)?;
        let workspace = history
            .workspace_for_artifact(&reference)?
            .ok_or_else(missing)?;
        let meta = workspace.get_artifact(&reference)?.ok_or_else(missing)?;
        let mut bytes = Vec::new();
        workspace
            .open_artifact_read(&meta.relative_path)?
            .take((crate::dump_protocol::MAX_NODE_MESSAGE + 1) as u64)
            .read_to_end(&mut bytes)?;
        let receipt: Receipt = serde_json::from_slice(&bytes)?;
        if receipt.execution_id != *id
            || meta.producer_session_id.as_ref() != Some(&receipt.session_id)
            || meta.description.as_deref() != Some(&format!("{:x}", Sha256::digest(&bytes)))
        {
            return Err(ServiceError::Worker(
                "stored node receipt does not match its catalog entry".into(),
            ));
        }
        let record = workspace.get_operation(id)?.ok_or_else(missing)?;
        Ok(Self {
            record,
            receipt,
            reference,
        })
    }
    fn status(&self) -> OperationStatus {
        match self.receipt.outcome {
            Outcome::Failed { .. } => OperationStatus::Failed,
            Outcome::Unknown { .. } => OperationStatus::Unknown,
            Outcome::Native { ref result } => result.status.clone(),
            _ => OperationStatus::Success,
        }
    }
    fn output(&self) -> Result<&str, &str> {
        let output = match &self.receipt.outcome {
            Outcome::Output { text, sha256 } => (text, sha256),
            Outcome::Native { result } => match &result.output {
                Some(output) => (&output.text, &output.sha256),
                None => return result.output_error.as_deref().map_or(Ok(""), Err),
            },
            Outcome::OutputUnavailable { message } | Outcome::Unknown { message } => {
                return Err(message);
            }
            _ => return Ok(""),
        };
        let (text, sha256) = output;
        if text.len() > MAX_OUTPUT || format!("{:x}", Sha256::digest(text.as_bytes())) != *sha256 {
            return Err("invalid node output digest or length");
        }
        Ok(text)
    }

    fn output_gap(&self) -> Option<&str> {
        self.output().err().or_else(|| match &self.receipt.outcome {
            Outcome::Native { result } => result.output_error.as_deref().or_else(|| {
                (result.status == OperationStatus::Unknown).then_some(result.summary.as_str())
            }),
            _ => None,
        })
    }
    pub(super) fn value(&self) -> Value {
        let gap = self.output_gap();
        json!({"historical":true,"finalized":true,"execution_id":self.receipt.execution_id,"session_id":self.receipt.session_id,"action":execution::action_name(&self.record.capability),"status":self.status(),"sequence":self.record.details.update_seq,"summary":self.record.summary,"input":self.record.details.input,"execution_context":self.record.details.execution_context,"artifact_refs":self.record.artifacts,"receipt_ref":self.reference,"raw_output_ref":self.record.raw_output,"output_error":gap,"output_complete":gap.is_none(),"created_at":self.record.created_at})
    }
    pub(super) fn read(
        &self,
        params: &Value,
        max: usize,
        cursors: &output_read::Cursors,
    ) -> Result<Value, ServiceError> {
        let resource = format!("receipt:{}", self.receipt.execution_id);
        let mut pos = if let Some(token) = params["cursor"].as_str() {
            cursors.decode(token, &resource)?
        } else {
            output_read::Position {
                resource,
                offsets: vec![0],
                ..Default::default()
            }
        };
        let text = self.output().unwrap_or("");
        let gap = self.output_gap().is_some();
        let start = pos.offsets.first().copied().unwrap_or(u64::MAX) as usize;
        if start > text.len() || !text.is_char_boundary(start) {
            return Err(ServiceError::Rpc("invalid receipt offset".into()));
        }
        let mut end = (start + max).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1
        }
        let mut items = Vec::new();
        if end > start {
            items.push(json!({"kind":"text","source":"native_output","text":&text[start..end]}));
        }
        if pos.artifacts == 0 {
            items.push(json!({"kind":"artifact","artifact_ref":self.reference}));
            pos.artifacts = 1;
        }
        pos.offsets[0] = end as u64;
        Ok(
            json!({"items":items,"historical":true,"next_cursor":cursors.encode(&pos),"has_more":end<text.len(),"complete":end==text.len()&&!gap,"gap":gap}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn verified_open_receipt_commits_identity_before_the_execution_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let host = ServiceHost::with_mock_workers();
        let sid = next_session_ref();
        let id = next_operation_ref();
        let workspace = host.ensure_project_workspace(dir.path()).unwrap();
        host.open_session_record(
            &sid,
            &workspace,
            dbgatlas_model::SessionKind::Debug,
            json!({"kind":"file","path":"fixture.dmp"}),
            &id,
            "debug.session.create",
            json!({}),
        )
        .unwrap();
        let opening = workspace.get_session(&sid).unwrap().unwrap();
        let receipt = Receipt {
            execution_id: id.clone(),
            session_id: sid.clone(),
            outcome: Outcome::Opened {
                worker_id: Id::new("worker-test").unwrap(),
                process: dbgatlas_model::ProcessInstance {
                    environment_id: "node".into(),
                    pid: 42,
                    creation_time_100ns: Some(123),
                    linux_start: None,
                },
                file_sha256: Some("7".repeat(64)),
            },
        };
        archive(&workspace, &receipt, true).unwrap();
        workspace.save_session(&opening).unwrap();
        assert_eq!(
            workspace.session_history_identity(sid.id.as_str()).unwrap(),
            Some(format!("file:sha256:{}", "7".repeat(64)))
        );
        assert_eq!(
            Archived::find(&host.history, &id).unwrap().value()["status"],
            "success"
        );
        archive(&workspace, &receipt, true).unwrap();
    }

    #[test]
    fn dump_receipt_recovers_before_final_execution_record_and_preserves_existing_links() {
        let dir = tempfile::tempdir().unwrap();
        let db_file = dir.path().join("history.sqlite3");
        let history = HistoryStore::new(db_file.clone());
        let workspace = history
            .init_workspace(dir.path().join("case"), Default::default())
            .unwrap();
        let id = next_operation_ref();
        let sid = next_session_ref();
        let operation = OperationRecord {
            operation_id: id.clone(),
            adapter_id: "service".into(),
            capability: "debug.eval".into(),
            status: OperationStatus::Running,
            created_at: Timestamp::now(),
            summary: "accepted".into(),
            artifacts: vec![],
            raw_output: None,
            details: dbgatlas_model::OperationDetails {
                session_id: Some(sid.clone()),
                ..Default::default()
            },
        };
        workspace.append_operation(&operation).unwrap();
        let receipt = Receipt {
            execution_id: id.clone(),
            session_id: sid.clone(),
            outcome: Outcome::Output {
                text: "register".into(),
                sha256: format!("{:x}", Sha256::digest(b"register")),
            },
        };
        let folder = workspace
            .ensure_session_artifact_dir(&sid.id)
            .unwrap()
            .join("node-receipts");
        fs::create_dir(&folder).unwrap();
        let original = dir.path().join("unrelated.txt");
        fs::write(&original, "unchanged").unwrap();
        fs::hard_link(&original, folder.join(format!("{}.json.part", id.id))).unwrap();
        archive(&workspace, &receipt, false).unwrap();
        assert_eq!(fs::read_to_string(original).unwrap(), "unchanged");
        drop(workspace);
        drop(history);
        let saved = Archived::find(&HistoryStore::new(db_file), &id).unwrap();
        assert_eq!(saved.value()["status"], "success");
        let cursors = output_read::Cursors::default();
        let page = saved.read(&json!({}), 4, &cursors).unwrap();
        assert_eq!(page["items"][0]["text"], "regi");
        let next = saved
            .read(&json!({"cursor":page["next_cursor"]}), 4, &cursors)
            .unwrap();
        assert_eq!(next["items"][0]["text"], "ster");
        assert_eq!(next["complete"], true);
    }
}
