//! Only a verified sibling is renamed over the active store. The engine lock
//! spans construction, retention of the old inode, and the publication rename.
use std::fs;
use std::path::{Path, PathBuf};

use super::{Engine, EngineConfig, EngineError, GraphStore, lock::StoreLock};

pub(super) fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

pub(super) fn publish(stage: &Path, live: &Path, verified_old: bool) -> Result<(), EngineError> {
    let dir = live.parent().ok_or_else(|| EngineError::InvalidConfig {
        reason: "missing graph store directory".into(),
    })?;
    fs::File::open(stage)?.sync_all()?;
    if live.try_exists()? {
        if !fs::symlink_metadata(live)?.is_file() {
            return Err(EngineError::InvalidPath {
                path: live.display().to_string(),
                reason: "expected a regular database file".into(),
            });
        }
        // Linking first avoids a window in which the active name is missing.
        // Never overwrite a good previous generation with an unreadable one.
        if verified_old {
            let link = stage.with_extension("old");
            fs::hard_link(live, &link)?;
            fs::rename(link, live.with_extension("redb.previous"))?;
        } else {
            fs::hard_link(live, super::rotated_backup_path(live))?;
        }
        sync_dir(dir)?;
    }
    fs::rename(stage, live)?;
    Ok(())
}

impl Engine {
    /// Build an independent generation even if the active database cannot open.
    /// The caller checks the intended snapshot before returning success.
    pub fn rebuild_with(
        root: &Path,
        config: EngineConfig,
        build: impl FnOnce(&mut Engine) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let dir = config.resolve_store_dir(root);
        let _lock = StoreLock::acquire(&dir)?;
        let live = config.resolve_graph_path(root);
        let stage = tempfile::tempdir_in(&dir)?;
        let mut staged = Engine::open_with_config(
            root,
            EngineConfig {
                store_dir: stage.path().canonicalize()?,
                ..config
            },
        )?;
        build(&mut staged)?;
        let path = staged.store_path();
        drop(staged);
        GraphStore::open_existing(&path)?.verify()?;
        // Preserve the original byte-for-byte without opening it for repair.
        let valid = GraphStore::open_existing(&live)
            .and_then(|s| s.verify())
            .is_ok();
        publish(&path, &live, valid)?;
        sync_dir(&dir)?;
        Ok(())
    }

    /// Save a verified, independent backup; never truncate a previous backup.
    pub fn backup(root: &Path, config: EngineConfig) -> anyhow::Result<PathBuf> {
        let dir = config.resolve_store_dir(root);
        let _lock = StoreLock::acquire(&dir)?;
        let live = config.resolve_graph_path(root);
        let stage = tempfile::tempdir_in(&dir)?;
        let path = stage.path().join("backup");
        fs::copy(&live, &path)?;
        GraphStore::open_existing(&path)?.verify()?;
        fs::File::open(&path)?.sync_all()?;
        let backup = live.with_extension("redb.backup");
        fs::rename(path, &backup)?;
        sync_dir(&dir)?;
        Ok(backup)
    }

    /// Restore the explicit backup, or the retained generation when no
    /// explicit backup exists. Leave the source available for another retry.
    pub fn recover(root: &Path, config: EngineConfig) -> anyhow::Result<PathBuf> {
        let dir = config.resolve_store_dir(root);
        let _lock = StoreLock::acquire(&dir)?;
        let live = config.resolve_graph_path(root);
        let mut backup = live.with_extension("redb.backup");
        if !backup.try_exists()? {
            backup = live.with_extension("redb.previous");
        }
        let stage = tempfile::tempdir_in(&dir)?;
        let path = stage.path().join("recovered");
        fs::copy(&backup, &path)?;
        GraphStore::open_existing(&path)?.verify()?;
        publish(&path, &live, false)?;
        sync_dir(&dir)?;
        Ok(backup)
    }
}
