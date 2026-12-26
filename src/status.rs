use crate::commit::get_commit;
use crate::ignore::{IgnoreConfig, IgnoreEngine};
use crate::index::Index;
use crate::merge::MergeState;
use crate::objects;
use crate::repository::get_head_commit;
use crate::tree::load_tree_files;
use anyhow::{Context, Result};
use crossterm::style::Stylize;
use std::collections::BTreeMap;
use std::fs;
use std::io::IsTerminal;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct StatusReport {
    pub staged_new: Vec<String>,
    pub staged_modified: Vec<String>,
    pub staged_deleted: Vec<String>,
    pub unstaged_modified: Vec<String>,
    pub unstaged_deleted: Vec<String>,
    pub untracked: Vec<String>,
    pub tracked_ignored: Vec<String>,
    pub ignored: Vec<String>,
}

pub fn check_status(repo_path: &Path, include_ignored: bool) -> Result<()> {
    let report = collect_status(repo_path, include_ignored)?;

    // ── Merge state banner ─────────────────────────────────────────────
    if let Some(state) = MergeState::load(repo_path)? {
        println!("You are currently merging.");
        println!("  MERGE_HEAD: {}", short_hash(&state.merge_head));
        println!();

        if state.conflicts.is_empty() {
            println!("All merge conflicts resolved.");
            println!("Run 'rusty commit' to complete the merge.");
        } else {
            println!("Unmerged paths:");
            for conflict in &state.conflicts {
                println!("  {}: {}", conflict.kind, conflict.path);
            }
        }
        println!();
    }

    // Show detached HEAD notice if applicable.
    let head_path = crate::path_check::safe_join(repo_path, "HEAD")?;
    if head_path.exists() {
        let head_content = fs::read_to_string(&head_path)?;
        let head_content = head_content.trim();
        if !head_content.starts_with("ref: ") && !head_content.is_empty() {
            crate::path_check::validate_object_hash(head_content)?;
            println!(
                "HEAD detached at {}",
                &head_content[..8.min(head_content.len())]
            );
        }
    }

    let use_color = std::io::stdout().is_terminal();
    let mut has_changes = false;

    if !report.tracked_ignored.is_empty() {
        has_changes = true;
        println!("Tracked files matching ignore rules (still tracked):");
        for path in &report.tracked_ignored {
            println!("  {}", format_red(&format!("I  {}", path), use_color));
        }
        println!();
    }

    if !report.staged_new.is_empty()
        || !report.staged_modified.is_empty()
        || !report.staged_deleted.is_empty()
    {
        has_changes = true;
        println!("Changes to be committed:");
        for path in &report.staged_new {
            println!(
                "  {}",
                format_green(&format!("A  {} (staged new file)", path), use_color)
            );
        }
        for path in &report.staged_modified {
            println!(
                "  {}",
                format_green(&format!("M  {} (staged modification)", path), use_color)
            );
        }
        for path in &report.staged_deleted {
            println!(
                "  {}",
                format_green(&format!("D  {} (staged deletion)", path), use_color)
            );
        }
        println!();
    }

    if !report.unstaged_modified.is_empty() || !report.unstaged_deleted.is_empty() {
        has_changes = true;
        println!("Changes not staged for commit:");
        for path in &report.unstaged_modified {
            println!(
                "  {}",
                format_red(&format!("M  {} (unstaged modification)", path), use_color)
            );
        }
        for path in &report.unstaged_deleted {
            println!(
                "  {}",
                format_red(&format!("D  {} (unstaged deletion)", path), use_color)
            );
        }
        println!();
    }

    if !report.untracked.is_empty() {
        has_changes = true;
        println!("Untracked files:");
        for path in &report.untracked {
            println!("  {}", format_green(&format!("U  {}", path), use_color));
        }
        println!();
    }

    if include_ignored && !report.ignored.is_empty() {
        has_changes = true;
        println!("Ignored files:");
        for path in &report.ignored {
            println!("  {}", format_red(&format!("I  {}", path), use_color));
        }
        println!();
    }

    if !has_changes && !crate::merge::is_merge_in_progress(repo_path) {
        println!("Working tree is clean");
    }

    Ok(())
}

pub fn collect_status(repo_path: &Path, include_ignored: bool) -> Result<StatusReport> {
    let repo_root = repo_path
        .parent()
        .context("Invalid repo path")?
        .canonicalize()?;

    let config = IgnoreConfig::load(repo_path);
    let mut ignore = IgnoreEngine::load(&repo_root, &config);
    let index = Index::load(repo_path)?;

    // 1. Get HEAD files (if any)
    let head_commit = get_head_commit(repo_path)?;
    let head_files: BTreeMap<String, String> = match &head_commit {
        Some(commit_hash) => {
            let commit = get_commit(repo_path, commit_hash)?;
            load_tree_files(repo_path, &commit.tree)?
        }
        None => BTreeMap::new(),
    };

    let mut report = StatusReport::default();

    // 2. Staged changes: HEAD vs Index
    for (path, entry) in &index.entries {
        match head_files.get(path) {
            Some(head_hash) => {
                if &entry.blob_hash != head_hash {
                    report.staged_modified.push(path.clone());
                }
            }
            None => report.staged_new.push(path.clone()),
        }
    }

    for path in head_files.keys() {
        if !index.contains(path) {
            report.staged_deleted.push(path.clone());
        }
    }

    // 3. Unstaged changes: Index vs Working Tree. Tracked files are checked
    // directly from the index, so ignored tracked files are never skipped.
    for (path, entry) in &index.entries {
        let disk_path = crate::path_check::safe_join(&repo_root, path)?;
        if !disk_path.is_file() {
            report.unstaged_deleted.push(path.clone());
            continue;
        }

        let disk_hash = objects::hash_file(&disk_path)?;
        if disk_hash != entry.blob_hash {
            report.unstaged_modified.push(path.clone());
        }
        if ignore.explain(path, false).ignored {
            report.tracked_ignored.push(path.clone());
        }
    }

    // 4. Untracked files: ignore-aware discovery minus the index.
    for path in ignore.discover(&repo_root)? {
        if !index.contains(&path) {
            report.untracked.push(path);
        }
    }

    if include_ignored {
        for path in ignore.discover_all(&repo_root)? {
            if index.contains(&path) {
                continue;
            }
            if ignore.explain(&path, false).ignored {
                report.ignored.push(path);
            }
        }
    }

    Ok(report)
}

fn format_green(text: &str, use_color: bool) -> String {
    if use_color {
        text.green().to_string()
    } else {
        text.to_string()
    }
}

fn format_red(text: &str, use_color: bool) -> String {
    if use_color {
        text.red().to_string()
    } else {
        text.to_string()
    }
}

fn short_hash(hash: &str) -> &str {
    &hash[..8.min(hash.len())]
}
