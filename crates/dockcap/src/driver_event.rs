//! Versioned lifecycle evidence from an owned driver to its supervisor.
//! Ready means a capture reached USB completion, never panel scanout proof.
use serde::{Deserialize, Serialize};

pub const MAX_EVENT_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    Ready,
    Layout,
    OutputMissing,
    OutputAmbiguous,
    NoTiming,
    /// macOS already drives this exact monitor over DisplayPort; no duplicate desktop is made.
    NativeOutput,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<SourceLayout>,
}

/// Sent separately so older supervisors still receive the original Ready line.
/// The physical identity is a digest, never raw EDID or a USB serial.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceLayout {
    pub serial: u32,
    pub identity: crate::layout::Identity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sizes: Option<crate::displaylink::scaling::DesktopSizes>,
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
            layout: None,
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
        match (&value.event, &value.layout) {
            (Lifecycle::Layout, Some(layout))
                if value.source_id.is_some_and(|id| id != 0)
                    && layout.serial != 0
                    && layout.identity.valid()
                    && layout.sizes.is_none_or(|s| s.valid())
                    && layout.output.as_ref().is_none_or(|o| {
                        !o.is_empty() && o.len() <= 160 && !o.chars().any(char::is_control)
                    })
                    && value.completed_frames.is_none() => {}
            (Lifecycle::Layout, _) | (_, Some(_)) => return Err(EventError::Readiness),
            _ => {}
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
        let native = DriverEvent::new(Lifecycle::NativeOutput, None, None);
        assert!(serde_json::to_string(&native)
            .unwrap()
            .contains(r#""event":"native_output""#));
        assert_eq!(
            DriverEvent::from_json_line(&serde_json::to_string(&native).unwrap()).unwrap(),
            native
        );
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
