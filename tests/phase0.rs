use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::time::Duration;

#[path = "support/repo.rs"]
mod fixture;
use fixture::Repo;

impl Repo {
    fn remote(&self, server: &str, destination: &str) {
        let creds = json!({"server":server,"email":"test@example.org","token":"test-secret"});
        fs::write(self.home.join(".rusty/credentials.json"), creds.to_string()).unwrap();
        self.put(
            ".rusty/config",
            json!({"remotes":{"origin":format!("{destination}/repo")}}).to_string(),
        );
    }
}

#[test]
fn checkout_preserves_staged_add_modify_and_delete_before_tracking() {
    for change in ["add", "modify", "delete"] {
        let repo = Repo::new();
        repo.base();
        repo.put(
            ".rusty/refs/remotes/origin/incoming",
            repo.read(".rusty/refs/heads/main"),
        );
        match change {
            "add" => repo.stage("added", "mine"),
            "modify" => repo.stage("file", "mine"),
            _ => repo.run(&["rm", "--cached", "file"]),
        }
        let path = if change == "add" { "added" } else { "file" };
        let before = [path, ".rusty/index", ".rusty/HEAD"].map(|p| repo.read(p));
        repo.refuse(&["checkout", "incoming"], "staged changes");
        assert_eq!(
            before,
            [path, ".rusty/index", ".rusty/HEAD"].map(|p| repo.read(p))
        );
        assert!(!repo.root.join(".rusty/refs/heads/incoming").exists());
    }
}

#[test]
fn merge_checks_delete_modify_before_any_clean_write() {
    let repo = Repo::new();
    repo.base();
    repo.run(&["checkout", "topic"]);
    repo.stage("file", "incoming");
    repo.stage("keep", "incoming clean change");
    repo.run(&["commit", "-m", "modify"]);
    repo.run(&["checkout", "main"]);
    repo.run(&["rm", "--cached", "file"]);
    repo.run(&["commit", "-m", "delete"]);
    repo.put("file", "my untracked work");
    let paths = ["file", "keep", ".rusty/index", ".rusty/refs/heads/main"];
    let before = paths.map(|p| repo.read(p));
    repo.refuse(&["merge", "topic"], "untracked");
    assert_eq!(before, paths.map(|p| repo.read(p)));
    assert!(!repo.root.join(".rusty/MERGE_HEAD").exists());
}

#[test]
fn rebase_checks_clean_and_conflict_only_paths_introduced_by_replay() {
    for conflict in [true, false] {
        let repo = Repo::new();
        repo.base();
        let path = if conflict { "file" } else { "new" };
        if conflict {
            repo.run(&["rm", "--cached", path]);
            fs::remove_file(repo.root.join(path)).unwrap();
        }
        repo.stage("keep", "upstream");
        repo.run(&["commit", "-m", "upstream"]);
        repo.run(&["checkout", "topic"]);
        repo.stage(path, "first replay");
        repo.stage("other", "clean change");
        repo.run(&["commit", "-m", "introduce"]);
        repo.run(&["rm", "--cached", path]);
        repo.run(&["commit", "-m", "remove at tip"]);
        repo.put(path, "my untracked work");
        let tip = repo.read(".rusty/refs/heads/topic");
        repo.refuse(&["rebase", "main"], "untracked");
        assert_eq!(repo.read(path), b"my untracked work");
        assert_eq!(repo.read(".rusty/refs/heads/topic"), tip);
        assert!(!repo.root.join("other").exists());
        repo.run(&["rebase", "--abort"]);
        assert_eq!(repo.read(path), b"my untracked work");
        assert_eq!(repo.read("other"), b"clean change");
    }
}

#[test]
fn checkout_refuses_blocking_parent_and_preserves_temp_lookalikes() {
    let repo = Repo::new();
    repo.base();
    repo.stage("dir/nested", "tracked");
    repo.run(&["commit", "-m", "nested"]);
    repo.run(&["checkout", "topic"]);
    repo.put("dir", "untracked");
    repo.refuse(&["checkout", "main"], "untracked");
    assert_eq!(repo.read("dir"), b"untracked");
    fs::remove_file(repo.root.join("dir")).unwrap();
    repo.put(".file.rusty-tmp-checkout", "mine");
    repo.run(&["checkout", "main"]);
    assert_eq!(repo.read(".file.rusty-tmp-checkout"), b"mine");
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn object(kind: &str, data: &[u8]) -> Value {
    json!({"type":kind, "hash":hash(data), "data":BASE64.encode(data), "encoding":"base64"})
}

// One connection per response, matching the sequential client. Bound the wait
// so that a missing request is a test failure rather than a hung test suite.
fn server(responses: Vec<(u16, Value)>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", socket.local_addr().unwrap());
    socket.set_nonblocking(true).unwrap();
    let handle = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for (status, body) in responses {
            let start = std::time::Instant::now();
            let mut stream = loop {
                match socket.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && start.elapsed() < Duration::from_secs(10) =>
                    {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Err(e) => panic!("Expected another request: {e}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert!(reader.read_line(&mut headers).unwrap() > 0);
            }
            let lower = headers.to_lowercase();
            let len = lower
                .lines()
                .find_map(|s| s.strip_prefix("content-length: "))
                .unwrap_or("0")
                .parse()
                .unwrap();
            let mut data = vec![0; len];
            reader.read_exact(&mut data).unwrap();
            requests.push(format!("{lower}{}", String::from_utf8(data).unwrap()));
            let location = if status == 307 {
                format!("Location: {}\r\n", body.as_str().unwrap())
            } else {
                String::new()
            };
            let body = body.to_string();
            write!(stream, "HTTP/1.1 {status} Test\r\n{location}Content-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{body}", body.len()).unwrap();
        }
        requests
    });
    (origin, handle)
}

#[test]
fn push_negotiates_only_missing_objects_and_stops_on_invalid_checks() {
    let repo = Repo::new();
    repo.stage("file", "payload");
    repo.run(&["commit", "-m", "tip"]);
    let tip = String::from_utf8(repo.read(".rusty/refs/heads/main")).unwrap();
    let tip = tip.trim();
    let commit: Value =
        serde_json::from_slice(&repo.read(&format!(".rusty/objects/commits/{tip}"))).unwrap();
    let blob = hash(b"payload");
    let check = json!({"existing":[tip,commit["tree"]],"missing":[blob]});
    let (origin, handle) = server(vec![
        (403, json!({})),
        (200, json!({"existing":[tip],"missing":[]})),
        (200, check.clone()),
        (500, json!({})),
        (200, check),
        (200, json!({})),
        (200, json!({})),
    ]);
    repo.remote(&origin, &origin);
    repo.refuse(&["push"], "403");
    repo.refuse(&["push"], "Incomplete object check");
    repo.refuse(&["push"], "500");
    repo.run(&["push"]);
    let requests = handle.join().unwrap();
    assert!(requests[5].starts_with("post /repo/objects/batch-store "));
    let upload: Value =
        serde_json::from_str(requests[5].split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(upload, json!({"objects":[object("blob", b"payload")]}));
    assert!(requests[6].starts_with("post /repo/refs "));
}

#[test]
fn fetch_refuses_incomplete_history_then_repairs_cached_descendants() {
    let repo = Repo::new();
    let blob = object("blob", b"content");
    let tree = object(
        "tree",
        json!({"entries":[{"name":"file","object_type":"blob","object_hash":blob["hash"]}]})
            .to_string()
            .as_bytes(),
    );
    let commit = object(
        "commit",
        json!({"message":"tip","tree":tree["hash"],"parents":[]})
            .to_string()
            .as_bytes(),
    );
    let refs = json!({"branches":[{"branch":"main","commitHash":commit["hash"]}]});
    let mut bad = blob.clone();
    bad["data"] = json!(BASE64.encode(b"corrupt"));
    let (origin, handle) = server(vec![
        (200, refs.clone()),
        (200, json!({"objects":[commit]})),
        (200, json!({"objects":[tree]})),
        (200, json!({"objects":[]})),
        (200, refs.clone()),
        (200, json!({"objects":[bad]})),
        (200, refs.clone()),
        (404, json!({})),
        (404, json!({})),
        (200, refs.clone()),
        (200, json!({"objects":[blob]})),
        (200, refs),
        (200, json!({"branches":[{}]})),
    ]);
    repo.remote(&origin, &origin);
    let main = ".rusty/refs/remotes/origin/main";
    let stale = ".rusty/refs/remotes/origin/stale";
    let blob_path = format!(".rusty/objects/blobs/{}", blob["hash"].as_str().unwrap());
    repo.put(main, "original");
    repo.put(stale, "stale");
    for reason in ["missing blob", "corrupted", "Failed to fetch object"] {
        repo.refuse(&["fetch"], reason);
        assert_eq!(repo.read(main), b"original");
        assert_eq!(repo.read(stale), b"stale");
        assert!(!repo.root.join(&blob_path).exists());
    }
    repo.run(&["fetch"]);
    assert_eq!(repo.read(main), commit["hash"].as_str().unwrap().as_bytes());
    assert_eq!(repo.read(&blob_path), b"content");
    assert!(!repo.root.join(stale).exists());
    repo.put(&blob_path, "corrupt cache");
    repo.put(stale, "preserve");
    repo.refuse(&["fetch"], "Corrupt cached blob");
    repo.refuse(&["fetch"], "Malformed remote branch list");
    assert_eq!(repo.read(stale), b"preserve");
    let requests = handle.join().unwrap();
    assert!(requests[10].contains(blob["hash"].as_str().unwrap()));
    assert!(requests[0].contains("x-rusty-token: test-secret"));
}

#[test]
fn remote_origin_mismatch_and_redirect_never_reach_second_listener() {
    let repo = Repo::new();
    let sink = TcpListener::bind("127.0.0.1:0").unwrap();
    sink.set_nonblocking(true).unwrap();
    let other = format!("http://{}", sink.local_addr().unwrap());
    let (origin, handle) = server(vec![(307, json!(other))]);
    repo.remote(&origin, &other);
    for cmd in ["fetch", "push"] {
        repo.refuse(&[cmd], "does not match");
    }
    repo.remote(&origin, &origin);
    repo.refuse(&["fetch"], "307");
    let requests = handle.join().unwrap();
    assert!(requests[0].contains("authorization: bearer test-secret"));
    assert_eq!(
        sink.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn login_does_not_forward_pat_on_redirect() {
    use std::process::Stdio;
    let repo = Repo::new();
    let sink = TcpListener::bind("127.0.0.1:0").unwrap();
    sink.set_nonblocking(true).unwrap();
    let (origin, handle) = server(vec![(
        307,
        json!(format!("http://{}", sink.local_addr().unwrap())),
    )]);
    let mut child = Command::new(env!("CARGO_BIN_EXE_rusty"))
        .current_dir(&repo.root)
        .env("HOME", &repo.home)
        .env("USERPROFILE", &repo.home)
        .args(["login", "--server", &origin])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"test@example.org\ntest-secret\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(handle.join().unwrap()[0].contains("test-secret"));
    assert_eq!(
        sink.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(!repo.home.join(".rusty/credentials.json").exists());
}
