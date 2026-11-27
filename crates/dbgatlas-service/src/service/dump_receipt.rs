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

pub(super) fn archive(workspace: &Workspace, receipt: &Receipt) -> Result<(), ServiceError> {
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
    workspace.register_artifact(&ArtifactMetadata {
        artifact_id: id,
        kind: "node.dump_receipt".into(),
        relative_path: relative,
        created_at: Timestamp::now(),
        producer_execution_id: Some(receipt.execution_id.clone()),
        producer_session_id: Some(receipt.session_id.clone()),
        operation_id: Some(receipt.execution_id.clone()),
        byte_len: Some(bytes.len() as u64),
        description: Some(digest),
    })?;
    Ok(())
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
        archive(&workspace, &receipt).unwrap();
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
