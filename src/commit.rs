use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::merge::MergeState;
use crate::tree::write_tree;

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub tree: String,
    pub message: String,

    // New format: supports 0, 1, or multiple parents.
    #[serde(default)]
    pub parents: Vec<String>,
}

/// Optional provenance metadata stored alongside new commit objects.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<u64>,
}

#[derive(Serialize)]
struct StoredCommit {
    tree: String,
    message: String,
    #[serde(default)]
    parents: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timestamp: Option<u64>,
}

// Used for reading commit objects, including legacy commits that contain
// `"parent": "abc123..."` and newer commits with optional `author`/`timestamp`.
#[derive(Deserialize)]
struct LegacyCommit {
    tree: String,
    message: String,

    #[serde(default)]
    parents: Vec<String>,

    #[serde(default)]
    parent: Option<String>,

    #[serde(default)]
    author: Option<String>,

    #[serde(default)]
    timestamp: Option<u64>,
}

pub fn get_commit(repo_path: &Path, commit_hash: &str) -> Result<Commit> {
    let (commit, _) = get_commit_details(repo_path, commit_hash)?;
    Ok(commit)
}

pub fn get_commit_details(repo_path: &Path, commit_hash: &str) -> Result<(Commit, CommitMetadata)> {
    crate::path_check::validate_object_hash(commit_hash)?;
    let commit_path =
        crate::path_check::safe_join(repo_path, &format!("objects/commits/{commit_hash}"))?;

    if !commit_path.exists() {
        anyhow::bail!("Commit not found: {}", commit_hash);
    }

    let data = fs::read(&commit_path)?;
    anyhow::ensure!(
        crate::objects::hash_bytes(&data) == commit_hash,
        "Corrupt commit object {commit_hash}"
    );
    parse_commit(&data, commit_hash)
}

pub(crate) fn parse_commit(data: &[u8], commit_hash: &str) -> Result<(Commit, CommitMetadata)> {
    let legacy: LegacyCommit = serde_json::from_slice(data)
        .with_context(|| format!("Invalid commit object {}", commit_hash))?;

    let mut parents = legacy.parents;

    // Convert old:
    // "parent": "abc..."
    //
    // into:
    // parents: ["abc..."]
    if parents.is_empty()
        && let Some(parent) = legacy.parent
    {
        parents.push(parent);
    }

    crate::path_check::validate_object_hash(&legacy.tree)?;
    for parent in &parents {
        crate::path_check::validate_object_hash(parent)?;
    }
    let commit = Commit {
        tree: legacy.tree,
        message: legacy.message,
        parents,
    };
    let metadata = CommitMetadata {
        author: legacy.author.filter(|a| !a.trim().is_empty()),
        timestamp: legacy.timestamp,
    };

    Ok((commit, metadata))
}

fn resolve_commit_author(repo_path: &Path) -> Option<String> {
    if let Ok(author) = std::env::var("RUSTY_AUTHOR") {
        let trimmed = author.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    if let Some(config_author) = read_config_author(repo_path) {
        return Some(config_author);
    }

    if let Ok(Some(creds)) = crate::auth::load_credentials() {
        if let Some(username) = creds.username {
            let trimmed = username.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        let email = creds.email.trim();
        if !email.is_empty() {
            return Some(email.to_string());
        }
    }

    for var in ["USER", "USERNAME"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }

    None
}

fn read_config_author(repo_path: &Path) -> Option<String> {
    let config_path = crate::path_check::safe_join(repo_path, "config").ok()?;
    let text = fs::read_to_string(config_path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&text).ok()?;
    let user = val.get("user")?;

    if let Some(s) = user.as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }

    let name = user
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let email = user
        .get("email")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match (name, email) {
        (Some(n), Some(e)) => Some(format!("{} <{}>", n, e)),
        (Some(n), None) => Some(n.to_string()),
        (None, Some(e)) => Some(e.to_string()),
        (None, None) => None,
    }
}

fn current_unix_timestamp() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

pub fn create_commit(repo_path: &Path, message: String) -> Result<String> {
    let _guard = crate::state::lock::begin(repo_path, crate::state::lock::Mutation::Commit)?;

    let head_path = crate::path_check::safe_join(repo_path, "HEAD")?;
    let head_content = fs::read_to_string(&head_path)?;

    let branch = match head_content.strip_prefix("ref: ") {
        Some(b) => b.trim(),
        None => {
            anyhow::bail!("Cannot commit: HEAD is detached. Switch to a branch to commit.");
        }
    };

    crate::state::refs::validate_branch_ref(branch)?;
    crate::path_check::safe_join(repo_path, branch)?;

    // Check for an active merge.
    let merge_head = crate::merge::read_merge_head(repo_path)?;

    // If MERGE_STATE exists, enforce all conflicts resolved.
    let state = MergeState::load(repo_path)?;
    anyhow::ensure!(
        state.as_ref().map(|s| &s.merge_head) == merge_head.as_ref(),
        "Inconsistent merge state"
    );
    if state.is_some_and(|s| s.has_unresolved_conflicts()) {
        anyhow::bail!(
            "Cannot commit: unresolved merge conflicts remain. \
             Resolve them with 'rusty add' first."
        );
    }

    // Build parent list.
    let parents: Vec<_> = crate::repository::get_head_commit(repo_path)?
        .into_iter()
        .chain(merge_head.clone())
        .collect();
    for hash in &parents {
        crate::objects::verify(repo_path, "commits", hash)?;
    }
    let tree_hash = write_tree(repo_path)?;

    // Check if there is anything to commit (only for non-merge commits).
    if merge_head.is_none()
        && let Some(parent_hash) = parents.first()
    {
        let parent_commit = get_commit(repo_path, parent_hash)?;
        if parent_commit.tree == tree_hash {
            anyhow::bail!("Nothing to commit");
        }
    }

    let commit = StoredCommit {
        tree: tree_hash,
        message,
        parents,
        author: resolve_commit_author(repo_path),
        timestamp: current_unix_timestamp(),
    };

    let data = serde_json::to_vec(&commit)?;

    let commit_hash = crate::objects::publish(repo_path, "commits", &data)?;
    let mut tx = crate::state::transaction::Transaction::new(repo_path, "commit");
    tx.metadata(branch, &commit_hash);
    if merge_head.is_some() {
        tx.remove("MERGE_HEAD");
        tx.remove("MERGE_STATE");
    }
    tx.commit()?;

    // The commit is durable at this point. A graph failure may therefore
    // return an error only when `kg.required` is set; the commit is never lost.
    let config = crate::codegraph::requested_config(repo_path);
    crate::codegraph::on_commit(repo_path, &commit_hash, &config)?;

    Ok(commit_hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn get_commit_rejects_unsafe_hashes() {
        let dir = tempdir().unwrap();
        let err = get_commit(dir.path(), "../HEAD").unwrap_err();
        assert!(err.to_string().contains("unsafe object hash"));

        let err = get_commit(dir.path(), "not-a-sha256").unwrap_err();
        assert!(err.to_string().contains("unsafe object hash"));
    }

    #[test]
    fn get_commit_details_reads_author_timestamp_and_legacy_commits() {
        let dir = tempdir().unwrap();
        let commits_dir = dir.path().join("objects").join("commits");
        fs::create_dir_all(&commits_dir).unwrap();

        let new_json = serde_json::json!({
            "tree": "b".repeat(64),
            "message": "with metadata",
            "parents": [],
            "author": "alice",
            "timestamp": 1700000000u64,
        });
        let new_hash = crate::objects::publish(
            dir.path(),
            "commits",
            &serde_json::to_vec(&new_json).unwrap(),
        )
        .unwrap();

        let (commit, meta) = get_commit_details(dir.path(), &new_hash).unwrap();
        assert_eq!(commit.message, "with metadata");
        assert_eq!(meta.author.as_deref(), Some("alice"));
        assert_eq!(meta.timestamp, Some(1700000000));

        let old_json = serde_json::json!({
            "tree": "b".repeat(64),
            "message": "legacy commit",
            "parent": "d".repeat(64),
        });
        let old_hash = crate::objects::publish(
            dir.path(),
            "commits",
            &serde_json::to_vec(&old_json).unwrap(),
        )
        .unwrap();

        let (old_commit, old_meta) = get_commit_details(dir.path(), &old_hash).unwrap();
        assert_eq!(old_commit.parents, vec!["d".repeat(64)]);
        assert_eq!(old_meta, CommitMetadata::default());
    }

    #[test]
    fn read_config_author_prefers_user_name_and_email() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("config"),
            r#"{"remotes": {}, "user": {"name": "Alice", "email": "alice@example.com"}}"#,
        )
        .unwrap();

        assert_eq!(
            read_config_author(dir.path()).as_deref(),
            Some("Alice <alice@example.com>")
        );
    }
}
