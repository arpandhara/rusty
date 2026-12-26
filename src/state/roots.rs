//! Enumerate references kept alive by the VCS, including recovery metadata.
//! Backups of dirty files are raw bytes, not references to stored blobs.
use anyhow::{Context, Result, ensure};
use std::fs;

use super::{Repository, index::parse_index_bytes, operation, refs, transaction};
use crate::objects::ObjectType;
use crate::path_check::{safe_join, validate_object_hash};

pub type Root = (String, String, ObjectType);

#[derive(Default)]
pub struct Roots {
    pub entries: Vec<Root>,
    pub errors: Vec<String>,
}

impl Roots {
    fn add(&mut self, source: &str, hash: &str, kind: ObjectType) -> Result<()> {
        validate_object_hash(hash)?;
        self.entries.push((hash.into(), source.into(), kind));
        Ok(())
    }

    fn commit(&mut self, source: &str, hash: &str) -> Result<()> {
        self.add(source, hash, ObjectType::Commit)
    }

    fn metadata(&mut self, name: &str, data: &[u8]) -> Result<()> {
        match name {
            "index" => {
                let index = parse_index_bytes(data)?;
                index.validate()?;
                for (path, entry) in index.entries {
                    self.add(&format!("index:{path}"), &entry.blob_hash, ObjectType::Blob)?;
                }
            }
            "MERGE_STATE" => {
                let state: crate::merge::MergeState = serde_json::from_slice(data)?;
                for conflict in state.conflicts {
                    crate::path_check::validate_worktree_path(&conflict.path)?;
                }
                self.commit(name, &state.merge_head)?;
            }
            "REBASE_STATE" => {
                let state: crate::rebase::RebaseState = serde_json::from_slice(data)?;
                refs::validate_branch_ref(&state.orig_branch_ref)?;
                for conflict in state.conflicts {
                    crate::path_check::validate_worktree_path(&conflict.path)?;
                }
                for hash in [&state.orig_head, &state.onto, &state.current_head]
                    .into_iter()
                    .chain(&state.current_commit)
                    .chain(&state.remaining)
                {
                    self.commit(name, hash)?;
                }
            }
            "stashes.json" => {
                for entry in crate::stash::parse_store(data)?.stashes {
                    if let Some(base) = entry.base_commit {
                        self.commit(name, &base)?;
                    }
                    for hash in entry
                        .index_files
                        .values()
                        .chain(entry.worktree_files.values())
                    {
                        self.add(name, hash, ObjectType::Blob)?;
                    }
                }
            }
            "refs/recover/last-reset" => {
                let record: refs::ResetRecoveryRecord = serde_json::from_slice(data)?;
                operation::validate_operation_id(&record.operation_id)?;
                ensure!(
                    record.schema_version == refs::RESET_RECOVERY_SCHEMA_VERSION,
                    "Invalid recovery record version"
                );
                if let Some(branch) = &record.ref_name {
                    refs::validate_branch_ref(branch)?;
                }
                if let Some(hash) = record.from_commit {
                    self.commit(name, &hash)?;
                }
                self.commit(name, &record.to_commit)?;
            }
            "ledger/operations.jsonl" => {
                for line in std::str::from_utf8(data)?.lines().filter(|l| !l.is_empty()) {
                    let record: operation::LedgerRecord = serde_json::from_str(line)?;
                    operation::validate_operation_id(&record.operation_id)?;
                    ensure!(
                        record.schema_version == operation::LEDGER_SCHEMA_VERSION,
                        "Invalid ledger version"
                    );
                    if let Some(branch) = &record.branch_ref {
                        refs::validate_branch_ref(branch)?;
                    }
                    if let Some(from) = record.from_commit {
                        self.commit(name, &from)?;
                    }
                    if record.to_commit != "<unborn>" {
                        self.commit(name, &record.to_commit)?;
                    }
                }
            }
            _ => {
                let text = std::str::from_utf8(data)?.trim();
                if name == "HEAD"
                    && let Some(branch) = text.strip_prefix("ref: ")
                {
                    // All branches are separately enumerated, including nested refs.
                    refs::validate_branch_ref(branch.trim())?;
                } else {
                    if name.starts_with("refs/heads/") {
                        refs::validate_branch_ref(name)?;
                    }
                    self.commit(name, text)?;
                }
            }
        }
        Ok(())
    }

    fn read(&mut self, repo: &Repository, name: &str) {
        let result = (|| {
            let path = safe_join(&repo.rusty_dir, name)?;
            if path.try_exists()? {
                ensure!(path.is_file(), "Expected regular file");
                self.metadata(name, &fs::read(path)?)?;
            }
            Ok::<_, anyhow::Error>(())
        })();
        if let Err(e) = result {
            self.errors.push(format!("{name}: {e:#}"));
        }
    }

    fn reset(&mut self, repo: &Repository) -> Result<()> {
        let Some(journal) = operation::load_active_journal(repo)? else {
            return Ok(());
        };
        let dir = operation::operation_dir(repo, &journal.operation_id)?;
        ensure!(dir.is_dir(), "Missing operation directory");
        let plan = &journal.plan;
        ensure!(
            plan.operation_id == journal.operation_id,
            "Inconsistent operation IDs"
        );
        if let Some(hash) = &journal.original_ref.head_commit {
            self.commit("reset original", hash)?;
        }
        if let Some(update) = &plan.ref_update {
            ensure!(
                update.to_commit == plan.target_commit
                    && update.from_commit == journal.original_ref.head_commit
                    && update.target_ref == journal.original_ref.symbolic_ref,
                "Inconsistent reset ref update"
            );
        }
        if plan.target_commit != "<unborn>" {
            self.commit("reset target", &plan.target_commit)?;
        }
        for change in &plan.worktree_changes {
            if let Some(hash) = &change.new_blob {
                self.add("reset target", hash, ObjectType::Blob)?;
            }
        }
        if let Some(update) = &plan.index_update {
            for (_, hash) in &update.entries_to_add_or_update {
                self.add("reset index", hash, ObjectType::Blob)?;
            }
        }
        for (present, file, location, name, checksum) in [
            (
                journal.index.existed,
                "backups/index",
                journal.index.backup_path,
                "index",
                journal.index.checksum,
            ),
            (
                journal.recovery.existed,
                "backups/last-reset",
                journal.recovery.backup_path,
                "refs/recover/last-reset",
                journal.recovery.checksum,
            ),
        ] {
            ensure!(
                location.as_deref() == present.then_some(file) && checksum.is_some() == present,
                "Invalid backup metadata for {file}"
            );
            if present {
                let bytes = fs::read(safe_join(&dir, file)?)?;
                ensure!(
                    Some(crate::objects::hash_bytes(&bytes)) == checksum,
                    "Corrupt {file}"
                );
                self.metadata(name, &bytes)?;
            }
        }
        Ok(())
    }
}

pub fn discover(repo: &Repository) -> Roots {
    let mut roots = Roots::default();
    for name in [
        "HEAD",
        "index",
        "MERGE_HEAD",
        "MERGE_STATE",
        "REBASE_STATE",
        "stashes.json",
        "refs/recover/last-reset",
        "ledger/operations.jsonl",
    ] {
        roots.read(repo, name);
    }
    for prefix in ["refs/heads", "refs/remotes", "refs/tags"] {
        let result = (|| -> Result<()> {
            let dir = safe_join(&repo.rusty_dir, prefix)?;
            if !dir.try_exists()? {
                return Ok(());
            }
            ensure!(dir.is_dir(), "Not a directory");
            for item in walkdir::WalkDir::new(dir).min_depth(1) {
                let entry = item?;
                if entry.file_type().is_dir() {
                    continue;
                }
                let name = entry
                    .path()
                    .strip_prefix(&repo.rusty_dir)?
                    .to_str()
                    .context("Invalid ref name")?;
                roots.read(repo, &name.replace(std::path::MAIN_SEPARATOR, "/"));
            }
            Ok(())
        })();
        if let Err(e) = result {
            roots.errors.push(format!("{prefix}: {e:#}"));
        }
    }
    if let Err(e) = roots.reset(repo) {
        roots.errors.push(format!("reset journal: {e:#}"));
    }
    if let Err(e) = transaction::visit_backups(repo, |name, data| roots.metadata(name, data)) {
        roots.errors.push(format!("transaction backups: {e:#}"));
    }
    roots
}
