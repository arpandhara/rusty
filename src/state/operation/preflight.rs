//! Validate the entire recovery contract under the repository lock, before
//! rollback or roll-forward modifies any destination.
use super::*;
use crate::objects::{hash_bytes, hash_file};
use crate::path_check::validate_object_hash;
use crate::state::index::serialize_index;
use crate::state::refs::validate_branch_ref;
use std::collections::BTreeMap;

fn backup(
    dir: &Path,
    expected: &str,
    existed: bool,
    location: Option<&str>,
    checksum: Option<&str>,
) -> Result<()> {
    if location != existed.then_some(expected) || checksum.is_some() != existed {
        bail!("Invalid recovery backup metadata for {expected}");
    }
    if existed {
        let path = safe_join(dir, expected)?;
        if !path.is_file() {
            bail!("Missing regular backup file: {}", path.display());
        }
        verify_checksum(&fs::read(path)?, checksum, expected)?;
    }
    Ok(())
}

fn check_index(repo: &Repository, dir: &Path, journal: &OperationJournal) -> Result<()> {
    let original = &journal.index;
    backup(
        dir,
        "backups/index",
        original.existed,
        original.backup_path.as_deref(),
        original.checksum.as_deref(),
    )?;
    let Some(update) = &journal.plan.index_update else {
        if original.existed {
            bail!("Unexpected index backup");
        }
        return Ok(());
    };
    let mut paths = BTreeSet::new();
    for (path, hash) in &update.entries_to_add_or_update {
        safe_join(&repo.root, path)?;
        validate_object_hash(hash)?;
        if !paths.insert(path) {
            bail!("Duplicate index update for {path}");
        }
    }
    for path in &update.entries_to_remove {
        crate::path_check::validate_worktree_path(path)?;
        if !paths.insert(path) {
            bail!("Conflicting index update for {path}");
        }
    }
    safe_join(&repo.rusty_dir, "index")?;
    let planned = serialize_index(&build_planned_index(dir, journal)?)?;
    let current = read_index_bytes(&repo.rusty_dir)?;
    if checksum_bytes(current.as_deref()) != original.checksum
        && current.as_deref() != Some(&planned)
    {
        bail!("Index changed since reset; refusing recovery");
    }
    Ok(())
}

fn check_ref(
    repo: &Repository,
    dir: &Path,
    journal: &OperationJournal,
    forward: bool,
) -> Result<()> {
    let pointer = &journal.recovery;
    backup(
        dir,
        "backups/last-reset",
        pointer.existed,
        pointer.backup_path.as_deref(),
        pointer.checksum.as_deref(),
    )?;
    let Some(update) = &journal.plan.ref_update else {
        if pointer.existed {
            bail!("Unexpected recovery pointer backup");
        }
        return Ok(());
    };
    if let Some(name) = &update.target_ref {
        validate_branch_ref(name)?;
        safe_join(&repo.rusty_dir, name)?;
    }
    safe_join(&repo.rusty_dir, "HEAD")?;
    if update.target_ref != journal.original_ref.symbolic_ref
        || update.from_commit != journal.original_ref.head_commit
        || update.to_commit != journal.plan.target_commit
        || repo.current_symbolic_ref()? != update.target_ref
    {
        bail!("Ref state does not match reset journal");
    }
    validate_object_hash(&update.to_commit)?;
    if let Some(hash) = &update.from_commit {
        validate_object_hash(hash)?;
    }
    let current = repo.head_commit()?;
    if current != update.from_commit && current.as_ref() != Some(&update.to_commit) {
        bail!("Ref changed since reset; refusing recovery");
    }
    if forward {
        ensure_commit_object(repo, &update.to_commit)?;
    } else if let Some(hash) = &update.from_commit {
        ensure_commit_object(repo, hash)?;
    }
    let path = safe_join(&repo.rusty_dir, "refs/recover/last-reset")?;
    let current = if path.try_exists()? {
        Some(fs::read(path)?)
    } else {
        None
    };
    let record = recovery_record_from_journal(journal).context("Missing recovery record")?;
    if checksum_bytes(current.as_deref()) != pointer.checksum
        && current.as_deref() != Some(&serde_json::to_vec_pretty(&record)?)
    {
        bail!("Recovery pointer changed since reset; refusing recovery");
    }
    Ok(())
}

pub(super) fn validate(
    repo: &Repository,
    dir: &Path,
    journal: &OperationJournal,
    forward: bool,
) -> Result<()> {
    let plan = &journal.plan;
    let dest = plan.destinations;
    if !dir.is_dir()
        || journal.schema_version != JOURNAL_SCHEMA_VERSION
        || plan.operation_id != journal.operation_id
        || !plan.is_executable()
        || !(dest.worktree || dest.index || dest.move_ref)
        || dest.index != plan.index_update.is_some()
        || dest.move_ref != plan.ref_update.is_some()
        || (!dest.worktree && !plan.worktree_changes.is_empty())
        || (journal.phase == OperationPhase::WorktreeApplied && !dest.worktree)
        || (journal.phase == OperationPhase::IndexApplied && !dest.index)
        || plan.worktree_changes.len() != journal.backups.len()
    {
        bail!("Inconsistent reset journal; refusing recovery");
    }
    if plan.target_commit != "<unborn>" {
        validate_object_hash(&plan.target_commit)?;
    }
    check_index(repo, dir, journal)?;
    check_ref(repo, dir, journal, forward)?;
    if forward && let Some(update) = &plan.index_update {
        for (_, hash) in &update.entries_to_add_or_update {
            crate::objects::verify(&repo.rusty_dir, "blobs", hash)?;
        }
    }

    let mut changes = BTreeMap::new();
    for change in &plan.worktree_changes {
        if changes.insert(change.path.as_str(), change).is_some() {
            bail!("Duplicate reset path: {}", change.path);
        }
        safe_join(&repo.root, &change.path)?;
        if let Some(hash) = &change.new_blob {
            validate_object_hash(hash)?;
            if forward {
                let blob = safe_join(&repo.rusty_dir, &format!("objects/blobs/{hash}"))?;
                if !blob.is_file() || hash_file(&blob)? != *hash {
                    bail!("Missing or corrupt target blob {hash}");
                }
            }
        }
    }
    let mut seen = BTreeSet::new();
    for entry in &journal.backups {
        let path = entry.path.as_str();
        let change = changes.get(path).context("Backup outside reset plan")?;
        for (end, _) in path.match_indices('/') {
            if let Some(parent) = changes.get(&path[..end])
                && ((change.new_blob.is_some() && parent.new_blob.is_some())
                    || (entry.kind != OriginalKind::Absent && parent.old_blob.is_some()))
            {
                bail!("Conflicting file and directory paths in reset journal at '{path}'");
            }
        }
        let file = entry.kind == OriginalKind::File;
        if !seen.insert(path)
            || entry.checksum != change.old_blob
            || (!file && entry.mode.is_some())
            || entry.mode.is_some_and(|mode| mode > 0o7777)
            || (change.kind == ChangeKind::Delete) != change.new_blob.is_none()
            || (change.kind == ChangeKind::Modify && !file)
            || (change.kind == ChangeKind::Create && file)
            || (change.kind == ChangeKind::Delete && entry.kind == OriginalKind::Absent)
        {
            bail!("Invalid recovery entry for '{path}'");
        }
        backup(
            dir,
            &format!("backups/files/{path}"),
            file,
            entry.backup_path.as_deref(),
            entry.checksum.as_deref(),
        )?;
    }

    let mut unexpected = Vec::new();
    for entry in &journal.backups {
        let path = entry.path.as_str();
        let change = changes[path];
        match inspect_path(&repo.root, path)? {
            PathState::File { hash, .. } => {
                if Some(&hash) != change.old_blob.as_ref()
                    && Some(&hash) != change.new_blob.as_ref()
                {
                    unexpected.push((path, hash));
                }
            }
            PathState::Absent => {
                if change.kind == ChangeKind::Modify {
                    bail!("'{path}' was deleted since reset; refusing recovery");
                }
                for (end, _) in path.match_indices('/') {
                    let parent = &path[..end];
                    if !changes.contains_key(parent) && repo.root.join(parent).is_file() {
                        bail!("Unexpected parent file '{parent}' blocks recovery");
                    }
                }
            }
            PathState::EmptyDirectory | PathState::NonEmptyDirectory => {
                // Only directories represented by the original snapshot or
                // created by a planned file-to-directory transition are valid.
                let prefix = format!("{path}/");
                let transition = change.kind == ChangeKind::Delete
                    && changes
                        .range(prefix.as_str()..)
                        .take_while(|(p, _)| p.starts_with(&prefix))
                        .any(|(_, c)| c.new_blob.is_some());
                if entry.kind != OriginalKind::EmptyDirectory && !transition {
                    bail!("Unexpected directory at '{path}'; refusing recovery");
                }
                for child in list_files_under(&repo.root, path)? {
                    if !changes.contains_key(child.as_str()) {
                        bail!("Untracked file '{child}' blocks recovery");
                    }
                }
            }
        }
    }

    // Keep both the edits in place and an independent, retry-safe rescue copy.
    // This directory is outside operations/, whose contents may be collected.
    if !unexpected.is_empty() {
        let rescue = format!("recovery/{}", journal.operation_id);
        for (path, hash) in &unexpected {
            let bytes = fs::read(safe_join(&repo.root, path)?)?;
            if hash_bytes(&bytes) != *hash {
                bail!("'{path}' changed during recovery");
            }
            let copy = safe_join(&repo.rusty_dir, &format!("{rescue}/{hash}/{path}"))?;
            if copy.try_exists()? {
                if !copy.is_file() || hash_file(&copy)? != *hash {
                    bail!("Recovery copy already occupied: {}", copy.display());
                }
            } else {
                let parent = copy.parent().context("Invalid recovery copy path")?;
                fs::create_dir_all(parent)?;
                let mut temp = tempfile::NamedTempFile::new_in(parent)?;
                temp.write_all(&bytes)?;
                temp.as_file().sync_all()?;
                temp.persist_noclobber(&copy)?;
                fsync_dir_best_effort(parent);
            }
        }
        bail!(
            "'{}' changed since reset. Edits kept in place and copied to .rusty/{rescue}/; refusing recovery",
            unexpected[0].0
        );
    }
    Ok(())
}
