//! Deterministic, isolated performance baselines for the knowledge graph.
//!
//! `rusty graph bench` builds its own synthetic repository under a temporary
//! directory, indexes it once, and then measures the operations that Phase 3
//! optimizations (F1–F8) are allowed to change. With `--repo PATH` it instead
//! indexes an existing repository into an isolated temporary store and reports
//! whole-repository query latency percentiles and token usage:
//!
//! * hooks on a fixed same-symbol workload (1/10/100 files) so the graph does
//!   not grow between samples;
//! * read-only, store-backed queries and cold lazy opens (F5);
//! * streaming versus materialized JSON export with byte-level hash parity (F2);
//! * persistent indexed file/edge lookups versus full scans (F1);
//! * chunked versus single-batch full rebuild with graph-digest parity (F3);
//! * raw codec bytes versus `KGZ1` encoded value bytes (F6);
//! * cross-commit parse-cache hits versus uncached parsing with parity (F7);
//! * merge pre-check latency;
//! * per-workload peak RSS measured in a fresh subprocess, and a baseline
//!   comparison gate that rejects p95 regressions above a configured threshold
//!   unless each regression is explicitly waived with a documented reason.
//!
//! The harness never touches the repository it is invoked from. JSON field
//! order is fixed by the report structs and text output is one `key: value`
//! line per metric.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use kg::{
    BlastRadiusOptions, CallchainOptions, EdgeKind, Engine, EngineConfig, ExportOptions,
    FileChange, HookEvent, HookRequest, LanguageRegistry, NeighborhoodOptions, OutputFormat,
    OverviewOptions, RenderOptions, VcsKind,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::BenchOptions;
use super::config::KgConfig;
use super::symbols::{SymbolInfo, SymbolParseCache, symbols_in_tree_files_with_skipped_cached};

/// Schema version of the benchmark report.
pub const BENCH_SCHEMA_VERSION: u32 = 4;

/// Fixed repository name so symbol URIs and export hashes do not depend on
/// randomized temporary fixture paths.
const BENCH_REPO_NAME: &str = "rusty-bench";

/// Upper bound accepted from `--iterations` so a benchmark cannot run forever.
const MAX_ITERATIONS: usize = 50;
/// Upper bound accepted from `--files`.
const MAX_FILES: usize = 100_000;
/// Upper bound accepted from `--functions`.
const MAX_FUNCTIONS: usize = 1_000;

const QUERY_NEIGHBORHOOD_BATCH: usize = 32;
const QUERY_IMPACT_BATCH: usize = 16;
const QUERY_OVERVIEW_BATCH: usize = 4;
const COLD_OPEN_BATCH: usize = 4;
const INDEXED_LOOKUP_BATCH: usize = 64;
const SCAN_LOOKUP_BATCH: usize = 2;
const EXPORT_BATCH: usize = 2;
const PARSE_CACHE_BATCH: usize = 4;

/// Schema version of the whole-repository benchmark report.
pub const REPO_BENCH_SCHEMA_VERSION: u32 = 1;
/// Number of real repository symbols sampled per multi-target query workload.
const REPO_NEIGHBORHOOD_TARGETS: usize = 4;
const REPO_IMPACT_TARGETS: usize = 4;
const REPO_CALLCHAIN_TARGETS: usize = 3;
const REPO_CALLCHAIN_MAX_SOURCES: usize = 64;
const REPO_CALLCHAIN_MAX_DEPTH: usize = 4;

/// p50/p95/p99 latency summary in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Latency {
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub stddev_ms: f64,
    pub samples: usize,
    /// Operations timed per sample; reported values are per operation.
    pub ops_per_sample: usize,
}

impl Latency {
    #[cfg(test)]
    fn from_samples(samples: Vec<f64>) -> Self {
        Self::from_samples_with_ops(samples, 1)
    }

    fn from_samples_with_ops(mut samples: Vec<f64>, ops_per_sample: usize) -> Self {
        samples.sort_by(|left, right| left.total_cmp(right));
        let count = samples.len();
        let mean = samples.iter().sum::<f64>() / count.max(1) as f64;
        let variance =
            samples.iter().map(|ms| (ms - mean).powi(2)).sum::<f64>() / count.max(1) as f64;
        Self {
            p50_ms: percentile(&samples, 50.0),
            p95_ms: percentile(&samples, 95.0),
            p99_ms: percentile(&samples, 99.0),
            stddev_ms: variance.sqrt(),
            samples: count,
            ops_per_sample,
        }
    }
}

/// Raw codec bytes versus stored value bytes for the prepared store.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EncodingReport {
    pub node_records: usize,
    pub edge_records: usize,
    pub file_index_records: usize,
    pub raw_bytes: u64,
    pub encoded_bytes: u64,
    pub compressed_records: usize,
    /// `encoded_bytes / raw_bytes` (1.0 means no reduction).
    pub ratio: f64,
    pub bytes_saved: u64,
    pub file_indices_present: bool,
    /// True when store verification agrees with the encoding counters.
    pub verified: bool,
}

/// Per-workload peak RSS in bytes, each measured in its own fresh subprocess.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct IsolatedPeakRss {
    pub hook: Option<u64>,
    pub query_store: Option<u64>,
    pub query_eager: Option<u64>,
    pub export_stream: Option<u64>,
    pub export_materialized: Option<u64>,
    pub f1_indices: Option<u64>,
    pub rebuild_chunked: Option<u64>,
    pub rebuild_single: Option<u64>,
    pub f4_catchup: Option<u64>,
    pub merge_precheck: Option<u64>,
    pub token_queries: Option<u64>,
}

/// Combined latency and token usage measurement for one `(task, format)` pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenQueryEntry {
    pub task: String,
    pub format: String,
    pub warm_query_render_ms: Latency,
    pub cold_open_query_render_ms: Latency,
    pub output_bytes: u64,
    pub output_chars: u64,
    pub output_lines: u64,
    pub estimated_tokens: u64,
    pub render_sha256: String,
    pub deterministic: bool,
    pub expected_symbols_present: bool,
    pub oracle_files: usize,
    pub oracle_raw_bytes: u64,
    pub oracle_raw_tokens: u64,
    pub oracle_raw_read_ms: Latency,
    pub token_savings_pct: f64,
    pub token_ratio: f64,
}

/// Combined latency + token benchmark summary across all core query tasks and formats.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenBenchSummary {
    pub store_backed: bool,
    pub graph_loaded_after: bool,
    pub all_deterministic: bool,
    pub all_expected_symbols_present: bool,
    pub token_estimator: String,
    pub oracle_methodology: String,
    pub target_symbol: String,
    pub callchain_from: String,
    pub callchain_to: String,
    pub total_kg_tokens_llm: u64,
    pub total_kg_tokens_compact: u64,
    pub total_kg_tokens_json: u64,
    pub total_kg_tokens_markdown: u64,
    pub total_oracle_raw_tokens: u64,
    pub llm_savings_pct: f64,
    pub compact_savings_pct: f64,
    pub json_savings_pct: f64,
    pub markdown_savings_pct: f64,
    pub entries: Vec<TokenQueryEntry>,
}

/// One concrete symbol target selected for a whole-repository query workload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoTaskTarget {
    pub task: String,
    pub primary_uri: Option<String>,
    pub primary_name: String,
    pub secondary_uri: Option<String>,
    pub secondary_name: Option<String>,
}

/// Combined latency and token measurement for one whole-repo `(task, format)`
/// workload. Multi-target tasks aggregate all their query instances.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoTokenEntry {
    pub task: String,
    pub format: String,
    /// Number of real repository targets aggregated in this entry.
    pub queries: usize,
    /// Per-target query+render latency on a warm store-backed engine.
    pub warm_query_render_ms: Latency,
    /// Per-target fresh read-only open + query + render latency.
    pub cold_open_query_render_ms: Latency,
    pub output_bytes: u64,
    pub output_chars: u64,
    pub output_lines: u64,
    /// Deterministic `bytes.div_ceil(4)` token estimate summed across targets.
    pub estimated_tokens: u64,
    pub render_sha256: String,
    pub deterministic: bool,
    pub expected_content_present: bool,
    /// JSON envelope parses with `schema_version` (true by definition for
    /// non-JSON formats).
    pub json_valid: bool,
    pub oracle_files: usize,
    pub oracle_unique_files: usize,
    pub oracle_raw_bytes: u64,
    pub oracle_raw_tokens: u64,
    pub oracle_raw_read_ms: Latency,
    pub token_savings_pct: f64,
    pub token_ratio: f64,
}

/// Query metrics gathered by the isolated whole-repository worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoQuerySummary {
    pub store_backed: bool,
    pub graph_loaded_after: bool,
    pub all_deterministic: bool,
    pub all_expected_content_present: bool,
    pub all_json_valid: bool,
    pub token_estimator: String,
    pub oracle_methodology: String,
    pub task_targets: Vec<RepoTaskTarget>,
    pub total_oracle_raw_tokens: u64,
    pub total_kg_tokens_llm: u64,
    pub total_kg_tokens_compact: u64,
    pub total_kg_tokens_json: u64,
    pub total_kg_tokens_markdown: u64,
    pub llm_savings_pct: f64,
    pub compact_savings_pct: f64,
    pub json_savings_pct: f64,
    pub markdown_savings_pct: f64,
    pub entries: Vec<RepoTokenEntry>,
}

/// Whole-repository benchmark report. Indexing runs against an isolated
/// temporary store; the benchmark never mutates the inspected repository.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoBenchReport {
    pub schema_version: u32,
    pub repo_path: String,
    pub repo_name: String,
    pub iterations: usize,
    pub warmup: usize,
    pub chunk_size: usize,
    pub source_files: usize,
    pub indexed_files: usize,
    pub source_files_match: bool,
    pub repo_raw_bytes: u64,
    pub repo_raw_tokens: u64,
    pub graph_nodes: usize,
    pub graph_edges: usize,
    pub store_bytes: u64,
    pub store_verified: bool,
    pub index_repository_ms: Latency,
    pub peak_rss_bytes: Option<u64>,
    #[serde(flatten)]
    pub query: RepoQuerySummary,
}

/// One token-usage metric's comparison against a saved baseline.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TokenComparison {
    pub metric: String,
    pub baseline_tokens: u64,
    pub current_tokens: u64,
    pub change_pct: f64,
    pub regressed: bool,
    pub waived: bool,
}

/// One metric's comparison against a saved baseline.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricComparison {
    pub metric: String,
    pub baseline_p95_ms: f64,
    pub current_p95_ms: f64,
    pub change_pct: f64,
    /// True when the raw p95 exceeded the configured regression threshold.
    pub regressed: bool,
    /// True when a matching `METRIC=REASON` waiver suppressed the failure.
    pub waived: bool,
}

/// Explicitly documented permission for one metric to regress.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RegressionWaiver {
    pub metric: String,
    pub reason: String,
}

/// P95 regression gate result against a saved baseline.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BaselineComparison {
    pub baseline_schema_version: u32,
    pub max_regression_pct: f64,
    pub metrics: Vec<MetricComparison>,
    pub token_comparisons: Vec<TokenComparison>,
    pub waivers: Vec<RegressionWaiver>,
    /// Regressed metrics without a waiver; empty means the gate passed.
    pub failed_metrics: Vec<String>,
    pub passed: bool,
}

/// One benchmark run.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BenchReport {
    pub schema_version: u32,
    pub workload_id: String,
    pub hook_batch_files: [usize; 3],
    pub fixture_files: usize,
    pub functions_per_file: usize,
    pub iterations: usize,
    pub warmup: usize,
    pub chunk_size: usize,
    pub graph_nodes: usize,
    pub graph_edges: usize,
    pub store_bytes: u64,
    pub peak_rss_bytes: Option<u64>,
    pub isolated_peak_rss: IsolatedPeakRss,
    pub encoding: EncodingReport,

    // F8 hook workload (fixed same-symbol content alternation, no graph growth).
    pub hook_1_file_ms: Latency,
    pub hook_10_files_ms: Latency,
    pub hook_100_files_ms: Latency,
    pub hook_graph_stable: bool,

    // F5 read-only store-backed query path and lazy open vs eager graph load.
    pub query_neighborhood_ms: Latency,
    pub query_impact_ms: Latency,
    pub query_overview_ms: Latency,
    pub query_store_backed: bool,
    pub query_graph_loaded_after: bool,
    pub cold_open_ms: Latency,
    pub cold_query_ms: Latency,
    pub eager_open_ms: Latency,
    pub query_store_equivalence: bool,

    // F2 streaming export vs materialized report export.
    pub export_json_ms: Latency,
    pub export_materialized_json_ms: Latency,
    pub export_bytes: u64,
    pub export_sha256: String,
    pub export_bytes_equal: bool,

    // F7 parse cache across sides/commits.
    pub parse_cache_uncached_ms: Latency,
    pub parse_cache_cached_ms: Latency,
    pub parse_cache_hits: usize,
    pub parse_cache_misses: usize,
    pub parse_cache_equivalence: bool,

    // F1 persistent file/edge indices vs full scans.
    pub f1_node_lookup_ms: Latency,
    pub f1_node_scan_ms: Latency,
    pub f1_node_speedup: f64,
    pub f1_nodes_equivalent: bool,
    pub f1_edge_lookup_ms: Latency,
    pub f1_edge_scan_ms: Latency,
    pub f1_edge_speedup: f64,
    pub f1_edges_equivalent: bool,
    pub f1_store_verified: bool,

    // F3 chunked full rebuild vs one batch.
    pub f3_rebuild_chunked_ms: Latency,
    pub f3_rebuild_single_ms: Latency,
    pub f3_graph_equal: bool,

    // F4 bounded, resumable multi-chunk catch-up to a commit gap.
    pub f4_catchup_ms: Latency,
    pub f4_catchup_invocations: usize,
    pub f4_changed_files: usize,
    pub f4_graph_equal: bool,
    pub f4_manifest_equal: bool,

    // Merge pre-check.
    pub merge_precheck_ms: Latency,

    // Combined latency + token usage across store-backed query tasks & formats.
    pub token_queries: TokenBenchSummary,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparison: Option<BaselineComparison>,
}

/// Run the benchmark and print either text or JSON.
pub fn run_bench(options: BenchOptions) -> Result<()> {
    let options = normalize_options(options);
    if options.worker.is_some() {
        let spec = spec_from_options(&options)?;
        // Worker processes always capture their own peak RSS.
        let output = execute_worker(&spec, true)?;
        println!("{}", serde_json::to_string(&output)?);
        return Ok(());
    }

    if let Some(repo) = options.repo.clone() {
        let report = run_repo_bench_report(&options, &repo)?;
        if options.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            print_repo_report(&report);
        }
        return Ok(());
    }

    let baseline = read_baseline(&options)?;
    let mut report = run_bench_report_with_options(&options)?;
    if let Some(reference) = &baseline {
        report.comparison = Some(compare_baseline(
            reference,
            &report,
            options.max_regression_pct,
            &options.waive,
        )?);
    }

    if options.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_report(&report);
    }

    if let Some(comparison) = &report.comparison
        && !comparison.passed
    {
        bail!(
            "benchmark regression gate failed ({:.1}% p95 threshold): {}",
            comparison.max_regression_pct,
            comparison.failed_metrics.join(", ")
        );
    }

    if let Some(path) = &options.save_baseline {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer_pretty(&mut tmp, &report)?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)
            .with_context(|| format!("publishing baseline {}", path.display()))?;
    }
    Ok(())
}

fn read_baseline(options: &BenchOptions) -> Result<Option<serde_json::Value>> {
    let Some(path) = &options.baseline else {
        return Ok(None);
    };
    if let Some(output) = &options.save_baseline
        && output.try_exists()?
        && same_file::is_same_file(path, output)?
    {
        bail!("--baseline and --save-baseline refer to the same file");
    }
    let reference = serde_json::from_slice(
        &fs::read(path).with_context(|| format!("reading baseline {}", path.display()))?,
    )?;
    validate_correctness(&reference).context("invalid benchmark baseline")?;
    Ok(Some(reference))
}

/// Collect a benchmark report without printing it or comparing a baseline.
///
/// The repository path is intentionally unnecessary: the fixture lives under
/// the system temporary directory and is removed before returning.
#[allow(dead_code)]
pub fn run_bench_report(iterations: usize) -> Result<BenchReport> {
    let options = normalize_options(BenchOptions {
        iterations,
        isolate_memory: false,
        ..BenchOptions::default()
    });
    run_bench_report_with_options(&options)
}

fn normalize_options(mut options: BenchOptions) -> BenchOptions {
    options.iterations = options.iterations.clamp(1, MAX_ITERATIONS);
    options.files = options.files.clamp(1, MAX_FILES);
    options.functions = options.functions.clamp(1, MAX_FUNCTIONS);
    options.warmup = options.warmup.min(MAX_ITERATIONS);
    options.chunk_size = options.chunk_size.max(1);
    if !options.max_regression_pct.is_finite() || options.max_regression_pct < 0.0 {
        options.max_regression_pct = 5.0;
    }
    options
}

fn run_bench_report_with_options(options: &BenchOptions) -> Result<BenchReport> {
    let options = normalize_options(options.clone());
    let files = options.files;
    let functions = options.functions;

    let root = tempfile::tempdir()?;
    let source_repo = root.path().join("source");
    fs::create_dir_all(&source_repo)?;
    kg::testing::write_repository(
        &source_repo,
        &kg::testing::SyntheticConfig::rust(files, functions),
    )?;

    let prepared_store = root.path().join("prepared-store");
    let (graph_nodes, graph_edges, store_bytes, encoding) =
        prepare_store(&source_repo, &prepared_store, files, options.chunk_size)?;

    let merge_fixture = MergeFixture::new(files, functions)?;
    let catch_up_fixture = CatchUpFixture::new(files, functions)?;

    let hook = run_workload(
        &options,
        WorkloadSpec {
            name: "hook".to_string(),
            files,
            functions,
            iterations: options.iterations,
            warmup: options.warmup,
            chunk_size: options.chunk_size,
            repo: Some(source_repo.clone()),
            store: Some(prepared_store.clone()),
            base: None,
            ours: None,
            theirs: None,
            target: None,
        },
    )?;

    let query = run_workload(
        &options,
        WorkloadSpec {
            name: "query".to_string(),
            files,
            functions,
            iterations: options.iterations,
            warmup: options.warmup,
            chunk_size: options.chunk_size,
            repo: Some(source_repo.clone()),
            store: Some(prepared_store.clone()),
            base: None,
            ours: None,
            theirs: None,
            target: None,
        },
    )?;

    let eager_open = run_workload(
        &options,
        WorkloadSpec {
            name: "eager_open".to_string(),
            files,
            functions,
            iterations: options.iterations,
            warmup: options.warmup,
            chunk_size: options.chunk_size,
            repo: Some(source_repo.clone()),
            store: Some(prepared_store.clone()),
            base: None,
            ours: None,
            theirs: None,
            target: None,
        },
    )?;

    let export_stream = run_workload(
        &options,
        WorkloadSpec {
            name: "export_stream".to_string(),
            files,
            functions,
            iterations: options.iterations,
            warmup: options.warmup,
            chunk_size: options.chunk_size,
            repo: Some(source_repo.clone()),
            store: Some(prepared_store.clone()),
            base: None,
            ours: None,
            theirs: None,
            target: None,
        },
    )?;

    let export_materialized = run_workload(
        &options,
        WorkloadSpec {
            name: "export_materialized".to_string(),
            files,
            functions,
            iterations: options.iterations,
            warmup: options.warmup,
            chunk_size: options.chunk_size,
            repo: Some(source_repo.clone()),
            store: Some(prepared_store.clone()),
            base: None,
            ours: None,
            theirs: None,
            target: None,
        },
    )?;

    let f1 = run_workload(
        &options,
        WorkloadSpec {
            name: "f1_index".to_string(),
            files,
            functions,
            iterations: options.iterations,
            warmup: options.warmup,
            chunk_size: options.chunk_size,
            repo: Some(source_repo.clone()),
            store: Some(prepared_store.clone()),
            base: None,
            ours: None,
            theirs: None,
            target: None,
        },
    )?;

    let rebuild_chunked = run_workload(
        &options,
        WorkloadSpec {
            name: "rebuild".to_string(),
            files,
            functions,
            iterations: options.iterations,
            warmup: options.warmup,
            chunk_size: options.chunk_size,
            repo: Some(source_repo.clone()),
            store: None,
            base: None,
            ours: None,
            theirs: None,
            target: None,
        },
    )?;
    let rebuild_single = run_workload(
        &options,
        WorkloadSpec {
            name: "rebuild".to_string(),
            files,
            functions,
            iterations: options.iterations,
            warmup: options.warmup,
            chunk_size: files.max(1),
            repo: Some(source_repo.clone()),
            store: None,
            base: None,
            ours: None,
            theirs: None,
            target: None,
        },
    )?;

    let merge = run_workload(
        &options,
        WorkloadSpec {
            name: "merge".to_string(),
            files,
            functions,
            iterations: options.iterations,
            warmup: options.warmup,
            chunk_size: options.chunk_size,
            repo: Some(merge_fixture.dir.path().to_path_buf()),
            store: None,
            base: Some(merge_fixture.base.clone()),
            ours: Some(merge_fixture.ours.clone()),
            theirs: Some(merge_fixture.theirs.clone()),
            target: None,
        },
    )?;

    let f4 = run_workload(
        &options,
        WorkloadSpec {
            name: "f4_catchup".to_string(),
            files,
            functions,
            iterations: options.iterations,
            warmup: options.warmup,
            chunk_size: options.chunk_size,
            repo: Some(catch_up_fixture.dir.path().to_path_buf()),
            store: Some(catch_up_fixture.store_dir.clone()),
            base: None,
            ours: None,
            theirs: None,
            target: Some(catch_up_fixture.target.clone()),
        },
    )?;

    let parse_cache =
        benchmark_parse_cache(&source_repo, files, options.iterations, options.warmup)?;

    let token_bench = run_workload(
        &options,
        WorkloadSpec {
            name: "token_bench".to_string(),
            files,
            functions,
            iterations: options.iterations,
            warmup: options.warmup,
            chunk_size: options.chunk_size,
            repo: Some(source_repo.clone()),
            store: Some(prepared_store.clone()),
            base: None,
            ours: None,
            theirs: None,
            target: None,
        },
    )?;
    let token_queries: TokenBenchSummary =
        serde_json::from_str(&token_bench.text("token_summary_json")?)
            .context("parsing token_bench summary JSON")?;

    let hook1 = hook.latency("hook_1_file_ms")?;
    let hook10 = hook.latency("hook_10_files_ms")?;
    let hook100 = hook.latency("hook_100_files_ms")?;
    let hook_graph_stable = hook.flag("hook_graph_stable")?;

    let query_neighborhood = query.latency("query_neighborhood_ms")?;
    let query_impact = query.latency("query_impact_ms")?;
    let query_overview = query.latency("query_overview_ms")?;
    let cold_open = query.latency("cold_open_ms")?;
    let cold_query = query.latency("cold_query_ms")?;
    let eager_open_latency = eager_open.latency("eager_open_ms")?;
    let query_store_backed = query.flag("query_store_backed")?;
    let query_graph_loaded_after = query.flag("query_graph_loaded_after")?;
    let query_store_equivalence = query.flag("query_store_equivalence")?;

    let export_stream_latency = export_stream.latency("export_json_ms")?;
    let export_materialized_latency = export_materialized.latency("export_materialized_json_ms")?;
    let stream_sha = export_stream.text("export_sha256")?;
    let materialized_sha = export_materialized.text("export_sha256")?;
    let stream_bytes = export_stream.number("export_bytes")?;
    let materialized_bytes = export_materialized.number("export_bytes")?;
    let export_bytes_equal = !stream_sha.is_empty()
        && stream_sha == materialized_sha
        && stream_bytes == materialized_bytes;

    let f1_node_lookup = f1.latency("f1_node_lookup_ms")?;
    let f1_node_scan = f1.latency("f1_node_scan_ms")?;
    let f1_edge_lookup = f1.latency("f1_edge_lookup_ms")?;
    let f1_edge_scan = f1.latency("f1_edge_scan_ms")?;

    let chunked_digest = rebuild_chunked.text("graph_digest")?;
    let single_digest = rebuild_single.text("graph_digest")?;
    let f3_rebuild_chunked = rebuild_chunked.latency("f3_rebuild_chunked_ms")?;
    let f3_rebuild_single = rebuild_single.latency("f3_rebuild_chunked_ms")?;
    let f3_graph_equal = !chunked_digest.is_empty()
        && chunked_digest == single_digest
        && rebuild_chunked.flag("verified")?
        && rebuild_single.flag("verified")?
        && rebuild_chunked.number("nodes")? == rebuild_single.number("nodes")?
        && rebuild_chunked.number("edges")? == rebuild_single.number("edges")?
        && rebuild_chunked.number("files")? == rebuild_single.number("files")?;

    let merge_precheck = merge.latency("merge_precheck_ms")?;

    let f4_catchup = f4.latency("f4_catchup_ms")?;
    let f4_catchup_invocations = f4.number("f4_catchup_invocations")? as usize;
    let f4_changed_files = catch_up_fixture.changed_files;
    let f4_graph_equal = f4.flag("f4_graph_equal")? && f4.flag("verified")?;

    let isolated_peak_rss = IsolatedPeakRss {
        hook: hook.peak_rss_bytes,
        query_store: query.peak_rss_bytes,
        query_eager: eager_open.peak_rss_bytes,
        export_stream: export_stream.peak_rss_bytes,
        export_materialized: export_materialized.peak_rss_bytes,
        f1_indices: f1.peak_rss_bytes,
        rebuild_chunked: rebuild_chunked.peak_rss_bytes,
        rebuild_single: rebuild_single.peak_rss_bytes,
        f4_catchup: f4.peak_rss_bytes,
        merge_precheck: merge.peak_rss_bytes,
        token_queries: token_bench.peak_rss_bytes,
    };

    let report = BenchReport {
        schema_version: BENCH_SCHEMA_VERSION,
        workload_id: format!(
            "synthetic-v4:{files}x{functions}:chunk{}:samples{}:warmup{}:isolated{}",
            options.chunk_size, options.iterations, options.warmup, options.isolate_memory
        ),
        hook_batch_files: [1, files.min(10), files.min(100)],
        fixture_files: files,
        functions_per_file: functions,
        iterations: options.iterations,
        warmup: options.warmup,
        chunk_size: options.chunk_size,
        graph_nodes,
        graph_edges,
        store_bytes,
        peak_rss_bytes: peak_rss_bytes(),
        isolated_peak_rss,
        encoding,
        hook_1_file_ms: hook1,
        hook_10_files_ms: hook10,
        hook_100_files_ms: hook100,
        hook_graph_stable,
        query_neighborhood_ms: query_neighborhood,
        query_impact_ms: query_impact,
        query_overview_ms: query_overview,
        query_store_backed,
        query_graph_loaded_after,
        cold_open_ms: cold_open,
        cold_query_ms: cold_query,
        eager_open_ms: eager_open_latency,
        query_store_equivalence,
        export_json_ms: export_stream_latency,
        export_materialized_json_ms: export_materialized_latency,
        export_bytes: stream_bytes,
        export_sha256: stream_sha,
        export_bytes_equal,
        parse_cache_uncached_ms: parse_cache.uncached,
        parse_cache_cached_ms: parse_cache.cached,
        parse_cache_hits: parse_cache.hits,
        parse_cache_misses: parse_cache.misses,
        parse_cache_equivalence: parse_cache.equivalent,
        f1_node_lookup_ms: f1_node_lookup,
        f1_node_scan_ms: f1_node_scan,
        f1_node_speedup: speedup(&f1_node_lookup, &f1_node_scan),
        f1_nodes_equivalent: f1.flag("f1_nodes_equivalent")?,
        f1_edge_lookup_ms: f1_edge_lookup,
        f1_edge_scan_ms: f1_edge_scan,
        f1_edge_speedup: speedup(&f1_edge_lookup, &f1_edge_scan),
        f1_edges_equivalent: f1.flag("f1_edges_equivalent")?,
        f1_store_verified: f1.flag("f1_store_verified")?,
        f3_rebuild_chunked_ms: f3_rebuild_chunked,
        f3_rebuild_single_ms: f3_rebuild_single,
        f3_graph_equal,
        f4_catchup_ms: f4_catchup,
        f4_catchup_invocations,
        f4_changed_files,
        f4_graph_equal,
        f4_manifest_equal: f4.flag("f4_manifest_equal")?,
        merge_precheck_ms: merge_precheck,
        token_queries,
        comparison: None,
    };
    validate_correctness(&serde_json::to_value(&report)?)?;
    Ok(report)
}

fn repo_engine_config(store_dir: &Path, chunk_size: usize) -> EngineConfig {
    let mut config = KgConfig::default().engine_config();
    config.store_dir = store_dir.to_path_buf();
    config.rebuild_chunk_size = chunk_size.max(1);
    config
}

fn run_repo_bench_report(options: &BenchOptions, repo_path: &Path) -> Result<RepoBenchReport> {
    if options.baseline.is_some() || options.save_baseline.is_some() {
        bail!("--baseline and --save-baseline are only supported for the synthetic benchmark");
    }
    if !options.waive.is_empty() {
        bail!("--waive is only supported together with --baseline");
    }
    let options = normalize_options(options.clone());
    let repo_path = repo_path
        .canonicalize()
        .with_context(|| format!("resolving repository path {}", repo_path.display()))?;
    if !repo_path.is_dir() {
        bail!(
            "benchmark repository is not a directory: {}",
            repo_path.display()
        );
    }

    let root = tempfile::tempdir()?;
    let store_dir = root.path().join("prepared-store");
    let config = repo_engine_config(&store_dir, options.chunk_size);
    let mut engine = Engine::open_with_config(&repo_path, config.clone())?;
    let index_report = engine.index_repository()?;
    let repo_name = engine.repo_name().to_string();
    let stats = engine.graph()?.stats();
    let verify = engine.store().verify()?;
    drop(engine);
    let store_bytes = fs::metadata(store_dir.join(kg::DEFAULT_GRAPH_FILE))?.len();
    let store_verified =
        verify.nodes == stats.total_nodes && verify.edges == stats.total_edges && verify.files > 0;

    let registry = LanguageRegistry::new()?;
    let discovery = kg::DiscoveryOptions {
        use_ignore: config.use_ignore,
        extra_skipped_paths: Vec::new(),
        ignore_filenames: config.ignore_filenames.clone(),
    };
    let source_files = kg::discover_source_files_with_options(&repo_path, &registry, &discovery)?;
    let mut repo_raw_bytes = 0u64;
    for rel in &source_files {
        repo_raw_bytes += fs::metadata(repo_path.join(rel))
            .with_context(|| format!("reading metadata for source file {rel}"))?
            .len();
    }
    let repo_raw_tokens = kg::query::estimate_tokens(repo_raw_bytes as usize) as u64;
    let source_file_count = source_files.len();
    let indexed_files = index_report.files_indexed;
    let source_files_match = source_file_count == indexed_files;

    let index_iterations = options.iterations;
    let index_warmup = options.warmup;
    let index_repository_ms = measure_repeated(index_iterations, index_warmup, 1, |_| {
        let temporary = tempfile::tempdir()?;
        let config = repo_engine_config(temporary.path(), options.chunk_size);
        let mut engine = Engine::open_with_config(&repo_path, config)?;
        let report = engine.index_repository()?;
        std::hint::black_box((
            report.files_indexed,
            report.nodes_written,
            report.edges_written,
        ));
        Ok(())
    })?;

    let worker = run_workload(
        &options,
        WorkloadSpec {
            name: "repo_bench".to_string(),
            files: options.files,
            functions: options.functions,
            iterations: options.iterations,
            warmup: options.warmup,
            chunk_size: options.chunk_size,
            repo: Some(repo_path.clone()),
            store: Some(store_dir),
            base: None,
            ours: None,
            theirs: None,
            target: None,
        },
    )?;
    let query: RepoQuerySummary = serde_json::from_str(&worker.text("repo_summary_json")?)
        .context("parsing repo_bench summary JSON")?;

    Ok(RepoBenchReport {
        schema_version: REPO_BENCH_SCHEMA_VERSION,
        repo_path: repo_path.display().to_string(),
        repo_name,
        iterations: options.iterations,
        warmup: options.warmup,
        chunk_size: options.chunk_size,
        source_files: source_file_count,
        indexed_files,
        source_files_match,
        repo_raw_bytes,
        repo_raw_tokens,
        graph_nodes: stats.total_nodes,
        graph_edges: stats.total_edges,
        store_bytes,
        store_verified,
        index_repository_ms,
        peak_rss_bytes: worker.peak_rss_bytes,
        query,
    })
}

fn prepare_store(
    source_repo: &Path,
    store_dir: &Path,
    files: usize,
    chunk_size: usize,
) -> Result<(usize, usize, u64, EncodingReport)> {
    let config = bench_engine_config(store_dir, chunk_size);
    let mut engine = Engine::open_with_config(source_repo, config)?;
    let index_report = engine.index_repository()?;
    if index_report.files_indexed != files {
        bail!(
            "benchmark fixture indexed {} of {files} files",
            index_report.files_indexed
        );
    }
    let stats = engine.graph()?.stats();
    let verify = engine.store().verify()?;
    let encoding_stats = engine.store().encoding_stats()?;
    drop(engine);

    let store_bytes = fs::metadata(store_dir.join(kg::DEFAULT_GRAPH_FILE))?.len();
    let encoding = EncodingReport {
        node_records: encoding_stats.node_records,
        edge_records: encoding_stats.edge_records,
        file_index_records: encoding_stats.file_index_records,
        raw_bytes: encoding_stats.raw_bytes,
        encoded_bytes: encoding_stats.encoded_bytes,
        compressed_records: encoding_stats.compressed_records,
        ratio: encoding_stats.compression_ratio(),
        bytes_saved: encoding_stats
            .raw_bytes
            .saturating_sub(encoding_stats.encoded_bytes),
        file_indices_present: encoding_stats.file_index_records > 0,
        verified: verify.nodes == encoding_stats.node_records
            && verify.edges == encoding_stats.edge_records
            && encoding_stats.file_index_records > 0,
    };
    Ok((stats.total_nodes, stats.total_edges, store_bytes, encoding))
}

fn bench_engine_config(store_dir: &Path, chunk_size: usize) -> EngineConfig {
    EngineConfig {
        store_dir: store_dir.to_path_buf(),
        repo_name: Some(BENCH_REPO_NAME.to_string()),
        rebuild_chunk_size: chunk_size.max(1),
        ..EngineConfig::default()
    }
}

fn fixture_paths(files: usize) -> Vec<String> {
    (0..files)
        .map(|index| format!("src/rust/mod_{index}.rs"))
        .collect()
}

fn run_workload(options: &BenchOptions, spec: WorkloadSpec) -> Result<WorkerOutput> {
    let spec = normalize_spec(spec);
    if options.isolate_memory {
        spawn_worker(&spec)
    } else {
        execute_worker(&spec, false)
    }
}

fn normalize_spec(mut spec: WorkloadSpec) -> WorkloadSpec {
    spec.iterations = spec.iterations.clamp(1, MAX_ITERATIONS);
    spec.warmup = spec.warmup.min(MAX_ITERATIONS);
    spec.chunk_size = spec.chunk_size.max(1);
    spec
}

fn spec_from_options(options: &BenchOptions) -> Result<WorkloadSpec> {
    let worker = options
        .worker
        .clone()
        .ok_or_else(|| anyhow!("missing hidden worker workload name"))?;
    Ok(normalize_spec(WorkloadSpec {
        name: worker,
        files: options.files,
        functions: options.functions,
        iterations: options.iterations,
        warmup: options.warmup,
        chunk_size: options.chunk_size,
        repo: options.worker_repo.clone(),
        store: options.worker_store.clone(),
        base: options.worker_base.clone(),
        ours: options.worker_ours.clone(),
        theirs: options.worker_theirs.clone(),
        target: options.worker_target.clone(),
    }))
}

fn spawn_worker(spec: &WorkloadSpec) -> Result<WorkerOutput> {
    let executable = std::env::current_exe()
        .context("resolving the current rusty executable for isolated benchmark workers")?;
    let mut command = Command::new(executable);
    command
        .arg("graph")
        .arg("bench")
        .arg("--worker")
        .arg(&spec.name)
        .arg("--files")
        .arg(spec.files.to_string())
        .arg("--functions")
        .arg(spec.functions.to_string())
        .arg("--iterations")
        .arg(spec.iterations.to_string())
        .arg("--warmup")
        .arg(spec.warmup.to_string())
        .arg("--chunk-size")
        .arg(spec.chunk_size.to_string());
    if let Some(repo) = &spec.repo {
        command.arg("--worker-repo").arg(repo);
    }
    if let Some(store) = &spec.store {
        command.arg("--worker-store").arg(store);
    }
    if let Some(base) = &spec.base {
        command.arg("--worker-base").arg(base);
    }
    if let Some(ours) = &spec.ours {
        command.arg("--worker-ours").arg(ours);
    }
    if let Some(theirs) = &spec.theirs {
        command.arg("--worker-theirs").arg(theirs);
    }
    if let Some(target) = &spec.target {
        command.arg("--worker-target").arg(target);
    }

    let output = command
        .output()
        .with_context(|| format!("spawning isolated worker '{}'", spec.name))?;
    if !output.status.success() {
        bail!(
            "benchmark worker '{}' failed (exit {}):\nstdout: {}\nstderr: {}",
            spec.name,
            output
                .status
                .code()
                .map(|code| code.to_string())
                .unwrap_or_else(|| "-".to_string()),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
    serde_json::from_slice::<WorkerOutput>(&output.stdout)
        .with_context(|| format!("parsing isolated worker '{}' output", spec.name))
}

#[derive(Debug, Clone)]
struct WorkloadSpec {
    name: String,
    files: usize,
    functions: usize,
    iterations: usize,
    warmup: usize,
    chunk_size: usize,
    repo: Option<PathBuf>,
    store: Option<PathBuf>,
    base: Option<String>,
    ours: Option<String>,
    theirs: Option<String>,
    target: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkerOutput {
    workload: String,
    peak_rss_bytes: Option<u64>,
    latencies: BTreeMap<String, Latency>,
    flags: BTreeMap<String, bool>,
    numbers: BTreeMap<String, u64>,
    texts: BTreeMap<String, String>,
}

impl WorkerOutput {
    fn new(workload: &str) -> Self {
        Self {
            workload: workload.to_string(),
            peak_rss_bytes: None,
            latencies: BTreeMap::new(),
            flags: BTreeMap::new(),
            numbers: BTreeMap::new(),
            texts: BTreeMap::new(),
        }
    }

    fn set_latency(&mut self, key: &str, value: Latency) {
        self.latencies.insert(key.to_string(), value);
    }

    fn set_flag(&mut self, key: &str, value: bool) {
        self.flags.insert(key.to_string(), value);
    }

    fn set_number(&mut self, key: &str, value: u64) {
        self.numbers.insert(key.to_string(), value);
    }

    fn set_text(&mut self, key: &str, value: String) {
        self.texts.insert(key.to_string(), value);
    }

    fn latency(&self, key: &str) -> Result<Latency> {
        self.latencies
            .get(key)
            .copied()
            .ok_or_else(|| anyhow!("benchmark worker '{}' did not emit {key}", self.workload))
    }

    fn flag(&self, key: &str) -> Result<bool> {
        self.flags.get(key).copied().ok_or_else(|| {
            anyhow!(
                "benchmark worker '{}' did not emit flag {key}",
                self.workload
            )
        })
    }

    fn number(&self, key: &str) -> Result<u64> {
        self.numbers.get(key).copied().ok_or_else(|| {
            anyhow!(
                "benchmark worker '{}' did not emit number {key}",
                self.workload
            )
        })
    }

    fn text(&self, key: &str) -> Result<String> {
        self.texts.get(key).cloned().ok_or_else(|| {
            anyhow!(
                "benchmark worker '{}' did not emit text {key}",
                self.workload
            )
        })
    }
}

fn execute_worker(spec: &WorkloadSpec, capture_peak: bool) -> Result<WorkerOutput> {
    match spec.name.as_str() {
        "hook" => worker_hook(spec, capture_peak),
        "query" => worker_query(spec, capture_peak),
        "eager_open" => worker_eager_open(spec, capture_peak),
        "export_stream" => worker_export(spec, capture_peak, true),
        "export_materialized" => worker_export(spec, capture_peak, false),
        "f1_index" => worker_f1_index(spec, capture_peak),
        "rebuild" => worker_rebuild(spec, capture_peak),
        "f4_catchup" => worker_f4_catchup(spec, capture_peak),
        "merge" => worker_merge(spec, capture_peak),
        "token_bench" => worker_token_bench(spec, capture_peak),
        "repo_bench" => worker_repo_bench(spec, capture_peak),
        other => bail!("unknown benchmark worker workload '{other}'"),
    }
}

fn required_repo(spec: &WorkloadSpec) -> Result<&Path> {
    spec.repo
        .as_deref()
        .ok_or_else(|| anyhow!("worker '{}' requires --worker-repo", spec.name))
}

fn required_store(spec: &WorkloadSpec) -> Result<&Path> {
    spec.store
        .as_deref()
        .ok_or_else(|| anyhow!("worker '{}' requires --worker-store", spec.name))
}

fn worker_hook(spec: &WorkloadSpec, capture_peak: bool) -> Result<WorkerOutput> {
    let repo = required_repo(spec)?;
    let prepared_store = required_store(spec)?;

    // Preserve the prepared store for read-only workloads by copying it into a
    // private temporary directory before the writer engine opens it.
    let store_dir = tempfile::tempdir()?;
    fs::copy(
        prepared_store.join(kg::DEFAULT_GRAPH_FILE),
        store_dir.path().join(kg::DEFAULT_GRAPH_FILE),
    )?;
    let config = bench_engine_config(store_dir.path(), spec.chunk_size);
    let mut engine = Engine::open_with_config(repo, config)?;

    let paths = fixture_paths(spec.files);
    let variants = hook_variants(repo, &paths)?;
    let initial = engine.graph()?.stats();

    let mut output = WorkerOutput::new("hook");
    let mut phase = 0;
    for (batch_size, metric) in [
        (1usize, "hook_1_file_ms"),
        (10usize, "hook_10_files_ms"),
        (100usize, "hook_100_files_ms"),
    ] {
        let latency = measure_hook_batch(
            &mut engine,
            &paths,
            &variants,
            batch_size,
            phase,
            spec.iterations,
            spec.warmup,
        )?;
        output.set_latency(metric, latency);
        phase += spec.iterations + spec.warmup;
    }

    let final_stats = engine.graph()?.stats();
    let stable = final_stats.total_nodes == initial.total_nodes
        && final_stats.total_edges == initial.total_edges
        && final_stats.total_files == initial.total_files
        && engine.store().verify().is_ok();
    output.set_flag("hook_graph_stable", stable);
    if capture_peak {
        output.peak_rss_bytes = peak_rss_bytes();
    }
    Ok(output)
}

fn hook_variants(repo: &Path, paths: &[String]) -> Result<Vec<(String, String)>> {
    paths
        .iter()
        .map(|path| {
            let base = fs::read_to_string(repo.join(path))
                .with_context(|| format!("reading fixture source {path}"))?;
            Ok((
                hook_variant_source(&base, "1"),
                hook_variant_source(&base, "2"),
            ))
        })
        .collect()
}

fn hook_variant_source(base: &str, revision: &str) -> String {
    let replacement = format!("    {revision}\n");
    let changed = base.replace("    0\n", &replacement);
    if changed != base {
        changed
    } else {
        format!("{base}\n// bench variant {revision}\n")
    }
}

fn measure_hook_batch(
    engine: &mut Engine,
    paths: &[String],
    variants: &[(String, String)],
    batch_size: usize,
    phase: usize,
    iterations: usize,
    warmup: usize,
) -> Result<Latency> {
    let batch_size = batch_size.min(paths.len()).max(1);
    let indices: Vec<usize> = (0..batch_size).collect();

    measure_repeated(iterations, warmup, 1, |step| {
        let changes: Vec<FileChange> = indices
            .iter()
            .map(|&index| {
                let (variant_a, variant_b) = &variants[index];
                let content = if (phase + step + index) % 2 == 0 {
                    variant_a.clone()
                } else {
                    variant_b.clone()
                };
                FileChange::modified_with_content(paths[index].clone(), content)
            })
            .collect();
        let request = HookRequest::new(VcsKind::Rusty, HookEvent::Manual).with_changes(changes);
        let report = engine.run_hook(&request)?;
        if !report.failures.is_empty() {
            bail!(
                "benchmark hook failed for {} file(s): {}",
                report.failures.len(),
                report.failures[0].message
            );
        }
        if report.updated != batch_size {
            bail!(
                "benchmark hook updated {} of {batch_size} files",
                report.updated
            );
        }
        Ok(())
    })
}

fn worker_query(spec: &WorkloadSpec, capture_peak: bool) -> Result<WorkerOutput> {
    let repo = required_repo(spec)?;
    let store = required_store(spec)?;
    let config = bench_engine_config(store, spec.chunk_size);
    let symbol = format!("fn_{}_0", spec.files / 2);

    let cold_open = measure_repeated(spec.iterations, spec.warmup, COLD_OPEN_BATCH, |_| {
        let engine = Engine::open_readonly(repo, config.clone())?;
        if engine.graph_loaded() {
            bail!("cold read-only open eagerly materialized the graph");
        }
        drop(engine);
        Ok(())
    })?;

    let cold_query = measure_repeated(spec.iterations, spec.warmup, 1, |_| {
        let engine = Engine::open_readonly(repo, config.clone())?;
        let query = engine.query();
        if !query.is_store_backed() {
            bail!("cold read-only query was not store-backed");
        }
        let report = query.neighborhood(&symbol, NeighborhoodOptions::default())?;
        std::hint::black_box(report);
        if engine.graph_loaded() {
            bail!("cold read-only query loaded the full graph");
        }
        Ok(())
    })?;

    let engine = Engine::open_readonly(repo, config)?;
    if engine.graph_loaded() {
        bail!("read-only query engine loaded the graph eagerly");
    }
    let store_backed = engine.query().is_store_backed();

    let query = engine.query();
    let query_neighborhood = measure_repeated(
        spec.iterations,
        spec.warmup,
        QUERY_NEIGHBORHOOD_BATCH,
        |_| {
            let report = query.neighborhood(&symbol, NeighborhoodOptions::default())?;
            std::hint::black_box(report);
            Ok(())
        },
    )?;
    let query_impact = measure_repeated(spec.iterations, spec.warmup, QUERY_IMPACT_BATCH, |_| {
        let report = query.blast_radius(&symbol, BlastRadiusOptions::default())?;
        std::hint::black_box(report);
        Ok(())
    })?;
    let query_overview =
        measure_repeated(spec.iterations, spec.warmup, QUERY_OVERVIEW_BATCH, |_| {
            let report = query.overview(OverviewOptions::default())?;
            std::hint::black_box(report);
            Ok(())
        })?;
    let graph_loaded_after = engine.graph_loaded();

    let store_neighborhood = query.neighborhood(&symbol, NeighborhoodOptions::default())?;
    let store_impact = query.blast_radius(&symbol, BlastRadiusOptions::default())?;
    let store_overview = query.overview(OverviewOptions::default())?;
    let store_neighborhood_json = render_json(&kg::QueryOutput::Neighborhood(&store_neighborhood));
    let store_impact_json = render_json(&kg::QueryOutput::Impact(&store_impact));
    let store_overview_json = render_json(&kg::QueryOutput::Overview(&store_overview));
    drop(query);

    // Capture the lazy-path peak before the equivalence check materializes the
    // full in-memory graph in this process.
    let lazy_peak_rss = if capture_peak { peak_rss_bytes() } else { None };

    let _graph = engine.graph()?;
    let memory_query = engine.query();
    if memory_query.is_store_backed() {
        bail!("query engine stayed store-backed after loading the graph");
    }
    let memory_neighborhood = memory_query.neighborhood(&symbol, NeighborhoodOptions::default())?;
    let memory_impact = memory_query.blast_radius(&symbol, BlastRadiusOptions::default())?;
    let memory_overview = memory_query.overview(OverviewOptions::default())?;
    let equivalence = store_neighborhood_json
        == render_json(&kg::QueryOutput::Neighborhood(&memory_neighborhood))
        && store_impact_json == render_json(&kg::QueryOutput::Impact(&memory_impact))
        && store_overview_json == render_json(&kg::QueryOutput::Overview(&memory_overview));

    let mut output = WorkerOutput::new("query");
    output.set_latency("query_neighborhood_ms", query_neighborhood);
    output.set_latency("query_impact_ms", query_impact);
    output.set_latency("query_overview_ms", query_overview);
    output.set_latency("cold_open_ms", cold_open);
    output.set_latency("cold_query_ms", cold_query);
    output.set_flag("query_store_backed", store_backed);
    output.set_flag("query_graph_loaded_after", graph_loaded_after);
    output.set_flag("query_store_equivalence", equivalence);
    output.peak_rss_bytes = lazy_peak_rss;
    Ok(output)
}

fn worker_eager_open(spec: &WorkloadSpec, capture_peak: bool) -> Result<WorkerOutput> {
    let repo = required_repo(spec)?;
    let store = required_store(spec)?;
    let config = bench_engine_config(store, spec.chunk_size);
    let latency = measure_repeated(spec.iterations, spec.warmup, 1, |_| {
        let engine = Engine::open_with_config(repo, config.clone())?;
        if !engine.graph_loaded() {
            bail!("eager writer open did not load the graph");
        }
        std::hint::black_box(engine.graph()?.node_count());
        Ok(())
    })?;
    let mut output = WorkerOutput::new("eager_open");
    output.set_latency("eager_open_ms", latency);
    if capture_peak {
        output.peak_rss_bytes = peak_rss_bytes();
    }
    Ok(output)
}

fn full_render_options() -> RenderOptions {
    RenderOptions {
        max_nodes: usize::MAX,
        max_bytes: usize::MAX,
        ..RenderOptions::default()
    }
}

fn render_json(output: &kg::QueryOutput<'_>) -> String {
    output.render(OutputFormat::Json, full_render_options())
}

#[derive(Default)]
struct CountingWriter {
    bytes: u64,
}

impl Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct HashingWriter {
    hasher: Sha256,
    bytes: u64,
}

impl HashingWriter {
    fn new() -> Self {
        Self {
            hasher: Sha256::new(),
            bytes: 0,
        }
    }

    fn finish(self) -> (String, u64) {
        (hex::encode(self.hasher.finalize()), self.bytes)
    }
}

impl Write for HashingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.hasher.update(buf);
        self.bytes += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn worker_export(spec: &WorkloadSpec, capture_peak: bool, streaming: bool) -> Result<WorkerOutput> {
    let repo = required_repo(spec)?;
    let store = required_store(spec)?;
    let config = bench_engine_config(store, spec.chunk_size);
    let engine = Engine::open_readonly(repo, config)?;
    let export_opts = ExportOptions::default();
    let render_opts = full_render_options();

    if streaming {
        let latency = measure_repeated(spec.iterations, spec.warmup, EXPORT_BATCH, |_| {
            let mut writer = CountingWriter::default();
            engine.export_to_writer(&export_opts, OutputFormat::Json, &render_opts, &mut writer)?;
            std::hint::black_box(writer.bytes);
            Ok(())
        })?;
        let mut writer = HashingWriter::new();
        engine.export_to_writer(&export_opts, OutputFormat::Json, &render_opts, &mut writer)?;
        let (sha256, bytes) = writer.finish();

        let mut output = WorkerOutput::new("export_stream");
        output.set_latency("export_json_ms", latency);
        output.set_number("export_bytes", bytes);
        output.set_text("export_sha256", sha256);
        if capture_peak {
            output.peak_rss_bytes = peak_rss_bytes();
        }
        Ok(output)
    } else {
        let latency = measure_repeated(spec.iterations, spec.warmup, EXPORT_BATCH, |_| {
            let report = engine.query().export(export_opts.clone())?;
            let text =
                kg::QueryOutput::Export(&report).render(OutputFormat::Json, render_opts.clone());
            std::hint::black_box(text.len());
            Ok(())
        })?;
        let report = engine.query().export(export_opts)?;
        let text = kg::QueryOutput::Export(&report).render(OutputFormat::Json, render_opts);
        let bytes = text.len() as u64;
        let sha256 = hex::encode(Sha256::digest(text.as_bytes()));

        let mut output = WorkerOutput::new("export_materialized");
        output.set_latency("export_materialized_json_ms", latency);
        output.set_number("export_bytes", bytes);
        output.set_text("export_sha256", sha256);
        if capture_peak {
            output.peak_rss_bytes = peak_rss_bytes();
        }
        Ok(output)
    }
}

fn worker_f1_index(spec: &WorkloadSpec, capture_peak: bool) -> Result<WorkerOutput> {
    let repo = required_repo(spec)?;
    let store_dir = required_store(spec)?;
    let config = bench_engine_config(store_dir, spec.chunk_size);
    let engine = Engine::open_readonly(repo, config)?;
    let store = engine.store();
    let store_verified = store.verify().is_ok();
    let paths = fixture_paths(spec.files);

    let selected_count = spec.files.min(8).max(1);
    let mut nodes_equivalent = true;
    let mut edges_equivalent = true;
    for index in 0..selected_count {
        let path = &paths[index * spec.files / selected_count];
        if indexed_node_uris(store, path)? != scan_node_uris(store, path)? {
            nodes_equivalent = false;
        }
        if indexed_edges(store, path)? != scan_edges(store, path)? {
            edges_equivalent = false;
        }
    }

    let target = paths[spec.files / 2].as_str();
    let node_lookup = measure_repeated(spec.iterations, spec.warmup, INDEXED_LOOKUP_BATCH, |_| {
        let nodes = store.nodes_for_file(target)?;
        std::hint::black_box(nodes.len());
        Ok(())
    })?;
    let node_scan = measure_repeated(spec.iterations, spec.warmup, SCAN_LOOKUP_BATCH, |_| {
        let mut count = 0usize;
        store.for_each_node(|node| {
            if node.file_path() == target {
                count += 1;
            }
            Ok(true)
        })?;
        std::hint::black_box(count);
        Ok(())
    })?;
    let edge_lookup = measure_repeated(spec.iterations, spec.warmup, INDEXED_LOOKUP_BATCH, |_| {
        let edges = store.edges_touching_file(target)?;
        std::hint::black_box(edges.len());
        Ok(())
    })?;
    let edge_scan = measure_repeated(spec.iterations, spec.warmup, SCAN_LOOKUP_BATCH, |_| {
        let mut count = 0usize;
        store.for_each_edge_ordered(|edge| {
            let source_touches = edge.source_uri().file_path().ok().as_deref() == Some(target);
            let target_touches = edge.target_uri().file_path().ok().as_deref() == Some(target);
            if source_touches || target_touches {
                count += 1;
            }
            Ok(true)
        })?;
        std::hint::black_box(count);
        Ok(())
    })?;

    let mut output = WorkerOutput::new("f1_index");
    output.set_latency("f1_node_lookup_ms", node_lookup);
    output.set_latency("f1_node_scan_ms", node_scan);
    output.set_latency("f1_edge_lookup_ms", edge_lookup);
    output.set_latency("f1_edge_scan_ms", edge_scan);
    output.set_flag("f1_nodes_equivalent", nodes_equivalent);
    output.set_flag("f1_edges_equivalent", edges_equivalent);
    output.set_flag("f1_store_verified", store_verified);
    if capture_peak {
        output.peak_rss_bytes = peak_rss_bytes();
    }
    Ok(output)
}

fn indexed_node_uris(store: &kg::GraphStore, file_path: &str) -> Result<Vec<String>> {
    let mut uris: Vec<String> = store
        .nodes_for_file(file_path)?
        .into_iter()
        .map(|node| node.uri().as_str().to_string())
        .collect();
    uris.sort();
    Ok(uris)
}

fn scan_node_uris(store: &kg::GraphStore, file_path: &str) -> Result<Vec<String>> {
    let mut uris = Vec::new();
    store.for_each_node(|node| {
        if node.file_path() == file_path {
            uris.push(node.uri().as_str().to_string());
        }
        Ok(true)
    })?;
    uris.sort();
    Ok(uris)
}

fn edge_identity(edge: &kg::CodeEdge) -> (String, String, String) {
    (
        edge.source_uri().as_str().to_string(),
        edge.kind().as_str().to_string(),
        edge.target_uri().as_str().to_string(),
    )
}

fn indexed_edges(store: &kg::GraphStore, file_path: &str) -> Result<Vec<(String, String, String)>> {
    let mut edges: Vec<(String, String, String)> = store
        .edges_touching_file(file_path)?
        .iter()
        .map(edge_identity)
        .collect();
    edges.sort();
    edges.dedup();
    Ok(edges)
}

fn scan_edges(store: &kg::GraphStore, file_path: &str) -> Result<Vec<(String, String, String)>> {
    let mut edges = Vec::new();
    store.for_each_edge_ordered(|edge| {
        let source_touches = edge.source_uri().file_path().ok().as_deref() == Some(file_path);
        let target_touches = edge.target_uri().file_path().ok().as_deref() == Some(file_path);
        if source_touches || target_touches {
            edges.push(edge_identity(&edge));
        }
        Ok(true)
    })?;
    edges.sort();
    Ok(edges)
}

fn worker_rebuild(spec: &WorkloadSpec, capture_peak: bool) -> Result<WorkerOutput> {
    let repo = required_repo(spec)?;
    let chunk_size = spec.chunk_size.max(1);
    let files = spec.files;

    let latency = measure_repeated(spec.iterations, spec.warmup, 1, |_| {
        let store = tempfile::tempdir()?;
        let config = bench_engine_config(store.path(), chunk_size);
        let mut engine = Engine::open_with_config(repo, config)?;
        let report = engine.index_repository()?;
        if report.files_indexed != files {
            bail!(
                "rebuild worker indexed {} of {files} files",
                report.files_indexed
            );
        }
        std::hint::black_box(report.nodes_written);
        Ok(())
    })?;

    // Validate one fresh rebuild and compute a deterministic graph digest for
    // chunked-versus-single-batch parity.
    let store = tempfile::tempdir()?;
    let config = bench_engine_config(store.path(), chunk_size);
    let mut engine = Engine::open_with_config(repo, config)?;
    let report = engine.index_repository()?;
    let verify = engine.store().verify()?;
    let digest = graph_digest(engine.store())?;
    let store_bytes = fs::metadata(store.path().join(kg::DEFAULT_GRAPH_FILE))?.len();
    drop(engine);

    let mut output = WorkerOutput::new("rebuild");
    output.set_latency("f3_rebuild_chunked_ms", latency);
    output.set_flag(
        "verified",
        verify.nodes > 0 && verify.edges > 0 && verify.files > 0,
    );
    output.set_number("nodes", verify.nodes as u64);
    output.set_number("edges", verify.edges as u64);
    output.set_number("files", report.files_indexed as u64);
    output.set_number("store_bytes", store_bytes);
    output.set_text("graph_digest", digest);
    if capture_peak {
        output.peak_rss_bytes = peak_rss_bytes();
    }
    Ok(output)
}

fn graph_digest(store: &kg::GraphStore) -> Result<String> {
    let mut hasher = Sha256::new();
    // Both iterators are canonical. Hash complete records (including spans,
    // signatures, confidence and call sites), with unambiguous boundaries.
    hasher.update(b"nodes\0");
    store.for_each_node(|node| {
        hasher.update(
            serde_json::to_vec(&node).map_err(|e| kg::StorageError::Integrity(e.to_string()))?,
        );
        hasher.update([0xff]);
        Ok(true)
    })?;
    hasher.update(b"edges\0");
    store.for_each_edge_ordered(|edge| {
        hasher.update(
            serde_json::to_vec(&edge).map_err(|e| kg::StorageError::Integrity(e.to_string()))?,
        );
        hasher.update([0xff]);
        Ok(true)
    })?;
    Ok(hex::encode(hasher.finalize()))
}

fn worker_f4_catchup(spec: &WorkloadSpec, capture_peak: bool) -> Result<WorkerOutput> {
    let root = required_repo(spec)?;
    let store_dir = required_store(spec)?;
    let target = spec
        .target
        .as_deref()
        .ok_or_else(|| anyhow!("f4 catch-up worker requires --worker-target"))?;
    let repo_path = root.join(".rusty");
    let config = KgConfig::default();
    let store_file = store_dir.join(kg::DEFAULT_GRAPH_FILE);
    let prepared = fs::read(&store_file)
        .with_context(|| format!("reading prepared store {}", store_file.display()))?;
    let stale_sentinel = store_dir.join("STALE");

    // Determine how many bounded invocations are required from the base cursor
    // to drain the gap, and prove the persisted plan resumes across calls.
    reset_store(&store_file, &prepared, &stale_sentinel)?;
    let base_cursor = {
        let engine = Engine::open_readonly(root, config.engine_config())?;
        engine.store().last_commit()?.unwrap_or_default()
    };
    let mut invocations = 0usize;
    loop {
        if catch_up_reached(root, &config, target)? {
            break;
        }
        if invocations >= 64 {
            bail!("f4 catch-up did not reach the target commit within 64 invocations");
        }
        super::hooks::reconcile_to_commit(&repo_path, target, HookEvent::PostCommit, &config)?;
        invocations += 1;
    }
    if invocations == 0 {
        bail!("f4 catch-up fixture did not create a commit gap from {base_cursor}");
    }

    let latency = measure_repeated(spec.iterations, spec.warmup, 1, |_| {
        reset_store(&store_file, &prepared, &stale_sentinel)?;
        for _ in 0..invocations {
            super::hooks::reconcile_to_commit(&repo_path, target, HookEvent::PostCommit, &config)?;
        }
        Ok(())
    })?;
    if !catch_up_reached(root, &config, target)? {
        bail!("f4 catch-up timing run did not reach the target commit");
    }

    // Capture catch-up peak RSS before the parity rebuild materializes its own
    // full graph in this process.
    let catchup_peak = if capture_peak { peak_rss_bytes() } else { None };

    let catchup_engine = Engine::open_readonly(root, config.engine_config())?;
    let verify = catchup_engine.store().verify()?;
    let catchup_digest = graph_digest(catchup_engine.store())?;
    let target_tree = crate::commit::get_commit(&repo_path, target)?.tree;
    let expected = crate::tree::load_tree_files(&repo_path, &target_tree)?;
    let manifest_equal = catchup_engine.store().file_manifest()? == expected;
    drop(catchup_engine);
    let mut rebuild_engine = Engine::open_with_config(root, config.engine_config())?;
    rebuild_engine.index_repository()?;
    let rebuild_digest = graph_digest(rebuild_engine.store())?;
    let rebuild_engine_manifest_equal = rebuild_engine.store().file_manifest()? == expected;
    let rebuild_verify = rebuild_engine.store().verify()?;
    let graph_equal = catchup_digest == rebuild_digest
        && verify.nodes == rebuild_verify.nodes
        && verify.edges == rebuild_verify.edges
        && verify.files == rebuild_verify.files;
    drop(rebuild_engine);

    let mut output = WorkerOutput::new("f4_catchup");
    output.set_latency("f4_catchup_ms", latency);
    output.set_number("f4_catchup_invocations", invocations as u64);
    output.set_flag(
        "verified",
        verify.nodes > 0 && verify.edges > 0 && verify.files > 0,
    );
    output.set_flag("f4_graph_equal", graph_equal);
    output.set_flag(
        "f4_manifest_equal",
        manifest_equal && rebuild_engine_manifest_equal,
    );
    output.peak_rss_bytes = catchup_peak;
    Ok(output)
}

fn reset_store(store_file: &Path, prepared: &[u8], stale_sentinel: &Path) -> Result<()> {
    if store_file.exists() {
        fs::remove_file(store_file)
            .with_context(|| format!("removing store {}", store_file.display()))?;
    }
    fs::write(store_file, prepared)
        .with_context(|| format!("restoring prepared store {}", store_file.display()))?;
    if stale_sentinel.exists() {
        let _ = fs::remove_file(stale_sentinel);
    }
    Ok(())
}

fn catch_up_reached(root: &Path, config: &KgConfig, target: &str) -> Result<bool> {
    let engine = Engine::open_readonly(root, config.engine_config())?;
    Ok(engine.store().last_commit()?.as_deref() == Some(target))
}

fn worker_merge(spec: &WorkloadSpec, capture_peak: bool) -> Result<WorkerOutput> {
    let root = required_repo(spec)?;
    let base = spec
        .base
        .as_deref()
        .ok_or_else(|| anyhow!("merge worker requires --worker-base"))?;
    let ours = spec
        .ours
        .as_deref()
        .ok_or_else(|| anyhow!("merge worker requires --worker-ours"))?;
    let theirs = spec
        .theirs
        .as_deref()
        .ok_or_else(|| anyhow!("merge worker requires --worker-theirs"))?;
    let repo_path = root.join(".rusty");
    let config = KgConfig::default();
    let engine = Engine::open_readonly(root, config.engine_config())?;

    let latency = measure_repeated(spec.iterations, spec.warmup, 1, |_| {
        let report =
            super::merge::run_precheck(&repo_path, &engine, base, ours, theirs, &config, false)?;
        std::hint::black_box(report);
        Ok(())
    })?;

    let mut output = WorkerOutput::new("merge");
    output.set_latency("merge_precheck_ms", latency);
    if capture_peak {
        output.peak_rss_bytes = peak_rss_bytes();
    }
    Ok(output)
}

const TOKEN_WARM_BATCH_FAST: usize = 8;
const TOKEN_WARM_BATCH_OVERVIEW: usize = 4;

fn worker_token_bench(spec: &WorkloadSpec, capture_peak: bool) -> Result<WorkerOutput> {
    let repo = required_repo(spec)?;
    let store = required_store(spec)?;
    let config = bench_engine_config(store, spec.chunk_size);
    let engine = Engine::open_readonly(repo, config.clone())?;
    if engine.graph_loaded() {
        bail!("token_bench opened read-only engine with graph already loaded");
    }
    let query = engine.query();
    let store_backed = query.is_store_backed();
    if !store_backed {
        bail!("token_bench expected a store-backed QueryEngine");
    }

    let (callchain_from, callchain_to) = select_connected_symbols(engine.store(), spec.files)?;
    let target_symbol = callchain_from.clone();
    let render_opts = RenderOptions::default();

    let formats = [
        OutputFormat::Compact,
        OutputFormat::LlmCompact,
        OutputFormat::Json,
        OutputFormat::Markdown,
    ];
    let tasks = ["overview", "neighborhood", "impact", "callchain"];

    struct PendingTokenEntry {
        task: String,
        format: OutputFormat,
        warm_query_render_ms: Latency,
        output_bytes: u64,
        output_chars: u64,
        output_lines: u64,
        estimated_tokens: u64,
        render_sha256: String,
        deterministic: bool,
        expected_symbols_present: bool,
        oracle_files: usize,
        oracle_raw_bytes: u64,
        oracle_raw_tokens: u64,
        oracle_raw_read_ms: Latency,
        token_savings_pct: f64,
        token_ratio: f64,
    }

    let mut pending = Vec::with_capacity(tasks.len() * formats.len());
    let mut total_oracle_raw_tokens = 0u64;
    let mut total_kg_tokens_llm = 0u64;
    let mut total_kg_tokens_compact = 0u64;
    let mut total_kg_tokens_json = 0u64;
    let mut total_kg_tokens_markdown = 0u64;
    let mut all_deterministic = true;
    let mut all_expected_symbols_present = true;

    for task in tasks {
        let oracle_paths = oracle_files_for_task(
            &query,
            task,
            spec.files,
            &target_symbol,
            &callchain_from,
            &callchain_to,
        )?;
        let oracle_files = oracle_paths.len();
        let mut oracle_raw_bytes = 0u64;
        for rel in &oracle_paths {
            oracle_raw_bytes += fs::metadata(repo.join(rel))
                .with_context(|| format!("reading metadata for oracle file {rel}"))?
                .len();
        }
        let oracle_raw_tokens = kg::query::estimate_tokens(oracle_raw_bytes as usize) as u64;
        total_oracle_raw_tokens += oracle_raw_tokens;

        let oracle_raw_read_ms = measure_repeated(spec.iterations, spec.warmup, 1, |_| {
            let mut total_bytes = 0usize;
            for rel in &oracle_paths {
                total_bytes += fs::read_to_string(repo.join(rel))?.len();
            }
            std::hint::black_box(total_bytes);
            Ok(())
        })?;

        let warm_batch = if task == "overview" {
            TOKEN_WARM_BATCH_OVERVIEW
        } else {
            TOKEN_WARM_BATCH_FAST
        };

        for format in formats {
            let warm_query_render_ms =
                measure_repeated(spec.iterations, spec.warmup, warm_batch, |_| {
                    let (text, est) = run_and_render_task(
                        &query,
                        task,
                        &target_symbol,
                        &callchain_from,
                        &callchain_to,
                        format,
                        render_opts.clone(),
                    )?;
                    std::hint::black_box((text.len(), est));
                    Ok(())
                })?;

            let (text1, est1) = run_and_render_task(
                &query,
                task,
                &target_symbol,
                &callchain_from,
                &callchain_to,
                format,
                render_opts.clone(),
            )?;
            let (text2, est2) = run_and_render_task(
                &query,
                task,
                &target_symbol,
                &callchain_from,
                &callchain_to,
                format,
                render_opts.clone(),
            )?;
            let sha1 = hex::encode(Sha256::digest(text1.as_bytes()));
            let deterministic = text1 == text2 && est1 == est2;
            if !deterministic {
                all_deterministic = false;
            }

            let expected_symbols_present = check_expected_symbols(
                task,
                &text1,
                &target_symbol,
                &callchain_from,
                &callchain_to,
            );
            if !expected_symbols_present {
                all_expected_symbols_present = false;
            }

            let output_bytes = text1.len() as u64;
            let output_chars = text1.chars().count() as u64;
            let output_lines = text1.lines().count() as u64;
            let estimated_tokens = est1 as u64;

            let (token_savings_pct, token_ratio) = if oracle_raw_tokens > 0 {
                let ratio = estimated_tokens as f64 / oracle_raw_tokens as f64;
                let savings = (1.0 - ratio) * 100.0;
                (savings, ratio)
            } else {
                (0.0, 0.0)
            };

            match format {
                OutputFormat::LlmCompact => total_kg_tokens_llm += estimated_tokens,
                OutputFormat::Compact => total_kg_tokens_compact += estimated_tokens,
                OutputFormat::Json => total_kg_tokens_json += estimated_tokens,
                OutputFormat::Markdown => total_kg_tokens_markdown += estimated_tokens,
                _ => {}
            }

            pending.push(PendingTokenEntry {
                task: task.to_string(),
                format,
                warm_query_render_ms,
                output_bytes,
                output_chars,
                output_lines,
                estimated_tokens,
                render_sha256: sha1,
                deterministic,
                expected_symbols_present,
                oracle_files,
                oracle_raw_bytes,
                oracle_raw_tokens,
                oracle_raw_read_ms: oracle_raw_read_ms.clone(),
                token_savings_pct,
                token_ratio,
            });
        }
    }

    let graph_loaded_after = engine.graph_loaded();
    drop(query);
    drop(engine);

    let mut entries = Vec::with_capacity(pending.len());
    for item in pending {
        let cold_open_query_render_ms = measure_repeated(spec.iterations, spec.warmup, 1, |_| {
            let cold_engine = Engine::open_readonly(repo, config.clone())?;
            let cold_query = cold_engine.query();
            let (text, est) = run_and_render_task(
                &cold_query,
                &item.task,
                &target_symbol,
                &callchain_from,
                &callchain_to,
                item.format,
                render_opts.clone(),
            )?;
            if cold_engine.graph_loaded() {
                bail!("cold token_bench query loaded full graph");
            }
            std::hint::black_box((text.len(), est));
            Ok(())
        })?;
        entries.push(TokenQueryEntry {
            task: item.task,
            format: item.format.as_str().to_string(),
            warm_query_render_ms: item.warm_query_render_ms,
            cold_open_query_render_ms,
            output_bytes: item.output_bytes,
            output_chars: item.output_chars,
            output_lines: item.output_lines,
            estimated_tokens: item.estimated_tokens,
            render_sha256: item.render_sha256,
            deterministic: item.deterministic,
            expected_symbols_present: item.expected_symbols_present,
            oracle_files: item.oracle_files,
            oracle_raw_bytes: item.oracle_raw_bytes,
            oracle_raw_tokens: item.oracle_raw_tokens,
            oracle_raw_read_ms: item.oracle_raw_read_ms,
            token_savings_pct: item.token_savings_pct,
            token_ratio: item.token_ratio,
        });
    }
    let pct = |kg_tokens: u64| -> f64 {
        if total_oracle_raw_tokens > 0 {
            (1.0 - (kg_tokens as f64 / total_oracle_raw_tokens as f64)) * 100.0
        } else {
            0.0
        }
    };

    let summary = TokenBenchSummary {
        store_backed,
        graph_loaded_after,
        all_deterministic,
        all_expected_symbols_present,
        token_estimator: "bytes_div_ceil_4".to_string(),
        oracle_methodology: "exact_answer_files_raw_bytes_lower_bound".to_string(),
        target_symbol,
        callchain_from,
        callchain_to,
        total_kg_tokens_llm,
        total_kg_tokens_compact,
        total_kg_tokens_json,
        total_kg_tokens_markdown,
        total_oracle_raw_tokens,
        llm_savings_pct: pct(total_kg_tokens_llm),
        compact_savings_pct: pct(total_kg_tokens_compact),
        json_savings_pct: pct(total_kg_tokens_json),
        markdown_savings_pct: pct(total_kg_tokens_markdown),
        entries,
    };

    let mut output = WorkerOutput::new("token_bench");
    output.set_text("token_summary_json", serde_json::to_string(&summary)?);
    if capture_peak {
        output.peak_rss_bytes = peak_rss_bytes();
    }
    Ok(output)
}

fn select_connected_symbols(store: &kg::GraphStore, files: usize) -> Result<(String, String)> {
    let mut selected: Option<(String, String)> = None;
    store.for_each_edge_ordered(|edge| {
        if edge.kind() == EdgeKind::Calls
            && let (Ok(Some(src)), Ok(Some(dst))) = (
                store.get_node(edge.source_uri()),
                store.get_node(edge.target_uri()),
            )
            && src.name() != dst.name()
        {
            selected = Some((src.name().to_string(), dst.name().to_string()));
            return Ok(false);
        }
        Ok(true)
    })?;
    Ok(selected.unwrap_or_else(|| {
        let fallback = format!("fn_{}_0", files / 2);
        (fallback.clone(), fallback)
    }))
}

fn oracle_files_for_task(
    query: &kg::QueryEngine<'_>,
    task: &str,
    files: usize,
    target_symbol: &str,
    callchain_from: &str,
    callchain_to: &str,
) -> Result<Vec<String>> {
    let mut paths = BTreeSet::new();
    match task {
        "overview" => {
            for path in fixture_paths(files) {
                paths.insert(path);
            }
        }
        "neighborhood" => {
            let report = query.neighborhood(target_symbol, NeighborhoodOptions::default())?;
            for node in report.roots.iter().chain(report.nodes.iter()) {
                paths.insert(node.file_path.clone());
            }
        }
        "impact" => {
            let report = query.blast_radius(target_symbol, BlastRadiusOptions::default())?;
            for node in report
                .roots
                .iter()
                .chain(report.direct_callers.iter())
                .chain(report.transitive_dependents.iter())
            {
                paths.insert(node.file_path.clone());
            }
            for file in &report.impacted_files {
                paths.insert(file.clone());
            }
        }
        "callchain" => {
            let report =
                query.callchain(callchain_from, callchain_to, CallchainOptions::default())?;
            paths.insert(report.from.file_path.clone());
            paths.insert(report.to.file_path.clone());
            for path in &report.paths {
                for sym in &path.symbols {
                    paths.insert(sym.file_path.clone());
                }
            }
        }
        other => bail!("unknown token_bench task '{other}'"),
    }
    Ok(paths.into_iter().collect())
}

fn run_and_render_task(
    query: &kg::QueryEngine<'_>,
    task: &str,
    target_symbol: &str,
    callchain_from: &str,
    callchain_to: &str,
    format: OutputFormat,
    render_opts: RenderOptions,
) -> Result<(String, usize)> {
    match task {
        "overview" => {
            let report = query.overview(OverviewOptions::default())?;
            Ok(kg::QueryOutput::Overview(&report).render_with_estimate(format, render_opts))
        }
        "neighborhood" => {
            let report = query.neighborhood(target_symbol, NeighborhoodOptions::default())?;
            Ok(kg::QueryOutput::Neighborhood(&report).render_with_estimate(format, render_opts))
        }
        "impact" => {
            let report = query.blast_radius(target_symbol, BlastRadiusOptions::default())?;
            Ok(kg::QueryOutput::Impact(&report).render_with_estimate(format, render_opts))
        }
        "callchain" => {
            let report =
                query.callchain(callchain_from, callchain_to, CallchainOptions::default())?;
            Ok(kg::QueryOutput::Callchain(&report).render_with_estimate(format, render_opts))
        }
        other => bail!("unknown token_bench task '{other}'"),
    }
}

fn check_expected_symbols(
    task: &str,
    rendered: &str,
    target_symbol: &str,
    callchain_from: &str,
    callchain_to: &str,
) -> bool {
    match task {
        "overview" => {
            rendered.contains(BENCH_REPO_NAME) && rendered.to_ascii_lowercase().contains("rust")
        }
        "neighborhood" | "impact" => rendered.contains(target_symbol),
        "callchain" => rendered.contains(callchain_from) && rendered.contains(callchain_to),
        _ => false,
    }
}

struct RepoNodeInfo {
    name: String,
    callable: bool,
}

struct PendingRepoEntry {
    task: String,
    format: OutputFormat,
    targets: Vec<RepoTaskTarget>,
    queries: usize,
    warm_query_render_ms: Latency,
    output_bytes: u64,
    output_chars: u64,
    output_lines: u64,
    estimated_tokens: u64,
    render_sha256: String,
    deterministic: bool,
    expected_content_present: bool,
    json_valid: bool,
    oracle_files: usize,
    oracle_unique_files: usize,
    oracle_raw_bytes: u64,
    oracle_raw_tokens: u64,
    oracle_raw_read_ms: Latency,
    token_savings_pct: f64,
    token_ratio: f64,
}

fn worker_repo_bench(spec: &WorkloadSpec, capture_peak: bool) -> Result<WorkerOutput> {
    let repo = required_repo(spec)?;
    let store_dir = required_store(spec)?;
    let config = repo_engine_config(store_dir, spec.chunk_size);
    let engine = Engine::open_readonly(repo, config.clone())?;
    if engine.graph_loaded() {
        bail!("repo_bench opened read-only engine with graph already loaded");
    }
    let repo_name = engine.repo_name().to_string();
    let query = engine.query();
    let store_backed = query.is_store_backed();
    if !store_backed {
        bail!("repo_bench expected a store-backed QueryEngine");
    }

    let registry = LanguageRegistry::new()?;
    let discovery = kg::DiscoveryOptions {
        use_ignore: config.use_ignore,
        extra_skipped_paths: Vec::new(),
        ignore_filenames: config.ignore_filenames.clone(),
    };
    let repo_source_files = kg::discover_source_files_with_options(repo, &registry, &discovery)?;
    let plan = select_repo_task_targets(engine.store(), &repo_name)?;
    let render_opts = RenderOptions::default();
    let formats = [
        OutputFormat::Compact,
        OutputFormat::LlmCompact,
        OutputFormat::Json,
        OutputFormat::Markdown,
    ];
    let tasks = ["overview", "neighborhood", "impact", "callchain"];

    let mut pending = Vec::new();
    let mut task_targets = Vec::new();
    let mut total_oracle_raw_tokens = 0u64;
    let mut total_kg_tokens_llm = 0u64;
    let mut total_kg_tokens_compact = 0u64;
    let mut total_kg_tokens_json = 0u64;
    let mut total_kg_tokens_markdown = 0u64;
    let mut all_deterministic = true;
    let mut all_expected_content_present = true;
    let mut all_json_valid = true;

    for task in tasks {
        let targets: Vec<RepoTaskTarget> = plan
            .iter()
            .filter(|target| target.task == task)
            .cloned()
            .collect();
        if targets.is_empty() {
            continue;
        }

        let mut oracle_paths_per_target = Vec::with_capacity(targets.len());
        let mut oracle_files = 0usize;
        let mut oracle_unique_files = BTreeSet::new();
        let mut oracle_raw_bytes = 0u64;
        let mut oracle_raw_tokens = 0u64;
        for target in &targets {
            let paths = repo_oracle_files_for_task(&query, task, target, &repo_source_files)?;
            let mut target_raw_bytes = 0u64;
            for rel in &paths {
                target_raw_bytes += fs::metadata(repo.join(rel))
                    .with_context(|| format!("reading metadata for oracle file {rel}"))?
                    .len();
                oracle_unique_files.insert(rel.clone());
            }
            oracle_files += paths.len();
            oracle_raw_bytes += target_raw_bytes;
            oracle_raw_tokens += kg::query::estimate_tokens(target_raw_bytes as usize) as u64;
            oracle_paths_per_target.push(paths.into_iter().collect::<Vec<_>>());
        }
        total_oracle_raw_tokens += oracle_raw_tokens;
        let oracle_raw_read_ms = measure_repo_oracle_read_latency(
            repo,
            &oracle_paths_per_target,
            spec.iterations,
            spec.warmup,
        )?;
        task_targets.extend(targets.iter().cloned());

        for format in formats {
            let warm_query_render_ms = measure_repo_warm_task_format(
                &query,
                task,
                &targets,
                format,
                &render_opts,
                spec.iterations,
                spec.warmup,
            )?;
            let outputs = render_repo_task_outputs(&query, task, &targets, format, &render_opts)?;
            let outputs_repeat =
                render_repo_task_outputs(&query, task, &targets, format, &render_opts)?;
            let deterministic = outputs == outputs_repeat;
            if !deterministic {
                all_deterministic = false;
            }

            let mut hasher = Sha256::new();
            let mut output_bytes = 0u64;
            let mut output_chars = 0u64;
            let mut output_lines = 0u64;
            let mut estimated_tokens = 0u64;
            let mut expected_content_present = true;
            let mut json_valid = true;
            for ((text, estimate), target) in outputs.iter().zip(&targets) {
                hasher.update(
                    target
                        .primary_uri
                        .as_deref()
                        .unwrap_or("overview")
                        .as_bytes(),
                );
                if let Some(secondary) = &target.secondary_uri {
                    hasher.update(b"->");
                    hasher.update(secondary.as_bytes());
                }
                hasher.update([0]);
                hasher.update(text.as_bytes());
                hasher.update([0xff]);
                output_bytes += text.len() as u64;
                output_chars += text.chars().count() as u64;
                output_lines += text.lines().count() as u64;
                estimated_tokens += *estimate as u64;
                if !repo_expected_content_present(task, text, target) {
                    expected_content_present = false;
                }
                if format == OutputFormat::Json {
                    let valid = serde_json::from_str::<serde_json::Value>(text)
                        .ok()
                        .is_some_and(|value| value.get("schema_version").is_some());
                    if !valid {
                        json_valid = false;
                    }
                }
            }
            if !expected_content_present {
                all_expected_content_present = false;
            }
            if !json_valid {
                all_json_valid = false;
            }
            let render_sha256 = hex::encode(hasher.finalize());

            let (token_savings_pct, token_ratio) = if oracle_raw_tokens > 0 {
                let ratio = estimated_tokens as f64 / oracle_raw_tokens as f64;
                ((1.0 - ratio) * 100.0, ratio)
            } else {
                (0.0, 0.0)
            };
            match format {
                OutputFormat::LlmCompact => total_kg_tokens_llm += estimated_tokens,
                OutputFormat::Compact => total_kg_tokens_compact += estimated_tokens,
                OutputFormat::Json => total_kg_tokens_json += estimated_tokens,
                OutputFormat::Markdown => total_kg_tokens_markdown += estimated_tokens,
                _ => {}
            }
            pending.push(PendingRepoEntry {
                task: task.to_string(),
                format,
                targets: targets.clone(),
                queries: targets.len(),
                warm_query_render_ms,
                output_bytes,
                output_chars,
                output_lines,
                estimated_tokens,
                render_sha256,
                deterministic,
                expected_content_present,
                json_valid,
                oracle_files,
                oracle_unique_files: oracle_unique_files.len(),
                oracle_raw_bytes,
                oracle_raw_tokens,
                oracle_raw_read_ms: oracle_raw_read_ms.clone(),
                token_savings_pct,
                token_ratio,
            });
        }
    }

    let graph_loaded_after = engine.graph_loaded();
    drop(query);
    drop(engine);

    let mut entries = Vec::with_capacity(pending.len());
    for item in pending {
        let cold_open_query_render_ms = measure_repo_cold_task_format(
            repo,
            &config,
            &item.task,
            &item.targets,
            item.format,
            &render_opts,
            spec.iterations,
            spec.warmup,
        )?;
        entries.push(RepoTokenEntry {
            task: item.task,
            format: item.format.as_str().to_string(),
            queries: item.queries,
            warm_query_render_ms: item.warm_query_render_ms,
            cold_open_query_render_ms,
            output_bytes: item.output_bytes,
            output_chars: item.output_chars,
            output_lines: item.output_lines,
            estimated_tokens: item.estimated_tokens,
            render_sha256: item.render_sha256,
            deterministic: item.deterministic,
            expected_content_present: item.expected_content_present,
            json_valid: item.json_valid,
            oracle_files: item.oracle_files,
            oracle_unique_files: item.oracle_unique_files,
            oracle_raw_bytes: item.oracle_raw_bytes,
            oracle_raw_tokens: item.oracle_raw_tokens,
            oracle_raw_read_ms: item.oracle_raw_read_ms,
            token_savings_pct: item.token_savings_pct,
            token_ratio: item.token_ratio,
        });
    }

    let pct = |kg_tokens: u64| -> f64 {
        if total_oracle_raw_tokens > 0 {
            (1.0 - (kg_tokens as f64 / total_oracle_raw_tokens as f64)) * 100.0
        } else {
            0.0
        }
    };
    let summary = RepoQuerySummary {
        store_backed,
        graph_loaded_after,
        all_deterministic,
        all_expected_content_present,
        all_json_valid,
        token_estimator: "bytes_div_ceil_4".to_string(),
        oracle_methodology: "per_query_exact_answer_files_raw_bytes_lower_bound".to_string(),
        task_targets,
        total_oracle_raw_tokens,
        total_kg_tokens_llm,
        total_kg_tokens_compact,
        total_kg_tokens_json,
        total_kg_tokens_markdown,
        llm_savings_pct: pct(total_kg_tokens_llm),
        compact_savings_pct: pct(total_kg_tokens_compact),
        json_savings_pct: pct(total_kg_tokens_json),
        markdown_savings_pct: pct(total_kg_tokens_markdown),
        entries,
    };

    let mut output = WorkerOutput::new("repo_bench");
    output.set_text("repo_summary_json", serde_json::to_string(&summary)?);
    if capture_peak {
        output.peak_rss_bytes = peak_rss_bytes();
    }
    Ok(output)
}

fn select_repo_task_targets(
    store: &kg::GraphStore,
    repo_name: &str,
) -> Result<Vec<RepoTaskTarget>> {
    let mut nodes: BTreeMap<String, RepoNodeInfo> = BTreeMap::new();
    store.for_each_node(|node| {
        nodes.insert(
            node.uri().as_str().to_string(),
            RepoNodeInfo {
                name: node.name().to_string(),
                callable: node.kind().is_callable(),
            },
        );
        Ok(true)
    })?;

    let mut forward: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut incoming: BTreeMap<String, usize> = BTreeMap::new();
    let mut incident = BTreeSet::new();
    store.for_each_edge_ordered(|edge| {
        if edge.kind() == EdgeKind::Calls {
            let source = edge.source_uri().as_str().to_string();
            let target = edge.target_uri().as_str().to_string();
            if source != target && nodes.contains_key(&source) && nodes.contains_key(&target) {
                forward
                    .entry(source.clone())
                    .or_default()
                    .insert(target.clone());
                *incoming.entry(target.clone()).or_insert(0) += 1;
                incident.insert(source);
                incident.insert(target);
            }
        }
        Ok(true)
    })?;

    let callables: Vec<String> = nodes
        .iter()
        .filter(|(_, node)| node.callable)
        .map(|(uri, _)| uri.clone())
        .collect();
    let all_nodes: Vec<String> = nodes.keys().cloned().collect();

    let neighborhood_candidates: Vec<String> = callables
        .iter()
        .filter(|uri| incident.contains(*uri))
        .cloned()
        .collect();
    let neighborhood_pool = if !neighborhood_candidates.is_empty() {
        neighborhood_candidates
    } else if !callables.is_empty() {
        callables.clone()
    } else {
        all_nodes.clone()
    };
    let neighborhood_targets = spread_slice(&neighborhood_pool, REPO_NEIGHBORHOOD_TARGETS);

    let impact_candidates: Vec<String> = callables
        .iter()
        .filter(|uri| incoming.get(*uri).copied().unwrap_or(0) > 0)
        .cloned()
        .collect();
    let impact_pool = if !impact_candidates.is_empty() {
        impact_candidates
    } else if !callables.is_empty() {
        callables.clone()
    } else {
        all_nodes.clone()
    };
    let impact_targets = spread_slice(&impact_pool, REPO_IMPACT_TARGETS);

    let sources: Vec<String> = callables
        .iter()
        .filter(|uri| forward.get(*uri).is_some_and(|targets| !targets.is_empty()))
        .cloned()
        .collect();
    let sampled_sources = spread_slice(&sources, REPO_CALLCHAIN_MAX_SOURCES);
    let mut pairs = Vec::new();
    for source in sampled_sources {
        if let Some(target) = find_repo_callchain_target(&source, &forward, &nodes) {
            pairs.push((source, target));
        }
    }
    let mut callchain_pairs = spread_slice(&pairs, REPO_CALLCHAIN_TARGETS);
    if callchain_pairs.is_empty()
        && let Some(first) = callables.first().or_else(|| all_nodes.first())
    {
        callchain_pairs.push((first.clone(), first.clone()));
    }

    let mut result = Vec::new();
    result.push(RepoTaskTarget {
        task: "overview".to_string(),
        primary_uri: None,
        primary_name: repo_name.to_string(),
        secondary_uri: None,
        secondary_name: None,
    });
    for uri in neighborhood_targets {
        let name = nodes
            .get(&uri)
            .map(|node| node.name.clone())
            .unwrap_or_default();
        result.push(RepoTaskTarget {
            task: "neighborhood".to_string(),
            primary_uri: Some(uri),
            primary_name: name,
            secondary_uri: None,
            secondary_name: None,
        });
    }
    for uri in impact_targets {
        let name = nodes
            .get(&uri)
            .map(|node| node.name.clone())
            .unwrap_or_default();
        result.push(RepoTaskTarget {
            task: "impact".to_string(),
            primary_uri: Some(uri),
            primary_name: name,
            secondary_uri: None,
            secondary_name: None,
        });
    }
    for (from, to) in callchain_pairs {
        let primary_name = nodes
            .get(&from)
            .map(|node| node.name.clone())
            .unwrap_or_default();
        let secondary_name = nodes
            .get(&to)
            .map(|node| node.name.clone())
            .unwrap_or_default();
        result.push(RepoTaskTarget {
            task: "callchain".to_string(),
            primary_uri: Some(from),
            primary_name,
            secondary_uri: Some(to),
            secondary_name: Some(secondary_name),
        });
    }
    Ok(result)
}

fn find_repo_callchain_target(
    source: &str,
    forward: &BTreeMap<String, BTreeSet<String>>,
    nodes: &BTreeMap<String, RepoNodeInfo>,
) -> Option<String> {
    let mut visited = BTreeSet::new();
    visited.insert(source.to_string());
    let mut queue = VecDeque::new();
    queue.push_back((source.to_string(), 0usize));
    let mut direct_fallback = None;
    let mut expanded = 0usize;

    while let Some((current, depth)) = queue.pop_front() {
        if depth >= REPO_CALLCHAIN_MAX_DEPTH || expanded >= 2048 {
            continue;
        }
        expanded += 1;
        let Some(nexts) = forward.get(&current) else {
            continue;
        };
        for next in nexts {
            if !visited.insert(next.clone()) {
                continue;
            }
            let next_depth = depth + 1;
            if nodes.get(next).is_some_and(|node| node.callable) {
                if next_depth >= 2 {
                    return Some(next.clone());
                }
                if direct_fallback.is_none() {
                    direct_fallback = Some(next.clone());
                }
            }
            queue.push_back((next.clone(), next_depth));
        }
    }
    direct_fallback
}

fn spread_slice<T: Clone>(items: &[T], count: usize) -> Vec<T> {
    if items.is_empty() || count == 0 {
        return Vec::new();
    }
    if items.len() <= count {
        return items.to_vec();
    }
    if count == 1 {
        return vec![items[items.len() / 2].clone()];
    }
    (0..count)
        .map(|index| items[index * (items.len() - 1) / (count - 1)].clone())
        .collect()
}

fn repo_oracle_files_for_task(
    query: &kg::QueryEngine<'_>,
    task: &str,
    target: &RepoTaskTarget,
    repo_source_files: &[String],
) -> Result<BTreeSet<String>> {
    let mut paths = BTreeSet::new();
    match task {
        "overview" => {
            paths.extend(repo_source_files.iter().cloned());
        }
        "neighborhood" => {
            let uri = target
                .primary_uri
                .as_deref()
                .ok_or_else(|| anyhow!("neighborhood target is missing a URI"))?;
            let report = query.neighborhood(uri, NeighborhoodOptions::default())?;
            for node in report.roots.iter().chain(report.nodes.iter()) {
                paths.insert(node.file_path.clone());
            }
        }
        "impact" => {
            let uri = target
                .primary_uri
                .as_deref()
                .ok_or_else(|| anyhow!("impact target is missing a URI"))?;
            let report = query.blast_radius(uri, BlastRadiusOptions::default())?;
            for node in report
                .roots
                .iter()
                .chain(report.direct_callers.iter())
                .chain(report.transitive_dependents.iter())
            {
                paths.insert(node.file_path.clone());
            }
            for file in &report.impacted_files {
                paths.insert(file.clone());
            }
        }
        "callchain" => {
            let from = target
                .primary_uri
                .as_deref()
                .ok_or_else(|| anyhow!("callchain target is missing a source URI"))?;
            let to = target
                .secondary_uri
                .as_deref()
                .ok_or_else(|| anyhow!("callchain target is missing a target URI"))?;
            let report = query.callchain(from, to, CallchainOptions::default())?;
            paths.insert(report.from.file_path.clone());
            paths.insert(report.to.file_path.clone());
            for path in &report.paths {
                for symbol in &path.symbols {
                    paths.insert(symbol.file_path.clone());
                }
            }
        }
        other => bail!("unknown repo_bench task '{other}'"),
    }
    Ok(paths)
}

fn render_repo_task(
    query: &kg::QueryEngine<'_>,
    task: &str,
    target: &RepoTaskTarget,
    format: OutputFormat,
    render_opts: RenderOptions,
) -> Result<(String, usize)> {
    match task {
        "overview" => {
            let report = query.overview(OverviewOptions::default())?;
            Ok(kg::QueryOutput::Overview(&report).render_with_estimate(format, render_opts))
        }
        "neighborhood" => {
            let uri = target
                .primary_uri
                .as_deref()
                .ok_or_else(|| anyhow!("neighborhood target is missing a URI"))?;
            let report = query.neighborhood(uri, NeighborhoodOptions::default())?;
            Ok(kg::QueryOutput::Neighborhood(&report).render_with_estimate(format, render_opts))
        }
        "impact" => {
            let uri = target
                .primary_uri
                .as_deref()
                .ok_or_else(|| anyhow!("impact target is missing a URI"))?;
            let report = query.blast_radius(uri, BlastRadiusOptions::default())?;
            Ok(kg::QueryOutput::Impact(&report).render_with_estimate(format, render_opts))
        }
        "callchain" => {
            let from = target
                .primary_uri
                .as_deref()
                .ok_or_else(|| anyhow!("callchain target is missing a source URI"))?;
            let to = target
                .secondary_uri
                .as_deref()
                .ok_or_else(|| anyhow!("callchain target is missing a target URI"))?;
            let report = query.callchain(from, to, CallchainOptions::default())?;
            Ok(kg::QueryOutput::Callchain(&report).render_with_estimate(format, render_opts))
        }
        other => bail!("unknown repo_bench task '{other}'"),
    }
}

fn render_repo_task_outputs(
    query: &kg::QueryEngine<'_>,
    task: &str,
    targets: &[RepoTaskTarget],
    format: OutputFormat,
    render_opts: &RenderOptions,
) -> Result<Vec<(String, usize)>> {
    targets
        .iter()
        .map(|target| render_repo_task(query, task, target, format, render_opts.clone()))
        .collect()
}

fn repo_expected_content_present(task: &str, rendered: &str, target: &RepoTaskTarget) -> bool {
    match task {
        "overview" => !rendered.trim().is_empty() && rendered.contains(&target.primary_name),
        "neighborhood" | "impact" => rendered.contains(&target.primary_name),
        "callchain" => {
            let Some(secondary) = target.secondary_name.as_deref() else {
                return false;
            };
            rendered.contains(&target.primary_name) && rendered.contains(secondary)
        }
        _ => false,
    }
}

fn measure_repo_warm_task_format(
    query: &kg::QueryEngine<'_>,
    task: &str,
    targets: &[RepoTaskTarget],
    format: OutputFormat,
    render_opts: &RenderOptions,
    iterations: usize,
    warmup: usize,
) -> Result<Latency> {
    for _ in 0..warmup {
        for target in targets {
            let (text, estimate) =
                render_repo_task(query, task, target, format, render_opts.clone())?;
            std::hint::black_box((text.len(), estimate));
        }
    }
    let mut samples = Vec::with_capacity(iterations.saturating_mul(targets.len()));
    for _ in 0..iterations {
        for target in targets {
            let start = Instant::now();
            let (text, estimate) =
                render_repo_task(query, task, target, format, render_opts.clone())?;
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            std::hint::black_box((text.len(), estimate));
            samples.push(elapsed_ms);
        }
    }
    Ok(Latency::from_samples_with_ops(samples, 1))
}

fn measure_repo_cold_task_format(
    repo: &Path,
    config: &EngineConfig,
    task: &str,
    targets: &[RepoTaskTarget],
    format: OutputFormat,
    render_opts: &RenderOptions,
    iterations: usize,
    warmup: usize,
) -> Result<Latency> {
    let cold_warmup = warmup.min(1);
    for _ in 0..cold_warmup {
        for target in targets {
            let engine = Engine::open_readonly(repo, config.clone())?;
            let query = engine.query();
            if !query.is_store_backed() {
                bail!("cold repo_bench query was not store-backed");
            }
            let (text, estimate) =
                render_repo_task(&query, task, target, format, render_opts.clone())?;
            std::hint::black_box((text.len(), estimate));
            if engine.graph_loaded() {
                bail!("cold repo_bench query loaded the full graph");
            }
        }
    }
    let mut samples = Vec::with_capacity(iterations.saturating_mul(targets.len()));
    for _ in 0..iterations {
        for target in targets {
            let start = Instant::now();
            let engine = Engine::open_readonly(repo, config.clone())?;
            let query = engine.query();
            if !query.is_store_backed() {
                bail!("cold repo_bench query was not store-backed");
            }
            let (text, estimate) =
                render_repo_task(&query, task, target, format, render_opts.clone())?;
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            if engine.graph_loaded() {
                bail!("cold repo_bench query loaded the full graph");
            }
            std::hint::black_box((text.len(), estimate));
            samples.push(elapsed_ms);
        }
    }
    Ok(Latency::from_samples_with_ops(samples, 1))
}

fn measure_repo_oracle_read_latency(
    repo: &Path,
    files_per_target: &[Vec<String>],
    iterations: usize,
    warmup: usize,
) -> Result<Latency> {
    for _ in 0..warmup {
        for files in files_per_target {
            for rel in files {
                let bytes = fs::read(repo.join(rel))
                    .with_context(|| format!("reading oracle file {rel}"))?;
                std::hint::black_box(bytes.len());
            }
        }
    }
    let total_targets: usize = files_per_target.len();
    let mut samples = Vec::with_capacity(iterations.saturating_mul(total_targets));
    for _ in 0..iterations {
        for files in files_per_target {
            let start = Instant::now();
            let mut total_bytes = 0usize;
            for rel in files {
                total_bytes += fs::read(repo.join(rel))
                    .with_context(|| format!("reading oracle file {rel}"))?
                    .len();
            }
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            std::hint::black_box(total_bytes);
            samples.push(elapsed_ms);
        }
    }
    Ok(Latency::from_samples_with_ops(samples, 1))
}

struct ParseCacheBenchmark {
    uncached: Latency,
    cached: Latency,
    hits: usize,
    misses: usize,
    equivalent: bool,
}

fn benchmark_parse_cache(
    source_repo: &Path,
    files_count: usize,
    iterations: usize,
    warmup: usize,
) -> Result<ParseCacheBenchmark> {
    let cache_files = files_count.min(64).max(1);
    let root = tempfile::tempdir()?;
    let blob_dir = root.path().join("objects").join("blobs");
    fs::create_dir_all(&blob_dir)?;

    let paths = fixture_paths(cache_files);
    let mut files = BTreeMap::new();
    for path in &paths {
        let source = fs::read_to_string(source_repo.join(path))?;
        let hash = crate::objects::hash_bytes(source.as_bytes());
        fs::write(blob_dir.join(&hash), source.as_bytes())?;
        files.insert(path.clone(), hash);
    }

    let registry = LanguageRegistry::new()?;

    let cold_cache = SymbolParseCache::new();
    let (expected_symbols, expected_skipped) = symbols_in_tree_files_with_skipped_cached(
        root.path(),
        &files,
        &paths,
        &registry,
        BENCH_REPO_NAME,
        &cold_cache,
    );
    let cold_stats = cold_cache.stats();
    if cold_stats.hits != 0 || cold_stats.misses != paths.len() {
        bail!(
            "uncached symbol extraction expected {} misses, got {} hits/{} misses",
            paths.len(),
            cold_stats.hits,
            cold_stats.misses
        );
    }

    let uncached = measure_repeated(iterations, warmup, PARSE_CACHE_BATCH, |_| {
        let cache = SymbolParseCache::new();
        let (symbols, skipped) = symbols_in_tree_files_with_skipped_cached(
            root.path(),
            &files,
            &paths,
            &registry,
            BENCH_REPO_NAME,
            &cache,
        );
        let stats = cache.stats();
        if stats.hits != 0 || stats.misses != paths.len() {
            bail!(
                "uncached symbol extraction used a warm cache ({} hits, {} misses)",
                stats.hits,
                stats.misses
            );
        }
        std::hint::black_box((symbols.len(), skipped.len()));
        Ok(())
    })?;

    let warm_cache = SymbolParseCache::new();
    let (warmed_symbols, warmed_skipped) = symbols_in_tree_files_with_skipped_cached(
        root.path(),
        &files,
        &paths,
        &registry,
        BENCH_REPO_NAME,
        &warm_cache,
    );
    for _ in 0..warmup {
        let (symbols, skipped) = symbols_in_tree_files_with_skipped_cached(
            root.path(),
            &files,
            &paths,
            &registry,
            BENCH_REPO_NAME,
            &warm_cache,
        );
        std::hint::black_box((symbols.len(), skipped.len()));
    }
    warm_cache.reset_stats();
    let cached = measure_repeated(iterations, 0, PARSE_CACHE_BATCH, |_| {
        let (symbols, skipped) = symbols_in_tree_files_with_skipped_cached(
            root.path(),
            &files,
            &paths,
            &registry,
            BENCH_REPO_NAME,
            &warm_cache,
        );
        std::hint::black_box((symbols.len(), skipped.len()));
        Ok(())
    })?;
    let cache_stats = warm_cache.stats();
    if cache_stats.misses != 0 || cache_stats.hits == 0 {
        bail!(
            "warmed symbol cache expected hits and no misses, got {} hits/{} misses",
            cache_stats.hits,
            cache_stats.misses
        );
    }

    let equivalent: (BTreeMap<String, SymbolInfo>, Vec<String>) = (warmed_symbols, warmed_skipped);
    let equivalent = equivalent == (expected_symbols, expected_skipped);

    Ok(ParseCacheBenchmark {
        uncached,
        cached,
        hits: cache_stats.hits,
        misses: cache_stats.misses,
        equivalent,
    })
}

struct CatchUpFixture {
    dir: tempfile::TempDir,
    store_dir: PathBuf,
    target: String,
    changed_files: usize,
}

impl CatchUpFixture {
    fn new(files: usize, functions: usize) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let repo_path = init_repo_layout(dir.path())?;
        let base_files = files.clamp(1, 256);
        let changed_files = base_files.min(192);
        let config = KgConfig::default();

        let base_paths: Vec<String> = (0..base_files)
            .map(|index| format!("src/rust/mod_{index}.rs"))
            .collect();
        for (index, path) in base_paths.iter().enumerate() {
            write_file(dir.path(), path, &fixture_source(index, functions, "base"));
        }
        stage_files(dir.path(), &repo_path, &base_paths)?;
        let base = crate::commit::create_commit(&repo_path, "bench base".to_string())?;
        // Seed the graph and cursor at the base commit, then advance the VCS
        // tree without running graph hooks so the prepared store is stale.
        // Hooks are disabled in the fixture. A reader must never initialize
        // the store as a side effect of checking its cursor.
        for _ in 0..base_files.div_ceil(64) {
            super::hooks::reconcile_to_commit(&repo_path, &base, HookEvent::PostCommit, &config)?;
            if catch_up_reached(dir.path(), &config, &base)? {
                break;
            }
        }
        if !catch_up_reached(dir.path(), &config, &base)? {
            bail!("failed to seed the catch-up fixture at its base commit");
        }

        let add_count = usize::from(changed_files >= 2);
        let delete_count = if changed_files >= 3 {
            (changed_files / 4).max(1)
        } else {
            0
        };
        let modify_count = changed_files - add_count - delete_count;
        let mut staged_paths = Vec::with_capacity(changed_files);
        for index in 0..modify_count {
            let path = format!("src/rust/mod_{index}.rs");
            write_file(
                dir.path(),
                &path,
                &fixture_source(index, functions, "second"),
            );
            staged_paths.push(path);
        }
        if add_count > 0 {
            let path = "src/rust/added_0.rs".to_string();
            write_file(
                dir.path(),
                &path,
                &fixture_source(base_files, functions, "added"),
            );
            staged_paths.push(path);
        }
        if delete_count > 0 {
            let mut index = crate::index::Index::load(&repo_path)?;
            for deleted in base_paths.iter().rev().take(delete_count) {
                fs::remove_file(dir.path().join(deleted))?;
                index.remove(deleted);
            }
            index.save(&repo_path)?;
        }
        stage_files(dir.path(), &repo_path, &staged_paths)?;
        let target = crate::commit::create_commit(&repo_path, "bench target".to_string())?;
        let store_dir = dir.path().join(".rusty").join("kg");
        Ok(Self {
            dir,
            store_dir,
            target,
            changed_files,
        })
    }
}

struct MergeFixture {
    dir: tempfile::TempDir,
    base: String,
    ours: String,
    theirs: String,
}

impl MergeFixture {
    fn new(files: usize, functions: usize) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let repo_path = init_repo_layout(dir.path())?;

        let base_paths: Vec<String> = (0..files)
            .map(|index| format!("src/rust/mod_{index}.rs"))
            .collect();
        for (index, path) in base_paths.iter().enumerate() {
            write_file(dir.path(), path, &fixture_source(index, functions, "base"));
        }
        stage_files(dir.path(), &repo_path, &base_paths)?;
        let base = crate::commit::create_commit(&repo_path, "bench base".to_string())?;

        let changed = files.min(10).max(1);
        let ours_paths: Vec<String> = (0..changed)
            .map(|index| format!("src/rust/mod_{index}.rs"))
            .collect();
        for (index, path) in ours_paths.iter().enumerate() {
            write_file(dir.path(), path, &fixture_source(index, functions, "ours"));
        }
        stage_files(dir.path(), &repo_path, &ours_paths)?;
        let ours = crate::commit::create_commit(&repo_path, "bench ours".to_string())?;

        // Overlap half the files with `ours` so the merge pre-check exercises
        // the cross-tree parse cache (same base blob on both sides).
        let theirs_paths: Vec<String> = ((changed / 2)..changed)
            .map(|index| format!("src/rust/mod_{index}.rs"))
            .collect();
        for (offset, path) in theirs_paths.iter().enumerate() {
            let index = changed / 2 + offset;
            write_file(
                dir.path(),
                path,
                &fixture_source(index, functions, "theirs"),
            );
        }
        stage_files(dir.path(), &repo_path, &theirs_paths)?;
        let theirs = crate::commit::create_commit(&repo_path, "bench theirs".to_string())?;

        fs::write(repo_path.join("config"), "{\n    \"remotes\": {}\n}\n")?;

        let config = KgConfig::default();
        // The precheck consumes an `ours` snapshot and builds `theirs` in scratch.
        super::hooks::reconcile_to_commit_with_limit(
            &repo_path,
            &ours,
            HookEvent::Manual,
            &config,
            usize::MAX,
        )?;

        Ok(Self {
            dir,
            base,
            ours,
            theirs,
        })
    }
}

/// Create only the VCS layout, skipping the graph-init message that would
/// otherwise pollute `--json` output.
fn init_repo_layout(root: &Path) -> Result<PathBuf> {
    let rusty_dir = root.join(".rusty");
    for directory in [
        "objects/blobs",
        "objects/trees",
        "objects/commits",
        "refs/heads",
        "refs/remotes",
        "info",
    ] {
        fs::create_dir_all(rusty_dir.join(directory))?;
    }
    fs::write(rusty_dir.join("HEAD"), "ref: refs/heads/main\n")?;
    fs::write(rusty_dir.join("index"), "")?;
    // Disable graph hooks while the setup commits are created.
    fs::write(
        rusty_dir.join("config"),
        "{\n    \"remotes\": {},\n    \"kg\": {\"enabled\": false}\n}\n",
    )?;
    Ok(rusty_dir)
}

fn fixture_source(file_index: usize, functions: usize, marker: &str) -> String {
    let mut source = String::new();
    for function_index in 0..functions.max(1) {
        let next = (function_index + 1) % functions.max(1);
        let mut call = if functions > 1 {
            format!("    fn_{file_index}_{next}();\n")
        } else {
            String::new()
        };
        if file_index > 0 && function_index == 0 {
            call.push_str("    fn_0_0();\n");
        }
        let result = if marker == "second" && function_index == 0 {
            "u64"
        } else {
            "u32"
        };
        source.push_str(&format!(
            "pub fn fn_{file_index}_{function_index}() -> {result} {{\n    // {marker}\n{call}    0\n}}\n\n"
        ));
    }
    source
}

fn write_file(root: &Path, path: &str, source: &str) {
    let full = root.join(path);
    if let Some(parent) = full.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(full, source);
}

fn stage_files(root: &Path, repo_path: &Path, paths: &[String]) -> Result<()> {
    let mut index = crate::index::Index::load(repo_path)?;
    for path in paths {
        let full = root.join(path);
        let hash = crate::objects::hash_objects(&full, repo_path)?;
        index.add(path.clone(), hash);
    }
    index.save(repo_path)?;
    Ok(())
}

fn measure_repeated(
    iterations: usize,
    warmup: usize,
    operations_per_sample: usize,
    mut operation: impl FnMut(usize) -> Result<()>,
) -> Result<Latency> {
    let operations_per_sample = operations_per_sample.max(1);
    let mut step = 0usize;
    for _ in 0..warmup {
        for _ in 0..operations_per_sample {
            operation(step)?;
            step += 1;
        }
    }
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let start = Instant::now();
        for _ in 0..operations_per_sample {
            operation(step)?;
            step += 1;
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0 / operations_per_sample as f64;
        samples.push(elapsed_ms);
    }
    Ok(Latency::from_samples_with_ops(
        samples,
        operations_per_sample,
    ))
}

fn speedup(faster: &Latency, slower: &Latency) -> f64 {
    if faster.p50_ms > 0.0 {
        slower.p50_ms / faster.p50_ms
    } else {
        0.0
    }
}

fn percentile(sorted: &[f64], percentile: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = (percentile / 100.0) * (sorted.len().saturating_sub(1)) as f64;
    let lower = rank.floor() as usize;
    let upper = rank.ceil() as usize;
    if lower == upper {
        sorted[lower]
    } else {
        let weight = rank - lower as f64;
        sorted[lower] * (1.0 - weight) + sorted[upper] * weight
    }
}

fn print_repo_report(report: &RepoBenchReport) {
    println!(
        "rusty graph bench --repo (schema {})",
        report.schema_version
    );
    println!("repo_path: {}", report.repo_path);
    println!("repo_name: {}", report.repo_name);
    println!(
        "workload: source_files={} indexed_files={} source_files_match={} iterations={} warmup={} chunk_size={}",
        report.source_files,
        report.indexed_files,
        report.source_files_match,
        report.iterations,
        report.warmup,
        report.chunk_size
    );
    println!(
        "repo_source: raw_bytes={} raw_tokens={}",
        report.repo_raw_bytes, report.repo_raw_tokens
    );
    println!(
        "graph: nodes={} edges={} store_bytes={} verified={}",
        report.graph_nodes, report.graph_edges, report.store_bytes, report.store_verified
    );
    println!(
        "index_repository_ms: p50={:.4} p95={:.4} p99={:.4} samples={} ops_per_sample={}",
        report.index_repository_ms.p50_ms,
        report.index_repository_ms.p95_ms,
        report.index_repository_ms.p99_ms,
        report.index_repository_ms.samples,
        report.index_repository_ms.ops_per_sample
    );
    match report.peak_rss_bytes {
        Some(bytes) => println!("peak_rss_bytes: {bytes}"),
        None => println!("peak_rss_bytes: unavailable"),
    }
    println!(
        "checks: store_backed={} graph_loaded_after={} deterministic={} expected_content={} json_valid={} estimator={} oracle={}",
        report.query.store_backed,
        report.query.graph_loaded_after,
        report.query.all_deterministic,
        report.query.all_expected_content_present,
        report.query.all_json_valid,
        report.query.token_estimator,
        report.query.oracle_methodology
    );
    for target in &report.query.task_targets {
        match (&target.primary_uri, &target.secondary_uri) {
            (Some(primary), Some(secondary)) => {
                println!("target.{}.chain: {} -> {}", target.task, primary, secondary)
            }
            (Some(primary), None) => println!("target.{}: {}", target.task, primary),
            (None, _) => println!("target.{}: {}", target.task, target.primary_name),
        }
    }
    println!(
        "token_summary: oracle_tokens={} llm_tokens={} ({:.2}% saved) compact_tokens={} ({:.2}% saved) json_tokens={} ({:.2}% saved) markdown_tokens={} ({:.2}% saved)",
        report.query.total_oracle_raw_tokens,
        report.query.total_kg_tokens_llm,
        report.query.llm_savings_pct,
        report.query.total_kg_tokens_compact,
        report.query.compact_savings_pct,
        report.query.total_kg_tokens_json,
        report.query.json_savings_pct,
        report.query.total_kg_tokens_markdown,
        report.query.markdown_savings_pct,
    );
    for entry in &report.query.entries {
        println!(
            "token_query.{}.{}: queries={} warm_p50={:.4} warm_p95={:.4} warm_p99={:.4} cold_p50={:.4} cold_p95={:.4} cold_p99={:.4} bytes={} chars={} lines={} tokens={} oracle_files={} oracle_unique_files={} oracle_raw_bytes={} oracle_tokens={} oracle_read_p50={:.4} oracle_read_p95={:.4} oracle_read_p99={:.4} savings={:.2}% ratio={:.4} sha256={} deterministic={} expected_content={} json_valid={}",
            entry.task,
            entry.format,
            entry.queries,
            entry.warm_query_render_ms.p50_ms,
            entry.warm_query_render_ms.p95_ms,
            entry.warm_query_render_ms.p99_ms,
            entry.cold_open_query_render_ms.p50_ms,
            entry.cold_open_query_render_ms.p95_ms,
            entry.cold_open_query_render_ms.p99_ms,
            entry.output_bytes,
            entry.output_chars,
            entry.output_lines,
            entry.estimated_tokens,
            entry.oracle_files,
            entry.oracle_unique_files,
            entry.oracle_raw_bytes,
            entry.oracle_raw_tokens,
            entry.oracle_raw_read_ms.p50_ms,
            entry.oracle_raw_read_ms.p95_ms,
            entry.oracle_raw_read_ms.p99_ms,
            entry.token_savings_pct,
            entry.token_ratio,
            entry.render_sha256,
            entry.deterministic,
            entry.expected_content_present,
            entry.json_valid
        );
    }
}

fn print_report(report: &BenchReport) {
    println!(
        "workload: {} (hook files: {:?})",
        report.workload_id, report.hook_batch_files
    );
    println!("rusty graph bench (schema {})", report.schema_version);
    println!(
        "fixture_files: {} (functions_per_file={}, iterations={}, warmup={}, chunk_size={})",
        report.fixture_files,
        report.functions_per_file,
        report.iterations,
        report.warmup,
        report.chunk_size
    );
    println!("graph_nodes: {}", report.graph_nodes);
    println!("graph_edges: {}", report.graph_edges);
    println!("store_bytes: {}", report.store_bytes);
    println!(
        "encoding: raw_bytes={} encoded_bytes={} ratio={:.4} compressed_records={} file_indices_present={} verified={}",
        report.encoding.raw_bytes,
        report.encoding.encoded_bytes,
        report.encoding.ratio,
        report.encoding.compressed_records,
        report.encoding.file_indices_present,
        report.encoding.verified
    );
    match report.peak_rss_bytes {
        Some(bytes) => println!("peak_rss_bytes: {bytes}"),
        None => println!("peak_rss_bytes: unavailable"),
    }
    for (label, value) in [
        ("isolated_peak_rss.hook", report.isolated_peak_rss.hook),
        (
            "isolated_peak_rss.query_store",
            report.isolated_peak_rss.query_store,
        ),
        (
            "isolated_peak_rss.query_eager",
            report.isolated_peak_rss.query_eager,
        ),
        (
            "isolated_peak_rss.export_stream",
            report.isolated_peak_rss.export_stream,
        ),
        (
            "isolated_peak_rss.export_materialized",
            report.isolated_peak_rss.export_materialized,
        ),
        (
            "isolated_peak_rss.f1_indices",
            report.isolated_peak_rss.f1_indices,
        ),
        (
            "isolated_peak_rss.rebuild_chunked",
            report.isolated_peak_rss.rebuild_chunked,
        ),
        (
            "isolated_peak_rss.rebuild_single",
            report.isolated_peak_rss.rebuild_single,
        ),
        (
            "isolated_peak_rss.f4_catchup",
            report.isolated_peak_rss.f4_catchup,
        ),
        (
            "isolated_peak_rss.merge_precheck",
            report.isolated_peak_rss.merge_precheck,
        ),
        (
            "isolated_peak_rss.token_queries",
            report.isolated_peak_rss.token_queries,
        ),
    ] {
        match value {
            Some(bytes) => println!("{label}: {bytes}"),
            None => println!("{label}: unavailable"),
        }
    }
    for (label, latency) in report.latency_metrics() {
        println!(
            "{label}: p50={:.4} p95={:.4} p99={:.4} samples={} ops_per_sample={}",
            latency.p50_ms, latency.p95_ms, latency.p99_ms, latency.samples, latency.ops_per_sample
        );
    }
    println!("f1_node_speedup: {:.2}x", report.f1_node_speedup);
    println!("f1_edge_speedup: {:.2}x", report.f1_edge_speedup);
    println!(
        "equivalences: hook_graph_stable={} query_store_backed={} query_graph_loaded_after={} query_store_equivalence={} export_bytes_equal={} export_bytes={} f1_nodes={} f1_edges={} f1_verified={} f3_graph_equal={} f4_graph_equal={} f4_invocations={} f4_changed_files={} parse_cache_equivalence={} parse_cache_hits={} parse_cache_misses={}",
        report.hook_graph_stable,
        report.query_store_backed,
        report.query_graph_loaded_after,
        report.query_store_equivalence,
        report.export_bytes_equal,
        report.export_bytes,
        report.f1_nodes_equivalent,
        report.f1_edges_equivalent,
        report.f1_store_verified,
        report.f3_graph_equal,
        report.f4_graph_equal,
        report.f4_catchup_invocations,
        report.f4_changed_files,
        report.parse_cache_equivalence,
        report.parse_cache_hits,
        report.parse_cache_misses
    );
    println!(
        "token_summary: store_backed={} graph_loaded_after={} deterministic={} expected_symbols={} estimator={} oracle_tokens={} llm_tokens={} ({:.2}% saved) compact_tokens={} ({:.2}% saved) json_tokens={} ({:.2}% saved) markdown_tokens={} ({:.2}% saved)",
        report.token_queries.store_backed,
        report.token_queries.graph_loaded_after,
        report.token_queries.all_deterministic,
        report.token_queries.all_expected_symbols_present,
        report.token_queries.token_estimator,
        report.token_queries.total_oracle_raw_tokens,
        report.token_queries.total_kg_tokens_llm,
        report.token_queries.llm_savings_pct,
        report.token_queries.total_kg_tokens_compact,
        report.token_queries.compact_savings_pct,
        report.token_queries.total_kg_tokens_json,
        report.token_queries.json_savings_pct,
        report.token_queries.total_kg_tokens_markdown,
        report.token_queries.markdown_savings_pct,
    );
    for entry in &report.token_queries.entries {
        println!(
            "token_query.{}.{}: warm_p50={:.4} warm_p95={:.4} cold_p50={:.4} cold_p95={:.4} bytes={} tokens={} oracle_files={} oracle_tokens={} oracle_read_p50={:.4} savings={:.2}% deterministic={} expected_symbols={}",
            entry.task,
            entry.format,
            entry.warm_query_render_ms.p50_ms,
            entry.warm_query_render_ms.p95_ms,
            entry.cold_open_query_render_ms.p50_ms,
            entry.cold_open_query_render_ms.p95_ms,
            entry.output_bytes,
            entry.estimated_tokens,
            entry.oracle_files,
            entry.oracle_raw_tokens,
            entry.oracle_raw_read_ms.p50_ms,
            entry.token_savings_pct,
            entry.deterministic,
            entry.expected_symbols_present,
        );
    }
    if let Some(comparison) = &report.comparison {
        println!(
            "baseline_gate: passed={} threshold={:.2}% failed_metrics={}",
            comparison.passed,
            comparison.max_regression_pct,
            comparison.failed_metrics.join(",")
        );
        for metric in &comparison.metrics {
            if metric.regressed {
                println!(
                    "baseline_regression: {} baseline_p95={:.4} current_p95={:.4} change={:+.2}% waived={}",
                    metric.metric,
                    metric.baseline_p95_ms,
                    metric.current_p95_ms,
                    metric.change_pct,
                    metric.waived
                );
            }
        }
        for token in &comparison.token_comparisons {
            if token.regressed {
                println!(
                    "baseline_token_regression: {} baseline_tokens={} current_tokens={} change={:+.2}% waived={}",
                    token.metric,
                    token.baseline_tokens,
                    token.current_tokens,
                    token.change_pct,
                    token.waived
                );
            }
        }
        for waiver in &comparison.waivers {
            println!("baseline_waiver: {}={}", waiver.metric, waiver.reason);
        }
    }
}

impl BenchReport {
    fn latency_metrics(&self) -> Vec<(&'static str, &Latency)> {
        vec![
            ("hook_1_file_ms", &self.hook_1_file_ms),
            ("hook_10_files_ms", &self.hook_10_files_ms),
            ("hook_100_files_ms", &self.hook_100_files_ms),
            ("query_neighborhood_ms", &self.query_neighborhood_ms),
            ("query_impact_ms", &self.query_impact_ms),
            ("query_overview_ms", &self.query_overview_ms),
            ("cold_open_ms", &self.cold_open_ms),
            ("cold_query_ms", &self.cold_query_ms),
            ("eager_open_ms", &self.eager_open_ms),
            ("export_json_ms", &self.export_json_ms),
            (
                "export_materialized_json_ms",
                &self.export_materialized_json_ms,
            ),
            ("parse_cache_uncached_ms", &self.parse_cache_uncached_ms),
            ("parse_cache_cached_ms", &self.parse_cache_cached_ms),
            ("f1_node_lookup_ms", &self.f1_node_lookup_ms),
            ("f1_node_scan_ms", &self.f1_node_scan_ms),
            ("f1_edge_lookup_ms", &self.f1_edge_lookup_ms),
            ("f1_edge_scan_ms", &self.f1_edge_scan_ms),
            ("f3_rebuild_chunked_ms", &self.f3_rebuild_chunked_ms),
            ("f3_rebuild_single_ms", &self.f3_rebuild_single_ms),
            ("f4_catchup_ms", &self.f4_catchup_ms),
            ("merge_precheck_ms", &self.merge_precheck_ms),
        ]
    }
}

fn validate_correctness(value: &serde_json::Value) -> Result<()> {
    if value["schema_version"] != BENCH_SCHEMA_VERSION {
        bail!("benchmark schema mismatch; regenerate a v{BENCH_SCHEMA_VERSION} baseline");
    }
    for flag in [
        "/encoding/verified",
        "/encoding/file_indices_present",
        "/hook_graph_stable",
        "/query_store_backed",
        "/query_store_equivalence",
        "/export_bytes_equal",
        "/parse_cache_equivalence",
        "/f1_nodes_equivalent",
        "/f1_edges_equivalent",
        "/f1_store_verified",
        "/f3_graph_equal",
        "/f4_graph_equal",
        "/f4_manifest_equal",
        "/token_queries/store_backed",
        "/token_queries/all_deterministic",
        "/token_queries/all_expected_symbols_present",
    ] {
        if value.pointer(flag).and_then(|v| v.as_bool()) != Some(true) {
            bail!("benchmark correctness check failed: {flag}");
        }
    }
    for flag in [
        "/query_graph_loaded_after",
        "/token_queries/graph_loaded_after",
    ] {
        if value.pointer(flag).and_then(|v| v.as_bool()) != Some(false) {
            bail!("benchmark unexpectedly materialized the graph: {flag}");
        }
    }
    let entries = value["token_queries"]["entries"]
        .as_array()
        .context("missing token entries")?;
    if entries.len() != 16
        || entries
            .iter()
            .any(|e| e["deterministic"] != true || e["expected_symbols_present"] != true)
    {
        bail!("benchmark token task parity failed");
    }
    if value["comparison"]["passed"] == false {
        bail!("benchmark baseline previously failed its regression gate");
    }
    Ok(())
}

fn check_sampling(name: &str, baseline: &serde_json::Value, current: &Latency) -> Result<()> {
    if baseline["samples"] != current.samples
        || baseline["ops_per_sample"] != current.ops_per_sample
    {
        bail!("benchmark sampling mismatch: {name}");
    }
    Ok(())
}

fn compare_baseline(
    value: &serde_json::Value,
    report: &BenchReport,
    max_regression_pct: f64,
    waiver_specs: &[String],
) -> Result<BaselineComparison> {
    validate_correctness(value)?;
    let current = serde_json::to_value(report)?;
    validate_correctness(&current)?;
    for field in [
        "workload_id",
        "fixture_files",
        "functions_per_file",
        "chunk_size",
        "iterations",
        "warmup",
        "hook_batch_files",
        "graph_nodes",
        "graph_edges",
        "f4_changed_files",
        "f4_catchup_invocations",
    ] {
        if value[field] != current[field] {
            bail!("benchmark workload mismatch: {field}");
        }
    }
    for field in [
        "target_symbol",
        "callchain_from",
        "callchain_to",
        "token_estimator",
        "oracle_methodology",
    ] {
        if value["token_queries"][field] != current["token_queries"][field] {
            bail!("benchmark token workload mismatch: {field}");
        }
    }

    let metrics = report.latency_metrics();
    let mut token_latency_items: Vec<(String, Latency)> = Vec::new();
    let mut token_count_items: Vec<(String, u64)> = Vec::new();
    for entry in &report.token_queries.entries {
        token_latency_items.push((
            format!("token_{}_{}_warm_ms", entry.task, entry.format),
            entry.warm_query_render_ms,
        ));
        token_latency_items.push((
            format!("token_{}_{}_cold_ms", entry.task, entry.format),
            entry.cold_open_query_render_ms,
        ));
        token_count_items.push((
            format!("token_{}_{}_tokens", entry.task, entry.format),
            entry.estimated_tokens,
        ));
    }

    let mut metric_names: Vec<String> = metrics
        .iter()
        .map(|(name, _)| (*name).to_string())
        .collect();
    for (name, _) in &token_latency_items {
        metric_names.push(name.clone());
    }
    for (name, _) in &token_count_items {
        metric_names.push(name.clone());
    }

    let mut waiver_map = BTreeMap::new();
    let mut waivers = Vec::new();
    for spec in waiver_specs {
        let (metric, reason) = spec
            .split_once('=')
            .ok_or_else(|| anyhow!("invalid --waive '{spec}', expected METRIC=REASON"))?;
        let metric = metric.trim();
        let reason = reason.trim();
        if metric.is_empty() || reason.is_empty() {
            bail!("invalid --waive '{spec}', metric and reason must be non-empty");
        }
        if !metric_names.iter().any(|candidate| candidate == metric) {
            bail!(
                "invalid --waive metric '{metric}'; expected one of {}",
                metric_names.join(", ")
            );
        }
        if waiver_map.contains_key(metric) {
            bail!("duplicate --waive for metric '{metric}'");
        }
        waiver_map.insert(metric.to_string(), reason.to_string());
        waivers.push(RegressionWaiver {
            metric: metric.to_string(),
            reason: reason.to_string(),
        });
    }
    waivers.sort_by(|left, right| left.metric.cmp(&right.metric));

    let mut comparisons = Vec::with_capacity(metrics.len() + token_latency_items.len());
    let mut failed_metrics = Vec::new();
    for (name, latency) in metrics {
        check_sampling(name, &value[name], latency)?;
        let baseline_p95 = value
            .get(name)
            .and_then(|metric| metric.get("p95_ms"))
            .and_then(serde_json::Value::as_f64)
            .ok_or_else(|| anyhow!("baseline report is missing {name}.p95_ms"))?;
        push_latency_comparison(
            name,
            baseline_p95,
            latency.p95_ms,
            max_regression_pct,
            &waiver_map,
            &mut comparisons,
            &mut failed_metrics,
        );
    }

    let baseline_entries = value
        .get("token_queries")
        .and_then(|tq| tq.get("entries"))
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| anyhow!("baseline report is missing token_queries.entries"))?;
    for entry in &report.token_queries.entries {
        let baseline_entry = baseline_entries
            .iter()
            .find(|item| {
                item.get("task").and_then(serde_json::Value::as_str) == Some(entry.task.as_str())
                    && item.get("format").and_then(serde_json::Value::as_str)
                        == Some(entry.format.as_str())
            })
            .ok_or_else(|| {
                anyhow!(
                    "baseline report is missing token_queries entry ({}, {})",
                    entry.task,
                    entry.format
                )
            })?;

        for (suffix, field, latency) in [
            (
                "warm_ms",
                "warm_query_render_ms",
                entry.warm_query_render_ms,
            ),
            (
                "cold_ms",
                "cold_open_query_render_ms",
                entry.cold_open_query_render_ms,
            ),
        ] {
            let metric_name = format!("token_{}_{}_{suffix}", entry.task, entry.format);
            check_sampling(&metric_name, &baseline_entry[field], &latency)?;
            let baseline_p95 = baseline_entry
                .get(field)
                .and_then(|metric| metric.get("p95_ms"))
                .and_then(serde_json::Value::as_f64)
                .ok_or_else(|| {
                    anyhow!(
                        "baseline report is missing token_queries ({}, {}).{field}.p95_ms",
                        entry.task,
                        entry.format
                    )
                })?;
            push_latency_comparison(
                &metric_name,
                baseline_p95,
                latency.p95_ms,
                max_regression_pct,
                &waiver_map,
                &mut comparisons,
                &mut failed_metrics,
            );
        }
    }

    let mut token_comparisons = Vec::with_capacity(report.token_queries.entries.len());
    for entry in &report.token_queries.entries {
        let baseline_entry = baseline_entries
            .iter()
            .find(|item| {
                item.get("task").and_then(serde_json::Value::as_str) == Some(entry.task.as_str())
                    && item.get("format").and_then(serde_json::Value::as_str)
                        == Some(entry.format.as_str())
            })
            .expect("verified above");
        let metric_name = format!("token_{}_{}_tokens", entry.task, entry.format);
        let baseline_tokens = baseline_entry
            .get("estimated_tokens")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                anyhow!(
                    "baseline report is missing token_queries ({}, {}).estimated_tokens",
                    entry.task,
                    entry.format
                )
            })?;
        let current_tokens = entry.estimated_tokens;
        let change_pct = if baseline_tokens == 0 {
            if current_tokens == 0 { 0.0 } else { 100.0 }
        } else {
            ((current_tokens as f64 - baseline_tokens as f64) / baseline_tokens as f64) * 100.0
        };
        let regressed = current_tokens > baseline_tokens
            && (baseline_tokens == 0
                || (current_tokens as f64)
                    > (baseline_tokens as f64) * (1.0 + max_regression_pct / 100.0));
        let waived = regressed && waiver_map.contains_key(&metric_name);
        if regressed && !waived {
            failed_metrics.push(metric_name.clone());
        }
        token_comparisons.push(TokenComparison {
            metric: metric_name,
            baseline_tokens,
            current_tokens,
            change_pct,
            regressed,
            waived,
        });
    }

    Ok(BaselineComparison {
        baseline_schema_version: BENCH_SCHEMA_VERSION,
        max_regression_pct,
        metrics: comparisons,
        token_comparisons,
        waivers,
        passed: failed_metrics.is_empty(),
        failed_metrics,
    })
}

fn push_latency_comparison(
    name: &str,
    baseline_p95: f64,
    current_p95: f64,
    max_regression_pct: f64,
    waiver_map: &BTreeMap<String, String>,
    comparisons: &mut Vec<MetricComparison>,
    failed_metrics: &mut Vec<String>,
) {
    let change_pct = if baseline_p95.abs() <= f64::EPSILON {
        if current_p95.abs() <= f64::EPSILON {
            0.0
        } else {
            100.0
        }
    } else {
        ((current_p95 - baseline_p95) / baseline_p95) * 100.0
    };
    let regressed = current_p95 > baseline_p95
        && (baseline_p95.abs() <= f64::EPSILON
            || current_p95 > baseline_p95 * (1.0 + max_regression_pct / 100.0));
    let waived = regressed && waiver_map.contains_key(name);
    if regressed && !waived {
        failed_metrics.push(name.to_string());
    }
    comparisons.push(MetricComparison {
        metric: name.to_string(),
        baseline_p95_ms: baseline_p95,
        current_p95_ms: current_p95,
        change_pct,
        regressed,
        waived,
    });
}

fn peak_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(value) = line.strip_prefix("VmHWM:") {
                let kib: u64 = value.split_whitespace().next()?.parse().ok()?;
                return Some(kib.saturating_mul(1024));
            }
        }
        None
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        // SAFETY: getrusage writes a valid rusage into the supplied pointer.
        let result = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
        if result != 0 {
            return None;
        }
        // SAFETY: getrusage succeeded and initialized the struct.
        let usage = unsafe { usage.assume_init() };
        let bytes = if cfg!(target_os = "macos") {
            usage.ru_maxrss as u64
        } else {
            (usage.ru_maxrss as u64).saturating_mul(1024)
        };
        Some(bytes)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn small_options() -> BenchOptions {
        BenchOptions {
            iterations: 1,
            files: 8,
            functions: 2,
            warmup: 0,
            chunk_size: 2,
            isolate_memory: false,
            ..BenchOptions::default()
        }
    }

    #[test]
    fn latency_percentiles_are_stable_and_bounded() {
        let latency = Latency::from_samples(vec![4.0, 1.0, 3.0, 2.0]);
        assert_eq!(latency.samples, 4);
        assert_eq!(latency.ops_per_sample, 1);
        assert!((latency.p50_ms - 2.5).abs() < 1e-9);
        assert!((latency.p95_ms - 3.85).abs() < 1e-9);
        assert!((latency.p99_ms - 3.97).abs() < 1e-9);
    }

    #[test]
    fn report_proves_equivalence_and_fixed_shape() {
        let options = normalize_options(small_options());
        let report = run_bench_report_with_options(&options).unwrap();
        assert_eq!(report.schema_version, BENCH_SCHEMA_VERSION);
        assert_eq!(report.fixture_files, options.files);
        assert!(report.graph_nodes > 0);
        assert!(report.store_bytes > 0);
        assert!(report.encoding.raw_bytes > 0);
        assert!(report.encoding.compressed_records > 0);
        assert!(report.encoding.encoded_bytes < report.encoding.raw_bytes);
        assert!(report.encoding.file_indices_present);
        assert!(report.encoding.verified);

        assert!(report.hook_graph_stable);
        assert!(report.query_store_backed);
        assert!(!report.query_graph_loaded_after);
        assert!(report.query_store_equivalence);
        assert!(report.export_bytes_equal);
        assert!(report.export_bytes > 0);
        assert!(!report.export_sha256.is_empty());
        assert!(report.f1_nodes_equivalent);
        assert!(report.f1_edges_equivalent);
        assert!(report.f1_store_verified);
        assert!(report.f3_graph_equal);
        assert!(report.f4_graph_equal);
        assert_eq!(report.f4_changed_files, 8);
        assert_eq!(report.f4_catchup_invocations, 1);
        assert!(report.parse_cache_equivalence);
        assert!(report.parse_cache_hits > 0);
        assert_eq!(report.parse_cache_misses, 0);
        assert!(report.token_queries.store_backed);
        assert!(!report.token_queries.graph_loaded_after);
        assert!(report.token_queries.all_deterministic);
        assert!(report.token_queries.all_expected_symbols_present);
        assert_eq!(report.token_queries.entries.len(), 16);
        assert!(report.token_queries.total_oracle_raw_tokens > 0);
        assert!(report.token_queries.total_kg_tokens_llm > 0);
        for entry in &report.token_queries.entries {
            assert!(entry.output_bytes > 0);
            assert!(entry.estimated_tokens > 0);
            assert!(entry.deterministic);
            assert!(entry.expected_symbols_present);
            assert!(entry.oracle_files > 0);
            assert!(entry.oracle_raw_tokens > 0);
        }

        for (name, latency) in report.latency_metrics() {
            assert_eq!(latency.samples, 1, "samples for {name}");
            assert!(latency.p50_ms >= 0.0, "p50 for {name}");
            assert!(latency.p95_ms >= 0.0, "p95 for {name}");
            assert!(latency.p99_ms >= 0.0, "p99 for {name}");
        }
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["schema_version"], BENCH_SCHEMA_VERSION);
        assert_eq!(json["fixture_files"], options.files);
        assert_eq!(json["encoding"]["compressed_records"].is_number(), true);
        assert_eq!(json["isolated_peak_rss"]["hook"].is_null(), true);
        assert_eq!(json["query_store_backed"], true);
        assert_eq!(json["export_bytes_equal"], true);
        assert_eq!(json["f3_graph_equal"], true);
        assert_eq!(json["f4_graph_equal"], true);
    }

    #[test]
    fn repo_bench_reports_whole_repository_latency_and_tokens() {
        let repo = tempfile::tempdir().unwrap();
        let fixture =
            kg::testing::write_repository(repo.path(), &kg::testing::SyntheticConfig::rust(8, 2))
                .unwrap();
        assert_eq!(fixture.files, 8);
        let options = normalize_options(small_options());
        let report = run_repo_bench_report(&options, repo.path()).unwrap();

        assert_eq!(report.schema_version, REPO_BENCH_SCHEMA_VERSION);
        assert_eq!(report.source_files, 8);
        assert_eq!(report.indexed_files, 8);
        assert!(report.source_files_match);
        assert!(report.repo_raw_bytes > 0);
        assert!(report.repo_raw_tokens > 0);
        assert!(report.graph_nodes > 0);
        assert!(report.graph_edges > 0);
        assert!(report.store_bytes > 0);
        assert!(report.store_verified);
        assert!(report.index_repository_ms.p99_ms >= 0.0);
        assert!(report.query.store_backed);
        assert!(!report.query.graph_loaded_after);
        assert!(report.query.all_deterministic);
        assert!(report.query.all_expected_content_present);
        assert!(report.query.all_json_valid);
        assert_eq!(report.query.entries.len(), 16);
        assert!(report.query.total_oracle_raw_tokens > 0);
        for entry in &report.query.entries {
            assert!(entry.queries > 0);
            assert!(entry.output_bytes > 0);
            assert!(entry.estimated_tokens > 0);
            assert!(entry.deterministic);
            assert!(entry.expected_content_present);
            assert!(entry.json_valid);
            assert!(entry.oracle_files > 0);
            assert!(entry.oracle_unique_files > 0);
            assert!(entry.oracle_raw_bytes > 0);
            assert!(entry.oracle_raw_tokens > 0);
            assert_eq!(
                entry.warm_query_render_ms.samples,
                entry.queries * options.iterations
            );
            assert_eq!(
                entry.cold_open_query_render_ms.samples,
                entry.queries * options.iterations
            );
            assert_eq!(entry.warm_query_render_ms.ops_per_sample, 1);
            assert!(entry.warm_query_render_ms.p99_ms >= entry.warm_query_render_ms.p95_ms);
            assert!(
                entry.cold_open_query_render_ms.p99_ms >= entry.cold_open_query_render_ms.p95_ms
            );
        }
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["schema_version"], REPO_BENCH_SCHEMA_VERSION);
        assert_eq!(json["source_files"], 8);
        assert_eq!(json["token_estimator"], "bytes_div_ceil_4");
        assert_eq!(json["entries"].as_array().unwrap().len(), 16);
        assert!(json["task_targets"].as_array().unwrap().len() > 1);
    }

    #[test]
    fn baseline_aliases_are_rejected_before_running_workers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("before.json");
        let alias = dir.path().join("alias.json");
        fs::write(&path, b"reference").unwrap();
        fs::hard_link(&path, &alias).unwrap();
        for output in [dir.path().join("./before.json"), alias] {
            let options = BenchOptions {
                baseline: Some(path.clone()),
                save_baseline: Some(output),
                ..small_options()
            };
            assert!(
                run_bench(options)
                    .unwrap_err()
                    .to_string()
                    .contains("same file")
            );
            assert_eq!(fs::read(&path).unwrap(), b"reference");
        }
    }

    #[test]
    fn digest_detects_signature_only_changes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "pub fn f() {}").unwrap();
        let mut engine = Engine::open(dir.path()).unwrap();
        engine.index_repository().unwrap();
        let store = engine.store();
        let before = graph_digest(store).unwrap();
        let node = store.nodes_by_name("f").unwrap().pop().unwrap();
        let mut batch = kg::WriteBatch::new();
        batch.put_node(node.with_signature("pub fn f(value: u64)"));
        store.write_batch(&batch).unwrap();
        assert_ne!(graph_digest(store).unwrap(), before);
    }

    #[test]
    fn baseline_gate_rejects_p95_regressions_and_honors_waivers() {
        let options = normalize_options(small_options());
        let report = run_bench_report_with_options(&options).unwrap();
        let mut baseline = serde_json::to_value(&report).unwrap();
        assert_eq!(report.hook_batch_files, [1, 8, 8]);
        for field in [
            "fixture_files",
            "functions_per_file",
            "chunk_size",
            "iterations",
            "warmup",
        ] {
            let mut incompatible = baseline.clone();
            incompatible[field] = serde_json::json!(123);
            assert!(compare_baseline(&incompatible, &report, 100.0, &[]).is_err());
        }
        let mut incorrect = report.clone();
        incorrect.export_bytes_equal = false;
        assert!(compare_baseline(&baseline, &incorrect, 100.0, &[]).is_err());
        let mut wrong = baseline.clone();
        wrong["f4_manifest_equal"] = false.into();
        assert!(compare_baseline(&wrong, &report, 100.0, &[]).is_err());
        let mut changed_sampling = baseline.clone();
        changed_sampling["f3_rebuild_chunked_ms"]["samples"] = 42.into();
        assert!(compare_baseline(&changed_sampling, &report, 100.0, &[]).is_err());
        baseline["hook_1_file_ms"]["p95_ms"] = serde_json::json!(0.0);
        if let Some(entries) = baseline["token_queries"]["entries"].as_array_mut() {
            if let Some(first) = entries.first_mut() {
                first["estimated_tokens"] = serde_json::json!(1);
            }
        }
        let failed = compare_baseline(&baseline, &report, 5.0, &[]).unwrap();
        assert!(!failed.passed);
        assert!(
            failed
                .failed_metrics
                .contains(&"hook_1_file_ms".to_string())
        );
        assert!(
            failed
                .failed_metrics
                .contains(&"token_overview_compact_tokens".to_string())
        );
        let hook_metric = failed
            .metrics
            .iter()
            .find(|metric| metric.metric == "hook_1_file_ms")
            .unwrap();
        assert!(hook_metric.regressed);
        assert!(!hook_metric.waived);

        let waived = compare_baseline(
            &baseline,
            &report,
            5.0,
            &[
                "hook_1_file_ms=documented noise floor".to_string(),
                "token_overview_compact_tokens=documented format expansion".to_string(),
            ],
        )
        .unwrap();
        assert!(waived.passed);
        assert_eq!(waived.waivers.len(), 2);
        assert_eq!(waived.waivers[0].metric, "hook_1_file_ms");
        assert_eq!(waived.waivers[0].reason, "documented noise floor");
        assert_eq!(waived.waivers[1].metric, "token_overview_compact_tokens");
        assert_eq!(waived.waivers[1].reason, "documented format expansion");

        let err = compare_baseline(&baseline, &report, 5.0, &["hook_1_file_ms=".to_string()])
            .unwrap_err();
        assert!(err.to_string().contains("reason must be non-empty"));
    }
}
