//! Deterministic serializers for query reports.
//!
//! Every renderer sorts its inputs, escapes user-controlled text, and truncates
//! at node boundaries. JSON is the machine-readable contract and carries a
//! schema version plus the query metadata.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use super::{
    BlastRadiusReport, CallchainReport, ExportReport, OverviewReport, SubgraphEdge, SubgraphResult,
    SymbolRef,
};

/// Version of the JSON envelope written by [`OutputFormat::Json`].
pub const JSON_SCHEMA_VERSION: u32 = 1;

/// Supported query output formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    /// Terminal / LLM prompt form.
    #[default]
    Compact,
    /// Ultra-dense LLM format with short IDs and omitted unchanged metadata.
    LlmCompact,
    /// Versioned JSON envelope.
    Json,
    /// Mermaid flowchart.
    Mermaid,
    /// Graphviz DOT.
    Dot,
    /// Human-readable Markdown report.
    Markdown,
}

impl OutputFormat {
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value.trim().to_ascii_lowercase().as_str() {
            "compact" | "text" => OutputFormat::Compact,
            "llm" | "llm_compact" | "llmcompact" => OutputFormat::LlmCompact,
            "json" => OutputFormat::Json,
            "mermaid" => OutputFormat::Mermaid,
            "dot" | "graphviz" => OutputFormat::Dot,
            "markdown" | "md" => OutputFormat::Markdown,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            OutputFormat::Compact => "compact",
            OutputFormat::LlmCompact => "llm",
            OutputFormat::Json => "json",
            OutputFormat::Mermaid => "mermaid",
            OutputFormat::Dot => "dot",
            OutputFormat::Markdown => "markdown",
        }
    }
}

/// Deterministic 8-hex-digit short symbol ID (`sym:ab12cd34`) for compact LLM output.
pub fn short_symbol_id(uri: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in uri.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("sym:{hash:08x}")
}

/// Estimate LLM token count from rendered byte length (~4 bytes per token).
pub fn estimate_tokens(bytes: usize) -> usize {
    bytes.div_ceil(4)
}

impl std::fmt::Display for OutputFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Render-time caps and content switches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderOptions {
    pub max_nodes: usize,
    pub max_bytes: usize,
    pub include_docstrings: bool,
    pub compact_json: bool,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            max_nodes: 200,
            max_bytes: 64 * 1024,
            include_docstrings: false,
            compact_json: false,
        }
    }
}

/// A borrowed report ready to be rendered.
#[derive(Debug, Clone, Copy)]
pub enum QueryOutput<'a> {
    Neighborhood(&'a SubgraphResult),
    Impact(&'a BlastRadiusReport),
    Overview(&'a OverviewReport),
    Callchain(&'a CallchainReport),
    Export(&'a ExportReport),
}

impl<'a> QueryOutput<'a> {
    /// Render in the requested format, applying [`RenderOptions`].
    pub fn render(&self, format: OutputFormat, opts: RenderOptions) -> String {
        let rendered = match (*self, format) {
            (QueryOutput::Neighborhood(report), OutputFormat::Json) => json_envelope(
                &query_label(self),
                cap_neighborhood(report, opts.max_nodes),
                opts.compact_json,
            ),
            (QueryOutput::Impact(report), OutputFormat::Json) => json_envelope(
                &query_label(self),
                cap_impact(report, opts.max_nodes),
                opts.compact_json,
            ),
            (QueryOutput::Overview(report), OutputFormat::Json) => json_envelope(
                &query_label(self),
                cap_overview(report, opts.max_nodes),
                opts.compact_json,
            ),
            (QueryOutput::Callchain(report), OutputFormat::Json) => {
                json_envelope(&query_label(self), report.clone(), opts.compact_json)
            }
            (QueryOutput::Export(report), OutputFormat::Json) => {
                json_envelope(&query_label(self), report.clone(), opts.compact_json)
            }
            (QueryOutput::Neighborhood(report), fmt) => {
                let report = cap_neighborhood(report, opts.max_nodes);
                render_neighborhood(&report, fmt, &opts)
            }
            (QueryOutput::Impact(report), fmt) => {
                let report = cap_impact(report, opts.max_nodes);
                render_impact(&report, fmt, &opts)
            }
            (QueryOutput::Overview(report), fmt) => {
                let report = cap_overview(report, opts.max_nodes);
                render_overview(&report, fmt, &opts)
            }
            (QueryOutput::Callchain(report), fmt) => render_callchain(report, fmt, &opts),
            (QueryOutput::Export(report), fmt) => render_export(report, fmt, &opts),
        };

        if format == OutputFormat::Json {
            rendered
        } else {
            truncate_bytes(rendered, opts.max_bytes)
        }
    }

    /// Render in the requested format and return `(text, token_estimate)`.
    pub fn render_with_estimate(
        &self,
        format: OutputFormat,
        opts: RenderOptions,
    ) -> (String, usize) {
        let text = self.render(format, opts);
        let estimate = estimate_tokens(text.len());
        (text, estimate)
    }

    /// Build the JSON envelope directly as a `serde_json::Value` without a
    /// serialize-then-parse round-trip.
    pub fn render_json_value(
        &self,
        opts: &RenderOptions,
    ) -> Result<serde_json::Value, serde_json::Error> {
        let query = query_label(self);
        match *self {
            QueryOutput::Neighborhood(report) => serde_json::to_value(JsonEnvelope {
                schema_version: JSON_SCHEMA_VERSION,
                query: &query,
                report: cap_neighborhood(report, opts.max_nodes),
            }),
            QueryOutput::Impact(report) => serde_json::to_value(JsonEnvelope {
                schema_version: JSON_SCHEMA_VERSION,
                query: &query,
                report: cap_impact(report, opts.max_nodes),
            }),
            QueryOutput::Overview(report) => serde_json::to_value(JsonEnvelope {
                schema_version: JSON_SCHEMA_VERSION,
                query: &query,
                report: cap_overview(report, opts.max_nodes),
            }),
            QueryOutput::Callchain(report) => serde_json::to_value(JsonEnvelope {
                schema_version: JSON_SCHEMA_VERSION,
                query: &query,
                report,
            }),
            QueryOutput::Export(report) => serde_json::to_value(JsonEnvelope {
                schema_version: JSON_SCHEMA_VERSION,
                query: &query,
                report,
            }),
        }
    }
}

fn query_label(output: &QueryOutput<'_>) -> String {
    match output {
        QueryOutput::Neighborhood(report) => format!(
            "neighborhood {}",
            report
                .roots
                .iter()
                .map(|root| root.uri.as_str())
                .collect::<Vec<_>>()
                .join(",")
        ),
        QueryOutput::Impact(report) => format!(
            "impact {}",
            report
                .roots
                .iter()
                .map(|root| root.uri.as_str())
                .collect::<Vec<_>>()
                .join(",")
        ),
        QueryOutput::Overview(_) => "overview".to_string(),
        QueryOutput::Callchain(report) => {
            format!("callchain {} -> {}", report.from.uri, report.to.uri)
        }
        QueryOutput::Export(report) => format!("export {}", report.repo),
    }
}

#[derive(serde::Serialize)]
struct JsonEnvelope<'a, T> {
    schema_version: u32,
    query: &'a str,
    report: T,
}

fn json_envelope<T: serde::Serialize>(query: &str, report: T, compact: bool) -> String {
    let envelope = JsonEnvelope {
        schema_version: JSON_SCHEMA_VERSION,
        query,
        report,
    };
    let result = if compact {
        serde_json::to_string(&envelope)
    } else {
        serde_json::to_string_pretty(&envelope)
    };
    let mut text =
        result.unwrap_or_else(|error| format!("{{\"error\":\"serialization failed: {error}\"}}"));
    text.push('\n');
    text
}

fn cap_neighborhood(report: &SubgraphResult, max_nodes: usize) -> SubgraphResult {
    let max_nodes = max_nodes.max(1);
    if report.nodes.len() <= max_nodes {
        return report.clone();
    }

    let mut selected: Vec<SymbolRef> = Vec::with_capacity(max_nodes);
    let mut seen: HashSet<String> = HashSet::new();
    for root in &report.roots {
        if selected.len() < max_nodes && seen.insert(root.uri.clone()) {
            selected.push(root.clone());
        }
    }
    for node in &report.nodes {
        if selected.len() >= max_nodes {
            break;
        }
        if seen.insert(node.uri.clone()) {
            selected.push(node.clone());
        }
    }
    selected.sort_by(symbol_order);
    let keep: HashSet<&str> = selected.iter().map(|node| node.uri.as_str()).collect();

    let mut capped = report.clone();
    capped.edges = report
        .edges
        .iter()
        .filter(|edge| {
            keep.contains(edge.source_uri.as_str()) && keep.contains(edge.target_uri.as_str())
        })
        .cloned()
        .collect();
    capped.nodes = selected;
    capped.truncated = true;
    capped
}

fn cap_impact(report: &BlastRadiusReport, max_nodes: usize) -> BlastRadiusReport {
    let max_nodes = max_nodes.max(1);
    let total = report.direct_callers.len() + report.transitive_dependents.len();
    if total <= max_nodes {
        return report.clone();
    }

    let mut capped = report.clone();
    let direct = report.direct_callers.len().min(max_nodes);
    let remaining = max_nodes.saturating_sub(direct);
    capped.direct_callers.truncate(direct);
    capped.transitive_dependents.truncate(remaining);
    capped.truncated = true;
    capped
}

fn cap_overview(report: &OverviewReport, max_nodes: usize) -> OverviewReport {
    let max_nodes = max_nodes.max(1);
    if report.modules.len() <= max_nodes {
        return report.clone();
    }
    let mut capped = report.clone();
    capped.modules.truncate(max_nodes);
    capped.truncated = true;
    capped
}

fn symbol_order(left: &SymbolRef, right: &SymbolRef) -> std::cmp::Ordering {
    (&left.file_path, left.start_line, &left.uri).cmp(&(
        &right.file_path,
        right.start_line,
        &right.uri,
    ))
}

// ---------------------------------------------------------------------------
// Compact
// ---------------------------------------------------------------------------

fn render_neighborhood(
    report: &SubgraphResult,
    format: OutputFormat,
    opts: &RenderOptions,
) -> String {
    match format {
        OutputFormat::Compact => compact_neighborhood(report, opts),
        OutputFormat::LlmCompact => llm_neighborhood(report),
        OutputFormat::Mermaid => mermaid_neighborhood(report),
        OutputFormat::Dot => dot_neighborhood(report),
        OutputFormat::Markdown => markdown_neighborhood(report, opts),
        OutputFormat::Json => unreachable!("JSON is handled before this point"),
    }
}

fn render_impact(report: &BlastRadiusReport, format: OutputFormat, opts: &RenderOptions) -> String {
    match format {
        OutputFormat::Compact => compact_impact(report),
        OutputFormat::LlmCompact => llm_impact(report),
        OutputFormat::Mermaid => mermaid_impact(report),
        OutputFormat::Dot => dot_impact(report),
        OutputFormat::Markdown => markdown_impact(report, opts),
        OutputFormat::Json => unreachable!("JSON is handled before this point"),
    }
}

fn render_overview(report: &OverviewReport, format: OutputFormat, _opts: &RenderOptions) -> String {
    match format {
        OutputFormat::Compact => compact_overview(report),
        OutputFormat::LlmCompact => llm_overview(report),
        OutputFormat::Mermaid => mermaid_overview(report),
        OutputFormat::Dot => dot_overview(report),
        OutputFormat::Markdown => markdown_overview(report),
        OutputFormat::Json => unreachable!("JSON is handled before this point"),
    }
}

fn render_callchain(
    report: &CallchainReport,
    format: OutputFormat,
    opts: &RenderOptions,
) -> String {
    match format {
        OutputFormat::Compact => compact_callchain(report),
        OutputFormat::LlmCompact => llm_callchain(report),
        OutputFormat::Mermaid => mermaid_callchain(report),
        OutputFormat::Dot => dot_callchain(report),
        OutputFormat::Markdown => markdown_callchain(report, opts),
        OutputFormat::Json => unreachable!("JSON is handled before this point"),
    }
}

fn render_export(report: &ExportReport, format: OutputFormat, opts: &RenderOptions) -> String {
    match format {
        OutputFormat::Compact => compact_export(report),
        OutputFormat::LlmCompact => llm_export(report),
        OutputFormat::Mermaid => mermaid_export(report),
        OutputFormat::Dot => dot_export(report),
        OutputFormat::Markdown => markdown_export(report, opts),
        OutputFormat::Json => unreachable!("JSON is handled before this point"),
    }
}

fn llm_neighborhood(report: &SubgraphResult) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "neighborhood {} [{}] ({}n, {}e):",
        report.root.name,
        short_symbol_id(&report.root.uri),
        report.nodes.len(),
        report.edges.len()
    );
    let mut id_by_uri = HashMap::new();
    for node in &report.nodes {
        let short = short_symbol_id(&node.uri);
        id_by_uri.insert(node.uri.as_str(), short.clone());
        let _ = writeln!(
            out,
            "N {} {} {}:{}",
            short, node.name, node.file_path, node.start_line
        );
    }
    for edge in &report.edges {
        let src = id_by_uri
            .get(edge.source_uri.as_str())
            .cloned()
            .unwrap_or_else(|| short_symbol_id(&edge.source_uri));
        let dst = id_by_uri
            .get(edge.target_uri.as_str())
            .cloned()
            .unwrap_or_else(|| short_symbol_id(&edge.target_uri));
        let _ = writeln!(out, "E {} -{}-> {}", src, edge.kind.as_str(), dst);
    }
    if report.truncated {
        out.push_str("[truncated]\n");
    }
    out
}

fn llm_impact(report: &BlastRadiusReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "blast_radius {} [{}]:",
        report.root.name,
        short_symbol_id(&report.root.uri)
    );
    let _ = writeln!(
        out,
        "RISK: {} ({})",
        report.risk,
        report.risk_reasons.join("; ")
    );
    if !report.direct_callers.is_empty() {
        let callers: Vec<String> = report
            .direct_callers
            .iter()
            .map(|c| {
                format!(
                    "{}({}:{}) [{}]",
                    c.name,
                    c.file_path,
                    c.start_line,
                    short_symbol_id(&c.uri)
                )
            })
            .collect();
        let _ = writeln!(out, "DIRECT: {}", callers.join(", "));
    }
    if !report.transitive_dependents.is_empty() {
        let trans: Vec<String> = report
            .transitive_dependents
            .iter()
            .map(|c| {
                format!(
                    "{}({}:{}) [{}]",
                    c.name,
                    c.file_path,
                    c.start_line,
                    short_symbol_id(&c.uri)
                )
            })
            .collect();
        let _ = writeln!(out, "TRANSITIVE: {}", trans.join(", "));
    }
    if !report.impacted_files.is_empty() {
        let _ = writeln!(out, "FILES: {}", report.impacted_files.join(", "));
    }
    if report.truncated {
        out.push_str("[truncated]\n");
    }
    out
}

fn llm_overview(report: &OverviewReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "overview {}: {}f {}n {}e",
        report.repo_name, report.files, report.nodes, report.edges
    );
    if !report.languages.is_empty() {
        let langs: Vec<String> = report
            .languages
            .iter()
            .map(|l| format!("{}({})", l.language, l.files))
            .collect();
        let _ = writeln!(out, "LANGS: {}", langs.join(", "));
    }
    if !report.modules.is_empty() {
        let mods: Vec<String> = report
            .modules
            .iter()
            .map(|m| format!("{}({}s/{}in)", m.file_path, m.symbols, m.incoming_calls))
            .collect();
        let _ = writeln!(out, "MODULES: {}", mods.join(", "));
    }
    if !report.entrypoints.is_empty() {
        let entries: Vec<String> = report
            .entrypoints
            .iter()
            .map(|e| format!("{}({}:{})", e.name, e.file_path, e.start_line))
            .collect();
        let _ = writeln!(out, "ENTRY: {}", entries.join(", "));
    }
    if report.truncated {
        out.push_str("[truncated]\n");
    }
    out
}

fn llm_callchain(report: &CallchainReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "callchain {} -> {} ({} path(s)):",
        report.from.name,
        report.to.name,
        report.paths.len()
    );
    for (idx, path) in report.paths.iter().enumerate() {
        let hops: Vec<String> = path
            .symbols
            .iter()
            .map(|s| format!("{}({}:{})", s.name, s.file_path, s.start_line))
            .collect();
        let _ = writeln!(out, "{}: {}", idx + 1, hops.join(" -> "));
    }
    out
}

fn llm_export(report: &ExportReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "export {}: {}n {}e",
        report.repo,
        report.nodes.len(),
        report.edges.len()
    );
    for node in &report.nodes {
        let _ = writeln!(
            out,
            "N {} {} {}:{}",
            short_symbol_id(&node.uri),
            node.name,
            node.file_path,
            node.start_line
        );
    }
    for edge in &report.edges {
        let _ = writeln!(
            out,
            "E {} -{}-> {}",
            short_symbol_id(&edge.source_uri),
            edge.kind.as_str(),
            short_symbol_id(&edge.target_uri)
        );
    }
    out
}

fn compact_neighborhood(report: &SubgraphResult, opts: &RenderOptions) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "QUERY: neighborhood {}", report.root.uri);
    if report.roots.len() > 1 {
        let _ = writeln!(out, "ROOTS: {}", report.roots.len());
    }
    let _ = writeln!(out, "DIRECTION: {}", report.direction);
    let _ = writeln!(out, "DEPTH: {}", report.max_depth);

    let mut by_file: BTreeMap<&str, Vec<&SymbolRef>> = BTreeMap::new();
    for node in &report.nodes {
        by_file
            .entry(node.file_path.as_str())
            .or_default()
            .push(node);
    }

    let names: HashMap<&str, &str> = report
        .nodes
        .iter()
        .map(|node| (node.uri.as_str(), node.qualified_name.as_str()))
        .collect();
    let mut outgoing: HashMap<&str, Vec<&SubgraphEdge>> = HashMap::new();
    let mut incoming: HashMap<&str, Vec<&SubgraphEdge>> = HashMap::new();
    for edge in &report.edges {
        outgoing
            .entry(edge.source_uri.as_str())
            .or_default()
            .push(edge);
        incoming
            .entry(edge.target_uri.as_str())
            .or_default()
            .push(edge);
    }

    for (file, mut nodes) in by_file {
        nodes.sort_by(|left, right| symbol_order(left, right));
        let language = nodes
            .first()
            .map(|node| node.language.as_str())
            .unwrap_or("");
        let _ = writeln!(out, "FILE: {file} [lang: {language}]");
        for node in nodes {
            let _ = writeln!(
                out,
                "  {} {} ({}:{})",
                node.kind.as_str(),
                escape_text(&node.qualified_name),
                node.file_path,
                node.start_line
            );
            if opts.include_docstrings
                && let Some(docstring) = node.docstring.as_deref()
            {
                let _ = writeln!(out, "    docs: {}", escape_text(docstring));
            }

            let mut lines: BTreeSet<String> = BTreeSet::new();
            for edge in outgoing.get(node.uri.as_str()).into_iter().flatten() {
                let target = names
                    .get(edge.target_uri.as_str())
                    .copied()
                    .unwrap_or(edge.target_uri.as_str());
                lines.insert(format!("{} -> {}", edge.kind.as_str(), escape_text(target)));
            }
            for edge in incoming.get(node.uri.as_str()).into_iter().flatten() {
                let source = names
                    .get(edge.source_uri.as_str())
                    .copied()
                    .unwrap_or(edge.source_uri.as_str());
                let label = if edge.kind.is_invocation() {
                    format!("CALLED BY -> {}", escape_text(source))
                } else {
                    format!("{} <- {}", edge.kind.as_str(), escape_text(source))
                };
                lines.insert(label);
            }
            for line in lines {
                let _ = writeln!(out, "    {line}");
            }
        }
    }

    if report.truncated {
        out.push_str("[truncated]\n");
    }
    out
}

fn compact_impact(report: &BlastRadiusReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "IMPACT: {}", report.root.uri);
    if report.roots.len() > 1 {
        let _ = writeln!(out, "ROOTS: {}", report.roots.len());
    }
    let _ = writeln!(out, "RISK: {}", report.risk);
    let _ = writeln!(out, "REASONS:");
    for reason in &report.risk_reasons {
        let _ = writeln!(out, "  - {}", escape_text(reason));
    }

    let _ = writeln!(out, "DIRECT CALLERS ({}):", report.direct_callers.len());
    for symbol in &report.direct_callers {
        let _ = writeln!(out, "  - {}", escape_text(&symbol.short_location()));
    }
    let _ = writeln!(
        out,
        "TRANSITIVE DEPENDENTS ({}):",
        report.transitive_dependents.len()
    );
    for symbol in &report.transitive_dependents {
        let _ = writeln!(out, "  - {}", escape_text(&symbol.short_location()));
    }
    let _ = writeln!(out, "FILES ({}):", report.impacted_files.len());
    for file in &report.impacted_files {
        let _ = writeln!(out, "  - {}", escape_text(file));
    }

    if report.truncated {
        out.push_str("[truncated]\n");
    }
    out
}

fn compact_overview(report: &OverviewReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "OVERVIEW: {}", escape_text(&report.repo_name));
    let _ = writeln!(out, "FILES: {}", report.files);
    let _ = writeln!(out, "NODES: {}", report.nodes);
    let _ = writeln!(out, "EDGES: {}", report.edges);

    let _ = writeln!(out, "LANGUAGES:");
    for language in &report.languages {
        let _ = writeln!(
            out,
            "  {}: {} files, {} nodes",
            escape_text(&language.language),
            language.files,
            language.nodes
        );
    }
    let _ = writeln!(out, "MODULES:");
    for module in &report.modules {
        let _ = writeln!(
            out,
            "  {} [{}] symbols={} in={} out={}",
            escape_text(&module.file_path),
            escape_text(&module.language),
            module.symbols,
            module.incoming_calls,
            module.outgoing_calls
        );
    }
    let _ = writeln!(out, "CORE TYPES:");
    for core in &report.core_types {
        let _ = writeln!(
            out,
            "  {} {} (in={}) {}:{}",
            core.symbol.kind.as_str(),
            escape_text(&core.symbol.qualified_name),
            core.incoming,
            core.symbol.file_path,
            core.symbol.start_line
        );
    }
    let _ = writeln!(out, "ENTRYPOINTS:");
    for entrypoint in &report.entrypoints {
        let _ = writeln!(
            out,
            "  {} {} ({}:{})",
            entrypoint.kind.as_str(),
            escape_text(&entrypoint.qualified_name),
            entrypoint.file_path,
            entrypoint.start_line
        );
    }

    if report.truncated {
        out.push_str("[truncated]\n");
    }
    out
}

fn compact_callchain(report: &CallchainReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "CALLCHAIN: {} -> {}",
        escape_text(&report.from.qualified_name),
        escape_text(&report.to.qualified_name)
    );
    for (index, path) in report.paths.iter().enumerate() {
        let _ = writeln!(out, "PATH {} ({} hop(s)):", index + 1, path.edges.len());
        for (position, symbol) in path.symbols.iter().enumerate() {
            let _ = writeln!(
                out,
                "  {}. {} {} ({}:{})",
                position + 1,
                symbol.kind.as_str(),
                escape_text(&symbol.qualified_name),
                symbol.file_path,
                symbol.start_line
            );
            if let Some(edge) = path.edges.get(position)
                && let Some(next) = path.symbols.get(position + 1)
            {
                let _ = writeln!(
                    out,
                    "       {} -> {}",
                    edge.kind.as_str(),
                    escape_text(&next.qualified_name)
                );
            }
        }
    }
    if report.truncated {
        out.push_str("[truncated: path limit]\n");
    }
    out
}

// ---------------------------------------------------------------------------
// Markdown
// ---------------------------------------------------------------------------

fn markdown_neighborhood(report: &SubgraphResult, opts: &RenderOptions) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Neighborhood: `{}`\n",
        escape_markdown(&report.root.uri)
    );
    let _ = writeln!(out, "**Direction:** {}  ", report.direction);
    let _ = writeln!(out, "**Depth:** {}\n", report.max_depth);

    let _ = writeln!(out, "## Nodes ({})\n", report.nodes.len());
    let _ = writeln!(out, "| Symbol | Kind | File | Line |");
    let _ = writeln!(out, "|---|---|---|---:|");
    for node in &report.nodes {
        let _ = writeln!(
            out,
            "| `{}` | {} | `{}` | {} |",
            escape_markdown(&node.qualified_name),
            node.kind.as_str(),
            escape_markdown(&node.file_path),
            node.start_line
        );
        if opts.include_docstrings
            && let Some(docstring) = node.docstring.as_deref()
        {
            let _ = writeln!(out, "| ↳ {} | | | |", escape_markdown(docstring));
        }
    }

    let _ = writeln!(out, "\n## Edges ({})\n", report.edges.len());
    let _ = writeln!(out, "| From | Kind | To |");
    let _ = writeln!(out, "|---|---|---|");
    for edge in &report.edges {
        let _ = writeln!(
            out,
            "| `{}` | {} | `{}` |",
            escape_markdown(&short_uri(&edge.source_uri)),
            edge.kind.as_str(),
            escape_markdown(&short_uri(&edge.target_uri))
        );
    }
    if report.truncated {
        let _ = writeln!(out, "\n> Output truncated at the configured limit.");
    }
    out
}

fn markdown_impact(report: &BlastRadiusReport, _opts: &RenderOptions) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Blast radius: `{}`\n",
        escape_markdown(&report.root.uri)
    );
    let _ = writeln!(out, "**Risk:** **{}**\n", report.risk);
    let _ = writeln!(out, "## Why\n");
    for reason in &report.risk_reasons {
        let _ = writeln!(out, "- {}", escape_markdown(reason));
    }

    let _ = writeln!(
        out,
        "\n## Direct callers ({})\n",
        report.direct_callers.len()
    );
    write_symbol_list(&mut out, &report.direct_callers);
    let _ = writeln!(
        out,
        "\n## Transitive dependents ({})\n",
        report.transitive_dependents.len()
    );
    write_symbol_list(&mut out, &report.transitive_dependents);

    let _ = writeln!(
        out,
        "\n## Impacted files ({})\n",
        report.impacted_files.len()
    );
    for file in &report.impacted_files {
        let _ = writeln!(out, "- `{}`", escape_markdown(file));
    }
    if report.truncated {
        let _ = writeln!(out, "\n> Output truncated at the configured limit.");
    }
    out
}

fn markdown_overview(report: &OverviewReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Repository overview: `{}`\n",
        escape_markdown(&report.repo_name)
    );
    let _ = writeln!(out, "| Metric | Value |");
    let _ = writeln!(out, "|---|---:|");
    let _ = writeln!(out, "| Files | {} |", report.files);
    let _ = writeln!(out, "| Nodes | {} |", report.nodes);
    let _ = writeln!(out, "| Edges | {} |", report.edges);

    let _ = writeln!(out, "\n## Languages\n");
    let _ = writeln!(out, "| Language | Files | Nodes |");
    let _ = writeln!(out, "|---|---:|---:|");
    for language in &report.languages {
        let _ = writeln!(
            out,
            "| {} | {} | {} |",
            escape_markdown(&language.language),
            language.files,
            language.nodes
        );
    }

    let _ = writeln!(out, "\n## Modules\n");
    let _ = writeln!(
        out,
        "| Module | Language | Symbols | Incoming calls | Outgoing calls |"
    );
    let _ = writeln!(out, "|---|---|---:|---:|---:|");
    for module in &report.modules {
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} | {} |",
            escape_markdown(&module.file_path),
            escape_markdown(&module.language),
            module.symbols,
            module.incoming_calls,
            module.outgoing_calls
        );
    }

    let _ = writeln!(out, "\n## Core types\n");
    let _ = writeln!(out, "| Type | Kind | Incoming | Location |");
    let _ = writeln!(out, "|---|---|---:|---|");
    for core in &report.core_types {
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | `{}:{}` |",
            escape_markdown(&core.symbol.qualified_name),
            core.symbol.kind.as_str(),
            core.incoming,
            escape_markdown(&core.symbol.file_path),
            core.symbol.start_line
        );
    }

    let _ = writeln!(out, "\n## Entrypoints\n");
    if report.entrypoints.is_empty() {
        let _ = writeln!(out, "_None detected._");
    } else {
        for entrypoint in &report.entrypoints {
            let _ = writeln!(
                out,
                "- `{}` ({}) — `{}:{}`",
                escape_markdown(&entrypoint.qualified_name),
                entrypoint.kind.as_str(),
                escape_markdown(&entrypoint.file_path),
                entrypoint.start_line
            );
        }
    }
    if report.truncated {
        let _ = writeln!(out, "\n> Output truncated at the configured limit.");
    }
    out
}

fn markdown_callchain(report: &CallchainReport, _opts: &RenderOptions) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Callchain: `{}` → `{}`\n",
        escape_markdown(&report.from.qualified_name),
        escape_markdown(&report.to.qualified_name)
    );
    for (index, path) in report.paths.iter().enumerate() {
        let _ = writeln!(out, "## Path {} ({} hop(s))\n", index + 1, path.edges.len());
        for (position, symbol) in path.symbols.iter().enumerate() {
            let _ = writeln!(
                out,
                "{}. `{}` ({}) — `{}:{}`",
                position + 1,
                escape_markdown(&symbol.qualified_name),
                symbol.kind.as_str(),
                escape_markdown(&symbol.file_path),
                symbol.start_line
            );
            if let Some(edge) = path.edges.get(position)
                && let Some(next) = path.symbols.get(position + 1)
            {
                let _ = writeln!(
                    out,
                    "   - `{}` → `{}`",
                    edge.kind.as_str(),
                    escape_markdown(&next.qualified_name)
                );
            }
        }
        out.push('\n');
    }
    if report.truncated {
        let _ = writeln!(out, "> Output truncated at the path limit.");
    }
    out
}

fn write_symbol_list(out: &mut String, symbols: &[SymbolRef]) {
    if symbols.is_empty() {
        let _ = writeln!(out, "_None._");
        return;
    }
    for symbol in symbols {
        let _ = writeln!(
            out,
            "- `{}` ({}) — `{}:{}`",
            escape_markdown(&symbol.qualified_name),
            symbol.kind.as_str(),
            escape_markdown(&symbol.file_path),
            symbol.start_line
        );
    }
}

// ---------------------------------------------------------------------------
// Mermaid
// ---------------------------------------------------------------------------

fn mermaid_neighborhood(report: &SubgraphResult) -> String {
    let ids = symbol_ids(&report.nodes);
    let mut out = String::from("flowchart LR\n");
    for node in &report.nodes {
        let id = ids[node.uri.as_str()];
        let _ = writeln!(out, "  n{id}[\"{}\"]", mermaid_label(node));
    }
    for root in &report.roots {
        if let Some(id) = ids.get(root.uri.as_str()) {
            let _ = writeln!(out, "  class n{id} root;");
        }
    }
    for edge in &report.edges {
        let (Some(source), Some(target)) = (
            ids.get(edge.source_uri.as_str()),
            ids.get(edge.target_uri.as_str()),
        ) else {
            continue;
        };
        let _ = writeln!(out, "  n{source} -->|{}| n{target}", edge.kind.as_str());
    }
    out.push_str("  classDef root fill:#ffe8a3,stroke:#8a6d00;\n");
    out
}

fn mermaid_impact(report: &BlastRadiusReport) -> String {
    let mut symbols: Vec<SymbolRef> = Vec::new();
    symbols.extend(report.roots.iter().cloned());
    symbols.extend(report.direct_callers.iter().cloned());
    symbols.extend(report.transitive_dependents.iter().cloned());
    symbols.sort_by(symbol_order);
    symbols.dedup_by(|left, right| left.uri == right.uri);

    let ids = symbol_ids(&symbols);
    let mut out = String::from("flowchart RL\n");
    for symbol in &symbols {
        let id = ids[symbol.uri.as_str()];
        let _ = writeln!(out, "  n{id}[\"{}\"]", mermaid_label(symbol));
    }
    for root in &report.roots {
        if let Some(id) = ids.get(root.uri.as_str()) {
            let _ = writeln!(out, "  class n{id} root;");
        }
    }
    for symbol in &report.direct_callers {
        if let Some(id) = ids.get(symbol.uri.as_str()) {
            let _ = writeln!(out, "  class n{id} direct;");
        }
    }
    for symbol in &report.transitive_dependents {
        if let Some(id) = ids.get(symbol.uri.as_str()) {
            let _ = writeln!(out, "  class n{id} transitive;");
        }
    }
    out.push_str("  classDef root fill:#ffe8a3,stroke:#8a6d00;\n");
    out.push_str("  classDef direct fill:#ffd0d0,stroke:#8a0000;\n");
    out.push_str("  classDef transitive fill:#e8f0ff,stroke:#003f8a;\n");
    out
}

fn mermaid_overview(report: &OverviewReport) -> String {
    let mut out = String::from("flowchart TD\n");
    for (index, module) in report.modules.iter().enumerate() {
        let label = format!(
            "{}<br/>{} symbols / in {} / out {}",
            escape_mermaid(&module.file_path),
            module.symbols,
            module.incoming_calls,
            module.outgoing_calls
        );
        let _ = writeln!(out, "  m{index}[\"{label}\"]");
    }
    for entrypoint in &report.entrypoints {
        let _ = writeln!(
            out,
            "  %% entrypoint {} ({})",
            escape_mermaid(&entrypoint.qualified_name),
            escape_mermaid(&entrypoint.file_path)
        );
    }
    out
}

fn mermaid_callchain(report: &CallchainReport) -> String {
    let mut symbols: Vec<SymbolRef> = report
        .paths
        .iter()
        .flat_map(|path| path.symbols.iter().cloned())
        .collect();
    symbols.sort_by(symbol_order);
    symbols.dedup_by(|left, right| left.uri == right.uri);
    let ids = symbol_ids(&symbols);

    let mut out = String::from("flowchart LR\n");
    for symbol in &symbols {
        let id = ids[symbol.uri.as_str()];
        let _ = writeln!(out, "  n{id}[\"{}\"]", mermaid_label(symbol));
    }
    let mut emitted: BTreeSet<(usize, usize, &'static str)> = BTreeSet::new();
    for path in &report.paths {
        for edge in &path.edges {
            let (Some(source), Some(target)) = (
                ids.get(edge.source_uri.as_str()),
                ids.get(edge.target_uri.as_str()),
            ) else {
                continue;
            };
            if emitted.insert((*source, *target, edge.kind.as_str())) {
                let _ = writeln!(out, "  n{source} -->|{}| n{target}", edge.kind.as_str());
            }
        }
    }
    if let Some(id) = ids.get(report.from.uri.as_str()) {
        let _ = writeln!(out, "  class n{id} root;");
    }
    out.push_str("  classDef root fill:#ffe8a3,stroke:#8a6d00;\n");
    out
}

fn symbol_ids(symbols: &[SymbolRef]) -> BTreeMap<&str, usize> {
    symbols
        .iter()
        .enumerate()
        .map(|(index, symbol)| (symbol.uri.as_str(), index))
        .collect()
}

// ---------------------------------------------------------------------------
// DOT
// ---------------------------------------------------------------------------

fn dot_neighborhood(report: &SubgraphResult) -> String {
    let mut out = String::from("digraph kg {\n  rankdir=LR;\n");
    for node in &report.nodes {
        let _ = writeln!(
            out,
            "  \"{}\" [label=\"{}\", shape=box];",
            dot_escape(&node.uri),
            dot_label(node)
        );
    }
    for edge in &report.edges {
        let _ = writeln!(
            out,
            "  \"{}\" -> \"{}\" [label=\"{}\"];",
            dot_escape(&edge.source_uri),
            dot_escape(&edge.target_uri),
            edge.kind.as_str()
        );
    }
    out.push_str("}\n");
    out
}

fn dot_impact(report: &BlastRadiusReport) -> String {
    let mut out = String::from("digraph kg {\n  rankdir=RL;\n");
    for symbol in &report.roots {
        let _ = writeln!(
            out,
            "  \"{}\" [label=\"{}\", shape=doublebox, style=filled, fillcolor=\"#ffe8a3\"];",
            dot_escape(&symbol.uri),
            dot_label(symbol)
        );
    }
    for symbol in &report.direct_callers {
        let _ = writeln!(
            out,
            "  \"{}\" [label=\"{}\", shape=box, style=filled, fillcolor=\"#ffd0d0\"];",
            dot_escape(&symbol.uri),
            dot_label(symbol)
        );
    }
    for symbol in &report.transitive_dependents {
        let _ = writeln!(
            out,
            "  \"{}\" [label=\"{}\", shape=box];",
            dot_escape(&symbol.uri),
            dot_label(symbol)
        );
    }
    out.push_str("}\n");
    out
}

fn dot_overview(report: &OverviewReport) -> String {
    let mut out = String::from("digraph kg {\n  rankdir=LR;\n");
    for (index, module) in report.modules.iter().enumerate() {
        let _ = writeln!(
            out,
            "  m{index} [label=\"{}\\n{} symbols / in {} / out {}\", shape=box];",
            dot_escape(&module.file_path),
            module.symbols,
            module.incoming_calls,
            module.outgoing_calls
        );
    }
    out.push_str("}\n");
    out
}

fn dot_callchain(report: &CallchainReport) -> String {
    let mut symbols: Vec<SymbolRef> = report
        .paths
        .iter()
        .flat_map(|path| path.symbols.iter().cloned())
        .collect();
    symbols.sort_by(symbol_order);
    symbols.dedup_by(|left, right| left.uri == right.uri);

    let mut out = String::from("digraph kg {\n  rankdir=LR;\n");
    for symbol in &symbols {
        let _ = writeln!(
            out,
            "  \"{}\" [label=\"{}\", shape=box];",
            dot_escape(&symbol.uri),
            dot_label(symbol)
        );
    }
    let mut emitted: BTreeSet<(&str, &str, &'static str)> = BTreeSet::new();
    for path in &report.paths {
        for edge in &path.edges {
            if emitted.insert((
                edge.source_uri.as_str(),
                edge.target_uri.as_str(),
                edge.kind.as_str(),
            )) {
                let _ = writeln!(
                    out,
                    "  \"{}\" -> \"{}\" [label=\"{}\"];",
                    dot_escape(&edge.source_uri),
                    dot_escape(&edge.target_uri),
                    edge.kind.as_str()
                );
            }
        }
    }
    out.push_str("}\n");
    out
}

// ---------------------------------------------------------------------------
// Escaping and byte limits
// ---------------------------------------------------------------------------

fn escape_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => {
                let _ = write!(out, "\\u{{{:x}}}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out
}

pub(crate) fn escape_markdown(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace('`', "'")
        .replace(['\n', '\r'], " ")
}

pub(crate) fn escape_mermaid(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => out.push('\''),
            '`' => out.push('\''),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '[' => out.push('('),
            ']' => out.push(')'),
            '{' => out.push('('),
            '}' => out.push(')'),
            '|' => out.push('/'),
            '\n' | '\r' | '\t' => out.push(' '),
            ch => out.push(ch),
        }
    }
    out
}

pub(crate) fn mermaid_label(symbol: &SymbolRef) -> String {
    format!(
        "{}<br/>{}:{}",
        escape_mermaid(&symbol.qualified_name),
        escape_mermaid(&symbol.file_path),
        symbol.start_line
    )
}

pub(crate) fn dot_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

pub(crate) fn dot_label(symbol: &SymbolRef) -> String {
    format!(
        "{}\\n{}:{}",
        dot_escape(&symbol.qualified_name),
        dot_escape(&symbol.file_path),
        symbol.start_line
    )
}

pub(crate) fn short_uri(uri: &str) -> String {
    uri.rsplit_once('#')
        .map(|(_, fragment)| fragment.to_string())
        .unwrap_or_else(|| uri.to_string())
}

pub(crate) fn truncate_bytes(mut text: String, max_bytes: usize) -> String {
    if max_bytes == 0 || text.len() <= max_bytes {
        return text;
    }

    let mut boundary = max_bytes.min(text.len());
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    let cut = text[..boundary]
        .rfind('\n')
        .map(|index| index + 1)
        .unwrap_or(0);
    text.truncate(cut);
    text.push_str("[truncated: byte limit]\n");
    text
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

fn compact_export(report: &ExportReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "EXPORT: {}", report.repo);
    let _ = writeln!(
        out,
        "NODES: {} (total {})",
        report.nodes.len(),
        report.total_nodes
    );
    let _ = writeln!(
        out,
        "EDGES: {} (total {})",
        report.edges.len(),
        report.total_edges
    );
    for node in &report.nodes {
        let _ = writeln!(
            out,
            "NODE {} {} ({}:{})",
            node.uri,
            node.kind.as_str(),
            node.file_path,
            node.start_line
        );
    }
    for edge in &report.edges {
        let _ = writeln!(
            out,
            "EDGE {} -[{}]-> {}",
            edge.source_uri,
            edge.kind.as_str(),
            edge.target_uri
        );
    }
    if report.truncated {
        let _ = writeln!(out, "[truncated]");
    }
    out
}

fn markdown_export(report: &ExportReport, opts: &RenderOptions) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Graph export: `{}`\n", escape_markdown(&report.repo));
    let _ = writeln!(out, "| Metric | Emitted | Total |");
    let _ = writeln!(out, "|---|---:|---:|");
    let _ = writeln!(
        out,
        "| Nodes | {} | {} |",
        report.nodes.len(),
        report.total_nodes
    );
    let _ = writeln!(
        out,
        "| Edges | {} | {} |",
        report.edges.len(),
        report.total_edges
    );

    let _ = writeln!(out, "\n## Nodes ({})\n", report.nodes.len());
    let _ = writeln!(out, "| Symbol | Kind | File | Line |");
    let _ = writeln!(out, "|---|---|---|---:|");
    for node in &report.nodes {
        let _ = writeln!(
            out,
            "| `{}` | {} | `{}` | {} |",
            escape_markdown(&node.uri),
            node.kind.as_str(),
            escape_markdown(&node.file_path),
            node.start_line
        );
        if opts.include_docstrings
            && let Some(docstring) = node.docstring.as_deref()
        {
            let _ = writeln!(out, "| ↳ {} | | | |", escape_markdown(docstring));
        }
    }

    let _ = writeln!(out, "\n## Edges ({})\n", report.edges.len());
    let _ = writeln!(out, "| From | Kind | To |");
    let _ = writeln!(out, "|---|---|---|");
    for edge in &report.edges {
        let _ = writeln!(
            out,
            "| `{}` | {} | `{}` |",
            escape_markdown(&short_uri(&edge.source_uri)),
            edge.kind.as_str(),
            escape_markdown(&short_uri(&edge.target_uri))
        );
    }
    if report.truncated {
        let _ = writeln!(out, "\n> Output truncated at the configured limit.");
    }
    out
}

fn mermaid_export(report: &ExportReport) -> String {
    let ids = symbol_ids(&report.nodes);
    let mut out = String::from("flowchart LR\n");
    for node in &report.nodes {
        let id = ids[node.uri.as_str()];
        let _ = writeln!(out, "  n{id}[\"{}\"]", mermaid_label(node));
    }
    for edge in &report.edges {
        let (Some(source), Some(target)) = (
            ids.get(edge.source_uri.as_str()),
            ids.get(edge.target_uri.as_str()),
        ) else {
            continue;
        };
        let _ = writeln!(out, "  n{source} -->|{}| n{target}", edge.kind.as_str());
    }
    out
}

fn dot_export(report: &ExportReport) -> String {
    let mut out = String::from("digraph kg {\n  rankdir=LR;\n");
    for node in &report.nodes {
        let _ = writeln!(
            out,
            "  \"{}\" [label=\"{}\", shape=box];",
            dot_escape(&node.uri),
            dot_label(node)
        );
    }
    for edge in &report.edges {
        let _ = writeln!(
            out,
            "  \"{}\" -> \"{}\" [label=\"{}\"];",
            dot_escape(&edge.source_uri),
            dot_escape(&edge.target_uri),
            edge.kind.as_str()
        );
    }
    out.push_str("}\n");
    out
}

// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EdgeKind, NodeKind};
    use crate::query::fixtures::Fixture;
    use crate::query::{
        BlastRadiusOptions, NeighborhoodOptions, OverviewOptions, QueryConfig, QueryEngine,
        TraversalDirection,
    };

    fn fixture() -> Fixture {
        let mut f = Fixture::new("kg");
        let entry = f.add("src/main.rs", None, "main", NodeKind::Function, 1);
        let load = f.add("src/lib.rs", None, "load", NodeKind::Function, 3);
        let save = f.add("src/store.rs", None, "save", NodeKind::Function, 7);
        f.edge(&entry, &load, EdgeKind::Calls);
        f.edge(&load, &save, EdgeKind::Calls);
        f
    }

    fn engine<'g>(graph: &'g crate::graph::MemoryGraph) -> QueryEngine<'g> {
        QueryEngine::new(
            graph,
            QueryConfig {
                repo_name: Some("kg".to_string()),
                ..Default::default()
            },
        )
    }

    #[test]
    fn compact_neighborhood_contains_edges_and_is_deterministic() {
        let f = fixture();
        let q = engine(&f.graph);
        let report = q
            .neighborhood(
                "load",
                NeighborhoodOptions {
                    direction: TraversalDirection::Both,
                    ..Default::default()
                },
            )
            .unwrap();
        let first = QueryOutput::Neighborhood(&report)
            .render(OutputFormat::Compact, RenderOptions::default());
        let second = QueryOutput::Neighborhood(&report)
            .render(OutputFormat::Compact, RenderOptions::default());
        assert_eq!(first, second);
        assert!(first.contains("CALLS -> save"));
        assert!(first.contains("CALLED BY -> main"));
    }

    #[test]
    fn compact_output_is_a_stable_golden() {
        let mut f = Fixture::new("kg");
        let a = f.add("src/a.rs", None, "a", NodeKind::Function, 1);
        let b = f.add("src/b.rs", None, "b", NodeKind::Function, 2);
        f.edge(&a, &b, EdgeKind::Calls);

        let q = engine(&f.graph);
        let report = q.neighborhood("a", NeighborhoodOptions::default()).unwrap();
        let compact = QueryOutput::Neighborhood(&report)
            .render(OutputFormat::Compact, RenderOptions::default());
        let expected = "\
QUERY: neighborhood sym://kg/src/a.rs#a:fn
DIRECTION: both
DEPTH: 2
FILE: src/a.rs [lang: rust]
  function a (src/a.rs:1)
    CALLS -> b
FILE: src/b.rs [lang: rust]
  function b (src/b.rs:2)
    CALLED BY -> a
";
        assert_eq!(compact, expected);
    }

    #[test]
    fn json_envelope_has_schema_version_and_query() {
        let f = fixture();
        let q = engine(&f.graph);
        let report = q
            .neighborhood("load", NeighborhoodOptions::default())
            .unwrap();
        let json =
            QueryOutput::Neighborhood(&report).render(OutputFormat::Json, RenderOptions::default());
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["schema_version"], JSON_SCHEMA_VERSION);
        assert!(value["query"].as_str().unwrap().contains("neighborhood"));
        assert!(value["report"]["nodes"].is_array());
    }

    #[test]
    fn json_is_deterministic() {
        let f = fixture();
        let q = engine(&f.graph);
        let report = q
            .blast_radius("save", BlastRadiusOptions::default())
            .unwrap();
        let a = QueryOutput::Impact(&report).render(OutputFormat::Json, RenderOptions::default());
        let b = QueryOutput::Impact(&report).render(OutputFormat::Json, RenderOptions::default());
        assert_eq!(a, b);
        let _: serde_json::Value = serde_json::from_str(&a).unwrap();
    }

    #[test]
    fn mermaid_and_dot_escape_labels() {
        let mut f = Fixture::new("kg");
        let start = f.add("src/a.rs", None, "say\"hi", NodeKind::Function, 1);
        let end = f.add("src/b.rs", None, "done]", NodeKind::Function, 2);
        f.edge(&start, &end, EdgeKind::Calls);
        let q = engine(&f.graph);
        let report = q
            .neighborhood("say\"hi", NeighborhoodOptions::default())
            .unwrap();
        let mermaid = QueryOutput::Neighborhood(&report)
            .render(OutputFormat::Mermaid, RenderOptions::default());
        assert!(mermaid.contains("say'hi"));
        assert!(!mermaid.contains("\"say\"hi\""));
        let dot =
            QueryOutput::Neighborhood(&report).render(OutputFormat::Dot, RenderOptions::default());
        assert!(dot.starts_with("digraph kg {"));
        assert!(dot.contains("say\\\"hi"));
    }

    #[test]
    fn markdown_escapes_table_pipes() {
        let mut f = Fixture::new("kg");
        let weird = f.add("src/a.rs", None, "a|b", NodeKind::Function, 1);
        let q = engine(&f.graph);
        let report = q
            .neighborhood(&format!("{}", weird), NeighborhoodOptions::default())
            .unwrap();
        let markdown = QueryOutput::Neighborhood(&report)
            .render(OutputFormat::Markdown, RenderOptions::default());
        assert!(markdown.contains("a\\|b"));
        assert!(markdown.starts_with("# Neighborhood:"));
    }

    #[test]
    fn overview_markdown_lists_sections() {
        let f = fixture();
        let q = engine(&f.graph);
        let report = q.overview(OverviewOptions::default()).unwrap();
        let markdown =
            QueryOutput::Overview(&report).render(OutputFormat::Markdown, RenderOptions::default());
        assert!(markdown.contains("# Repository overview"));
        assert!(markdown.contains("## Languages"));
        assert!(markdown.contains("## Modules"));
        assert!(markdown.contains("## Core types"));
        assert!(markdown.contains("## Entrypoints"));
    }

    #[test]
    fn impact_compact_reports_risk_and_reasons() {
        let f = fixture();
        let q = engine(&f.graph);
        let report = q
            .blast_radius("save", BlastRadiusOptions::default())
            .unwrap();
        let compact =
            QueryOutput::Impact(&report).render(OutputFormat::Compact, RenderOptions::default());
        assert!(compact.contains("RISK: critical"));
        assert!(compact.contains("DIRECT CALLERS (1):"));
        assert!(compact.contains("entrypoint main reached"));
    }

    #[test]
    fn callchain_markdown_lists_paths() {
        let f = fixture();
        let q = engine(&f.graph);
        let report = q.callchain("main", "save", Default::default()).unwrap();
        let markdown = QueryOutput::Callchain(&report)
            .render(OutputFormat::Markdown, RenderOptions::default());
        assert!(markdown.contains("# Callchain"));
        assert!(markdown.contains("## Path 1"));
    }

    #[test]
    fn node_cap_sets_truncated_in_rendered_json() {
        let f = fixture();
        let q = engine(&f.graph);
        let report = q
            .neighborhood("load", NeighborhoodOptions::default())
            .unwrap();
        let json = QueryOutput::Neighborhood(&report).render(
            OutputFormat::Json,
            RenderOptions {
                max_nodes: 1,
                ..Default::default()
            },
        );
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["report"]["truncated"], true);
        assert_eq!(value["report"]["nodes"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn byte_limit_truncates_at_line_boundary() {
        let mut text = String::from("line one\nline two\nline three\n");
        text = truncate_bytes(text, 12);
        assert!(text.contains("[truncated: byte limit]"));
        assert!(text.starts_with("line one\n"));
    }

    #[test]
    fn output_format_parses_aliases() {
        assert_eq!(OutputFormat::parse("md"), Some(OutputFormat::Markdown));
        assert_eq!(OutputFormat::parse("GraphViz"), Some(OutputFormat::Dot));
        assert_eq!(OutputFormat::parse("text"), Some(OutputFormat::Compact));
        assert_eq!(OutputFormat::parse("yaml"), None);
        assert_eq!(OutputFormat::Json.to_string(), "json");
    }

    #[test]
    fn export_json_contains_every_node_and_edge() {
        let f = fixture();
        let q = engine(&f.graph);
        let report = q.export(Default::default()).unwrap();
        let json =
            QueryOutput::Export(&report).render(OutputFormat::Json, RenderOptions::default());
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(value["query"], "export kg");
        assert_eq!(value["report"]["total_nodes"], 3);
        assert_eq!(value["report"]["total_edges"], 2);
        assert_eq!(value["report"]["nodes"].as_array().unwrap().len(), 3);
        assert_eq!(value["report"]["edges"].as_array().unwrap().len(), 2);
        assert_eq!(value["report"]["truncated"], false);
    }

    #[test]
    fn export_graph_formats_are_deterministic_and_connected() {
        let f = fixture();
        let q = engine(&f.graph);
        let report = q.export(Default::default()).unwrap();

        for format in [OutputFormat::Mermaid, OutputFormat::Dot] {
            let first = QueryOutput::Export(&report).render(format, RenderOptions::default());
            let second = QueryOutput::Export(&report).render(format, RenderOptions::default());
            assert_eq!(first, second);
            assert!(first.contains("main"));
            assert!(first.contains("load"));
            assert!(first.contains("save"));
            assert!(first.contains("CALLS"));
        }
    }

    #[test]
    fn export_markdown_lists_all_sections() {
        let f = fixture();
        let q = engine(&f.graph);
        let report = q.export(Default::default()).unwrap();
        let markdown =
            QueryOutput::Export(&report).render(OutputFormat::Markdown, RenderOptions::default());
        assert!(markdown.contains("# Graph export: `kg`"));
        assert!(markdown.contains("## Nodes (3)"));
        assert!(markdown.contains("## Edges (2)"));
    }

    #[test]
    fn compact_json_and_render_json_value_match_pretty_json() {
        let f = fixture();
        let q = engine(&f.graph);
        let report = q.overview(Default::default()).unwrap();
        let output = QueryOutput::Overview(&report);

        let pretty = output.render(OutputFormat::Json, RenderOptions::default());
        let compact = output.render(
            OutputFormat::Json,
            RenderOptions {
                compact_json: true,
                ..RenderOptions::default()
            },
        );
        assert!(compact.len() < pretty.len());
        assert!(!compact.contains("\n  "));

        let direct = output.render_json_value(&RenderOptions::default()).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&pretty).unwrap();
        assert_eq!(direct, parsed);
    }

    #[test]
    fn llm_compact_is_denser_than_compact_and_estimates_tokens() {
        let f = fixture();
        let q = engine(&f.graph);
        let report = q.neighborhood("main", Default::default()).unwrap();
        let output = QueryOutput::Neighborhood(&report);

        let compact = output.render(OutputFormat::Compact, RenderOptions::default());
        let (llm, estimate) =
            output.render_with_estimate(OutputFormat::LlmCompact, RenderOptions::default());

        assert!(
            llm.len() < compact.len(),
            "llm:\n{llm}\ncompact:\n{compact}"
        );
        assert!(llm.contains("sym:"));
        assert!(!llm.contains("sym://"));
        assert_eq!(estimate, estimate_tokens(llm.len()));
    }
}
