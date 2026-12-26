use crate::ignore::{IgnoreConfig, IgnoreEngine};
use crate::index::Index;
use crate::merge::MergeState;
use crate::objects;
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::path::Path;

pub fn add_file(file_path: &Path, repo_path: &Path, force: bool) -> Result<()> {
    let _guard = crate::state::lock::begin(repo_path, crate::state::lock::Mutation::Stage)?;
    let repo_root = repo_path
        .parent()
        .context("Invalid repository path")?
        .canonicalize()?;

    let mut config = IgnoreConfig::load(repo_path);
    config.use_ignore = !force;
    let mut ignore = IgnoreEngine::load(&repo_root, &config);
    let mut index = Index::load(repo_path)?;

    // Load MERGE_STATE if a merge is in progress.
    let mut merge_state = MergeState::load(repo_path)?;

    let mut added_count = 0;

    let cwd = std::env::current_dir()?.canonicalize()?;
    let target_path = if file_path.is_absolute() {
        file_path.to_path_buf()
    } else {
        cwd.join(file_path)
    };

    if target_path.exists() {
        let canonical_target = target_path.canonicalize()?;
        if !canonical_target.starts_with(&repo_root) {
            anyhow::bail!("File is outside the repository");
        }

        if canonical_target.is_dir() {
            let rel_dir = if canonical_target == repo_root {
                String::new()
            } else {
                canonical_target
                    .strip_prefix(&repo_root)?
                    .to_string_lossy()
                    .replace('\\', "/")
            };

            if !rel_dir.is_empty() && IgnoreEngine::is_internal_path(&rel_dir) {
                anyhow::bail!("Cannot add internal repository files");
            }
            if !rel_dir.is_empty() && ignore.is_ignored(&rel_dir, true) {
                anyhow::bail!("{}", ignored_message(&rel_dir));
            }

            // Untracked files follow ignore rules; tracked files stay tracked even
            // when they now match an ignore rule.
            let mut candidates: BTreeSet<String> =
                ignore.discover(&canonical_target)?.into_iter().collect();
            for path in index.entries.keys() {
                if in_scope(path, &rel_dir)
                    && crate::path_check::safe_join(&repo_root, path)?.is_file()
                {
                    candidates.insert(path.clone());
                }
            }

            for rel_path in candidates {
                let canonical =
                    match crate::path_check::safe_join(&repo_root, &rel_path)?.canonicalize() {
                        Ok(path) if path.starts_with(&repo_root) => path,
                        _ => continue,
                    };
                let blob_hash = objects::hash_objects(&canonical, repo_path)?;
                index.add(rel_path.clone(), blob_hash);

                // Mark as resolved in MERGE_STATE.
                if let Some(ref mut state) = merge_state {
                    state.resolve_path(&rel_path);
                }

                println!("Added {}", rel_path);
                added_count += 1;
            }

            // Stage deletions: remove tracked files in this directory that no
            // longer exist on disk.
            let mut to_remove = Vec::new();
            for path in index.entries.keys() {
                if in_scope(path, &rel_dir)
                    && !crate::path_check::safe_join(&repo_root, path)?.try_exists()?
                {
                    to_remove.push(path.clone());
                }
            }

            for path in to_remove {
                index.remove(&path);

                // A staged deletion also resolves the conflict for that path.
                if let Some(ref mut state) = merge_state {
                    state.resolve_path(&path);
                }

                println!("Removed {}", path);
                added_count += 1;
            }
        } else {
            // Single file exists on disk.
            let rel_path = canonical_target
                .strip_prefix(&repo_root)?
                .to_string_lossy()
                .replace('\\', "/");

            if IgnoreEngine::is_internal_path(&rel_path) {
                anyhow::bail!("Cannot add internal repository files");
            }
            if !index.contains(&rel_path) && ignore.is_ignored(&rel_path, false) {
                anyhow::bail!("{}", ignored_message(&rel_path));
            }

            let blob_hash = objects::hash_objects(&canonical_target, repo_path)?;
            index.add(rel_path.clone(), blob_hash);

            // Mark as resolved in MERGE_STATE.
            if let Some(ref mut state) = merge_state {
                state.resolve_path(&rel_path);
            }

            println!("Added {}", rel_path);
            added_count += 1;
        }
    } else {
        // Target does NOT exist on disk.
        // Check if it corresponds to an existing tracked file in the index.
        let rel_candidate = if file_path.is_absolute() {
            if let Ok(rel) = file_path.strip_prefix(&repo_root) {
                rel.to_string_lossy().replace('\\', "/")
            } else {
                anyhow::bail!("File is outside the repository");
            }
        } else {
            // Try relative from cwd.
            let full = cwd.join(file_path);
            if let Ok(rel) = full.strip_prefix(&repo_root) {
                rel.to_string_lossy().replace('\\', "/")
            } else {
                file_path.to_string_lossy().replace('\\', "/")
            }
        };

        crate::path_check::validate_worktree_path(&rel_candidate)?;
        if index.contains(&rel_candidate)
            || merge_state
                .as_ref()
                .is_some_and(|s| s.conflicts.iter().any(|c| c.path == rel_candidate))
        {
            index.remove(&rel_candidate);

            // Staging a deletion resolves the conflict for that path.
            if let Some(ref mut state) = merge_state {
                state.resolve_path(&rel_candidate);
            }

            println!("Removed {}", rel_candidate);
            added_count += 1;
        } else {
            anyhow::bail!("Path not found: {}", file_path.display());
        }
    }

    let mut tx = crate::state::transaction::Transaction::new(repo_path, "add");
    tx.index(&index)?;
    if let Some(ref state) = merge_state {
        tx.json("MERGE_STATE", state)?;
    }
    tx.commit()?;

    if added_count == 0 {
        println!("Nothing added");
    }

    Ok(())
}

fn in_scope(path: &str, rel_dir: &str) -> bool {
    rel_dir.is_empty() || path == rel_dir || path.starts_with(&format!("{}/", rel_dir))
}

fn ignored_message(path: &str) -> String {
    format!(
        "The following path is ignored by an ignore rule:\n  {}\nUse 'rusty add -f {}' to force.",
        path, path
    )
}
