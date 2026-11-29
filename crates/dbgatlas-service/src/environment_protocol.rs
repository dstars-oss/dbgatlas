use crate::node_client::NodeIdentity;
use dbgatlas_model::OperationRef;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) const POLL_PATH: &str = "/v1/environment/poll";
pub(crate) const FILE_PATH: &str = "/v1/environment/file";
pub(crate) const CAPABILITIES: [&str; 3] = [
    "environment.exec.v1",
    "environment.upload.v1",
    "environment.download.v1",
];
pub(crate) const CHUNK_BYTES: usize = 32 * 1024;
pub(crate) const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
pub(crate) const OUTPUT_BYTES: usize = 24 * 1024;
pub(crate) const MAX_TIMEOUT_MS: u64 = 30 * 60 * 1000;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Metadata {
    pub alias: Option<String>,
    pub group: Option<String>,
    pub tags: Vec<String>,
    pub description: Option<String>,
}

impl Metadata {
    pub(crate) fn valid(&self) -> bool {
        let text = |value: &str, max| {
            !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control)
        };
        self.alias.as_ref().is_none_or(|s| text(s, 100))
            && self.group.as_ref().is_none_or(|s| text(s, 100))
            && self.description.as_ref().is_none_or(|s| text(s, 500))
            && self.tags.len() <= 32
            && self.tags.iter().all(|s| text(s, 100))
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Shell {
    #[default]
    Powershell,
    Cmd,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CommandSpec {
    pub command: String,
    pub shell: Shell,
    pub cwd: Option<String>,
    pub timeout_ms: u64,
}

impl CommandSpec {
    pub(crate) fn valid(&self) -> bool {
        !self.command.trim().is_empty()
            && self.command.len() <= 4096
            && !self.command.contains('\0')
            && self
                .cwd
                .as_ref()
                .is_none_or(|cwd| !cwd.is_empty() && cwd.len() <= 4096 && !cwd.contains('\0'))
            && (1..=MAX_TIMEOUT_MS).contains(&self.timeout_ms)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Action {
    Exec {
        spec: CommandSpec,
    },
    Upload {
        remote_path: String,
        size: u64,
        sha256: String,
    },
    Download {
        remote_path: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Request {
    pub id: OperationRef,
    pub action: Action,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Outcome {
    Exec {
        exit_code: i32,
        timed_out: bool,
        stdout: String,
        stderr: String,
        stdout_truncated: bool,
        stderr_truncated: bool,
    },
    File {
        size: u64,
        sha256: String,
    },
    Failed {
        message: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Receipt {
    pub id: OperationRef,
    pub outcome: Outcome,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Poll {
    pub identity: NodeIdentity,
    pub instance: Uuid,
    pub metadata: Metadata,
    pub receipt: Option<Receipt>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Delivery {
    pub request: Option<Request>,
    pub acknowledged: Option<OperationRef>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileRequest {
    pub identity: NodeIdentity,
    pub instance: Uuid,
    pub id: OperationRef,
    pub offset: u64,
    pub data: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct FileResponse {
    pub data: Option<String>,
    pub error: Option<String>,
}

/// Portable relative names beneath the node's explicitly enabled file directory.
pub(crate) fn file_components(path: &str) -> Option<Vec<&str>> {
    if path.is_empty() || path.len() > 1024 {
        return None;
    }
    path.split(['/', '\\'])
        .map(|part| {
            let name = part.split('.').next()?.trim_end().to_ascii_uppercase();
            let device = matches!(
                name.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            ) || ["COM", "LPT"].iter().any(|prefix| {
                name.strip_prefix(prefix).is_some_and(|n| {
                    matches!(
                        n,
                        "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                })
            });
            (!part.is_empty()
                && part.len() <= 255
                && !part.ends_with(['.', ' '])
                && !device
                && !part.chars().any(|c| {
                    c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|')
                }))
            .then_some(part)
        })
        .collect()
}
