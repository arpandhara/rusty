//! Advisory single-writer lock for one engine store.
//!
//! `redb` serializes individual write transactions, but two `Engine` instances
//! can still hold stale in-memory snapshots and overwrite each other's work.
//! An advisory file lock closes that gap without introducing a daemon. The
//! operating system releases the lock when the process exits, so a crashed
//! hook cannot leave a permanent lock behind.

use std::fs::{File, OpenOptions};
use std::path::Path;

use super::error::EngineError;

/// Lock file name inside the store directory.
pub const LOCK_FILE_NAME: &str = ".lock";

/// An exclusive advisory lock held for the lifetime of an [`super::Engine`].
pub(crate) struct StoreLock {
    // Closing the file releases the advisory lock.
    _file: Option<File>,
}

impl StoreLock {
    /// Acquire an exclusive writer lock for `store_dir`, creating the directory if needed.
    pub(crate) fn acquire(store_dir: &Path) -> Result<Self, EngineError> {
        Self::acquire_mode(store_dir, false, false)
    }

    /// Acquire a shared reader lock for `store_dir` (blocking until writers finish).
    pub(crate) fn acquire_shared(store_dir: &Path) -> Result<Self, EngineError> {
        Self::acquire_mode(store_dir, true, false)
    }

    /// Try to acquire a shared reader lock for `store_dir` without blocking.
    pub(crate) fn try_acquire_shared(store_dir: &Path) -> Result<Self, EngineError> {
        Self::acquire_mode(store_dir, true, true)
    }

    fn acquire_mode(
        store_dir: &Path,
        shared: bool,
        nonblocking: bool,
    ) -> Result<Self, EngineError> {
        if !shared {
            std::fs::create_dir_all(store_dir).map_err(|source| EngineError::InspectFile {
                path: store_dir.display().to_string(),
                source,
            })?;
        }

        let path = store_dir.join(LOCK_FILE_NAME);
        // Legacy stores created directly via GraphStore may not have a
        // sidecar. The read-only backend still locks the database itself.
        if shared && !path.try_exists()? {
            return Ok(Self { _file: None });
        }
        let file = OpenOptions::new()
            .read(true)
            .write(!shared)
            .create(!shared)
            .truncate(false)
            .open(&path)
            .map_err(|source| EngineError::InspectFile {
                path: path.display().to_string(),
                source,
            })?;

        if shared {
            let result = if nonblocking {
                fs2::FileExt::try_lock_shared(&file)
            } else {
                fs2::FileExt::lock_shared(&file)
            };
            result.map_err(|_| EngineError::StoreBusy {
                path: path.display().to_string(),
            })?;
        } else {
            fs2::FileExt::try_lock_exclusive(&file).map_err(|_| EngineError::StoreBusy {
                path: path.display().to_string(),
            })?;
        }

        Ok(Self { _file: Some(file) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    use tempfile::tempdir;

    fn is_busy<T>(result: Result<T, EngineError>) -> bool {
        matches!(result, Err(EngineError::StoreBusy { .. }))
    }

    #[test]
    fn shared_readers_coexist_and_exclude_writers() {
        let directory = tempdir().unwrap();
        drop(StoreLock::acquire(directory.path()).unwrap());
        let first = StoreLock::acquire_shared(directory.path()).unwrap();
        let second = StoreLock::acquire_shared(directory.path()).unwrap();
        assert!(is_busy(StoreLock::acquire(directory.path())));

        drop(first);
        drop(second);

        let writer = StoreLock::acquire(directory.path()).unwrap();
        assert!(is_busy(StoreLock::try_acquire_shared(directory.path())));
        drop(writer);

        let reader = StoreLock::try_acquire_shared(directory.path()).unwrap();
        drop(reader);
    }

    #[test]
    fn blocking_shared_reader_waits_for_writer_release() {
        let directory = tempdir().unwrap();
        let writer = StoreLock::acquire(directory.path()).unwrap();
        let path = directory.path().to_path_buf();
        let (tx, rx) = mpsc::channel();

        let handle = std::thread::spawn(move || {
            let lock = StoreLock::acquire_shared(&path).unwrap();
            tx.send(()).unwrap();
            drop(lock);
        });

        assert!(
            rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "shared reader must wait while the exclusive writer holds the lock"
        );
        drop(writer);
        rx.recv_timeout(Duration::from_secs(5))
            .expect("shared reader must proceed after writer release");
        handle.join().unwrap();
    }
}
