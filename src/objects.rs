use crate::path_check::{safe_join, validate_object_hash};
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ObjectType {
    Commit,
    Tree,
    Blob,
}

impl ObjectType {
    pub fn name(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::Blob => "blob",
        }
    }
}

impl std::fmt::Display for ObjectType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

pub fn verify(repo: &Path, dir: &str, hash: &str) -> Result<()> {
    validate_object_hash(hash)?;
    let path = safe_join(repo, &format!("objects/{dir}/{hash}"))?;
    ensure!(
        path.is_file() && hash_file(&path)? == hash,
        "Missing or corrupt object {dir}/{hash}"
    );
    Ok(())
}

/// Object names are immutable. Never cover up pre-existing corruption.
pub fn publish(repo: &Path, dir: &str, bytes: &[u8]) -> Result<String> {
    ensure!(
        matches!(dir, "blobs" | "trees" | "commits"),
        "Unknown object store"
    );
    let hash = hash_bytes(bytes);
    let path = safe_join(repo, &format!("objects/{dir}/{hash}"))?;
    if path.try_exists()? {
        verify(repo, dir, &hash)?;
    } else {
        crate::state::index::write_bytes_atomic(&path, bytes)?;
    }
    Ok(hash)
}

pub fn hash_file(file_path: &Path) -> Result<String> {
    use std::io::{BufRead, BufReader};
    let mut reader = BufReader::new(fs::File::open(file_path)?);
    let mut hasher = Sha256::new();
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            break;
        }
        hasher.update(bytes);
        let len = bytes.len();
        reader.consume(len);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn hash_objects(file_path: &Path, repo_path: &Path) -> Result<String> {
    let content = fs::read(file_path)?;

    publish(repo_path, "blobs", &content)
}

/// SHA-256 hex digest of arbitrary bytes (no object-store write).
pub fn hash_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}
