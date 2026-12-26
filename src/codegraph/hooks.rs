//! VCS lifecycle hooks that keep the knowledge graph in sync.
//!
//! Every hook runs **after** the durable VCS write (repository creation, commit
//! ref update, or checkout restore). By default a graph failure only prints a
//! warning; `kg.required = true` turns it into an error so CI notices. A panic
//! is caught at the boundary and can never unwind through the VCS operation.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

use super::changes;
use super::config::KgConfig;
use super::repo_root;

const CATCH_UP_META_KEY: &str = "catch_up_plan";
const EXCLUSIONS: &str = "excluded_blobs";
const DEFAULT_CATCH_UP_FILES: usize = 64;

type Paths = BTreeMap<String, String>;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub(super) struct CatchUpPlan {
    pub target_commit: String,
    pub remaining: usize,
    pub failures: Paths,
}

pub(super) fn exclusions(store: &kg::GraphStore) -> Result<Paths> {
    Ok(store
        .get_meta(EXCLUSIONS)?
        .map(|text| serde_json::from_str(&text))
        .transpose()?
        .unwrap_or_default())
}

pub(super) fn pending(store: &kg::GraphStore) -> Result<Option<CatchUpPlan>> {
    // Version-one progress only knew processed paths. Its presence still
    // blocks freshness, but reconciliation always derives work from the store.
    Ok(store
        .get_meta(CATCH_UP_META_KEY)?
        .map(|text| serde_json::from_str(&text))
        .transpose()?)
}

pub(super) fn fresh(
    repo: &Path,
    config: &KgConfig,
    store: &kg::GraphStore,
    head: Option<&str>,
) -> Result<bool> {
    let Some(head) = head else { return Ok(false) };
    if store.last_commit()?.as_deref() != Some(head)
        || store.get_meta("snapshot_kind")?.as_deref() != Some("committed")
        || store.get_meta(kg::META_GRAPH_STALE)?.as_deref() != Some("false")
        || pending(store)?.is_some()
        || !exclusions(store)?.is_empty()
        || stale_sentinel_path(repo_root(repo), config).try_exists()?
    {
        return Ok(false);
    }
    let commit = crate::commit::get_commit(repo, head)?;
    let files = crate::tree::load_tree_files(repo, &commit.tree)?;
    Ok(store.replayable_manifest()? == changes::committed_manifest(repo, config, &files)?)
}

pub(super) fn worktree(engine: &kg::Engine) -> Result<()> {
    let mut batch = kg::WriteBatch::new();
    batch.set_meta("snapshot_kind", "worktree");
    batch.set_meta(kg::META_GRAPH_STALE, "true");
    for key in [kg::META_LAST_COMMIT, CATCH_UP_META_KEY, EXCLUSIONS] {
        batch.remove_meta(key);
    }
    engine.store().write_batch(&batch)?;
    Ok(())
}

/// Run one integration entry point behind a panic boundary.
///
/// `required` mirrors `kg.required`: when true the original error (or a panic
/// description) is returned; otherwise it becomes a warning and `Ok(None)`.
pub fn guarded<T>(label: &str, required: bool, f: impl FnOnce() -> Result<T>) -> Result<Option<T>> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(Ok(value)) => Ok(Some(value)),
        Ok(Err(error)) => handle(label, required, error),
        Err(_) => handle(label, required, anyhow!("knowledge graph panicked")),
    }
}

fn handle<T>(label: &str, required: bool, error: anyhow::Error) -> Result<Option<T>> {
    if required {
        Err(error.context(format!("knowledge graph {label} failed")))
    } else {
        eprintln!("warning: knowledge graph {label} failed: {error:#}");
        Ok(None)
    }
}

pub(super) fn open_engine(repo_root: &Path, config: &KgConfig) -> Result<kg::Engine> {
    Ok(kg::Engine::open_with_config(
        repo_root,
        config.engine_config(),
    )?)
}

/// Create the graph store after `.rusty` has been written.
pub fn on_init(repo_root: &Path, config: &KgConfig) -> Result<()> {
    let policy = config.policy();

    guarded("init", policy.required, || {
        if !policy.enabled {
            return Ok(());
        }

        match kg::init_kg_repository_with_store(repo_root, Some(config.store_dir.as_path())) {
            Ok(kg::InitOutcome::Created { kg_dir, .. }) => {
                println!("Initialized knowledge graph at {}", kg_dir.display());
            }
            Ok(kg::InitOutcome::AlreadyInitialized { .. }) => {}
            Err(error) => return Err(error),
        }

        // The init API writes the manifest; opening the engine creates
        // `graph.redb` and validates that the layout is usable.
        drop(open_engine(repo_root, config)?);
        Ok(())
    })
    .map(|_| ())
}

pub(super) fn stale_sentinel_path(repo_root: &Path, config: &KgConfig) -> std::path::PathBuf {
    config
        .engine_config()
        .resolve_store_dir(repo_root)
        .join("STALE")
}

fn record_stale_sentinel(repo_root: &Path, config: &KgConfig) {
    let path = stale_sentinel_path(repo_root, config);
    if path.parent().is_some_and(|dir| dir.is_dir()) {
        let _ = std::fs::write(&path, b"stale\n");
    }
}

pub(super) fn clear_stale_sentinel(repo_root: &Path, config: &KgConfig) {
    let path = stale_sentinel_path(repo_root, config);
    if path.exists() {
        let _ = std::fs::remove_file(&path);
    }
}

/// Single reconcile seam for every operation that moves `HEAD` to `target_hash`.
///
/// Always diffs committed trees and feeds committed blob contents to `kg`,
/// never reading untracked or uncommitted files from the working tree.
pub(super) fn reconcile_to_commit(
    repo_path: &Path,
    target_hash: &str,
    event: kg::HookEvent,
    config: &KgConfig,
) -> Result<()> {
    reconcile_to_commit_with_limit(
        repo_path,
        target_hash,
        event,
        config,
        DEFAULT_CATCH_UP_FILES,
    )
}

pub(crate) fn reconcile_to_commit_with_limit(
    repo_path: &Path,
    target_hash: &str,
    event: kg::HookEvent,
    config: &KgConfig,
    max_files_per_run: usize,
) -> Result<()> {
    let root = repo_root(repo_path);
    let result = (|| {
        let target = crate::commit::get_commit(repo_path, target_hash)?;
        let files = crate::tree::load_tree_files(repo_path, &target.tree)?;
        kg::init_kg_repository_with_store(root, Some(&config.store_dir))?;
        let mut engine = open_engine(root, config)?;
        sync_snapshot(
            &mut engine,
            repo_path,
            config,
            target_hash,
            &files,
            max_files_per_run,
        )?;
        if engine.store().is_stale()? {
            record_stale_sentinel(root, config);
        } else {
            clear_stale_sentinel(root, config);
        }
        Ok(())
    })();
    if result.is_err() {
        record_stale_sentinel(root, config);
    }
    result.map_err(|error: anyhow::Error| {
        if event == kg::HookEvent::Manual {
            error
        } else {
            anyhow!(
                "VCS operation completed at {target_hash}, but graph synchronization failed: \
                 {error:#}; retry with `rusty graph hook`"
            )
        }
    })
}

/// The applied file index and hashes are the checkpoint. A crash between a
/// file commit and the next plan write cannot hide that file from a new target.
pub(super) fn sync_snapshot(
    engine: &mut kg::Engine,
    repo: &Path,
    config: &KgConfig,
    target: &str,
    files: &Paths,
    limit: usize,
) -> Result<()> {
    let wanted = changes::committed_manifest(repo, config, files)?;
    let actual = engine.store().replayable_manifest()?;
    let mut excluded = exclusions(engine.store())?;
    excluded.retain(|path, hash| wanted.get(path) == Some(hash) && !actual.contains_key(path));
    let mut expected = wanted.clone();
    expected.retain(|path, _| !excluded.contains_key(path));
    let diff = changes::diff_tree_maps(&actual, &expected);
    let mut paths: Vec<_> = diff
        .deleted
        .into_iter()
        .chain(diff.added)
        .chain(diff.modified)
        .collect();
    let mut plan = pending(engine.store())?
        .filter(|p| p.target_commit == target)
        .unwrap_or_default();
    plan.target_commit = target.to_owned();
    plan.remaining = paths.len();
    plan.failures.retain(|path, _| paths.contains(path));
    // A repeatedly failing path must not starve the rest of a chunked plan.
    paths.sort_by_key(|path| plan.failures.contains_key(path));
    let mut start = kg::WriteBatch::new();
    start.set_meta(CATCH_UP_META_KEY, serde_json::to_string(&plan)?);
    start.set_meta(kg::META_GRAPH_STALE, "true");
    start.set_meta("snapshot_kind", "pending");
    engine.store().write_batch(&start)?;
    for path in paths.iter().take(limit.max(1)) {
        let result = (|| -> Result<()> {
            if let Some(hash) = wanted.get(path) {
                if let Some(source) = changes::committed_source(repo, hash)? {
                    engine.update_file_content(path, &source)?;
                } else {
                    engine.remove_file(path)?;
                    excluded.insert(path.clone(), hash.clone());
                    expected.remove(path);
                }
            } else {
                engine.remove_file(path)?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                plan.failures.remove(path);
                plan.remaining -= 1;
            }
            Err(error) => {
                plan.failures.insert(path.clone(), format!("{error:#}"));
            }
        }
    }
    let mut finish = kg::WriteBatch::new();
    if excluded.is_empty() {
        finish.remove_meta(EXCLUSIONS);
    } else {
        finish.set_meta(EXCLUSIONS, serde_json::to_string(&excluded)?);
        eprintln!(
            "warning: knowledge graph skipped {} non-UTF-8 source file(s): {}",
            excluded.len(),
            excluded.keys().cloned().collect::<Vec<_>>().join(", ")
        );
    }
    if plan.remaining == 0 {
        anyhow::ensure!(
            engine.store().replayable_manifest()? == expected,
            "graph does not match the committed file manifest; run `rusty graph rebuild`"
        );
        finish.set_meta(kg::META_LAST_COMMIT, target);
        finish.set_meta(kg::META_REPO_NAME, engine.repo_name());
        finish.set_meta("snapshot_kind", "committed");
        finish.set_meta(
            kg::META_GRAPH_STALE,
            if excluded.is_empty() { "false" } else { "true" },
        );
        finish.remove_meta(CATCH_UP_META_KEY);
    } else {
        finish.set_meta(CATCH_UP_META_KEY, serde_json::to_string(&plan)?);
    }
    engine.store().write_batch(&finish)?;
    if !plan.failures.is_empty() {
        let messages = plan
            .failures
            .iter()
            .map(|(path, error)| format!("{path}: {error}"))
            .collect::<Vec<_>>()
            .join("; ");
        anyhow::bail!(
            "graph has {} failed path(s): {messages}",
            plan.failures.len()
        );
    }
    if plan.remaining > 0 {
        eprintln!(
            "knowledge graph: {} path(s) pending; run `rusty graph hook` to resume",
            plan.remaining
        );
    }
    Ok(())
}

/// Apply the files changed by a commit, then advance the `last_commit` cursor.
pub fn on_commit(repo_path: &Path, commit_hash: &str, config: &KgConfig) -> Result<()> {
    if !config.enabled {
        return Ok(());
    }

    guarded("commit", config.required, || {
        reconcile_to_commit(repo_path, commit_hash, kg::HookEvent::PostCommit, config)
    })
    .map(|_| ())
}

/// Apply the tree difference after checkout has restored files and moved HEAD.
pub fn on_checkout(
    repo_path: &Path,
    _old_head: Option<&str>,
    target_hash: &str,
    config: &KgConfig,
) -> Result<()> {
    if !config.enabled {
        return Ok(());
    }

    guarded("checkout", config.required, || {
        reconcile_to_commit(repo_path, target_hash, kg::HookEvent::PostCheckout, config)
    })
    .map(|_| ())
}

/// Reconcile the knowledge graph after `reset` or `recover reset` moves HEAD.
pub fn on_reset(repo_path: &Path, target_hash: Option<&str>, config: &KgConfig) -> Result<()> {
    if !config.enabled {
        return Ok(());
    }

    let Some(target_hash) = target_hash else {
        return Ok(());
    };

    guarded("reset", config.required, || {
        reconcile_to_commit(repo_path, target_hash, kg::HookEvent::PostCheckout, config)
    })
    .map(|_| ())
}

/// Reconcile the knowledge graph after a rebase finishes, aborts, or
/// fast-forwards HEAD to `target_hash`.
pub fn on_rebase(repo_path: &Path, target_hash: &str, config: &KgConfig) -> Result<()> {
    if !config.enabled {
        return Ok(());
    }

    guarded("rebase", config.required, || {
        reconcile_to_commit(repo_path, target_hash, kg::HookEvent::PostRebase, config)
    })
    .map(|_| ())
}

/// Reconcile the knowledge graph after a cherry-pick advances HEAD.
///
/// Exposed now so a future cherry-pick command cannot bypass
/// [`reconcile_to_commit`].
#[allow(dead_code)]
pub fn on_cherry_pick(repo_path: &Path, target_hash: &str, config: &KgConfig) -> Result<()> {
    if !config.enabled {
        return Ok(());
    }

    guarded("cherry-pick", config.required, || {
        reconcile_to_commit(
            repo_path,
            target_hash,
            kg::HookEvent::PostCherryPick,
            config,
        )
    })
    .map(|_| ())
}

/// Reconcile the knowledge graph for a tag target commit.
///
/// Tags may be created without moving HEAD; the target tree still needs the
/// same cursor reconciliation so a later checkout or commit starts from a
/// verified graph state.
#[allow(dead_code)]
pub fn on_tag(repo_path: &Path, target_hash: &str, config: &KgConfig) -> Result<()> {
    if !config.enabled {
        return Ok(());
    }

    guarded("tag", config.required, || {
        reconcile_to_commit(repo_path, target_hash, kg::HookEvent::PostTag, config)
    })
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Index;
    use crate::objects::hash_objects;
    use std::fs;
    use tempfile::tempdir;

    fn write_and_stage(repo_root: &Path, repo_path: &Path, rel: &str, content: &str) {
        let full = repo_root.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&full, content).unwrap();

        let hash = hash_objects(&full, repo_path).unwrap();
        let mut index = Index::load(repo_path).unwrap();
        index.add(rel.to_string(), hash);
        index.save(repo_path).unwrap();
    }

    fn engine(repo_root: &Path, config: &KgConfig) -> kg::Engine {
        open_engine(repo_root, config).unwrap()
    }

    fn has_symbol(engine: &kg::Engine, file: &str, name: &str) -> bool {
        engine
            .graph()
            .unwrap()
            .find_nodes_by_file(file)
            .iter()
            .any(|index| {
                engine
                    .graph()
                    .unwrap()
                    .get_node(*index)
                    .is_some_and(|node| node.name() == name)
            })
    }

    #[test]
    fn guarded_warns_and_continues_by_default() {
        let result: Result<Option<()>> = guarded("commit", false, || Err(anyhow!("boom")));
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn guarded_returns_error_when_required() {
        let result: Result<Option<()>> = guarded("commit", true, || Err(anyhow!("boom")));
        let error = result.unwrap_err();
        assert!(error.to_string().contains("knowledge graph commit failed"));
    }

    #[test]
    fn guarded_catches_panics() {
        let result: Result<Option<()>> = guarded("checkout", true, || panic!("kaboom"));
        let error = result.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("knowledge graph checkout failed")
        );
    }

    #[test]
    fn init_creates_store_and_manifest() {
        let dir = tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();

        assert!(repo_path.join("kg").join("manifest.json").is_file());
        assert!(repo_path.join("kg").join("graph.redb").is_file());
    }

    #[test]
    fn commit_indexes_new_files_and_advances_cursor() {
        let dir = tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();
        write_and_stage(dir.path(), &repo_path, "lib.rs", "pub fn save() {}\n");

        let commit = crate::commit::create_commit(&repo_path, "initial".to_string()).unwrap();

        let config = KgConfig::default();
        let engine = engine(dir.path(), &config);
        assert!(has_symbol(&engine, "lib.rs", "save"));
        assert_eq!(
            engine.store().last_commit().unwrap().as_deref(),
            Some(commit.as_str())
        );
    }

    #[test]
    fn checkout_moves_graph_to_the_target_tree() {
        let dir = tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();

        write_and_stage(dir.path(), &repo_path, "a.rs", "pub fn alpha() {}\n");
        let first = crate::commit::create_commit(&repo_path, "first".to_string()).unwrap();
        fs::write(repo_path.join("refs").join("heads").join("feature"), &first).unwrap();

        write_and_stage(dir.path(), &repo_path, "a.rs", "pub fn beta() {}\n");
        write_and_stage(dir.path(), &repo_path, "b.rs", "pub fn extra() {}\n");
        crate::commit::create_commit(&repo_path, "second".to_string()).unwrap();

        let config = KgConfig::default();
        {
            let engine = engine(dir.path(), &config);
            assert!(
                !engine
                    .graph()
                    .unwrap()
                    .find_nodes_by_file("b.rs")
                    .is_empty()
            );
        }

        crate::checkout::checkout(&repo_path, "feature").unwrap();

        let engine = engine(dir.path(), &config);
        assert!(
            engine
                .graph()
                .unwrap()
                .find_nodes_by_file("b.rs")
                .is_empty()
        );
        assert!(has_symbol(&engine, "a.rs", "alpha"));
        assert!(!has_symbol(&engine, "a.rs", "beta"));
        assert_eq!(
            engine.store().last_commit().unwrap().as_deref(),
            Some(first.as_str())
        );
    }

    #[test]
    fn empty_diff_recovers_drifted_manifest_before_stamping() {
        let dir = tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();
        write_and_stage(dir.path(), &repo_path, "a.rs", "pub fn alpha() {}\n");
        let first = crate::commit::create_commit(&repo_path, "first".to_string()).unwrap();

        // Drift the graph store directly while leaving last_commit at `first`.
        let config = KgConfig::default();
        {
            fs::write(dir.path().join("a.rs"), "pub fn drifted() {}\n").unwrap();
            let mut eng = open_engine(dir.path(), &config).unwrap();
            eng.update_file("a.rs").unwrap();
            assert!(has_symbol(&eng, "a.rs", "drifted"));
            assert!(!has_symbol(&eng, "a.rs", "alpha"));
        }

        // Even a dirty working tree must not enter an empty-diff commit.
        fs::write(dir.path().join("a.rs"), "pub fn dirty() {}\n").unwrap();
        let first_commit = crate::commit::get_commit(&repo_path, &first).unwrap();
        let empty_commit = crate::commit::Commit {
            tree: first_commit.tree,
            message: "empty".to_string(),
            parents: vec![first.clone()],
        };
        let data = serde_json::to_vec(&empty_commit).unwrap();
        let empty_hash = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&data));
        fs::write(
            repo_path.join("objects").join("commits").join(&empty_hash),
            data,
        )
        .unwrap();

        reconcile_to_commit(&repo_path, &empty_hash, kg::HookEvent::PostCommit, &config).unwrap();

        let eng = engine(dir.path(), &config);
        assert!(has_symbol(&eng, "a.rs", "alpha"));
        assert!(!has_symbol(&eng, "a.rs", "drifted"));
        assert!(!has_symbol(&eng, "a.rs", "dirty"));
        assert_eq!(
            eng.store().last_commit().unwrap().as_deref(),
            Some(empty_hash.as_str())
        );
        assert!(!eng.store().is_stale().unwrap());
    }

    #[test]
    fn non_utf8_commit_marks_stale_and_advances_cursor() {
        let dir = tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();
        write_and_stage(dir.path(), &repo_path, "good.rs", "pub fn ok() {}\n");
        let first = crate::commit::create_commit(&repo_path, "first".to_string()).unwrap();

        let bad = dir.path().join("bad.rs");
        fs::write(&bad, [0xff, 0xfe, 0xfd]).unwrap();
        let mut index = Index::load(&repo_path).unwrap();
        let hash = hash_objects(&bad, &repo_path).unwrap();
        index.add("bad.rs".to_string(), hash);
        index.save(&repo_path).unwrap();

        let second = crate::commit::create_commit(&repo_path, "add bad".to_string()).unwrap();
        assert_ne!(first, second);

        let config = KgConfig::default();
        let eng = engine(dir.path(), &config);
        assert_eq!(
            eng.store().last_commit().unwrap().as_deref(),
            Some(second.as_str())
        );
        assert!(eng.store().is_stale().unwrap());
    }

    #[test]
    fn on_init_respects_disabled_policy_inside_guarded() {
        let dir = tempdir().unwrap();
        let cfg = KgConfig {
            enabled: false,
            required: true,
            ..KgConfig::default()
        };
        on_init(dir.path(), &cfg).unwrap();
        assert!(!dir.path().join(".rusty").join("kg").exists());
    }

    #[test]
    fn rebase_cherry_pick_and_tag_hooks_reconcile_to_target_commit() {
        let dir = tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();
        write_and_stage(dir.path(), &repo_path, "a.rs", "pub fn alpha() {}\n");
        let first = crate::commit::create_commit(&repo_path, "first".to_string()).unwrap();

        // Simulate a VCS operation that creates a commit without its own hook
        // firing, so each explicit hook below must reconcile from `first`.
        fs::write(
            repo_path.join("config"),
            "{\n    \"remotes\": {},\n    \"kg\": {\"enabled\": false}\n}\n",
        )
        .unwrap();
        write_and_stage(dir.path(), &repo_path, "a.rs", "pub fn beta() {}\n");
        write_and_stage(dir.path(), &repo_path, "b.rs", "pub fn extra() {}\n");
        let second = crate::commit::create_commit(&repo_path, "second".to_string()).unwrap();
        fs::write(repo_path.join("config"), "{\n    \"remotes\": {}\n}\n").unwrap();

        type Hook = fn(&Path, &str, &KgConfig) -> Result<()>;
        let config = KgConfig::default();
        for (label, hook) in [
            ("rebase", on_rebase as Hook),
            ("cherry-pick", on_cherry_pick as Hook),
            ("tag", on_tag as Hook),
        ] {
            // Move the graph back to the first commit, as if no hook had run
            // yet for `second`.
            on_checkout(&repo_path, Some(&second), &first, &config).unwrap();
            {
                let eng = engine(dir.path(), &config);
                assert!(has_symbol(&eng, "a.rs", "alpha"), "{label} setup");
                assert!(!has_symbol(&eng, "a.rs", "beta"), "{label} setup");
                assert!(
                    eng.graph().unwrap().find_nodes_by_file("b.rs").is_empty(),
                    "{label} setup"
                );
                assert_eq!(
                    eng.store().last_commit().unwrap().as_deref(),
                    Some(first.as_str()),
                    "{label} setup"
                );
            }

            hook(&repo_path, &second, &config).unwrap();

            let eng = engine(dir.path(), &config);
            assert!(has_symbol(&eng, "a.rs", "beta"), "{label} updated a.rs");
            assert!(!has_symbol(&eng, "a.rs", "alpha"), "{label} removed alpha");
            assert!(has_symbol(&eng, "b.rs", "extra"), "{label} added b.rs");
            assert_eq!(
                eng.store().last_commit().unwrap().as_deref(),
                Some(second.as_str()),
                "{label} cursor"
            );
            assert!(!eng.store().is_stale().unwrap(), "{label} stale");
        }
    }

    fn graph_snapshot(engine: &kg::Engine) -> (Vec<String>, Vec<String>) {
        let (mut nodes, mut edges) = engine.store().load_all().unwrap();
        nodes.sort_by(|left, right| left.uri().as_str().cmp(right.uri().as_str()));
        edges.sort_by(|left, right| {
            (
                left.source_uri().as_str(),
                left.kind().as_str(),
                left.target_uri().as_str(),
            )
                .cmp(&(
                    right.source_uri().as_str(),
                    right.kind().as_str(),
                    right.target_uri().as_str(),
                ))
        });
        (
            nodes
                .iter()
                .map(|node| serde_json::to_string(node).unwrap())
                .collect(),
            edges
                .iter()
                .map(|edge| serde_json::to_string(edge).unwrap())
                .collect(),
        )
    }

    fn write_disabled_config(repo_path: &Path) {
        fs::write(
            repo_path.join("config"),
            "{\n    \"remotes\": {},\n    \"kg\": {\"enabled\": false}\n}\n",
        )
        .unwrap();
    }

    fn restore_enabled_config(repo_path: &Path) {
        fs::write(repo_path.join("config"), "{\n    \"remotes\": {}\n}\n").unwrap();
    }

    fn create_gap_repo(
        new_files: usize,
    ) -> (tempfile::TempDir, std::path::PathBuf, String, String) {
        let dir = tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();
        write_and_stage(dir.path(), &repo_path, "src/base.rs", "pub fn alpha() {}\n");
        write_and_stage(dir.path(), &repo_path, "obsolete.rs", "pub fn old() {}\n");
        let first = crate::commit::create_commit(&repo_path, "first".to_string()).unwrap();

        write_disabled_config(&repo_path);
        std::fs::remove_file(dir.path().join("obsolete.rs")).unwrap();
        let mut index = Index::load(&repo_path).unwrap();
        index.remove("obsolete.rs");
        index.save(&repo_path).unwrap();
        write_and_stage(dir.path(), &repo_path, "src/base.rs", "pub fn beta() {}\n");
        for file_index in 0..new_files {
            write_and_stage(
                dir.path(),
                &repo_path,
                &format!("src/new_{file_index:02}.rs"),
                &format!("pub fn fresh_{file_index}() {{}}\n"),
            );
        }
        let second = crate::commit::create_commit(&repo_path, "second".to_string()).unwrap();
        restore_enabled_config(&repo_path);
        (dir, repo_path, first, second)
    }

    #[test]
    fn multi_commit_catch_up_is_bounded_resumable_and_matches_rebuild() {
        let (dir, repo_path, first, second) = create_gap_repo(6);
        let config = KgConfig::default();

        // First invocation applies only the first chunk and stays stale.
        reconcile_to_commit_with_limit(&repo_path, &second, kg::HookEvent::PostCommit, &config, 2)
            .unwrap();
        {
            let eng = engine(dir.path(), &config);
            assert_eq!(
                eng.store().last_commit().unwrap().as_deref(),
                Some(first.as_str())
            );
            assert!(eng.store().is_stale().unwrap());
            assert!(stale_sentinel_path(dir.path(), &config).is_file());
            assert!(eng.store().get_meta(CATCH_UP_META_KEY).unwrap().is_some());
            // Deletion and the first added file were applied; later files and
            // the modification are still pending.
            assert!(
                eng.graph()
                    .unwrap()
                    .find_nodes_by_file("obsolete.rs")
                    .is_empty()
            );
            assert!(has_symbol(&eng, "src/new_00.rs", "fresh_0"));
            assert!(
                eng.graph()
                    .unwrap()
                    .find_nodes_by_file("src/new_05.rs")
                    .is_empty()
            );
            assert!(has_symbol(&eng, "src/base.rs", "alpha"));
        }

        // Re-running the hook resumes the stored plan until it drains.
        let mut calls = 1;
        loop {
            let eng = engine(dir.path(), &config);
            let done = eng.store().get_meta(CATCH_UP_META_KEY).unwrap().is_none();
            drop(eng);
            if done {
                break;
            }
            calls += 1;
            assert!(calls < 20, "catch-up did not converge");
            reconcile_to_commit_with_limit(
                &repo_path,
                &second,
                kg::HookEvent::PostCommit,
                &config,
                2,
            )
            .unwrap();
        }
        assert!(calls > 2);

        let final_snapshot = {
            let mut eng = engine(dir.path(), &config);
            assert_eq!(
                eng.store().last_commit().unwrap().as_deref(),
                Some(second.as_str())
            );
            assert!(!eng.store().is_stale().unwrap());
            assert!(!stale_sentinel_path(dir.path(), &config).is_file());
            assert!(eng.store().get_meta(CATCH_UP_META_KEY).unwrap().is_none());
            assert!(has_symbol(&eng, "src/base.rs", "beta"));
            assert!(
                eng.graph()
                    .unwrap()
                    .find_nodes_by_file("obsolete.rs")
                    .is_empty()
            );
            for file_index in 0..6 {
                assert!(has_symbol(
                    &eng,
                    &format!("src/new_{file_index:02}.rs"),
                    &format!("fresh_{file_index}")
                ));
            }
            let snapshot = graph_snapshot(&eng);
            // A full rebuild from the same working tree must produce the same
            // persisted graph as the resumed multi-chunk catch-up.
            eng.index_repository().unwrap();
            let rebuilt = graph_snapshot(&eng);
            assert_eq!(snapshot, rebuilt);
            snapshot
        };
        assert!(!final_snapshot.0.is_empty());
        assert!(!final_snapshot.1.is_empty());
    }

    #[test]
    fn chunked_catch_up_advances_cursor_and_stays_stale_for_non_utf8() {
        let dir = tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();
        write_and_stage(dir.path(), &repo_path, "src/base.rs", "pub fn alpha() {}\n");
        let first = crate::commit::create_commit(&repo_path, "first".to_string()).unwrap();

        write_disabled_config(&repo_path);
        write_and_stage(dir.path(), &repo_path, "src/base.rs", "pub fn beta() {}\n");
        for file_index in 0..4 {
            write_and_stage(
                dir.path(),
                &repo_path,
                &format!("src/new_{file_index:02}.rs"),
                &format!("pub fn fresh_{file_index}() {{}}\n"),
            );
        }
        let bad = dir.path().join("src").join("bad.rs");
        fs::write(&bad, [0xff, 0xfe, 0xfd]).unwrap();
        let mut index = Index::load(&repo_path).unwrap();
        let bad_hash = hash_objects(&bad, &repo_path).unwrap();
        index.add("src/bad.rs".to_string(), bad_hash);
        index.save(&repo_path).unwrap();
        let second = crate::commit::create_commit(&repo_path, "second".to_string()).unwrap();
        restore_enabled_config(&repo_path);

        let config = KgConfig::default();
        for _ in 0..20 {
            reconcile_to_commit_with_limit(
                &repo_path,
                &second,
                kg::HookEvent::PostCommit,
                &config,
                2,
            )
            .unwrap();
            let eng = engine(dir.path(), &config);
            if eng.store().last_commit().unwrap().as_deref() == Some(second.as_str()) {
                assert!(eng.store().is_stale().unwrap());
                assert!(eng.store().get_meta(CATCH_UP_META_KEY).unwrap().is_none());
                assert!(has_symbol(&eng, "src/base.rs", "beta"));
                assert!(has_symbol(&eng, "src/new_03.rs", "fresh_3"));
                break;
            }
            assert_eq!(
                eng.store().last_commit().unwrap().as_deref(),
                Some(first.as_str())
            );
            assert!(eng.store().is_stale().unwrap());
        }
        let eng = engine(dir.path(), &config);
        assert_eq!(
            eng.store().last_commit().unwrap().as_deref(),
            Some(second.as_str())
        );
        assert!(eng.store().is_stale().unwrap());
        assert!(stale_sentinel_path(dir.path(), &config).is_file());
    }

    #[test]
    fn switching_targets_drops_partial_additions_and_relinks_late_definitions() {
        let dir = tempdir().unwrap();
        let repo = crate::repository::init_at(dir.path()).unwrap();
        let config = KgConfig::default();
        write_and_stage(dir.path(), &repo, "main.rs", "fn caller() { later(); }\n");
        let a = crate::commit::create_commit(&repo, "A".into()).unwrap();
        write_disabled_config(&repo);
        for n in 0..64 {
            write_and_stage(
                dir.path(),
                &repo,
                &format!("b{n:02}.rs"),
                &format!("fn b{n}() {{}}\n"),
            );
        }
        write_and_stage(dir.path(), &repo, "z.rs", "pub fn later() {}\n");
        let b = crate::commit::create_commit(&repo, "B".into()).unwrap();
        let event = kg::HookEvent::PostCheckout;
        reconcile_to_commit(&repo, &b, event, &config).unwrap();
        {
            let e = engine(dir.path(), &config);
            assert_eq!(e.store().last_commit().unwrap(), Some(a));
            assert_eq!(e.store().verify().unwrap().files, 65);
            assert_eq!(pending(e.store()).unwrap().unwrap().remaining, 1);
        }
        let mut index = Index::load(&repo).unwrap();
        for path in (0..64)
            .map(|n| format!("b{n:02}.rs"))
            .chain(["z.rs".into()])
        {
            index.remove(&path);
            fs::remove_file(dir.path().join(path)).unwrap();
        }
        index.save(&repo).unwrap();
        write_and_stage(dir.path(), &repo, "main.rs", "fn current() { later(); }\n");
        let c = crate::commit::create_commit(&repo, "C".into()).unwrap();
        restore_enabled_config(&repo);
        reconcile_to_commit(&repo, &c, event, &config).unwrap();
        reconcile_to_commit(&repo, &c, event, &config).unwrap();
        let snapshot = {
            let e = engine(dir.path(), &config);
            assert!(fresh(&repo, &config, e.store(), Some(&c)).unwrap());
            assert_eq!(e.store().verify().unwrap().files, 1);
            graph_snapshot(&e)
        };
        let mut e = engine(dir.path(), &config);
        e.index_repository().unwrap();
        assert_eq!(snapshot, graph_snapshot(&e));
        drop(e);

        // The unchanged caller precedes its definition by a whole hook run.
        reconcile_to_commit(&repo, &b, event, &config).unwrap();
        reconcile_to_commit(&repo, &b, event, &config).unwrap();
        let e = engine(dir.path(), &config);
        assert_eq!(e.store().last_commit().unwrap(), Some(b));
        assert!(
            e.query()
                .callchain("caller", "later", Default::default())
                .unwrap()
                .paths
                .len()
                > 0
        );
    }

    #[test]
    fn failures_survive_reopen_and_retry_without_repeating_vcs_work() {
        let (dir, repo, first, target) = create_gap_repo(2);
        let commit = crate::commit::get_commit(&repo, &target).unwrap();
        let files = crate::tree::load_tree_files(&repo, &commit.tree).unwrap();
        let blob = crate::state::worktree::blob_path(&repo, &files["src/new_00.rs"]).unwrap();
        let bytes = fs::read(&blob).unwrap();
        fs::remove_file(&blob).unwrap();
        let mut config = KgConfig::default();
        on_commit(&repo, &target, &config).unwrap();
        {
            let e = engine(dir.path(), &config);
            assert!(has_symbol(&e, "src/new_01.rs", "fresh_1"));
            assert_eq!(e.store().last_commit().unwrap(), Some(first));
            assert!(
                pending(e.store()).unwrap().unwrap().failures["src/new_00.rs"]
                    .contains("Missing blob")
            );
        }
        config.required = true;
        let err = on_commit(&repo, &target, &config).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("VCS operation completed")
                && text.contains("src/new_00.rs")
                && text.contains("rusty graph hook"),
            "{text}"
        );
        fs::write(blob, bytes).unwrap();
        on_commit(&repo, &target, &config).unwrap();
        let e = engine(dir.path(), &config);
        assert!(fresh(&repo, &config, e.store(), Some(&target)).unwrap());
        assert_eq!(
            crate::repository::get_head_commit(&repo).unwrap(),
            Some(target)
        );
    }

    #[test]
    fn new_vcs_hooks_respect_disabled_and_required_policy() {
        let dir = tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();
        let disabled = KgConfig {
            enabled: false,
            required: true,
            ..KgConfig::default()
        };
        on_rebase(&repo_path, "missing", &disabled).unwrap();
        on_cherry_pick(&repo_path, "missing", &disabled).unwrap();
        on_tag(&repo_path, "missing", &disabled).unwrap();

        let required = KgConfig {
            enabled: true,
            required: true,
            ..KgConfig::default()
        };
        let error = on_cherry_pick(&repo_path, "missing", &required).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("knowledge graph cherry-pick failed")
        );
        let error = on_tag(&repo_path, "missing", &required).unwrap_err();
        assert!(error.to_string().contains("knowledge graph tag failed"));
    }
}
