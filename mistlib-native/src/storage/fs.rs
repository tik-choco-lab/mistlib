use super::durable;
use async_trait::async_trait;
use mistlib_core::error::{MistError, Result};
use mistlib_core::storage::is_valid_cid;
use mistlib_core::storage::BlockStore;
use std::path::{Path, PathBuf};
use tokio::fs;

pub struct NativeBlockStore {
    base_dir: PathBuf,
}

impl NativeBlockStore {
    pub async fn new<P: AsRef<Path>>(path: P) -> Result<Self> {
        let base_dir = path.as_ref().to_path_buf();
        durable::open_block_dir(base_dir.clone())
            .await
            .map_err(|e| {
                MistError::Config(format!(
                    "Cannot open storage at {}. Check FORMAT and directory permissions. {e}",
                    base_dir.display()
                ))
            })?;
        Ok(Self { base_dir })
    }

    fn cid_path(&self, cid: &str) -> PathBuf {
        self.base_dir.join(cid)
    }

    /// Rejects any CID that isn't a well-formed CIDv1 before it is joined to
    /// `base_dir`. Untrusted peers supply CIDs over the storage protocol, and
    /// `is_valid_cid` guarantees the string contains no path separator, `..`,
    /// or drive/root prefix — so the join can't escape the block directory.
    fn safe_cid_path(&self, cid: &str) -> Option<PathBuf> {
        if is_valid_cid(cid) {
            Some(self.cid_path(cid))
        } else {
            None
        }
    }
}

#[async_trait]
impl BlockStore for NativeBlockStore {
    /// `Ok` means the block is durable on this node (see [`durable`]); it does not mean that any
    /// other node has a copy.
    async fn store_block(&self, cid: &str, data: &[u8]) -> Result<()> {
        let path = self.safe_cid_path(cid).ok_or_else(|| {
            MistError::Internal(format!("Refusing to store block with invalid CID: {}", cid))
        })?;
        durable::replace(path, data)
            .await
            .map_err(|e| MistError::Internal(format!("Failed to write block {}: {}", cid, e)))
    }

    async fn load_block(&self, cid: &str) -> Result<Option<Vec<u8>>> {
        let path = match self.safe_cid_path(cid) {
            Some(path) => path,
            None => return Ok(None),
        };
        match fs::read(&path).await {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(MistError::Internal(format!(
                "Failed to read block {}: {}",
                cid, e
            ))),
        }
    }

    /// Not synced: a deleted block that reappears after a power cut is still a valid block.
    async fn delete_block(&self, cid: &str) -> Result<()> {
        let path = match self.safe_cid_path(cid) {
            Some(path) => path,
            None => return Ok(()),
        };
        match fs::remove_file(&path).await {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(MistError::Internal(format!(
                "Failed to delete block {}: {}",
                cid, e
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mistlib_core::storage::cid::MULTICODEC_RAW;
    use mistlib_core::storage::compute_cid;

    fn unique_temp_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "mistlib_native_fs_test_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[tokio::test]
    async fn load_block_rejects_path_traversal_and_absolute_cids() {
        let root = unique_temp_dir("traversal");
        let base_dir = root.join("blocks");
        fs::create_dir_all(&base_dir).await.unwrap();

        // Place a "secret" file outside of base_dir that a traversal CID
        // would target if validation were missing.
        let secret_path = root.join("secret.txt");
        fs::write(&secret_path, b"top secret contents")
            .await
            .unwrap();

        let store = NativeBlockStore { base_dir };

        // Relative traversal CID must not escape base_dir.
        let traversal_cid = "../secret.txt";
        let result = store.load_block(traversal_cid).await.unwrap();
        assert!(
            result.is_none(),
            "traversal CID must not read a file outside base_dir"
        );

        // Absolute path CID must also be rejected.
        let absolute_cid = secret_path.to_string_lossy().to_string();
        let result = store.load_block(&absolute_cid).await.unwrap();
        assert!(
            result.is_none(),
            "absolute path CID must not read a file outside base_dir"
        );

        fs::remove_dir_all(&root).await.ok();
    }

    #[tokio::test]
    async fn store_block_rejects_invalid_cid() {
        let root = unique_temp_dir("store_invalid");
        fs::create_dir_all(&root).await.unwrap();
        let store = NativeBlockStore {
            base_dir: root.clone(),
        };

        let result = store.store_block("../escape", b"data").await;
        assert!(result.is_err(), "invalid CID must be rejected on store");

        fs::remove_dir_all(&root).await.ok();
    }

    #[tokio::test]
    async fn valid_cid_round_trips() {
        let root = unique_temp_dir("round_trip");
        fs::create_dir_all(&root).await.unwrap();
        let store = NativeBlockStore {
            base_dir: root.clone(),
        };

        let data = b"hi";
        let cid = compute_cid(data, MULTICODEC_RAW);
        assert!(is_valid_cid(&cid));

        store.store_block(&cid, data).await.unwrap();
        let loaded = store.load_block(&cid).await.unwrap();
        assert_eq!(loaded.as_deref(), Some(&data[..]));

        fs::remove_dir_all(&root).await.ok();
    }

    #[tokio::test]
    async fn storing_again_repairs_a_truncated_block() {
        let dir = tempfile::tempdir().unwrap();
        let store = NativeBlockStore::new(dir.path()).await.unwrap();
        let data = b"block that an older version lost in a power cut";
        let cid = compute_cid(data, MULTICODEC_RAW);
        std::fs::write(dir.path().join(&cid), b"").unwrap();

        store.store_block(&cid, data).await.unwrap();
        assert_eq!(
            store.load_block(&cid).await.unwrap().as_deref(),
            Some(&data[..])
        );
    }
}

#[cfg(test)]
mod format_tests {
    use super::*;
    use mistlib_core::protocol::LIBRARY_VERSION;
    use mistlib_core::storage::format;

    /// A shared, pre-existing store this user cannot write (e.g. another user's
    /// `/tmp/mistlib_blocks`) opened before the marker existed and must still open.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unmarked_store_that_cannot_take_a_marker_still_opens() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(dir.path().join("probe"), b"").is_ok() {
            return; // Running with privileges that ignore permissions.
        }
        let opened = NativeBlockStore::new(dir.path()).await;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        opened.unwrap();
        assert!(!dir.path().join(format::MARKER).exists());
    }

    #[tokio::test]
    async fn opening_an_unmarked_store_creates_only_one_marker_and_preserves_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"existing block";
        let cid =
            mistlib_core::storage::compute_cid(bytes, mistlib_core::storage::cid::MULTICODEC_RAW);
        fs::write(dir.path().join(&cid), bytes).await.unwrap();
        let opens = (0..8).map(|_| NativeBlockStore::new(dir.path()));
        for result in futures::future::join_all(opens).await {
            assert_eq!(
                result.unwrap().load_block(&cid).await.unwrap().unwrap(),
                bytes
            );
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        let path = dir.path().join(format::MARKER);
        assert_eq!(fs::read(&path).await.unwrap(), format::initial_marker());
        let existing = br#"{"writtenBy":"0.6.6", "storageFormat":1}"#;
        fs::write(&path, existing).await.unwrap();
        NativeBlockStore::new(dir.path()).await.unwrap();
        assert_eq!(fs::read(path).await.unwrap(), existing);
    }

    #[tokio::test]
    async fn invalid_or_newer_format_refuses_open_before_any_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format::MARKER);
        let old_temp = dir.path().join(".tmp-preserve");
        let file = std::fs::File::create(&old_temp).unwrap();
        file.set_modified(std::time::UNIX_EPOCH).unwrap();
        for (marker, expected) in [
            ("garbage", "unreadable FORMAT"),
            (
                r#"{"storageFormat":2,"writtenBy":"0.9.0"}"#,
                "Upgrade mistlib",
            ),
        ] {
            fs::write(&path, marker).await.unwrap();
            let err = NativeBlockStore::new(dir.path())
                .await
                .err()
                .unwrap()
                .to_string();
            assert!(err.contains(expected), "{err}");
            if marker.starts_with('{') {
                assert!(
                    err.contains(LIBRARY_VERSION) && err.contains("0.9.0"),
                    "{err}"
                );
            }
            assert_eq!(fs::read_to_string(&path).await.unwrap(), marker);
            assert!(old_temp.exists());
        }
    }
}
