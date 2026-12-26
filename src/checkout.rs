use anyhow::Result;
use std::fs;
use std::path::Path;

use crate::commit::get_commit;
use crate::path_check::safe_join;
use crate::state::transaction::Transaction;
use crate::tree::load_tree_files;

pub fn checkout(repo_path: &Path, branch: &str) -> Result<()> {
    let _lock = crate::state::lock::begin(repo_path, crate::state::lock::Mutation::Normal)?;

    // Unborn HEAD has an empty tree. Any entries in its index are staged.
    let old_head = crate::repository::get_head_commit(repo_path)?;

    let local_ref = format!("refs/heads/{branch}");
    crate::state::refs::validate_branch_ref(&local_ref)?;
    let local_branch_path = safe_join(repo_path, &local_ref)?;
    let tracking = !local_branch_path.try_exists()?;
    let branch_path = if tracking {
        let remote = safe_join(repo_path, &format!("refs/remotes/origin/{branch}"))?;
        if !remote.try_exists()? {
            anyhow::bail!("Branch '{}' does not exist locally or on origin", branch);
        }
        remote
    } else {
        local_branch_path
    };

    let commit_hash = fs::read_to_string(&branch_path)?.trim().to_string();

    if commit_hash.is_empty() {
        anyhow::bail!("Branch '{}' has no commits", branch);
    }

    let commit = get_commit(repo_path, &commit_hash)?;

    let files = load_tree_files(repo_path, &commit.tree)?;

    let head_files = match &old_head {
        Some(hash) => load_tree_files(repo_path, &get_commit(repo_path, hash)?.tree)?,
        None => Default::default(),
    };
    crate::state::worktree::ensure_clean_working_tree(repo_path, &head_files, &files)?;
    let mut tx = Transaction::new(repo_path, "checkout");
    tx.tree(&files)?;
    if tracking {
        tx.metadata(&local_ref, &commit_hash);
    }
    tx.metadata("HEAD", format!("ref: {local_ref}\n"));
    tx.commit()?;
    if tracking {
        println!("Created local branch '{}' from 'origin/{}'", branch, branch);
    }

    // The working tree, index, and HEAD are already correct. A graph failure
    // only warns by default; `kg.required` turns it into an error after the
    // checkout has completed.
    let config = crate::codegraph::requested_config(repo_path);
    crate::codegraph::on_checkout(repo_path, old_head.as_deref(), &commit_hash, &config)?;

    println!("Switched to branch '{}'", branch);

    Ok(())
}
