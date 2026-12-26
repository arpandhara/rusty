use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexEntry {
    pub blob_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Index {
    pub entries: BTreeMap<String, IndexEntry>,
}

impl Index {
    pub fn validate(&self) -> Result<()> {
        for (path, entry) in &self.entries {
            crate::path_check::validate_worktree_path(path)?;
            crate::path_check::validate_object_hash(&entry.blob_hash)?;
            for (end, _) in path.match_indices('/') {
                if self.contains(&path[..end]) {
                    anyhow::bail!("Index file/directory collision at '{path}'");
                }
            }
        }
        Ok(())
    }
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    pub fn load(repo_path: &Path) -> Result<Self> {
        let index_path = crate::path_check::safe_join(repo_path, "index")?;

        if !index_path.try_exists()? {
            return Ok(Self::new());
        }
        if fs::metadata(&index_path)?.len() == 0 {
            return Ok(Self::new());
        }

        let data = fs::read_to_string(&index_path)?;
        let index: Index = serde_json::from_str(&data)?;
        index.validate()?;
        Ok(index)
    }

    pub fn save(&self, repo_path: &Path) -> Result<()> {
        self.validate()?;
        crate::state::index::save_index_atomic(self, repo_path)
    }

    pub fn add(&mut self, path: String, blob_hash: String) {
        self.entries.insert(path, IndexEntry { blob_hash });
    }

    pub fn remove(&mut self, path: &str) {
        self.entries.remove(path);
    }

    pub fn contains(&self, path: &str) -> bool {
        self.entries.contains_key(path)
    }
}
