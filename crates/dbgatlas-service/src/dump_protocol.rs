//! Wire contract for Windows node debugging.
use dbgatlas_debug::DebugTarget;
use dbgatlas_model::{
    CleanupResult, OperationRef, OperationState as OperationStatus, ProcessInstance,
    SessionLifecycle, SessionRef, StateObservation, WorkerBinding,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) const RECONCILE_WINDOW: std::time::Duration = std::time::Duration::from_secs(180);
pub(crate) const MAX_OUTPUT: usize = 256 * 1024;
pub(crate) const CAPABILITY: &str = "dump.diagnostics.v1";
pub(crate) const NATIVE_CAPABILITY: &str = "debug.user_mode.v1";
pub(crate) const MAX_SESSIONS: usize = 8;
pub(crate) const MAX_NODE_MESSAGE: usize = MAX_OUTPUT * 6 + 64 * 1024;
pub(crate) const MAX_NODE_REQUEST: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum View {
    Registers,
    InstructionPointer,
    Stack,
    Modules,
    Threads,
}

impl View {
    pub(crate) fn command(self) -> &'static str {
        match self {
            Self::Registers => "r",
            Self::InstructionPointer => "r rip",
            Self::Stack => "k",
            Self::Modules => "lm",
            Self::Threads => "~",
        }
    }
    pub(crate) fn parse(command: &str) -> Option<Self> {
        [
            Self::Registers,
            Self::InstructionPointer,
            Self::Stack,
            Self::Modules,
            Self::Threads,
        ]
        .into_iter()
        .find(|view| view.command().eq_ignore_ascii_case(command.trim()))
    }
}

pub(crate) fn valid_file(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    let device = stem
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    !stem.is_empty()
        && !(stem.starts_with('.') || stem.ends_with(' ') || stem.ends_with('.'))
        && name.len() <= 180
        && ext.eq_ignore_ascii_case("dmp")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._-".contains(&b))
        && !matches!(device.as_str(), "CON" | "NUL" | "PRN" | "AUX")
        && !(device.len() == 4
            && (device.starts_with("COM") || device.starts_with("LPT"))
            && device.as_bytes()[3].is_ascii_digit())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Action {
    Open {
        file: String,
    },
    Inspect {
        view: View,
    },
    Close,
    NativeOpen {
        target: DebugTarget,
        startup_timeout_ms: Option<u64>,
    },
    NativeCommand {
        command: String,
    },
    NativeInterrupt {
        expected_epoch: Option<u64>,
    },
    NativeCancel {
        operation_id: OperationRef,
    },
    NativeClose,
    NativeKill,
}

impl Action {
    pub(crate) fn is_native(&self) -> bool {
        !matches!(self, Self::Open { .. } | Self::Inspect { .. } | Self::Close)
    }

    pub(crate) fn command(&self) -> Option<&str> {
        match self {
            Self::Inspect { view } => Some(view.command()),
            Self::NativeCommand { command } => Some(command),
            _ => None,
        }
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub session_id: SessionRef,
    pub execution_id: OperationRef,
    pub action: Action,
}
impl Request {
    pub(crate) fn valid(&self) -> bool {
        generated(self.session_id.id.as_str(), "session-")
            && generated(self.execution_id.id.as_str(), "op-")
            && match &self.action {
                Action::Open { file } => valid_file(file),
                Action::NativeOpen { target, .. } => match target {
                    DebugTarget::File { path } => path.to_str().is_some_and(valid_file),
                    DebugTarget::Launch { executable, .. } => executable.is_absolute(),
                    DebugTarget::Attach { .. } => true,
                    DebugTarget::Kdnet(_) => false,
                },
                Action::NativeCancel { operation_id } => generated(operation_id.id.as_str(), "op-"),
                _ => true,
            }
    }
}

fn generated(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix)
        .is_some_and(|v| v.len() == 36 && Uuid::try_parse(v).is_ok())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct NativeOutcome {
    pub status: OperationStatus,
    pub summary: String,
    pub output: Option<NativeOutput>,
    pub output_error: Option<String>,
    pub control: Option<serde_json::Value>,
    pub observation: Option<Observation>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct NativeOutput {
    pub text: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Observation {
    pub session_id: SessionRef,
    pub lifecycle: SessionLifecycle,
    pub worker: Option<WorkerBinding>,
    pub target_process: Option<ProcessInstance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub process_confirmed: bool,
    pub target_state: StateObservation,
    pub cleanup: CleanupResult,
    pub context: serde_json::Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Outcome {
    Opened {
        worker_id: dbgatlas_model::Id,
        process: dbgatlas_model::ProcessInstance,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_sha256: Option<String>,
    },
    Output {
        text: String,
        sha256: String,
    },
    Closed,
    OutputUnavailable {
        message: String,
    },
    Failed {
        message: String,
    },
    Unknown {
        message: String,
    },
    Native {
        result: Box<NativeOutcome>,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    pub execution_id: OperationRef,
    pub session_id: SessionRef,
    pub outcome: Outcome,
}
#[derive(Deserialize, Serialize)]
pub(crate) struct Poll {
    pub identity: crate::node_client::NodeIdentity,
    pub instance: Uuid,
    pub controller: Option<Uuid>,
    pub receipt: Option<Receipt>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub native: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted: Vec<OperationRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observations: Vec<Observation>,
}
#[derive(Deserialize, Serialize)]
pub(crate) struct Delivery {
    pub controller: Uuid,
    pub acknowledged: Option<OperationRef>,
    pub request: Option<Request>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_receipt: Option<OperationRef>,
}

#[test]
fn dump_selectors_are_leaf_names_and_complete_views() {
    for file in [
        "../a.dmp",
        "C:/a.dmp",
        r"\\server\a.dmp",
        "a.dmp:ads",
        "NUL.dmp",
        "COM3.x.dmp",
        "a.run",
    ] {
        assert!(!valid_file(file), "{file}")
    }
    assert!(valid_file("Crash 01.DMP"));
    assert!(View::parse("R RIP").is_some());
    assert!(View::parse("r rip; k").is_none());
    assert!(View::parse("r rip=0").is_none());
}
