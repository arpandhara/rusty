//! Integration tests for the Rusty knowledge-graph integration.
//!
//! These tests drive the installed `rusty` binary via `env!("CARGO_BIN_EXE_rusty")`
//! and assert graph state through the `kg` library. Graph-specific tests are
//! gated on the `knowledge-graph` feature; under `--no-default-features` a
//! small VCS-only test still runs.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use tempfile::TempDir;

const RUSTY: &str = env!("CARGO_BIN_EXE_rusty");
const STORE_DIR: &str = ".rusty/kg";

fn run_rusty(repo: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(RUSTY);
    cmd.current_dir(repo);
    cmd.args(args);
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd
}

fn run_rusty_output(repo: &Path, args: &[&str]) -> std::process::Output {
    run_rusty(repo, args).output().expect("failed to run rusty")
}

fn run_rusty_output_with_env(
    repo: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> std::process::Output {
    let mut cmd = run_rusty(repo, args);
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.output().expect("failed to run rusty")
}

fn assert_rusty_ok(repo: &Path, args: &[&str], label: &str) {
    let out = run_rusty_output(repo, args);
    assert!(
        out.status.success(),
        "{label} failed (exit {}):\nstdout: {}\nstderr: {}",
        out.status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "-".to_string()),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn assert_rusty_err_output(out: &std::process::Output, label: &str) {
    assert!(
        !out.status.success(),
        "{label} unexpectedly succeeded (exit {:?}):\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn write_file(repo: &Path, rel: &str, content: &str) {
    let full = repo.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut f = fs::File::create(&full).unwrap();
    f.write_all(content.as_bytes()).unwrap();
}

fn init_repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    assert_rusty_ok(dir.path(), &["init"], "rusty init");
    dir
}

fn add_file(repo: &Path, rel: &str) {
    assert_rusty_ok(repo, &["add", rel], &format!("rusty add {rel}"));
}

fn commit(repo: &Path, msg: &str) {
    assert_rusty_ok(
        repo,
        &["commit", "--message", msg],
        &format!("rusty commit {msg}"),
    );
}

fn branch(repo: &Path, name: &str) {
    assert_rusty_ok(repo, &["branch", name], &format!("rusty branch {name}"));
}

fn checkout(repo: &Path, branch: &str) {
    assert_rusty_ok(
        repo,
        &["checkout", branch],
        &format!("rusty checkout {branch}"),
    );
}

/// Writes `.rusty/config` with an optional `kg` object.
fn set_kg_config(repo: &Path, kg: Option<&str>) {
    let config = match kg {
        Some(kg_json) => format!("{{\n    \"remotes\": {{}},\n    \"kg\": {kg_json}\n}}\n"),
        None => "{\n    \"remotes\": {}\n}\n".to_string(),
    };
    fs::write(repo.join(".rusty").join("config"), config).unwrap();
}

// ---------------------------------------------------------------------------
// VCS-only test that runs without the knowledge-graph feature. Verifies that
// init/add/commit/checkout work and that `.rusty/kg` is not created.
#[cfg(not(feature = "knowledge-graph"))]
#[test]
fn vcs_commands_work_without_graph() {
    let repo = init_repo();
    write_file(repo.path(), "src/lib.rs", "pub fn save() {}\n");
    add_file(repo.path(), "src/lib.rs");
    commit(repo.path(), "initial");

    branch(repo.path(), "feature");
    checkout(repo.path(), "feature");
    write_file(repo.path(), "src/lib.rs", "pub fn save(x: u32) {}\n");
    add_file(repo.path(), "src/lib.rs");
    commit(repo.path(), "feature change");
    checkout(repo.path(), "main");

    // VCS commands succeeded; graph store should not exist without the feature.
    assert!(!repo.path().join(STORE_DIR).is_dir());
}

// ---------------------------------------------------------------------------
// Without the feature, every `rusty graph` subcommand degrades to a clear
// "unavailable" error instead of panicking or silently doing nothing.
#[cfg(not(feature = "knowledge-graph"))]
#[test]
fn graph_commands_report_unavailable_without_feature() {
    let repo = init_repo();

    // `status` is informational: it reports the missing feature on stdout and
    // succeeds. Every mutating/querying subcommand fails with the same message.
    let status = run_rusty_output(repo.path(), &["graph", "status"]);
    assert!(
        status.status.success(),
        "graph status should succeed without the feature"
    );
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("unavailable in this build"),
        "graph status should report the feature as unavailable"
    );

    let cases: &[&[&str]] = &[
        &["graph", "init"],
        &["graph", "index"],
        &["graph", "update", "src/lib.rs"],
        &["graph", "remove", "src/lib.rs"],
        &["graph", "hook"],
        &["graph", "query", "overview"],
        &["graph", "export"],
        &["graph", "bench"],
    ];

    for args in cases {
        let out = run_rusty_output(repo.path(), args);
        assert_rusty_err_output(&out, &format!("rusty {}", args.join(" ")));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("unavailable in this build"),
            "`rusty {}` should report the feature as unavailable, got: {stderr}",
            args.join(" ")
        );
    }
}

// ---------------------------------------------------------------------------
// Graph-backed tests. Require the `knowledge-graph` feature.
#[cfg(feature = "knowledge-graph")]
mod graph_tests {
    use super::*;
    use std::path::PathBuf;

    use kg::{Engine, EngineConfig, status_kg_repository_with_store};

    fn graph_status(repo: &Path) -> serde_json::Value {
        let out = run_rusty_output(repo, &["graph", "status", "--json"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn mcp_stale(repo: &Path) -> bool {
        use std::io::Write;
        let mut child = run_rusty(repo, &["graph", "mcp"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let request = serde_json::json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{
                "_meta":{"io.modelcontextprotocol/protocolVersion":kg::mcp::MODERN_PROTOCOL_VERSION,
                         "io.modelcontextprotocol/clientCapabilities":{}},
                "name":"kg_get_overview","arguments":{"format":"json"}
            }
        });
        writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let response: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        response["result"]["structuredContent"]["stale"]
            .as_bool()
            .unwrap_or_else(|| panic!("{response}"))
    }

    #[test]
    fn graph_maintenance_preserves_corrupt_original_and_verifies_recovery() {
        let repo = super::init_repo();
        let root = repo.path();
        write_file(root, "lib.rs", "pub fn committed() {}\n");
        add_file(root, "lib.rs");
        commit(root, "initial");
        let path = root.join(STORE_DIR).join("graph.redb");
        assert_rusty_ok(root, &["graph", "verify"], "verify");
        assert_rusty_ok(root, &["graph", "backup"], "backup");
        let corrupt = b"not a redb database";
        fs::write(&path, corrupt).unwrap();
        assert!(
            !run_rusty_output(root, &["graph", "verify"])
                .status
                .success()
        );
        assert_eq!(fs::read(&path).unwrap(), corrupt);
        write_file(root, "lib.rs", "pub fn dirty() {}\n");
        assert_rusty_ok(root, &["graph", "rebuild"], "committed rebuild");
        assert_eq!(fs::read(path.with_extension("redb.bak")).unwrap(), corrupt);
        assert!(graph_has_symbol(root, "lib.rs", "committed"));
        assert!(!graph_has_symbol(root, "lib.rs", "dirty"));
        assert_rusty_ok(root, &["graph", "verify"], "verify replacement");
        fs::write(&path, corrupt).unwrap();
        assert_rusty_ok(root, &["graph", "recover"], "recover backup");
        assert_rusty_ok(root, &["graph", "verify"], "verify recovered");
        let good = fs::read(&path).unwrap();
        fs::write(path.with_extension("redb.backup"), corrupt).unwrap();
        assert!(
            !run_rusty_output(root, &["graph", "recover"])
                .status
                .success()
        );
        assert_eq!(fs::read(&path).unwrap(), good);
    }

    #[test]
    fn manual_hooks_distinguish_worktree_from_committed_blobs_and_reset_policy() {
        let repo = super::init_repo();
        let root = repo.path();
        write_file(root, "lib.rs", "fn first() {}\n");
        add_file(root, "lib.rs");
        commit(root, "first");
        write_file(root, "lib.rs", "fn second() {}\n");
        add_file(root, "lib.rs");
        assert_rusty_ok(root, &["--no-graph", "commit", "-m", "second"], "skip hook");
        assert_eq!(graph_status(root)["stale"], true);
        assert!(mcp_stale(root));
        write_file(root, "lib.rs", "fn dirty() {}\n");
        write_file(root, ".kgignore", "lib.rs\n");
        assert_rusty_ok(root, &["graph", "hook"], "sync HEAD");
        assert!(graph_has_symbol(root, "lib.rs", "second"));
        assert_eq!(graph_status(root)["stale"], false);
        assert!(!mcp_stale(root));
        fs::remove_file(root.join(".kgignore")).unwrap();
        for args in [
            &["graph", "hook", "--file", "lib.rs"][..],
            &["graph", "index"],
        ] {
            assert_rusty_ok(root, args, "worktree");
            assert!(graph_has_symbol(root, "lib.rs", "dirty"));
            let status = graph_status(root);
            assert_eq!(status["snapshot_kind"], "worktree");
            assert_eq!(status["stale"], true);
            assert!(mcp_stale(root));
            assert!(status["last_commit"].is_null());
            assert_rusty_ok(root, &["graph", "hook"], "reconcile from disk drift");
            assert!(graph_has_symbol(root, "lib.rs", "second"));
        }
        assert_rusty_ok(
            root,
            &["--no-graph", "reset", "--hard", "HEAD~1", "--yes"],
            "skip reset hook",
        );
        assert_eq!(graph_status(root)["stale"], true);
        assert!(graph_has_symbol(root, "lib.rs", "second"));
    }

    #[test]
    fn invalid_blob_removes_symbols_and_exclusion_survives_until_fixed_or_deleted() {
        let repo = super::init_repo();
        let root = repo.path();
        write_file(root, "lib.rs", "fn old() {}\n");
        add_file(root, "lib.rs");
        commit(root, "initial");
        for deleting in [false, true] {
            fs::write(root.join("lib.rs"), [0xff, 0xfe]).unwrap();
            add_file(root, "lib.rs");
            commit(root, "binary source");
            assert!(!graph_has_symbol(root, "lib.rs", "old"));
            let excluded = graph_status(root)["excluded_blobs"]["lib.rs"].clone();
            assert_eq!(excluded.as_str().unwrap().len(), 64);
            write_file(
                root,
                "other.rs",
                if deleting {
                    "fn other() {}\n"
                } else {
                    "fn extra() {}\n"
                },
            );
            add_file(root, "other.rs");
            commit(root, "unrelated");
            let status = graph_status(root);
            assert_eq!(status["excluded_blobs"]["lib.rs"], excluded);
            assert_eq!(status["stale"], true);
            assert_eq!(status["pending_paths"], 0);
            assert_eq!(status["last_commit"], status["head"]);
            assert!(
                !run_rusty_output(root, &["graph", "verify"])
                    .status
                    .success()
            );
            if deleting {
                assert_rusty_ok(root, &["rm", "--cached", "lib.rs"], "remove excluded path");
            } else {
                write_file(root, "lib.rs", "fn old() {}\n");
                add_file(root, "lib.rs");
            }
            commit(root, "resolve");
            assert_eq!(graph_status(root)["stale"], false);
            assert_eq!(graph_has_symbol(root, "lib.rs", "old"), !deleting);
        }
    }

    /// The graph store is active at `.rusty/kg`.
    fn graph_active(repo: &Path) {
        match status_kg_repository_with_store(repo, Some(Path::new(STORE_DIR))) {
            Ok(kg::StatusOutcome::Active { kg_dir, .. }) => {
                assert!(kg_dir.join("manifest.json").is_file());
                assert!(kg_dir.join("graph.redb").is_file());
            }
            other => panic!("expected active graph, got {other:?}"),
        }
    }

    /// Returns the `last_commit` recorded by the graph, if any.
    fn last_commit(repo: &Path) -> Option<String> {
        let engine = Engine::open_with_config(
            repo,
            EngineConfig {
                store_dir: PathBuf::from(STORE_DIR),
                ..EngineConfig::default()
            },
        )
        .unwrap();
        engine.store().last_commit().unwrap()
    }

    /// True when the graph contains a node with the given name in the given file.
    fn graph_has_symbol(repo: &Path, file: &str, name: &str) -> bool {
        let engine = Engine::open_with_config(
            repo,
            EngineConfig {
                store_dir: PathBuf::from(STORE_DIR),
                ..EngineConfig::default()
            },
        )
        .unwrap();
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
                    .is_some_and(|n| n.name() == name)
            })
    }

    #[test]
    fn init_creates_store_when_feature_enabled() {
        let repo = super::init_repo();
        graph_active(repo.path());
    }

    #[test]
    fn init_respects_no_graph_flag() {
        let dir = TempDir::new().unwrap();
        assert_rusty_ok(dir.path(), &["--no-graph", "init"], "init --no-graph");
        assert!(
            !dir.path().join(STORE_DIR).exists(),
            "--no-graph init must not create the store"
        );
    }

    #[test]
    fn init_honors_store_dir_env() {
        let dir = TempDir::new().unwrap();
        let out = run_rusty_output_with_env(
            dir.path(),
            &["init"],
            &[("RUSTY_KG_STORE_DIR", ".rusty/alt")],
        );
        assert!(
            out.status.success(),
            "init failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            dir.path()
                .join(".rusty")
                .join("alt")
                .join("graph.redb")
                .is_file()
        );
        assert!(!dir.path().join(STORE_DIR).exists());
    }

    #[test]
    fn commit_indexes_changed_files_and_records_last_commit() {
        let repo = super::init_repo();
        write_file(repo.path(), "src/lib.rs", "pub fn save() {}\n");
        write_file(repo.path(), "src/main.rs", "pub fn run() { save(); }\n");
        add_file(repo.path(), "src/lib.rs");
        add_file(repo.path(), "src/main.rs");
        commit(repo.path(), "initial");

        graph_active(repo.path());
        let lc = last_commit(repo.path()).expect("last_commit recorded");
        assert!(!lc.is_empty());
        assert!(graph_has_symbol(repo.path(), "src/lib.rs", "save"));
        assert!(graph_has_symbol(repo.path(), "src/main.rs", "run"));
    }

    #[test]
    fn second_commit_updates_only_changed_file() {
        let repo = super::init_repo();
        write_file(
            repo.path(),
            "src/lib.rs",
            "pub fn save() {}\npub fn load() {}\n",
        );
        write_file(repo.path(), "src/main.rs", "pub fn run() { save(); }\n");
        add_file(repo.path(), "src/lib.rs");
        add_file(repo.path(), "src/main.rs");
        commit(repo.path(), "initial");

        let first = last_commit(repo.path()).unwrap();

        // Change only main.rs; lib.rs must remain unchanged.
        write_file(
            repo.path(),
            "src/main.rs",
            "pub fn run() { save(); extra(); }\n",
        );
        add_file(repo.path(), "src/main.rs");
        commit(repo.path(), "change main");

        let second = last_commit(repo.path()).unwrap();
        assert_ne!(first, second);
        assert!(graph_has_symbol(repo.path(), "src/lib.rs", "save"));
        assert!(graph_has_symbol(repo.path(), "src/lib.rs", "load"));
        assert!(graph_has_symbol(repo.path(), "src/main.rs", "run"));
    }

    #[test]
    fn checkout_moves_graph_to_target_tree() {
        let repo = super::init_repo();
        write_file(repo.path(), "src/a.rs", "pub fn alpha() {}\n");
        add_file(repo.path(), "src/a.rs");
        commit(repo.path(), "initial");

        branch(repo.path(), "feature");
        checkout(repo.path(), "feature");
        write_file(
            repo.path(),
            "src/a.rs",
            "pub fn alpha() {}\npub fn gamma() {}\n",
        );
        write_file(repo.path(), "src/b.rs", "pub fn beta() {}\n");
        add_file(repo.path(), "src/a.rs");
        add_file(repo.path(), "src/b.rs");
        commit(repo.path(), "feature commit");
        checkout(repo.path(), "main");

        // On main: alpha present, beta and gamma absent.
        assert!(graph_has_symbol(repo.path(), "src/a.rs", "alpha"));
        assert!(!graph_has_symbol(repo.path(), "src/a.rs", "gamma"));
        assert!(!graph_has_symbol(repo.path(), "src/b.rs", "beta"));
    }

    #[test]
    fn merge_warn_reports_semantic_conflict_and_proceeds() {
        let repo = super::init_repo();
        write_file(repo.path(), "src/lib.rs", "pub fn save() {}\n");
        write_file(repo.path(), "src/main.rs", "pub fn run() { save(); }\n");
        add_file(repo.path(), "src/lib.rs");
        add_file(repo.path(), "src/main.rs");
        commit(repo.path(), "initial");

        branch(repo.path(), "feature");
        checkout(repo.path(), "feature");
        write_file(
            repo.path(),
            "src/main.rs",
            "pub fn run() { save(); extra(); }\n",
        );
        add_file(repo.path(), "src/main.rs");
        commit(repo.path(), "feature changes caller");
        checkout(repo.path(), "main");

        write_file(repo.path(), "src/lib.rs", "pub fn save(x: u32) {}\n");
        add_file(repo.path(), "src/lib.rs");
        commit(repo.path(), "main changes save");

        let out = run_rusty_output(repo.path(), &["merge", "feature"]);
        assert!(out.status.success(), "merge should proceed in warn mode");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("semantic conflict") || stderr.contains("caller-impact"),
            "expected a semantic warning, got: {stderr}"
        );
        assert!(
            repo.path().join(".rusty").join("MERGE_HEAD").is_file(),
            "MERGE_HEAD should exist after warn merge"
        );

        // Graph contains both sides' symbols after the post-merge sync.
        assert!(graph_has_symbol(repo.path(), "src/lib.rs", "save"));
        assert!(graph_has_symbol(repo.path(), "src/main.rs", "run"));

        assert_rusty_ok(repo.path(), &["merge", "--abort"], "rusty merge --abort");
        assert!(
            !repo.path().join(".rusty").join("MERGE_HEAD").is_file(),
            "MERGE_HEAD removed after abort"
        );
        // Graph rebuilt to HEAD: save() without x: u32 still present.
        assert!(graph_has_symbol(repo.path(), "src/lib.rs", "save"));
    }

    #[test]
    fn merge_strict_blocks_before_mutation() {
        let repo = super::init_repo();
        write_file(repo.path(), "src/lib.rs", "pub fn save() {}\n");
        write_file(repo.path(), "src/main.rs", "pub fn run() { save(); }\n");
        add_file(repo.path(), "src/lib.rs");
        add_file(repo.path(), "src/main.rs");
        commit(repo.path(), "initial");

        branch(repo.path(), "feature");
        checkout(repo.path(), "feature");
        write_file(
            repo.path(),
            "src/main.rs",
            "pub fn run() { save(); extra(); }\n",
        );
        add_file(repo.path(), "src/main.rs");
        commit(repo.path(), "feature changes caller");
        checkout(repo.path(), "main");

        write_file(repo.path(), "src/lib.rs", "pub fn save(x: u32) {}\n");
        add_file(repo.path(), "src/lib.rs");
        commit(repo.path(), "main changes save");

        set_kg_config(
            repo.path(),
            Some(r#"{"semantic_check":"strict","semantic_check_threshold":"high"}"#),
        );

        let out = run_rusty_output(repo.path(), &["merge", "feature"]);
        assert_rusty_err_output(&out, "strict merge");
        assert!(
            !repo.path().join(".rusty").join("MERGE_HEAD").is_file(),
            "strict merge must not write MERGE_HEAD"
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("src").join("lib.rs")).unwrap(),
            "pub fn save(x: u32) {}\n",
            "working tree unchanged after blocked merge"
        );
    }

    #[test]
    fn merge_off_skips_check() {
        let repo = super::init_repo();
        write_file(repo.path(), "src/lib.rs", "pub fn save() {}\n");
        write_file(repo.path(), "src/main.rs", "pub fn run() { save(); }\n");
        add_file(repo.path(), "src/lib.rs");
        add_file(repo.path(), "src/main.rs");
        commit(repo.path(), "initial");

        branch(repo.path(), "feature");
        checkout(repo.path(), "feature");
        write_file(
            repo.path(),
            "src/main.rs",
            "pub fn run() { save(); extra(); }\n",
        );
        add_file(repo.path(), "src/main.rs");
        commit(repo.path(), "feature changes caller");
        checkout(repo.path(), "main");

        write_file(repo.path(), "src/lib.rs", "pub fn save(x: u32) {}\n");
        add_file(repo.path(), "src/lib.rs");
        commit(repo.path(), "main changes save");

        set_kg_config(repo.path(), Some(r#"{"semantic_check":"off"}"#));

        let out = run_rusty_output(repo.path(), &["merge", "feature"]);
        assert!(out.status.success(), "merge should proceed with check off");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("semantic conflict"),
            "no semantic warning expected with check off, got: {stderr}"
        );
        assert!(
            repo.path().join(".rusty").join("MERGE_HEAD").is_file(),
            "MERGE_HEAD should exist after off merge"
        );
    }

    #[test]
    fn no_graph_flag_skips_commit_update() {
        let repo = super::init_repo();
        write_file(repo.path(), "src/lib.rs", "pub fn save() {}\n");
        add_file(repo.path(), "src/lib.rs");
        commit(repo.path(), "initial");
        let first = last_commit(repo.path()).expect("initial last_commit");

        write_file(
            repo.path(),
            "src/lib.rs",
            "pub fn save() {}\npub fn load() {}\n",
        );
        add_file(repo.path(), "src/lib.rs");
        assert_rusty_ok(
            repo.path(),
            &["--no-graph", "commit", "--message", "no graph"],
            "commit --no-graph",
        );

        assert_eq!(
            last_commit(repo.path()),
            Some(first),
            "--no-graph must leave the graph cursor unchanged"
        );
        assert!(!graph_has_symbol(repo.path(), "src/lib.rs", "load"));
    }

    #[test]
    fn rusty_kg_env_disables_graph_updates() {
        let repo = super::init_repo();
        write_file(repo.path(), "src/lib.rs", "pub fn save() {}\n");
        add_file(repo.path(), "src/lib.rs");
        commit(repo.path(), "initial");
        let first = last_commit(repo.path()).expect("initial last_commit");

        write_file(
            repo.path(),
            "src/lib.rs",
            "pub fn save() {}\npub fn load() {}\n",
        );
        add_file(repo.path(), "src/lib.rs");
        let out = run_rusty_output_with_env(
            repo.path(),
            &["commit", "--message", "env disabled"],
            &[("RUSTY_KG", "0")],
        );
        assert!(
            out.status.success(),
            "commit failed with RUSTY_KG=0: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        assert_eq!(last_commit(repo.path()), Some(first));
        assert!(!graph_has_symbol(repo.path(), "src/lib.rs", "load"));
    }

    #[test]
    fn merge_semantic_check_flag_overrides_config() {
        let repo = super::init_repo();
        write_file(repo.path(), "src/lib.rs", "pub fn save() {}\n");
        write_file(repo.path(), "src/main.rs", "pub fn run() { save(); }\n");
        add_file(repo.path(), "src/lib.rs");
        add_file(repo.path(), "src/main.rs");
        commit(repo.path(), "initial");

        branch(repo.path(), "feature");
        checkout(repo.path(), "feature");
        write_file(
            repo.path(),
            "src/main.rs",
            "pub fn run() { save(); extra(); }\n",
        );
        add_file(repo.path(), "src/main.rs");
        commit(repo.path(), "feature changes caller");
        checkout(repo.path(), "main");

        write_file(repo.path(), "src/lib.rs", "pub fn save(x: u32) {}\n");
        add_file(repo.path(), "src/lib.rs");
        commit(repo.path(), "main changes save");

        // Config says off, but the CLI flag must win and block the merge.
        set_kg_config(repo.path(), Some(r#"{"semantic_check":"off"}"#));
        let out = run_rusty_output(
            repo.path(),
            &["merge", "feature", "--semantic-check", "strict"],
        );
        assert_rusty_err_output(&out, "merge --semantic-check strict");
        assert!(
            !repo.path().join(".rusty").join("MERGE_HEAD").is_file(),
            "CLI strict override must block before mutation"
        );
    }

    #[test]
    fn graph_failure_does_not_block_commit() {
        let repo = super::init_repo();
        write_file(repo.path(), "src/lib.rs", "pub fn save() {}\n");
        add_file(repo.path(), "src/lib.rs");
        commit(repo.path(), "initial");

        // Make the store unusable: the database path is now a directory.
        let graph = repo.path().join(STORE_DIR).join("graph.redb");
        fs::remove_file(&graph).unwrap();
        fs::create_dir(&graph).unwrap();

        write_file(
            repo.path(),
            "src/lib.rs",
            "pub fn save() {}\npub fn load() {}\n",
        );
        add_file(repo.path(), "src/lib.rs");
        let out = run_rusty_output(repo.path(), &["commit", "--message", "broken graph"]);
        assert!(
            out.status.success(),
            "commit must survive a graph failure: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("knowledge graph"),
            "expected a graph warning, got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn graph_index_full_rebuild_succeeds() {
        let repo = super::init_repo();
        write_file(repo.path(), "src/lib.rs", "pub fn save() {}\n");
        add_file(repo.path(), "src/lib.rs");
        commit(repo.path(), "initial");

        assert_rusty_ok(repo.path(), &["graph", "index"], "rusty graph index");
        graph_active(repo.path());
        assert!(graph_has_symbol(repo.path(), "src/lib.rs", "save"));
    }

    #[test]
    fn graph_status_stats_reports_counts() {
        let repo = super::init_repo();
        write_file(repo.path(), "src/lib.rs", "pub fn save() {}\n");
        add_file(repo.path(), "src/lib.rs");
        commit(repo.path(), "initial");

        let out = run_rusty_output(repo.path(), &["graph", "status", "--stats"]);
        assert!(
            out.status.success(),
            "graph status --stats failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("knowledge graph: active"),
            "expected active status, got: {stdout}"
        );
        assert!(
            stdout.contains("nodes") && stdout.contains("edges"),
            "expected node/edge counts, got: {stdout}"
        );
    }

    #[test]
    fn graph_update_and_remove_change_graph() {
        let repo = super::init_repo();
        write_file(repo.path(), "src/lib.rs", "pub fn save() {}\n");
        write_file(repo.path(), "src/main.rs", "pub fn run() { save(); }\n");
        add_file(repo.path(), "src/lib.rs");
        add_file(repo.path(), "src/main.rs");
        commit(repo.path(), "initial");
        assert!(!graph_has_symbol(repo.path(), "src/lib.rs", "load"));

        // Update picks up a newly added symbol without a commit.
        write_file(
            repo.path(),
            "src/lib.rs",
            "pub fn save() {}\npub fn load() {}\n",
        );
        assert_rusty_ok(
            repo.path(),
            &["graph", "update", "src/lib.rs"],
            "rusty graph update",
        );
        assert!(graph_has_symbol(repo.path(), "src/lib.rs", "load"));

        // Forced update works even when the content hash is unchanged.
        assert_rusty_ok(
            repo.path(),
            &["graph", "update", "--force", "src/lib.rs"],
            "rusty graph update --force",
        );

        // Removal drops the file's symbols.
        assert_rusty_ok(
            repo.path(),
            &["graph", "remove", "src/main.rs"],
            "rusty graph remove",
        );
        assert!(!graph_has_symbol(repo.path(), "src/main.rs", "run"));
        assert!(graph_has_symbol(repo.path(), "src/lib.rs", "save"));
    }

    #[test]
    fn graph_query_subcommands_succeed() {
        let repo = super::init_repo();
        write_file(
            repo.path(),
            "src/lib.rs",
            "pub fn save() {}\npub fn load() { save(); }\n",
        );
        write_file(repo.path(), "src/main.rs", "pub fn run() { save(); }\n");
        add_file(repo.path(), "src/lib.rs");
        add_file(repo.path(), "src/main.rs");
        commit(repo.path(), "initial");

        let overview = run_rusty_output(repo.path(), &["graph", "query", "overview"]);
        assert!(
            overview.status.success(),
            "graph query overview failed: {}",
            String::from_utf8_lossy(&overview.stderr)
        );
        assert!(String::from_utf8_lossy(&overview.stdout).contains("Repository overview"));

        let neighborhood =
            run_rusty_output(repo.path(), &["graph", "query", "neighborhood", "save"]);
        assert!(
            neighborhood.status.success(),
            "graph query neighborhood failed: {}",
            String::from_utf8_lossy(&neighborhood.stderr)
        );
        assert!(String::from_utf8_lossy(&neighborhood.stdout).contains("save"));

        let impact = run_rusty_output(repo.path(), &["graph", "query", "impact", "save"]);
        assert!(
            impact.status.success(),
            "graph query impact failed: {}",
            String::from_utf8_lossy(&impact.stderr)
        );
        assert!(String::from_utf8_lossy(&impact.stdout).contains("IMPACT"));

        let callchain = run_rusty_output(
            repo.path(),
            &[
                "graph",
                "query",
                "callchain",
                "--from",
                "load",
                "--to",
                "save",
            ],
        );
        assert!(
            callchain.status.success(),
            "graph query callchain failed: {}",
            String::from_utf8_lossy(&callchain.stderr)
        );
        assert!(String::from_utf8_lossy(&callchain.stdout).contains("CALLCHAIN"));
    }

    #[test]
    fn graph_query_unknown_symbol_fails() {
        let repo = super::init_repo();
        write_file(repo.path(), "src/lib.rs", "pub fn save() {}\n");
        add_file(repo.path(), "src/lib.rs");
        commit(repo.path(), "initial");

        let out = run_rusty_output(
            repo.path(),
            &["graph", "query", "neighborhood", "does_not_exist"],
        );
        assert_rusty_err_output(&out, "graph query unknown symbol");
    }

    #[test]
    fn graph_export_formats_succeed() {
        let repo = super::init_repo();
        write_file(repo.path(), "src/lib.rs", "pub fn save() {}\n");
        add_file(repo.path(), "src/lib.rs");
        commit(repo.path(), "initial");

        let json = run_rusty_output(repo.path(), &["graph", "export"]);
        assert!(
            json.status.success(),
            "graph export failed: {}",
            String::from_utf8_lossy(&json.stderr)
        );
        let json_stdout = String::from_utf8_lossy(&json.stdout);
        assert!(
            json_stdout.trim_start().starts_with('{'),
            "default export should be JSON, got: {json_stdout}"
        );
        assert!(json_stdout.contains("save"));

        let dot = run_rusty_output(repo.path(), &["graph", "export", "--format", "dot"]);
        assert!(dot.status.success(), "graph export --format dot failed");
        assert!(String::from_utf8_lossy(&dot.stdout).contains("digraph"));

        let markdown = run_rusty_output(repo.path(), &["graph", "export", "--format", "markdown"]);
        assert!(
            markdown.status.success(),
            "graph export --format markdown failed"
        );
        assert!(String::from_utf8_lossy(&markdown.stdout).contains("Graph export"));
    }

    #[test]
    fn graph_hook_syncs_skipped_commit() {
        let repo = super::init_repo();
        write_file(repo.path(), "src/lib.rs", "pub fn save() {}\n");
        add_file(repo.path(), "src/lib.rs");
        commit(repo.path(), "initial");
        let first = last_commit(repo.path()).expect("initial last_commit");

        // Commit without updating the graph, then recover with `graph hook`.
        write_file(repo.path(), "src/new.rs", "pub fn fresh() {}\n");
        add_file(repo.path(), "src/new.rs");
        assert_rusty_ok(
            repo.path(),
            &["--no-graph", "commit", "--message", "skipped graph"],
            "--no-graph commit",
        );
        assert!(!graph_has_symbol(repo.path(), "src/new.rs", "fresh"));

        let out = run_rusty_output(repo.path(), &["graph", "hook"]);
        assert!(
            out.status.success(),
            "graph hook failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            graph_has_symbol(repo.path(), "src/new.rs", "fresh"),
            "graph hook must index the skipped commit"
        );
        assert_ne!(
            last_commit(repo.path()),
            Some(first),
            "graph hook must advance the last_commit cursor"
        );
    }

    #[test]
    fn graph_hook_explicit_files_and_stdin() {
        let repo = super::init_repo();
        write_file(repo.path(), "src/lib.rs", "pub fn save() {}\n");
        add_file(repo.path(), "src/lib.rs");
        commit(repo.path(), "initial");

        write_file(
            repo.path(),
            "src/lib.rs",
            "pub fn save() {}\npub fn load() {}\n",
        );
        assert_rusty_ok(
            repo.path(),
            &["graph", "hook", "--file", "src/lib.rs"],
            "rusty graph hook --file",
        );
        assert!(graph_has_symbol(repo.path(), "src/lib.rs", "load"));

        write_file(
            repo.path(),
            "src/lib.rs",
            "pub fn save() {}\npub fn load() {}\npub fn extra() {}\n",
        );
        let mut child = run_rusty(repo.path(), &["graph", "hook", "--stdin"])
            .stdin(Stdio::piped())
            .spawn()
            .expect("spawn graph hook --stdin");
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"src/lib.rs\n")
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "graph hook --stdin failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(graph_has_symbol(repo.path(), "src/lib.rs", "extra"));
    }

    #[test]
    fn p0_commit_indexes_staged_blob_not_uncommitted_worktree() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");

        write_file(repo.path(), "src/lib.rs", "pub fn committed_fn() {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/lib.rs"], "rusty add");

        // Overwrite on disk after staging, without re-adding.
        write_file(repo.path(), "src/lib.rs", "pub fn uncommitted_fn() {}\n");
        assert_rusty_ok(repo.path(), &["commit", "-m", "c1"], "rusty commit");

        assert!(
            graph_has_symbol(repo.path(), "src/lib.rs", "committed_fn"),
            "graph must index the committed blob"
        );
        assert!(
            !graph_has_symbol(repo.path(), "src/lib.rs", "uncommitted_fn"),
            "graph must not index uncommitted worktree edits"
        );
    }

    #[test]
    fn p0_commit_deletes_removed_file_even_if_present_on_disk() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");

        write_file(repo.path(), "src/a.rs", "pub fn a_fn() {}\n");
        write_file(repo.path(), "src/b.rs", "pub fn b_fn() {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/a.rs"], "rusty add a");
        assert_rusty_ok(repo.path(), &["add", "src/b.rs"], "rusty add b");
        assert_rusty_ok(repo.path(), &["commit", "-m", "c1"], "rusty commit c1");
        assert!(graph_has_symbol(repo.path(), "src/b.rs", "b_fn"));

        // Stage deletion of src/b.rs, then recreate it on disk before committing.
        fs::remove_file(repo.path().join("src/b.rs")).unwrap();
        assert_rusty_ok(repo.path(), &["add", "src/b.rs"], "rusty add deletion");
        write_file(repo.path(), "src/b.rs", "pub fn b_fn() {}\n");
        assert_rusty_ok(repo.path(), &["commit", "-m", "c2"], "rusty commit c2");

        assert!(graph_has_symbol(repo.path(), "src/a.rs", "a_fn"));
        assert!(
            !graph_has_symbol(repo.path(), "src/b.rs", "b_fn"),
            "deleted file must be removed from graph even if present on disk"
        );
    }

    #[test]
    fn p0_reset_reconciles_graph_with_target_commit() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");

        write_file(repo.path(), "src/a.rs", "pub fn a_fn() {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/a.rs"], "rusty add a");
        assert_rusty_ok(repo.path(), &["commit", "-m", "c1"], "rusty commit c1");

        write_file(repo.path(), "src/b.rs", "pub fn b_fn() {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/b.rs"], "rusty add b");
        assert_rusty_ok(repo.path(), &["commit", "-m", "c2"], "rusty commit c2");
        assert!(graph_has_symbol(repo.path(), "src/b.rs", "b_fn"));

        assert_rusty_ok(
            repo.path(),
            &["reset", "--hard", "HEAD~1", "--yes"],
            "rusty reset --hard HEAD~1",
        );

        assert!(graph_has_symbol(repo.path(), "src/a.rs", "a_fn"));
        assert!(
            !graph_has_symbol(repo.path(), "src/b.rs", "b_fn"),
            "reset-away file must be removed from graph"
        );
    }

    #[test]
    fn p1_rebase_reconciles_graph_with_rebased_tree() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");

        write_file(repo.path(), "src/base.rs", "pub fn base_fn() {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/base.rs"], "rusty add base");
        assert_rusty_ok(repo.path(), &["commit", "-m", "base"], "rusty commit base");

        assert_rusty_ok(repo.path(), &["branch", "feature"], "rusty branch feature");
        assert_rusty_ok(
            repo.path(),
            &["checkout", "feature"],
            "rusty checkout feature",
        );
        write_file(repo.path(), "src/feature.rs", "pub fn feature_fn() {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/feature.rs"], "rusty add feature");
        assert_rusty_ok(
            repo.path(),
            &["commit", "-m", "feature"],
            "rusty commit feature",
        );

        assert_rusty_ok(repo.path(), &["checkout", "main"], "rusty checkout main");
        write_file(repo.path(), "src/main.rs", "pub fn main_fn() {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/main.rs"], "rusty add main");
        assert_rusty_ok(repo.path(), &["commit", "-m", "main"], "rusty commit main");

        assert_rusty_ok(
            repo.path(),
            &["checkout", "feature"],
            "rusty checkout feature",
        );
        assert!(graph_has_symbol(
            repo.path(),
            "src/feature.rs",
            "feature_fn"
        ));
        assert!(!graph_has_symbol(repo.path(), "src/main.rs", "main_fn"));

        assert_rusty_ok(repo.path(), &["rebase", "main"], "rusty rebase main");

        assert!(graph_has_symbol(repo.path(), "src/base.rs", "base_fn"));
        assert!(graph_has_symbol(
            repo.path(),
            "src/feature.rs",
            "feature_fn"
        ));
        assert!(
            graph_has_symbol(repo.path(), "src/main.rs", "main_fn"),
            "rebased-in upstream file must be indexed"
        );
        let head = fs::read_to_string(repo.path().join(".rusty/refs/heads/feature"))
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(last_commit(repo.path()).as_deref(), Some(head.as_str()));
    }

    #[test]
    fn p0_hook_does_not_advance_cursor_past_missing_added_file() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");

        let config = kg::EngineConfig {
            store_dir: std::path::PathBuf::from(STORE_DIR),
            ..kg::EngineConfig::default()
        };
        let mut engine = kg::Engine::open_with_config(repo.path(), config).unwrap();
        let request = kg::HookRequest::new(kg::VcsKind::Rusty, kg::HookEvent::PostCommit)
            .with_commit("deadbeef")
            .with_files(["src/missing.rs"]);

        let report = engine.run_hook(&request).unwrap();
        assert_eq!(report.failures.len(), 1);
        assert_eq!(engine.store().last_commit().unwrap(), None);
    }

    #[test]
    fn p1_required_implies_enabled_over_file_false() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");

        fs::write(
            repo.path().join(".rusty").join("config"),
            r#"{"kg": {"enabled": false, "required": true}}"#,
        )
        .unwrap();

        write_file(repo.path(), "src/lib.rs", "pub fn req_fn() {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/lib.rs"], "rusty add");
        assert_rusty_ok(repo.path(), &["commit", "-m", "c1"], "rusty commit");

        assert!(
            graph_has_symbol(repo.path(), "src/lib.rs", "req_fn"),
            "required=true must imply enabled=true"
        );
    }

    #[test]
    fn p1_non_utf8_file_does_not_wedge_cursor() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");

        let bad_path = repo.path().join("src").join("bad.rs");
        fs::create_dir_all(bad_path.parent().unwrap()).unwrap();
        fs::write(&bad_path, [0xff, 0xfe, 0xfd]).unwrap();
        write_file(repo.path(), "src/good.rs", "pub fn good_fn() {}\n");

        assert_rusty_ok(repo.path(), &["add", "src/bad.rs"], "rusty add bad");
        assert_rusty_ok(repo.path(), &["add", "src/good.rs"], "rusty add good");
        assert_rusty_ok(repo.path(), &["commit", "-m", "c1"], "rusty commit");

        assert!(graph_has_symbol(repo.path(), "src/good.rs", "good_fn"));
        let config = kg::EngineConfig {
            store_dir: std::path::PathBuf::from(STORE_DIR),
            ..kg::EngineConfig::default()
        };
        let engine = kg::Engine::open_with_config(repo.path(), config).unwrap();
        assert!(
            engine.store().last_commit().unwrap().is_some(),
            "cursor must advance past non-UTF-8 file"
        );
    }

    #[test]
    fn p1_strict_merge_blocks_same_symbol_even_with_low_fanout() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");

        write_file(repo.path(), "src/lib.rs", "pub fn shared() -> i32 { 1 }\n");
        assert_rusty_ok(repo.path(), &["add", "src/lib.rs"], "rusty add");
        assert_rusty_ok(repo.path(), &["commit", "-m", "base"], "rusty commit base");

        assert_rusty_ok(repo.path(), &["branch", "feature"], "rusty branch feature");
        assert_rusty_ok(
            repo.path(),
            &["checkout", "feature"],
            "rusty checkout feature",
        );
        write_file(repo.path(), "src/lib.rs", "pub fn shared() -> i32 { 2 }\n");
        assert_rusty_ok(repo.path(), &["add", "src/lib.rs"], "rusty add feature");
        assert_rusty_ok(
            repo.path(),
            &["commit", "-m", "feature"],
            "rusty commit feature",
        );

        assert_rusty_ok(repo.path(), &["checkout", "main"], "rusty checkout main");
        write_file(repo.path(), "src/lib.rs", "pub fn shared() -> i32 { 3 }\n");
        assert_rusty_ok(repo.path(), &["add", "src/lib.rs"], "rusty add master");
        assert_rusty_ok(
            repo.path(),
            &["commit", "-m", "master"],
            "rusty commit master",
        );

        let out = run_rusty_output(
            repo.path(),
            &["merge", "feature", "--semantic-check", "strict"],
        );
        assert_rusty_err_output(&out, "strict merge with SameSymbol conflict");
    }

    #[test]
    fn arch_readonly_allows_concurrent_readers() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");
        write_file(repo.path(), "src/lib.rs", "pub fn alpha() {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/lib.rs"], "rusty add");
        assert_rusty_ok(repo.path(), &["commit", "-m", "c1"], "rusty commit");

        let config = kg::EngineConfig {
            store_dir: std::path::PathBuf::from(STORE_DIR),
            ..kg::EngineConfig::default()
        };
        let reader1 = kg::Engine::open_readonly(repo.path(), config.clone()).unwrap();
        assert!(reader1.query().is_store_backed());
        let files1 = reader1
            .query()
            .overview(kg::OverviewOptions::default())
            .unwrap()
            .files;
        let reader2 = kg::Engine::open_readonly(repo.path(), config).unwrap();
        assert!(reader2.query().is_store_backed());
        assert!(reader1.store().set_stale(true).is_err());
        assert_eq!(
            files1,
            reader2
                .query()
                .overview(kg::OverviewOptions::default())
                .unwrap()
                .files
        );
    }

    #[test]
    fn arch_merge_precheck_catches_theirs_new_caller() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");

        write_file(repo.path(), "src/target.rs", "pub fn save() {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/target.rs"], "rusty add target");
        assert_rusty_ok(repo.path(), &["commit", "-m", "base"], "rusty commit base");

        assert_rusty_ok(repo.path(), &["branch", "feature"], "rusty branch feature");
        assert_rusty_ok(
            repo.path(),
            &["checkout", "feature"],
            "rusty checkout feature",
        );
        write_file(
            repo.path(),
            "src/z_caller.rs",
            "pub fn run_on_theirs() { save(); }\n",
        );
        assert_rusty_ok(repo.path(), &["add", "src/z_caller.rs"], "rusty add caller");
        assert_rusty_ok(
            repo.path(),
            &["commit", "-m", "feature"],
            "rusty commit feature",
        );

        assert_rusty_ok(repo.path(), &["checkout", "main"], "rusty checkout main");
        write_file(repo.path(), "src/target.rs", "pub fn save(_x: i32) {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/target.rs"], "rusty add main");
        assert_rusty_ok(repo.path(), &["commit", "-m", "main"], "rusty commit main");

        let out = run_rusty_output(
            repo.path(),
            &["merge", "feature", "--semantic-check", "warn"],
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "warn merge failed:\nstdout: {stdout}\nstderr: {stderr}"
        );
        assert!(
            stdout.contains("save") || stderr.contains("save"),
            "expected semantic report to mention 'save':\nstdout: {stdout}\nstderr: {stderr}"
        );
    }

    #[test]
    fn arch_merge_precheck_catches_theirs_deleted_symbol_ours_calls() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");
        write_file(repo.path(), "src/target.rs", "pub fn helper() {}\n");
        write_file(repo.path(), "src/main.rs", "pub fn run() {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/target.rs"], "rusty add target");
        assert_rusty_ok(repo.path(), &["add", "src/main.rs"], "rusty add main");
        assert_rusty_ok(repo.path(), &["commit", "-m", "base"], "rusty commit base");

        assert_rusty_ok(repo.path(), &["branch", "feature"], "rusty branch feature");
        assert_rusty_ok(
            repo.path(),
            &["checkout", "feature"],
            "rusty checkout feature",
        );
        write_file(repo.path(), "src/target.rs", "pub fn other() {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/target.rs"], "rusty add deletion");
        assert_rusty_ok(
            repo.path(),
            &["commit", "-m", "feature"],
            "rusty commit feature",
        );

        assert_rusty_ok(repo.path(), &["checkout", "main"], "rusty checkout main");
        write_file(repo.path(), "src/main.rs", "pub fn run() { helper(); }\n");
        assert_rusty_ok(repo.path(), &["add", "src/main.rs"], "rusty add call");
        assert_rusty_ok(repo.path(), &["commit", "-m", "main"], "rusty commit main");

        let out = run_rusty_output(
            repo.path(),
            &["merge", "feature", "--semantic-check", "warn"],
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "warn merge failed:\nstdout: {stdout}\nstderr: {stderr}"
        );
        assert!(
            stdout.contains("helper") || stderr.contains("helper"),
            "expected semantic report to mention deleted symbol 'helper':\nstdout: {stdout}\nstderr: {stderr}"
        );
        assert!(
            stdout.contains("deleted-symbol") || stderr.contains("deleted-symbol"),
            "expected a deleted-symbol conflict:\nstdout: {stdout}\nstderr: {stderr}"
        );
    }

    #[test]
    fn arch_graph_status_reports_synced_state() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");
        write_file(repo.path(), "src/lib.rs", "pub fn ok() {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/lib.rs"], "rusty add");
        assert_rusty_ok(repo.path(), &["commit", "-m", "c1"], "rusty commit");

        let out = run_rusty_output(repo.path(), &["graph", "status", "--stats"]);
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("status: synced"),
            "expected 'status: synced' in:\n{stdout}"
        );
    }

    #[test]
    fn golden_graph_incremental_matches_full_rebuild_and_queries() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");
        write_file(
            repo.path(),
            "src/lib.rs",
            "pub fn save() {}\npub fn load() { save(); }\n",
        );
        write_file(repo.path(), "src/main.rs", "pub fn run() { load(); }\n");
        assert_rusty_ok(repo.path(), &["add", "src/lib.rs"], "rusty add lib");
        assert_rusty_ok(repo.path(), &["add", "src/main.rs"], "rusty add main");
        commit(repo.path(), "base");

        assert_rusty_ok(repo.path(), &["branch", "feature"], "rusty branch feature");
        assert_rusty_ok(
            repo.path(),
            &["checkout", "feature"],
            "rusty checkout feature",
        );
        write_file(
            repo.path(),
            "src/lib.rs",
            "pub fn save() {}\npub fn load() { save(); extra(); }\n",
        );
        write_file(
            repo.path(),
            "src/feature.rs",
            "pub fn feature_fn() { load(); }\n",
        );
        assert_rusty_ok(repo.path(), &["add", "src/lib.rs"], "rusty add lib feature");
        assert_rusty_ok(repo.path(), &["add", "src/feature.rs"], "rusty add feature");
        commit(repo.path(), "feature");

        assert_rusty_ok(repo.path(), &["checkout", "main"], "rusty checkout main");
        write_file(
            repo.path(),
            "src/main.rs",
            "pub fn run() { load(); }\npub fn main() { run(); }\n",
        );
        assert_rusty_ok(
            repo.path(),
            &["add", "src/main.rs"],
            "rusty add main change",
        );
        commit(repo.path(), "main advance");

        // Rebuild the same committed working tree in an isolated repository
        // with the same repository name so symbol URIs are directly comparable.
        let incremental = Engine::open_readonly(
            repo.path(),
            EngineConfig {
                store_dir: PathBuf::from(STORE_DIR),
                ..EngineConfig::default()
            },
        )
        .unwrap();
        let repo_name = incremental.repo_name().to_string();

        let fresh_dir = TempDir::new().expect("fresh tempdir");
        write_file(
            fresh_dir.path(),
            "src/lib.rs",
            &fs::read_to_string(repo.path().join("src/lib.rs")).unwrap(),
        );
        write_file(
            fresh_dir.path(),
            "src/main.rs",
            &fs::read_to_string(repo.path().join("src/main.rs")).unwrap(),
        );
        let mut fresh = Engine::open_with_config(
            fresh_dir.path(),
            EngineConfig {
                repo_name: Some(repo_name),
                ..EngineConfig::default()
            },
        )
        .unwrap();
        fresh.index_repository().unwrap();

        let sorted_graph = |engine: &Engine| {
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
            (nodes, edges)
        };
        assert_eq!(sorted_graph(&incremental), sorted_graph(&fresh));

        let query = incremental.query();
        let fresh_query = fresh.query();
        assert_eq!(
            query.overview(kg::OverviewOptions::default()).unwrap(),
            fresh_query
                .overview(kg::OverviewOptions::default())
                .unwrap()
        );
        assert_eq!(
            query
                .neighborhood("save", kg::NeighborhoodOptions::default())
                .unwrap(),
            fresh_query
                .neighborhood("save", kg::NeighborhoodOptions::default())
                .unwrap()
        );
        assert_eq!(
            query
                .blast_radius("load", kg::BlastRadiusOptions::default())
                .unwrap(),
            fresh_query
                .blast_radius("load", kg::BlastRadiusOptions::default())
                .unwrap()
        );
        assert_eq!(
            query
                .callchain("main", "save", kg::CallchainOptions::default())
                .unwrap(),
            fresh_query
                .callchain("main", "save", kg::CallchainOptions::default())
                .unwrap()
        );
        assert_eq!(
            query.export(kg::ExportOptions::default()).unwrap(),
            fresh_query.export(kg::ExportOptions::default()).unwrap()
        );
    }

    #[test]
    fn stale_graph_detected_after_storebusy() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");
        write_file(repo.path(), "src/lib.rs", "pub fn save() {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/lib.rs"], "rusty add");
        commit(repo.path(), "first");
        let first = last_commit(repo.path()).expect("first cursor");

        // Hold the exclusive writer lock while a subprocess commit runs. The
        // commit must survive, the hook records staleness, and the cursor stays
        // at the old commit.
        let guard = Engine::open_with_config(
            repo.path(),
            EngineConfig {
                store_dir: PathBuf::from(STORE_DIR),
                ..EngineConfig::default()
            },
        )
        .unwrap();
        write_file(
            repo.path(),
            "src/lib.rs",
            "pub fn save() {}\npub fn load() {}\n",
        );
        assert_rusty_ok(repo.path(), &["add", "src/lib.rs"], "rusty add second");
        commit(repo.path(), "second while locked");
        drop(guard);

        let second_head = fs::read_to_string(repo.path().join(".rusty/refs/heads/main"))
            .unwrap()
            .trim()
            .to_string();
        assert_ne!(first, second_head);
        assert!(
            !graph_has_symbol(repo.path(), "src/lib.rs", "load"),
            "hook must not have updated the graph while the store was locked"
        );

        let status = run_rusty_output(repo.path(), &["graph", "status", "--json"]);
        assert!(
            status.status.success(),
            "status failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
        let json: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(json["active"], true);
        assert_eq!(json["stale"], true);
        assert_eq!(json["head"], second_head.as_str());
        assert_eq!(json["last_commit"], first.as_str());

        // A later successful reconcile clears the stale marker and reparses
        // every change since the retained cursor.
        write_file(
            repo.path(),
            "src/lib.rs",
            "pub fn save() {}\npub fn load() {}\npub fn third() {}\n",
        );
        assert_rusty_ok(repo.path(), &["add", "src/lib.rs"], "rusty add third");
        commit(repo.path(), "third after recovery");
        let third_head = fs::read_to_string(repo.path().join(".rusty/refs/heads/main"))
            .unwrap()
            .trim()
            .to_string();
        assert!(graph_has_symbol(repo.path(), "src/lib.rs", "load"));
        assert!(graph_has_symbol(repo.path(), "src/lib.rs", "third"));

        let status = run_rusty_output(repo.path(), &["graph", "status", "--json"]);
        let json: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(json["stale"], false);
        assert_eq!(json["last_commit"], third_head.as_str());
    }

    #[test]
    fn p1_policy_enforced_in_ci_mode() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");
        set_kg_config(repo.path(), Some(r#"{"required":true}"#));
        write_file(repo.path(), "src/lib.rs", "pub fn ci_required() {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/lib.rs"], "rusty add");

        let out = run_rusty_output_with_env(
            repo.path(),
            &["--no-graph", "commit", "--message", "ci"],
            &[("RUSTY_KG_ENFORCE_REQUIRED", "1")],
        );
        assert!(
            out.status.success(),
            "CI commit failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            graph_has_symbol(repo.path(), "src/lib.rs", "ci_required"),
            "RUSTY_KG_ENFORCE_REQUIRED=1 must prevent --no-graph bypass"
        );
    }

    #[test]
    fn p1_store_dir_traversal_rejected() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");
        let outside = TempDir::new().expect("outside tempdir");
        let escaped = outside.path().join("kg");
        write_file(repo.path(), "src/lib.rs", "pub fn safe_store() {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/lib.rs"], "rusty add");

        let out = run_rusty_output_with_env(
            repo.path(),
            &["commit", "--message", "traversal"],
            &[("RUSTY_KG_STORE_DIR", escaped.to_str().unwrap())],
        );
        assert!(
            out.status.success(),
            "commit with unsafe store_dir failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !escaped.exists(),
            "store_dir outside the repository must not be created"
        );
        assert!(
            repo.path().join(STORE_DIR).join("graph.redb").is_file(),
            "unsafe store_dir must fall back to .rusty/kg"
        );
        assert!(graph_has_symbol(repo.path(), "src/lib.rs", "safe_store"));
    }

    #[test]
    fn f8_graph_bench_reports_metrics_without_mutating_repo() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");
        write_file(repo.path(), "src/lib.rs", "pub fn bench_target() {}\n");
        assert_rusty_ok(repo.path(), &["add", "src/lib.rs"], "rusty add");
        commit(repo.path(), "base");
        let before_cursor = last_commit(repo.path());
        let graph_path = repo.path().join(STORE_DIR).join("graph.redb");
        let before_bytes = fs::read(&graph_path).unwrap();

        let out = run_rusty_output(
            repo.path(),
            &[
                "graph",
                "bench",
                "--json",
                "--iterations",
                "1",
                "--files",
                "100",
                "--functions",
                "1",
                "--warmup",
                "0",
                "--chunk-size",
                "16",
            ],
        );
        assert!(
            out.status.success(),
            "graph bench failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&out.stdout)
            .expect("graph bench --json must emit only valid JSON");
        assert_eq!(report["schema_version"], 4);
        assert_eq!(report["hook_batch_files"], serde_json::json!([1, 10, 100]));
        assert_eq!(report["f4_manifest_equal"], true);
        assert_eq!(report["fixture_files"], 100);
        assert_eq!(report["functions_per_file"], 1);
        assert!(report["graph_nodes"].as_u64().unwrap() > 0);
        assert!(report["graph_edges"].as_u64().unwrap() > 0);
        assert!(report["store_bytes"].as_u64().unwrap() > 0);
        assert!(report["peak_rss_bytes"].is_u64() || report["peak_rss_bytes"].is_null());
        assert!(report["encoding"]["raw_bytes"].as_u64().unwrap() > 0);
        assert!(report["encoding"]["encoded_bytes"].as_u64().unwrap() > 0);
        assert!(report["encoding"]["compressed_records"].as_u64().unwrap() > 0);
        assert_eq!(report["encoding"]["file_indices_present"], true);
        assert_eq!(report["encoding"]["verified"], true);
        assert_eq!(report["hook_graph_stable"], true);
        assert_eq!(report["query_store_backed"], true);
        assert_eq!(report["query_graph_loaded_after"], false);
        assert_eq!(report["query_store_equivalence"], true);
        assert_eq!(report["export_bytes_equal"], true);
        assert_eq!(report["f1_nodes_equivalent"], true);
        assert_eq!(report["f1_edges_equivalent"], true);
        assert_eq!(report["f1_store_verified"], true);
        assert_eq!(report["f3_graph_equal"], true);
        assert_eq!(report["f4_graph_equal"], true);
        assert_eq!(report["f4_changed_files"], 100);
        assert_eq!(report["f4_catchup_invocations"], 2);
        assert_eq!(report["parse_cache_equivalence"], true);
        assert!(report["parse_cache_hits"].as_u64().unwrap() > 0);
        assert_eq!(report["parse_cache_misses"], 0);
        if cfg!(target_os = "linux") {
            assert!(
                report["isolated_peak_rss"]["hook"].is_u64(),
                "isolated worker peak RSS must be reported"
            );
            assert!(report["isolated_peak_rss"]["query_store"].is_u64());
            assert!(report["isolated_peak_rss"]["token_queries"].is_u64());
        }
        assert_eq!(report["token_queries"]["store_backed"], true);
        assert_eq!(report["token_queries"]["graph_loaded_after"], false);
        assert_eq!(report["token_queries"]["all_deterministic"], true);
        assert_eq!(
            report["token_queries"]["all_expected_symbols_present"],
            true
        );
        assert_eq!(
            report["token_queries"]["entries"].as_array().unwrap().len(),
            16
        );
        assert!(
            report["token_queries"]["total_oracle_raw_tokens"]
                .as_u64()
                .unwrap()
                > 0
        );
        assert!(
            report["token_queries"]["total_kg_tokens_llm"]
                .as_u64()
                .unwrap()
                > 0
        );
        for metric in [
            "hook_1_file_ms",
            "hook_10_files_ms",
            "hook_100_files_ms",
            "query_neighborhood_ms",
            "query_impact_ms",
            "query_overview_ms",
            "cold_open_ms",
            "cold_query_ms",
            "eager_open_ms",
            "export_json_ms",
            "export_materialized_json_ms",
            "parse_cache_uncached_ms",
            "parse_cache_cached_ms",
            "f1_node_lookup_ms",
            "f1_node_scan_ms",
            "f1_edge_lookup_ms",
            "f1_edge_scan_ms",
            "f3_rebuild_chunked_ms",
            "f3_rebuild_single_ms",
            "f4_catchup_ms",
            "merge_precheck_ms",
        ] {
            assert!(
                report[metric]["p50_ms"].is_number(),
                "missing p50 for {metric}"
            );
            assert!(
                report[metric]["p95_ms"].is_number(),
                "missing p95 for {metric}"
            );
            assert_eq!(report[metric]["samples"], 1, "samples for {metric}");
            assert!(report[metric]["p50_ms"].as_f64().unwrap() >= 0.0);
            assert!(report[metric]["p95_ms"].as_f64().unwrap() >= 0.0);
        }

        assert_eq!(fs::read(&graph_path).unwrap(), before_bytes);
        assert_eq!(last_commit(repo.path()), before_cursor);
        assert!(
            !repo.path().join("src/rust/mod_0.rs").exists(),
            "benchmark fixture must stay in its temporary directory"
        );
    }

    #[test]
    fn f8_graph_bench_repo_mode_benchmarks_working_tree_without_mutating_it() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");
        write_file(
            repo.path(),
            "src/lib.rs",
            "pub fn bench_caller() { bench_target(); }\n",
        );
        write_file(
            repo.path(),
            "src/target.rs",
            "pub fn bench_target() -> u32 { 42 }\n",
        );
        assert_rusty_ok(repo.path(), &["add", "src/lib.rs"], "rusty add");
        assert_rusty_ok(repo.path(), &["add", "src/target.rs"], "rusty add");
        commit(repo.path(), "base");
        let before_cursor = last_commit(repo.path());
        let graph_path = repo.path().join(STORE_DIR).join("graph.redb");
        let before_bytes = fs::read(&graph_path).unwrap();

        let out = run_rusty_output(
            repo.path(),
            &[
                "graph",
                "bench",
                "--repo",
                ".",
                "--json",
                "--iterations",
                "2",
                "--warmup",
                "0",
                "--chunk-size",
                "16",
            ],
        );
        assert!(
            out.status.success(),
            "graph bench --repo failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&out.stdout)
            .expect("graph bench --repo --json must emit only valid JSON");
        assert_eq!(report["schema_version"], 1);
        let expected_name = repo.path().file_name().unwrap().to_str().unwrap();
        assert_eq!(report["repo_name"], expected_name);
        assert_eq!(report["source_files"], 2);
        assert_eq!(report["indexed_files"], 2);
        assert_eq!(report["source_files_match"], true);
        assert!(report["repo_raw_bytes"].as_u64().unwrap() > 0);
        assert!(report["repo_raw_tokens"].as_u64().unwrap() > 0);
        assert!(report["graph_nodes"].as_u64().unwrap() > 0);
        assert!(report["graph_edges"].as_u64().unwrap() > 0);
        assert!(report["store_bytes"].as_u64().unwrap() > 0);
        assert_eq!(report["store_verified"], true);
        assert_eq!(report["index_repository_ms"]["samples"], 2);
        assert_eq!(report["index_repository_ms"]["ops_per_sample"], 1);
        assert!(report["peak_rss_bytes"].is_u64() || report["peak_rss_bytes"].is_null());
        assert_eq!(report["store_backed"], true);
        assert_eq!(report["graph_loaded_after"], false);
        assert_eq!(report["all_deterministic"], true);
        assert_eq!(report["all_expected_content_present"], true);
        assert_eq!(report["all_json_valid"], true);
        assert_eq!(report["token_estimator"], "bytes_div_ceil_4");
        assert!(report["total_oracle_raw_tokens"].as_u64().unwrap() > 0);
        assert!(report["total_kg_tokens_llm"].as_u64().unwrap() > 0);
        assert!(
            report["task_targets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|target| target["primary_uri"]
                    .as_str()
                    .is_some_and(|uri| uri.starts_with("sym://")))
        );
        let entries = report["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 16);
        for entry in entries {
            let queries = entry["queries"].as_u64().unwrap();
            assert!(queries > 0);
            assert!(entry["warm_query_render_ms"]["samples"].as_u64().unwrap() >= queries * 2);
            assert!(
                entry["cold_open_query_render_ms"]["samples"]
                    .as_u64()
                    .unwrap()
                    >= queries * 2
            );
            assert_eq!(entry["warm_query_render_ms"]["ops_per_sample"], 1);
            assert_eq!(entry["cold_open_query_render_ms"]["ops_per_sample"], 1);
            assert!(
                entry["warm_query_render_ms"]["p99_ms"].as_f64().unwrap()
                    >= entry["warm_query_render_ms"]["p95_ms"].as_f64().unwrap()
            );
            assert!(
                entry["cold_open_query_render_ms"]["p99_ms"]
                    .as_f64()
                    .unwrap()
                    >= entry["cold_open_query_render_ms"]["p95_ms"]
                        .as_f64()
                        .unwrap()
            );
            assert!(entry["output_bytes"].as_u64().unwrap() > 0);
            assert!(entry["estimated_tokens"].as_u64().unwrap() > 0);
            assert!(entry["oracle_files"].as_u64().unwrap() > 0);
            assert!(entry["oracle_raw_tokens"].as_u64().unwrap() > 0);
            assert_eq!(entry["deterministic"], true);
            assert_eq!(entry["expected_content_present"], true);
            assert_eq!(entry["json_valid"], true);
        }

        assert_eq!(fs::read(&graph_path).unwrap(), before_bytes);
        assert_eq!(last_commit(repo.path()), before_cursor);
    }

    #[test]
    fn f8_graph_bench_baseline_gate_rejects_regression_and_accepts_waiver() {
        let repo = TempDir::new().expect("tempdir");
        assert_rusty_ok(repo.path(), &["init"], "rusty init");
        let baseline_path = repo.path().join("bench-baseline.json");
        let baseline_arg = baseline_path.to_string_lossy().to_string();
        let common = [
            "graph",
            "bench",
            "--json",
            "--iterations",
            "1",
            "--files",
            "12",
            "--functions",
            "1",
            "--warmup",
            "0",
            "--chunk-size",
            "4",
        ];

        let save = run_rusty_output(
            repo.path(),
            &[
                common.as_slice(),
                &["--save-baseline", baseline_arg.as_str()],
            ]
            .concat(),
        );
        assert!(
            save.status.success(),
            "saving baseline failed: {}",
            String::from_utf8_lossy(&save.stderr)
        );
        let mut baseline: serde_json::Value =
            serde_json::from_slice(&save.stdout).expect("valid JSON report");
        // Make every other p95 comfortably high so the tiny fixture's noise
        // cannot accidentally trip a second metric; only one metric regresses.
        if let Some(object) = baseline.as_object_mut() {
            for (key, metric) in object.iter_mut() {
                if metric.get("p95_ms").is_some() {
                    if key == "query_overview_ms" {
                        metric["p95_ms"] = serde_json::json!(0.0);
                    } else {
                        metric["p95_ms"] = serde_json::json!(1_000_000_000.0);
                    }
                }
            }
        }
        if let Some(entries) = baseline["token_queries"]["entries"].as_array_mut() {
            for entry in entries {
                entry["warm_query_render_ms"]["p95_ms"] = serde_json::json!(1_000_000_000.0);
                entry["cold_open_query_render_ms"]["p95_ms"] = serde_json::json!(1_000_000_000.0);
            }
        }
        fs::write(
            &baseline_path,
            serde_json::to_string_pretty(&baseline).unwrap(),
        )
        .unwrap();

        let candidate = repo.path().join("candidate.json");
        fs::write(&candidate, "previous").unwrap();
        let rejected = run_rusty_output(
            repo.path(),
            &[
                common.as_slice(),
                &[
                    "--baseline",
                    baseline_arg.as_str(),
                    "--save-baseline",
                    "candidate.json",
                ],
            ]
            .concat(),
        );
        assert_eq!(fs::read_to_string(candidate).unwrap(), "previous");
        assert!(
            !rejected.status.success(),
            "regression gate should fail on a p95 regression"
        );
        let stderr = String::from_utf8_lossy(&rejected.stderr);
        assert!(
            stderr.contains("benchmark regression gate failed"),
            "unexpected gate error: {stderr}"
        );
        let rejected_report: serde_json::Value =
            serde_json::from_slice(&rejected.stdout).expect("report JSON on gate failure");
        assert_eq!(rejected_report["comparison"]["passed"], false);
        assert!(
            rejected_report["comparison"]["failed_metrics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|metric| metric == "query_overview_ms")
        );

        let waived = run_rusty_output(
            repo.path(),
            &[
                common.as_slice(),
                &[
                    "--baseline",
                    baseline_arg.as_str(),
                    "--waive",
                    "query_overview_ms=documented fixture noise",
                ],
            ]
            .concat(),
        );
        assert!(
            waived.status.success(),
            "waived regression should pass: {}",
            String::from_utf8_lossy(&waived.stderr)
        );
        let waived_report: serde_json::Value =
            serde_json::from_slice(&waived.stdout).expect("waived report JSON");
        assert_eq!(waived_report["comparison"]["passed"], true);
        assert_eq!(
            waived_report["comparison"]["waivers"][0]["metric"],
            "query_overview_ms"
        );
        assert_eq!(
            waived_report["comparison"]["waivers"][0]["reason"],
            "documented fixture noise"
        );
    }
}
