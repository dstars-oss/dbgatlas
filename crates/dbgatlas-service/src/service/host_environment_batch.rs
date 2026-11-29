use super::*;
use crate::environment_protocol::CommandSpec;
use std::collections::{HashSet, VecDeque};

pub(super) const METHOD: &str = "environment.exec_many";
const MAX_TARGETS: usize = 64;
const MAX_PARALLEL: usize = 16;
const MAX_BATCHES: usize = 4;
const TICK: Duration = Duration::from_millis(75);

#[derive(Default)]
pub(super) struct Runs(Arc<Mutex<HashSet<String>>>);

struct Running {
    runs: Arc<Mutex<HashSet<String>>>,
    id: OperationRef,
}

impl Runs {
    fn reserve(&self, id: &OperationRef) -> Result<Running, ServiceError> {
        let mut runs = self.0.lock().unwrap();
        if runs.len() >= MAX_BATCHES {
            return Err(invalid("too many active environment batches"));
        }
        runs.insert(id.id.to_string());
        Ok(Running {
            runs: self.0.clone(),
            id: id.clone(),
        })
    }

    fn contains(&self, id: &OperationRef) -> bool {
        self.0.lock().unwrap().contains(id.id.as_str())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.runs.lock().unwrap().remove(self.id.id.as_str());
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    project_root: PathBuf,
    command: String,
    #[serde(default)]
    shell: crate::environment_protocol::Shell,
    cwd: Option<String>,
    timeout_ms: Option<u64>,
    wait_ms: Option<u64>,
    #[serde(default)]
    environment_ids: Vec<String>,
    #[serde(default)]
    aliases: Vec<String>,
    group: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    max_parallel: Option<usize>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Target {
    environment_id: String,
    alias: String,
    execution_id: OperationRef,
}

fn invalid(message: impl Into<String>) -> ServiceError {
    ServiceError::Rpc(message.into())
}

fn record(
    id: OperationRef,
    method: &str,
    input: Value,
    status: OperationStatus,
    summary: String,
) -> OperationRecord {
    OperationRecord {
        details: dbgatlas_model::OperationDetails {
            input: Some(input),
            ..Default::default()
        },
        operation_id: id,
        adapter_id: "environment".into(),
        capability: method.into(),
        status,
        created_at: Timestamp::now(),
        summary,
        artifacts: vec![],
        raw_output: None,
    }
}

fn select(
    inventory: &[Value],
    ids: &[String],
    aliases: &[String],
    group: Option<&str>,
    tags: &[String],
) -> Result<Vec<Target>, ServiceError> {
    let mut explicit = HashSet::new();
    for id in ids {
        if !inventory
            .iter()
            .any(|node| node["environment_id"] == id.as_str())
        {
            return Err(invalid(format!("unknown environment_id: {id}")));
        }
        explicit.insert(id.as_str());
    }
    for alias in aliases {
        let mut matches = inventory.iter().filter(|node| {
            node["alias"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(alias))
        });
        let node = matches
            .next()
            .ok_or_else(|| invalid(format!("unknown environment alias: {alias}")))?;
        if matches.next().is_some() {
            return Err(invalid(format!(
                "ambiguous environment alias: {alias}; use environment_id"
            )));
        }
        explicit.insert(node["environment_id"].as_str().unwrap());
    }
    let targets = inventory
        .iter()
        .filter(|node| super::node_gateway::matches_group_tags(node, group, tags))
        .filter_map(|node| {
            let id = node["environment_id"].as_str()?;
            if explicit.is_empty() || explicit.contains(id) {
                Some(Target {
                    environment_id: id.into(),
                    alias: node["alias"].as_str()?.into(),
                    execution_id: next_operation_ref(),
                })
            } else {
                None
            }
        })
        .take(MAX_TARGETS + 1)
        .collect::<Vec<_>>();
    if targets.is_empty() || targets.len() > MAX_TARGETS {
        return Err(invalid("batch must select 1 to 64 environments"));
    }
    Ok(targets)
}

impl ServiceHost {
    pub(super) fn submit_environment_batch(
        &self,
        params: Option<Value>,
    ) -> Result<Value, ServiceError> {
        let mut input = params.clone().unwrap_or_default();
        let params: Params = parse_params(params)?;
        let wait_ms =
            super::execution::wait_budget(&json!({"wait_ms":params.wait_ms.unwrap_or(0)}), 0)?;
        let max_parallel = params.max_parallel.unwrap_or(4);
        let spec = CommandSpec {
            command: params.command,
            shell: params.shell,
            cwd: params.cwd,
            timeout_ms: params.timeout_ms.unwrap_or(60_000),
        };
        if !params.project_root.is_absolute()
            || !spec.valid()
            || !(1..=MAX_PARALLEL).contains(&max_parallel)
        {
            return Err(invalid(
                "invalid project_root, command, timeout or max_parallel",
            ));
        }
        if params.environment_ids.is_empty()
            && params.aliases.is_empty()
            && params.group.as_ref().is_none_or(|s| s.trim().is_empty())
            && params.tags.is_empty()
        {
            return Err(invalid(
                "select targets with environment_ids, aliases, group or tags",
            ));
        }
        if params.environment_ids.len() > MAX_TARGETS
            || params.aliases.len() > MAX_TARGETS
            || params.tags.len() > 32
        {
            return Err(invalid("too many batch selectors"));
        }
        let inventory = self.node_gateway.status(&self.history)?;
        let targets = select(
            inventory["environments"].as_array().unwrap(),
            &params.environment_ids,
            &params.aliases,
            params.group.as_deref(),
            &params.tags,
        )?;
        input["targets"] = json!(targets);
        input["max_parallel"] = json!(max_parallel);
        let id = next_operation_ref();
        let running = self.node_gateway.batches.reserve(&id)?;
        let workspace = self.ensure_project_workspace(&params.project_root)?;
        let mut parent = record(
            id.clone(),
            METHOD,
            input,
            OperationStatus::Running,
            "batch accepted".into(),
        );
        workspace.append_operation(&parent)?;
        let host = self.clone();
        let child_params = json!({"project_root":params.project_root,"command":spec.command,"shell":spec.shell,"cwd":spec.cwd,"timeout_ms":spec.timeout_ms});
        let accepted = json!({"execution_id": id, "status":"running", "targets": targets});
        if let Err(error) = std::thread::Builder::new()
            .name("environment-batch".into())
            .spawn(move || {
                let _running = running;
                let result = host.run_environment_batch(
                    &workspace,
                    &parent.operation_id,
                    targets,
                    max_parallel,
                    child_params,
                );
                (parent.status, parent.summary) = match result {
                    Ok((true, summary)) => (OperationStatus::Success, summary),
                    Ok((false, summary)) => (OperationStatus::Failed, summary),
                    Err(error) => (
                        OperationStatus::Unknown,
                        format!("batch stopped before all results were confirmed: {error}"),
                    ),
                };
                parent.details.update_seq += 1;
                if let Err(error) = workspace.append_operation(&parent) {
                    append_service_diagnostic_log(&format!(
                        "failed to archive environment batch result: {error}"
                    ));
                }
            })
        {
            let mut accepted = accepted;
            accepted["observation_error"] = json!(error.to_string());
            return Ok(accepted);
        }
        if wait_ms > 0 {
            match self.environment_execution_get(&json!({"execution_id":id,"wait_ms":wait_ms})) {
                Ok(Some(observed)) => return Ok(observed),
                Err(error) => {
                    let mut accepted = accepted;
                    accepted["observation_error"] = json!(error.to_string());
                    return Ok(accepted);
                }
                Ok(None) => {}
            }
        }
        Ok(accepted)
    }

    fn run_environment_batch(
        &self,
        workspace: &Workspace,
        parent: &OperationRef,
        targets: Vec<Target>,
        max_parallel: usize,
        params: Value,
    ) -> Result<(bool, String), ServiceError> {
        let total = targets.len();
        let mut queue = VecDeque::from(targets);
        let mut active = Vec::with_capacity(max_parallel);
        let mut success = 0;
        while !queue.is_empty() || !active.is_empty() {
            while active.len() < max_parallel {
                let Some(target) = queue.pop_front() else {
                    break;
                };
                let mut args = params.clone();
                args["environment_id"] = json!(target.environment_id);
                let submitted = if self
                    .node_gateway
                    .environment_online(&target.environment_id)?
                {
                    self.submit_environment_operation(
                        "environment.exec",
                        Some(args.clone()),
                        target.execution_id.clone(),
                        Some(parent),
                    )
                } else {
                    Err(invalid("environment is offline"))
                };
                match submitted {
                    Ok(_) => active.push(target.execution_id),
                    Err(error) => {
                        args["parent_execution_id"] = json!(parent);
                        workspace.append_operation(&record(
                            target.execution_id,
                            "environment.exec",
                            args,
                            OperationStatus::Failed,
                            error.to_string(),
                        ))?;
                    }
                }
            }
            let mut index = 0;
            while index < active.len() {
                if self.node_gateway.environments.active(&active[index])? {
                    index += 1;
                } else {
                    let id = active.swap_remove(index);
                    let row = workspace
                        .get_operation(&id)?
                        .ok_or_else(|| invalid("batch child execution record disappeared"))?;
                    success += usize::from(row.status == OperationStatus::Success);
                }
            }
            if !active.is_empty() {
                std::thread::sleep(TICK);
            }
        }
        Ok((
            success == total,
            format!("{success}/{total} environments succeeded"),
        ))
    }

    pub(super) fn observe_environment_batch(
        &self,
        mut record: OperationRecord,
        params: &Value,
    ) -> Result<Value, ServiceError> {
        let targets: Vec<Target> = serde_json::from_value(
            record
                .details
                .input
                .as_ref()
                .ok_or_else(|| invalid("batch has no saved targets"))?["targets"]
                .clone(),
        )?;
        let budget = super::execution::wait_budget(params, 0)?;
        let deadline = Instant::now() + Duration::from_millis(budget);
        let after = params["after_seq"].as_u64();
        loop {
            let active = self.node_gateway.batches.contains(&record.operation_id);
            if !active && !super::execution::terminal(&record.status) {
                record = self
                    .history
                    .environment_execution(&record.operation_id)?
                    .ok_or_else(|| invalid("batch execution record disappeared"))?;
                if !super::execution::terminal(&record.status) {
                    record.status = OperationStatus::Unknown;
                    record.summary =
                        "controller ended before batch completion was confirmed".into();
                }
            }
            let finalized = super::execution::terminal(&record.status);
            let mut sequence = record.details.update_seq;
            let mut rows = Vec::with_capacity(targets.len());
            for target in &targets {
                let child = self.history.environment_execution(&target.execution_id)?;
                let (status, summary) = match child {
                    Some(child) => {
                        sequence += child.details.update_seq + 1;
                        if !super::execution::terminal(&child.status)
                            && !self
                                .node_gateway
                                .environments
                                .active(&target.execution_id)?
                        {
                            // A terminal update may have committed while checking the live exchange.
                            let child = self
                                .history
                                .environment_execution(&target.execution_id)?
                                .unwrap_or(child);
                            if super::execution::terminal(&child.status) {
                                (json!(child.status), child.summary)
                            } else {
                                (
                                    json!("unknown"),
                                    "child outcome could not be confirmed".into(),
                                )
                            }
                        } else {
                            (json!(child.status), child.summary)
                        }
                    }
                    None if finalized => {
                        (json!("not_started"), "command was never dispatched".into())
                    }
                    None => (json!("queued"), "waiting for a batch slot".into()),
                };
                rows.push(json!({"environment_id":target.environment_id,"alias":target.alias,"execution_id":target.execution_id,"status":status,"summary":summary}));
            }
            if finalized || Instant::now() >= deadline || after.is_some_and(|seq| sequence > seq) {
                return Ok(
                    json!({"execution_id":record.operation_id,"action":METHOD,"status":record.status,"summary":record.summary,"finalized":finalized,"sequence":sequence,"result":{"targets":rows}}),
                );
            }
            std::thread::sleep(TICK.min(deadline.saturating_duration_since(Instant::now())));
            record = self
                .history
                .environment_execution(&record.operation_id)?
                .ok_or_else(|| invalid("batch execution record disappeared"))?;
        }
    }
}
