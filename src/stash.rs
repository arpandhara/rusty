//! `rusty stash`: save, inspect, restore, and remove uncommitted changes.
//!
//! Stashes are stored as an ordered list in `.rusty/stashes.json` (newest
//! first). Each entry records three snapshots relative to the commit that was
//! `HEAD` when the stash was created:
//!
//! * `index_files`    — the staging index at stash time
//! * `worktree_files` — the tracked working-tree files at stash time
//! * `base_commit`    — HEAD at stash time (used for diffing/showing)
//!
//! File contents are stored as ordinary content-addressed blobs in the normal
//! object store, so no new blob format is introduced. Mutating commands take
//! the repository lock and update the stash list atomically.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::cli::StashCommands;
use crate::commit::get_commit;
use crate::diff::binary::{is_binary, summarize};
use crate::diff::differ::{DiffAlgorithm, effective_algorithm, ops_to_file_diff, resolve};
use crate::diff::ir::{DIFF_SCHEMA_VERSION, Diff, FileDiff, FileStatus};
use crate::diff::renderer::{ColorChoice, DiffFormat, build_renderer};
use crate::index::{Index, IndexEntry};
use crate::objects;
use crate::path_check::{safe_join, validate_object_hash};
use crate::state::Repository;
use crate::state::index::write_bytes_atomic;
use crate::state::lock::{Mutation, begin};
use crate::state::transaction::Transaction;
use crate::state::worktree::read_blob;
use crate::tree::load_tree_files;

const STASH_SCHEMA_VERSION: u32 = 1;
const STASH_FILE: &str = "stashes.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StashStore {
    schema_version: u32,
    #[serde(default)]
    pub(crate) stashes: Vec<StashEntry>,
}

impl Default for StashStore {
    fn default() -> Self {
        Self {
            schema_version: STASH_SCHEMA_VERSION,
            stashes: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StashEntry {
    message: String,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    pub(crate) base_commit: Option<String>,
    #[serde(default)]
    created_at_unix_secs: u64,
    #[serde(default)]
    pub(crate) index_files: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) worktree_files: BTreeMap<String, String>,
}

fn stash_store_path(repo_path: &Path) -> std::path::PathBuf {
    repo_path.join(STASH_FILE)
}

fn load_store(repo_path: &Path) -> Result<StashStore> {
    let path = safe_join(repo_path, STASH_FILE)?;
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(StashStore::default()),
        Err(e) => {
            return Err(e)
                .with_context(|| format!("Failed to read stash list '{}'", path.display()));
        }
    };

    parse_store(&data).with_context(|| format!("Failed to parse stash list '{}'", path.display()))
}

pub(crate) fn parse_store(data: &[u8]) -> Result<StashStore> {
    let store: StashStore = serde_json::from_slice(data)?;

    if store.schema_version != STASH_SCHEMA_VERSION {
        bail!(
            "Unsupported stash list schema {} (expected {})",
            store.schema_version,
            STASH_SCHEMA_VERSION
        );
    }

    for entry in &store.stashes {
        if let Some(hash) = &entry.base_commit {
            validate_object_hash(hash)?;
        }
        for (path, hash) in entry.index_files.iter().chain(&entry.worktree_files) {
            crate::path_check::validate_worktree_path(path)?;
            validate_object_hash(hash)?;
        }
    }
    Ok(store)
}

fn save_store(repo_path: &Path, store: &StashStore) -> Result<()> {
    let data = serde_json::to_vec_pretty(store).context("Failed to serialize stash list")?;
    write_bytes_atomic(&stash_store_path(repo_path), &data)
}

fn head_files(repo_path: &Path, base_commit: Option<&str>) -> Result<BTreeMap<String, String>> {
    match base_commit {
        Some(commit_hash) => {
            let commit = get_commit(repo_path, commit_hash)?;
            load_tree_files(repo_path, &commit.tree)
        }
        None => Ok(BTreeMap::new()),
    }
}

fn store_blob(repo_path: &Path, bytes: &[u8]) -> Result<String> {
    objects::publish(repo_path, "blobs", bytes)
}

/// Capture tracked working-tree files into the blob store.
///
/// Only paths that are tracked (present in HEAD or in the index) are included.
/// Untracked files are intentionally left alone, matching `git stash`.
fn capture_worktree(
    repo_path: &Path,
    root: &Path,
    paths: &BTreeSet<String>,
) -> Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();

    for rel_path in paths {
        let full = safe_join(root, rel_path)?;
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.file_type().is_symlink() => {
                bail!(
                    "Refusing to stash symlink '{}' (tracked files must be regular files)",
                    rel_path
                );
            }
            Ok(meta) if meta.is_dir() => {
                // A tracked path replaced by a directory on disk is not a file
                // snapshot; record it as absent (the deletion/modification is
                // still captured relative to HEAD/index).
            }
            Ok(meta) if meta.is_file() => {
                let bytes = fs::read(&full)
                    .with_context(|| format!("Failed to read '{}'", full.display()))?;
                let hash = store_blob(repo_path, &bytes)?;
                files.insert(rel_path.clone(), hash);
            }
            Ok(_) => {
                bail!("Refusing to stash special file '{}'", rel_path);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) => {}
            Err(e) => {
                return Err(e).with_context(|| format!("Failed to inspect '{}'", full.display()));
            }
        }
    }

    Ok(files)
}

fn current_branch_label(repo: &Repository) -> String {
    repo.current_branch_name()
        .ok()
        .flatten()
        .unwrap_or_else(|| "HEAD".to_string())
}

fn default_stash_message(repo_path: &Path, head_commit: Option<&str>) -> String {
    let repo = Repository::from_path(repo_path).ok();
    let branch = repo
        .as_ref()
        .map(current_branch_label)
        .unwrap_or_else(|| "HEAD".to_string());

    match head_commit {
        Some(hash) => match get_commit(repo_path, hash) {
            Ok(commit) => {
                let subject = commit.message.lines().next().unwrap_or("").trim();
                let short = &hash[..8.min(hash.len())];
                if subject.is_empty() {
                    format!("WIP on {}: {}", branch, short)
                } else {
                    format!("WIP on {}: {} {}", branch, short, subject)
                }
            }
            Err(_) => format!("WIP on {}: {}", branch, &hash[..8.min(hash.len())]),
        },
        None => format!("WIP on {}: No commits yet", branch),
    }
}

fn push_stash(repo_path: &Path, custom_message: Option<&str>) -> Result<()> {
    if crate::merge::is_merge_in_progress(repo_path) {
        bail!(
            "Cannot stash while a merge is in progress. Commit the merge or abort it first \
             (rusty merge --abort)."
        );
    }

    let repo = Repository::from_path(repo_path)?;
    let repo_path = repo.rusty_dir.as_path();
    let _lock = begin(repo_path, Mutation::Normal)?;

    let head_commit = repo.head_commit()?;
    let head = head_files(repo_path, head_commit.as_deref())?;
    let index = Index::load(repo_path)?;
    for item in index.entries.values() {
        objects::verify(repo_path, "blobs", &item.blob_hash)?;
    }
    let index_files: BTreeMap<String, String> = index
        .entries
        .iter()
        .map(|(path, entry)| (path.clone(), entry.blob_hash.clone()))
        .collect();

    let mut tracked_paths: BTreeSet<String> = head.keys().cloned().collect();
    tracked_paths.extend(index_files.keys().cloned());

    let worktree_files = capture_worktree(repo_path, &repo.root, &tracked_paths)?;

    if index_files == head && worktree_files == head {
        println!("No local changes to save");
        return Ok(());
    }

    let branch = repo.current_branch_name()?;
    let message = match custom_message.map(str::trim).filter(|s| !s.is_empty()) {
        Some(message) => message.to_string(),
        None => default_stash_message(repo_path, head_commit.as_deref()),
    };
    let created_at_unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let entry = StashEntry {
        message: message.clone(),
        branch: branch.clone(),
        base_commit: head_commit.clone(),
        created_at_unix_secs,
        index_files: index_files.clone(),
        worktree_files,
    };

    let mut store = load_store(repo_path)?;
    store.stashes.insert(0, entry);
    let mut tx = Transaction::new(repo_path, "stash push");
    tx.json(STASH_FILE, &store)?;
    tx.tree(&head)?;
    tx.commit()?;

    println!("Saved working directory and index state {}", message);
    Ok(())
}

fn list_stashes(repo_path: &Path) -> Result<()> {
    let repo = Repository::from_path(repo_path)?;
    let store = load_store(&repo.rusty_dir)?;
    for (index, entry) in store.stashes.iter().enumerate() {
        println!("stash@{{{}}}: {}", index, entry.message);
    }
    Ok(())
}

fn parse_stash_selector(selector: Option<&str>) -> Result<usize> {
    match selector {
        None => Ok(0),
        Some(raw) => {
            let trimmed = raw.trim();
            let number = if let Some(inner) = trimmed
                .strip_prefix("stash@{")
                .and_then(|rest| rest.strip_suffix('}'))
            {
                inner.to_string()
            } else {
                trimmed.to_string()
            };
            number.parse::<usize>().map_err(|_| {
                anyhow::anyhow!(
                    "Invalid stash reference '{}': expected a number or stash@{{N}}",
                    raw
                )
            })
        }
    }
}

fn select_entry<'a>(
    store: &'a StashStore,
    selector: Option<&str>,
    verb: &str,
) -> Result<(usize, &'a StashEntry)> {
    let index = parse_stash_selector(selector)?;
    let entry = store.stashes.get(index).ok_or_else(|| {
        if store.stashes.is_empty() {
            anyhow::anyhow!("No stash entries found; cannot {}", verb)
        } else {
            anyhow::anyhow!(
                "Stash 'stash@{{{}}}' not found (have {} stash{})",
                index,
                store.stashes.len(),
                if store.stashes.len() == 1 { "" } else { "es" }
            )
        }
    })?;
    Ok((index, entry))
}

fn disk_hash(root: &Path, rel_path: &str) -> Result<Option<String>> {
    let full = safe_join(root, rel_path)?;
    match fs::symlink_metadata(&full) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("Refusing to modify symlink '{}'", rel_path);
        }
        Ok(meta) if meta.is_file() => {
            let bytes =
                fs::read(&full).with_context(|| format!("Failed to read '{}'", full.display()))?;
            Ok(Some(objects::hash_bytes(&bytes)))
        }
        Ok(meta) if meta.is_dir() => Ok(None),
        Ok(_) => bail!("Refusing to modify special file '{}'", rel_path),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e).with_context(|| format!("Failed to inspect '{}'", full.display())),
    }
}

fn restore_entry(
    repo_path: &Path,
    root: &Path,
    entry: &StashEntry,
    tx: &mut Transaction<'_>,
) -> Result<()> {
    let base = head_files(repo_path, entry.base_commit.as_deref())?;
    let current_index = Index::load(repo_path)?;
    let current_index_files: BTreeMap<String, String> = current_index
        .entries
        .iter()
        .map(|(path, e)| (path.clone(), e.blob_hash.clone()))
        .collect();

    // Paths whose index or working-tree state the stash changes.
    let index_affected: BTreeSet<String> = base
        .keys()
        .chain(entry.index_files.keys())
        .filter(|path| base.get(*path) != entry.index_files.get(*path))
        .cloned()
        .collect();
    let worktree_affected: BTreeSet<String> = base
        .keys()
        .chain(entry.worktree_files.keys())
        .filter(|path| base.get(*path) != entry.worktree_files.get(*path))
        .cloned()
        .collect();

    // Preflight both index and worktree before mutating anything. Apply is
    // allowed when a path is still at the stash base or already matches the
    // stash target, but refuses to overwrite unrelated local changes.
    for path in &index_affected {
        let base_hash = base.get(path);
        let target_hash = entry.index_files.get(path);
        let current_hash = current_index_files.get(path);
        if current_hash != base_hash && current_hash != target_hash {
            bail!(
                "Cannot apply stash: local staged changes to '{}' would be overwritten",
                path
            );
        }
    }

    for path in &worktree_affected {
        let base_hash = base.get(path);
        let target_hash = entry.worktree_files.get(path);
        let current_hash = disk_hash(root, path)?;
        if current_hash.as_ref() != base_hash && current_hash.as_ref() != target_hash {
            bail!(
                "Cannot apply stash: local changes to '{}' would be overwritten",
                path
            );
        }
    }

    // Ensure every blob needed by the restore is readable before touching the
    // worktree, so a corrupt/missing object cannot leave a partial apply.
    for path in &worktree_affected {
        if let Some(hash) = entry.worktree_files.get(path) {
            validate_object_hash(hash)?;
            read_blob(repo_path, hash)?;
        }
    }

    for path in &worktree_affected {
        tx.file(path, entry.worktree_files.get(path));
    }

    let mut updated_index = Index::new();
    // Preserve entries for paths the stash does not touch, then apply the
    // stash's index state for the affected paths.
    for (path, hash) in &current_index_files {
        updated_index.entries.insert(
            path.clone(),
            IndexEntry {
                blob_hash: hash.clone(),
            },
        );
    }
    for path in &index_affected {
        match entry.index_files.get(path) {
            Some(hash) => {
                objects::verify(repo_path, "blobs", hash)?;
                updated_index.add(path.clone(), hash.clone());
            }
            None => updated_index.remove(path),
        }
    }
    tx.index(&updated_index)
}

fn apply_stash(repo_path: &Path, selector: Option<&str>, pop: bool) -> Result<()> {
    let repo = Repository::from_path(repo_path)?;
    let repo_path = repo.rusty_dir.as_path();
    let _lock = begin(repo_path, Mutation::Normal)?;

    let mut store = load_store(repo_path)?;
    let (index, entry) = select_entry(&store, selector, if pop { "pop" } else { "apply" })?;
    let entry = entry.clone();
    let selector_label = format!("stash@{{{}}}", index);

    let mut tx = Transaction::new(repo_path, if pop { "stash pop" } else { "stash apply" });
    restore_entry(repo_path, &repo.root, &entry, &mut tx)?;

    if pop {
        store.stashes.remove(index);
        tx.json(STASH_FILE, &store)?;
    }
    tx.commit()?;
    if pop {
        println!("Dropped {} ({})", selector_label, entry.message);
    } else {
        println!("Applied {} ({})", selector_label, entry.message);
    }

    Ok(())
}

fn drop_stash(repo_path: &Path, selector: Option<&str>) -> Result<()> {
    let repo = Repository::from_path(repo_path)?;
    let repo_path = repo.rusty_dir.as_path();
    let _lock = begin(repo_path, Mutation::Normal)?;

    let mut store = load_store(repo_path)?;
    let (index, message) = {
        let (index, entry) = select_entry(&store, selector, "drop")?;
        (index, entry.message.clone())
    };
    store.stashes.remove(index);
    save_store(repo_path, &store)?;
    println!("Dropped stash@{{{}}} ({})", index, message);
    Ok(())
}

fn clear_stashes(repo_path: &Path) -> Result<()> {
    let repo = Repository::from_path(repo_path)?;
    let repo_path = repo.rusty_dir.as_path();
    let _lock = begin(repo_path, Mutation::Normal)?;

    let mut store = load_store(repo_path)?;
    let count = store.stashes.len();
    store.stashes.clear();
    save_store(repo_path, &store)?;
    if count == 0 {
        println!("No stash entries to clear");
    } else {
        println!(
            "Cleared {} stash entr{}",
            count,
            if count == 1 { "y" } else { "ies" }
        );
    }
    Ok(())
}

fn build_stash_diff(repo_path: &Path, entry: &StashEntry) -> Result<Diff> {
    let base = head_files(repo_path, entry.base_commit.as_deref())?;
    let target = &entry.worktree_files;

    let mut paths: BTreeSet<String> = base.keys().cloned().collect();
    paths.extend(target.keys().cloned());

    let mut files = Vec::new();
    for path in paths {
        let old_hash = base.get(&path);
        let new_hash = target.get(&path);
        if old_hash == new_hash {
            continue;
        }

        let old_bytes = old_hash
            .map(|hash| read_blob(repo_path, hash))
            .transpose()?;
        let new_bytes = new_hash
            .map(|hash| read_blob(repo_path, hash))
            .transpose()?;

        let status = match (&old_bytes, &new_bytes) {
            (None, Some(_)) => FileStatus::Added,
            (Some(_), None) => FileStatus::Deleted,
            _ => FileStatus::Modified,
        };

        if old_bytes.as_deref().is_some_and(is_binary)
            || new_bytes.as_deref().is_some_and(is_binary)
        {
            files.push(FileDiff {
                path: path.clone(),
                status,
                old_hash: old_hash.cloned(),
                new_hash: new_hash.cloned(),
                binary: Some(summarize(&path, old_bytes.as_deref(), new_bytes.as_deref())),
                hunks: Vec::new(),
                added_lines: 0,
                deleted_lines: 0,
                semantic: None,
            });
            continue;
        }

        let old_refs = crate::diff::to_lines(old_bytes.as_deref().unwrap_or_default())?;
        let new_refs = crate::diff::to_lines(new_bytes.as_deref().unwrap_or_default())?;

        let algorithm = effective_algorithm(DiffAlgorithm::Myers, &path, false);
        let differ = resolve(algorithm);
        let ops = differ.diff(&old_refs, &new_refs);
        files.push(ops_to_file_diff(
            &path,
            &old_refs,
            &new_refs,
            &ops,
            3,
            old_hash.map(String::as_str),
            new_hash.map(String::as_str),
            status,
        ));
    }

    let total_added = files.iter().map(|f| f.added_lines).sum();
    let total_deleted = files.iter().map(|f| f.deleted_lines).sum();
    let changed_files = files.len();

    Ok(Diff {
        schema_version: DIFF_SCHEMA_VERSION,
        from: entry.base_commit.clone(),
        to: Some("stash".to_string()),
        files,
        total_added,
        total_deleted,
        changed_files,
    })
}

fn show_stash(repo_path: &Path, selector: Option<&str>, patch: bool) -> Result<()> {
    let repo = Repository::from_path(repo_path)?;
    let repo_path = repo.rusty_dir.as_path();
    let store = load_store(repo_path)?;
    let (index, entry) = select_entry(&store, selector, "show")?;
    let diff = build_stash_diff(repo_path, entry)?;

    if patch {
        let renderer = build_renderer(DiffFormat::Unified, ColorChoice::Auto);
        renderer.render(&diff, &mut std::io::stdout())?;
        return Ok(());
    }

    println!("stash@{{{}}}: {}", index, entry.message);
    if diff.files.is_empty() {
        println!("No changes");
        return Ok(());
    }
    for file in &diff.files {
        match &file.binary {
            Some(summary) => {
                let old_size = summary
                    .old_size
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "-".to_string());
                let new_size = summary
                    .new_size
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "-".to_string());
                println!(
                    " {} | binary ({} -> {} bytes)",
                    file.path, old_size, new_size
                );
            }
            None => {
                println!(
                    " {} | +{} -{}",
                    file.path, file.added_lines, file.deleted_lines
                );
            }
        }
    }
    println!(
        " {} file{} changed, {} insertion{}(+), {} deletion{}(-)",
        diff.changed_files,
        if diff.changed_files == 1 { "" } else { "s" },
        diff.total_added,
        if diff.total_added == 1 { "" } else { "s" },
        diff.total_deleted,
        if diff.total_deleted == 1 { "" } else { "s" }
    );
    Ok(())
}

/// Entry point used by `main.rs` for all `rusty stash ...` invocations.
pub fn run_stash(
    repo_path: &Path,
    message: Option<String>,
    command: Option<StashCommands>,
) -> Result<()> {
    match command {
        None => push_stash(repo_path, message.as_deref()),
        Some(StashCommands::Push {
            message: sub_message,
        }) => {
            let msg = sub_message.as_deref().or(message.as_deref());
            push_stash(repo_path, msg)
        }
        Some(StashCommands::List) => list_stashes(repo_path),
        Some(StashCommands::Pop { stash }) => apply_stash(repo_path, stash.as_deref(), true),
        Some(StashCommands::Apply { stash }) => apply_stash(repo_path, stash.as_deref(), false),
        Some(StashCommands::Drop { stash }) => drop_stash(repo_path, stash.as_deref()),
        Some(StashCommands::Clear) => clear_stashes(repo_path),
        Some(StashCommands::Show { patch, stash }) => {
            show_stash(repo_path, stash.as_deref(), patch)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stash_selectors() {
        assert_eq!(parse_stash_selector(None).unwrap(), 0);
        assert_eq!(parse_stash_selector(Some("stash@{0}")).unwrap(), 0);
        assert_eq!(parse_stash_selector(Some("stash@{2}")).unwrap(), 2);
        assert_eq!(parse_stash_selector(Some("3")).unwrap(), 3);
        assert!(parse_stash_selector(Some("not-a-stash")).is_err());
    }

    #[test]
    fn store_round_trips_newest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join(".rusty");
        fs::create_dir_all(&repo).unwrap();

        let mut store = StashStore::default();
        store.stashes.push(StashEntry {
            message: "first".to_string(),
            branch: Some("main".to_string()),
            base_commit: None,
            created_at_unix_secs: 1,
            index_files: BTreeMap::new(),
            worktree_files: BTreeMap::new(),
        });
        save_store(&repo, &store).unwrap();
        let loaded = load_store(&repo).unwrap();
        assert_eq!(loaded.stashes.len(), 1);
        assert_eq!(loaded.stashes[0].message, "first");
    }
}
