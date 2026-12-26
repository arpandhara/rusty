use anyhow::Result;
use std::fs;
use std::path::Path;

use crate::repository::get_head_commit;

pub fn create_branch(repo_path: &Path, branch_name: &str) -> Result<()> {
    let _guard = crate::state::lock::begin(repo_path, crate::state::lock::Mutation::Normal)?;
    let head_commit = get_head_commit(repo_path)?
        .ok_or_else(|| anyhow::anyhow!("Cannot create branch: no commits yet"))?;

    let name = format!("refs/heads/{branch_name}");
    crate::state::refs::validate_branch_ref(&name)?;
    let branch_path = crate::path_check::safe_join(repo_path, &name)?;
    crate::objects::verify(repo_path, "commits", &head_commit)?;

    if branch_path.exists() {
        anyhow::bail!("Branch '{}' already exists", branch_name);
    }

    if let Some(parent) = branch_path.parent() {
        fs::create_dir_all(parent)?;
    }

    crate::state::index::write_bytes_atomic(&branch_path, head_commit.as_bytes())?;

    println!("Created branch '{}'", branch_name);

    Ok(())
}

// ============================================================
// BRANCH LISTING
// ============================================================

pub fn list_branches(repo_path: &Path, remote: bool, all: bool) -> Result<()> {
    let head = fs::read_to_string(crate::path_check::safe_join(repo_path, "HEAD")?)?;

    let current_branch = head.strip_prefix("ref: refs/heads/").unwrap_or("").trim();

    if all {
        list_local_branches(repo_path, current_branch)?;

        list_remote_branches(repo_path)?;

        return Ok(());
    }

    if remote {
        list_remote_branches(repo_path)?;

        return Ok(());
    }

    list_local_branches(repo_path, current_branch)?;

    Ok(())
}

// ============================================================
// LOCAL BRANCHES
// ============================================================

fn list_local_branches(repo_path: &Path, current_branch: &str) -> Result<()> {
    let heads_path = crate::path_check::safe_join(repo_path, "refs/heads")?;

    if !heads_path.exists() {
        return Ok(());
    }

    let mut branches = Vec::new();

    collect_branch_files(&heads_path, &heads_path, &mut branches)?;

    branches.sort();

    for branch in branches {
        if branch == current_branch {
            println!("* {}", branch);
        } else {
            println!("  {}", branch);
        }
    }

    Ok(())
}

// ============================================================
// REMOTE BRANCHES
// ============================================================

fn list_remote_branches(repo_path: &Path) -> Result<()> {
    let remote_path = crate::path_check::safe_join(repo_path, "refs/remotes/origin")?;

    if !remote_path.exists() {
        return Ok(());
    }

    let mut branches = Vec::new();

    collect_branch_files(&remote_path, &remote_path, &mut branches)?;

    branches.sort();

    for branch in branches {
        println!("  origin/{}", branch);
    }

    Ok(())
}

// ============================================================
// RECURSIVE REF FILE DISCOVERY
// ============================================================

fn collect_branch_files(root: &Path, current: &Path, branches: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();

        if entry.file_type()?.is_dir() {
            collect_branch_files(root, &path, branches)?;
        } else if entry.file_type()?.is_file() {
            let relative = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");

            branches.push(relative);
        }
    }

    Ok(())
}
