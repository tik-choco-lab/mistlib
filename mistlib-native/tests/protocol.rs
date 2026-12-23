//! Check the host-facing diagnostics and the real process-wide store in isolation.
use mistlib_core::protocol::{LIBRARY_VERSION, STORAGE_FORMAT_GENERATION};

#[test]
fn stats_expose_protocol_without_joining_a_room() {
    let mut buffer = vec![0; 8192];
    // SAFETY: the buffer is writable for its entire reported length.
    let len = unsafe { mistlib::ffi::get_stats(buffer.as_mut_ptr(), buffer.len()) };
    let stats: serde_json::Value = serde_json::from_slice(&buffer[..len as usize]).unwrap();
    let info = &stats["protocol"];
    assert_eq!(info["libraryVersion"], LIBRARY_VERSION);
    assert_eq!(info["wireGeneration"], 4);
    assert_eq!(info["minWireGeneration"], 4);
    assert_eq!(info["features"], serde_json::json!(["ru1", "iq1"]));
    assert_eq!(info["storageFormatGeneration"], STORAGE_FORMAT_GENERATION);
    assert_eq!(info["incompatiblePeers"], serde_json::json!([]));
}

#[tokio::test]
async fn future_layout_is_refused_before_metadata_or_global_storage_initialization() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("FORMAT");
    let bytes = br#"{"storageFormat":2,"writtenBy":"0.9.0"}"#;
    std::fs::write(&marker, bytes).unwrap();
    let err = mistlib::storage::try_init_storage(&Default::default(), Some(dir.path().to_owned()))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Upgrade mistlib"));
    assert!(!mistlib::storage::STORAGE.initialized());
    assert!(!dir.path().join("meta").exists());
    assert_eq!(std::fs::read(marker).unwrap(), bytes);
}
