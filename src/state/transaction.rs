//! Undo journal for multi-file VCS mutations. The caller holds RepoLock from
//! planning through commit. Immutable objects are published before the journal;
//! only mutable paths need before-images. Unlinking active.json commits a step.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::Repository;
use super::index::{fsync_dir_best_effort, serialize_index, write_bytes_atomic};
use super::refs::validate_branch_ref;
use super::worktree::{self, PathState};
use crate::index::Index;
use crate::objects::hash_bytes;
use crate::path_check::{safe_join, validate_object_hash};

pub const ACTIVE: &str = "transactions/active.json";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum Target {
    File(String),
    Metadata(String),
}

impl Target {
    fn path(&self, repo: &Repository) -> Result<PathBuf> {
        match self {
            Self::File(path) => safe_join(&repo.root, path),
            Self::Metadata(name) => {
                match name.as_str() {
                    "HEAD" | "index" | "MERGE_HEAD" | "MERGE_STATE" | "REBASE_STATE"
                    | "stashes.json" => {}
                    _ if name.starts_with("refs/remotes/origin/") => {
                        crate::path_check::validate_ref_path(name)?
                    }
                    _ => validate_branch_ref(name)?,
                }
                safe_join(&repo.rusty_dir, name)
            }
        }
    }
}

enum Content {
    Blob(String),
    Bytes(Vec<u8>),
    Absent,
}

impl Content {
    fn digest(&self) -> Option<String> {
        match self {
            Self::Blob(hash) => Some(hash.clone()),
            Self::Bytes(bytes) => Some(hash_bytes(bytes)),
            Self::Absent => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Change {
    target: Target,
    before: Option<String>,
    after: Option<String>,
    mode: Option<u32>,
}

#[derive(Serialize, Deserialize)]
struct Journal {
    version: u32,
    command: String,
    id: String,
    changes: Vec<Change>,
}

pub struct Transaction<'a> {
    path: &'a Path,
    command: &'static str,
    changes: BTreeMap<Target, Content>,
}

impl<'a> Transaction<'a> {
    pub fn new(path: &'a Path, command: &'static str) -> Self {
        Self {
            path,
            command,
            changes: BTreeMap::new(),
        }
    }

    pub fn metadata(&mut self, name: &str, bytes: impl AsRef<[u8]>) {
        self.changes.insert(
            Target::Metadata(name.into()),
            Content::Bytes(bytes.as_ref().to_vec()),
        );
    }

    pub fn json(&mut self, name: &str, value: &impl Serialize) -> Result<()> {
        self.metadata(name, serde_json::to_vec_pretty(value)?);
        Ok(())
    }

    pub fn remove(&mut self, name: &str) {
        self.changes
            .insert(Target::Metadata(name.into()), Content::Absent);
    }

    pub fn file(&mut self, path: &str, blob: Option<&String>) {
        self.changes.insert(
            Target::File(path.into()),
            blob.cloned().map_or(Content::Absent, Content::Blob),
        );
    }

    pub fn bytes(&mut self, path: &str, bytes: Vec<u8>) {
        self.changes
            .insert(Target::File(path.into()), Content::Bytes(bytes));
    }

    pub fn index(&mut self, index: &Index) -> Result<()> {
        index.validate()?;
        self.metadata("index", serialize_index(index)?);
        Ok(())
    }

    /// Replace a tracked snapshot. Conflict markers may override individual
    /// worktree writes afterwards without changing their staged versions.
    pub fn tree(&mut self, files: &BTreeMap<String, String>) -> Result<Index> {
        let mut next = Index::new();
        for path in Index::load(self.path)?.entries.keys() {
            if !files.contains_key(path) {
                self.file(path, None);
            }
        }
        for (path, hash) in files {
            self.file(path, Some(hash));
            next.add(path.clone(), hash.clone());
        }
        self.index(&next)?;
        Ok(next)
    }

    fn prepare(&self, repo: &Repository) -> Result<Journal> {
        let active = safe_join(&repo.rusty_dir, ACTIVE)?;
        ensure!(
            !active.try_exists()?,
            "Recovery required before starting {}",
            self.command
        );
        let parent = active.parent().context("Invalid journal path")?;
        fs::create_dir_all(parent)?;
        fsync_dir_best_effort(&repo.rusty_dir);
        let backup = tempfile::Builder::new()
            .prefix("undo-")
            .tempdir_in(parent)?;
        let mut journal = Journal {
            version: 1,
            command: self.command.into(),
            id: backup
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            changes: Vec::new(),
        };
        for (target, content) in &self.changes {
            let path = target.path(repo)?;
            if let Content::Blob(hash) = content {
                crate::objects::verify(&repo.rusty_dir, "blobs", hash)?;
            }
            let (before, mode) = match current(&path)? {
                Some(bytes) => {
                    let hash = hash_bytes(&bytes);
                    if content.digest().as_ref() == Some(&hash) {
                        continue;
                    }
                    let mode = if let Target::File(name) = target {
                        match worktree::inspect_path(&repo.root, name)? {
                            PathState::File {
                                mode,
                                hash: observed,
                            } if observed == hash => mode,
                            _ => bail!("File changed during planning: {name}"),
                        }
                    } else {
                        None
                    };
                    write_bytes_atomic(&backup.path().join(&hash), &bytes)?;
                    (Some(hash), mode)
                }
                None if matches!(content, Content::Absent) => continue,
                None => (None, None),
            };
            journal.changes.push(Change {
                target: target.clone(),
                before,
                after: content.digest(),
                mode,
            });
        }
        // Remove tracked files before creating descendants; publish metadata last.
        journal
            .changes
            .sort_by_key(|c| (matches!(c.target, Target::Metadata(_)), c.after.is_some()));
        if !journal.changes.is_empty() {
            let data = serde_json::to_vec(&journal)?;
            // Before publishing, disarm TempDir's recursive cleanup. A crash here
            // can only leave an orphan backup, never a journal without its data.
            let _ = backup.keep();
            fsync_dir_best_effort(parent);
            write_bytes_atomic(&active, &data)?;
        }
        Ok(journal)
    }

    fn apply(&self, repo: &Repository, journal: &Journal) -> Result<()> {
        for change in &journal.changes {
            let path = change.target.path(repo)?;
            ensure!(
                current(&path)?.as_deref().map(hash_bytes) == change.before,
                "Destination changed during {}: {}",
                self.command,
                path.display()
            );
            let bytes = match &self.changes[&change.target] {
                Content::Blob(hash) => Some(worktree::read_blob(&repo.rusty_dir, hash)?),
                Content::Bytes(bytes) => Some(bytes.clone()),
                Content::Absent => None,
            };
            ensure!(
                bytes.as_deref().map(hash_bytes) == change.after,
                "Content changed during {}",
                self.command
            );
            replace(repo, change, bytes.as_deref())?;
        }
        Ok(())
    }

    pub fn commit(self) -> Result<()> {
        let repo = Repository::from_path(self.path)?;
        let journal = self.prepare(&repo)?;
        if journal.changes.is_empty() {
            return Ok(());
        }
        if let Err(error) = self.apply(&repo, &journal) {
            if let Err(undo) = journal.rollback(&repo) {
                bail!("{error:#}; recovery stopped: {undo:#}. Run `rusty recover operation`");
            }
            return Err(error.context("Operation rolled back"));
        }
        journal.finish(&repo)
    }
}

fn current(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Ok(Some(fs::read(path)?)),
        Ok(_) => bail!("Expected regular file: {}", path.display()),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

fn replace(repo: &Repository, change: &Change, bytes: Option<&[u8]>) -> Result<()> {
    let path = change.target.path(repo)?;
    match (&change.target, bytes) {
        (Target::File(name), Some(data)) => {
            worktree::write_bytes_to_worktree(&repo.root, name, data, "transaction", change.mode)
        }
        (Target::Metadata(_), Some(data)) => write_bytes_atomic(&path, data),
        (_, None) => {
            fs::remove_file(&path)?;
            if let Some(parent) = path.parent() {
                fsync_dir_best_effort(parent);
            }
            if let Target::File(name) = &change.target {
                worktree::prune_empty_parents(&repo.root, name);
            }
            Ok(())
        }
    }
}

impl Journal {
    fn load(repo: &Repository) -> Result<Option<Self>> {
        let path = safe_join(&repo.rusty_dir, ACTIVE)?;
        let Some(data) = current(&path)? else {
            return Ok(None);
        };
        let journal: Self = serde_json::from_slice(&data).context("Invalid transaction journal")?;
        ensure!(
            journal.version == 1 && !journal.changes.is_empty(),
            "Invalid journal version or empty changes"
        );
        ensure!(
            journal.id.starts_with("undo-") && journal.id.len() > 5,
            "Invalid backup directory"
        );
        crate::path_check::validate_component(&journal.id)?;
        ensure!(
            safe_join(&repo.rusty_dir, &format!("transactions/{}", journal.id))?.is_dir(),
            "Missing transaction backup directory"
        );
        let mut seen = BTreeSet::new();
        for change in &journal.changes {
            change.target.path(repo)?;
            ensure!(
                seen.insert(&change.target) && change.before != change.after,
                "Duplicate or invalid journal entry"
            );
            ensure!(change.mode.is_none_or(|m| m <= 0o7777), "Invalid file mode");
            for hash in change.before.iter().chain(&change.after) {
                validate_object_hash(hash)?;
            }
        }
        Ok(Some(journal))
    }

    fn original(&self, repo: &Repository, change: &Change) -> Result<Option<Vec<u8>>> {
        let Some(hash) = &change.before else {
            return Ok(None);
        };
        let path = safe_join(&repo.rusty_dir, &format!("transactions/{}/{hash}", self.id))?;
        let data = current(&path)?.context("Missing transaction backup")?;
        ensure!(
            hash_bytes(&data) == *hash,
            "Corrupt transaction backup {}",
            path.display()
        );
        Ok(Some(data))
    }

    fn rollback(&self, repo: &Repository) -> Result<()> {
        // Check every backup and destination before the first destructive write.
        let mut restore = Vec::new();
        for change in &self.changes {
            self.original(repo, change)?;
            let path = change.target.path(repo)?;
            if let Target::File(name) = &change.target
                && path.is_dir()
                && change.after.is_none()
            {
                let prefix = format!("{name}/");
                let children: BTreeSet<_> = self
                    .changes
                    .iter()
                    .filter_map(|c| match &c.target {
                        Target::File(p) if p.starts_with(&prefix) && c.before.is_none() => {
                            Some(p.as_str())
                        }
                        _ => None,
                    })
                    .collect();
                ensure!(
                    !children.is_empty()
                        && worktree::list_files_under(&repo.root, name)?
                            .iter()
                            .all(|p| children.contains(p.as_str())),
                    "Unexpected directory contents at {name}"
                );
                restore.push(change);
                continue;
            }
            let hash = current(&path)?.as_deref().map(hash_bytes);
            if hash == change.before {
                continue;
            }
            ensure!(
                hash == change.after,
                "Intervening edit at {}; leaving journal and files intact",
                path.display()
            );
            restore.push(change);
        }
        for change in restore.into_iter().rev() {
            replace(repo, change, self.original(repo, change)?.as_deref())?;
        }
        self.finish(repo)
    }

    fn finish(&self, repo: &Repository) -> Result<()> {
        let active = safe_join(&repo.rusty_dir, ACTIVE)?;
        fs::remove_file(&active)
            .context("Could not commit transaction; run `rusty recover operation`")?;
        fsync_dir_best_effort(active.parent().unwrap());
        // Only discard known backups. Never recursively delete a journal-supplied path.
        if let Ok(dir) = safe_join(&repo.rusty_dir, &format!("transactions/{}", self.id)) {
            for hash in self.changes.iter().filter_map(|c| c.before.as_ref()) {
                let _ = fs::remove_file(dir.join(hash));
            }
            let _ = fs::remove_dir(dir);
        }
        Ok(())
    }
}

pub fn recover(repo: &Repository) -> Result<()> {
    let _lock = repo.lock_for_recovery()?;
    ensure!(
        !safe_join(&repo.rusty_dir, "operations/active.json")?.try_exists()?,
        "An interrupted reset requires reset recovery first"
    );
    let journal = Journal::load(repo)?.context("No interrupted operation")?;
    journal.rollback(repo)?;
    println!("Rolled back interrupted {}.", journal.command);
    Ok(())
}

/// Recovery depends on the objects referenced by the previous metadata too.
pub fn visit_backups(
    repo: &Repository,
    mut visit: impl FnMut(&str, &[u8]) -> Result<()>,
) -> Result<()> {
    if let Some(journal) = Journal::load(repo)? {
        for change in &journal.changes {
            if let Some(data) = journal.original(repo, change)?
                && let Target::Metadata(name) = &change.target
            {
                visit(name, &data)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, Repository) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".rusty");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(dir.path().join("old"), b"before").unwrap();
        (dir, Repository::from_path(&path).unwrap())
    }

    #[test]
    fn recover_every_prefix_including_all_writes_before_commit() {
        for count in 0..=5 {
            let (_dir, repo) = fixture();
            let path = &repo.rusty_dir;
            let lock = repo.lock().unwrap();
            let mut tx = Transaction::new(path, "checkout");
            tx.file("old", None);
            tx.bytes("old/child", b"new".to_vec());
            tx.index(&Index::new()).unwrap();
            tx.metadata("HEAD", "ref: refs/heads/topic\n");
            tx.metadata("refs/heads/topic", "a".repeat(64));
            let mut journal = tx.prepare(&repo).unwrap();
            // Simulate process death: leave the complete durable journal in
            // place but apply only the first `count` destination writes.
            journal.changes.truncate(count);
            tx.apply(&repo, &journal).unwrap();
            drop(lock);
            assert!(repo.lock().is_err());
            recover(&repo).unwrap();
            assert_eq!(fs::read(repo.root.join("old")).unwrap(), b"before");
            assert_eq!(
                fs::read(path.join("HEAD")).unwrap(),
                b"ref: refs/heads/main\n"
            );
            for file in ["index", "refs/heads/topic", ACTIVE] {
                assert!(!path.join(file).exists());
            }
            assert!(repo.lock().is_ok());
        }
    }

    #[test]
    fn refuse_intervening_edits_and_damaged_backups_before_undo() {
        let (_dir, repo) = fixture();
        let path = &repo.rusty_dir;
        let lock = repo.lock().unwrap();
        let mut tx = Transaction::new(path, "rebase start");
        tx.bytes("old", b"after".to_vec());
        tx.metadata("HEAD", "a".repeat(64));
        tx.metadata("REBASE_STATE", "state");
        let journal = tx.prepare(&repo).unwrap();
        tx.apply(&repo, &journal).unwrap();
        drop(lock);
        fs::write(repo.root.join("old"), b"later edit").unwrap();
        assert!(recover(&repo).is_err());
        assert_eq!(fs::read(repo.root.join("old")).unwrap(), b"later edit");
        fs::write(repo.root.join("old"), b"after").unwrap();
        let backup = path
            .join("transactions")
            .join(&journal.id)
            .join(hash_bytes(b"before"));
        fs::write(&backup, b"damaged").unwrap();
        assert!(recover(&repo).is_err());
        assert_eq!(
            fs::read_to_string(path.join("HEAD")).unwrap(),
            "a".repeat(64)
        );
        assert!(path.join("REBASE_STATE").exists() && path.join(ACTIVE).exists());
        fs::write(backup, b"before").unwrap();
        recover(&repo).unwrap();
        assert_eq!(fs::read(repo.root.join("old")).unwrap(), b"before");
        assert!(!path.join("REBASE_STATE").exists());
    }

    #[test]
    fn interrupted_pop_keeps_stash_only_objects_reachable() {
        let (_dir, repo) = fixture();
        let path = &repo.rusty_dir;
        let hash = crate::objects::publish(path, "blobs", b"stashed").unwrap();
        let stash = serde_json::json!({"schema_version":1,"stashes":[{"message":"saved","worktree_files":{"old":hash}}]});
        fs::write(path.join("stashes.json"), stash.to_string()).unwrap();
        let mut tx = Transaction::new(path, "stash pop");
        tx.file("old", Some(&hash));
        tx.json(
            "stashes.json",
            &serde_json::json!({"schema_version":1,"stashes":[]}),
        )
        .unwrap();
        let journal = tx.prepare(&repo).unwrap();
        tx.apply(&repo, &journal).unwrap();
        let roots = crate::state::roots::discover(&repo);
        assert!(roots.errors.is_empty(), "{:?}", roots.errors);
        assert!(roots.entries.contains(&(
            hash,
            "stashes.json".into(),
            crate::objects::ObjectType::Blob
        )));
        recover(&repo).unwrap();
        assert_eq!(
            fs::read_to_string(path.join("stashes.json")).unwrap(),
            stash.to_string()
        );
    }
}
