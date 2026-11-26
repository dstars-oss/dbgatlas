use serde::de::{self, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

mod session;
pub use session::*;

pub const DEFAULT_INLINE_RESULT_BYTE_LIMIT: usize = 64 * 1024;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("invalid DbgAtlas id: {reason}")]
pub struct InvalidId {
    reason: &'static str,
}

impl InvalidId {
    fn new(reason: &'static str) -> Self {
        Self { reason }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct Id(String);

impl<'de> Deserialize<'de> for Id {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl Id {
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidId> {
        let value = value.into();
        if value.trim().is_empty() {
            return Err(InvalidId::new("id must not be empty"));
        }
        if value.contains('/') || value.contains('\\') {
            return Err(InvalidId::new("id must not contain path separators"));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Id {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for Id {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl FromStr for Id {
    type Err = InvalidId;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Timestamp {
    pub unix_millis: u64,
}

impl Timestamp {
    pub fn now() -> Self {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        Self {
            unix_millis: millis.try_into().unwrap_or(u64::MAX),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WorkspaceRef {
    pub root: PathBuf,
}

impl WorkspaceRef {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

macro_rules! define_ref {
    ($name:ident) => {
        #[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
        pub struct $name {
            pub id: Id,
        }

        impl $name {
            pub fn new(id: Id) -> Self {
                Self { id }
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                struct RefVisitor;

                impl<'de> Visitor<'de> for RefVisitor {
                    type Value = $name;

                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        formatter.write_str("a ref id string or an object with an id field")
                    }

                    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
                    where
                        E: de::Error,
                    {
                        Id::new(value).map($name::new).map_err(E::custom)
                    }

                    fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
                    where
                        E: de::Error,
                    {
                        Id::new(value).map($name::new).map_err(E::custom)
                    }

                    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
                    where
                        A: MapAccess<'de>,
                    {
                        let mut id = None;
                        while let Some(key) = map.next_key::<String>()? {
                            match key.as_str() {
                                "id" => {
                                    if id.is_some() {
                                        return Err(de::Error::duplicate_field("id"));
                                    }
                                    id = Some(map.next_value::<Id>()?);
                                }
                                _ => {
                                    let _: IgnoredAny = map.next_value()?;
                                }
                            }
                        }
                        let id = id.ok_or_else(|| de::Error::missing_field("id"))?;
                        Ok($name::new(id))
                    }
                }

                deserializer.deserialize_any(RefVisitor)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.id.fmt(formatter)
            }
        }
    };
}

define_ref!(TargetRef);
define_ref!(SessionRef);
define_ref!(RecordingRef);
define_ref!(ArtifactRef);
define_ref!(OperationRef);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultPreview<T> {
    pub value: T,
    pub truncated: bool,
    pub full_byte_len: u64,
    pub inline_byte_limit: u64,
}

impl ResultPreview<String> {
    pub fn utf8(text: &str, byte_limit: usize) -> Self {
        let full_byte_len = text.len() as u64;
        if text.len() <= byte_limit {
            return Self {
                value: text.to_string(),
                truncated: false,
                full_byte_len,
                inline_byte_limit: byte_limit as u64,
            };
        }

        let mut end = byte_limit;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        Self {
            value: text[..end].to_string(),
            truncated: true,
            full_byte_len,
            inline_byte_limit: byte_limit as u64,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultDelivery {
    pub truncated: bool,
    pub full_byte_len: u64,
    pub inline_byte_limit: u64,
    pub full_artifact_ref: ArtifactRef,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorContext {
    pub code: String,
    pub message: String,
}

impl ErrorContext {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_rejects_empty_and_path_like_values() {
        assert!(Id::new("").is_err());
        assert!(Id::new("a/b").is_err());
        assert!(Id::new("a\\b").is_err());
    }

    #[test]
    fn id_accepts_plain_values() {
        let id = Id::new("artifact-001").unwrap();
        assert_eq!(id.as_str(), "artifact-001");
    }

    #[test]
    fn session_ref_deserializes_from_string() {
        let session: SessionRef = serde_json::from_str(r#""session-001""#).unwrap();
        assert_eq!(session.id.as_str(), "session-001");
    }

    #[test]
    fn session_ref_deserializes_from_object_and_ignores_kind() {
        let session: SessionRef =
            serde_json::from_str(r#"{"kind":"debug","id":"session-001"}"#).unwrap();
        assert_eq!(session.id.as_str(), "session-001");
    }

    #[test]
    fn session_ref_serializes_as_object_for_compatibility() {
        let session = SessionRef::new(Id::new("session-001").unwrap());
        assert_eq!(
            serde_json::to_value(session).unwrap(),
            serde_json::json!({"id":"session-001"})
        );
    }

    #[test]
    fn utf8_result_preview_respects_byte_boundary() {
        let preview = ResultPreview::utf8("你你你", 5);
        assert_eq!(preview.value, "你");
        assert!(preview.truncated);
        assert_eq!(preview.full_byte_len, 9);
        assert_eq!(preview.inline_byte_limit, 5);
    }

    #[test]
    fn small_result_preview_is_not_truncated() {
        let preview = ResultPreview::utf8("hello", DEFAULT_INLINE_RESULT_BYTE_LIMIT);
        assert_eq!(preview.value, "hello");
        assert!(!preview.truncated);
        assert_eq!(preview.full_byte_len, 5);
    }
}

#[test]
fn object_and_string_references_validate_ids_identically() {
    for value in [
        serde_json::json!("../invalid"),
        serde_json::json!({"id":"../invalid"}),
        serde_json::json!({"id":""}),
    ] {
        assert!(serde_json::from_value::<OperationRef>(value).is_err());
    }
}
