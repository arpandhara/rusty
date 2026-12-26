//! In-process knowledge-graph integration.
//!
//! The graph is derived state stored under `.rusty/kg`. It is maintained by the
//! VCS lifecycle hooks and queried from the TUI, never by spawning the `kg`
//! binary. With `--no-default-features` the `knowledge-graph` feature is off and
//! every entry point degrades to a clear "unavailable" message.
//!
//! This module starts with configuration and the explicit `rusty graph`
//! diagnostics; the commit/checkout/merge hooks and TUI views build on it.

pub mod config;

#[cfg(feature = "knowledge-graph")]
mod bench;
#[cfg(feature = "knowledge-graph")]
mod changes;
#[cfg(feature = "knowledge-graph")]
mod hooks;
#[cfg(feature = "knowledge-graph")]
mod merge;
#[cfg(feature = "knowledge-graph")]
mod symbols;

pub use config::{CliOverrides, SemanticCheck, requested_config, set_cli_overrides};

#[cfg(feature = "knowledge-graph")]
pub use bench::run_bench;
#[cfg(feature = "knowledge-graph")]
#[allow(unused_imports)]
pub use hooks::{on_checkout, on_cherry_pick, on_commit, on_init, on_rebase, on_reset, on_tag};
#[cfg(feature = "knowledge-graph")]
pub use merge::{merge_precheck, on_merge_abort, on_merge_applied};

use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Options for the isolated `rusty graph bench` harness.
///
/// The harness either builds its own temporary synthetic fixture or, when
/// [`BenchOptions::repo`] is set, indexes that repository into an isolated
/// temporary store. It never mutates the repository it is invoked from.
#[derive(Debug, Clone)]
pub struct BenchOptions {
    pub json: bool,
    /// When set, benchmark this repository read-only instead of a synthetic fixture.
    pub repo: Option<PathBuf>,
    pub iterations: usize,
    pub files: usize,
    pub functions: usize,
    pub warmup: usize,
    pub chunk_size: usize,
    pub baseline: Option<PathBuf>,
    pub save_baseline: Option<PathBuf>,
    pub max_regression_pct: f64,
    /// `METRIC=REASON` waivers for documented regressions.
    pub waive: Vec<String>,
    /// Set when this process is a hidden memory-isolation worker.
    pub worker: Option<String>,
    pub worker_repo: Option<PathBuf>,
    pub worker_store: Option<PathBuf>,
    pub worker_base: Option<String>,
    pub worker_ours: Option<String>,
    pub worker_theirs: Option<String>,
    pub worker_target: Option<String>,
    /// Spawn one fresh subprocess per memory-sensitive workload (default true).
    pub isolate_memory: bool,
}

impl Default for BenchOptions {
    fn default() -> Self {
        Self {
            json: false,
            repo: None,
            iterations: 5,
            files: 1000,
            functions: 3,
            warmup: 2,
            chunk_size: 64,
            baseline: None,
            save_baseline: None,
            max_regression_pct: 5.0,
            waive: Vec::new(),
            worker: None,
            worker_repo: None,
            worker_store: None,
            worker_base: None,
            worker_ours: None,
            worker_theirs: None,
            worker_target: None,
            isolate_memory: true,
        }
    }
}

/// Paths the merge wrote or deleted, for the post-merge hook.
///
/// `result_files` are the clean merged paths, `conflict_paths` are the paths
/// left with conflict markers, and any `ours_files` entry missing from both was
/// deleted by the merge.
pub fn changed_paths(
    ours_files: &BTreeMap<String, String>,
    result_files: &BTreeMap<String, String>,
    conflict_paths: &[String],
) -> Vec<String> {
    let result: BTreeSet<String> = result_files
        .keys()
        .cloned()
        .chain(conflict_paths.iter().cloned())
        .collect();

    let mut changed = result.clone();
    for path in ours_files.keys() {
        if !result.contains(path) {
            changed.insert(path.clone());
        }
    }

    changed.into_iter().collect()
}

/// No-op when the `knowledge-graph` feature is compiled out.
#[cfg(not(feature = "knowledge-graph"))]
pub fn on_init(_repo_root: &Path, _config: &config::KgConfig) -> Result<()> {
    Ok(())
}

/// No-op when the `knowledge-graph` feature is compiled out.
#[cfg(not(feature = "knowledge-graph"))]
pub fn on_commit(_repo_path: &Path, _commit_hash: &str, _config: &config::KgConfig) -> Result<()> {
    Ok(())
}

/// No-op when the `knowledge-graph` feature is compiled out.
#[cfg(not(feature = "knowledge-graph"))]
pub fn on_checkout(
    _repo_path: &Path,
    _old_head: Option<&str>,
    _target_hash: &str,
    _config: &config::KgConfig,
) -> Result<()> {
    Ok(())
}

/// No-op when the `knowledge-graph` feature is compiled out.
#[cfg(not(feature = "knowledge-graph"))]
pub fn on_reset(
    _repo_path: &Path,
    _target_hash: Option<&str>,
    _config: &config::KgConfig,
) -> Result<()> {
    Ok(())
}

/// No-op when the `knowledge-graph` feature is compiled out.
#[cfg(not(feature = "knowledge-graph"))]
pub fn on_rebase(_repo_path: &Path, _target_hash: &str, _config: &config::KgConfig) -> Result<()> {
    Ok(())
}

/// No-op when the `knowledge-graph` feature is compiled out.
#[cfg(not(feature = "knowledge-graph"))]
#[allow(dead_code)]
pub fn on_cherry_pick(
    _repo_path: &Path,
    _target_hash: &str,
    _config: &config::KgConfig,
) -> Result<()> {
    Ok(())
}

/// No-op when the `knowledge-graph` feature is compiled out.
#[cfg(not(feature = "knowledge-graph"))]
#[allow(dead_code)]
pub fn on_tag(_repo_path: &Path, _target_hash: &str, _config: &config::KgConfig) -> Result<()> {
    Ok(())
}

/// No-op when the `knowledge-graph` feature is compiled out.
#[cfg(not(feature = "knowledge-graph"))]
pub fn merge_precheck(
    _repo_path: &Path,
    _base_hash: &str,
    _ours_hash: &str,
    _theirs_hash: &str,
    _config: &config::KgConfig,
    _allow_missing_graph: bool,
) -> Result<()> {
    Ok(())
}

/// No-op when the `knowledge-graph` feature is compiled out.
#[cfg(not(feature = "knowledge-graph"))]
pub fn on_merge_applied(
    _repo_path: &Path,
    _commit: Option<&str>,
    _changed: &[String],
    _config: &config::KgConfig,
) -> Result<()> {
    Ok(())
}

/// No-op when the `knowledge-graph` feature is compiled out.
#[cfg(not(feature = "knowledge-graph"))]
pub fn on_merge_abort(
    _repo_path: &Path,
    _head_hash: &str,
    _config: &config::KgConfig,
) -> Result<()> {
    Ok(())
}

#[cfg(feature = "knowledge-graph")]
fn repo_root(repo_path: &Path) -> &Path {
    repo_path.parent().unwrap_or(repo_path)
}

#[cfg(feature = "knowledge-graph")]
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct GraphStatusReport {
    pub active: bool,
    pub stale: bool,
    pub last_commit: Option<String>,
    pub head: Option<String>,
    pub snapshot_kind: Option<String>,
    pub storage_schema_version: Option<u32>,
    pub excluded_blobs: BTreeMap<String, String>,
    pub pending_paths: usize,
    pub failures: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kg_dir: Option<String>,
}

#[cfg(feature = "knowledge-graph")]
pub(crate) fn status_report(
    repo_path: &Path,
) -> Result<Option<(GraphStatusReport, Option<kg::Engine>)>> {
    let config = requested_config(repo_path);
    if !config.enabled {
        return Ok(None);
    }

    let root = repo_root(repo_path);
    let head = crate::repository::get_head_commit(repo_path)?;
    match kg::status_kg_repository_with_store(root, Some(&config.store_dir))? {
        kg::StatusOutcome::NotInitialized { .. } => Ok(Some((
            GraphStatusReport {
                active: false,
                stale: false,
                last_commit: None,
                head,
                snapshot_kind: None,
                storage_schema_version: None,
                excluded_blobs: BTreeMap::new(),
                pending_paths: 0,
                failures: BTreeMap::new(),
                schema_version: None,
                kg_dir: None,
            },
            None,
        ))),
        kg::StatusOutcome::Active { kg_dir, manifest } => {
            let engine = kg::Engine::open_readonly(root, config.engine_config())?;
            let store = engine.store();
            let stale = !hooks::fresh(repo_path, &config, store, head.as_deref())?;
            let last_commit = store.last_commit()?;
            let pending = hooks::pending(store)?.unwrap_or_default();
            Ok(Some((
                GraphStatusReport {
                    active: true,
                    stale,
                    last_commit,
                    head,
                    snapshot_kind: store.get_meta("snapshot_kind")?,
                    storage_schema_version: Some(store.schema_version()?),
                    excluded_blobs: hooks::exclusions(store)?,
                    pending_paths: pending.remaining,
                    failures: pending.failures,
                    schema_version: Some(manifest.schema_version),
                    kg_dir: Some(kg_dir.display().to_string()),
                },
                Some(engine),
            )))
        }
    }
}

/// Print the store state for the current repository.
pub fn run_status(repo_path: &Path, stats: bool, json: bool) -> Result<()> {
    #[cfg(feature = "knowledge-graph")]
    {
        match status_report(repo_path)? {
            None => {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "active": false,
                            "enabled": false,
                        })
                    );
                } else {
                    println!("knowledge graph: disabled (CLI, environment, or .rusty/config)");
                }
            }
            Some((report, None)) => {
                if json {
                    println!("{}", serde_json::to_string(&report)?);
                } else {
                    println!("knowledge graph: not initialized (run `rusty graph index`)");
                }
            }
            Some((report, Some(engine))) => {
                if json {
                    println!("{}", serde_json::to_string(&report)?);
                } else {
                    println!(
                        "knowledge graph: active at {} (manifest schema version {}, storage schema version {}, snapshot: {}, status: {}, last_commit: {}, pending: {})",
                        report.kg_dir.as_deref().unwrap_or("<unknown>"),
                        report.schema_version.unwrap_or_default(),
                        report.storage_schema_version.unwrap_or_default(),
                        report.snapshot_kind.as_deref().unwrap_or("unknown"),
                        if report.stale { "stale" } else { "synced" },
                        report.last_commit.as_deref().unwrap_or("<none>"),
                        report.pending_paths
                    );
                    for (path, hash) in report.excluded_blobs {
                        println!("  excluded (non-UTF-8): {path} ({hash})");
                    }
                    for (path, error) in report.failures {
                        println!("  failed: {path}: {error}");
                    }
                    if stats {
                        print_graph_stats(&engine)?;
                    }
                }
            }
        }
    }

    #[cfg(not(feature = "knowledge-graph"))]
    {
        let _ = (repo_path, stats, json);
        println!(
            "knowledge graph: unavailable in this build \
             (compiled without the `knowledge-graph` feature)"
        );
    }

    Ok(())
}

/// Create or reopen the graph store without creating a VCS repository.
#[cfg(feature = "knowledge-graph")]
pub fn run_graph_init(repo_path: &Path) -> Result<()> {
    let config = requested_config(repo_path);
    if !config.enabled {
        anyhow::bail!("knowledge graph is disabled (CLI, environment, or .rusty/config)");
    }

    match kg::init_kg_repository_with_store(repo_root(repo_path), Some(&config.store_dir))? {
        kg::InitOutcome::Created { kg_dir, .. } => {
            println!("Initialized knowledge graph at {}", kg_dir.display());
        }
        kg::InitOutcome::AlreadyInitialized { kg_dir, .. } => {
            println!(
                "Knowledge graph already initialized at {}",
                kg_dir.display()
            );
        }
    }

    Ok(())
}

#[cfg(not(feature = "knowledge-graph"))]
pub fn maintenance(_: &Path, _: crate::cli::GraphCommands) -> Result<()> {
    Err(unavailable())
}

#[cfg(feature = "knowledge-graph")]
pub fn maintenance(repo: &Path, command: crate::cli::GraphCommands) -> Result<()> {
    use crate::cli::GraphCommands::*;
    let config = requested_config(repo);
    anyhow::ensure!(config.enabled, "knowledge graph is disabled");
    let root = repo_root(repo);
    match command {
        Verify => {
            let engine = open_existing_readonly_engine(repo, &config)?;
            let report = engine.store().verify()?;
            let head = crate::repository::get_head_commit(repo)?;
            anyhow::ensure!(
                hooks::fresh(repo, &config, engine.store(), head.as_deref())?,
                "graph records verified but committed coverage is incomplete or stale; inspect `rusty graph status`"
            );
            println!(
                "Verified {} files, {} nodes, {} edges",
                report.files, report.nodes, report.edges
            );
        }
        Backup => println!(
            "Backed up graph to {}",
            kg::Engine::backup(root, config.engine_config())?.display()
        ),
        Recover => {
            let source = kg::Engine::recover(root, config.engine_config())?;
            println!(
                "Recovered graph from {}; run `rusty graph status` to check coverage",
                source.display()
            );
        }
        Rebuild => {
            let head = crate::repository::get_head_commit(repo)?.ok_or_else(|| {
                anyhow::anyhow!(
                    "no HEAD commit to rebuild; use `rusty graph index` for the worktree"
                )
            })?;
            let commit = crate::commit::get_commit(repo, &head)?;
            let files = crate::tree::load_tree_files(repo, &commit.tree)?;
            kg::init_kg_repository_with_store(root, Some(&config.store_dir))?;
            kg::Engine::rebuild_with(root, config.engine_config(), |engine| {
                hooks::sync_snapshot(engine, repo, &config, &head, &files, usize::MAX)
            })?;
            hooks::clear_stale_sentinel(root, &config);
            println!("Rebuilt graph for {head}");
        }
        _ => unreachable!("maintenance commands only"),
    }
    Ok(())
}

/// Rebuild the graph from the current working tree.
#[cfg(feature = "knowledge-graph")]
pub fn run_index(repo_path: &Path, no_ignore: bool) -> Result<()> {
    let config = requested_config(repo_path);
    if !config.enabled {
        anyhow::bail!("knowledge graph is disabled (CLI, environment, or .rusty/config)");
    }

    let root = repo_root(repo_path);
    kg::init_kg_repository_with_store(root, Some(&config.store_dir))?;
    let mut engine_config = config.engine_config();
    engine_config.use_ignore = !no_ignore;
    let mut engine = kg::Engine::open_with_config(root, engine_config)?;
    let report = engine.index_repository()?;
    hooks::clear_stale_sentinel(root, &config);
    println!(
        "Indexed {} file(s), removed {}: {} nodes, {} edges, {} calls linked, {} imports linked",
        report.files_indexed,
        report.files_removed,
        report.nodes_written,
        report.edges_written,
        report.resolved_calls,
        report.imports_linked
    );

    Ok(())
}

/// Incrementally update one or more files (`kg update` equivalent).
#[cfg(feature = "knowledge-graph")]
pub fn run_update(repo_path: &Path, files: &[String], force: bool) -> Result<()> {
    let config = requested_config(repo_path);
    if !config.enabled {
        anyhow::bail!("knowledge graph is disabled (CLI, environment, or .rusty/config)");
    }

    let root = repo_root(repo_path);
    kg::init_kg_repository_with_store(root, Some(&config.store_dir))?;
    let mut engine = kg::Engine::open_with_config(root, config.engine_config())?;
    let cwd = std::env::current_dir()?;
    hooks::worktree(&engine)?;

    for file in files {
        let path = cwd.join(file);
        let report = if force {
            engine.update_file_forced(&path)?
        } else {
            engine.update_file(&path)?
        };
        println!(
            "{}: {} ({} nodes written, {} nodes removed, {} edges linked, {} imports linked)",
            file,
            report.status.as_str(),
            report.nodes_written,
            report.nodes_removed,
            report.edges_linked,
            report.imports_linked
        );
    }

    Ok(())
}

/// Remove one or more files from the graph (`kg remove` equivalent).
#[cfg(feature = "knowledge-graph")]
pub fn run_remove(repo_path: &Path, files: &[String]) -> Result<()> {
    let config = requested_config(repo_path);
    if !config.enabled {
        anyhow::bail!("knowledge graph is disabled (CLI, environment, or .rusty/config)");
    }

    let root = repo_root(repo_path);
    kg::init_kg_repository_with_store(root, Some(&config.store_dir))?;
    let mut engine = kg::Engine::open_with_config(root, config.engine_config())?;
    let cwd = std::env::current_dir()?;
    hooks::worktree(&engine)?;

    for file in files {
        let path = cwd.join(file);
        let report = engine.remove_file(&path)?;
        println!(
            "{}: {} ({} nodes removed)",
            file,
            report.status.as_str(),
            report.nodes_removed
        );
    }

    Ok(())
}

/// Apply an incremental hook update manually (`kg hook` equivalent).
///
/// With no `--file`/`--stdin`, the graph is synchronized to `--commit` (or
/// `HEAD`) by reconciling the indexed manifest against the committed tree.
#[cfg(feature = "knowledge-graph")]
pub fn run_hook(
    repo_path: &Path,
    commit: Option<&str>,
    files: &[String],
    stdin: bool,
) -> Result<()> {
    let config = requested_config(repo_path);
    if !config.enabled {
        anyhow::bail!("knowledge graph is disabled (CLI, environment, or .rusty/config)");
    }

    let root = repo_root(repo_path);
    kg::init_kg_repository_with_store(root, Some(&config.store_dir))?;
    if files.is_empty() && !stdin {
        let hash = match commit {
            Some(hash) => hash.to_owned(),
            None => crate::repository::get_head_commit(repo_path)?.ok_or_else(|| {
                anyhow::anyhow!("no commits to hook; pass --commit, --file, or --stdin")
            })?,
        };
        hooks::reconcile_to_commit_with_limit(
            repo_path,
            &hash,
            kg::HookEvent::Manual,
            &config,
            usize::MAX,
        )?;
        println!("Last indexed commit: {hash}");
        return Ok(());
    }
    anyhow::ensure!(
        commit.is_none(),
        "--commit cannot be combined with worktree paths"
    );
    let mut engine = kg::Engine::open_with_config(root, config.engine_config())?;
    hooks::worktree(&engine)?;
    let mut request = kg::HookRequest::new(kg::VcsKind::Rusty, kg::HookEvent::Manual);
    if !files.is_empty() {
        let cwd = std::env::current_dir()?;
        let mut normalized = Vec::with_capacity(files.len());
        for file in files {
            normalized.push(kg::normalize_relative_path(root, &cwd.join(file))?);
        }
        request.files = normalized;
    } else if stdin {
        request.read_stdin = true;
    }

    let report = engine.run_hook(&request)?;
    for failure in &report.failures {
        eprintln!(
            "warning: failed to update {}: {}",
            failure.path, failure.message
        );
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

    Ok(())
}

/// Run one read-only query (`kg query` equivalent).
#[cfg(feature = "knowledge-graph")]
pub fn run_query(repo_path: &Path, command: crate::cli::GraphQueryCommands) -> Result<()> {
    use crate::cli::GraphQueryCommands;

    let config = requested_config(repo_path);
    if !config.enabled {
        anyhow::bail!("knowledge graph is disabled (CLI, environment, or .rusty/config)");
    }
    let engine = open_existing_readonly_engine(repo_path, &config)?;
    let query = engine.query();

    match command {
        GraphQueryCommands::Neighborhood {
            symbol,
            depth,
            direction,
            edges,
            max_nodes,
            format,
            pick,
            all,
        } => {
            if pick.is_some() && all {
                anyhow::bail!("--pick and --all are mutually exclusive");
            }
            let opts = kg::NeighborhoodOptions {
                max_depth: depth,
                direction: traversal_direction(direction),
                edge_kinds: parse_edge_kinds(&edges)?,
                max_nodes,
            };
            let target = pick.as_deref().unwrap_or(&symbol);
            let report = if all {
                query.neighborhood_all(target, opts)
            } else {
                query.neighborhood(target, opts)
            }
            .map_err(query_error)?;
            print_query_output(
                kg::QueryOutput::Neighborhood(&report),
                output_format(format, kg::OutputFormat::Compact),
                kg::RenderOptions {
                    max_nodes,
                    ..Default::default()
                },
            );
        }
        GraphQueryCommands::Impact {
            symbol,
            depth,
            max_nodes,
            include_structural,
            format,
            pick,
            all,
        } => {
            if pick.is_some() && all {
                anyhow::bail!("--pick and --all are mutually exclusive");
            }
            let opts = kg::BlastRadiusOptions {
                max_depth: depth.unwrap_or(config.max_impact_depth),
                max_nodes: max_nodes.unwrap_or(config.max_impact_nodes),
                include_structural,
            };
            let render_max_nodes = opts.max_nodes;
            let target = pick.as_deref().unwrap_or(&symbol);
            let report = if all {
                query.blast_radius_all(target, opts)
            } else {
                query.blast_radius(target, opts)
            }
            .map_err(query_error)?;
            print_query_output(
                kg::QueryOutput::Impact(&report),
                output_format(format, kg::OutputFormat::Compact),
                kg::RenderOptions {
                    max_nodes: render_max_nodes,
                    ..Default::default()
                },
            );
        }
        GraphQueryCommands::Overview {
            max_modules,
            format,
        } => {
            let report = query
                .overview(kg::OverviewOptions { max_modules })
                .map_err(query_error)?;
            print_query_output(
                kg::QueryOutput::Overview(&report),
                output_format(format, kg::OutputFormat::Markdown),
                kg::RenderOptions {
                    max_nodes: max_modules,
                    ..Default::default()
                },
            );
        }
        GraphQueryCommands::Callchain {
            from,
            to,
            max_depth,
            max_paths,
            format,
        } => {
            let report = query
                .callchain(
                    &from,
                    &to,
                    kg::CallchainOptions {
                        max_depth,
                        max_paths,
                    },
                )
                .map_err(query_error)?;
            print_query_output(
                kg::QueryOutput::Callchain(&report),
                output_format(format, kg::OutputFormat::Compact),
                kg::RenderOptions::default(),
            );
        }
    }

    Ok(())
}

/// Export the whole graph (`kg export` equivalent).
#[cfg(feature = "knowledge-graph")]
pub fn run_export(
    repo_path: &Path,
    format: Option<crate::cli::GraphFormat>,
    edges: &[String],
    max_nodes: Option<usize>,
    max_edges: Option<usize>,
) -> Result<()> {
    let config = requested_config(repo_path);
    if !config.enabled {
        anyhow::bail!("knowledge graph is disabled (CLI, environment, or .rusty/config)");
    }
    use std::io::Write as _;

    let engine = open_existing_readonly_engine(repo_path, &config)?;
    let options = kg::ExportOptions {
        edge_kinds: parse_edge_kinds(edges)?,
        max_nodes: max_nodes.unwrap_or(usize::MAX),
        max_edges: max_edges.unwrap_or(usize::MAX),
    };
    let render = kg::RenderOptions {
        max_bytes: usize::MAX,
        ..Default::default()
    };
    let mut stdout = std::io::stdout().lock();
    engine.export_to_writer(
        &options,
        output_format(format, kg::OutputFormat::Json),
        &render,
        &mut stdout,
    )?;
    stdout.flush()?;

    Ok(())
}

/// Run the read-only MCP server on stdio (`kg mcp` equivalent).
#[cfg(feature = "knowledge-graph")]
pub fn run_mcp(
    repo_path: &Path,
    max_nodes: usize,
    format: crate::cli::GraphMcpFormat,
) -> Result<()> {
    let config = requested_config(repo_path);
    if !config.enabled {
        anyhow::bail!("knowledge graph is disabled (CLI, environment, or .rusty/config)");
    }

    let config = kg::McpConfig {
        repo_path: repo_root(repo_path).to_path_buf(),
        store_dir: config.store_dir,
        max_nodes,
        default_format: mcp_format(format),
    };
    kg::mcp::run_stdio_with_freshness(
        config,
        Some(|root, dir, store| {
            let repo = root.join(".rusty");
            let config = requested_config(&repo);
            let head = crate::repository::get_head_commit(&repo)?;
            Ok(config.enabled
                && config.engine_config().resolve_store_dir(root) == dir
                && hooks::fresh(&repo, &config, store, head.as_deref())?)
        }),
    )?;
    Ok(())
}

#[cfg(feature = "knowledge-graph")]
fn open_existing_readonly_engine(
    repo_path: &Path,
    config: &config::KgConfig,
) -> Result<kg::Engine> {
    let root = repo_root(repo_path);
    match kg::status_kg_repository_with_store(root, Some(&config.store_dir))? {
        kg::StatusOutcome::NotInitialized { .. } => {
            anyhow::bail!("knowledge graph is not initialized (run `rusty graph index`)")
        }
        kg::StatusOutcome::Active { .. } => {
            Ok(kg::Engine::open_readonly(root, config.engine_config())?)
        }
    }
}

#[cfg(feature = "knowledge-graph")]
fn print_graph_stats(engine: &kg::Engine) -> Result<()> {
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

#[cfg(feature = "knowledge-graph")]
fn output_format(
    format: Option<crate::cli::GraphFormat>,
    default: kg::OutputFormat,
) -> kg::OutputFormat {
    use crate::cli::GraphFormat;

    match format {
        Some(GraphFormat::Compact) => kg::OutputFormat::Compact,
        Some(GraphFormat::Llm) => kg::OutputFormat::LlmCompact,
        Some(GraphFormat::Json) => kg::OutputFormat::Json,
        Some(GraphFormat::Mermaid) => kg::OutputFormat::Mermaid,
        Some(GraphFormat::Dot) => kg::OutputFormat::Dot,
        Some(GraphFormat::Markdown) => kg::OutputFormat::Markdown,
        None => default,
    }
}

#[cfg(feature = "knowledge-graph")]
fn mcp_format(format: crate::cli::GraphMcpFormat) -> kg::OutputFormat {
    match format {
        crate::cli::GraphMcpFormat::Llm => kg::OutputFormat::LlmCompact,
        crate::cli::GraphMcpFormat::Compact => kg::OutputFormat::Compact,
        crate::cli::GraphMcpFormat::Json => kg::OutputFormat::Json,
    }
}

#[cfg(feature = "knowledge-graph")]
fn traversal_direction(direction: crate::cli::GraphDirection) -> kg::TraversalDirection {
    match direction {
        crate::cli::GraphDirection::Both => kg::TraversalDirection::Both,
        crate::cli::GraphDirection::Callers => kg::TraversalDirection::Incoming,
        crate::cli::GraphDirection::Callees => kg::TraversalDirection::Outgoing,
    }
}

#[cfg(feature = "knowledge-graph")]
fn parse_edge_kinds(values: &[String]) -> Result<Option<Vec<kg::EdgeKind>>> {
    if values.is_empty() {
        return Ok(None);
    }

    let mut kinds = Vec::with_capacity(values.len());
    for value in values {
        let normalized = value.trim().replace('-', "_").to_ascii_uppercase();
        let kind = kg::EdgeKind::from_wire_str(&normalized)
            .ok_or_else(|| anyhow::anyhow!("unknown edge kind '{value}'"))?;
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    Ok(Some(kinds))
}

#[cfg(feature = "knowledge-graph")]
fn query_error(error: kg::QueryError) -> anyhow::Error {
    match error {
        kg::QueryError::AmbiguousSymbol { query, candidates } => {
            let mut message = format!("`{query}` matches {} symbols:\n", candidates.len());
            for candidate in candidates {
                message.push_str(&format!(
                    "  {}   {}:{}\n",
                    candidate.uri, candidate.file_path, candidate.start_line
                ));
            }
            message.push_str("Use --pick <uri> or a qualified name.");
            anyhow::anyhow!(message)
        }
        kg::QueryError::UnknownSymbol { query, suggestions } => {
            let mut message = format!("no symbol matched '{query}'");
            if !suggestions.is_empty() {
                message.push_str("\nDid you mean:");
                for suggestion in suggestions {
                    message.push_str(&format!("\n  {suggestion}"));
                }
            }
            anyhow::anyhow!(message)
        }
        other => anyhow::anyhow!(other),
    }
}

#[cfg(feature = "knowledge-graph")]
fn print_query_output(
    output: kg::QueryOutput<'_>,
    format: kg::OutputFormat,
    opts: kg::RenderOptions,
) {
    let text = output.render(format, opts);
    print!("{text}");
    if !text.ends_with('\n') {
        println!();
    }
}

/// `rusty graph` is unavailable when the feature is compiled out.
#[cfg(not(feature = "knowledge-graph"))]
fn unavailable() -> anyhow::Error {
    anyhow::anyhow!(
        "knowledge graph is unavailable in this build \
         (compiled without the `knowledge-graph` feature)"
    )
}

#[cfg(not(feature = "knowledge-graph"))]
pub fn run_graph_init(_repo_path: &Path) -> Result<()> {
    Err(unavailable())
}

#[cfg(not(feature = "knowledge-graph"))]
pub fn run_index(_repo_path: &Path, _no_ignore: bool) -> Result<()> {
    Err(unavailable())
}

#[cfg(not(feature = "knowledge-graph"))]
pub fn run_update(_repo_path: &Path, _files: &[String], _force: bool) -> Result<()> {
    Err(unavailable())
}

#[cfg(not(feature = "knowledge-graph"))]
pub fn run_remove(_repo_path: &Path, _files: &[String]) -> Result<()> {
    Err(unavailable())
}

#[cfg(not(feature = "knowledge-graph"))]
pub fn run_hook(
    _repo_path: &Path,
    _commit: Option<&str>,
    _files: &[String],
    _stdin: bool,
) -> Result<()> {
    Err(unavailable())
}

#[cfg(not(feature = "knowledge-graph"))]
pub fn run_query(_repo_path: &Path, _command: crate::cli::GraphQueryCommands) -> Result<()> {
    Err(unavailable())
}

#[cfg(not(feature = "knowledge-graph"))]
pub fn run_export(
    _repo_path: &Path,
    _format: Option<crate::cli::GraphFormat>,
    _edges: &[String],
    _max_nodes: Option<usize>,
    _max_edges: Option<usize>,
) -> Result<()> {
    Err(unavailable())
}

#[cfg(not(feature = "knowledge-graph"))]
pub fn run_mcp(
    _repo_path: &Path,
    _max_nodes: usize,
    _format: crate::cli::GraphMcpFormat,
) -> Result<()> {
    Err(unavailable())
}

#[cfg(not(feature = "knowledge-graph"))]
pub fn run_bench(_options: BenchOptions) -> Result<()> {
    Err(unavailable())
}

#[cfg(test)]
mod tests {
    use super::config::KgConfig;
    use super::*;

    fn files(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(path, hash)| ((*path).to_string(), (*hash).to_string()))
            .collect()
    }

    #[test]
    fn changed_paths_include_clean_conflict_and_deleted() {
        let ours = files(&[("kept.rs", "1"), ("deleted.rs", "2"), ("conflict.rs", "3")]);
        let result = files(&[("kept.rs", "1"), ("added.rs", "4")]);

        let changed = changed_paths(&ours, &result, &["conflict.rs".to_string()]);

        assert_eq!(
            changed,
            vec![
                "added.rs".to_string(),
                "conflict.rs".to_string(),
                "deleted.rs".to_string(),
                "kept.rs".to_string()
            ]
        );
    }

    #[test]
    fn changed_paths_are_sorted_and_deduplicated() {
        let ours = files(&[("a.rs", "1")]);
        let result = files(&[("a.rs", "1"), ("b.rs", "2")]);

        let changed = changed_paths(&ours, &result, &["b.rs".to_string()]);

        assert_eq!(changed, vec!["a.rs".to_string(), "b.rs".to_string()]);
    }

    #[test]
    fn precheck_is_skipped_when_disabled() {
        let config = KgConfig {
            enabled: false,
            ..KgConfig::default()
        };
        merge_precheck(
            Path::new("/does/not/exist"),
            "base",
            "ours",
            "theirs",
            &config,
            false,
        )
        .unwrap();
    }

    #[test]
    fn precheck_is_skipped_when_off() {
        let config = KgConfig {
            semantic_check: config::SemanticCheck::Off,
            ..KgConfig::default()
        };
        merge_precheck(
            Path::new("/does/not/exist"),
            "base",
            "ours",
            "theirs",
            &config,
            false,
        )
        .unwrap();
    }

    #[cfg(feature = "knowledge-graph")]
    #[test]
    fn status_report_reflects_synced_and_stale_and_serializes_json() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();
        std::fs::write(dir.path().join("lib.rs"), "pub fn ok() {}\n").unwrap();
        let mut index = crate::index::Index::load(&repo_path).unwrap();
        let hash = crate::objects::hash_objects(&dir.path().join("lib.rs"), &repo_path).unwrap();
        index.add("lib.rs".to_string(), hash);
        index.save(&repo_path).unwrap();
        let c1 = crate::commit::create_commit(&repo_path, "initial".to_string()).unwrap();

        let (report, _) = status_report(&repo_path).unwrap().unwrap();
        assert!(report.active);
        assert!(!report.stale);
        assert_eq!(report.last_commit.as_deref(), Some(c1.as_str()));
        assert_eq!(report.head.as_deref(), Some(c1.as_str()));

        // Simulate a sentinel-recorded staleness (e.g. StoreBusy during commit).
        let config = requested_config(&repo_path);
        std::fs::write(hooks::stale_sentinel_path(dir.path(), &config), b"stale\n").unwrap();

        let (stale_report, _) = status_report(&repo_path).unwrap().unwrap();
        assert!(stale_report.stale);
        let json = serde_json::to_value(&stale_report).unwrap();
        assert_eq!(json["active"], true);
        assert_eq!(json["stale"], true);
        assert_eq!(json["last_commit"], c1);
        assert_eq!(json["head"], c1);
    }

    #[cfg(feature = "knowledge-graph")]
    #[test]
    fn open_existing_readonly_engine_works_with_snapshot_and_sequential_reads() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();
        let config = requested_config(&repo_path);

        let first = open_existing_readonly_engine(&repo_path, &config).unwrap();
        let nodes = first.graph().unwrap().stats().total_nodes;
        drop(first);

        let mut snapshot = kg::mcp::Snapshot::new(dir.path(), &config.store_dir).unwrap();
        assert_eq!(snapshot.snapshot().unwrap().graph.node_count(), nodes);

        let second = open_existing_readonly_engine(&repo_path, &config).unwrap();
        assert_eq!(second.graph().unwrap().stats().total_nodes, nodes);
    }
}
