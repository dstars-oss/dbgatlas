use super::*;
use crate::node_client::NodeIdentity;

struct Fixture {
    host: ServiceHost,
    project: tempfile::TempDir,
    identity: NodeIdentity,
    instance: Uuid,
}

impl Fixture {
    fn new() -> Self {
        let project = tempfile::tempdir().unwrap();
        let mut host = ServiceHost::with_mock_workers();
        host.history = HistoryStore::new(project.path().join("history.sqlite3"));
        let fixture = Self {
            host,
            project,
            identity: NodeIdentity {
                environment_id: format!("node-{}", Uuid::new_v4()),
                ticket: Uuid::new_v4().to_string(),
                key: Uuid::new_v4().to_string(),
                computer: "NT10-test".into(),
                version: "test".into(),
            },
            instance: Uuid::new_v4(),
        };
        assert!(fixture.poll(None).request.is_none());
        fixture
    }

    fn poll(&self, receipt: Option<wire::Receipt>) -> wire::Delivery {
        self.host
            .node_gateway
            .environments
            .poll(wire::Poll {
                identity: self.identity.clone(),
                instance: self.instance,
                metadata: Default::default(),
                receipt,
            })
            .unwrap()
    }

    fn submit(&self, method: &str, mut params: Value) -> OperationRef {
        params["project_root"] = json!(self.project.path());
        params["environment_id"] = json!(self.identity.environment_id);
        let response = self.host.submit_environment(method, Some(params)).unwrap();
        serde_json::from_value(response["execution_id"].clone()).unwrap()
    }

    fn observe(&self, id: &OperationRef) -> Value {
        self.host
            .environment_execution_get(&json!({"execution_id": id}))
            .unwrap()
            .unwrap()
    }

    fn file(
        &self,
        id: &OperationRef,
        instance: Uuid,
        offset: u64,
        data: Option<&[u8]>,
    ) -> Result<Option<String>, ServiceError> {
        self.host.node_gateway.environments.file(wire::FileRequest {
            identity: self.identity.clone(),
            instance,
            id: id.clone(),
            offset,
            data: data.map(|bytes| STANDARD.encode(bytes)),
        })
    }
}

#[test]
fn environment_execution_reconciles_original_id_and_does_not_redeliver() {
    let f = Fixture::new();
    let id = f.submit("environment.exec", json!({"command": "Write-Output once"}));
    assert_eq!(f.observe(&id)["status"], "pending");
    assert_eq!(f.poll(None).request.unwrap().id, id);
    assert_eq!(f.observe(&id)["status"], "running");
    let receipt = wire::Receipt {
        id: id.clone(),
        outcome: wire::Outcome::Exec {
            exit_code: 0,
            timed_out: false,
            stdout: "once".into(),
            stderr: "".into(),
            stdout_truncated: false,
            stderr_truncated: false,
        },
    };
    assert_eq!(f.poll(Some(receipt.clone())).acknowledged, Some(id.clone()));
    let reconciled = f.poll(Some(receipt));
    assert_eq!(reconciled.acknowledged, Some(id.clone()));
    assert!(reconciled.request.is_none());
    assert!(f.poll(None).request.is_none());
    let result = f.observe(&id);
    assert_eq!(result["status"], "success");
    assert_eq!(result["result"]["stdout"], "once");
    assert_eq!(result["sequence"], 2);
    let mut restarted = ServiceHost::with_mock_workers();
    restarted.history = HistoryStore::new(f.host.history.database_path().to_owned());
    assert_eq!(
        restarted
            .environment_execution_get(&json!({"execution_id": id}))
            .unwrap()
            .unwrap(),
        result
    );
}

#[test]
fn environment_lost_dispatch_or_restarted_node_does_not_repeat_execution() {
    let mut f = Fixture::new();
    let lost = f.submit("environment.exec", json!({"command": "Write-Output lost"}));
    assert_eq!(f.poll(None).request.unwrap().id, lost);
    assert!(f.poll(None).request.is_none());
    assert_eq!(f.observe(&lost)["status"], "unknown");
    let old = f.submit(
        "environment.exec",
        json!({"command": "Write-Output old-instance"}),
    );
    assert_eq!(f.poll(None).request.unwrap().id, old);
    f.instance = Uuid::new_v4();
    assert!(f.poll(None).request.is_none());
    assert_eq!(f.observe(&old)["status"], "unknown");
}

#[test]
fn environment_transfer_retries_chunks_and_verifies_binary_artifact() {
    let f = Fixture::new();
    let src = f.project.path().join("source.bin");
    let bytes = vec![b'Z'; wire::CHUNK_BYTES + 3];
    fs::write(&src, &bytes).unwrap();
    let upload = f.submit(
        "environment.upload",
        json!({"remote_path":"nest/fixture.bin","local_path":src}),
    );
    let req = f.poll(None).request.unwrap();
    let wire::Action::Upload { size, sha256, .. } = req.action else {
        panic!("expected upload");
    };
    fs::write(&src, b"changed after submission").unwrap();
    let first = f.file(&upload, f.instance, 0, None).unwrap().unwrap();
    assert_eq!(
        f.file(&upload, f.instance, 0, None).unwrap().as_ref(),
        Some(&first)
    );
    let last = f
        .file(&upload, f.instance, wire::CHUNK_BYTES as u64, None)
        .unwrap()
        .unwrap();
    assert_eq!(
        [
            STANDARD.decode(first).unwrap(),
            STANDARD.decode(last).unwrap()
        ]
        .concat(),
        bytes
    );
    f.poll(Some(wire::Receipt {
        id: upload.clone(),
        outcome: wire::Outcome::File { size, sha256 },
    }));
    assert_eq!(f.observe(&upload)["status"], "success");

    let download = f.submit(
        "environment.download",
        json!({"remote_path": "nest/fixture.bin", "as_artifact": true}),
    );
    assert_eq!(f.poll(None).request.unwrap().id, download);
    let data = b"\x00\xff\xfe download test";
    assert!(f.file(&download, Uuid::new_v4(), 0, Some(data)).is_err());
    f.file(&download, f.instance, 0, Some(data)).unwrap();
    f.file(&download, f.instance, 0, Some(data)).unwrap();
    assert!(
        f.file(&download, f.instance, 0, Some(b"collision"))
            .is_err()
    );
    let receipt = wire::Receipt {
        id: download.clone(),
        outcome: wire::Outcome::File {
            size: data.len() as u64,
            sha256: format!("{:x}", Sha256::digest(data)),
        },
    };
    assert_eq!(f.poll(Some(receipt)).acknowledged, Some(download.clone()));
    let result = f.observe(&download);
    assert_eq!(result["status"], "success");
    assert_eq!(result["artifact_refs"].as_array().unwrap().len(), 2);
    let path = f
        .project
        .path()
        .join(INTERNAL_WORKSPACE_DIR)
        .join("artifacts/environment")
        .join(download.id.as_str())
        .join("fixture.bin");
    assert_eq!(fs::read(path).unwrap(), data);
}

#[test]
fn environment_download_can_retry_receipt_after_catalog_failure() {
    let f = Fixture::new();
    let id = f.submit(
        "environment.download",
        json!({"remote_path":"empty.bin","as_artifact":true}),
    );
    assert_eq!(f.poll(None).request.unwrap().id, id);
    let external = rusqlite::Connection::open(f.host.history.database_path()).unwrap();
    external
        .execute_batch(
            "CREATE TRIGGER block_receipt BEFORE INSERT ON artifacts
        WHEN json_extract(NEW.record,'$.kind')='environment.download'
        BEGIN SELECT RAISE(ABORT, 'receipt injection'); END;",
        )
        .unwrap();
    let receipt = wire::Receipt {
        id: id.clone(),
        outcome: wire::Outcome::File {
            size: 0,
            sha256: format!("{:x}", Sha256::digest([])),
        },
    };
    let poll = || wire::Poll {
        identity: f.identity.clone(),
        instance: f.instance,
        metadata: Default::default(),
        receipt: Some(receipt.clone()),
    };
    assert!(f.host.node_gateway.environments.poll(poll()).is_err());
    assert_eq!(f.observe(&id)["status"], "running");
    external
        .execute_batch("DROP TRIGGER block_receipt")
        .unwrap();
    assert_eq!(
        f.host
            .node_gateway
            .environments
            .poll(poll())
            .unwrap()
            .acknowledged,
        Some(id.clone())
    );
    assert_eq!(f.observe(&id)["status"], "success");
}
