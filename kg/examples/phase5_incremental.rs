//! Runnable end-to-end check for Phase 5.
//!
//! Builds a small repository, performs a full index, updates one file
//! incrementally, removes another file, applies a VCS hook, and verifies the
//! persisted store after every step.
//!
//! ```bash
//! cargo run --example phase5_incremental
//! ```

use std::error::Error;
use std::path::Path;

use kg::{Engine, FileStatus, HookEvent, HookRequest, VcsKind};

fn write(root: &Path, path: &str, contents: &str) -> std::io::Result<()> {
    let full = root.join(path);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(full, contents)
}

fn main() -> Result<(), Box<dyn Error>> {
    let workdir = std::env::temp_dir().join(format!("kg-phase5-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&workdir);
    std::fs::create_dir_all(workdir.join("src"))?;

    write(
        &workdir,
        "src/lib.rs",
        "pub fn load() -> u32 { 1 }\n\npub fn save(value: u32) -> u32 { value }\n",
    )?;
    write(
        &workdir,
        "src/main.rs",
        "use crate::lib::load;\n\nfn main() { let _ = load(); }\n",
    )?;

    // 1. Full index: two files, cross-file Calls edge, hashes recorded.
    let mut engine = Engine::open(&workdir)?;
    let index = engine.index_repository()?;
    assert_eq!(index.files_indexed, 2);
    assert_eq!(index.files_removed, 0);
    assert_eq!(engine.store().verify()?.files, 2);
    assert!(engine.stored_hash("src/lib.rs")?.is_some());
    let indexed_nodes = engine.graph()?.node_count();
    let indexed_edges = engine.graph()?.edge_count();
    assert!(indexed_edges > 0);

    // 2. Re-index without changes is deterministic.
    let before = engine.graph()?.clone();
    let repeat = engine.index_repository()?;
    assert_eq!(repeat.nodes_written, index.nodes_written);
    assert_eq!(before.node_count(), engine.graph()?.node_count());

    // 3. Incremental update reuses node identities and preserves call edges.
    write(
        &workdir,
        "src/lib.rs",
        "pub fn load() -> u32 { 2 }\n\npub fn save(value: u32) -> u32 { value }\n",
    )?;
    let update = engine.update_file("src/lib.rs")?;
    assert_eq!(update.status, FileStatus::Updated);
    assert!(update.nodes_reused >= 2);
    assert_eq!(engine.graph()?.node_count(), indexed_nodes);
    assert_eq!(engine.graph()?.edge_count(), indexed_edges);
    assert_eq!(engine.store().verify()?.nodes, indexed_nodes);

    // 4. The same contents are a no-op.
    let unchanged = engine.update_file("src/lib.rs")?;
    assert_eq!(unchanged.status, FileStatus::Unchanged);
    assert_eq!(unchanged.write.nodes_written, 0);

    // 5. Deleting a file removes its subgraph and stored hash.
    std::fs::remove_file(workdir.join("src/main.rs"))?;
    let removal = engine.apply_path("src/main.rs")?;
    assert_eq!(removal.status, FileStatus::Removed);
    assert!(engine.stored_hash("src/main.rs")?.is_none());
    assert!(engine.graph()?.find_nodes_by_file("src/main.rs").is_empty());
    assert_eq!(engine.store().verify()?.files, 1);

    // 6. Hook bridge: explicit paths + commit metadata.
    let request = HookRequest::new(VcsKind::Git, HookEvent::PostCommit)
        .with_commit("deadbeef")
        .with_files(["src/lib.rs", "README.md"]);
    let hook = engine.run_hook(&request)?;
    assert_eq!(hook.files_seen, 2);
    assert_eq!(hook.unchanged, 1);
    assert_eq!(hook.skipped, 1);
    assert!(hook.failures.is_empty());
    assert_eq!(engine.store().last_commit()?.as_deref(), Some("deadbeef"));

    println!(
        "Phase 5 smoke test passed. Files={} nodes={} edges={} commit={}",
        engine.store().verify()?.files,
        engine.graph()?.node_count(),
        engine.graph()?.edge_count(),
        engine.store().last_commit()?.unwrap_or_default()
    );

    std::fs::remove_dir_all(&workdir)?;
    Ok(())
}
