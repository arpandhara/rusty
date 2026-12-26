use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use kg::{
    BlastRadiusOptions, CallchainOptions, EdgeKind, Engine, EngineConfig, ExportOptions, HookEvent,
    HookRequest, InitOutcome, McpConfig, NeighborhoodOptions, OutputFormat, OverviewOptions,
    QueryError, QueryOutput, RenderOptions, StatusOutcome, TraversalDirection, VcsKind,
    init_kg_repository_with_store, status_kg_repository_with_store,
};
use std::path::{Path, PathBuf};
use tracing_subscriber::EnvFilter;

fn engine_config(store_dir: Option<&Path>) -> EngineConfig {
    let mut config = EngineConfig::default();
    if let Some(store_dir) = store_dir {
        config.store_dir = store_dir.to_path_buf();
    }
    config
}

#[derive(Parser)]
#[command(
    name = "kg",
    author,
    version,
    about = "High-performance multi-language code knowledge graph engine",
    long_about = "Deterministic, embedded, incremental code intelligence engine for multi-language repositories."
)]
struct Cli {
    /// Enable debug logging on stderr (same as RUST_LOG=debug)
    #[arg(long, global = true)]
    verbose: bool,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize a new knowledge graph repository store (.kg)
    Init {
        /// Target repository path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
        /// Store directory, relative to the repository unless absolute
        #[arg(long, default_value = ".kg")]
        store_dir: PathBuf,
    },
    /// Display status and statistics of the knowledge graph
    Status {
        /// Target repository path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
        /// Store directory, relative to the repository unless absolute
        #[arg(long, default_value = ".kg")]
        store_dir: PathBuf,
        /// Print node, edge, and file counts by kind
        #[arg(long)]
        stats: bool,
    },
    /// Build the graph from every supported source file
    Index {
        /// Target repository path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
        /// Store directory, relative to the repository unless absolute
        #[arg(long, default_value = ".kg")]
        store_dir: PathBuf,
        /// Ignore `.gitignore`, `.ignore`, and `.kgignore` rules
        #[arg(long)]
        no_ignore: bool,
        /// Rebuild unconditionally (reserved for parity; a full index always rebuilds)
        #[arg(long)]
        force: bool,
    },
    /// Incrementally update one or more files
    Update {
        /// Target repository path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
        /// Store directory, relative to the repository unless absolute
        #[arg(long, default_value = ".kg")]
        store_dir: PathBuf,
        /// Bypass the content-hash gate
        #[arg(long)]
        force: bool,
        /// Files to update, relative to the repository or absolute
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Remove one or more files from the graph
    Remove {
        /// Target repository path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
        /// Store directory, relative to the repository unless absolute
        #[arg(long, default_value = ".kg")]
        store_dir: PathBuf,
        /// Files to remove, relative to the repository or absolute
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Apply an incremental VCS hook update to the graph store
    Hook {
        /// Target repository path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
        /// Store directory, relative to the repository unless absolute
        #[arg(long, default_value = ".kg")]
        store_dir: PathBuf,
        /// Version control system: git or rusty
        #[arg(long, default_value = "git")]
        vcs: String,
        /// Hook event: pre-commit, post-commit, post-merge, post-checkout, manual
        #[arg(long, default_value = "post-commit")]
        event: String,
        /// Only consider staged changes (Git pre-commit)
        #[arg(long)]
        staged_only: bool,
        /// Read newline-separated changed paths from standard input
        #[arg(long)]
        stdin: bool,
        /// Commit hash to record as the last indexed commit
        #[arg(long)]
        commit: Option<String>,
        /// Explicit changed file (repeatable)
        #[arg(long = "file")]
        files: Vec<String>,
    },
    /// Query the knowledge graph (neighborhood, impact, overview, callchain)
    Query {
        #[command(subcommand)]
        command: QueryCommands,
    },
    /// Export the whole graph as JSON, DOT, Mermaid, Markdown, or compact text
    Export {
        /// Target repository path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
        /// Store directory, relative to the repository unless absolute
        #[arg(long, default_value = ".kg")]
        store_dir: PathBuf,
        /// Output format (default: json)
        #[arg(long, value_enum)]
        format: Option<FormatArg>,
        /// Comma-separated edge kinds to include (for example calls,imports)
        #[arg(long, value_delimiter = ',')]
        edges: Vec<String>,
        /// Maximum nodes to emit (default: no limit)
        #[arg(long)]
        max_nodes: Option<usize>,
        /// Maximum edges to emit (default: no limit)
        #[arg(long)]
        max_edges: Option<usize>,
    },
    /// Run a read-only Model Context Protocol server on stdio
    Mcp {
        /// Target repository path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
        /// Store directory, relative to the repository unless absolute
        #[arg(long, default_value = ".kg")]
        store_dir: PathBuf,
        /// Lower the per-response node cap (hard cap 1000)
        #[arg(long, default_value_t = 200)]
        max_nodes: usize,
        /// Default tool output format
        #[arg(long, value_enum, default_value_t = McpFormatArg::Llm)]
        format: McpFormatArg,
        /// Tracing filter; logs go to stderr
        #[arg(long, default_value = "info")]
        log_level: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum McpFormatArg {
    Llm,
    Compact,
    Json,
}

impl From<McpFormatArg> for OutputFormat {
    fn from(value: McpFormatArg) -> Self {
        match value {
            McpFormatArg::Llm => OutputFormat::LlmCompact,
            McpFormatArg::Compact => OutputFormat::Compact,
            McpFormatArg::Json => OutputFormat::Json,
        }
    }
}

/// Query subcommands exposed by `kg query`.
#[derive(Subcommand)]
enum QueryCommands {
    /// Show everything within k hops of a symbol
    Neighborhood {
        /// Symbol URI, qualified name, or unique name
        symbol: String,
        /// Target repository path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
        /// Store directory, relative to the repository unless absolute
        #[arg(long, default_value = ".kg")]
        store_dir: PathBuf,
        /// Maximum number of hops (hard cap 5)
        #[arg(long, default_value_t = 2)]
        depth: usize,
        /// Traversal direction
        #[arg(long, value_enum, default_value_t = DirectionArg::Both)]
        direction: DirectionArg,
        /// Comma-separated edge kinds (for example calls,imports,contains)
        #[arg(long, value_delimiter = ',')]
        edges: Vec<String>,
        /// Maximum nodes to include
        #[arg(long, default_value_t = 200)]
        max_nodes: usize,
        /// Output format (default: compact)
        #[arg(long, value_enum)]
        format: Option<FormatArg>,
        /// Use this exact URI instead of resolving the positional symbol
        #[arg(long)]
        pick: Option<String>,
        /// Expand every match of the symbol and union the results
        #[arg(long)]
        all: bool,
    },
    /// Reverse dependency report with an explainable risk level
    Impact {
        /// Symbol URI, qualified name, or unique name
        symbol: String,
        /// Target repository path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
        /// Store directory, relative to the repository unless absolute
        #[arg(long, default_value = ".kg")]
        store_dir: PathBuf,
        /// Maximum reverse hops (hard cap 32)
        #[arg(long, default_value_t = 8)]
        depth: usize,
        /// Maximum dependents to include
        #[arg(long, default_value_t = 500)]
        max_nodes: usize,
        /// Include Contains / MemberOf edges in reverse traversal
        #[arg(long)]
        include_structural: bool,
        /// Output format (default: compact)
        #[arg(long, value_enum)]
        format: Option<FormatArg>,
        /// Use this exact URI instead of resolving the positional symbol
        #[arg(long)]
        pick: Option<String>,
        /// Expand every match of the symbol and union the results
        #[arg(long)]
        all: bool,
    },
    /// Summarize languages, modules, core types, and entrypoints
    Overview {
        /// Target repository path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
        /// Store directory, relative to the repository unless absolute
        #[arg(long, default_value = ".kg")]
        store_dir: PathBuf,
        /// Maximum modules to list (hard cap 200)
        #[arg(long, default_value_t = 20)]
        max_modules: usize,
        /// Output format (default: markdown)
        #[arg(long, value_enum)]
        format: Option<FormatArg>,
    },
    /// Find the shortest call path between two symbols
    Callchain {
        /// Starting symbol
        #[arg(long)]
        from: String,
        /// Target symbol
        #[arg(long)]
        to: String,
        /// Target repository path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
        /// Store directory, relative to the repository unless absolute
        #[arg(long, default_value = ".kg")]
        store_dir: PathBuf,
        /// Maximum hops (hard cap 32)
        #[arg(long, default_value_t = 8)]
        max_depth: usize,
        /// Maximum shortest paths to return (hard cap 5)
        #[arg(long, default_value_t = 1)]
        max_paths: usize,
        /// Output format (default: compact)
        #[arg(long, value_enum)]
        format: Option<FormatArg>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum FormatArg {
    Compact,
    Llm,
    Json,
    Mermaid,
    Dot,
    Markdown,
}

impl From<FormatArg> for OutputFormat {
    fn from(value: FormatArg) -> Self {
        match value {
            FormatArg::Compact => OutputFormat::Compact,
            FormatArg::Llm => OutputFormat::LlmCompact,
            FormatArg::Json => OutputFormat::Json,
            FormatArg::Mermaid => OutputFormat::Mermaid,
            FormatArg::Dot => OutputFormat::Dot,
            FormatArg::Markdown => OutputFormat::Markdown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum DirectionArg {
    Both,
    Callers,
    Callees,
}

impl From<DirectionArg> for TraversalDirection {
    fn from(value: DirectionArg) -> Self {
        match value {
            DirectionArg::Both => TraversalDirection::Both,
            DirectionArg::Callers => TraversalDirection::Incoming,
            DirectionArg::Callees => TraversalDirection::Outgoing,
        }
    }
}

/// Initialize tracing on stderr so `kg mcp` keeps stdout for protocol frames.
///
/// An explicit level (`--verbose` or `mcp --log-level`) also enables span
/// enter/close events, so the `engine.*`, `query.*`, and `mcp.tool_call` spans
/// are visible rather than merely recorded. Without an explicit level the
/// subscriber keeps its default event-only output and does not add span noise
/// to ordinary commands.
fn init_tracing(level: Option<&str>) {
    let filter = match level {
        Some(level) => EnvFilter::try_new(level).unwrap_or_else(|_| EnvFilter::new("info")),
        None => EnvFilter::from_default_env().add_directive(tracing::Level::INFO.into()),
    };
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr);

    if level.is_some() {
        builder
            .with_span_events(
                tracing_subscriber::fmt::format::FmtSpan::ENTER
                    | tracing_subscriber::fmt::format::FmtSpan::CLOSE,
            )
            .init();
    } else {
        builder.init();
    }
}

fn main() -> anyhow::Result<()> {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            // Clap prints help/version to stdout and exits 0; genuine parse
            // failures are user errors, mapped to exit code 1 by the query
            // contract.
            let code = if error.use_stderr() { 1 } else { 0 };
            let _ = error.print();
            std::process::exit(code);
        }
    };

    let log_level = match &cli.command {
        Commands::Mcp { log_level, .. } => Some(log_level.clone()),
        _ if cli.verbose => Some("debug".to_string()),
        _ => None,
    };
    init_tracing(log_level.as_deref());

    match cli.command {
        Commands::Init { path, store_dir } => {
            match init_kg_repository_with_store(&path, Some(&store_dir))? {
                InitOutcome::Created { kg_dir, .. } => {
                    println!(
                        "Initialized empty knowledge graph repository at: {}",
                        kg_dir.display()
                    );
                }
                InitOutcome::AlreadyInitialized { kg_dir, .. } => {
                    println!(
                        "Knowledge graph already initialized at: {}",
                        kg_dir.display()
                    );
                }
            }
        }
        Commands::Status {
            path,
            store_dir,
            stats,
        } => match status_kg_repository_with_store(&path, Some(&store_dir))? {
            StatusOutcome::NotInitialized { repo_dir } => {
                println!(
                    "No knowledge graph found at: {}. Run 'kg init' first.",
                    repo_dir.display()
                );
            }
            StatusOutcome::Active { kg_dir, manifest } => {
                println!(
                    "Knowledge graph directory active at: {} (schema version: {})",
                    kg_dir.display(),
                    manifest.schema_version
                );
                if stats {
                    let engine = Engine::open_readonly(&path, engine_config(Some(&store_dir)))?;
                    print_stats(&engine)?;
                }
            }
        },
        Commands::Index {
            path,
            store_dir,
            no_ignore,
            force: _,
        } => {
            init_kg_repository_with_store(&path, Some(&store_dir))?;
            let mut config = engine_config(Some(&store_dir));
            config.use_ignore = !no_ignore;
            let mut engine = Engine::open_with_config(&path, config)?;
            let report = engine.index_repository()?;
            println!(
                "Indexed {} file(s), removed {}: {} nodes, {} edges, {} calls linked, {} calls unresolved, {} imports linked, {} imports unresolved, {} return types",
                report.files_indexed,
                report.files_removed,
                report.nodes_written,
                report.edges_written,
                report.resolved_calls,
                report.unresolved_calls,
                report.imports_linked,
                report.unresolved_imports,
                report.returns_linked
            );
        }
        Commands::Update {
            path,
            store_dir,
            force,
            files,
        } => {
            init_kg_repository_with_store(&path, Some(&store_dir))?;
            let mut engine = Engine::open_with_config(&path, engine_config(Some(&store_dir)))?;
            for file in files {
                let report = if force {
                    engine.update_file_forced(&file)?
                } else {
                    engine.update_file(&file)?
                };
                println!(
                    "{}: {} ({} nodes written, {} nodes removed, {} edges linked, {} imports linked)",
                    file.display(),
                    report.status.as_str(),
                    report.nodes_written,
                    report.nodes_removed,
                    report.edges_linked,
                    report.imports_linked
                );
            }
        }
        Commands::Remove {
            path,
            store_dir,
            files,
        } => {
            init_kg_repository_with_store(&path, Some(&store_dir))?;
            let mut engine = Engine::open_with_config(&path, engine_config(Some(&store_dir)))?;
            for file in files {
                let report = engine.remove_file(&file)?;
                println!(
                    "{}: {} ({} nodes removed)",
                    file.display(),
                    report.status.as_str(),
                    report.nodes_removed
                );
            }
        }
        Commands::Hook {
            path,
            store_dir,
            vcs,
            event,
            staged_only,
            stdin,
            commit,
            files,
        } => {
            let vcs: VcsKind = vcs.parse().context("invalid --vcs value")?;
            let event: HookEvent = event.parse().context("invalid --event value")?;
            if vcs == VcsKind::Rusty && commit.is_some() {
                anyhow::bail!("use `rusty graph hook --commit <hash>` to index a Rusty commit");
            }
            init_kg_repository_with_store(&path, Some(&store_dir))?;
            let mut engine = Engine::open_with_config(&path, engine_config(Some(&store_dir)))?;

            let mut request = HookRequest::new(vcs, event);
            request.staged_only = staged_only;
            request.read_stdin = stdin;
            request.commit = commit;
            request.files = files;

            let report = engine.run_hook(&request)?;
            for failure in &report.failures {
                tracing::warn!("failed to update {}: {}", failure.path, failure.message);
            }

            println!(
                "Hook {} ({}) applied {} file(s): {} updated, {} unchanged, {} removed, {} missing, {} skipped, {} failed",
                report.event,
                report.vcs,
                report.files_seen,
                report.updated,
                report.unchanged,
                report.removed,
                report.missing,
                report.skipped,
                report.failures.len()
            );
            if let Some(commit) = &report.commit {
                println!("Last indexed commit: {commit}");
            }
            if !report.failures.is_empty() {
                anyhow::bail!("{} hook file(s) failed to update", report.failures.len());
            }
        }
        Commands::Query { command } => {
            let code = run_query_command(command)?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Export {
            path,
            store_dir,
            format,
            edges,
            max_nodes,
            max_edges,
        } => {
            let code = run_export_command(&path, &store_dir, format, &edges, max_nodes, max_edges)?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Mcp {
            path,
            store_dir,
            max_nodes,
            format,
            ..
        } => {
            let config = McpConfig {
                repo_path: path,
                store_dir,
                max_nodes,
                default_format: format.into(),
            };
            match kg::mcp::run_stdio(config) {
                Ok(()) => {}
                Err(error) => {
                    eprintln!("error: {error}");
                    std::process::exit(error.exit_code());
                }
            }
        }
    }

    Ok(())
}

fn run_export_command(
    path: &Path,
    store_dir: &Path,
    format: Option<FormatArg>,
    edges: &[String],
    max_nodes: Option<usize>,
    max_edges: Option<usize>,
) -> Result<i32> {
    let edge_kinds = match parse_edge_kinds(edges) {
        Ok(kinds) => kinds,
        Err(message) => {
            eprintln!("error: {message}");
            return Ok(1);
        }
    };
    let engine = match open_query_engine(path, store_dir) {
        Ok(engine) => engine,
        Err(code) => return Ok(code),
    };

    let options = ExportOptions {
        edge_kinds,
        max_nodes: max_nodes.unwrap_or(usize::MAX),
        max_edges: max_edges.unwrap_or(usize::MAX),
    };

    use std::io::Write;
    let mut stdout = std::io::BufWriter::new(std::io::stdout().lock());
    engine.export_to_writer(
        &options,
        format.map(Into::into).unwrap_or(OutputFormat::Json),
        &RenderOptions {
            // An export is explicitly unbounded; do not cut it at the
            // interactive 64 KiB render budget.
            max_bytes: usize::MAX,
            ..Default::default()
        },
        &mut stdout,
    )?;
    stdout.flush()?;
    Ok(0)
}

fn run_query_command(command: QueryCommands) -> Result<i32> {
    match command {
        QueryCommands::Neighborhood {
            symbol,
            path,
            store_dir,
            depth,
            direction,
            edges,
            max_nodes,
            format,
            pick,
            all,
        } => {
            if pick.is_some() && all {
                eprintln!("error: --pick and --all are mutually exclusive");
                return Ok(1);
            }
            let edge_kinds = match parse_edge_kinds(&edges) {
                Ok(kinds) => kinds,
                Err(message) => {
                    eprintln!("error: {message}");
                    return Ok(1);
                }
            };
            let engine = match open_query_engine(&path, &store_dir) {
                Ok(engine) => engine,
                Err(code) => return Ok(code),
            };
            let query = engine.query();
            let target = pick.as_deref().unwrap_or(&symbol);
            let opts = NeighborhoodOptions {
                max_depth: depth,
                direction: direction.into(),
                edge_kinds,
                max_nodes,
            };
            let result = if all {
                query.neighborhood_all(target, opts)
            } else {
                query.neighborhood(target, opts)
            };
            match result {
                Ok(report) => {
                    print_query_output(
                        QueryOutput::Neighborhood(&report),
                        format.map(Into::into).unwrap_or(OutputFormat::Compact),
                        RenderOptions {
                            max_nodes,
                            ..Default::default()
                        },
                    );
                    Ok(0)
                }
                Err(error) => Ok(report_query_error(error)),
            }
        }
        QueryCommands::Impact {
            symbol,
            path,
            store_dir,
            depth,
            max_nodes,
            include_structural,
            format,
            pick,
            all,
        } => {
            if pick.is_some() && all {
                eprintln!("error: --pick and --all are mutually exclusive");
                return Ok(1);
            }
            let engine = match open_query_engine(&path, &store_dir) {
                Ok(engine) => engine,
                Err(code) => return Ok(code),
            };
            let query = engine.query();
            let target = pick.as_deref().unwrap_or(&symbol);
            let opts = BlastRadiusOptions {
                max_depth: depth,
                max_nodes,
                include_structural,
            };
            let result = if all {
                query.blast_radius_all(target, opts)
            } else {
                query.blast_radius(target, opts)
            };
            match result {
                Ok(report) => {
                    print_query_output(
                        QueryOutput::Impact(&report),
                        format.map(Into::into).unwrap_or(OutputFormat::Compact),
                        RenderOptions {
                            max_nodes,
                            ..Default::default()
                        },
                    );
                    Ok(0)
                }
                Err(error) => Ok(report_query_error(error)),
            }
        }
        QueryCommands::Overview {
            path,
            store_dir,
            max_modules,
            format,
        } => {
            let engine = match open_query_engine(&path, &store_dir) {
                Ok(engine) => engine,
                Err(code) => return Ok(code),
            };
            match engine.query().overview(OverviewOptions { max_modules }) {
                Ok(report) => {
                    print_query_output(
                        QueryOutput::Overview(&report),
                        format.map(Into::into).unwrap_or(OutputFormat::Markdown),
                        RenderOptions {
                            max_nodes: max_modules,
                            ..Default::default()
                        },
                    );
                    Ok(0)
                }
                Err(error) => Ok(report_query_error(error)),
            }
        }
        QueryCommands::Callchain {
            from,
            to,
            path,
            store_dir,
            max_depth,
            max_paths,
            format,
        } => {
            let engine = match open_query_engine(&path, &store_dir) {
                Ok(engine) => engine,
                Err(code) => return Ok(code),
            };
            let opts = CallchainOptions {
                max_depth,
                max_paths,
            };
            match engine.query().callchain(&from, &to, opts) {
                Ok(report) => {
                    print_query_output(
                        QueryOutput::Callchain(&report),
                        format.map(Into::into).unwrap_or(OutputFormat::Compact),
                        RenderOptions::default(),
                    );
                    Ok(0)
                }
                Err(error) => Ok(report_query_error(error)),
            }
        }
    }
}

/// Open an existing store for a read-only query. Returns an exit code when the
/// store is missing or unreadable instead of creating a new empty database.
fn open_query_engine(path: &Path, store_dir: &Path) -> std::result::Result<Engine, i32> {
    match status_kg_repository_with_store(path, Some(store_dir)) {
        Ok(StatusOutcome::NotInitialized { repo_dir }) => {
            eprintln!(
                "No knowledge graph found at: {}. Run 'kg index' first.",
                repo_dir.display()
            );
            Err(1)
        }
        Ok(StatusOutcome::Active { .. }) => {
            Engine::open_readonly(path, engine_config(Some(store_dir))).map_err(|error| {
                eprintln!("error: {error}");
                2
            })
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            Err(2)
        }
    }
}

fn parse_edge_kinds(values: &[String]) -> std::result::Result<Option<Vec<EdgeKind>>, String> {
    if values.is_empty() {
        return Ok(None);
    }
    let mut kinds = Vec::with_capacity(values.len());
    for value in values {
        let normalized = value.trim().replace('-', "_").to_ascii_uppercase();
        let kind = EdgeKind::from_wire_str(&normalized)
            .ok_or_else(|| format!("unknown edge kind '{value}'"))?;
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    Ok(Some(kinds))
}

fn print_query_output(output: QueryOutput<'_>, format: OutputFormat, opts: RenderOptions) {
    let text = output.render(format, opts);
    print!("{text}");
    if !text.ends_with('\n') {
        println!();
    }
}

fn report_query_error(error: QueryError) -> i32 {
    match &error {
        QueryError::AmbiguousSymbol { query, candidates } => {
            eprintln!("`{query}` matches {} symbols:", candidates.len());
            for candidate in candidates {
                eprintln!(
                    "  {}   {}:{}",
                    candidate.uri, candidate.file_path, candidate.start_line
                );
            }
            eprintln!("Use --pick <uri> or a qualified name.");
        }
        QueryError::UnknownSymbol { query, suggestions } => {
            eprintln!("error: no symbol matched '{query}'");
            if !suggestions.is_empty() {
                eprintln!("Did you mean:");
                for suggestion in suggestions {
                    eprintln!("  {suggestion}");
                }
            }
        }
        other => eprintln!("error: {other}"),
    }
    1
}

fn print_stats(engine: &Engine) -> Result<()> {
    let stats = engine.stats()?;
    println!(
        "Graph at {}: {} nodes, {} edges, {} files",
        engine.store_path().display(),
        stats.total_nodes,
        stats.total_edges,
        stats.total_files
    );
    let mut node_kinds: Vec<_> = stats.nodes_by_kind.iter().collect();
    node_kinds.sort_by(|left, right| left.0.cmp(right.0));
    for (kind, count) in node_kinds {
        println!("  node {kind}: {count}");
    }
    let mut edge_kinds: Vec<_> = stats.edges_by_kind.iter().collect();
    edge_kinds.sort_by(|left, right| left.0.cmp(right.0));
    for (kind, count) in edge_kinds {
        println!("  edge {kind}: {count}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_parses_hook_command() {
        let cli = Cli::try_parse_from([
            "kg",
            "hook",
            "--vcs",
            "git",
            "--event",
            "post-commit",
            "--file",
            "src/a.rs",
            "--file",
            "src/b.rs",
            "--commit",
            "deadbeef",
            "--stdin",
        ])
        .unwrap();

        match cli.command {
            Commands::Hook {
                vcs,
                event,
                stdin,
                commit,
                files,
                ..
            } => {
                assert_eq!(vcs, "git");
                assert_eq!(event, "post-commit");
                assert!(stdin);
                assert_eq!(commit.as_deref(), Some("deadbeef"));
                assert_eq!(files, vec!["src/a.rs", "src/b.rs"]);
            }
            _ => panic!("expected hook command"),
        }
    }

    #[test]
    fn test_cli_parses_index_update_and_remove() {
        let cli = Cli::try_parse_from([
            "kg",
            "index",
            "--store-dir",
            ".rusty/kg",
            "--no-ignore",
            "--force",
        ])
        .unwrap();
        match cli.command {
            Commands::Index {
                store_dir,
                no_ignore,
                force,
                ..
            } => {
                assert_eq!(store_dir, PathBuf::from(".rusty/kg"));
                assert!(no_ignore);
                assert!(force);
            }
            _ => panic!("expected index command"),
        }

        let cli = Cli::try_parse_from(["kg", "update", "--force", "src/a.rs", "src/b.rs"]).unwrap();
        match cli.command {
            Commands::Update { force, files, .. } => {
                assert!(force);
                assert_eq!(
                    files,
                    vec![PathBuf::from("src/a.rs"), PathBuf::from("src/b.rs")]
                );
            }
            _ => panic!("expected update command"),
        }

        let cli = Cli::try_parse_from(["kg", "remove", "src/a.rs"]).unwrap();
        match cli.command {
            Commands::Remove { files, .. } => {
                assert_eq!(files, vec![PathBuf::from("src/a.rs")]);
            }
            _ => panic!("expected remove command"),
        }
    }

    #[test]
    fn test_cli_status_stats_flag() {
        let cli = Cli::try_parse_from(["kg", "status", "--stats"]).unwrap();
        match cli.command {
            Commands::Status { stats, .. } => assert!(stats),
            _ => panic!("expected status command"),
        }
    }

    #[test]
    fn test_cli_parses_query_neighborhood_flags() {
        let cli = Cli::try_parse_from([
            "kg",
            "query",
            "neighborhood",
            "Linker::link",
            "--store-dir",
            ".rusty/kg",
            "--depth",
            "4",
            "--direction",
            "callers",
            "--edges",
            "calls,imports",
            "--max-nodes",
            "42",
            "--format",
            "mermaid",
            "--pick",
            "sym://kg/src/a.rs#Linker::link:fn",
        ])
        .unwrap();

        match cli.command {
            Commands::Query {
                command:
                    QueryCommands::Neighborhood {
                        symbol,
                        store_dir,
                        depth,
                        direction,
                        edges,
                        max_nodes,
                        format,
                        pick,
                        ..
                    },
            } => {
                assert_eq!(symbol, "Linker::link");
                assert_eq!(store_dir, PathBuf::from(".rusty/kg"));
                assert_eq!(depth, 4);
                assert_eq!(direction, DirectionArg::Callers);
                assert_eq!(edges, vec!["calls", "imports"]);
                assert_eq!(max_nodes, 42);
                assert_eq!(format, Some(FormatArg::Mermaid));
                assert!(pick.is_some());
            }
            _ => panic!("expected neighborhood command"),
        }
    }

    #[test]
    fn test_cli_parses_query_impact_flags() {
        let cli = Cli::try_parse_from([
            "kg",
            "query",
            "impact",
            "save",
            "--depth",
            "12",
            "--max-nodes",
            "99",
            "--include-structural",
            "--all",
        ])
        .unwrap();

        match cli.command {
            Commands::Query {
                command:
                    QueryCommands::Impact {
                        symbol,
                        depth,
                        max_nodes,
                        include_structural,
                        all,
                        ..
                    },
            } => {
                assert_eq!(symbol, "save");
                assert_eq!(depth, 12);
                assert_eq!(max_nodes, 99);
                assert!(include_structural);
                assert!(all);
            }
            _ => panic!("expected impact command"),
        }
    }

    #[test]
    fn test_cli_parses_query_overview_defaults() {
        let cli = Cli::try_parse_from(["kg", "query", "overview"]).unwrap();
        match cli.command {
            Commands::Query {
                command:
                    QueryCommands::Overview {
                        max_modules,
                        format,
                        ..
                    },
            } => {
                assert_eq!(max_modules, 20);
                assert_eq!(format, None);
            }
            _ => panic!("expected overview command"),
        }
    }

    #[test]
    fn test_cli_parses_query_callchain_flags() {
        let cli = Cli::try_parse_from([
            "kg",
            "query",
            "callchain",
            "--from",
            "main",
            "--to",
            "save",
            "--max-depth",
            "6",
            "--max-paths",
            "3",
            "--format",
            "dot",
        ])
        .unwrap();

        match cli.command {
            Commands::Query {
                command:
                    QueryCommands::Callchain {
                        from,
                        to,
                        max_depth,
                        max_paths,
                        format,
                        ..
                    },
            } => {
                assert_eq!(from, "main");
                assert_eq!(to, "save");
                assert_eq!(max_depth, 6);
                assert_eq!(max_paths, 3);
                assert_eq!(format, Some(FormatArg::Dot));
            }
            _ => panic!("expected callchain command"),
        }
    }

    #[test]
    fn test_cli_parses_export_flags() {
        let cli = Cli::try_parse_from([
            "kg",
            "export",
            "--store-dir",
            ".rusty/kg",
            "--format",
            "dot",
            "--edges",
            "calls,imports",
            "--max-nodes",
            "500",
            "--max-edges",
            "1000",
        ])
        .unwrap();

        match cli.command {
            Commands::Export {
                store_dir,
                format,
                edges,
                max_nodes,
                max_edges,
                ..
            } => {
                assert_eq!(store_dir, PathBuf::from(".rusty/kg"));
                assert_eq!(format, Some(FormatArg::Dot));
                assert_eq!(edges, vec!["calls", "imports"]);
                assert_eq!(max_nodes, Some(500));
                assert_eq!(max_edges, Some(1000));
            }
            _ => panic!("expected export command"),
        }
    }

    #[test]
    fn test_cli_export_defaults_to_json_without_caps() {
        let cli = Cli::try_parse_from(["kg", "export"]).unwrap();
        match cli.command {
            Commands::Export {
                format,
                max_nodes,
                max_edges,
                edges,
                ..
            } => {
                assert_eq!(format, None);
                assert_eq!(max_nodes, None);
                assert_eq!(max_edges, None);
                assert!(edges.is_empty());
            }
            _ => panic!("expected export command"),
        }
    }

    #[test]
    fn test_query_argument_conversions_are_stable() {
        assert_eq!(
            OutputFormat::from(FormatArg::Markdown),
            OutputFormat::Markdown
        );
        assert_eq!(
            TraversalDirection::from(DirectionArg::Callers),
            TraversalDirection::Incoming
        );
        assert_eq!(
            TraversalDirection::from(DirectionArg::Callees),
            TraversalDirection::Outgoing
        );
        assert_eq!(
            TraversalDirection::from(DirectionArg::Both),
            TraversalDirection::Both
        );
    }

    #[test]
    fn test_cli_parses_mcp_command() {
        let cli = Cli::try_parse_from([
            "kg",
            "mcp",
            "--path",
            "/tmp/repo",
            "--store-dir",
            ".graph",
            "--max-nodes",
            "50",
            "--format",
            "json",
            "--log-level",
            "debug",
        ])
        .unwrap();

        match cli.command {
            Commands::Mcp {
                path,
                store_dir,
                max_nodes,
                format,
                log_level,
            } => {
                assert_eq!(path, PathBuf::from("/tmp/repo"));
                assert_eq!(store_dir, PathBuf::from(".graph"));
                assert_eq!(max_nodes, 50);
                assert_eq!(format, McpFormatArg::Json);
                assert_eq!(OutputFormat::from(format), OutputFormat::Json);
                assert_eq!(log_level, "debug");
            }
            _ => panic!("expected mcp command"),
        }
    }

    #[test]
    fn test_parse_edge_kinds_accepts_aliases_and_rejects_unknown() {
        let kinds = parse_edge_kinds(&[
            "calls".to_string(),
            "RETURNS-TYPE".to_string(),
            "calls".to_string(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(kinds, vec![EdgeKind::Calls, EdgeKind::ReturnsType]);
        assert!(parse_edge_kinds(&[]).unwrap().is_none());
        assert!(parse_edge_kinds(&["nonsense".to_string()]).is_err());
    }
}
