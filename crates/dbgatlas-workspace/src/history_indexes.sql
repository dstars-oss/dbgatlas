CREATE INDEX IF NOT EXISTS executions_time ON executions(workspace_id, created DESC, id DESC);
CREATE INDEX IF NOT EXISTS executions_session ON executions(workspace_id, session_id, created DESC, id DESC);
CREATE INDEX IF NOT EXISTS executions_status ON executions(workspace_id, status, created DESC, id DESC);
CREATE INDEX IF NOT EXISTS artifacts_producer ON artifacts(workspace_id, producer_execution_id);
CREATE INDEX IF NOT EXISTS history_execution ON history_entries(workspace_id, execution_id, sequence);
CREATE INDEX IF NOT EXISTS history_session ON history_entries(workspace_id, session_id, sequence);
CREATE INDEX IF NOT EXISTS sessions_history_identity ON sessions(workspace_id, json_extract(record,'$.target.history_identity'))
    WHERE json_extract(record,'$.target.history_identity') IS NOT NULL;
