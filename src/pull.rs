use anyhow::{Context, Result};
use std::fs;
use std::path::Path;

use crate::fetch::fetch_locked;
use crate::merge;

pub fn pull(repo_path: &Path) -> Result<()> {
    let lock = crate::state::lock::begin(repo_path, crate::state::lock::Mutation::Normal)?;
    // ── Block pull during active merge ─────────────────────────────────
    if merge::is_merge_in_progress(repo_path) {
        anyhow::bail!(
            "Merge in progress. Commit the merge or abort it first \
             (rusty merge --abort)."
        );
    }

    // ------------------------------------------------------------
    // 1. Read HEAD
    // ------------------------------------------------------------

    let head_path = crate::path_check::safe_join(repo_path, "HEAD")?;

    let head = fs::read_to_string(&head_path)?.trim().to_string();

    // ------------------------------------------------------------
    // 2. Pull requires an attached HEAD
    // ------------------------------------------------------------

    let branch_ref = head
        .strip_prefix("ref: ")
        .context("Cannot pull while HEAD is detached")?
        .trim();

    crate::state::refs::validate_branch_ref(branch_ref)?;
    let branch = branch_ref
        .strip_prefix("refs/heads/")
        .context("Invalid HEAD reference")?;

    if branch.is_empty() {
        anyhow::bail!("Cannot determine current branch");
    }

    println!("Pulling branch '{}'...", branch);

    // ------------------------------------------------------------
    // 3. Fetch ALL remote branches
    // ------------------------------------------------------------

    fetch_locked(repo_path, &lock)?;

    // ------------------------------------------------------------
    // 4. Verify remote tracking branch exists
    // ------------------------------------------------------------

    let remote_branch = format!("refs/remotes/origin/{branch}");
    let remote_branch_path = crate::path_check::safe_join(repo_path, &remote_branch)?;

    if !remote_branch_path.exists() {
        anyhow::bail!("No remote tracking branch to pull from for '{}'.", branch);
    }

    let remote_hash = fs::read_to_string(&remote_branch_path)?.trim().to_string();

    if remote_hash.is_empty() {
        anyhow::bail!("No remote tracking branch to pull from for '{}'.", branch);
    }

    // ------------------------------------------------------------
    // 5. Merge remote-tracking branch
    // ------------------------------------------------------------

    merge::merge_locked(repo_path, &remote_branch, false, &lock)?;

    Ok(())
}
