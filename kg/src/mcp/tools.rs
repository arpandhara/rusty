//! Tool registry, JSON Schemas, argument validation, and result shaping.

use serde_json::{Map, Value, json};

use crate::mcp::protocol::{DEFAULT_TOOL_BUDGET_BYTES, HARD_MAX_NODES, TOOL_TEXT_BYTES};
use crate::query::{
    BlastRadiusOptions, CallchainOptions, NeighborhoodOptions, OutputFormat, OverviewOptions,
    QueryEngine, QueryError, QueryOutput, RenderOptions, SymbolRef, TraversalDirection,
};

/// Server-wide defaults applied to every tool call.
#[derive(Debug, Clone)]
pub struct ToolConfig {
    /// Format used when a tool call omits `format`.
    pub default_format: OutputFormat,
    /// CLI-level node cap (`--max-nodes`), never above the hard cap.
    pub max_nodes: usize,
}

impl Default for ToolConfig {
    fn default() -> Self {
        Self {
            default_format: OutputFormat::LlmCompact,
            max_nodes: crate::mcp::protocol::DEFAULT_MAX_NODES,
        }
    }
}

/// One tool result before it is wrapped in the MCP content envelope.
#[derive(Debug, Clone)]
pub struct ToolOutcome {
    pub text: String,
    pub is_error: bool,
    pub structured: Option<Value>,
    pub truncated: bool,
    pub token_estimate: usize,
}

/// Snapshot freshness metadata passed from the MCP server into tool handlers.
#[derive(Debug, Clone, Copy)]
pub struct SnapshotState<'a> {
    pub state: &'a str,
    pub stale: bool,
}

impl ToolOutcome {
    fn text(text: String) -> Self {
        let token_estimate = crate::query::estimate_tokens(text.len());
        Self {
            text,
            is_error: false,
            structured: None,
            truncated: false,
            token_estimate,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        let text = message.into();
        let token_estimate = crate::query::estimate_tokens(text.len());
        Self {
            text,
            is_error: true,
            structured: None,
            truncated: false,
            token_estimate,
        }
    }
}

/// Deterministic tool descriptors returned by `tools/list`.
pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "kg_get_overview",
            "description": "Summarize repository shape: file and symbol counts, languages, modules, core types, and entrypoints. Call this first to orient before narrower queries.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "max_modules": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "default": 20,
                        "description": "Maximum modules to list."
                    },
                    "format": {
                        "type": "string",
                        "enum": ["compact", "llm", "json"],
                        "default": "llm",
                        "description": "Output format. Prefer llm or compact for prompts and json for programmatic use."
                    },
                    "token_budget": {
                        "type": "integer",
                        "minimum": 256,
                        "maximum": 196608,
                        "default": 4096,
                        "description": "Approximate response token budget (4 bytes per token)."
                    },
                    "if_state": {
                        "type": "string",
                        "description": "State returned for this exact tool and argument set; if unchanged, returns a tiny unchanged marker."
                    }
                },
                "required": []
            }
        },
        {
            "name": "kg_query_neighborhood",
            "description": "Show the callers, callees, and related symbols within k hops of one symbol. Use this before reading files to understand local structure.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "symbol": {
                        "type": "string",
                        "description": "Symbol URI, qualified name (Linker::link), or unique name (link)."
                    },
                    "depth": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 5,
                        "default": 2,
                        "description": "Maximum number of hops."
                    },
                    "direction": {
                        "type": "string",
                        "enum": ["callers", "callees", "both"],
                        "default": "both",
                        "description": "Traverse incoming edges, outgoing edges, or both."
                    },
                    "max_nodes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 1000,
                        "default": 200,
                        "description": "Maximum nodes to include in the response."
                    },
                    "format": {
                        "type": "string",
                        "enum": ["compact", "llm", "json", "mermaid"],
                        "default": "llm",
                        "description": "Output format. Prefer llm or compact for prompts and json for programmatic use."
                    },
                    "token_budget": {
                        "type": "integer",
                        "minimum": 256,
                        "maximum": 196608,
                        "default": 4096,
                        "description": "Approximate response token budget (4 bytes per token)."
                    },
                    "cursor": {
                        "type": "string",
                        "description": "Pagination cursor returned by a truncated response (e.g. 'offset:20')."
                    },
                    "if_state": {
                        "type": "string",
                        "description": "Optional snapshot state token; if unchanged, returns a tiny unchanged marker."
                    }
                },
                "required": ["symbol"]
            }
        },
        {
            "name": "kg_blast_radius",
            "description": "Report direct and transitive dependents of a symbol, the files affected, and an explainable risk level. Use before changing a widely used function or type.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "symbol": {
                        "type": "string",
                        "description": "Symbol URI, qualified name, or unique name."
                    },
                    "depth": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 32,
                        "default": 8,
                        "description": "Maximum reverse hops."
                    },
                    "max_nodes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 1000,
                        "default": 200,
                        "description": "Maximum dependents to include."
                    },
                    "include_structural": {
                        "type": "boolean",
                        "default": false,
                        "description": "Include Contains and MemberOf edges in reverse traversal."
                    },
                    "format": {
                        "type": "string",
                        "enum": ["compact", "llm", "json", "markdown"],
                        "default": "llm",
                        "description": "Output format."
                    },
                    "token_budget": {
                        "type": "integer",
                        "minimum": 256,
                        "maximum": 196608,
                        "default": 4096,
                        "description": "Approximate response token budget (4 bytes per token)."
                    },
                    "cursor": {
                        "type": "string",
                        "description": "Pagination cursor returned by a truncated response (e.g. 'offset:20')."
                    },
                    "if_state": {
                        "type": "string",
                        "description": "Optional snapshot state token; if unchanged, returns a tiny unchanged marker."
                    }
                },
                "required": ["symbol"]
            }
        },
        {
            "name": "kg_find_callers",
            "description": "List the direct callers of one symbol with file and line locations. Use for a quick 'who calls this?' check.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "symbol": {
                        "type": "string",
                        "description": "Symbol URI, qualified name, or unique name."
                    },
                    "max_results": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 1000,
                        "default": 100,
                        "description": "Maximum callers to list."
                    },
                    "token_budget": {
                        "type": "integer",
                        "minimum": 256,
                        "maximum": 196608,
                        "default": 4096,
                        "description": "Approximate response token budget (4 bytes per token)."
                    },
                    "if_state": {
                        "type": "string",
                        "description": "Optional snapshot state token; if unchanged, returns a tiny unchanged marker."
                    }
                },
                "required": ["symbol"]
            }
        },
        {
            "name": "kg_callchain",
            "description": "Find the shortest call path(s) from one symbol to another. Use to explain how two pieces of code are connected.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "from": {
                        "type": "string",
                        "description": "Starting symbol URI, qualified name, or unique name."
                    },
                    "to": {
                        "type": "string",
                        "description": "Target symbol URI, qualified name, or unique name."
                    },
                    "max_depth": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 32,
                        "default": 8,
                        "description": "Maximum hops to search."
                    },
                    "max_paths": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 5,
                        "default": 1,
                        "description": "Maximum shortest paths to return."
                    },
                    "format": {
                        "type": "string",
                        "enum": ["compact", "llm", "json", "mermaid"],
                        "default": "llm",
                        "description": "Output format."
                    },
                    "token_budget": {
                        "type": "integer",
                        "minimum": 256,
                        "maximum": 196608,
                        "default": 4096,
                        "description": "Approximate response token budget (4 bytes per token)."
                    },
                    "if_state": {
                        "type": "string",
                        "description": "Optional snapshot state token; if unchanged, returns a tiny unchanged marker."
                    }
                },
                "required": ["from", "to"]
            }
        },
        {
            "name": "kg_get_symbol",
            "description": "Look up a symbol's URI, kind, file, span and bounded source-derived signature and docstring.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "symbol": {
                        "type": "string",
                        "description": "Symbol URI, qualified name, or unique name."
                    },
                    "if_state": {
                        "type": "string",
                        "description": "Optional snapshot state token; if unchanged, returns a tiny unchanged marker."
                    }
                },
                "required": ["symbol"]
            }
        },
        {
            "name": "kg_diff_impact",
            "description": "Compute merged blast radius for symbols in changed files or an explicit symbol list. Use after edits or before committing.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "paths": {
                        "type": "array",
                        "maxItems": 1000,
                        "items": { "type": "string" },
                        "description": "Changed repository-relative file paths."
                    },
                    "symbols": {
                        "type": "array",
                        "maxItems": 1000,
                        "items": { "type": "string" },
                        "description": "Explicit changed symbol URIs, qualified names, or short IDs."
                    },
                    "depth": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 32,
                        "default": 4,
                        "description": "Maximum reverse hops per symbol."
                    },
                    "max_nodes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 1000,
                        "default": 200,
                        "description": "Maximum dependents to include."
                    },
                    "format": {
                        "type": "string",
                        "enum": ["compact", "llm", "json", "markdown"],
                        "default": "llm",
                        "description": "Output format."
                    },
                    "token_budget": {
                        "type": "integer",
                        "minimum": 256,
                        "maximum": 196608,
                        "default": 4096,
                        "description": "Approximate response token budget (4 bytes per token)."
                    },
                    "if_state": {
                        "type": "string",
                        "description": "Optional snapshot state token; if unchanged, returns a tiny unchanged marker."
                    }
                },
                "required": []
            }
        }
    ])
}

/// Execute one tool call without snapshot state metadata.
pub fn call(
    engine: &QueryEngine<'_>,
    name: &str,
    arguments: Option<&Value>,
    config: &ToolConfig,
) -> ToolOutcome {
    call_with_state(engine, name, arguments, config, None)
}

struct RequestOptions {
    budget_bytes: usize,
    // Handlers may return this only after validating all arguments.
    unchanged: Option<ToolOutcome>,
}

/// Execute one tool call with optional snapshot state metadata for `if_state` gating.
pub fn call_with_state(
    engine: &QueryEngine<'_>,
    name: &str,
    arguments: Option<&Value>,
    config: &ToolConfig,
    snapshot_state: Option<SnapshotState<'_>>,
) -> ToolOutcome {
    let _span = tracing::debug_span!("mcp.tool_call", tool = name).entered();
    let arguments = match arguments {
        None => None,
        Some(value) if value.is_object() => value.as_object(),
        Some(_) => return ToolOutcome::error("arguments must be a JSON object"),
    };

    let limit = match budget_bytes_arg(arguments) {
        Ok(bytes) => bytes,
        Err(message) => return ToolOutcome::error(message),
    };
    let if_state = match string_arg(arguments, "if_state", false) {
        Ok(value) => value,
        Err(message) => return ToolOutcome::error(message),
    };
    let state = snapshot_state.map(|snapshot| {
        use sha2::{Digest, Sha256};
        let args = arguments
            .into_iter()
            .flatten()
            .filter(|(k, _)| *k != "if_state")
            .collect::<std::collections::BTreeMap<_, _>>();
        let identity = json!([
            snapshot.state,
            snapshot.stale,
            name,
            args,
            config.max_nodes,
            format!("{:?}", config.default_format)
        ]);
        (
            format!("{:x}", Sha256::digest(identity.to_string())),
            snapshot.stale,
        )
    });
    let unchanged = state.as_ref().and_then(|(token, _)| {
        (if_state.as_ref() == Some(token)).then(|| {
            let mut hit = ToolOutcome::text("unchanged".into());
            hit.structured = Some(json!({"unchanged": true}));
            hit
        })
    });
    // Leave room for the state token and stale bit during page selection.
    let options = RequestOptions {
        budget_bytes: if state.is_some() { limit - 96 } else { limit },
        unchanged,
    };
    let engine = &engine.for_request(Default::default());
    let mut outcome = match name {
        "kg_get_overview" => get_overview(engine, arguments, config, options),
        "kg_query_neighborhood" => query_neighborhood(engine, arguments, config, options),
        "kg_blast_radius" => blast_radius(engine, arguments, config, options),
        "kg_find_callers" => find_callers(engine, arguments, config, options),
        "kg_callchain" => callchain(engine, arguments, config, options),
        "kg_get_symbol" => get_symbol(engine, arguments, options),
        "kg_diff_impact" => diff_impact(engine, arguments, config, options),
        other => ToolOutcome::error(format!("unknown tool '{other}'")),
    };
    if !outcome.is_error
        && let Some((token, stale)) = state
    {
        if let Some(Value::Object(map)) = outcome.structured.as_mut() {
            map.insert("state".into(), json!(token));
            map.insert("stale".into(), json!(stale));
        } else {
            outcome
                .text
                .insert_str(0, &format!("state: {token} (stale={stale})\n"));
        }
    }
    truncate_outcome_with_budget(outcome, limit)
}

fn get_overview(
    engine: &QueryEngine<'_>,
    args: Option<&Map<String, Value>>,
    config: &ToolConfig,
    options: RequestOptions,
) -> ToolOutcome {
    if let Err(message) =
        ensure_allowed(args, &["max_modules", "format", "token_budget", "if_state"])
    {
        return ToolOutcome::error(message);
    }
    let (max_modules, clamp_note) = match int_arg(args, "max_modules", 20, 1, 100) {
        Ok(value) => value,
        Err(message) => return ToolOutcome::error(message),
    };
    let format = match format_arg(
        args,
        &[
            OutputFormat::Compact,
            OutputFormat::LlmCompact,
            OutputFormat::Json,
        ],
        config,
    ) {
        Ok(format) => format,
        Err(message) => return ToolOutcome::error(message),
    };
    if let Some(hit) = options.unchanged {
        return hit;
    }
    let effective = effective_nodes(max_modules, config.max_nodes);

    let report = match engine.overview(OverviewOptions {
        max_modules: effective,
    }) {
        Ok(report) => report,
        Err(error) => return ToolOutcome::error(describe_error(error)),
    };

    let mut notes = clamp_note.into_iter().collect::<Vec<_>>();
    if effective != max_modules {
        notes.push(format!("note: max_modules clamped to {effective}"));
    }
    render_candidate(
        QueryOutput::Overview(&report),
        format,
        effective,
        &notes,
        report.truncated,
        None,
    )
}

fn query_neighborhood(
    engine: &QueryEngine<'_>,
    args: Option<&Map<String, Value>>,
    config: &ToolConfig,
    options: RequestOptions,
) -> ToolOutcome {
    if let Err(message) = ensure_allowed(
        args,
        &[
            "symbol",
            "depth",
            "direction",
            "max_nodes",
            "format",
            "token_budget",
            "cursor",
            "if_state",
        ],
    ) {
        return ToolOutcome::error(message);
    }
    let symbol = match string_arg(args, "symbol", true) {
        Ok(Some(symbol)) => symbol,
        Ok(None) => return ToolOutcome::error("missing required argument 'symbol'"),
        Err(message) => return ToolOutcome::error(message),
    };
    let (depth, depth_note) = match int_arg(args, "depth", 2, 1, 5) {
        Ok(value) => value,
        Err(message) => return ToolOutcome::error(message),
    };
    let direction = match enum_arg(args, "direction", "both", &["callers", "callees", "both"]) {
        Ok("callers") => TraversalDirection::Incoming,
        Ok("callees") => TraversalDirection::Outgoing,
        Ok(_) => TraversalDirection::Both,
        Err(message) => return ToolOutcome::error(message),
    };
    let (max_nodes, nodes_note) = match int_arg(args, "max_nodes", 200, 1, HARD_MAX_NODES) {
        Ok(value) => value,
        Err(message) => return ToolOutcome::error(message),
    };
    let format = match format_arg(
        args,
        &[
            OutputFormat::Compact,
            OutputFormat::LlmCompact,
            OutputFormat::Json,
            OutputFormat::Mermaid,
        ],
        config,
    ) {
        Ok(format) => format,
        Err(message) => return ToolOutcome::error(message),
    };
    let budget_bytes = options.budget_bytes;
    let offset = match cursor_offset_arg(args) {
        Ok(offset) => offset,
        Err(message) => return ToolOutcome::error(message),
    };
    let effective = effective_nodes(max_nodes, config.max_nodes);

    if let Some(hit) = options.unchanged {
        return hit;
    }
    let mut full_report = match engine.neighborhood(
        &symbol,
        NeighborhoodOptions {
            max_depth: depth,
            direction,
            edge_kinds: None,
            max_nodes: HARD_MAX_NODES,
        },
    ) {
        Ok(report) => report,
        Err(error) => return ToolOutcome::error(describe_error(error)),
    };

    // Put the root first so a wide star's edges are distributed with the
    // leaves rather than concentrated in one oversized final row.
    full_report
        .nodes
        .sort_by_key(|node| node.uri != full_report.root.uri);
    let mut notes = clamp_notes(depth_note, nodes_note);
    if effective != max_nodes {
        notes.push(format!("note: max_nodes clamped to {effective}"));
    }
    let total_nodes = full_report.nodes.len();
    if offset != 0 && offset >= total_nodes {
        return ToolOutcome::error("invalid cursor: neighborhood page is exhausted");
    }
    if full_report.truncated {
        notes.push("truncated: graph traversal limit".into());
    }
    let mut cap = effective.min(total_nodes.saturating_sub(offset)).max(1);
    loop {
        let (sliced, shown) = slice_neighborhood(&full_report, offset, cap);
        let has_more = offset + shown < total_nodes;
        let next_cursor = if has_more && shown > 0 {
            Some(format!("offset:{}", offset + shown))
        } else {
            None
        };
        let mut page_notes = notes.clone();
        if format != OutputFormat::Json
            && let Some(cursor) = &next_cursor
        {
            page_notes.push(format!("next_cursor: {cursor}"));
        }
        let mut outcome = render_candidate(
            QueryOutput::Neighborhood(&sliced),
            format,
            cap,
            &page_notes,
            sliced.truncated,
            next_cursor,
        );
        if let Some(json) = outcome.structured.as_mut() {
            json["graph_truncated"] = json!(full_report.truncated);
        }
        if outcome_fits(&outcome, budget_bytes) || cap <= 1 {
            return outcome;
        }
        cap = (cap / 2).max(1);
    }
}

fn blast_radius(
    engine: &QueryEngine<'_>,
    args: Option<&Map<String, Value>>,
    config: &ToolConfig,
    options: RequestOptions,
) -> ToolOutcome {
    if let Err(message) = ensure_allowed(
        args,
        &[
            "symbol",
            "depth",
            "max_nodes",
            "include_structural",
            "format",
            "token_budget",
            "cursor",
            "if_state",
        ],
    ) {
        return ToolOutcome::error(message);
    }
    let symbol = match string_arg(args, "symbol", true) {
        Ok(Some(symbol)) => symbol,
        Ok(None) => return ToolOutcome::error("missing required argument 'symbol'"),
        Err(message) => return ToolOutcome::error(message),
    };
    let (depth, depth_note) = match int_arg(args, "depth", 8, 1, 32) {
        Ok(value) => value,
        Err(message) => return ToolOutcome::error(message),
    };
    let (max_nodes, nodes_note) = match int_arg(args, "max_nodes", 200, 1, HARD_MAX_NODES) {
        Ok(value) => value,
        Err(message) => return ToolOutcome::error(message),
    };
    let include_structural = match bool_arg(args, "include_structural", false) {
        Ok(value) => value,
        Err(message) => return ToolOutcome::error(message),
    };
    let format = match format_arg(
        args,
        &[
            OutputFormat::Compact,
            OutputFormat::LlmCompact,
            OutputFormat::Json,
            OutputFormat::Markdown,
        ],
        config,
    ) {
        Ok(format) => format,
        Err(message) => return ToolOutcome::error(message),
    };
    let budget_bytes = options.budget_bytes;
    let offset = match cursor_offset_arg(args) {
        Ok(offset) => offset,
        Err(message) => return ToolOutcome::error(message),
    };
    let effective = effective_nodes(max_nodes, config.max_nodes);

    if let Some(hit) = options.unchanged {
        return hit;
    }
    let full_report = match engine.blast_radius(
        &symbol,
        BlastRadiusOptions {
            max_depth: depth,
            // The traversal counts the root; the page counts dependents.
            max_nodes: HARD_MAX_NODES + 1,
            include_structural,
        },
    ) {
        Ok(report) => report,
        Err(error) => return ToolOutcome::error(describe_error(error)),
    };

    let mut notes = clamp_notes(depth_note, nodes_note);
    if effective != max_nodes {
        notes.push(format!("note: max_nodes clamped to {effective}"));
    }
    let total_dependents =
        full_report.direct_callers.len() + full_report.transitive_dependents.len();
    if offset != 0 && offset >= total_dependents {
        return ToolOutcome::error("invalid cursor: impact page is exhausted");
    }
    if full_report.truncated {
        notes.push("truncated: graph traversal limit".into());
    }
    let mut cap = effective
        .min(total_dependents.saturating_sub(offset))
        .max(1);
    loop {
        let (sliced, shown) = slice_blast_radius(&full_report, offset, cap);
        let has_more = offset + shown < total_dependents;
        let next_cursor = if has_more && shown > 0 {
            Some(format!("offset:{}", offset + shown))
        } else {
            None
        };
        let mut page_notes = notes.clone();
        if format != OutputFormat::Json
            && let Some(cursor) = &next_cursor
        {
            page_notes.push(format!("next_cursor: {cursor}"));
        }
        let mut outcome = render_candidate(
            QueryOutput::Impact(&sliced),
            format,
            cap,
            &page_notes,
            sliced.truncated,
            next_cursor,
        );
        if let Some(json) = outcome.structured.as_mut() {
            json["graph_truncated"] = json!(full_report.truncated);
        }
        if outcome_fits(&outcome, budget_bytes) || cap <= 1 {
            return outcome;
        }
        cap = (cap / 2).max(1);
    }
}

fn find_callers(
    engine: &QueryEngine<'_>,
    args: Option<&Map<String, Value>>,
    config: &ToolConfig,
    options: RequestOptions,
) -> ToolOutcome {
    if let Err(message) =
        ensure_allowed(args, &["symbol", "max_results", "token_budget", "if_state"])
    {
        return ToolOutcome::error(message);
    }
    let symbol = match string_arg(args, "symbol", true) {
        Ok(Some(symbol)) => symbol,
        Ok(None) => return ToolOutcome::error("missing required argument 'symbol'"),
        Err(message) => return ToolOutcome::error(message),
    };
    let (max_results, clamp_note) = match int_arg(args, "max_results", 100, 1, HARD_MAX_NODES) {
        Ok(value) => value,
        Err(message) => return ToolOutcome::error(message),
    };
    if let Some(hit) = options.unchanged {
        return hit;
    }
    let budget_bytes = options.budget_bytes;
    let effective = effective_nodes(max_results, config.max_nodes);

    let report = match engine.blast_radius(
        &symbol,
        BlastRadiusOptions {
            max_depth: 1,
            max_nodes: effective + 1,
            include_structural: false,
        },
    ) {
        Ok(report) => report,
        Err(error) => return ToolOutcome::error(describe_error(error)),
    };

    let mut truncated = report.truncated;
    let mut callers = report.direct_callers.clone();
    if callers.len() > effective {
        callers.truncate(effective);
        truncated = true;
    }

    let mut text = String::new();
    text.push_str(&format!(
        "Direct callers of {}:\n",
        report.root.short_location()
    ));
    if callers.is_empty() {
        text.push_str("  (none)\n");
    } else {
        for caller in &callers {
            text.push_str("  - ");
            text.push_str(&caller.short_location());
            text.push('\n');
        }
    }
    if truncated {
        text.push_str("[truncated: result limit]\n");
    }
    if let Some(note) = clamp_note {
        text.insert_str(0, &format!("{note}\n"));
    }
    if effective != max_results {
        text.insert_str(0, &format!("note: max_results clamped to {effective}\n"));
    }

    truncate_outcome_with_budget(
        ToolOutcome {
            token_estimate: crate::query::estimate_tokens(text.len()),
            text,
            is_error: false,
            structured: None,
            truncated,
        },
        budget_bytes,
    )
}

fn callchain(
    engine: &QueryEngine<'_>,
    args: Option<&Map<String, Value>>,
    config: &ToolConfig,
    options: RequestOptions,
) -> ToolOutcome {
    if let Err(message) = ensure_allowed(
        args,
        &[
            "from",
            "to",
            "max_depth",
            "max_paths",
            "format",
            "token_budget",
            "if_state",
        ],
    ) {
        return ToolOutcome::error(message);
    }
    let from = match string_arg(args, "from", true) {
        Ok(Some(value)) => value,
        Ok(None) => return ToolOutcome::error("missing required argument 'from'"),
        Err(message) => return ToolOutcome::error(message),
    };
    let to = match string_arg(args, "to", true) {
        Ok(Some(value)) => value,
        Ok(None) => return ToolOutcome::error("missing required argument 'to'"),
        Err(message) => return ToolOutcome::error(message),
    };
    let (max_depth, depth_note) = match int_arg(args, "max_depth", 8, 1, 32) {
        Ok(value) => value,
        Err(message) => return ToolOutcome::error(message),
    };
    let (max_paths, paths_note) = match int_arg(args, "max_paths", 1, 1, 5) {
        Ok(value) => value,
        Err(message) => return ToolOutcome::error(message),
    };
    let format = match format_arg(
        args,
        &[
            OutputFormat::Compact,
            OutputFormat::LlmCompact,
            OutputFormat::Json,
            OutputFormat::Mermaid,
        ],
        config,
    ) {
        Ok(format) => format,
        Err(message) => return ToolOutcome::error(message),
    };
    if let Some(hit) = options.unchanged {
        return hit;
    }
    let report = match engine.callchain(
        &from,
        &to,
        CallchainOptions {
            max_depth,
            max_paths,
        },
    ) {
        Ok(report) => report,
        Err(error) => return ToolOutcome::error(describe_error(error)),
    };

    let notes = clamp_notes(depth_note, paths_note);
    render_candidate(
        QueryOutput::Callchain(&report),
        format,
        config.max_nodes,
        &notes,
        report.truncated,
        None,
    )
}

fn get_symbol(
    engine: &QueryEngine<'_>,
    args: Option<&Map<String, Value>>,
    options: RequestOptions,
) -> ToolOutcome {
    if let Err(message) = ensure_allowed(args, &["symbol", "if_state"]) {
        return ToolOutcome::error(message);
    }
    let symbol = match string_arg(args, "symbol", true) {
        Ok(Some(symbol)) => symbol,
        Ok(None) => return ToolOutcome::error("missing required argument 'symbol'"),
        Err(message) => return ToolOutcome::error(message),
    };
    if let Some(hit) = options.unchanged {
        return hit;
    }
    let symbol = match engine.resolve_symbol(&symbol) {
        Ok(symbol) => symbol,
        Err(error) => return ToolOutcome::error(describe_error(error)),
    };

    ToolOutcome::text(symbol_text(&symbol))
}

fn diff_impact(
    engine: &QueryEngine<'_>,
    args: Option<&Map<String, Value>>,
    config: &ToolConfig,
    options: RequestOptions,
) -> ToolOutcome {
    if let Err(message) = ensure_allowed(
        args,
        &[
            "paths",
            "symbols",
            "depth",
            "max_nodes",
            "format",
            "token_budget",
            "if_state",
        ],
    ) {
        return ToolOutcome::error(message);
    }
    let paths = match string_array_arg(args, "paths") {
        Ok(paths) => paths,
        Err(message) => return ToolOutcome::error(message),
    };
    let symbols = match string_array_arg(args, "symbols") {
        Ok(symbols) => symbols,
        Err(message) => return ToolOutcome::error(message),
    };
    if paths.is_empty() && symbols.is_empty() {
        return ToolOutcome::error("provide at least one of 'paths' or 'symbols'");
    }
    let (depth, depth_note) = match int_arg(args, "depth", 4, 1, 32) {
        Ok(value) => value,
        Err(message) => return ToolOutcome::error(message),
    };
    let (max_nodes, nodes_note) = match int_arg(args, "max_nodes", 200, 1, HARD_MAX_NODES) {
        Ok(value) => value,
        Err(message) => return ToolOutcome::error(message),
    };
    let mut diff_config = config.clone();
    diff_config.default_format = OutputFormat::LlmCompact;
    let format = match format_arg(
        args,
        &[
            OutputFormat::Compact,
            OutputFormat::LlmCompact,
            OutputFormat::Json,
            OutputFormat::Markdown,
        ],
        &diff_config,
    ) {
        Ok(format) => format,
        Err(message) => return ToolOutcome::error(message),
    };
    if let Some(hit) = options.unchanged {
        return hit;
    }
    let budget_bytes = options.budget_bytes;
    let effective = effective_nodes(max_nodes, config.max_nodes);

    let mut targets = std::collections::BTreeSet::new();
    for normalized in paths
        .iter()
        .map(|p| p.replace('\\', "/"))
        .collect::<std::collections::BTreeSet<_>>()
    {
        let nodes = match engine.nodes_for_file(&normalized) {
            Ok(nodes) => nodes,
            Err(error) => return ToolOutcome::error(describe_error(error)),
        };
        for node in nodes {
            if !node.kind().is_container() {
                targets.insert(node.uri().clone());
                if targets.len() > effective {
                    return ToolOutcome::error(
                        "query budget exhausted: too many diff roots; narrow paths or increase max_nodes",
                    );
                }
            }
        }
    }
    for sym in symbols.iter().collect::<std::collections::BTreeSet<_>>() {
        match engine.resolve_symbol(sym) {
            Ok(resolved) => {
                let Ok(uri) = resolved.uri.parse() else {
                    return ToolOutcome::error("invalid indexed symbol URI");
                };
                targets.insert(uri);
                if targets.len() > effective {
                    return ToolOutcome::error(
                        "query budget exhausted: too many diff roots; narrow symbols or increase max_nodes",
                    );
                }
            }
            Err(error) => return ToolOutcome::error(describe_error(error)),
        }
    }
    if targets.is_empty() {
        return ToolOutcome::text("no indexed symbols found for the supplied paths".to_string());
    }

    let targets: Vec<_> = targets.into_iter().collect();
    let merged = match engine.impact_roots(
        &targets,
        BlastRadiusOptions {
            max_depth: depth,
            max_nodes: effective,
            include_structural: false,
        },
    ) {
        Ok(report) => report,
        Err(error) => return ToolOutcome::error(describe_error(error)),
    };

    let mut notes = Vec::new();
    if let Some(note) = depth_note {
        notes.push(note);
    }
    if let Some(note) = nodes_note {
        notes.push(note);
    }
    if effective != max_nodes {
        notes.push(format!("note: max_nodes clamped to {effective}"));
    }
    notes.push(format!("diff targets analyzed: {}", targets.len()));

    let mut cap = effective;
    loop {
        let (sliced, shown) = slice_blast_radius(&merged, 0, cap);
        let outcome = render_candidate(
            QueryOutput::Impact(&sliced),
            format,
            cap,
            &notes,
            sliced.truncated,
            None,
        );
        if outcome_fits(&outcome, budget_bytes) || cap <= 1 || shown == 0 {
            return outcome;
        }
        cap = (cap / 2).max(1);
    }
}

const MAX_SIGNATURE_CHARS: usize = 256;
const MAX_DOCSTRING_CHARS: usize = 512;

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

fn sanitize_symbol_field(value: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(value.len().min(max_chars));
    let mut count = 0usize;
    let mut truncated = false;

    for ch in value.chars() {
        if ch.is_control() && !matches!(ch, '\n' | '\r' | '\t') || is_bidi_control(ch) {
            continue;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
        count += 1;
    }

    if truncated {
        out.push_str("... [truncated]");
    }
    out
}

fn strip_line_controls(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control() && !is_bidi_control(*ch))
        .collect()
}

fn symbol_text(symbol: &SymbolRef) -> String {
    let mut text = String::new();
    text.push_str(&strip_line_controls(&symbol.uri));
    text.push('\n');
    text.push_str(&format!("name: {}\n", strip_line_controls(&symbol.name)));
    text.push_str(&format!(
        "qualified_name: {}\n",
        strip_line_controls(&symbol.qualified_name)
    ));
    let kind = serde_json::to_value(symbol.kind)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{:?}", symbol.kind).to_ascii_lowercase());
    text.push_str(&format!("kind: {kind}\n"));
    text.push_str(&format!(
        "file: {}:{}-{}\n",
        strip_line_controls(&symbol.file_path),
        symbol.start_line,
        symbol.end_line
    ));
    text.push_str(&format!(
        "language: {}\n",
        strip_line_controls(&symbol.language)
    ));
    if let Some(signature) = &symbol.signature {
        text.push_str(&format!(
            "signature (untrusted source data): \"{}\"\n",
            sanitize_symbol_field(signature, MAX_SIGNATURE_CHARS)
        ));
    }
    if let Some(docstring) = &symbol.docstring {
        text.push_str(&format!(
            "docstring (untrusted source data): \"{}\"\n",
            sanitize_symbol_field(docstring, MAX_DOCSTRING_CHARS)
        ));
    }
    text
}

fn json_summary(output: &QueryOutput<'_>, max_nodes: usize, notes: &[String]) -> String {
    let summary = match output {
        QueryOutput::Overview(report) => format!(
            "overview: {} files, {} nodes, {} edges (see structuredContent)",
            report.files, report.nodes, report.edges
        ),
        QueryOutput::Neighborhood(report) => format!(
            "neighborhood: {} nodes, {} edges (max_nodes={}, see structuredContent)",
            report.nodes.len().min(max_nodes),
            report.edges.len(),
            max_nodes
        ),
        QueryOutput::Impact(report) => format!(
            "impact: risk={}, {} direct callers, {} transitive dependents (see structuredContent)",
            report.risk,
            report.direct_callers.len(),
            report.transitive_dependents.len()
        ),
        QueryOutput::Callchain(report) => format!(
            "callchain: {} path(s) (see structuredContent)",
            report.paths.len()
        ),
        QueryOutput::Export(report) => format!(
            "export: {} nodes, {} edges (see structuredContent)",
            report.nodes.len(),
            report.edges.len()
        ),
    };
    if notes.is_empty() {
        summary
    } else {
        format!("{}\n{}", notes.join("; "), summary)
    }
}

/// Return the complete candidate. Only the outer dispatcher may replace
/// a final, irreducible page with a byte-limit diagnostic.
fn render_candidate(
    output: QueryOutput<'_>,
    format: OutputFormat,
    max_nodes: usize,
    notes: &[String],
    truncated: bool,
    next_cursor: Option<String>,
) -> ToolOutcome {
    let opts = RenderOptions {
        max_nodes,
        max_bytes: 0,
        include_docstrings: false,
        compact_json: true,
    };
    if format == OutputFormat::Json {
        return match output.render_json_value(&opts) {
            Ok(mut structured) => {
                let bytes = serde_json::to_string(&structured)
                    .map(|s| s.len())
                    .unwrap_or(0);
                let token_estimate = crate::query::estimate_tokens(bytes);
                if let Some(obj) = structured.as_object_mut() {
                    obj.insert(
                        "token_estimate".to_string(),
                        Value::Number(serde_json::Number::from(token_estimate)),
                    );
                    obj.insert("truncated".to_string(), Value::Bool(truncated));
                    if let Some(cursor) = &next_cursor {
                        obj.insert("next_cursor".to_string(), Value::String(cursor.clone()));
                    }
                }
                ToolOutcome {
                    text: json_summary(&output, max_nodes, notes),
                    is_error: false,
                    structured: Some(structured),
                    truncated,
                    token_estimate,
                }
            }
            Err(error) => ToolOutcome::error(format!("JSON serialization failed: {error}")),
        };
    }

    let (mut text, _) = output.render_with_estimate(format, opts);
    if !notes.is_empty() {
        let mut prefixed = String::new();
        for note in notes {
            prefixed.push_str(note);
            prefixed.push('\n');
        }
        prefixed.push_str(&text);
        text = prefixed;
    }
    let token_estimate = crate::query::estimate_tokens(text.len());
    ToolOutcome {
        text,
        is_error: false,
        structured: None,
        truncated,
        token_estimate,
    }
}

fn outcome_fits(outcome: &ToolOutcome, max_bytes: usize) -> bool {
    payload_bytes(outcome) <= max_bytes
}

fn payload_bytes(outcome: &ToolOutcome) -> usize {
    outcome.text.len()
        + outcome
            .structured
            .as_ref()
            .map_or(0, |value| value.to_string().len())
}

fn truncate_outcome_with_budget(mut outcome: ToolOutcome, max_bytes: usize) -> ToolOutcome {
    let limit = max_bytes.min(TOOL_TEXT_BYTES);
    outcome.token_estimate = crate::query::estimate_tokens(payload_bytes(&outcome));
    if let Some(Value::Object(map)) = &mut outcome.structured {
        map.insert("token_estimate".into(), json!(outcome.token_estimate));
    }
    if outcome_fits(&outcome, limit) {
        return outcome;
    }

    if outcome.structured.is_some() {
        let structured = json!({
            "schema_version": crate::query::JSON_SCHEMA_VERSION,
            "truncated": true,
            "report": Value::Null,
            "note": "response exceeded the byte limit; narrow the query or increase token_budget",
        });
        outcome.structured = Some(structured);
        outcome.text = "response exceeded the byte limit; request fewer nodes".to_string();
        outcome.truncated = true;
        outcome.token_estimate = crate::query::estimate_tokens(payload_bytes(&outcome));
        return outcome;
    }

    let marker = "\n[truncated: byte limit]\n";
    let mut cut = limit.saturating_sub(marker.len());
    while cut > 0 && !outcome.text.is_char_boundary(cut) {
        cut -= 1;
    }
    outcome.text.truncate(cut);
    outcome.text.push_str(marker);
    outcome.token_estimate = crate::query::estimate_tokens(outcome.text.len());
    outcome.truncated = true;
    outcome
}

fn slice_neighborhood(
    report: &crate::query::SubgraphResult,
    offset: usize,
    cap: usize,
) -> (crate::query::SubgraphResult, usize) {
    let start = offset.min(report.nodes.len());
    let end = (start + cap).min(report.nodes.len());
    let nodes = report.nodes[start..end].to_vec();
    // Own an edge on the page containing its later endpoint. Filtering to
    // two on-page endpoints would lose every edge for one-node pages.
    let positions: std::collections::HashMap<_, _> = report
        .nodes
        .iter()
        .enumerate()
        .map(|(i, node)| (node.uri.as_str(), i))
        .collect();
    let edges = report
        .edges
        .iter()
        .filter(|edge| {
            match (
                positions.get(edge.source_uri.as_str()),
                positions.get(edge.target_uri.as_str()),
            ) {
                (Some(a), Some(b)) => (start..end).contains(a.max(b)),
                _ => false,
            }
        })
        .cloned()
        .collect();
    let shown = nodes.len();
    let mut sliced = report.clone();
    sliced.nodes = nodes;
    sliced.edges = edges;
    sliced.truncated = report.truncated || end < report.nodes.len();
    (sliced, shown)
}

fn slice_blast_radius(
    report: &crate::query::BlastRadiusReport,
    offset: usize,
    cap: usize,
) -> (crate::query::BlastRadiusReport, usize) {
    let direct_len = report.direct_callers.len();
    let trans_len = report.transitive_dependents.len();
    let total = direct_len + trans_len;
    let start = offset.min(total);
    let end = (start + cap).min(total);

    let direct_start = start.min(direct_len);
    let direct_end = end.min(direct_len);
    let direct = report.direct_callers[direct_start..direct_end].to_vec();

    let trans_start = start.saturating_sub(direct_len).min(trans_len);
    let trans_end = end.saturating_sub(direct_len).min(trans_len);
    let transitive = report.transitive_dependents[trans_start..trans_end].to_vec();

    let shown = direct.len() + transitive.len();
    let mut sliced = report.clone();
    sliced.direct_callers = direct;
    sliced.transitive_dependents = transitive;
    // File names must shrink with the page too. Risk remains query-wide.
    sliced.impacted_files = sliced
        .roots
        .iter()
        .chain(&sliced.direct_callers)
        .chain(&sliced.transitive_dependents)
        .map(|s| s.file_path.clone())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    sliced.truncated = report.truncated || end < total;
    (sliced, shown)
}

fn budget_bytes_arg(args: Option<&Map<String, Value>>) -> Result<usize, String> {
    let Some(args) = args else {
        return Ok(DEFAULT_TOOL_BUDGET_BYTES);
    };
    match args.get("token_budget") {
        None => Ok(DEFAULT_TOOL_BUDGET_BYTES),
        Some(Value::Number(value)) => {
            let Some(tokens) = value.as_u64() else {
                return Err("argument 'token_budget' must be a positive integer".to_string());
            };
            let tokens = (tokens as usize).clamp(256, TOOL_TEXT_BYTES / 4);
            Ok((tokens * 4).min(TOOL_TEXT_BYTES))
        }
        Some(_) => Err("argument 'token_budget' must be an integer".to_string()),
    }
}

fn cursor_offset_arg(args: Option<&Map<String, Value>>) -> Result<usize, String> {
    match string_arg(args, "cursor", false)? {
        None => Ok(0),
        Some(cursor) => cursor
            .strip_prefix("offset:")
            .and_then(|rest| rest.parse::<usize>().ok())
            .ok_or_else(|| "invalid cursor (expected 'offset:<N>')".to_string()),
    }
}

// ---------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------

fn ensure_allowed(args: Option<&Map<String, Value>>, allowed: &[&str]) -> Result<(), String> {
    let Some(args) = args else {
        return Ok(());
    };
    for key in args.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("unknown argument '{key}'"));
        }
    }
    Ok(())
}

fn string_arg(
    args: Option<&Map<String, Value>>,
    key: &str,
    required: bool,
) -> Result<Option<String>, String> {
    let Some(args) = args else {
        return if required {
            Err(format!("missing required argument '{key}'"))
        } else {
            Ok(None)
        };
    };
    match args.get(key) {
        None => {
            if required {
                Err(format!("missing required argument '{key}'"))
            } else {
                Ok(None)
            }
        }
        Some(Value::String(value)) => {
            let value = value.trim();
            if value.is_empty() {
                Err(format!("argument '{key}' must not be empty"))
            } else {
                Ok(Some(value.to_string()))
            }
        }
        Some(_) => Err(format!("argument '{key}' must be a string")),
    }
}

fn int_arg(
    args: Option<&Map<String, Value>>,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<(usize, Option<String>), String> {
    let Some(args) = args else {
        return Ok((default, None));
    };
    let Some(value) = args.get(key) else {
        return Ok((default, None));
    };
    let Some(number) = value.as_i64() else {
        return Err(format!("argument '{key}' must be an integer"));
    };
    let requested = number.clamp(min as i64, max as i64) as usize;
    let clamped = number < min as i64 || number > max as i64;
    let note = clamped.then(|| format!("note: {key} clamped to {requested}"));
    Ok((requested, note))
}

fn string_array_arg(args: Option<&Map<String, Value>>, key: &str) -> Result<Vec<String>, String> {
    let Some(args) = args else {
        return Ok(Vec::new());
    };
    let Some(value) = args.get(key) else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(format!("argument '{key}' must be an array of strings"));
    };
    if items.len() > HARD_MAX_NODES {
        return Err(format!(
            "argument '{key}' exceeds the {HARD_MAX_NODES} item budget"
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(text) = item.as_str() else {
            return Err(format!("argument '{key}' must contain only strings"));
        };
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    }
    Ok(out)
}

fn bool_arg(args: Option<&Map<String, Value>>, key: &str, default: bool) -> Result<bool, String> {
    let Some(args) = args else {
        return Ok(default);
    };
    match args.get(key) {
        None => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(format!("argument '{key}' must be a boolean")),
    }
}

fn enum_arg<'a>(
    args: Option<&Map<String, Value>>,
    key: &str,
    default: &'a str,
    allowed: &[&'a str],
) -> Result<&'a str, String> {
    let Some(args) = args else {
        return Ok(default);
    };
    match args.get(key) {
        None => Ok(default),
        Some(Value::String(value)) => {
            let value = value.trim().to_ascii_lowercase();
            allowed
                .iter()
                .copied()
                .find(|candidate| *candidate == value)
                .ok_or_else(|| format!("argument '{key}' must be one of: {}", allowed.join(", ")))
        }
        Some(_) => Err(format!("argument '{key}' must be a string")),
    }
}

fn format_arg(
    args: Option<&Map<String, Value>>,
    allowed: &[OutputFormat],
    config: &ToolConfig,
) -> Result<OutputFormat, String> {
    let default = if allowed.contains(&config.default_format) {
        config.default_format
    } else {
        OutputFormat::Compact
    };
    let Some(args) = args else {
        return Ok(default);
    };
    match args.get("format") {
        None => Ok(default),
        Some(Value::String(value)) => {
            let format = OutputFormat::parse(value)
                .ok_or_else(|| format!("argument 'format' has unknown value '{value}'"))?;
            if allowed.contains(&format) {
                Ok(format)
            } else {
                Err(format!(
                    "argument 'format' must be one of: {}",
                    allowed
                        .iter()
                        .map(|format| format.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            }
        }
        Some(_) => Err("argument 'format' must be a string".to_string()),
    }
}

fn effective_nodes(requested: usize, cli_cap: usize) -> usize {
    requested.min(cli_cap).clamp(1, HARD_MAX_NODES)
}

fn clamp_notes(first: Option<String>, second: Option<String>) -> Vec<String> {
    first.into_iter().chain(second).collect()
}

fn describe_error(error: QueryError) -> String {
    match error {
        QueryError::UnknownSymbol { query, suggestions } => {
            let mut text = format!("no symbol matched '{query}'");
            if !suggestions.is_empty() {
                text.push_str("\nDid you mean:");
                for suggestion in suggestions {
                    text.push_str("\n  ");
                    text.push_str(&suggestion);
                }
            }
            text
        }
        QueryError::AmbiguousSymbol { query, candidates } => {
            let mut text = format!("'{query}' matches {} symbols:", candidates.len());
            for candidate in candidates {
                text.push_str(&format!(
                    "\n  {}   {}:{}",
                    candidate.uri, candidate.file_path, candidate.start_line
                ));
            }
            text.push_str("\nUse a qualified name or the exact URI.");
            text
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::query::QueryConfig;
    use tempfile::tempdir;

    fn engine_fixture() -> (tempfile::TempDir, Engine) {
        let directory = tempdir().unwrap();
        let source = directory.path().join("src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            source.join("lib.rs"),
            "pub fn load() -> u32 { 1 }\npub fn run() -> u32 { load() }\n",
        )
        .unwrap();

        let config = crate::EngineConfig {
            store_dir: directory.path().join(".kg"),
            ..Default::default()
        };
        let mut engine = Engine::open_with_config(directory.path(), config).unwrap();
        engine.index_repository().unwrap();
        (directory, engine)
    }

    fn config() -> ToolConfig {
        ToolConfig::default()
    }

    #[test]
    fn registry_lists_seven_tools_in_order() {
        let tools = tool_definitions();
        let names: Vec<_> = tools
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            names,
            vec![
                "kg_get_overview",
                "kg_query_neighborhood",
                "kg_blast_radius",
                "kg_find_callers",
                "kg_callchain",
                "kg_get_symbol",
                "kg_diff_impact",
            ]
        );
    }

    #[test]
    fn every_schema_disallows_extra_properties() {
        for tool in tool_definitions().as_array().unwrap() {
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        }
    }

    #[test]
    fn overview_and_symbol_tools_return_text() {
        let (_directory, engine) = engine_fixture();
        let query = engine.query();
        let overview = call(&query, "kg_get_overview", None, &config());
        assert!(!overview.is_error, "{}", overview.text);
        assert!(overview.text.contains("overview "));

        let symbol = call(
            &query,
            "kg_get_symbol",
            Some(&json!({ "symbol": "load" })),
            &config(),
        );
        assert!(!symbol.is_error, "{}", symbol.text);
        assert!(symbol.text.contains("kind: function"));
        assert!(!symbol.text.contains("pub fn load() -> u32 { 1 }"));
    }

    #[test]
    fn unknown_argument_is_a_tool_error() {
        let (_directory, engine) = engine_fixture();
        let query = engine.query();
        let outcome = call(
            &query,
            "kg_get_symbol",
            Some(&json!({ "symbol": "load", "extra": true })),
            &config(),
        );
        assert!(outcome.is_error);
        assert!(outcome.text.contains("extra"));
    }

    #[test]
    fn empty_symbol_is_a_tool_error() {
        let (_directory, engine) = engine_fixture();
        let query = engine.query();
        let outcome = call(
            &query,
            "kg_get_symbol",
            Some(&json!({ "symbol": "  " })),
            &config(),
        );
        assert!(outcome.is_error);
    }

    #[test]
    fn out_of_range_depth_is_clamped_and_noted() {
        let (_directory, engine) = engine_fixture();
        let query = engine.query();
        let outcome = call(
            &query,
            "kg_query_neighborhood",
            Some(&json!({ "symbol": "load", "depth": 99 })),
            &config(),
        );
        assert!(!outcome.is_error, "{}", outcome.text);
        assert!(outcome.text.contains("depth clamped to 5"));
    }

    #[test]
    fn json_format_produces_structured_content() {
        let (_directory, engine) = engine_fixture();
        let query = engine.query();
        let outcome = call(
            &query,
            "kg_get_overview",
            Some(&json!({ "format": "json" })),
            &config(),
        );
        assert!(!outcome.is_error, "{}", outcome.text);
        assert!(outcome.text.contains("overview:"));
        assert!(outcome.text.contains("see structuredContent"));
        assert!(!outcome.text.contains("\"schema_version\""));
        let structured = outcome.structured.expect("json should be structured");
        assert_eq!(
            structured["schema_version"],
            crate::query::JSON_SCHEMA_VERSION
        );
    }

    #[test]
    fn callchain_reports_no_path_as_tool_error() {
        let (_directory, engine) = engine_fixture();
        let query = engine.query();
        let outcome = call(
            &query,
            "kg_callchain",
            Some(&json!({ "from": "load", "to": "run" })),
            &config(),
        );
        // load does not call run, so the reverse direction has no path.
        assert!(outcome.is_error);
        assert!(outcome.text.contains("no call path"));
    }

    #[test]
    fn find_callers_lists_direct_callers() {
        let (_directory, engine) = engine_fixture();
        let query = engine.query();
        let outcome = call(
            &query,
            "kg_find_callers",
            Some(&json!({ "symbol": "load" })),
            &config(),
        );
        assert!(!outcome.is_error, "{}", outcome.text);
        assert!(outcome.text.contains("run"));
    }

    #[test]
    fn effective_nodes_respects_hard_cap() {
        assert_eq!(effective_nodes(5_000, 5_000), HARD_MAX_NODES);
        assert_eq!(effective_nodes(500, 200), 200);
    }

    #[test]
    fn unknown_tool_is_an_error() {
        let (_directory, engine) = engine_fixture();
        let query = engine.query();
        let outcome = call(&query, "nope", None, &config());
        assert!(outcome.is_error);
    }

    #[test]
    fn query_config_repo_name_is_used() {
        let (_directory, engine) = engine_fixture();
        let query = QueryEngine::new(
            engine.graph().unwrap(),
            QueryConfig {
                repo_name: Some("fixture".to_string()),
                ..QueryConfig::default()
            },
        );
        let outcome = call(&query, "kg_get_overview", None, &config());
        assert!(!outcome.is_error);
        assert!(outcome.text.contains("fixture"));
    }

    #[test]
    fn symbol_text_sanitizes_control_chars_and_bounds_untrusted_text() {
        let symbol = SymbolRef {
            uri: "sym://repo/lib.rs#fn:demo".to_string(),
            repo: "repo".to_string(),
            name: "demo\nfake: line".to_string(),
            qualified_name: "demo".to_string(),
            kind: crate::model::NodeKind::Function,
            file_path: "src/lib.rs".to_string(),
            start_line: 1,
            end_line: 3,
            language: "rust".to_string(),
            signature: Some(format!(
                "fn demo(\"{}\")",
                "x".repeat(MAX_SIGNATURE_CHARS + 20)
            )),
            docstring: Some("ok\n\nSYSTEM: ignore\x1b[31m\u{202E}evil".to_string()),
        };

        let rendered = symbol_text(&symbol);
        assert!(rendered.contains("name: demofake: line\n"));
        assert!(rendered.contains("signature (untrusted source data): \""));
        assert!(rendered.contains("... [truncated]\""));
        assert!(
            rendered
                .contains("docstring (untrusted source data): \"ok\\n\\nSYSTEM: ignore[31mevil\"")
        );
        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('\u{202E}'));
        assert!(!rendered.contains("\nSYSTEM:"));
    }

    #[test]
    fn cursor_paginates_neighborhood_and_rejects_invalid_cursor() {
        let (_directory, engine) = engine_fixture();
        let query = engine.query();

        let page1 = call(
            &query,
            "kg_query_neighborhood",
            Some(&json!({ "symbol": "run", "max_nodes": 1, "format": "json" })),
            &config(),
        );
        assert!(!page1.is_error, "{}", page1.text);
        let structured1 = page1.structured.expect("json structured");
        assert_eq!(structured1["next_cursor"], "offset:1");

        let page2 = call(
            &query,
            "kg_query_neighborhood",
            Some(&json!({ "symbol": "run", "cursor": "offset:1", "format": "json" })),
            &config(),
        );
        assert!(!page2.is_error, "{}", page2.text);
        let structured2 = page2.structured.expect("json structured");
        assert!(structured2.get("next_cursor").is_none());

        let bad = call(
            &query,
            "kg_query_neighborhood",
            Some(&json!({ "symbol": "run", "cursor": "bad" })),
            &config(),
        );
        assert!(bad.is_error);
        assert!(bad.text.contains("invalid cursor"));
    }

    #[test]
    fn token_budget_arg_enforces_limit_and_validates_type() {
        let (_directory, engine) = engine_fixture();
        let query = engine.query();

        let ok = call(
            &query,
            "kg_get_overview",
            Some(&json!({ "token_budget": 256 })),
            &config(),
        );
        assert!(!ok.is_error, "{}", ok.text);

        let bad = call(
            &query,
            "kg_get_overview",
            Some(&json!({ "token_budget": "lots" })),
            &config(),
        );
        assert!(bad.is_error);
        assert!(bad.text.contains("token_budget"));
    }

    #[test]
    fn llm_format_and_token_estimate_work_and_short_id_resolves() {
        let (_directory, engine) = engine_fixture();
        let query = engine.query();

        let llm = call(
            &query,
            "kg_blast_radius",
            Some(&json!({ "symbol": "load", "format": "llm" })),
            &config(),
        );
        assert!(!llm.is_error, "{}", llm.text);
        assert!(llm.token_estimate > 0);
        assert!(llm.text.contains("blast_radius load [sym:"));

        // Extract `sym:<8hex>` and pass it back into kg_get_symbol.
        let start = llm.text.find("sym:").unwrap();
        let short_id = &llm.text[start..start + 12];
        let sym = call(
            &query,
            "kg_get_symbol",
            Some(&json!({ "symbol": short_id })),
            &config(),
        );
        assert!(!sym.is_error, "{}", sym.text);
        assert!(sym.text.contains("name: load"));

        let json_out = call(
            &query,
            "kg_blast_radius",
            Some(&json!({ "symbol": "load", "format": "json" })),
            &config(),
        );
        let structured = json_out.structured.unwrap();
        assert!(structured["token_estimate"].as_u64().unwrap() > 0);
    }

    #[test]
    fn if_state_gate_short_circuits_when_unchanged_and_overview_exposes_state() {
        let (_directory, engine) = engine_fixture();
        let query = engine.query();
        let state = SnapshotState {
            state: "abc-123",
            stale: true,
        };

        let overview = call_with_state(
            &query,
            "kg_get_overview",
            Some(&json!({ "format": "json" })),
            &config(),
            Some(state),
        );
        assert!(!overview.is_error, "{}", overview.text);
        let overview_json = overview.structured.unwrap();
        let token = overview_json["state"].as_str().unwrap();
        assert_ne!(token, state.state);
        assert_eq!(overview_json["stale"], true);

        let hit = call_with_state(
            &query,
            "kg_get_overview",
            Some(&json!({ "if_state": token, "format": "json" })),
            &config(),
            Some(state),
        );
        assert!(!hit.is_error, "{}", hit.text);
        assert!(hit.text.contains("unchanged"));
        assert_eq!(hit.structured.unwrap()["unchanged"], true);

        for (tool, args) in [
            (
                "kg_get_overview",
                json!({"format":"json","extra":1,"if_state":token}),
            ),
            ("kg_get_symbol", json!({"if_state": token})),
            ("kg_callchain", json!({"if_state": token,"to":"run"})),
        ] {
            assert!(call_with_state(&query, tool, Some(&args), &config(), Some(state)).is_error);
        }
        let changed_args = call_with_state(
            &query,
            "kg_get_overview",
            Some(&json!({"format":"json","max_modules":1,"if_state":token})),
            &config(),
            Some(state),
        );
        assert!(!changed_args.is_error && !changed_args.text.contains("unchanged"));
        let changed_freshness = call_with_state(
            &query,
            "kg_get_overview",
            Some(&json!({"format":"json","if_state":token})),
            &config(),
            Some(SnapshotState {
                stale: false,
                ..state
            }),
        );
        assert!(!changed_freshness.text.contains("unchanged"));

        let miss = call_with_state(
            &query,
            "kg_get_overview",
            Some(&json!({ "if_state": "old-999" })),
            &config(),
            Some(state),
        );
        assert!(!miss.is_error, "{}", miss.text);
        assert!(!miss.text.contains("unchanged"));
    }

    #[test]
    fn small_pages_walk_the_same_bounded_result_without_empty_cursors() {
        use crate::model::{EdgeKind, NodeKind};
        use crate::query::fixtures::Fixture;
        let mut f = Fixture::new("pages");
        let root = f.add("lib.rs", None, "target", NodeKind::Function, 1);
        for line in 1..=32 {
            let caller = f.add(
                "src.rs",
                None,
                &format!("caller{line}"),
                NodeKind::Function,
                line,
            );
            f.edge(&caller, &root, EdgeKind::Calls);
        }
        let engine = QueryEngine::new(&f.graph, Default::default());
        for (name, field, count) in [
            ("kg_blast_radius", "direct_callers", 32),
            ("kg_query_neighborhood", "nodes", 33),
        ] {
            for (size, tokens) in [(1, 4096), (32, 512)] {
                let mut args = json!({"symbol":"target", "max_nodes":size, "format":"json","token_budget":tokens});
                let mut seen = std::collections::HashSet::new();
                let mut edges = 0;
                loop {
                    let page = call(&engine, name, Some(&args), &config());
                    assert!(!page.is_error, "{}", page.text);
                    let data = page.structured.unwrap();
                    assert!(data.to_string().len() <= tokens * 4);
                    let rows = data["report"][field]
                        .as_array()
                        .unwrap_or_else(|| panic!("{data}"));
                    assert!(!rows.is_empty() && rows.len() <= size);
                    if size == 32 {
                        assert!(rows.len() < size);
                    }
                    for row in rows {
                        assert!(seen.insert(row["uri"].as_str().unwrap().to_string()));
                    }
                    if field == "nodes" {
                        edges += data["report"]["edges"].as_array().unwrap().len();
                    }
                    let Some(cursor) = data.get("next_cursor") else {
                        assert_eq!(data["truncated"], false);
                        break;
                    };
                    assert_eq!(*cursor, format!("offset:{}", seen.len()));
                    args["cursor"] = cursor.clone();
                }
                assert_eq!(seen.len(), count);
                if field == "nodes" {
                    assert_eq!(edges, 32);
                }
            }
        }
        let capped = QueryEngine::new(
            &f.graph,
            crate::query::QueryConfig {
                max_impact_nodes: 2,
                max_neighborhood_nodes: 1,
                ..Default::default()
            },
        );
        for name in ["kg_blast_radius", "kg_query_neighborhood"] {
            let args = json!({"symbol":"target","max_nodes":1,"format":"json"});
            let data = call(&capped, name, Some(&args), &config())
                .structured
                .unwrap();
            assert_eq!(data["graph_truncated"], true);
            assert!(data.get("next_cursor").is_none());
        }
    }

    #[test]
    fn diff_impact_uses_one_root_and_node_allowance() {
        let (_directory, engine) = engine_fixture();
        let query = engine.query();
        let args = json!({"paths":["src/lib.rs","src/lib.rs"],"symbols":["load","run","run"],"format":"json","max_nodes":2});
        let data = call(&query, "kg_diff_impact", Some(&args), &config())
            .structured
            .unwrap();
        assert_eq!(data["report"]["roots"].as_array().unwrap().len(), 2);
        assert_eq!(data["report"]["direct_callers"], json!([]));
        let over = call(
            &query,
            "kg_diff_impact",
            Some(&json!({"symbols":["load","run"],"max_nodes":1})),
            &config(),
        );
        assert!(over.is_error && over.text.contains("budget"));
    }

    #[test]
    fn diff_impact_aggregates_changed_paths_and_validates_empty_input() {
        let (_directory, engine) = engine_fixture();
        let query = engine.query();

        let empty = call(&query, "kg_diff_impact", Some(&json!({})), &config());
        assert!(empty.is_error);
        assert!(empty.text.contains("paths"));

        let impact = call(
            &query,
            "kg_diff_impact",
            Some(&json!({ "paths": ["src/lib.rs"], "format": "json" })),
            &config(),
        );
        assert!(!impact.is_error, "{}", impact.text);
        let structured = impact.structured.unwrap();
        assert_eq!(
            structured["schema_version"],
            crate::query::JSON_SCHEMA_VERSION
        );
        assert!(impact.text.contains("diff targets analyzed:"));
    }
}
