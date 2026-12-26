//! Integration tests for `rusty diff`.
//!
//! These drive the installed binary so they exercise argument parsing, revision
//! resolution, the worktree/index sides, and every renderer together. Graph
//! updates are disabled by default (`RUSTY_KG=0`) so diff tests stay fast and
//! isolated; the semantic tests opt back in.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use tempfile::TempDir;

const RUSTY: &str = env!("CARGO_BIN_EXE_rusty");

fn run_rusty_env(repo: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(RUSTY);
    cmd.current_dir(repo)
        .args(args)
        .env("RUSTY_GLOBAL_IGNORE", "")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd
}

fn run_rusty(repo: &Path, args: &[&str]) -> Command {
    run_rusty_env(repo, args, &[("RUSTY_KG", "0")])
}

fn output(repo: &Path, args: &[&str]) -> std::process::Output {
    run_rusty(repo, args).output().expect("failed to run rusty")
}

fn assert_ok(repo: &Path, args: &[&str]) -> String {
    let out = output(repo, args);
    assert!(
        out.status.success(),
        "rusty {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn assert_err_contains(repo: &Path, args: &[&str], needle: &str) {
    let out = output(repo, args);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "rusty {:?} unexpectedly succeeded:\nstdout: {}",
        args,
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        stderr.to_lowercase().contains(&needle.to_lowercase()),
        "expected {needle:?} in stderr:\n{stderr}"
    );
}

fn write_file(repo: &Path, rel: &str, content: &str) {
    let path = repo.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn write_bytes(repo: &Path, rel: &str, content: &[u8]) {
    let path = repo.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut file = fs::File::create(path).unwrap();
    file.write_all(content).unwrap();
}

fn init_repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    assert_ok(dir.path(), &["init"]);
    dir
}

/// Initialize with graph updates enabled; used by the semantic tests.
#[cfg(feature = "knowledge-graph")]
fn init_graph_repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    let out = run_rusty_env(dir.path(), &["init"], &[("RUSTY_KG", "1")])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    dir
}

fn commit_all(repo: &Path, message: &str) {
    assert_ok(repo, &["add", "."]);
    assert_ok(repo, &["commit", "--message", message]);
}

#[test]
fn unified_diff_shows_removed_and_added_lines() {
    let repo = init_repo();
    write_file(repo.path(), "src/lib.rs", "fn a() {\n    1\n}\n");
    commit_all(repo.path(), "base");

    write_file(repo.path(), "src/lib.rs", "fn a() {\n    2\n}\n");
    let out = assert_ok(repo.path(), &["diff"]);

    assert!(
        out.contains("diff --git a/src/lib.rs b/src/lib.rs"),
        "header missing:\n{out}"
    );
    assert!(out.contains("-    1"), "removed line missing:\n{out}");
    assert!(out.contains("+    2"), "added line missing:\n{out}");
}

#[test]
fn context_lines_are_configurable() {
    let repo = init_repo();
    let old: String = (1..=20).map(|i| format!("line {i}\n")).collect();
    commit_all_with(repo.path(), &[("src/long.rs", &old)], "base");

    let mut new = old.clone();
    new = new.replace("line 10\n", "changed 10\n");
    write_file(repo.path(), "src/long.rs", &new);

    let out = assert_ok(repo.path(), &["diff", "-u", "1"]);
    let context_lines = out
        .lines()
        .filter(|line| line.starts_with(" line "))
        .count();
    assert_eq!(
        context_lines, 2,
        "expected one context line per side:\n{out}"
    );
}

fn commit_all_with(repo: &Path, files: &[(&str, &str)], message: &str) {
    for (path, body) in files {
        write_file(repo, path, body);
    }
    commit_all(repo, message);
}

#[test]
fn ignored_directories_still_include_tracked_files_and_globs_respect_components() {
    let repo = init_repo();
    let root = repo.path();
    write_file(root, "out/known.rs", "before\n");
    commit_all(root, "tracked");
    write_file(root, ".rustyignore", "out/\n*.secret\n");
    write_file(root, "out/known.rs", "after\n");
    write_file(root, "out/hidden.rs", "private\n");
    write_file(root, "nested/key.secret", "private\n");
    write_file(root, "outside/file.rs", "public\n");
    let all = assert_ok(root, &["diff"]);
    assert!(all.contains("+after") && all.contains("+public"), "{all}");
    assert!(!all.contains("private"), "{all}");
    for path in ["out", "out/*.rs", "./out/**"] {
        let filtered = assert_ok(root, &["diff", "--", path]);
        assert!(
            filtered.contains("+after") && !filtered.contains("+public"),
            "{filtered}"
        );
    }
    assert_err_contains(
        root,
        &["diff", "--rename-similarity", "101"],
        "invalid value",
    );
}

#[test]
fn invalid_utf8_and_late_nul_keep_binary_operations() {
    let dir = init_repo();
    let root = dir.path();
    write_bytes(root, "old", b"old\xff");
    write_bytes(root, "gone", b"gone\xfe");
    commit_all(root, "binary");
    fs::rename(root.join("old"), root.join("renamed")).unwrap();
    fs::remove_file(root.join("gone")).unwrap();
    let mut bytes = vec![b'x'; 9000];
    bytes.push(0);
    write_bytes(root, "added", &bytes);
    let output = assert_ok(root, &["diff", "-M", "--json"]);
    let value: serde_json::Value = serde_json::from_str(&output).unwrap();
    let files = value["files"].as_array().unwrap();
    assert_eq!(files[0]["status"], "Added");
    assert_eq!(files[1]["status"], "Deleted");
    assert_eq!(files[2]["status"]["Renamed"]["from"], "old");
    assert!(
        files
            .iter()
            .all(|f| f["binary"].is_object() && f["hunks"] == serde_json::json!([]))
    );
}

#[test]
fn unified_patches_apply_with_touching_context_zero_ranges_and_missing_lf() {
    let repo = init_repo();
    let root = repo.path();
    let old = "one\r\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nend";
    let new = "one\r\ninsert\ntwo\nthree\nfour\nfive\nseven\neight\nnine\nend\n";
    write_file(root, "a", old);
    write_file(root, "b", "same\n");
    commit_all(root, "before");
    for context in ["0", "2", "3", "9"] {
        write_file(root, "a", new);
        write_file(root, "b", "same");
        let patch = assert_ok(root, &["diff", "--context", context, "--color", "never"]);
        assert_eq!(
            patch.matches("\\ No newline at end of file").count(),
            2,
            "{patch}"
        );
        if context == "0" {
            assert!(patch.contains("@@ -1,0 +2,1 @@"), "{patch}");
            assert!(patch.contains("@@ -6,1 +6,0 @@"), "{patch}");
        }
        write_file(root, "a", old);
        write_file(root, "b", "same\n");
        let mut apply = Command::new("git")
            .current_dir(root)
            .args(["apply", "--unidiff-zero", "--whitespace=nowarn", "-"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        apply
            .stdin
            .take()
            .unwrap()
            .write_all(patch.as_bytes())
            .unwrap();
        assert!(apply.wait().unwrap().success(), "{patch}");
        assert_eq!(fs::read(root.join("a")).unwrap(), new.as_bytes());
        assert_eq!(fs::read(root.join("b")).unwrap(), b"same");
    }
}

#[test]
fn unicode_columns_align_at_grapheme_boundaries() {
    use unicode_width::UnicodeWidthStr;
    let dir = init_repo();
    let root = dir.path();
    write_file(root, "a", &format!("{}界abc\n", "x".repeat(74)));
    commit_all(root, "wide");
    write_file(root, "a", &"e\u{301}👩‍💻".repeat(50));
    let out = assert_ok(
        root,
        &["diff", "--format", "side-by-side", "--color", "never"],
    );
    let widths: Vec<_> = out
        .lines()
        .filter_map(|l| l.split_once('|'))
        .map(|(left, _)| left.width())
        .collect();
    assert_eq!(widths, vec![84, 84], "{out}");
    assert!(out.contains('…') && out.contains("\\ No newline"));
}

#[test]
fn shared_revisions_accept_non_origin_remotes_and_ancestry() {
    let dir = init_repo();
    let root = dir.path();
    write_file(root, "a", "one\n");
    commit_all(root, "one");
    let id = fs::read_dir(root.join(".rusty/objects/commits"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name()
        .into_string()
        .unwrap();
    write_file(root, ".rusty/refs/remotes/team/topic", &id);
    write_file(root, "a", "two\n");
    commit_all(root, "two");
    let expected = assert_ok(root, &["diff", "HEAD^", "HEAD"]);
    assert!(expected.contains("+two"));
    for from in ["team/topic", "HEAD~1", &id[..12]] {
        assert_eq!(assert_ok(root, &["diff", from, "HEAD"]), expected);
    }
}

#[test]
fn json_format_has_stable_schema_version() {
    let repo = init_repo();
    write_file(repo.path(), "src/lib.rs", "fn a() {}\n");
    commit_all(repo.path(), "base");
    write_file(repo.path(), "src/lib.rs", "fn a() {}\nfn b() {}\n");

    for args in [&["diff", "--json"][..], &["diff", "--format", "json"][..]] {
        let out = assert_ok(repo.path(), args);
        let value: serde_json::Value = serde_json::from_str(&out).expect("valid JSON");
        assert_eq!(value["schema_version"], 2);
        assert_eq!(value["files"][0]["path"], "src/lib.rs");
        assert_eq!(value["files"][0]["hunks"][0]["lines"][1]["type"], "Add");
        assert_eq!(value["files"][0]["added_lines"], 1);
    }
}

#[test]
fn stat_and_numstat_flags_match_format_values() {
    let repo = init_repo();
    write_file(repo.path(), "a.txt", "one\n");
    write_file(repo.path(), "b.txt", "two\n");
    commit_all(repo.path(), "base");
    write_file(repo.path(), "a.txt", "one\nmore\n");
    write_file(repo.path(), "b.txt", "changed\n");

    let stat = assert_ok(repo.path(), &["diff", "--stat"]);
    assert!(stat.contains("a.txt"), "{stat}");
    assert!(stat.contains("b.txt"), "{stat}");

    let numstat = assert_ok(repo.path(), &["diff", "--numstat"]);
    assert!(
        numstat.lines().any(|line| line == "1\t0\ta.txt"),
        "unexpected numstat:\n{numstat}"
    );
    assert!(
        numstat.lines().any(|line| line == "1\t1\tb.txt"),
        "unexpected numstat:\n{numstat}"
    );

    assert_eq!(stat, assert_ok(repo.path(), &["diff", "--format", "stat"]));
    assert_eq!(
        numstat,
        assert_ok(repo.path(), &["diff", "--format", "numstat"])
    );
}

#[test]
fn cached_compares_index_against_head() {
    let repo = init_repo();
    write_file(repo.path(), "staged.rs", "fn a() {}\n");
    write_file(repo.path(), "unstaged.rs", "fn u() {}\n");
    commit_all(repo.path(), "base");

    write_file(repo.path(), "staged.rs", "fn a() {}\nfn b() {}\n");
    assert_ok(repo.path(), &["add", "staged.rs"]);
    write_file(repo.path(), "unstaged.rs", "fn u() {}\nfn v() {}\n");

    let cached = assert_ok(repo.path(), &["diff", "--cached"]);
    assert!(
        cached.contains("+fn b() {}"),
        "staged addition missing:\n{cached}"
    );
    assert!(
        !cached.contains("unstaged.rs"),
        "--cached leaked the worktree:\n{cached}"
    );

    // The default diff is worktree-vs-HEAD, so it sees both the staged and the
    // unstaged change (unlike `git diff`, which compares worktree to index).
    let worktree = assert_ok(repo.path(), &["diff"]);
    assert!(worktree.contains("staged.rs"), "{worktree}");
    assert!(worktree.contains("+fn v() {}"), "{worktree}");
}

#[test]
fn pathspec_limits_output_to_matching_files() {
    let repo = init_repo();
    write_file(repo.path(), "src/a.rs", "fn a() {}\n");
    write_file(repo.path(), "src/b.rs", "fn b() {}\n");
    commit_all(repo.path(), "base");
    write_file(repo.path(), "src/a.rs", "fn a() {}\nfn aa() {}\n");
    write_file(repo.path(), "src/b.rs", "fn b() {}\nfn bb() {}\n");

    let out = assert_ok(repo.path(), &["diff", "--", "src/a.rs"]);
    assert!(out.contains("src/a.rs"), "{out}");
    assert!(!out.contains("src/b.rs"), "pathspec leaked:\n{out}");
}

#[test]
fn exact_rename_checks_the_shared_blob_even_when_mapped() {
    let repo = init_repo();
    let root = repo.path();
    write_bytes(root, "old", &vec![b'x'; 300_000]);
    commit_all(root, "before");
    fs::rename(root.join("old"), root.join("new")).unwrap();
    commit_all(root, "after");
    let args = ["diff", "-M", "--json", "HEAD~1", "HEAD", "--", "old"];
    let report: serde_json::Value = serde_json::from_str(&assert_ok(root, &args)).unwrap();
    let file = &report["files"][0];
    assert_eq!(file["path"], "new");
    assert_eq!(file["status"]["Renamed"]["from"], "old");
    assert_eq!(file["old_hash"], file["new_hash"]);
    assert_eq!(file["hunks"], serde_json::json!([]));
    let blob = root
        .join(".rusty/objects/blobs")
        .join(file["old_hash"].as_str().unwrap());
    fs::write(blob, vec![b'y'; 300_000]).unwrap();
    assert_err_contains(root, &args, "Corrupt blob object");
}

#[test]
fn rename_detection_reports_source_and_target() {
    let repo = init_repo();
    write_file(repo.path(), "old.rs", "fn a() {}\nfn b() {}\nfn c() {}\n");
    commit_all(repo.path(), "base");

    fs::rename(repo.path().join("old.rs"), repo.path().join("new.rs")).unwrap();
    // A small edit still clears the default 50% similarity threshold.
    write_file(repo.path(), "new.rs", "fn a() {}\nfn b() {}\nfn C() {}\n");

    let out = assert_ok(repo.path(), &["diff", "--find-renames"]);
    assert!(out.contains("rename from old.rs"), "{out}");
    assert!(out.contains("rename to new.rs"), "{out}");
    assert!(out.contains("-fn c() {}"), "{out}");
    assert!(out.contains("+fn C() {}"), "{out}");

    let without = assert_ok(repo.path(), &["diff"]);
    assert!(!without.contains("rename from"), "{without}");
}

#[test]
fn binary_files_are_summarized_not_dumped() {
    let repo = init_repo();
    write_bytes(repo.path(), "asset.bin", b"head\x00old\x00tail");
    commit_all(repo.path(), "base");
    write_bytes(repo.path(), "asset.bin", b"head\x00new\x00tail!");

    let out = assert_ok(repo.path(), &["diff"]);
    assert!(out.contains("Binary files asset.bin"), "{out}");
    assert!(out.contains("differ"), "{out}");
    assert!(!out.contains('\u{0}'), "raw binary leaked to stdout");

    let numstat = assert_ok(repo.path(), &["diff", "--numstat"]);
    assert!(
        numstat.lines().any(|line| line == "-\t-\tasset.bin"),
        "unexpected numstat:\n{numstat}"
    );
}

#[test]
fn side_by_side_format_has_two_columns() {
    let repo = init_repo();
    write_file(repo.path(), "src/lib.rs", "fn a() {\n    1\n}\n");
    commit_all(repo.path(), "base");
    write_file(repo.path(), "src/lib.rs", "fn a() {\n    2\n}\n");

    let out = assert_ok(repo.path(), &["diff", "--format", "side-by-side"]);
    assert!(out.contains('|'), "missing column separator:\n{out}");
    assert!(out.contains('1'), "{out}");
    assert!(out.contains('2'), "{out}");
}

#[test]
fn mutually_exclusive_output_flags_are_rejected() {
    let repo = init_repo();
    write_file(repo.path(), "a.txt", "one\n");
    commit_all(repo.path(), "base");

    assert_err_contains(
        repo.path(),
        &["diff", "--stat", "--json"],
        "cannot be used with",
    );
}

#[cfg(feature = "knowledge-graph")]
#[test]
fn semantic_diff_reports_definitions_and_callers() {
    let repo = init_graph_repo();
    let baseline = "pub fn save() -> u32 {\n    1\n}\n\npub fn load() -> u32 {\n    save()\n}\n";
    write_file(repo.path(), "src/lib.rs", baseline);

    // Graph updates must stay enabled for this test.
    for args in [&["add", "."][..], &["commit", "--message", "base"][..]] {
        let out = run_rusty_env(repo.path(), args, &[("RUSTY_KG", "1")])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "rusty {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    write_file(
        repo.path(),
        "src/lib.rs",
        "pub fn save() -> u32 {\n    2\n}\n\npub fn load() -> u32 {\n    save()\n}\n",
    );

    let out = run_rusty_env(repo.path(), &["diff", "--semantic"], &[("RUSTY_KG", "1")])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("semantic: definitions"), "{stdout}");
    assert!(stdout.contains("function save"), "{stdout}");
    assert!(stdout.contains("callers:"), "{stdout}");
    assert!(stdout.contains("load"), "{stdout}");

    let json = run_rusty_env(
        repo.path(),
        &["diff", "--semantic", "--json"],
        &[("RUSTY_KG", "1")],
    )
    .output()
    .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&json.stdout).expect("semantic JSON");
    assert_eq!(value["files"][0]["semantic"]["symbols"][0]["name"], "save");
}

#[cfg(not(feature = "knowledge-graph"))]
#[test]
fn semantic_requires_the_knowledge_graph_feature() {
    let repo = init_repo();
    write_file(repo.path(), "src/lib.rs", "fn a() {}\n");
    commit_all(repo.path(), "base");
    write_file(repo.path(), "src/lib.rs", "fn a() {}\nfn b() {}\n");

    assert_err_contains(
        repo.path(),
        &["diff", "--semantic"],
        "requires a build with the `knowledge-graph` feature",
    );
}
