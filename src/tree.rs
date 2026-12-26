use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::index::Index;
use crate::path_check;

#[derive(Debug)]
enum Node {
    File { hash: String },

    Directory { children: BTreeMap<String, Node> },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TreeEntry {
    pub name: String,
    pub object_hash: String,
    pub object_type: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Tree {
    pub entries: Vec<TreeEntry>,
}

fn insert_into_tree(node: &mut Node, path_parts: &[&str], blob_hash: String) {
    if path_parts.is_empty() {
        return;
    }

    match node {
        Node::Directory { children } => {
            let name = path_parts[0];

            if path_parts.len() == 1 {
                children.insert(name.to_string(), Node::File { hash: blob_hash });
                return;
            }

            let child = children
                .entry(name.to_string())
                .or_insert_with(|| Node::Directory {
                    children: BTreeMap::new(),
                });

            if let Node::File { .. } = child {
                *child = Node::Directory {
                    children: BTreeMap::new(),
                };
            }

            insert_into_tree(child, &path_parts[1..], blob_hash);
        }

        Node::File { .. } => {}
    }
}

fn build_tree(index: &Index) -> Node {
    let mut root = Node::Directory {
        children: BTreeMap::new(),
    };

    for (path, entry) in &index.entries {
        let normalized = path.replace('\\', "/");
        let parts: Vec<&str> = normalized
            .split('/')
            .filter(|p| !p.is_empty() && *p != ".")
            .collect();

        insert_into_tree(&mut root, &parts, entry.blob_hash.clone());
    }

    root
}

fn write_node(node: &Node, repo_path: &Path) -> Result<String> {
    match node {
        Node::File { hash } => Ok(hash.clone()),

        Node::Directory { children } => {
            let mut entries = Vec::new();

            for (name, child) in children {
                let object_hash = write_node(child, repo_path)?;

                let object_type = match child {
                    Node::File { .. } => "blob",
                    Node::Directory { .. } => "tree",
                };

                entries.push(TreeEntry {
                    name: name.clone(),
                    object_hash,
                    object_type: object_type.to_string(),
                });
            }

            let tree = Tree { entries };

            let data = serde_json::to_vec(&tree)?;

            crate::objects::publish(repo_path, "trees", &data)
        }
    }
}

pub fn write_tree(repo_path: &Path) -> Result<String> {
    let index = Index::load(repo_path)?;
    write_index_tree(repo_path, &index)
}

pub fn write_index_tree(repo_path: &Path, index: &Index) -> Result<String> {
    index.validate()?;
    for entry in index.entries.values() {
        crate::objects::verify(repo_path, "blobs", &entry.blob_hash)?;
    }
    write_node(&build_tree(index), repo_path)
}

pub fn load_tree_files(repo_path: &Path, tree_hash: &str) -> Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    collect_tree_files(repo_path, tree_hash, "", &mut files)?;
    Ok(files)
}

fn collect_tree_files(
    repo_path: &Path,
    tree_hash: &str,
    prefix: &str,
    files: &mut BTreeMap<String, String>,
) -> Result<()> {
    path_check::validate_object_hash(tree_hash)?;
    let tree_path = path_check::safe_join(repo_path, &format!("objects/trees/{tree_hash}"))?;
    if !tree_path.exists() {
        anyhow::bail!("Tree object not found: {}", tree_hash);
    }

    let data = fs::read(&tree_path)?;
    anyhow::ensure!(
        crate::objects::hash_bytes(&data) == tree_hash,
        "Corrupt tree object {tree_hash}"
    );
    let tree: Tree = serde_json::from_slice(&data)
        .with_context(|| format!("Invalid tree object {}", tree_hash))?;

    let mut names = std::collections::HashSet::new();
    for entry in tree.entries {
        // Tree entry names come from downloaded tree objects (remote data).
        // They are joined onto the repository root by checkout/merge, so a
        // hostile name like "../pwned.txt" must be rejected right here,
        // before any consumer ever builds a path from it (AUDIT finding 2).
        path_check::validate_component(&entry.name)
            .with_context(|| format!("invalid tree entry name in tree object {}", tree_hash))?;
        path_check::validate_worktree_path(&entry.name)?;
        path_check::validate_object_hash(&entry.object_hash)?;
        if !names.insert(entry.name.clone()) {
            anyhow::bail!("Duplicate tree entry '{}'", entry.name);
        }

        let relative_path = if prefix.is_empty() {
            entry.name.clone()
        } else {
            format!("{}/{}", prefix, entry.name)
        };

        match entry.object_type.as_str() {
            "blob" => {
                files.insert(relative_path, entry.object_hash);
            }
            "tree" => {
                collect_tree_files(repo_path, &entry.object_hash, &relative_path, files)?;
            }
            other => {
                anyhow::bail!(
                    "Unknown tree entry type '{}' for '{}'",
                    other,
                    relative_path
                );
            }
        }
    }

    Ok(())
}

// ============================================================================
// TESTS
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use tempfile::TempDir;

    // ------------------------------------------------------------------
    // Helpers
    // ------------------------------------------------------------------

    fn repo_with_tree(tree: &Tree) -> (TempDir, String, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();

        let repo_path = dir.path().join(".rusty");

        fs::create_dir_all(repo_path.join("objects").join("trees")).unwrap();

        let data = serde_json::to_vec(tree).unwrap();

        let mut hasher = Sha256::new();
        hasher.update(&data);

        let hash = hex::encode(hasher.finalize());

        fs::write(repo_path.join("objects").join("trees").join(&hash), data).unwrap();

        (dir, hash, repo_path)
    }

    // ------------------------------------------------------------------
    // AUDIT finding 2: a hostile tree entry name must be rejected inside
    // load_tree_files, before checkout/merge can join it onto the repo root.
    // ------------------------------------------------------------------

    #[test]
    fn load_tree_files_rejects_parent_traversal_entry_name() {
        let tree = Tree {
            entries: vec![TreeEntry {
                name: "../pwned.txt".to_string(),
                object_hash: "b".repeat(64),
                object_type: "blob".to_string(),
            }],
        };

        let (_dir, hash, repo_path) = repo_with_tree(&tree);

        let err = format!("{}", load_tree_files(&repo_path, &hash).unwrap_err());

        assert!(
            err.contains("invalid tree entry name") || err.contains("unsafe path name"),
            "expected a hostile-name rejection, got: {}",
            err
        );
    }

    #[test]
    fn load_tree_files_rejects_separator_entry_name() {
        let tree = Tree {
            entries: vec![TreeEntry {
                name: "weird\\name".to_string(),
                object_hash: "b".repeat(64),
                object_type: "blob".to_string(),
            }],
        };

        let (_dir, hash, repo_path) = repo_with_tree(&tree);

        assert!(load_tree_files(&repo_path, &hash).is_err());
    }

    #[test]
    fn load_tree_files_missing_object_errors_normally() {
        let (_dir, _hash, repo_path) = repo_with_tree(&Tree { entries: vec![] });

        let err = format!(
            "{}",
            load_tree_files(
                &repo_path,
                "0000000000000000000000000000000000000000000000000000000000000000"
            )
            .unwrap_err()
        );

        assert!(
            err.contains("Tree object not found"),
            "expected missing-object error, got: {}",
            err
        );
    }
}
