use anyhow::{Context, Result, bail};
use std::path::Path;

use crate::index::Index;

pub fn rm_cached(path: &str, repo_path: &Path) -> Result<()> {
    let _guard = crate::state::lock::begin(repo_path, crate::state::lock::Mutation::Stage)?;
    let repo_root = repo_path.parent().context("Invalid repository path")?;

    let mut index = Index::load(repo_path)?;

    let input_path = Path::new(path);

    let relative_path = if input_path.is_absolute() {
        input_path
            .strip_prefix(repo_root)
            .with_context(|| format!("path is outside repository: {}", path))?
            .to_string_lossy()
            .replace('\\', "/")
    } else {
        let current_dir = std::env::current_dir()?;

        current_dir
            .join(input_path)
            .canonicalize()
            .with_context(|| format!("path not found: {}", path))?
            .strip_prefix(repo_root)?
            .to_string_lossy()
            .replace('\\', "/")
    };

    crate::path_check::validate_worktree_path(&relative_path)?;
    if !index.contains(&relative_path) {
        bail!("pathspec '{}' is not tracked", path);
    }

    // Remove from index only.
    // The actual working-tree file remains untouched.
    index.remove(&relative_path);

    index.save(repo_path)?;

    println!("rm '{}'", relative_path);

    Ok(())
}

/// Remove a file or every tracked entry under a directory from the index only.
/// Working-tree files are never touched.
pub fn rm_cached_recursive(path: &str, repo_path: &Path) -> Result<()> {
    let _guard = crate::state::lock::begin(repo_path, crate::state::lock::Mutation::Stage)?;
    let repo_root = repo_path
        .parent()
        .context("Invalid repository path")?
        .canonicalize()?;
    let relative = crate::ignore::repo_relative(&repo_root, path)?;

    let mut index = Index::load(repo_path)?;
    let prefix = format!("{}/", relative);
    let mut to_remove: Vec<String> = index
        .entries
        .keys()
        .filter(|entry| *entry == &relative || entry.starts_with(&prefix))
        .cloned()
        .collect();

    if to_remove.is_empty() {
        bail!("pathspec '{}' is not tracked", path);
    }

    to_remove.sort();
    for entry in to_remove {
        index.remove(&entry);
        println!("rm '{}'", entry);
    }

    index.save(repo_path)?;
    Ok(())
}
