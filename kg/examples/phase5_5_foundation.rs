//! Runnable end-to-end check for Phase 5.5.
//!
//! Verifies a configurable `.rusty/kg` store, ignore-aware discovery, import
//! and return-type enrichment, forced updates, removal, and reopen.
//!
//! ```bash
//! cargo run --example phase5_5_foundation
//! ```

use std::error::Error;
use std::path::Path;

use kg::{Engine, EngineConfig, FileStatus};

fn write(root: &Path, path: &str, contents: &str) -> std::io::Result<()> {
    let full = root.join(path);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(full, contents)
}

fn main() -> Result<(), Box<dyn Error>> {
    let workdir = std::env::temp_dir().join(format!("kg-phase55-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&workdir);
    std::fs::create_dir_all(workdir.join("src"))?;

    write(
        &workdir,
        "src/lib.rs",
        "pub struct Item;\n\npub fn load() -> Item { Item }\n",
    )?;
    write(
        &workdir,
        "src/main.rs",
        "use crate::lib::load;\n\nfn main() { let _ = load(); }\n",
    )?;
    write(&workdir, ".gitignore", "src/ignored.rs\n")?;
    write(&workdir, ".kgignore", "src/tool_copy.rs\n")?;
    write(&workdir, "src/ignored.rs", "pub fn ignored() {}\n")?;
    write(&workdir, "src/tool_copy.rs", "pub fn tool_copy() {}\n")?;

    // 1. A custom store directory is created and stays out of discovery.
    let config = EngineConfig {
        store_dir: ".rusty/kg".into(),
        ..EngineConfig::default()
    };
    let mut engine = Engine::open_with_config(&workdir, config.clone())?;
    let index = engine.index_repository()?;

    assert_eq!(index.files_indexed, 2);
    assert!(index.imports_linked >= 1);
    assert!(index.returns_linked >= 1);
    assert!(engine.store_path().ends_with(".rusty/kg/graph.redb"));
    assert!(
        engine
            .graph()?
            .find_nodes_by_file("src/ignored.rs")
            .is_empty()
    );
    assert!(
        engine
            .graph()?
            .find_nodes_by_file("src/tool_copy.rs")
            .is_empty()
    );

    // 2. A forced update bypasses the hash gate.
    let forced = engine.update_file_forced("src/main.rs")?;
    assert_eq!(forced.status, FileStatus::Updated);

    // 3. Removing a file deletes its subgraph and hash.
    let removal = engine.remove_file("src/lib.rs")?;
    assert_eq!(removal.status, FileStatus::Removed);
    assert!(engine.stored_hash("src/lib.rs")?.is_none());
    let files = engine.store().verify()?.files;
    let nodes = engine.graph()?.node_count();
    let edges = engine.graph()?.edge_count();

    // 4. Dropping the engine releases the advisory lock; the store reopens.
    drop(engine);
    let reopened = Engine::open_with_config(&workdir, config)?;
    assert_eq!(reopened.store().verify()?.files, files);
    assert_eq!(reopened.graph()?.node_count(), nodes);

    println!(
        "Phase 5.5 foundation smoke test passed. Files={files} nodes={nodes} edges={edges} imports={} returns={}",
        index.imports_linked, index.returns_linked
    );

    drop(reopened);
    std::fs::remove_dir_all(&workdir)?;
    Ok(())
}
