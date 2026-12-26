//! Crash-consistency coverage for the atomic write path.
//!
//! A child test process writes fixed-size batches in a loop and is killed with
//! `SIGKILL` while it is running. The parent then reopens the store and runs
//! [`GraphStore::verify`]. Because every batch is one `redb` transaction, the
//! reopened store must contain a whole number of batches and no dangling edges.

use std::process::Command;
use std::time::{Duration, Instant};

use kg::{CodeEntityNode, GraphStore, NodeKind, SourceSpan, SymbolUri, WriteBatch};

const CHILD_ENV: &str = "KG_CRASH_CHILD_STORE";
const BATCH_SIZE: usize = 32;

#[test]
fn killed_writer_leaves_a_verifiable_store() {
    let directory = tempfile::tempdir().unwrap();
    let store_path = directory.path().join("graph.redb");
    {
        let store = GraphStore::open(&store_path).unwrap();
        store.verify().unwrap();
    }

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_writer_child", "--nocapture"])
        .env(CHILD_ENV, &store_path)
        .spawn()
        .expect("spawn crash writer");

    // Wait for an actual durable write, not a guess at process startup time.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !store_path.with_extension("committed").exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("writer exited before committing its first batch: {status}");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("writer did not commit within 30 seconds");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    child.kill().expect("kill crash writer");
    let _ = child.wait();

    let store = GraphStore::open(&store_path).unwrap();
    let report = store.verify().expect("store must verify after a kill");
    assert!(report.nodes >= BATCH_SIZE, "lost the acknowledged batch");
    assert_eq!(
        report.nodes % BATCH_SIZE,
        0,
        "a killed writer left a partial batch: {} nodes",
        report.nodes
    );
    assert_eq!(report.edges, 0);
    assert_eq!(report.files, 1);
}

#[test]
fn crash_writer_child() {
    let Ok(path) = std::env::var(CHILD_ENV) else {
        // Normal `cargo test` runs must not enter the infinite loop.
        return;
    };

    let path = std::path::Path::new(&path);
    let store = GraphStore::open(path).unwrap();
    let mut batch_index = 0u64;
    loop {
        let mut batch = WriteBatch::new();
        for node_index in 0..BATCH_SIZE {
            let name = format!("fn_{batch_index}_{node_index}");
            let uri = SymbolUri::new("crash", "src/crash.rs", None, &name, "fn").unwrap();
            let node = CodeEntityNode::try_new(
                uri,
                &name,
                NodeKind::Function,
                "src/crash.rs",
                "rust",
                SourceSpan::zero(),
            )
            .unwrap();
            batch.put_node(node);
        }
        store.write_batch(&batch).unwrap();
        if batch_index == 0 {
            std::fs::write(path.with_extension("committed"), b"ready").unwrap();
        }
        batch_index = batch_index.wrapping_add(1);
    }
}
