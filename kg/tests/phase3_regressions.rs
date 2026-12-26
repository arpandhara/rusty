//! End-to-end regression coverage for the Phase 3 optimizations (F1–F7).
//!
//! The unit tests exercise the individual implementations; these tests pin the
//! public contracts instead: persistent indices agree with full scans, store
//! backed queries and streaming exports match the in-memory results byte for
//! byte, compressed records round-trip, and a multi-chunk full rebuild produces
//! the same graph as a fresh build.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use kg::{
    BlastRadiusOptions, CallchainOptions, CodeEdge, CodeEntityNode, Engine, EngineConfig,
    ExportOptions, GraphStore, NeighborhoodOptions, OutputFormat, OverviewOptions, QueryOutput,
    RenderOptions,
};
use tempfile::tempdir;

fn write_file(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn sort_edges(edges: &mut [CodeEdge]) {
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
}

fn graph_snapshot(engine: &Engine) -> (Vec<CodeEntityNode>, Vec<CodeEdge>) {
    let (mut nodes, mut edges) = engine.store().load_all().unwrap();
    nodes.sort_by(|left, right| left.uri().as_str().cmp(right.uri().as_str()));
    sort_edges(&mut edges);
    (nodes, edges)
}

fn assert_indices_match_scans(store: &GraphStore) {
    store.verify().unwrap();
    let (nodes, all_edges) = store.load_all().unwrap();

    let node_by_uri: HashMap<&str, &CodeEntityNode> = nodes
        .iter()
        .map(|node| (node.uri().as_str(), node))
        .collect();

    for node in &nodes {
        let uri = node.uri();

        let mut expected_file: Vec<CodeEntityNode> = nodes
            .iter()
            .filter(|candidate| candidate.file_path() == node.file_path())
            .cloned()
            .collect();
        expected_file.sort_by(|left, right| left.uri().as_str().cmp(right.uri().as_str()));
        assert_eq!(
            store.nodes_for_file(node.file_path()).unwrap(),
            expected_file
        );

        let mut expected_name: Vec<CodeEntityNode> = nodes
            .iter()
            .filter(|candidate| candidate.name() == node.name())
            .cloned()
            .collect();
        expected_name.sort_by(|left, right| left.uri().as_str().cmp(right.uri().as_str()));
        assert_eq!(store.nodes_by_name(node.name()).unwrap(), expected_name);

        let mut expected_out: Vec<CodeEdge> = all_edges
            .iter()
            .filter(|edge| edge.source_uri() == uri)
            .cloned()
            .collect();
        sort_edges(&mut expected_out);
        let mut actual_out = store.edges_from_source(uri).unwrap();
        sort_edges(&mut actual_out);
        assert_eq!(actual_out, expected_out);

        let mut expected_in: Vec<CodeEdge> = all_edges
            .iter()
            .filter(|edge| edge.target_uri() == uri)
            .cloned()
            .collect();
        sort_edges(&mut expected_in);
        let mut actual_in = store.edges_into_target(uri).unwrap();
        sort_edges(&mut actual_in);
        assert_eq!(actual_in, expected_in);
    }

    let files: HashSet<&str> = nodes.iter().map(CodeEntityNode::file_path).collect();
    for file in files.into_iter().chain(std::iter::once("src/missing.rs")) {
        let mut expected: Vec<CodeEdge> = all_edges
            .iter()
            .filter(|edge| {
                node_by_uri
                    .get(edge.source_uri().as_str())
                    .is_some_and(|node| node.file_path() == file)
                    || node_by_uri
                        .get(edge.target_uri().as_str())
                        .is_some_and(|node| node.file_path() == file)
            })
            .cloned()
            .collect();
        sort_edges(&mut expected);
        let mut actual = store.edges_touching_file(file).unwrap();
        sort_edges(&mut actual);
        assert_eq!(actual, expected, "edge file index mismatch for {file}");
    }
}

#[test]
fn f1_secondary_indices_stay_consistent_after_updates() {
    let directory = tempdir().unwrap();
    for index in 0..4 {
        write_file(
            directory.path(),
            &format!("src/mod_{index}.rs"),
            &format!(
                "pub fn f{index}() -> u32 {{ g{index}() }}\npub fn g{index}() -> u32 {{ {index} }}\n"
            ),
        );
    }

    let mut engine = Engine::open(directory.path()).unwrap();
    engine.index_repository().unwrap();
    let graph_path = engine.store_path();
    assert_indices_match_scans(engine.store());

    // F1: incremental update and deletion keep every secondary index in sync.
    write_file(
        directory.path(),
        "src/mod_0.rs",
        "pub fn f0() -> u32 { g0() }\npub fn g0() -> u32 { 0 }\npub fn added_symbol() {}\n",
    );
    engine.update_file("src/mod_0.rs").unwrap();
    assert_eq!(
        engine.store().nodes_by_name("added_symbol").unwrap().len(),
        1
    );
    assert_indices_match_scans(engine.store());

    engine.remove_file("src/mod_1.rs").unwrap();
    assert!(
        engine
            .store()
            .nodes_for_file("src/mod_1.rs")
            .unwrap()
            .is_empty()
    );
    assert!(
        engine
            .store()
            .edges_touching_file("src/mod_1.rs")
            .unwrap()
            .is_empty()
    );
    assert_indices_match_scans(engine.store());
    drop(engine);

    // Reopening decodes every compressed record from disk.
    let reopened = GraphStore::open_existing(&graph_path).unwrap();
    reopened.verify().unwrap();
    let graph = reopened.load_graph().unwrap();
    assert!(graph.find_nodes_by_name("added_symbol").len() == 1);
}

#[test]
fn f6_compressed_records_roundtrip_through_store() {
    const STORED_NODES: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("kg.nodes");
    use kg::{NodeKind, SourceSpan, SymbolUri};
    use redb::ReadableTable;

    let directory = tempdir().unwrap();
    let graph_path = directory.path().join("graph.redb");
    let repeated = "repeated_signature_segment_".repeat(64);
    let kind = NodeKind::Function;
    let uri = SymbolUri::new("repo", "src/a.rs", None, "load", kind.default_uri_suffix()).unwrap();
    let node = CodeEntityNode::try_new(uri, "load", kind, "src/a.rs", "rust", SourceSpan::zero())
        .unwrap()
        .with_signature(repeated.clone())
        .with_docstring(repeated);
    let expected = node.clone();

    let store = GraphStore::open(&graph_path).unwrap();
    store.save_batch(&[node], &[]).unwrap();
    drop(store);

    let database = redb::Database::open(&graph_path).unwrap();
    let transaction = database.begin_read().unwrap();
    let table = transaction.open_table(STORED_NODES).unwrap();
    let stored: Vec<Vec<u8>> = table
        .iter()
        .unwrap()
        .map(|entry| entry.unwrap().1.value().to_vec())
        .collect();
    assert!(!stored.is_empty());
    assert!(
        stored.iter().all(|value| value.starts_with(b"KGZ1")),
        "repetitive node records should use the compressed envelope"
    );
    drop(table);
    drop(transaction);
    drop(database);

    let reopened = GraphStore::open_existing(&graph_path).unwrap();
    let (nodes, _) = reopened.load_all().unwrap();
    assert_eq!(nodes, vec![expected]);
    reopened.verify().unwrap();
}

#[test]
fn f2_f5_store_backed_queries_and_streaming_export_match_memory() {
    let directory = tempdir().unwrap();
    write_file(
        directory.path(),
        "src/main.rs",
        "pub fn save() -> u32 { 1 }\npub fn load() -> u32 { save() }\npub fn run() -> u32 { load() }\npub fn main() { let _ = run(); }\n",
    );
    write_file(directory.path(), "src/other.rs", "pub fn helper() {}\n");

    let mut writer = Engine::open(directory.path()).unwrap();
    writer.index_repository().unwrap();
    let stats = writer.stats().unwrap();
    let overview_opts = OverviewOptions::default();
    let neighborhood_opts = NeighborhoodOptions::default();
    let impact_opts = BlastRadiusOptions::default();
    let callchain_opts = CallchainOptions::default();
    let export_cases = [
        ExportOptions::default(),
        ExportOptions {
            max_nodes: 2,
            max_edges: 1,
            ..Default::default()
        },
    ];

    let mem_overview = writer.query().overview(overview_opts.clone()).unwrap();
    let mem_neighborhood = writer
        .query()
        .neighborhood("save", neighborhood_opts.clone())
        .unwrap();
    let mem_impact = writer
        .query()
        .blast_radius("save", impact_opts.clone())
        .unwrap();
    let mem_chain = writer
        .query()
        .callchain("main", "save", callchain_opts.clone())
        .unwrap();
    let mem_file_nodes = writer.query().nodes_for_file("src/main.rs").unwrap();
    let mem_exports: Vec<_> = export_cases
        .iter()
        .map(|options| writer.query().export(options.clone()).unwrap())
        .collect();
    drop(writer);

    // F5: a read-only engine must not materialize the graph for queries,
    // stats, or exports.
    let readonly = Engine::open_readonly(directory.path(), EngineConfig::default()).unwrap();
    assert!(!readonly.graph_loaded());
    let query = readonly.query();
    assert!(query.is_store_backed());
    assert!(!query.memory_graph_loaded());

    assert_eq!(readonly.stats().unwrap(), stats);
    assert_eq!(query.overview(overview_opts).unwrap(), mem_overview);
    assert_eq!(
        query.neighborhood("save", neighborhood_opts).unwrap(),
        mem_neighborhood
    );
    assert_eq!(query.blast_radius("save", impact_opts).unwrap(), mem_impact);
    assert_eq!(
        query.callchain("main", "save", callchain_opts).unwrap(),
        mem_chain
    );
    assert_eq!(query.nodes_for_file("src/main.rs").unwrap(), mem_file_nodes);

    // F2: streaming export is byte-identical to rendering the materialized
    // report for every format and cap combination.
    let render = RenderOptions {
        max_bytes: usize::MAX,
        ..Default::default()
    };
    for (options, report) in export_cases.iter().zip(&mem_exports) {
        for format in [
            OutputFormat::Json,
            OutputFormat::Compact,
            OutputFormat::LlmCompact,
            OutputFormat::Dot,
            OutputFormat::Mermaid,
            OutputFormat::Markdown,
        ] {
            let expected = QueryOutput::Export(report).render(format, render.clone());
            let mut output = Vec::new();
            let summary = readonly
                .export_to_writer(options, format, &render, &mut output)
                .unwrap();
            assert_eq!(
                String::from_utf8(output).unwrap(),
                expected,
                "streaming export diverged for {format:?}"
            );
            assert_eq!(summary.emitted_nodes, report.nodes.len());
            assert_eq!(summary.emitted_edges, report.edges.len());
            assert_eq!(summary.total_nodes, report.total_nodes);
            assert_eq!(summary.total_edges, report.total_edges);
            assert_eq!(summary.truncated, report.truncated);
        }
    }

    assert!(!readonly.graph_loaded());
    assert!(!query.memory_graph_loaded());
    drop(query);
    let graph = readonly.graph().unwrap();
    assert!(readonly.graph_loaded());
    assert_eq!(graph.node_count(), stats.total_nodes);
    assert_eq!(graph.edge_count(), stats.total_edges);
}

#[test]
fn mcp_diff_impact_reports_fewer_nodes_than_full_blast_radius() {
    let directory = tempdir().unwrap();
    write_file(
        directory.path(),
        "src/changed.rs",
        "pub fn changed_only() {}\n",
    );
    let mut hub = String::from("pub fn hub() {}\n");
    for index in 0..8 {
        hub.push_str(&format!("pub fn caller_{index}() {{ hub(); }}\n"));
    }
    write_file(directory.path(), "src/hub.rs", &hub);

    let mut engine = Engine::open(directory.path()).unwrap();
    engine.index_repository().unwrap();
    let query = engine.query();
    let config = kg::mcp::ToolConfig::default();

    let full = kg::mcp::tools::call(
        &query,
        "kg_blast_radius",
        Some(&serde_json::json!({ "symbol": "hub", "format": "json" })),
        &config,
    );
    assert!(!full.is_error, "blast radius failed: {}", full.text);
    let full_structured = full.structured.expect("blast radius JSON");
    let full_report = &full_structured["report"];
    let full_nodes = full_report["direct_callers"].as_array().unwrap().len()
        + full_report["transitive_dependents"]
            .as_array()
            .unwrap()
            .len();
    assert!(full_nodes >= 8, "expected hub dependents, got {full_nodes}");

    let diff = kg::mcp::tools::call(
        &query,
        "kg_diff_impact",
        Some(&serde_json::json!({
            "paths": ["src/changed.rs"],
            "format": "json"
        })),
        &config,
    );
    assert!(!diff.is_error, "diff impact failed: {}", diff.text);
    let diff_structured = diff.structured.expect("diff impact JSON");
    let diff_report = &diff_structured["report"];
    let diff_nodes = diff_report["direct_callers"].as_array().unwrap().len()
        + diff_report["transitive_dependents"]
            .as_array()
            .unwrap()
            .len();
    assert_eq!(
        diff_report["roots"].as_array().unwrap().len(),
        1,
        "diff impact should analyze only the changed file's symbol"
    );
    assert!(
        diff_nodes < full_nodes,
        "diff impact ({diff_nodes}) should be smaller than full blast radius ({full_nodes})"
    );
    assert_eq!(diff_nodes, 0, "changed_only has no dependents");
}

#[test]
fn unchanged_callers_relink_across_reopen_ambiguity_and_removal() {
    let directory = tempdir().unwrap();
    let root = directory.path();
    write_file(
        root,
        "src/main.rs",
        "use crate::z::save as write;\nfn caller() { write(); later(); }\n",
    );
    let mut engine = Engine::open(root).unwrap();
    engine.index_repository().unwrap();
    drop(engine);
    for (path, source) in [
        ("src/a.rs", Some("pub fn save() {}\npub fn later() {}\n")),
        ("src/z.rs", Some("pub fn save() {}\npub fn later() {}\n")),
        ("src/a.rs", None),
        ("src/z.rs", Some("pub fn renamed() {}\n")),
    ] {
        let mut engine = Engine::open(root).unwrap();
        if let Some(source) = source {
            write_file(root, path, source);
            engine.update_file_content(path, source).unwrap();
        } else {
            fs::remove_file(root.join(path)).unwrap();
            engine.remove_file(path).unwrap();
        }
        drop(engine);
        let engine = Engine::open_readonly(root, EngineConfig::default()).unwrap();
        let mut clean = Engine::open_with_config(
            root,
            EngineConfig {
                store_dir: root.join(".kg/clean"),
                ..Default::default()
            },
        )
        .unwrap();
        clean.index_repository().unwrap();
        assert_eq!(
            graph_snapshot(&engine),
            graph_snapshot(&clean),
            "{path}: {source:?}"
        );
        assert_indices_match_scans(engine.store());
    }
}

#[test]
fn readonly_handles_are_concurrent_non_mutating_and_fallible() {
    let directory = tempdir().unwrap();
    let root = directory.path();
    assert!(Engine::open_readonly(root, Default::default()).is_err());
    assert!(!root.join(".kg").exists());
    let writer = Engine::open(root).unwrap();
    let path = writer.store_path();
    drop(writer);
    {
        let db = redb::Database::open(&path).unwrap();
        let tx = db.begin_write().unwrap();
        tx.open_table(redb::TableDefinition::<&str, &[u8]>::new("kg.nodes"))
            .unwrap()
            .insert("bad", b"invalid".as_slice())
            .unwrap();
        tx.commit().unwrap();
    }
    let before = fs::read(&path).unwrap();
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    let mut first = Engine::open_readonly(root, Default::default()).unwrap();
    let second = Engine::open_readonly(root, Default::default()).unwrap();
    assert!(first.index_repository().is_err());
    assert!(first.store().set_stale(true).is_err());
    assert!(first.store().write_batch(&kg::WriteBatch::new()).is_err());
    assert!(first.graph().is_err());
    assert!(second.stats().is_err());
    assert!(second.query().graph().is_err());
    assert!(second.query().export(Default::default()).is_err());
    drop((first, second));
    assert_eq!(before, fs::read(&path).unwrap());
    assert_eq!(modified, fs::metadata(&path).unwrap().modified().unwrap());
}

#[test]
fn mcp_query_recovers_after_busy_and_reads_the_published_generation() {
    let directory = tempdir().unwrap();
    let root = directory.path();
    write_file(root, "src/lib.rs", "pub fn save() {}\n");
    kg::init_kg_repository(root).unwrap();
    Engine::open(root).unwrap().index_repository().unwrap();
    let mut snapshot = kg::mcp::Snapshot::new(root, ".kg").unwrap();
    let before = snapshot
        .with_query(|_, _, state, _| state.to_owned())
        .unwrap();
    let mut writer = Engine::open(root).unwrap();
    assert!(matches!(
        snapshot.with_query(|_, _, _, _| ()),
        Err(kg::mcp::SnapshotError::Busy)
    ));
    write_file(root, "src/other.rs", "pub fn another() {}\n");
    writer.index_repository().unwrap();
    drop(writer);
    snapshot
        .with_query(|query, _, state, _| {
            assert!(query.is_store_backed());
            assert_ne!(state, before);
            assert!(query.resolve_symbol("another").is_ok());
        })
        .unwrap();
}

#[test]
fn f3_chunked_full_rebuild_matches_fresh_build() {
    let file_count = 140usize; // > 2 * DEFAULT_REBUILD_CHUNK_SIZE (64)
    let first = tempdir().unwrap();
    let second = tempdir().unwrap();
    for root in [first.path(), second.path()] {
        for index in 0..file_count {
            write_file(
                root,
                &format!("src/mod_{index:03}.rs"),
                &format!(
                    "pub fn f{index}() -> u32 {{\n    g{index}()\n}}\npub fn g{index}() -> u32 {{\n    {index}\n}}\n"
                ),
            );
        }
    }

    let config = EngineConfig {
        repo_name: Some("chunked-repo".to_string()),
        ..Default::default()
    };
    let mut first_engine = Engine::open_with_config(first.path(), config.clone()).unwrap();
    let report = first_engine.index_repository().unwrap();
    assert_eq!(report.files_indexed, file_count);
    first_engine.store().verify().unwrap();
    let first_snapshot = graph_snapshot(&first_engine);
    assert!(!first_snapshot.0.is_empty());
    assert!(!first_snapshot.1.is_empty());
    drop(first_engine);

    let mut second_engine = Engine::open_with_config(second.path(), config).unwrap();
    let second_report = second_engine.index_repository().unwrap();
    assert_eq!(second_report.files_indexed, file_count);
    second_engine.store().verify().unwrap();
    let second_snapshot = graph_snapshot(&second_engine);

    assert_eq!(first_snapshot, second_snapshot);
}
