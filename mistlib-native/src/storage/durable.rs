//! Crash-safe file replacement shared by the block and meta stores.
//!
//! When [`replace`] returns `Ok`, the operating system has been asked to put both the bytes and
//! the directory entry on the storage device and has reported success, so the file survives a
//! power cut. At every earlier point a reader (or the next boot) sees the old file or no file,
//! never a partial one. This says nothing about copies on other nodes.

use mistlib_core::storage::format;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// Neither a CID nor a hex-encoded meta key can start with this.
const TEMP_PREFIX: &str = ".tmp-";
/// Temporary files live for one write. Anything this old was left by a crash.
const STALE_TEMP_AGE: Duration = Duration::from_secs(60 * 60);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Creates `dir` with its parents, makes the new directory entries durable and removes
/// temporary files left by an earlier crash.
pub(super) async fn create_dir(dir: &Path) -> io::Result<()> {
    let dir = dir.to_path_buf();
    blocking(move || {
        ensure_dir(&dir)?;
        remove_stale_temps(&dir);
        Ok(())
    })
    .await
}

fn ensure_dir(dir: &Path) -> io::Result<()> {
    let created: Vec<PathBuf> = dir
        .ancestors()
        .take_while(|path| !path.as_os_str().is_empty() && !path.exists())
        .map(Path::to_path_buf)
        .collect();
    std::fs::create_dir_all(dir)?;
    for path in created.iter().rev() {
        sync_parent(path)?;
    }
    Ok(())
}

fn temporary_path(path: &Path) -> PathBuf {
    path.with_file_name(format!(
        "{TEMP_PREFIX}{:x}-{:x}-{:x}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Check the layout before crash recovery touches any files. An atomic,
/// no-clobber link lets concurrent first opens see only a complete marker.
pub(super) async fn open_block_dir(dir: PathBuf) -> io::Result<()> {
    blocking(move || {
        ensure_dir(&dir)?;
        let path = dir.join(format::MARKER);
        if !path.try_exists()? {
            let temp = temporary_path(&path);
            let marker = format::initial_marker();
            let result = write_synced(&temp, &marker).and_then(|()| {
                match std::fs::hard_link(&temp, &path) {
                    // Some removable and virtual filesystems don't support links.
                    // create_new still forbids replacement. A partial marker after
                    // an interrupted write will fail validation on the next open.
                    Err(err) if err.kind() != io::ErrorKind::AlreadyExists => {
                        write_synced(&path, &marker)
                    }
                    result => result,
                }
            });
            let _ = std::fs::remove_file(&temp);
            match result {
                Ok(()) => sync_parent(&path)?,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                // An unmarked store already is format 1, so opening it stays as
                // before when the marker cannot be added (for example a shared
                // directory this user cannot write). Only an existing marker
                // can refuse the open.
                Err(err) => {
                    tracing::warn!(
                        "Cannot add {} to {} ({err}); treating it as format 1",
                        format::MARKER,
                        dir.display()
                    );
                    return Ok(());
                }
            }
        }
        if !path.symlink_metadata()?.is_file() {
            return Err(io::Error::other("FORMAT must be a regular file"));
        }
        let mut marker = Vec::new();
        File::open(&path)?
            .take(format::MAX_MARKER_BYTES as u64 + 1)
            .read_to_end(&mut marker)?;
        format::validate(&marker).map_err(io::Error::other)?;
        remove_stale_temps(&dir);
        Ok(())
    })
    .await
}

/// Atomically replaces `path` with `data` and returns once that is durable.
pub(super) async fn replace(path: PathBuf, data: &[u8]) -> io::Result<()> {
    let data = data.to_vec();
    blocking(move || {
        let temp = temporary_path(&path);
        let result = write_synced(&temp, &data).and_then(|()| std::fs::rename(&temp, &path));
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result?;
        sync_parent(&path)
    })
    .await
}

/// Removes `path` durably. A missing file is not an error.
pub(super) async fn remove(path: PathBuf) -> io::Result<()> {
    blocking(move || match std::fs::remove_file(&path) {
        Ok(()) => sync_parent(&path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    })
    .await
}

/// One blocking task per operation: cancelling the caller cannot stop it half way.
async fn blocking<F>(operation: F) -> io::Result<()>
where
    F: FnOnce() -> io::Result<()> + Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(io::Error::other)?
}

fn write_synced(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(data)?;
    file.sync_all()
}

#[cfg(unix)]
fn sync_parent(path: &Path) -> io::Result<()> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    match File::open(parent)?.sync_all() {
        // EINVAL: this file system has no directory sync, so there is nothing more to ask for.
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
            tracing::warn!("{} does not support directory sync", parent.display());
            Ok(())
        }
        result => result,
    }
}

/// Windows has no directory sync. The rename is journaled by NTFS but not flushed here.
#[cfg(not(unix))]
fn sync_parent(_path: &Path) -> io::Result<()> {
    Ok(())
}

fn remove_stale_temps(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let is_temp = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(TEMP_PREFIX));
        if !is_temp {
            continue;
        }
        let age = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok());
        if age.is_some_and(|age| age > STALE_TEMP_AGE) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn replace_overwrites_and_leaves_no_temporary_file() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("a/b");
        create_dir(&dir).await.unwrap();
        replace(dir.join("f"), b"a longer first value")
            .await
            .unwrap();
        replace(dir.join("f"), b"second").await.unwrap();
        assert_eq!(std::fs::read(dir.join("f")).unwrap(), b"second");
        assert_eq!(names(&dir), ["f"]);
        remove(dir.join("f")).await.unwrap();
        remove(dir.join("f")).await.unwrap();
        assert!(names(&dir).is_empty());
    }

    #[tokio::test]
    async fn failed_replace_is_an_error_and_cleans_up() {
        let root = tempfile::tempdir().unwrap();
        // A non-empty directory cannot be replaced by a file.
        std::fs::create_dir_all(root.path().join("f/child")).unwrap();
        assert!(replace(root.path().join("f"), b"x").await.is_err());
        assert_eq!(names(root.path()), ["f"]);
        assert!(replace(root.path().join("missing/f"), b"x").await.is_err());
    }

    #[tokio::test]
    async fn concurrent_replaces_never_mix_contents() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("f");
        let values: Vec<Vec<u8>> = (0u8..16)
            .map(|n| vec![n; 10_000 + usize::from(n)])
            .collect();
        let writes = values.iter().map(|value| replace(path.clone(), value));
        for result in futures_util::future::join_all(writes).await {
            result.unwrap();
        }
        assert!(values.contains(&std::fs::read(&path).unwrap()));
        assert_eq!(names(root.path()), ["f"]);
    }

    #[tokio::test]
    async fn create_dir_removes_only_old_temporary_files() {
        let root = tempfile::tempdir().unwrap();
        let old = SystemTime::now() - 2 * STALE_TEMP_AGE;
        for (name, stale) in [(".tmp-old", true), (".tmp-new", false), ("block", true)] {
            let file = File::create(root.path().join(name)).unwrap();
            if stale {
                file.set_modified(old).unwrap();
            }
        }
        create_dir(root.path()).await.unwrap();
        assert_eq!(names(root.path()), [".tmp-new", "block"]);
    }
}
