use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use crate::auth::RemoteClient;
use crate::objects::ObjectType as Kind;
use crate::path_check::{safe_join, validate_component, validate_object_hash};
use crate::remote;
#[cfg(test)]
use crate::state::index::write_bytes_atomic;

pub fn fetch(repo_path: &Path) -> Result<()> {
    let lock = crate::state::lock::begin(repo_path, crate::state::lock::Mutation::Normal)?;
    fetch_locked(repo_path, &lock)
}

pub(crate) fn fetch_locked(repo_path: &Path, _lock: &crate::state::lock::RepoLock) -> Result<()> {
    let origin = remote::get_remote(repo_path, "origin")?;
    let creds = crate::auth::require_auth(&origin)?.connect()?;
    println!("Fetching from {origin}...");
    let refs = remote::get_all_refs(&origin, &creds)?;
    let dir = safe_join(repo_path, "refs/remotes/origin")?;

    // Validate the entire advertisement and all destinations before publication.
    for branch in refs.keys() {
        let path = safe_join(repo_path, &format!("refs/remotes/origin/{branch}"))?;
        if path.try_exists()? && !path.is_file() {
            bail!("Invalid tracking ref destination for origin/{branch}");
        }
    }
    fetch_reachable(repo_path, &origin, &creds, refs.values())?;

    fs::create_dir_all(&dir)?;
    let mut stale = Vec::new();
    let mut dirs = Vec::new();
    for entry in walkdir::WalkDir::new(&dir)
        .min_depth(1)
        .contents_first(true)
    {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type().is_dir() {
            dirs.push(path.to_owned());
        } else if entry.file_type().is_file() {
            let name = path
                .strip_prefix(&dir)?
                .to_str()
                .context("Invalid tracking ref name")?
                .replace('\\', "/");
            if !refs.contains_key(&name) {
                stale.push(name);
            }
        } else {
            bail!("Unsafe tracking ref: {}", path.display());
        }
    }
    let mut tx = crate::state::transaction::Transaction::new(repo_path, "fetch refs");
    for (branch, tip) in &refs {
        tx.metadata(&format!("refs/remotes/origin/{branch}"), tip.as_bytes());
    }
    for branch in &stale {
        tx.remove(&format!("refs/remotes/origin/{branch}"));
    }
    tx.commit()?;
    for (branch, tip) in refs {
        println!("Updated origin/{branch} -> {}", &tip[..8]);
    }
    for branch in stale {
        println!("Pruned origin/{branch}");
    }
    for path in dirs {
        if fs::read_dir(&path)?.next().is_none() {
            fs::remove_dir(path)?;
        }
    }
    println!("\nFetch complete.");
    Ok(())
}

// A cache hit saves a download, never a connectivity check. Deduplicate by
// (kind, digest): identical bytes may legitimately occur in different stores.
#[derive(Default)]
pub(crate) struct Traversal {
    seen: HashSet<(Kind, String)>,
    pending: BTreeMap<Kind, Vec<String>>,
}

impl Traversal {
    pub(crate) fn next_group(&mut self) -> Option<(Kind, Vec<String>)> {
        self.pending.pop_first()
    }

    pub(crate) fn enqueue(&mut self, kind: Kind, hash: String) -> Result<()> {
        validate_object_hash(&hash)?;
        if self.seen.insert((kind, hash.clone())) {
            self.pending.entry(kind).or_default().push(hash);
        }
        Ok(())
    }

    pub(crate) fn inspect(&mut self, kind: Kind, hash: &str, bytes: &[u8]) -> Result<()> {
        match kind {
            Kind::Commit => {
                let (commit, _) = crate::commit::parse_commit(bytes, hash)?;
                self.enqueue(Kind::Tree, commit.tree)?;
                for parent in commit.parents {
                    self.enqueue(Kind::Commit, parent)?;
                }
            }
            Kind::Tree => {
                let tree: crate::tree::Tree = serde_json::from_slice(bytes)
                    .with_context(|| format!("Invalid tree {hash}"))?;
                let mut names = HashSet::new();
                for entry in tree.entries {
                    validate_component(&entry.name)?;
                    crate::path_check::validate_worktree_path(&entry.name)?;
                    if !names.insert(entry.name) {
                        bail!("Unsafe or duplicate entry in tree {hash}");
                    }
                    let child = match entry.object_type.as_str() {
                        "tree" => Kind::Tree,
                        "blob" => Kind::Blob,
                        other => bail!("Invalid entry type {other} in tree {hash}"),
                    };
                    self.enqueue(child, entry.object_hash)?;
                }
            }
            Kind::Blob => {}
        }
        Ok(())
    }
}

fn fetch_reachable<'a>(
    repo: &Path,
    origin: &str,
    creds: &RemoteClient,
    tips: impl Iterator<Item = &'a String>,
) -> Result<()> {
    let mut walk = Traversal::default();
    for tip in tips {
        walk.enqueue(Kind::Commit, tip.clone())?;
    }
    while let Some((kind, hashes)) = walk.next_group() {
        let name = kind.name();
        let object_path = |hash: &str| safe_join(repo, &format!("objects/{name}s/{hash}"));
        for chunk in hashes.chunks(100) {
            let mut missing = Vec::new();
            for hash in chunk {
                let path = object_path(hash)?;
                if !path.try_exists()? {
                    missing.push(hash.clone());
                    continue;
                }
                if !path.is_file() {
                    bail!("Invalid cached {name} {hash}");
                }
                if kind == Kind::Blob {
                    if crate::objects::hash_file(&path)? != *hash {
                        bail!("Corrupt cached {name} {hash}");
                    }
                    continue;
                }
                let bytes = fs::read(path)?;
                if crate::objects::hash_bytes(&bytes) != *hash {
                    bail!("Corrupt cached {name} {hash}");
                }
                walk.inspect(kind, hash, &bytes)?;
            }
            for (hash, bytes) in remote::get_objects_batch(origin, name, &missing, creds)? {
                walk.inspect(kind, &hash, &bytes)?;
                crate::objects::publish(repo, &format!("{name}s"), &bytes)?;
            }
            if !missing.is_empty() {
                println!("  + downloaded {} {name} object(s)", missing.len());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::hash_bytes;
    use serde_json::json;

    #[test]
    fn cached_legacy_parents_and_same_digest_in_two_stores_are_verified() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let store = |kind: &str, value: serde_json::Value| {
            let bytes = value.to_string();
            let hash = hash_bytes(bytes.as_bytes());
            write_bytes_atomic(
                &root.join(format!("objects/{kind}s/{hash}")),
                bytes.as_bytes(),
            )
            .unwrap();
            hash
        };
        let empty = store("tree", json!({"entries":[]}));
        store("blob", json!({"entries":[]}));
        let tree = store(
            "tree",
            json!({"entries":[
                {"name":"empty","object_type":"tree","object_hash":empty},
                {"name":"data","object_type":"blob","object_hash":empty}
            ]}),
        );
        let parent = store("commit", json!({"message":"parent","tree":tree}));
        let tip = store(
            "commit",
            json!({"message":"tip","tree":empty,"parent":parent}),
        );
        let creds = crate::auth::Credentials {
            email: String::new(),
            token: String::new(),
            server: "http://localhost".into(),
            username: None,
        }
        .connect()
        .unwrap();
        let check = || fetch_reachable(root, "", &creds, std::iter::once(&tip));
        check().unwrap();
        fs::write(root.join("objects/blobs").join(empty), b"damaged").unwrap();
        assert!(
            check()
                .unwrap_err()
                .to_string()
                .contains("Corrupt cached blob")
        );
    }
}
