//! Persistent layout shared by the block and metadata stores.
//! An unmarked store already uses format 1. Never update an existing marker.
use crate::error::{MistError, Result};
use crate::protocol::{LIBRARY_VERSION, STORAGE_FORMAT_GENERATION};
use serde::{Deserialize, Serialize};

pub const MARKER: &str = "FORMAT";
pub const MAX_MARKER_BYTES: usize = 4096;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Format {
    storage_format: u32,
    written_by: String,
}

pub fn initial_marker() -> Vec<u8> {
    serde_json::to_vec(&Format {
        storage_format: 1,
        written_by: LIBRARY_VERSION.into(),
    })
    .expect("format marker contains only a number and a string")
}

pub fn unreadable(detail: impl std::fmt::Display) -> MistError {
    MistError::Config(format!(
        "Cannot open mistlib storage with unreadable FORMAT ({detail}). Check permissions or restore the marker from a backup before reopening."
    ))
}

pub fn validate(bytes: &[u8]) -> Result<()> {
    if bytes.len() > MAX_MARKER_BYTES {
        return Err(unreadable("marker too large"));
    }
    let marker: Format = serde_json::from_slice(bytes).map_err(unreadable)?;
    if marker.storage_format == 0 || marker.written_by.trim().is_empty() {
        return Err(unreadable("invalid format or writer version"));
    }
    if marker.storage_format > STORAGE_FORMAT_GENERATION {
        return Err(MistError::Config(format!(
            "Refused storage downgrade. FORMAT {} was written by mistlib {}, but mistlib {} supports up to format {}. Upgrade mistlib to a build that supports format {} or open a different store.",
            marker.storage_format, marker.written_by, LIBRARY_VERSION, STORAGE_FORMAT_GENERATION, marker.storage_format
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_is_independent_of_writer_release() {
        validate(&initial_marker()).unwrap();
        validate(br#"{"storageFormat":1,"writtenBy":"9.1.0","extra":true}"#).unwrap();
        let message = validate(br#"{"storageFormat":2,"writtenBy":"0.9.0"}"#)
            .unwrap_err()
            .to_string();
        for part in ["FORMAT 2", "0.9.0", LIBRARY_VERSION, "format 1", "Upgrade"] {
            assert!(message.contains(part), "{message}");
        }
    }

    #[test]
    fn invalid_markers_are_never_treated_as_new_stores() {
        for bytes in [
            "",
            "not json",
            "{}",
            r#"{"storageFormat":0,"writtenBy":"0.9.0"}"#,
        ] {
            assert!(validate(bytes.as_bytes())
                .unwrap_err()
                .to_string()
                .contains("unreadable FORMAT"));
        }
        assert!(validate(&[b' '; MAX_MARKER_BYTES + 1]).is_err());
    }
}
