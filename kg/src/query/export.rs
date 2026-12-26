//! Whole-graph export.
//!
//! Unlike the symbol-centric queries, an export copies every node and edge out
//! of the store into a presentation-ready report. The report is deterministic:
//! nodes are sorted by URI and edges by `(source, kind, target)`, so the same
//! store always produces byte-identical JSON, DOT, or Mermaid output.

use std::collections::{HashMap, HashSet};
use std::io::Write;

use crate::graph::MemoryGraph;
use crate::model::{CodeEdge, EdgeKind};
use crate::storage::{GraphStore, StorageError};

use super::serializers;
use super::{OutputFormat, RenderOptions, SubgraphEdge, SymbolRef, short_symbol_id};

/// Options for a whole-graph export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOptions {
    /// `None` exports every edge kind.
    pub edge_kinds: Option<Vec<EdgeKind>>,
    /// Maximum nodes to emit. `usize::MAX` means no limit.
    pub max_nodes: usize,
    /// Maximum edges to emit. `usize::MAX` means no limit.
    pub max_edges: usize,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            edge_kinds: None,
            max_nodes: usize::MAX,
            max_edges: usize::MAX,
        }
    }
}

/// A complete, presentation-ready snapshot of the graph.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ExportReport {
    /// Repository name used in the report.
    pub repo: String,
    /// Emitted nodes, sorted by URI.
    pub nodes: Vec<SymbolRef>,
    /// Emitted edges, sorted by `(source, kind, target)`.
    pub edges: Vec<SubgraphEdge>,
    /// Number of nodes in the store before any cap was applied.
    pub total_nodes: usize,
    /// Number of edges in the store before any cap was applied.
    pub total_edges: usize,
    /// True when `max_nodes` or `max_edges` dropped part of the graph.
    pub truncated: bool,
}

/// Build an export report from an in-memory graph.
pub(crate) fn build(graph: &MemoryGraph, repo: String, opts: ExportOptions) -> ExportReport {
    let total_nodes = graph.node_count();
    let total_edges = graph.edge_count();

    let max_nodes = opts.max_nodes.max(1);
    let max_edges = opts.max_edges.max(1);

    let mut nodes: Vec<SymbolRef> = graph
        .graph()
        .node_weights()
        .map(SymbolRef::from_node)
        .collect();
    nodes.sort_by(|left, right| left.uri.cmp(&right.uri));

    let truncated_nodes = nodes.len() > max_nodes;
    if truncated_nodes {
        nodes.truncate(max_nodes);
    }
    let included: HashSet<&str> = nodes.iter().map(|node| node.uri.as_str()).collect();

    let mut edges = Vec::new();
    for edge_index in graph.graph().edge_indices() {
        let Some((source_index, target_index)) = graph.graph().edge_endpoints(edge_index) else {
            continue;
        };
        let Some(edge) = graph.graph().edge_weight(edge_index) else {
            continue;
        };
        if let Some(allowed) = opts.edge_kinds.as_deref()
            && !allowed.contains(&edge.kind())
        {
            continue;
        }
        let (Some(source), Some(target)) =
            (graph.get_node(source_index), graph.get_node(target_index))
        else {
            continue;
        };
        if !included.contains(source.uri().as_str()) || !included.contains(target.uri().as_str()) {
            continue;
        }
        edges.push(SubgraphEdge::from_graph_edge(source, target, edge));
    }
    edges.sort_by(|left, right| {
        left.source_uri
            .cmp(&right.source_uri)
            .then_with(|| left.kind.as_str().cmp(right.kind.as_str()))
            .then_with(|| left.target_uri.cmp(&right.target_uri))
    });

    let truncated_edges = edges.len() > max_edges;
    if truncated_edges {
        edges.truncate(max_edges);
    }

    ExportReport {
        repo,
        nodes,
        edges,
        total_nodes,
        total_edges,
        truncated: truncated_nodes || truncated_edges,
    }
}

/// Build an export report from a generic read-only query source.
pub(crate) fn build_source<S: super::source::QuerySource>(
    source: &S,
    repo: String,
    opts: ExportOptions,
) -> Result<ExportReport, super::QueryError> {
    let total_nodes = source.node_count()?;
    let total_edges = source.edge_count()?;

    let max_nodes = opts.max_nodes.max(1);
    let max_edges = opts.max_edges.max(1);

    let mut nodes: Vec<SymbolRef> = Vec::new();
    source.for_each_node(&mut |node| {
        nodes.push(SymbolRef::from_node(&node));
        Ok(())
    })?;
    nodes.sort_by(|left, right| left.uri.cmp(&right.uri));

    let truncated_nodes = nodes.len() > max_nodes;
    if truncated_nodes {
        nodes.truncate(max_nodes);
    }
    let included: HashSet<String> = nodes.iter().map(|node| node.uri.clone()).collect();

    let mut edges = Vec::new();
    source.for_each_edge(&mut |edge| {
        if let Some(allowed) = opts.edge_kinds.as_deref()
            && !allowed.contains(&edge.kind())
        {
            return Ok(());
        }
        if !included.contains(edge.source_uri().as_str())
            || !included.contains(edge.target_uri().as_str())
        {
            return Ok(());
        }
        edges.push(SubgraphEdge::from_code_edge(&edge));
        Ok(())
    })?;
    edges.sort_by(|left, right| {
        left.source_uri
            .cmp(&right.source_uri)
            .then_with(|| left.kind.as_str().cmp(right.kind.as_str()))
            .then_with(|| left.target_uri.cmp(&right.target_uri))
    });

    let truncated_edges = edges.len() > max_edges;
    if truncated_edges {
        edges.truncate(max_edges);
    }

    Ok(ExportReport {
        repo,
        nodes,
        edges,
        total_nodes,
        total_edges,
        truncated: truncated_nodes || truncated_edges,
    })
}

/// Summary returned by [`stream_to_writer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamedExport {
    pub emitted_nodes: usize,
    pub emitted_edges: usize,
    pub total_nodes: usize,
    pub total_edges: usize,
    pub truncated: bool,
}

/// Stream an export directly from the persistent store to `writer`.
///
/// Unlike [`build`], no materialized [`ExportReport`] is constructed: nodes
/// are read in URI order and edges in deterministic `(source, kind, target)`
/// order from the persistent order index. Memory is bounded by the set of
/// emitted node URIs (needed to enforce the node-cap endpoint filter) plus one
/// decoded record and the optional byte-limit buffer.
///
/// Output is byte-for-byte identical to
/// `QueryOutput::Export(&build(...)).render(format, render)` for the same
/// store contents and options.
pub fn stream_to_writer<W: Write>(
    store: &GraphStore,
    repo: &str,
    opts: &ExportOptions,
    format: OutputFormat,
    render: &RenderOptions,
    writer: &mut W,
) -> Result<StreamedExport, StorageError> {
    let total_nodes = store.node_count()?;
    let total_edges = store.edge_count()?;
    let max_nodes = opts.max_nodes.max(1);
    let max_edges = opts.max_edges.max(1);

    let emitted_nodes = max_nodes.min(total_nodes);
    let truncated_nodes = emitted_nodes < total_nodes;
    // The store enforces edge endpoints at write time. Full exports can use
    // table lengths directly; only a node prefix needs membership checks.
    let included = if truncated_nodes {
        let mut prefix = HashSet::with_capacity(emitted_nodes);
        store.for_each_node(|node| {
            prefix.insert(node.uri().as_str().to_string());
            Ok(prefix.len() < emitted_nodes)
        })?;
        Some(prefix)
    } else {
        None
    };
    let eligible = if truncated_nodes || opts.edge_kinds.is_some() {
        let mut count = 0;
        store.for_each_edge_ordered(|edge| {
            if edge_allowed(&edge, opts, included.as_ref()) {
                count += 1;
            }
            Ok(count <= max_edges)
        })?;
        count
    } else {
        total_edges
    };
    let emitted_edges = eligible.min(max_edges);
    let truncated = truncated_nodes || eligible > max_edges;

    let byte_limit = if format == OutputFormat::Json {
        usize::MAX
    } else {
        render.max_bytes
    };
    let mut sink = Sink::new(writer, byte_limit);
    let mut ids: HashMap<String, usize> = HashMap::new();

    if format == OutputFormat::Json {
        write_json_header(&mut sink, repo)?;
    } else {
        write_export_header(
            &mut sink,
            format,
            repo,
            emitted_nodes,
            emitted_edges,
            total_nodes,
            total_edges,
        )?;
    }

    let mut node_position = 0usize;
    let mut first_json_node = true;
    store.for_each_node(|node| {
        if node_position >= emitted_nodes {
            return Ok(false);
        }
        let symbol = SymbolRef::from_node(&node);
        match format {
            OutputFormat::Json => {
                let pretty = serde_json::to_string_pretty(&symbol).map_err(|error| {
                    StorageError::Integrity(format!("export serialization failed: {error}"))
                })?;
                if first_json_node {
                    sink.write_str("\n")?;
                } else {
                    sink.write_str(",\n")?;
                }
                first_json_node = false;
                sink.write_str(&indent_json(&pretty, 6))?;
            }
            OutputFormat::Compact => {
                sink.line(format_args!(
                    "NODE {} {} ({}:{})",
                    symbol.uri,
                    symbol.kind.as_str(),
                    symbol.file_path,
                    symbol.start_line
                ))?;
            }
            OutputFormat::LlmCompact => {
                sink.line(format_args!(
                    "N {} {} {}:{}",
                    short_symbol_id(&symbol.uri),
                    symbol.name,
                    symbol.file_path,
                    symbol.start_line
                ))?;
            }
            OutputFormat::Dot => {
                sink.line(format_args!(
                    "  \"{}\" [label=\"{}\", shape=box];",
                    serializers::dot_escape(&symbol.uri),
                    serializers::dot_label(&symbol)
                ))?;
            }
            OutputFormat::Mermaid => {
                let id = node_position;
                ids.insert(symbol.uri.clone(), id);
                sink.line(format_args!(
                    "  n{id}[\"{}\"]",
                    serializers::mermaid_label(&symbol)
                ))?;
            }
            OutputFormat::Markdown => {
                sink.line(format_args!(
                    "| `{}` | {} | `{}` | {} |",
                    serializers::escape_markdown(&symbol.uri),
                    symbol.kind.as_str(),
                    serializers::escape_markdown(&symbol.file_path),
                    symbol.start_line
                ))?;
                if render.include_docstrings
                    && let Some(docstring) = symbol.docstring.as_deref()
                {
                    sink.line(format_args!(
                        "| ↳ {} | | | |",
                        serializers::escape_markdown(docstring)
                    ))?;
                }
            }
        }
        node_position += 1;
        Ok(true)
    })?;

    match format {
        OutputFormat::Json => {
            if first_json_node {
                sink.write_str("],\n    \"edges\": [")?;
            } else {
                sink.write_str("\n    ],\n    \"edges\": [")?;
            }
        }
        OutputFormat::Markdown => {
            sink.line(format_args!("\n## Edges ({emitted_edges})\n"))?;
            sink.line(format_args!("| From | Kind | To |"))?;
            sink.line(format_args!("|---|---|---|"))?;
        }
        OutputFormat::Compact
        | OutputFormat::LlmCompact
        | OutputFormat::Mermaid
        | OutputFormat::Dot => {}
    }

    let mut edge_position = 0usize;
    let mut first_json_edge = true;
    store.for_each_edge_ordered(|edge| {
        if !edge_allowed(&edge, opts, included.as_ref()) {
            return Ok(true);
        }
        if edge_position >= emitted_edges {
            return Ok(false);
        }
        let subgraph = SubgraphEdge::from_code_edge(&edge);
        match format {
            OutputFormat::Json => {
                let pretty = serde_json::to_string_pretty(&subgraph).map_err(|error| {
                    StorageError::Integrity(format!("export serialization failed: {error}"))
                })?;
                if first_json_edge {
                    sink.write_str("\n")?;
                } else {
                    sink.write_str(",\n")?;
                }
                first_json_edge = false;
                sink.write_str(&indent_json(&pretty, 6))?;
            }
            OutputFormat::Compact => {
                sink.line(format_args!(
                    "EDGE {} -[{}]-> {}",
                    subgraph.source_uri,
                    subgraph.kind.as_str(),
                    subgraph.target_uri
                ))?;
            }
            OutputFormat::LlmCompact => {
                sink.line(format_args!(
                    "E {} -{}-> {}",
                    short_symbol_id(&subgraph.source_uri),
                    subgraph.kind.as_str(),
                    short_symbol_id(&subgraph.target_uri)
                ))?;
            }
            OutputFormat::Dot => {
                sink.line(format_args!(
                    "  \"{}\" -> \"{}\" [label=\"{}\"];",
                    serializers::dot_escape(&subgraph.source_uri),
                    serializers::dot_escape(&subgraph.target_uri),
                    subgraph.kind.as_str()
                ))?;
            }
            OutputFormat::Mermaid => {
                if let (Some(source), Some(target)) = (
                    ids.get(subgraph.source_uri.as_str()),
                    ids.get(subgraph.target_uri.as_str()),
                ) {
                    sink.line(format_args!(
                        "  n{source} -->|{}| n{target}",
                        subgraph.kind.as_str()
                    ))?;
                }
            }
            OutputFormat::Markdown => {
                sink.line(format_args!(
                    "| `{}` | {} | `{}` |",
                    serializers::escape_markdown(&serializers::short_uri(&subgraph.source_uri)),
                    subgraph.kind.as_str(),
                    serializers::escape_markdown(&serializers::short_uri(&subgraph.target_uri))
                ))?;
            }
        }
        edge_position += 1;
        Ok(true)
    })?;

    match format {
        OutputFormat::Json => {
            if first_json_edge {
                sink.write_str("],\n")?;
            } else {
                sink.write_str("\n    ],\n")?;
            }
            sink.line(format_args!("    \"total_nodes\": {total_nodes},"))?;
            sink.line(format_args!("    \"total_edges\": {total_edges},"))?;
            sink.line(format_args!("    \"truncated\": {truncated}"))?;
            sink.line(format_args!("  }}"))?;
            sink.line(format_args!("}}"))?;
        }
        OutputFormat::Markdown => {
            if truncated {
                sink.line(format_args!(
                    "\n> Output truncated at the configured limit."
                ))?;
            }
        }
        OutputFormat::Dot => sink.line(format_args!("}}"))?,
        OutputFormat::Compact if truncated => sink.line(format_args!("[truncated]"))?,
        OutputFormat::Compact | OutputFormat::LlmCompact | OutputFormat::Mermaid => {}
    }

    sink.finish()?;
    Ok(StreamedExport {
        emitted_nodes,
        emitted_edges,
        total_nodes,
        total_edges,
        truncated,
    })
}

fn write_export_header<W: Write>(
    sink: &mut Sink<'_, W>,
    format: OutputFormat,
    repo: &str,
    emitted_nodes: usize,
    emitted_edges: usize,
    total_nodes: usize,
    total_edges: usize,
) -> std::io::Result<()> {
    match format {
        OutputFormat::Compact => {
            sink.line(format_args!("EXPORT: {repo}"))?;
            sink.line(format_args!("NODES: {emitted_nodes} (total {total_nodes})"))?;
            sink.line(format_args!("EDGES: {emitted_edges} (total {total_edges})"))?;
        }
        OutputFormat::LlmCompact => {
            sink.line(format_args!(
                "export {repo}: {emitted_nodes}n {emitted_edges}e"
            ))?;
        }
        OutputFormat::Markdown => {
            sink.line(format_args!(
                "# Graph export: `{}`\n",
                serializers::escape_markdown(repo)
            ))?;
            sink.line(format_args!("| Metric | Emitted | Total |"))?;
            sink.line(format_args!("|---|---:|---:|"))?;
            sink.line(format_args!("| Nodes | {emitted_nodes} | {total_nodes} |"))?;
            sink.line(format_args!("| Edges | {emitted_edges} | {total_edges} |"))?;
            sink.line(format_args!("\n## Nodes ({emitted_nodes})\n"))?;
            sink.line(format_args!("| Symbol | Kind | File | Line |"))?;
            sink.line(format_args!("|---|---|---|---:|"))?;
        }
        OutputFormat::Mermaid => sink.line(format_args!("flowchart LR"))?,
        OutputFormat::Dot => {
            sink.line(format_args!("digraph kg {{"))?;
            sink.line(format_args!("  rankdir=LR;"))?;
        }
        OutputFormat::Json => unreachable!(),
    }
    Ok(())
}

fn edge_allowed(edge: &CodeEdge, opts: &ExportOptions, included: Option<&HashSet<String>>) -> bool {
    if let Some(allowed) = opts.edge_kinds.as_deref()
        && !allowed.contains(&edge.kind())
    {
        return false;
    }
    included.is_none_or(|nodes| {
        nodes.contains(edge.source_uri().as_str()) && nodes.contains(edge.target_uri().as_str())
    })
}

fn write_json_header<W: Write>(sink: &mut Sink<'_, W>, repo: &str) -> std::io::Result<()> {
    let query = format!("export {repo}");
    let query_json = serde_json::to_string(&query).unwrap_or_else(|_| "\"\"".to_string());
    let repo_json = serde_json::to_string(repo).unwrap_or_else(|_| "\"\"".to_string());
    sink.write_str(&format!(
        "{{\n  \"schema_version\": 1,\n  \"query\": {query_json},\n  \"report\": {{\n    \"repo\": {repo_json},\n    \"nodes\": ["
    ))
}

fn indent_json(text: &str, spaces: usize) -> String {
    let prefix = " ".repeat(spaces);
    let mut out = String::with_capacity(text.len() + text.lines().count() * spaces);
    for (index, line) in text.lines().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        out.push_str(&prefix);
        out.push_str(line);
    }
    out
}

/// Streaming output sink with an optional byte cap.
///
/// `usize::MAX` and `0` stream directly, matching the renderer's convention
/// that `max_bytes == 0` disables byte truncation. Finite positive limits keep
/// at most one line beyond the cap before applying the same line-aware
/// truncation rule as the in-memory renderer.
enum Sink<'a, W: Write> {
    Direct(&'a mut W),
    Budget {
        writer: &'a mut W,
        limit: usize,
        buffer: Vec<u8>,
        exceeded: bool,
    },
}

impl<'a, W: Write> Sink<'a, W> {
    fn new(writer: &'a mut W, limit: usize) -> Self {
        if limit == usize::MAX || limit == 0 {
            Self::Direct(writer)
        } else {
            Self::Budget {
                writer,
                limit,
                buffer: Vec::new(),
                exceeded: false,
            }
        }
    }

    fn write_str(&mut self, text: &str) -> std::io::Result<()> {
        match self {
            Self::Direct(writer) => writer.write_all(text.as_bytes()),
            Self::Budget {
                buffer,
                limit,
                exceeded,
                ..
            } => {
                if *exceeded {
                    return Ok(());
                }
                if buffer.len() + text.len() > *limit {
                    *exceeded = true;
                }
                buffer.extend_from_slice(text.as_bytes());
                Ok(())
            }
        }
    }

    fn line(&mut self, args: std::fmt::Arguments<'_>) -> std::io::Result<()> {
        let mut text = String::new();
        std::fmt::write(&mut text, args).expect("writing formatted text into a String cannot fail");
        text.push('\n');
        self.write_str(&text)
    }

    fn finish(self) -> std::io::Result<()> {
        match self {
            Self::Direct(writer) => writer.flush(),
            Self::Budget {
                writer,
                limit,
                buffer,
                exceeded,
            } => {
                let text =
                    String::from_utf8(buffer).expect("streaming export only writes UTF-8 text");
                let text = if exceeded {
                    serializers::truncate_bytes(text, limit)
                } else {
                    text
                };
                writer.write_all(text.as_bytes())?;
                writer.flush()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::NodeKind;
    use crate::query::fixtures::Fixture;

    fn fixture() -> Fixture {
        let mut f = Fixture::new("kg");
        let entry = f.add("src/main.rs", None, "main", NodeKind::Function, 1);
        let load = f.add("src/lib.rs", None, "load", NodeKind::Function, 3);
        let save = f.add("src/store.rs", None, "save", NodeKind::Function, 7);
        f.edge(&entry, &load, EdgeKind::Calls);
        f.edge(&load, &save, EdgeKind::Calls);
        f.edge(&entry, &load, EdgeKind::Contains);
        f
    }

    #[test]
    fn exports_every_node_and_edge_sorted() {
        let f = fixture();
        let report = build(&f.graph, f.repo.clone(), ExportOptions::default());

        assert_eq!(report.nodes.len(), 3);
        assert_eq!(report.edges.len(), 3);
        assert_eq!(report.total_nodes, 3);
        assert_eq!(report.total_edges, 3);
        assert!(!report.truncated);

        let uris: Vec<_> = report.nodes.iter().map(|node| node.uri.as_str()).collect();
        let mut sorted = uris.clone();
        sorted.sort_unstable();
        assert_eq!(uris, sorted);
    }

    #[test]
    fn edge_filter_keeps_all_nodes() {
        let f = fixture();
        let report = build(
            &f.graph,
            f.repo.clone(),
            ExportOptions {
                edge_kinds: Some(vec![EdgeKind::Calls]),
                ..Default::default()
            },
        );

        assert_eq!(report.nodes.len(), 3);
        assert_eq!(report.edges.len(), 2);
        assert!(report.edges.iter().all(|edge| edge.kind == EdgeKind::Calls));
    }

    #[test]
    fn node_cap_drops_edges_with_missing_endpoints() {
        let f = fixture();
        let report = build(
            &f.graph,
            f.repo.clone(),
            ExportOptions {
                max_nodes: 1,
                ..Default::default()
            },
        );

        assert_eq!(report.nodes.len(), 1);
        assert_eq!(report.edges.len(), 0);
        assert!(report.truncated);
        assert_eq!(report.total_nodes, 3);
    }

    #[test]
    fn edge_cap_marks_truncation() {
        let f = fixture();
        let report = build(
            &f.graph,
            f.repo.clone(),
            ExportOptions {
                max_edges: 1,
                ..Default::default()
            },
        );

        assert_eq!(report.nodes.len(), 3);
        assert_eq!(report.edges.len(), 1);
        assert!(report.truncated);
        assert_eq!(report.total_edges, 3);
    }

    fn streaming_store(f: &Fixture) -> (tempfile::TempDir, GraphStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = GraphStore::open(dir.path().join("graph.redb")).unwrap();
        store.save_graph(&f.graph).unwrap();
        (dir, store)
    }

    fn assert_stream_matches_store_formats(
        f: &Fixture,
        opts: &ExportOptions,
        render: &RenderOptions,
    ) {
        let (_dir, store) = streaming_store(f);
        let query = crate::query::QueryEngine::new(
            &f.graph,
            crate::query::QueryConfig {
                repo_name: Some(f.repo.clone()),
                ..Default::default()
            },
        );
        let report = query.export(opts.clone()).unwrap();

        for format in [
            OutputFormat::Json,
            OutputFormat::Compact,
            OutputFormat::LlmCompact,
            OutputFormat::Dot,
            OutputFormat::Mermaid,
            OutputFormat::Markdown,
        ] {
            let expected =
                crate::query::QueryOutput::Export(&report).render(format, render.clone());
            let mut out = Vec::new();
            let summary =
                stream_to_writer(&store, &f.repo, opts, format, render, &mut out).unwrap();
            assert_eq!(
                String::from_utf8(out).unwrap(),
                expected,
                "streaming {format:?} export diverged"
            );
            assert_eq!(summary.emitted_nodes, report.nodes.len(), "{format:?}");
            assert_eq!(summary.emitted_edges, report.edges.len(), "{format:?}");
            assert_eq!(summary.total_nodes, report.total_nodes, "{format:?}");
            assert_eq!(summary.total_edges, report.total_edges, "{format:?}");
            assert_eq!(summary.truncated, report.truncated, "{format:?}");
        }
    }

    #[test]
    fn streaming_export_matches_full_export_for_all_formats() {
        let f = fixture();
        assert_stream_matches_store_formats(
            &f,
            &ExportOptions::default(),
            &RenderOptions {
                max_bytes: usize::MAX,
                ..Default::default()
            },
        );
    }

    #[test]
    fn streaming_export_matches_caps_and_filters() {
        let f = fixture();
        let cases = [
            ExportOptions {
                edge_kinds: Some(vec![EdgeKind::Calls]),
                ..Default::default()
            },
            ExportOptions {
                max_nodes: 2,
                ..Default::default()
            },
            ExportOptions {
                max_edges: 1,
                ..Default::default()
            },
            ExportOptions {
                max_nodes: 1,
                max_edges: 0,
                ..Default::default()
            },
        ];
        for opts in cases {
            assert_stream_matches_store_formats(
                &f,
                &opts,
                &RenderOptions {
                    max_bytes: usize::MAX,
                    ..Default::default()
                },
            );
        }
    }

    #[test]
    fn streaming_export_matches_byte_limited_non_json_output() {
        let f = fixture();
        for limit in [1usize, 24, 120, 500, 0] {
            assert_stream_matches_store_formats(
                &f,
                &ExportOptions::default(),
                &RenderOptions {
                    max_bytes: limit,
                    ..Default::default()
                },
            );
        }
    }

    #[test]
    fn streaming_empty_store_matches_full_export() {
        let mut f = Fixture::new("kg");
        f.graph = MemoryGraph::new();
        assert_stream_matches_store_formats(
            &f,
            &ExportOptions::default(),
            &RenderOptions {
                max_bytes: usize::MAX,
                ..Default::default()
            },
        );
    }
}
