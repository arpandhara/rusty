use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::auth;
use crate::objects::ObjectType as Kind;
use crate::remote;

const MAX_OBJECTS: usize = 100;
const MAX_UPLOAD_BYTES: u64 = 8 * 1024 * 1024;

pub fn push(repo_path: &Path) -> Result<()> {
    let _guard = crate::state::lock::begin(repo_path, crate::state::lock::Mutation::Normal)?;
    let origin = remote::get_remote(repo_path, "origin")?;
    let creds = auth::require_auth(&origin)?;

    println!("Authenticated as: {}", creds.email);
    let creds = creds.connect()?;

    let head_path = crate::path_check::safe_join(repo_path, "HEAD")?;
    let head = fs::read_to_string(head_path)?;

    let branch = head
        .strip_prefix("ref: ")
        .context("Invalid HEAD file")?
        .trim();

    crate::state::refs::validate_branch_ref(branch)?;
    let branch_path = crate::path_check::safe_join(repo_path, branch)?;

    if !branch_path.exists() {
        anyhow::bail!("No commits to push. Make a commit with `rusty commit -m \"...\"` first.");
    }

    let commit_hash = fs::read_to_string(branch_path)?;
    let commit_hash = commit_hash.trim();

    if commit_hash.is_empty() {
        anyhow::bail!("No commits to push");
    }

    println!("Scanning and packaging objects for {}...", origin);

    let reachable = collect_reachable_objects(repo_path, commit_hash)?;
    let hashes: Vec<_> = reachable.keys().cloned().collect();
    let mut missing = Vec::new();
    for chunk in hashes.chunks(MAX_OBJECTS) {
        let check = remote::check_objects_batch(&origin, chunk, &creds)?;
        // Legacy existence checks only identify a digest. When its bytes
        // occur under multiple types, publish each typed object explicitly.
        for hash in check.missing.into_iter().chain(
            check
                .existing
                .into_iter()
                .filter(|h| reachable[h].len() > 1),
        ) {
            for &(kind, size) in &reachable[&hash] {
                missing.push((hash.clone(), kind, size));
            }
        }
    }
    println!(
        "{} unique hashes, {} objects to upload",
        hashes.len(),
        missing.len()
    );
    upload_missing(repo_path, &missing, |batch| {
        remote::send_objects_batch(&origin, batch, &creds)
    })?;
    remote::update_ref(&origin, branch, commit_hash, &creds)?;

    let clean_branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);

    println!(
        "\n✓ Successfully pushed commit {} to branch '{}'",
        &commit_hash[..8.min(commit_hash.len())],
        clean_branch
    );

    println!("  Remote: {}", origin);
    println!("  View your code on the website repository page.\n");

    Ok(())
}

fn object_path(repo: &Path, kind: Kind, hash: &str) -> Result<std::path::PathBuf> {
    crate::path_check::safe_join(repo, &format!("objects/{kind}s/{hash}"))
}

fn verified_bytes(repo: &Path, kind: Kind, hash: &str) -> Result<Vec<u8>> {
    let data = fs::read(object_path(repo, kind, hash)?)
        .with_context(|| format!("Cannot read {kind} {hash}"))?;
    anyhow::ensure!(
        crate::objects::hash_bytes(&data) == hash,
        "Corrupt {kind} {hash}"
    );
    Ok(data)
}

fn collect_reachable_objects(repo: &Path, tip: &str) -> Result<BTreeMap<String, Vec<(Kind, u64)>>> {
    let mut walk = crate::fetch::Traversal::default();
    walk.enqueue(Kind::Commit, tip.to_owned())?;
    let mut collected = BTreeMap::<_, Vec<_>>::new();
    while let Some((kind, hashes)) = walk.next_group() {
        for hash in hashes {
            let size = if kind == Kind::Blob {
                let meta = fs::metadata(object_path(repo, kind, &hash)?)
                    .with_context(|| format!("Missing blob {hash}"))?;
                anyhow::ensure!(meta.is_file(), "Invalid blob {hash}");
                meta.len()
            } else {
                let bytes = verified_bytes(repo, kind, &hash)?;
                walk.inspect(kind, &hash, &bytes)?;
                bytes.len() as u64
            };
            collected.entry(hash).or_default().push((kind, size));
        }
    }
    Ok(collected)
}

fn upload_missing(
    repo: &Path,
    missing: &[(String, Kind, u64)],
    mut send: impl FnMut(&[remote::BatchObjectPayload]) -> Result<()>,
) -> Result<()> {
    let mut batch = Vec::new();
    let mut bytes = 0u64;
    for (hash, kind, size) in missing {
        // The JSON protocol requires a complete object. A large one travels alone.
        if !batch.is_empty()
            && (batch.len() == MAX_OBJECTS || bytes.saturating_add(*size) > MAX_UPLOAD_BYTES)
        {
            send(&batch)?;
            batch.clear();
            bytes = 0;
        }
        let data = verified_bytes(repo, *kind, hash)?;
        anyhow::ensure!(data.len() as u64 == *size, "Changed {kind} {hash}");
        bytes += size;
        batch.push(remote::BatchObjectPayload {
            object_type: kind.name().into(),
            hash: hash.clone(),
            data,
        });
    }
    if !batch.is_empty() {
        send(&batch)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iterative_history_defers_blob_reads_but_rejects_corruption_before_upload() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let put = |kind, data: &[u8]| crate::objects::publish(repo, kind, data).unwrap();
        let blob = put("blobs", b"hello");
        let tree = put(
            "trees",
            serde_json::json!({"entries":[{"name":"a","object_type":"blob","object_hash":blob}]})
                .to_string()
                .as_bytes(),
        );
        let mut tip = None;
        for _ in 0..256 {
            let commit = serde_json::json!({"tree":tree, "parent":tip, "message":"step"});
            tip = Some(put("commits", commit.to_string().as_bytes()));
        }
        let path = object_path(repo, Kind::Blob, &blob).unwrap();
        fs::write(&path, b"wrong").unwrap();
        let tip = tip.unwrap();
        assert_eq!(collect_reachable_objects(repo, &tip).unwrap().len(), 258);
        assert!(
            upload_missing(repo, &[(blob, Kind::Blob, 5)], |_| panic!(
                "sent corrupt data"
            ))
            .is_err()
        );
        fs::remove_file(path).unwrap();
        assert!(collect_reachable_objects(repo, &tip).is_err());
    }

    #[test]
    fn byte_budget_splits_uploads_even_when_count_is_small() {
        let dir = tempfile::tempdir().unwrap();
        let mut missing = Vec::new();
        for size in [8, MAX_UPLOAD_BYTES, 4, 6] {
            let data = vec![0; size as usize];
            let hash = crate::objects::publish(dir.path(), "blobs", &data).unwrap();
            missing.push((hash, Kind::Blob, size));
        }
        let mut sizes = Vec::new();
        upload_missing(dir.path(), &missing, |batch| {
            sizes.push(batch.len());
            Ok(())
        })
        .unwrap();
        assert_eq!(sizes, [1, 1, 2]);
    }
}
