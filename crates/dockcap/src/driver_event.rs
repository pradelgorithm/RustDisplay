//! Versioned lifecycle evidence from an owned driver to its supervisor.
//! Ready means a capture reached USB completion, never panel scanout proof.
use serde::{Deserialize, Serialize};

pub const MAX_EVENT_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    Ready,
    Progress,
    Stopped,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriverEvent {
    pub version: u8,
    pub event: Lifecycle,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_frames: Option<u64>,
}

#[derive(Debug, thiserror::Error)]
pub enum EventError {
    #[error("driver event exceeds 1024 bytes")]
    Capacity,
    #[error("unsupported driver event version {0}")]
    Version(u8),
    #[error("ready/progress event lacks a nonzero source and completed frame count")]
    Readiness,
    #[error("invalid driver event: {0}")]
    Json(#[from] serde_json::Error),
}

impl DriverEvent {
    pub fn new(event: Lifecycle, source_id: Option<u32>, completed_frames: Option<u64>) -> Self {
        Self {
            version: 1,
            event,
            source_id,
            completed_frames,
        }
    }

    pub fn from_json_line(line: &str) -> Result<Self, EventError> {
        if line.len() > MAX_EVENT_BYTES {
            return Err(EventError::Capacity);
        }
        let value: Self = serde_json::from_str(line)?;
        if value.version != 1 {
            return Err(EventError::Version(value.version));
        }
        if matches!(value.event, Lifecycle::Ready | Lifecycle::Progress)
            && (value.source_id.is_none_or(|id| id == 0)
                || value.completed_frames.is_none_or(|count| count == 0))
        {
            return Err(EventError::Readiness);
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lifecycle_boundary_rejects_ambiguous_readiness_and_future_versions() {
        let ready = DriverEvent::new(Lifecycle::Ready, Some(83), Some(1));
        assert_eq!(
            DriverEvent::from_json_line(&serde_json::to_string(&ready).unwrap()).unwrap(),
            ready
        );
        for line in [
            r#"{"version":1,"event":"ready"}"#,
            r#"{"version":1,"event":"progress","source_id":0,"completed_frames":1}"#,
            r#"{"version":1,"event":"ready","source_id":83,"completed_frames":0}"#,
            r#"{"version":2,"event":"stopped"}"#,
            r#"{"version":1,"event":"ready","source_id":83,"completed_frames":1,"other":0}"#,
        ] {
            assert!(DriverEvent::from_json_line(line).is_err(), "{line}");
        }
        assert!(matches!(
            DriverEvent::from_json_line(&" ".repeat(MAX_EVENT_BYTES + 1)),
            Err(EventError::Capacity)
        ));
        assert_eq!(
            DriverEvent::from_json_line(r#"{"version":1,"event":"failed"}"#)
                .unwrap()
                .source_id,
            None
        );
    }
}
