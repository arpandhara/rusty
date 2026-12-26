//! Shared change-set primitives for commit, checkout, and merge.
//!
//! Rusty compares content hashes, so a rename is a deletion plus an addition.
//! That is exactly what the graph needs: remove the old subgraph and index the
//! new path.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;

#[cfg(test)]
use crate::tree::load_tree_files;

/// Paths that differ between two trees.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeDiff {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
}

impl TreeDiff {
    /// Union of old and new paths, sorted and deduplicated.
    pub fn touched_paths(&self) -> Vec<String> {
        let mut all: Vec<String> = self
            .added
            .iter()
            .chain(&self.modified)
            .chain(&self.deleted)
            .cloned()
            .collect();
        all.sort();
        all.dedup();
        all
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.deleted.is_empty()
    }
}

/// Diff two already-loaded tree maps.
pub fn diff_tree_maps(
    old_files: &BTreeMap<String, String>,
    new_files: &BTreeMap<String, String>,
) -> TreeDiff {
    let mut diff = TreeDiff::default();

    for (path, old_hash) in old_files {
        match new_files.get(path) {
            None => diff.deleted.push(path.clone()),
            Some(new_hash) if new_hash != old_hash => diff.modified.push(path.clone()),
            Some(_) => {}
        }
    }

    for path in new_files.keys() {
        if !old_files.contains_key(path) {
            diff.added.push(path.clone());
        }
    }

    diff.added.sort();
    diff.modified.sort();
    diff.deleted.sort();
    diff
}

/// Diff two committed trees.
#[cfg(test)]
pub fn diff_trees(repo_path: &Path, old_tree: Option<&str>, new_tree: &str) -> Result<TreeDiff> {
    let new_files = load_tree_files(repo_path, new_tree)?;
    let old_files = match old_tree {
        Some(tree) => load_tree_files(repo_path, tree)?,
        None => BTreeMap::new(),
    };

    Ok(diff_tree_maps(&old_files, &new_files))
}

/// Derive the source set from the target tree, including its ignore files.
/// Dirty worktree rules, nested checkouts and untracked files are not inputs.
pub(super) fn committed_manifest(
    repo: &Path,
    config: &super::config::KgConfig,
    files: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let registry = kg::LanguageRegistry::new()?;
    let root = super::repo_root(repo);
    let store = config.engine_config().resolve_store_dir(root);
    let mut rules = BTreeMap::new();
    for (path, hash) in files {
        let Some(name) = Path::new(path).file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name != ".gitignore"
            && name != ".ignore"
            && !config.ignore_files.iter().any(|s| s == name)
        {
            continue;
        }
        let dir = Path::new(path).parent().unwrap_or(Path::new(""));
        let builder = rules
            .entry(dir)
            .or_insert_with(|| ignore::gitignore::GitignoreBuilder::new(root.join(dir)));
        let bytes = crate::state::worktree::read_blob(repo, hash)?;
        for line in String::from_utf8_lossy(&bytes).lines() {
            builder.add_line(Some(root.join(path)), line)?;
        }
    }
    let rules = rules
        .into_iter()
        .map(|(dir, b)| Ok((dir, b.build()?)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    let mut target = BTreeMap::new();
    for (path, hash) in files {
        let rel = Path::new(path);
        if registry.adapter_for_path(path).is_none()
            || root.join(rel).starts_with(&store)
            || path
                .split('/')
                .any(|part| kg::engine::SKIPPED_DIRECTORIES.contains(&part))
        {
            continue;
        }
        let ignored = rel
            .ancestors()
            .skip(1)
            .filter_map(|dir| rules.get(dir))
            .find_map(|matcher| {
                let result = matcher.matched_path_or_any_parents(root.join(rel), false);
                (!result.is_none()).then(|| result.is_ignore())
            })
            .unwrap_or(false);
        if !ignored {
            target.insert(path.clone(), hash.clone());
        }
    }
    Ok(target)
}

pub(super) fn committed_source(repo: &Path, hash: &str) -> Result<Option<String>> {
    Ok(String::from_utf8(crate::state::worktree::read_blob(repo, hash)?).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Tree, TreeEntry};
    use sha2::{Digest, Sha256};
    use std::fs;
    use tempfile::tempdir;

    fn write_tree(repo_path: &Path, files: &[(&str, &str)]) -> String {
        let entries = files
            .iter()
            .map(|(name, hash)| TreeEntry {
                name: (*name).to_string(),
                object_hash: crate::objects::hash_bytes(hash.as_bytes()),
                object_type: "blob".to_string(),
            })
            .collect();
        let data = serde_json::to_vec(&Tree { entries }).unwrap();
        let hash = hex::encode(Sha256::digest(&data));
        fs::create_dir_all(repo_path.join("objects").join("trees")).unwrap();
        fs::write(repo_path.join("objects").join("trees").join(&hash), data).unwrap();
        hash
    }

    #[test]
    fn empty_to_tree_adds_everything() {
        let dir = tempdir().unwrap();
        let tree = write_tree(dir.path(), &[("a.rs", "a"), ("b.rs", "b")]);

        let diff = diff_trees(dir.path(), None, &tree).unwrap();

        assert_eq!(diff.added, vec!["a.rs".to_string(), "b.rs".to_string()]);
        assert!(diff.modified.is_empty());
        assert!(diff.deleted.is_empty());
    }

    #[test]
    fn tree_to_empty_deletes_everything() {
        let dir = tempdir().unwrap();
        let old = write_tree(dir.path(), &[("a.rs", "a")]);
        let new = write_tree(dir.path(), &[]);

        let diff = diff_trees(dir.path(), Some(&old), &new).unwrap();

        assert_eq!(diff.deleted, vec!["a.rs".to_string()]);
        assert!(diff.added.is_empty());
        assert!(diff.modified.is_empty());
    }

    #[test]
    fn add_modify_delete_and_identical() {
        let dir = tempdir().unwrap();
        let old = write_tree(
            dir.path(),
            &[("kept.rs", "k"), ("changed.rs", "old"), ("deleted.rs", "d")],
        );
        let new = write_tree(
            dir.path(),
            &[("kept.rs", "k"), ("changed.rs", "new"), ("added.rs", "a")],
        );

        let diff = diff_trees(dir.path(), Some(&old), &new).unwrap();

        assert_eq!(diff.added, vec!["added.rs".to_string()]);
        assert_eq!(diff.modified, vec!["changed.rs".to_string()]);
        assert_eq!(diff.deleted, vec!["deleted.rs".to_string()]);
        assert_eq!(
            diff.touched_paths(),
            vec![
                "added.rs".to_string(),
                "changed.rs".to_string(),
                "deleted.rs".to_string()
            ]
        );

        let same = diff_trees(dir.path(), Some(&new), &new).unwrap();
        assert!(same.is_empty());
        assert!(same.touched_paths().is_empty());
    }

    #[test]
    fn diff_is_sorted_and_deduplicated() {
        let dir = tempdir().unwrap();
        let old = write_tree(dir.path(), &[("z.rs", "1"), ("a.rs", "2")]);
        let new = write_tree(dir.path(), &[("z.rs", "3"), ("a.rs", "4")]);

        let diff = diff_trees(dir.path(), Some(&old), &new).unwrap();

        assert_eq!(diff.modified, vec!["a.rs".to_string(), "z.rs".to_string()]);
        assert_eq!(diff.touched_paths(), diff.modified);
    }

    #[cfg(feature = "knowledge-graph")]
    #[test]
    fn verify_tree_manifest_detects_drift_and_matches_when_synced() {
        let dir = tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();
        let file = dir.path().join("lib.rs");
        fs::write(&file, "pub fn one() {}\n").unwrap();
        let mut index = crate::index::Index::load(&repo_path).unwrap();
        let hash = crate::objects::hash_objects(&file, &repo_path).unwrap();
        index.add("lib.rs".to_string(), hash);
        index.save(&repo_path).unwrap();
        let commit_hash = crate::commit::create_commit(&repo_path, "initial".to_string()).unwrap();
        let commit = crate::commit::get_commit(&repo_path, &commit_hash).unwrap();

        let config = super::super::config::KgConfig::default();
        let mut engine = kg::Engine::open_with_config(dir.path(), config.engine_config()).unwrap();
        let manifest = committed_manifest(
            &repo_path,
            &super::super::config::KgConfig::default(),
            &load_tree_files(&repo_path, &commit.tree).unwrap(),
        )
        .unwrap();
        assert_eq!(engine.store().replayable_manifest().unwrap(), manifest);

        // Drift the store content relative to the committed tree.
        fs::write(&file, "pub fn drifted() {}\n").unwrap();
        engine.update_file("lib.rs").unwrap();
        assert_ne!(engine.store().replayable_manifest().unwrap(), manifest);
    }

    #[cfg(feature = "knowledge-graph")]
    #[test]
    fn build_hook_changes_records_non_utf8_without_dropping_silently() {
        let dir = tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();
        let good = dir.path().join("good.rs");
        let bad = dir.path().join("bad.rs");
        fs::write(&good, "pub fn good() {}\n").unwrap();
        fs::write(&bad, [0xff, 0xfe, 0xfd]).unwrap();

        let good_hash = crate::objects::hash_objects(&good, &repo_path).unwrap();
        let bad_hash = crate::objects::hash_objects(&bad, &repo_path).unwrap();
        let tree = Tree {
            entries: vec![
                TreeEntry {
                    name: "good.rs".to_string(),
                    object_hash: good_hash,
                    object_type: "blob".to_string(),
                },
                TreeEntry {
                    name: "bad.rs".to_string(),
                    object_hash: bad_hash,
                    object_type: "blob".to_string(),
                },
            ],
        };
        let tree_data = serde_json::to_vec(&tree).unwrap();
        let tree_hash = hex::encode(Sha256::digest(&tree_data));
        fs::write(
            repo_path.join("objects").join("trees").join(&tree_hash),
            tree_data,
        )
        .unwrap();

        let files = load_tree_files(&repo_path, &tree_hash).unwrap();
        assert!(
            committed_source(&repo_path, &files["good.rs"])
                .unwrap()
                .is_some()
        );
        assert!(
            committed_source(&repo_path, &files["bad.rs"])
                .unwrap()
                .is_none()
        );
    }
}
