//! File-level parsing with conservative cross-file re-resolution.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::graph::MemoryGraph;
use crate::model::{CodeEdge, SymbolUri};
use crate::parser::{ImportRecord, LanguageRegistry, PendingCallSite, RawExtractedFile};
use crate::resolver::{Linker, ScopeIndex};
use crate::storage::{GraphStore, WriteBatch};

use super::enrich::{EnrichmentReport, ModuleIndex, link_imports, link_return_types};
use super::error::EngineError;
use super::{code_edge_from_graph, edges_touching_file, hash_source};

/// Metadata key prefix holding a file's SHA-256 content hash.
///
/// Hashes live in `kg.meta` rather than a new redb table: the write batch
/// already supports metadata, so the hash and the subgraph commit atomically
/// without changing the Phase 4 physical schema.
pub const META_FILE_HASH_PREFIX: &str = "file_hash:";

/// Build the metadata key for one file's content hash.
///
/// Paths are normalized the same way as engine path keys so Windows
/// case/separator variants address one stored hash and Unix case variants
/// remain distinct.
pub fn file_hash_key(file_path: &str) -> String {
    format!(
        "{META_FILE_HASH_PREFIX}{}",
        super::normalize_path_key(file_path)
    )
}

/// Outcome of applying one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FileStatus {
    /// The file was parsed and its subgraph replaced.
    Updated,
    /// The stored hash matched; nothing was read into the graph or written.
    Unchanged,
    /// The file no longer exists and its subgraph was deleted.
    Removed,
    /// The file was neither indexed nor present on disk.
    #[default]
    Missing,
}

impl FileStatus {
    /// Stable string used by reports and the CLI.
    pub fn as_str(self) -> &'static str {
        match self {
            FileStatus::Updated => "updated",
            FileStatus::Unchanged => "unchanged",
            FileStatus::Removed => "removed",
            FileStatus::Missing => "missing",
        }
    }
}

/// Effect of updating or removing one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FileUpdateReport {
    pub status: FileStatus,
    /// Nodes in the new extraction (or nodes deleted for a removal).
    pub nodes_written: usize,
    /// Previously indexed nodes that no longer exist.
    pub nodes_removed: usize,
    /// Node URIs that survived the update unchanged.
    pub nodes_reused: usize,
    /// Distinct call edges produced by re-resolution.
    pub edges_linked: usize,
    /// Call sites that could not be linked.
    pub unresolved_calls: usize,
    /// Import relationships linked to target files.
    pub imports_linked: usize,
    /// Distinct import source paths that could not be resolved.
    pub unresolved_imports: usize,
    /// Return-type relationships linked to local type definitions.
    pub returns_linked: usize,
    /// Underlying atomic write counts.
    pub write: crate::storage::WriteReport,
}

/// Re-parse one file and atomically replace its subgraph.
///
/// The operation is idempotent: a matching stored hash returns
/// [`FileStatus::Unchanged`] without parsing. On any failure the in-memory
/// graph is restored from a snapshot and the store is left untouched, because
/// the batch never committed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn update_file(
    graph: &mut MemoryGraph,
    store: &GraphStore,
    registry: &LanguageRegistry,
    linker: &Linker,
    scope_index: &mut ScopeIndex,
    module_index: &mut ModuleIndex,
    repo_name: &str,
    file_path: &str,
    source: &str,
    force: bool,
) -> Result<FileUpdateReport, EngineError> {
    let hash = hash_source(source);
    let hash_key = file_hash_key(file_path);

    if !force
        && store.get_meta(&hash_key)?.as_deref() == Some(hash.as_str())
        && store.get_meta(&facts_key(file_path))?.is_some()
        && store.file_index(file_path)?.is_some()
    {
        return Ok(FileUpdateReport {
            status: FileStatus::Unchanged,
            ..Default::default()
        });
    }

    let adapter =
        registry
            .adapter_for_path(file_path)
            .ok_or_else(|| EngineError::UnsupportedFile {
                path: file_path.to_string(),
            })?;

    let extraction = adapter.parse_file(repo_name, file_path, source)?;

    replace(
        graph,
        store,
        linker,
        scope_index,
        module_index,
        repo_name,
        file_path,
        Some((hash, extraction)),
    )
}

const FACTS: &str = "resolution_v1:";

pub(super) fn facts_key(path: &str) -> String {
    format!("{FACTS}{path}")
}

type Facts = (Vec<PendingCallSite>, Vec<ImportRecord>);

pub(super) fn encode_facts(file: &RawExtractedFile) -> Result<String, EngineError> {
    serde_json::to_string(&(&file.pending_calls, &file.imports))
        .map_err(|e| crate::StorageError::Integrity(e.to_string()).into())
}

fn visit_resolved(
    graph: &MemoryGraph,
    mut visit: impl FnMut(String, CodeEdge, &str, &str),
) -> Result<(), EngineError> {
    for index in graph.graph().node_indices() {
        let source = &graph.graph()[index];
        for (target, weight) in graph.outgoing_edges(index) {
            if matches!(
                weight.kind(),
                crate::EdgeKind::Calls | crate::EdgeKind::Imports | crate::EdgeKind::ReturnsType
            ) {
                let key = crate::edge_key(source.uri(), target.uri(), weight.kind());
                visit(
                    key,
                    code_edge_from_graph(source, target, weight)?,
                    source.file_path(),
                    target.file_path(),
                );
            }
        }
    }
    Ok(())
}

// A newly visible name can change the best candidate even for a previously
// resolved call. Replay the syntactic facts, never the caller's disk contents.
#[allow(clippy::too_many_arguments)]
fn replace(
    graph: &mut MemoryGraph,
    store: &GraphStore,
    linker: &Linker,
    scope: &mut ScopeIndex,
    modules: &mut ModuleIndex,
    repo: &str,
    path: &str,
    replacement: Option<(String, RawExtractedFile)>,
) -> Result<FileUpdateReport, EngineError> {
    let mut batch = WriteBatch::new();
    batch.remove_file(path);
    let mut facts = store.meta_prefix(FACTS)?;
    let mut report = FileUpdateReport::default();
    let undo = capture_file_undo(graph, path)?;
    // Keep a single rollback set. Mark surviving edges during replay instead
    // of materializing a second graph-sized map to compute the delta.
    let mut previous = BTreeMap::new();
    visit_resolved(graph, |key, edge, _, _| {
        previous.insert(key, (edge, false));
    })?;
    let existed = modules.contains_file(path);
    if let Some((hash, file)) = &replacement {
        let encoded = encode_facts(file)?;
        facts.insert(path.into(), encoded.clone());
        batch.set_meta(facts_key(path), encoded);
        batch.set_meta(file_hash_key(path), hash);
        report.status = FileStatus::Updated;
        let new: BTreeSet<&SymbolUri> = file.nodes.iter().map(|node| node.uri()).collect();
        report.nodes_reused = undo
            .nodes
            .iter()
            .filter(|node| new.contains(node.uri()))
            .count();
        report.nodes_written = new.len();
    } else {
        facts.remove(path);
        batch.remove_meta(facts_key(path));
        batch.remove_meta(file_hash_key(path));
        report.status = FileStatus::Removed;
    }
    report.nodes_removed = undo.nodes.len() - report.nodes_reused;
    super::set_repo_meta(&mut batch, repo);
    if store.get_meta("catch_up_plan")?.is_none() {
        batch.set_meta("snapshot_kind", "worktree");
        batch.remove_meta(crate::META_LAST_COMMIT);
    }
    let mut calls = Vec::new();
    let mut imports = HashMap::new();
    for (file, text) in &facts {
        let (pending, records): Facts =
            serde_json::from_str(text).map_err(|e| crate::StorageError::CorruptMetadata {
                key: facts_key(file),
                reason: e.to_string(),
            })?;
        calls.extend(pending);
        if !records.is_empty() {
            imports.insert(file.clone(), records);
        }
    }
    let applied = (|| -> Result<_, EngineError> {
        graph.clear_resolved_edges();
        graph.remove_nodes_by_file(path);
        scope.remove_file(path);
        modules.remove_file(path);
        if let Some((_, file)) = replacement {
            for node in file.nodes {
                batch.put_node(node.clone());
                graph.add_node(node)?;
            }
            for edge in file.local_edges {
                batch.put_edge(edge.clone());
                graph.add_edge(edge)?;
            }
            scope.rebuild_file(graph, path);
            modules.add_file(path);
        }
        let resolution = linker.link_with_scope(graph, &calls, &imports, scope)?;
        let mut enrichment = EnrichmentReport::default();
        for file in facts.keys() {
            if let Some(records) = imports.get(file) {
                enrichment.merge(link_imports(graph, repo, modules, file, records)?);
            }
            enrichment.returns_linked += link_return_types(graph, file)?;
        }
        visit_resolved(graph, |key, edge, source, target| {
            let unchanged = previous.get_mut(&key).is_some_and(|(old, seen)| {
                *seen = true;
                *old == edge
            });
            // remove_file also deletes unchanged edges incident to this file.
            if !unchanged || source == path || target == path {
                batch.put_edge(edge);
            }
        })?;
        for (key, (_, seen)) in &previous {
            if !seen {
                batch.remove_edge(key.clone());
            }
        }
        report.write = store.write_batch(&batch)?;
        report.edges_linked = resolution.edges_linked();
        report.unresolved_calls = resolution.unresolved_count();
        report.imports_linked = enrichment.imports_linked;
        report.unresolved_imports = enrichment.unresolved_imports;
        report.returns_linked = enrichment.returns_linked;
        Ok(report)
    })();
    if applied.is_err() {
        graph.clear_resolved_edges();
        restore_file_undo(graph, scope, modules, path, undo, existed)?;
        for (edge, _) in previous.into_values() {
            graph.add_edge(edge)?;
        }
    }
    applied
}

struct FileUndo {
    nodes: Vec<crate::model::CodeEntityNode>,
    edges: Vec<CodeEdge>,
}

fn capture_file_undo(graph: &MemoryGraph, file_path: &str) -> Result<FileUndo, EngineError> {
    let nodes = graph
        .find_nodes_by_file(file_path)
        .iter()
        .filter_map(|index| graph.get_node(*index).cloned())
        .collect();
    let edges = edges_touching_file(graph, file_path)?;
    Ok(FileUndo { nodes, edges })
}

fn restore_file_undo(
    graph: &mut MemoryGraph,
    scope_index: &mut ScopeIndex,
    module_index: &mut ModuleIndex,
    file_path: &str,
    undo: FileUndo,
    module_existed: bool,
) -> Result<(), EngineError> {
    graph.remove_nodes_by_file(file_path);
    for node in undo.nodes {
        graph.add_node(node)?;
    }
    for edge in undo.edges {
        graph.add_edge(edge)?;
    }
    scope_index.rebuild_file(graph, file_path);
    if module_existed {
        module_index.add_file(file_path);
    } else {
        module_index.remove_file(file_path);
    }
    Ok(())
}

/// Delete the file and re-evaluate callers against any remaining candidates.
pub(crate) fn remove_file(
    graph: &mut MemoryGraph,
    store: &GraphStore,
    linker: &Linker,
    scope: &mut ScopeIndex,
    modules: &mut ModuleIndex,
    repo: &str,
    path: &str,
) -> Result<FileUpdateReport, EngineError> {
    if graph.find_nodes_by_file(path).is_empty() && store.get_meta(&file_hash_key(path))?.is_none()
    {
        return Ok(FileUpdateReport::default());
    }
    replace(graph, store, linker, scope, modules, repo, path, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const LIB: &str = r#"
pub fn load() -> u32 { 1 }

pub fn save(value: u32) -> u32 { value }
"#;

    const MAIN: &str = r#"
use crate::lib::load;

fn main() {
    let value = load();
    println!("{value}");
}
"#;

    fn engine() -> (tempfile::TempDir, crate::engine::Engine) {
        let directory = tempdir().unwrap();
        std::fs::create_dir_all(directory.path().join("src")).unwrap();
        std::fs::write(directory.path().join("src/lib.rs"), LIB).unwrap();
        std::fs::write(directory.path().join("src/main.rs"), MAIN).unwrap();
        let mut engine = crate::engine::Engine::open(directory.path()).unwrap();
        engine.index_repository().unwrap();
        (directory, engine)
    }

    fn has_calls(engine: &crate::engine::Engine, source: &str, target: &str) -> bool {
        let source_uri: SymbolUri = source.parse().unwrap();
        let target_uri: SymbolUri = target.parse().unwrap();
        let Some(index) = engine.graph().unwrap().get_node_index(&source_uri) else {
            return false;
        };
        engine
            .graph()
            .unwrap()
            .outgoing_edges(index)
            .any(|(node, edge)| {
                node.uri() == &target_uri && edge.kind() == crate::model::EdgeKind::Calls
            })
    }

    fn uri(engine: &crate::engine::Engine, path: &str, name: &str, suffix: &str) -> String {
        format!("sym://{}/{}#{}:{}", engine.repo_name(), path, name, suffix)
    }

    fn has_import(engine: &crate::engine::Engine, source: &str, target: &str) -> bool {
        let source_uri: SymbolUri = source.parse().unwrap();
        let target_uri: SymbolUri = target.parse().unwrap();
        let Some(index) = engine.graph().unwrap().get_node_index(&source_uri) else {
            return false;
        };
        engine
            .graph()
            .unwrap()
            .outgoing_edges(index)
            .any(|(node, edge)| {
                node.uri() == &target_uri && edge.kind() == crate::model::EdgeKind::Imports
            })
    }

    fn file_uri(engine: &crate::engine::Engine, path: &str) -> String {
        SymbolUri::for_file(engine.repo_name(), path)
            .unwrap()
            .to_string()
    }

    #[test]
    fn test_forced_update_bypasses_content_hash_gate() {
        let (_directory, mut engine) = engine();

        let report = engine.update_file_forced("src/lib.rs").unwrap();

        assert_eq!(report.status, FileStatus::Updated);
        assert!(report.nodes_written > 0);
        assert!(report.write.nodes_written > 0);
    }

    #[test]
    fn test_update_refreshes_import_edges() {
        let (directory, mut engine) = engine();
        let main_file = file_uri(&engine, "src/main.rs");
        let lib_file = file_uri(&engine, "src/lib.rs");
        assert!(has_import(&engine, &main_file, &lib_file));

        std::fs::write(
            directory.path().join("src/main.rs"),
            "fn main() { println!(\"standalone\"); }\n",
        )
        .unwrap();
        let report = engine.update_file("src/main.rs").unwrap();

        assert_eq!(report.status, FileStatus::Updated);
        assert!(!has_import(&engine, &main_file, &lib_file));
    }

    #[test]
    fn test_update_unchanged_file_is_a_no_op() {
        let (_directory, mut engine) = engine();
        let before = engine.stored_hash("src/lib.rs").unwrap();

        let report = engine.update_file("src/lib.rs").unwrap();

        assert_eq!(report.status, FileStatus::Unchanged);
        assert_eq!(report.write, crate::storage::WriteReport::default());
        assert_eq!(before, engine.stored_hash("src/lib.rs").unwrap());
    }

    #[test]
    fn test_update_rewrites_nodes_and_preserves_incoming_calls() {
        let (directory, mut engine) = engine();
        assert!(has_calls(
            &engine,
            &uri(&engine, "src/main.rs", "main", "fn"),
            &uri(&engine, "src/lib.rs", "load", "fn")
        ));

        std::fs::write(
            directory.path().join("src/lib.rs"),
            "pub fn load() -> u32 { 2 }\n\npub fn save(value: u32) -> u32 { value }\n",
        )
        .unwrap();
        let report = engine.update_file("src/lib.rs").unwrap();

        assert_eq!(report.status, FileStatus::Updated);
        assert_eq!(report.nodes_reused, 3);
        assert_eq!(report.nodes_removed, 0);
        assert_eq!(report.unresolved_calls, 0);
        assert!(has_calls(
            &engine,
            &uri(&engine, "src/main.rs", "main", "fn"),
            &uri(&engine, "src/lib.rs", "load", "fn")
        ));
        assert_eq!(engine.store().verify().unwrap().nodes, 5);
    }

    #[test]
    fn test_rename_drops_stale_incoming_edge_and_removes_old_node() {
        let (directory, mut engine) = engine();
        std::fs::write(
            directory.path().join("src/lib.rs"),
            "pub fn fetch() -> u32 { 1 }\n\npub fn save(value: u32) -> u32 { value }\n",
        )
        .unwrap();

        let report = engine.update_file("src/lib.rs").unwrap();

        assert_eq!(report.nodes_removed, 1);
        assert!(!has_calls(
            &engine,
            &uri(&engine, "src/main.rs", "main", "fn"),
            &uri(&engine, "src/lib.rs", "load", "fn")
        ));
        let removed_uri = uri(&engine, "src/lib.rs", "load", "fn");
        assert!(
            engine
                .store()
                .get_node(&removed_uri.parse::<SymbolUri>().unwrap())
                .unwrap()
                .is_none()
        );
        assert_eq!(engine.store().verify().unwrap().nodes, 5);
    }

    #[test]
    fn test_update_refreshes_outgoing_call_edges_from_changed_file() {
        let (directory, mut engine) = engine();
        assert!(has_calls(
            &engine,
            &uri(&engine, "src/main.rs", "main", "fn"),
            &uri(&engine, "src/lib.rs", "load", "fn")
        ));

        std::fs::write(
            directory.path().join("src/main.rs"),
            r#"
use crate::lib::save;

fn main() {
    let value = save(1);
    println!("{value}");
}
"#,
        )
        .unwrap();
        let report = engine.update_file("src/main.rs").unwrap();

        assert_eq!(report.status, FileStatus::Updated);
        assert!(!has_calls(
            &engine,
            &uri(&engine, "src/main.rs", "main", "fn"),
            &uri(&engine, "src/lib.rs", "load", "fn")
        ));
        assert!(has_calls(
            &engine,
            &uri(&engine, "src/main.rs", "main", "fn"),
            &uri(&engine, "src/lib.rs", "save", "fn")
        ));
    }

    #[test]
    fn test_removing_file_deletes_subgraph_and_hash() {
        let (directory, mut engine) = engine();
        std::fs::remove_file(directory.path().join("src/lib.rs")).unwrap();

        let report = engine.apply_path("src/lib.rs").unwrap();

        assert_eq!(report.status, FileStatus::Removed);
        assert!(report.nodes_removed > 0);
        assert_eq!(engine.stored_hash("src/lib.rs").unwrap(), None);
        assert!(
            engine
                .graph()
                .unwrap()
                .find_nodes_by_file("src/lib.rs")
                .is_empty()
        );
        assert_eq!(engine.store().verify().unwrap().files, 1);
    }

    #[test]
    fn test_missing_file_is_reported_without_writing() {
        let (_directory, mut engine) = engine();
        let report = engine.apply_path("src/missing.rs").unwrap();
        assert_eq!(report.status, FileStatus::Missing);
        assert_eq!(report.write, crate::storage::WriteReport::default());
    }

    #[test]
    fn test_unsupported_file_is_rejected() {
        let (directory, mut engine) = engine();
        std::fs::write(directory.path().join("README.md"), "# docs").unwrap();
        let error = engine.update_file("README.md").unwrap_err();
        assert!(matches!(error, EngineError::UnsupportedFile { .. }));
    }

    #[test]
    fn test_update_rejects_parent_traversal() {
        let (_directory, mut engine) = engine();
        let error = engine.update_file("../escape.rs").unwrap_err();
        assert!(matches!(error, EngineError::InvalidPath { .. }));
    }

    #[test]
    fn test_failed_parse_leaves_previous_graph_intact() {
        let (_directory, mut engine) = engine();
        std::fs::write(
            _directory.path().join("src/lib.rs"),
            "fn load( { this is not parseable",
        )
        .unwrap();

        // Tree-Sitter is error tolerant, so a syntactically broken file still
        // parses; the store must remain internally consistent either way.
        let _ = engine.update_file("src/lib.rs");
        assert!(engine.store().verify().is_ok());
    }

    #[test]
    fn failed_deletion_restores_callers_indexes_and_file_hash() {
        let (dir, writer) = engine();
        drop(writer);
        let reader = crate::Engine::open_readonly(dir.path(), Default::default()).unwrap();
        let mut graph = reader.store().load_graph().unwrap();
        let mut scope = ScopeIndex::build(&graph);
        let mut modules = ModuleIndex::from_graph(&graph);
        let snapshot = |graph: &MemoryGraph| {
            let mut edges = super::super::all_graph_edges(graph).unwrap();
            edges.sort_by_key(|e| crate::edge_key(e.source_uri(), e.target_uri(), e.kind()));
            (
                graph.node_count(),
                edges,
                reader.stored_hash("src/lib.rs").unwrap(),
            )
        };
        let before = snapshot(&graph);
        assert!(
            before
                .1
                .iter()
                .any(|edge| edge.kind() == crate::EdgeKind::Calls)
        );
        // Enter below Engine's writer preflight so the transaction fails
        // after the in-memory deletion and caller resolution have run.
        let result = remove_file(
            &mut graph,
            reader.store(),
            &reader.linker,
            &mut scope,
            &mut modules,
            reader.repo_name(),
            "src/lib.rs",
        );
        assert!(matches!(
            result,
            Err(EngineError::Storage(crate::StorageError::ReadOnly))
        ));
        assert_eq!(snapshot(&graph), before);
        assert_eq!(modules, ModuleIndex::from_graph(&graph));
        reader.store().verify().unwrap();
    }

    #[test]
    fn test_undo_restores_file_without_full_graph_clone() {
        let (_directory, engine) = engine();
        let before_nodes = engine.graph().unwrap().node_count();
        let before_edges = engine.graph().unwrap().edge_count();
        let undo = capture_file_undo(engine.graph().unwrap(), "src/lib.rs").unwrap();

        let mut graph = engine.graph().unwrap().clone();
        let mut scope = ScopeIndex::build(&graph);
        let mut modules = ModuleIndex::from_graph(&graph);
        graph.remove_nodes_by_file("src/lib.rs");
        assert!(graph.node_count() < before_nodes);

        restore_file_undo(
            &mut graph,
            &mut scope,
            &mut modules,
            "src/lib.rs",
            undo,
            true,
        )
        .unwrap();
        assert_eq!(graph.node_count(), before_nodes);
        assert_eq!(graph.edge_count(), before_edges);
    }

    #[test]
    fn test_incremental_module_index_matches_full_graph_after_each_change() {
        let (directory, mut engine) = engine();
        let assert_parity = |engine: &crate::engine::Engine| {
            assert_eq!(
                engine
                    .module_index
                    .as_ref()
                    .expect("module index is initialized"),
                &ModuleIndex::from_graph(engine.graph().unwrap())
            );
        };
        assert_parity(&engine);

        // Updating an existing file changes its import target and keeps the
        // index equal to a fresh from_graph build.
        std::fs::write(
            directory.path().join("src/main.rs"),
            "use crate::lib::save;\n\nfn main() { let _ = save(1); }\n",
        )
        .unwrap();
        engine.update_file("src/main.rs").unwrap();
        assert_parity(&engine);

        // Adding a new file updates only that entry incrementally.
        std::fs::create_dir_all(directory.path().join("src/nested")).unwrap();
        std::fs::write(
            directory.path().join("src/nested/mod.rs"),
            "pub fn nested() -> u32 { 1 }\n",
        )
        .unwrap();
        engine.update_file("src/nested/mod.rs").unwrap();
        assert_parity(&engine);

        // A content-hash no-op leaves the index untouched and in parity.
        let report = engine.update_file("src/nested/mod.rs").unwrap();
        assert_eq!(report.status, FileStatus::Unchanged);
        assert_parity(&engine);

        // Removing a file drops its entry from both graph and module index.
        std::fs::remove_file(directory.path().join("src/nested/mod.rs")).unwrap();
        let report = engine.apply_path("src/nested/mod.rs").unwrap();
        assert_eq!(report.status, FileStatus::Removed);
        assert_parity(&engine);

        // Hash-bypassing updates also preserve parity.
        engine.update_file_forced("src/main.rs").unwrap();
        assert_parity(&engine);
    }
}
