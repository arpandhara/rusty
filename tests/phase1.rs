#[path = "support/repo.rs"]
mod fixture;
use fixture::Repo;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;

fn hash(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

#[test]
fn writers_and_previews_respect_lock_and_pending_journals() {
    let repo = Repo::new();
    repo.base();
    repo.put("file", "dirty");
    let paths = [
        "file",
        ".rusty/index",
        ".rusty/refs/heads/main",
        ".rusty/config",
    ];
    let before = paths.map(|p| repo.read(p));
    for (marker, data, error) in [
        (
            ".rusty/lock",
            format!("pid: {}\n", std::process::id()),
            "locked",
        ),
        (
            ".rusty/operations/active.json",
            "{}".into(),
            "recovery required",
        ),
        (
            ".rusty/transactions/active.json",
            "{}".into(),
            "recovery required",
        ),
    ] {
        repo.put(marker, &data);
        for args in [
            &["add", "file"][..],
            &["commit", "-m", "blocked"],
            &["rm", "--cached", "file"],
            &["branch", "blocked"],
            &["remote", "add", "origin", "https://example.org"],
            &["stash"],
            &["checkout", "topic"],
            &["reset", "--hard", "--dry-run"],
            &["recover", "reset", "--json"],
            &["write-tree"],
            &["hash-object", "file"],
        ] {
            repo.refuse(args, error);
        }
        assert_eq!(before, paths.map(|p| repo.read(p)));
        assert_eq!(repo.read(marker), data.as_bytes());
        fs::remove_file(repo.root.join(marker)).unwrap();
    }
}

#[test]
fn cli_recovery_preserves_edits_and_retries_from_before_image() {
    let repo = Repo::new();
    repo.base();
    let old = hash(b"base");
    repo.put(&format!(".rusty/transactions/undo-test/{old}"), "base");
    let journal = json!({"version":1,"id":"undo-test","command":"checkout","changes":[
        {"target":{"File":"file"},"before":old,"after":hash(b"new"),"mode":null}
    ]});
    repo.put(".rusty/transactions/active.json", journal.to_string());
    repo.put("file", "later");
    repo.refuse(&["recover", "operation"], "Intervening edit");
    assert_eq!(repo.read("file"), b"later");
    repo.put("file", "new");
    repo.run(&["recover", "operation"]);
    assert_eq!(repo.read("file"), b"base");
    assert!(!repo.root.join(".rusty/transactions/active.json").exists());
    repo.run(&["checkout", "topic"]);
}

#[test]
fn corrupt_objects_never_advance_index_or_head() {
    let repo = Repo::new();
    repo.base();
    let index = repo.read(".rusty/index");
    let tip = repo.read(".rusty/refs/heads/main");
    let blob = format!(".rusty/objects/blobs/{}", hash(b"new"));
    repo.put(&blob, "wrong");
    repo.put("file", "new");
    repo.refuse(&["add", "file"], "corrupt object");
    assert_eq!(repo.read(&blob), b"wrong");
    assert_eq!(repo.read(".rusty/index"), index);
    let commit: Value = serde_json::from_slice(&repo.read(&format!(
        ".rusty/objects/commits/{}",
        String::from_utf8_lossy(&tip).trim()
    )))
    .unwrap();
    let tree = format!(".rusty/objects/trees/{}", commit["tree"].as_str().unwrap());
    repo.put(&tree, b"{}");
    repo.refuse(&["commit", "-m", "blocked"], "corrupt object");
    repo.refuse(&["checkout", "topic"], "Corrupt tree");
    assert_eq!(repo.read(".rusty/refs/heads/main"), tip);
    assert_eq!(repo.read(&tree), b"{}");
}

#[test]
fn unsafe_branches_revisions_and_index_collisions_fail_before_publish() {
    let repo = Repo::new();
    repo.base();
    let tip = repo.read(".rusty/refs/heads/main");
    repo.refuse(&["branch", "../../config"], "Unsafe ref");
    repo.refuse(&["merge", "../HEAD"], "Unsafe revision");
    repo.refuse(&["rebase", "../HEAD"], "Unsafe revision");
    repo.put(".rusty/HEAD", "ref: refs/heads/../../config\n");
    repo.refuse(&["commit", "-m", "blocked"], "Unsafe ref");
    repo.put(".rusty/HEAD", "ref: refs/heads/main\n");
    let mut index: Value = serde_json::from_slice(&repo.read(".rusty/index")).unwrap();
    index["entries"]["file/sub"] = index["entries"]["file"].clone();
    repo.put(".rusty/index", index.to_string());
    repo.refuse(&["commit", "-m", "blocked"], "collision");
    assert_eq!(repo.read(".rusty/refs/heads/main"), tip);
}

#[test]
fn filtered_reset_cannot_create_an_invalid_index() {
    let repo = Repo::new();
    repo.stage("a/b", "nested");
    repo.run(&["commit", "-m", "nested"]);
    fs::remove_dir_all(repo.root.join("a")).unwrap();
    repo.run(&["add", "a/b"]);
    repo.stage("a", "flat");
    let before = repo.read(".rusty/index");
    repo.refuse(&["reset", "--index", "--yes", "--", "a/b"], "collision");
    assert_eq!(repo.read(".rusty/index"), before);
    assert_eq!(repo.read("a"), b"flat");
    assert!(!repo.root.join(".rusty/operations/active.json").exists());
    repo.run(&["reset", "--index", "--yes", "--", "a"]);
    repo.run(&["fsck"]);
}

#[test]
fn stash_pop_checks_both_snapshots_and_fsck_retains_them() {
    let repo = Repo::new();
    repo.base();
    repo.stage("file", "staged");
    repo.put("file", "unstaged");
    repo.run(&["stash", "push"]);
    let store = repo.read(".rusty/stashes.json");
    let out = repo.command(&["fsck", "--json", "--unreachable"]);
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(out.status.success(), "{report}");
    assert_eq!(report["stats"]["unreachable_objects_count"], 0);
    let staged = format!(".rusty/objects/blobs/{}", hash(b"staged"));
    repo.put(&staged, b"damaged");
    repo.refuse(&["stash", "pop"], "corrupt object");
    assert_eq!(repo.read("file"), b"base");
    assert_eq!(repo.read(".rusty/stashes.json"), store);
    repo.put(&staged, b"staged");
    repo.run(&["stash", "pop"]);
    assert_eq!(repo.read("file"), b"unstaged");
    let index: Value = serde_json::from_slice(&repo.read(".rusty/index")).unwrap();
    assert_eq!(index["entries"]["file"]["blob_hash"], hash(b"staged"));
}

#[test]
fn conflict_pause_allows_staging_deletion_but_blocks_unrelated_writers() {
    let repo = Repo::new();
    repo.base();
    repo.run(&["checkout", "topic"]);
    repo.stage("file", "theirs");
    repo.run(&["commit", "-m", "theirs"]);
    repo.run(&["checkout", "main"]);
    fs::remove_file(repo.root.join("file")).unwrap();
    repo.run(&["add", "file"]);
    repo.run(&["commit", "-m", "delete"]);
    repo.run(&["merge", "topic"]);
    repo.refuse(&["branch", "blocked"], "Merge in progress");
    repo.refuse(&["commit", "-m", "blocked"], "unresolved");
    assert_eq!(repo.read("file"), b"theirs");
    repo.run(&["merge", "--abort"]);
    assert!(!repo.root.join("file").exists());
    repo.run(&["merge", "topic"]);
    fs::remove_file(repo.root.join("file")).unwrap();
    repo.run(&["add", "file"]);
    repo.run(&["commit", "-m", "resolve by deletion"]);
    assert!(!repo.root.join("file").exists());
    for marker in ["MERGE_HEAD", "MERGE_STATE", "transactions/active.json"] {
        assert!(!repo.root.join(".rusty").join(marker).exists());
    }
    repo.run(&["fsck"]);
}

#[test]
fn rebase_can_abort_or_skip_a_delete_modify_conflict() {
    let repo = Repo::new();
    repo.base();
    fs::remove_file(repo.root.join("file")).unwrap();
    repo.run(&["add", "file"]);
    repo.run(&["commit", "-m", "delete"]);
    let main = repo.read(".rusty/refs/heads/main");
    repo.run(&["checkout", "topic"]);
    repo.stage("file", "changed");
    repo.run(&["commit", "-m", "modify"]);
    let topic = repo.read(".rusty/refs/heads/topic");
    repo.run(&["rebase", "main"]);
    repo.refuse(&["rebase", "--continue"], "Unresolved");
    repo.run(&["rebase", "--abort"]);
    assert_eq!(repo.read("file"), b"changed");
    assert_eq!(repo.read(".rusty/refs/heads/topic"), topic);
    repo.run(&["rebase", "main"]);
    repo.run(&["rebase", "--skip"]);
    assert!(!repo.root.join("file").exists());
    assert_eq!(repo.read(".rusty/refs/heads/topic"), main);
    repo.run(&["fsck"]);
}
