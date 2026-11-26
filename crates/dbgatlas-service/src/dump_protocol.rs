//! Wire contract for diagnostics on operator-provided Windows minidumps.
use dbgatlas_model::{OperationRef, SessionRef};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) const RECONCILE_WINDOW: std::time::Duration = std::time::Duration::from_secs(180);
pub(crate) const MAX_OUTPUT: usize = 256 * 1024;
pub(crate) const CAPABILITY: &str = "dump.diagnostics.v1";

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
    Open { file: String },
    Inspect { view: View },
    Close,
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
        fn generated(id: &str, prefix: &str) -> bool {
            id.strip_prefix(prefix)
                .is_some_and(|v| v.len() == 36 && Uuid::try_parse(v).is_ok())
        }
        generated(self.session_id.id.as_str(), "session-")
            && generated(self.execution_id.id.as_str(), "op-")
            && !matches!(&self.action, Action::Open {file} if !valid_file(file))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Outcome {
    Opened {
        worker_id: dbgatlas_model::Id,
        process: dbgatlas_model::ProcessInstance,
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
}
#[derive(Deserialize, Serialize)]
pub(crate) struct Delivery {
    pub controller: Uuid,
    pub acknowledged: Option<OperationRef>,
    pub request: Option<Request>,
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
