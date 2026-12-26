//! Semantic merge pre-check and post-merge graph synchronization.
//!
//! The pre-check is read-only with respect to repository content: it reads the
//! committed trees of the merge base, `ours`, and `theirs`, compares the
//! definitions each side touched, and asks the graph for their blast radii. It
//! may sync the derived graph to the current `HEAD`, but it never writes a
//! working-tree file or `MERGE_HEAD`.
//!
//! The post-merge hook applies the merged path set and records the commit for a
//! fast-forward. A non-fast-forward merge has no commit yet, so it only updates
//! the graph and leaves `last_commit` for the later merge commit.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::Result;
use kg::{
    BlastRadiusOptions, BlastRadiusReport, HookEvent, HookRequest, QueryError, RiskLevel, VcsKind,
};

use super::changes;
use super::config::{KgConfig, RiskThreshold, SemanticCheck};
use super::hooks::{guarded, open_engine};
use super::repo_root;
use super::symbols::{self, SymbolDelta, SymbolInfo};

/// Why two sides are semantically coupled even if their text merges cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConflictKind {
    /// Both sides added, removed, or changed the same definition.
    SameSymbol,
    /// One side changed a symbol; the other changed one of its callers.
    CallerImpact,
    /// Both sides changed the same file, which contains at least one symbol.
    SharedFile,
    /// One side deleted a symbol that the other side's change depends on.
    DeletedSymbol,
}

impl std::fmt::Display for ConflictKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = match self {
            ConflictKind::SameSymbol => "same-symbol",
            ConflictKind::CallerImpact => "caller-impact",
            ConflictKind::SharedFile => "shared-file",
            ConflictKind::DeletedSymbol => "deleted-symbol",
        };
        f.write_str(label)
    }
}

/// One semantic overlap found by the pre-check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticConflict {
    pub kind: ConflictKind,
    /// Root symbol URI, when the rule is symbol-based.
    pub symbol: Option<String>,
    /// Primary file involved in the conflict.
    pub file: String,
    /// Maximum risk of every contributing blast radius.
    pub risk: RiskLevel,
    /// Human-readable explanations, one per contributing observation.
    pub reasons: Vec<String>,
    /// Sorted union of files the contributing blast radii reach.
    pub impacted_files: Vec<String>,
}

/// Deterministic summary printed by the pre-check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticReport {
    pub base: String,
    pub ours: String,
    pub theirs: String,
    pub conflicts: Vec<SemanticConflict>,
    pub max_risk: RiskLevel,
    /// True when the graph could not be synced to `HEAD` before the check.
    pub graph_stale: bool,
    /// At least one traversal reached its configured bounds on either side.
    pub truncated: bool,
    /// Supported source paths that could not be read, decoded, or parsed.
    pub skipped_paths: Vec<String>,
}

/// Run the merge pre-check according to `config.semantic_check`.
///
/// In `warn` mode this prints a concise report and always returns `Ok`. In
/// `strict` mode it returns an error when the report risk meets the configured
/// threshold, or when the graph is unavailable, unless `allow_missing_graph` is
/// set. It must be called before any working-tree file or `MERGE_HEAD` write.
pub fn merge_precheck(
    repo_path: &Path,
    base_hash: &str,
    ours_hash: &str,
    theirs_hash: &str,
    config: &KgConfig,
    allow_missing_graph: bool,
) -> Result<()> {
    if !config.enabled || config.semantic_check == SemanticCheck::Off {
        return Ok(());
    }

    let strict = config.semantic_check == SemanticCheck::Strict;
    let required = strict && !allow_missing_graph;

    let report = guarded("merge pre-check", required, || {
        let root = repo_root(repo_path);

        // A missing store is not the same as an empty one: `Engine::open`
        // creates `graph.redb`, so without this check strict mode would silently
        // rebuild instead of reporting that the graph is unavailable.
        let initialized = matches!(
            kg::status_kg_repository_with_store(root, Some(&config.store_dir))?,
            kg::StatusOutcome::Active { .. }
        );
        if !initialized {
            if required {
                anyhow::bail!("knowledge graph is not initialized (run `rusty graph index`)");
            }
            return Ok(empty_report(base_hash, ours_hash, theirs_hash, true));
        }

        let live_engine = kg::Engine::open_readonly(root, config.engine_config())?;
        let head = crate::repository::get_head_commit(repo_path)?;
        let live_matches_ours = head.as_deref() == Some(ours_hash)
            && super::hooks::fresh(repo_path, config, live_engine.store(), head.as_deref())?;

        if live_matches_ours {
            live_engine.store().verify()?;
            run_precheck(
                repo_path,
                &live_engine,
                base_hash,
                ours_hash,
                theirs_hash,
                config,
                false,
            )
        } else {
            // Build a scratch graph from the committed `ours` tree so the
            // pre-check never mutates the live store or indexes untracked files.
            drop(live_engine);
            let (scratch_engine, scratch_dir) =
                build_scratch_engine_for_commit(root, repo_path, ours_hash, config)?;

            let result = run_precheck(
                repo_path,
                &scratch_engine,
                base_hash,
                ours_hash,
                theirs_hash,
                config,
                false,
            );
            drop(scratch_engine);
            drop(scratch_dir);
            result
        }
    })?;

    let Some(report) = report else {
        return Ok(());
    };

    print_report(&report);

    if required && (!report.skipped_paths.is_empty() || report.truncated) {
        anyhow::bail!(
            "merge blocked: incomplete semantic coverage; check skipped paths and impact limits"
        );
    }

    if strict {
        let threshold = risk_threshold(config.semantic_check_threshold);
        let effective_max = report
            .conflicts
            .iter()
            .map(|c| match c.kind {
                ConflictKind::SameSymbol | ConflictKind::DeletedSymbol => {
                    c.risk.max(RiskLevel::High)
                }
                _ => c.risk,
            })
            .max()
            .unwrap_or(report.max_risk);
        if effective_max >= threshold {
            anyhow::bail!(
                "merge blocked: semantic pre-check risk '{}' meets the configured '{}' threshold",
                effective_max,
                threshold
            );
        }
    }

    Ok(())
}

/// Apply the merged path set to the graph.
///
/// `commit` is `Some(target)` for a fast-forward, which records `last_commit`.
/// A non-fast-forward merge passes `None`: the merge commit does not exist yet,
/// so its post-commit hook records the final tree instead.
pub fn on_merge_applied(
    repo_path: &Path,
    commit: Option<&str>,
    changed: &[String],
    config: &KgConfig,
) -> Result<()> {
    if !config.enabled {
        return Ok(());
    }

    if let Some(commit) = commit {
        return guarded("merge", config.required, || {
            super::hooks::reconcile_to_commit(repo_path, commit, HookEvent::PostMerge, config)
        })
        .map(|_| ());
    }

    guarded("merge", config.required, || {
        let mut engine = open_engine(repo_root(repo_path), config)?;

        if changed.is_empty() {
            // An explicit empty list would make `run_hook` fall back to VCS
            // discovery and could spawn `rusty`; handle it directly instead.
            return Ok(());
        }

        let root = repo_root(repo_path);
        let clean_changed: Vec<String> = changed
            .iter()
            .filter(|path| {
                !std::fs::read_to_string(root.join(path))
                    .map(|s| s.contains("<<<<<<<"))
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        if clean_changed.is_empty() {
            return Ok(());
        }

        let request =
            HookRequest::new(VcsKind::Rusty, HookEvent::PostMerge).with_files(clean_changed);

        super::hooks::worktree(&engine)?;
        let report = engine.run_hook(&request)?;
        if !report.failures.is_empty() {
            let errors = report
                .failures
                .iter()
                .map(|f| format!("{}: {}", f.path, f.message))
                .collect::<Vec<_>>()
                .join("; ");
            anyhow::bail!(
                "merge applied but graph synchronization failed: {errors}; retry with `rusty graph hook` after committing"
            );
        }

        Ok(())
    })?;

    Ok(())
}

/// Restore the graph after an aborted merge.
///
/// The `last_commit` cursor is not trustworthy here (a non-fast-forward merge
/// leaves it at `HEAD` while the graph contains the merged tree), so rebuild
/// from the restored working tree. A graph failure only warns: the working tree
/// is already restored, and a later commit/checkout catches up.
pub fn on_merge_abort(repo_path: &Path, head_hash: &str, config: &KgConfig) -> Result<()> {
    if !config.enabled {
        return Ok(());
    }

    guarded("merge abort", config.required, || {
        super::hooks::reconcile_to_commit(repo_path, head_hash, HookEvent::PostCheckout, config)
    })?;

    Ok(())
}

pub(crate) fn run_precheck(
    repo_path: &Path,
    engine: &kg::Engine,
    base_hash: &str,
    ours_hash: &str,
    theirs_hash: &str,
    config: &KgConfig,
    graph_stale: bool,
) -> Result<SemanticReport> {
    let base = crate::commit::get_commit(repo_path, base_hash)?;
    let ours = crate::commit::get_commit(repo_path, ours_hash)?;
    let theirs = crate::commit::get_commit(repo_path, theirs_hash)?;

    let base_files = crate::tree::load_tree_files(repo_path, &base.tree)?;
    let ours_files = crate::tree::load_tree_files(repo_path, &ours.tree)?;
    let theirs_files = crate::tree::load_tree_files(repo_path, &theirs.tree)?;

    let ours_diff = changes::diff_tree_maps(&base_files, &ours_files);
    let theirs_diff = changes::diff_tree_maps(&base_files, &theirs_files);

    let ours_changed: BTreeSet<String> = ours_diff.touched_paths().into_iter().collect();
    let theirs_changed: BTreeSet<String> = theirs_diff.touched_paths().into_iter().collect();

    let registry = kg::LanguageRegistry::new()?;
    let repo_name = engine.repo_name();
    let parse_cache = symbols::SymbolParseCache::new();

    let mut skipped = BTreeSet::new();

    let (base_for_ours, paths) = symbols::symbols_in_tree_files_with_skipped_cached(
        repo_path,
        &base_files,
        &to_vec(&ours_changed),
        &registry,
        repo_name,
        &parse_cache,
    );
    skipped.extend(paths);

    let (ours_symbols, paths) = symbols::symbols_in_tree_files_with_skipped_cached(
        repo_path,
        &ours_files,
        &to_vec(&ours_changed),
        &registry,
        repo_name,
        &parse_cache,
    );
    skipped.extend(paths);

    let (base_for_theirs, paths) = symbols::symbols_in_tree_files_with_skipped_cached(
        repo_path,
        &base_files,
        &to_vec(&theirs_changed),
        &registry,
        repo_name,
        &parse_cache,
    );
    skipped.extend(paths);

    let (theirs_symbols, paths) = symbols::symbols_in_tree_files_with_skipped_cached(
        repo_path,
        &theirs_files,
        &to_vec(&theirs_changed),
        &registry,
        repo_name,
        &parse_cache,
    );
    skipped.extend(paths);

    let ours_delta = symbols::delta(&base_for_ours, &ours_symbols);
    let theirs_delta = symbols::delta(&base_for_theirs, &theirs_symbols);

    // A URI may appear in any of the four maps (for example, a symbol deleted
    // on both sides only exists in the base maps). Keep the first copy; the
    // rules only need its file path.
    let mut all_symbols = base_for_ours;
    for (uri, info) in base_for_theirs {
        all_symbols.entry(uri).or_insert(info);
    }
    for (uri, info) in ours_symbols {
        all_symbols.entry(uri).or_insert(info);
    }
    for (uri, info) in theirs_symbols {
        all_symbols.entry(uri).or_insert(info);
    }

    // A skipped source file may still contain definitions we could not read.
    // Treat it like a symbol-bearing file so the shared-file rule applies, as
    // the plan requires for parse/encoding failures.
    let files_with_symbols: BTreeSet<String> = all_symbols
        .values()
        .map(|info| info.file_path.clone())
        .chain(skipped.iter().cloned())
        .collect();

    let opts = BlastRadiusOptions {
        max_depth: config.max_impact_depth,
        max_nodes: config.max_impact_nodes,
        include_structural: false,
    };
    let query = engine.query();
    let mut ours_reports = reports_for(&query, ours_delta.touched(), &opts)?;

    // Also build a scratch graph for `theirs` so new callers/symbols introduced
    // on `theirs` are visible during impact analysis.
    let (theirs_engine, theirs_scratch_dir) = build_scratch_engine_for_commit_with_files(
        repo_root(repo_path),
        repo_path,
        theirs_hash,
        &theirs.tree,
        &theirs_files,
        config,
    )?;
    let theirs_query = theirs_engine.query();
    let mut theirs_reports = reports_for(&theirs_query, theirs_delta.touched(), &opts)?;
    let theirs_side_on_ours = reports_for(&theirs_query, ours_delta.touched(), &opts)?;
    merge_reports(&mut ours_reports, theirs_side_on_ours);
    let ours_side_on_theirs = reports_for(&query, theirs_delta.touched(), &opts)?;
    merge_reports(&mut theirs_reports, ours_side_on_theirs);
    drop(theirs_engine);
    drop(theirs_scratch_dir);

    let conflicts = evaluate(
        &ours_changed,
        &theirs_changed,
        &ours_delta,
        &theirs_delta,
        &all_symbols,
        &files_with_symbols,
        &ours_reports,
        &theirs_reports,
    );

    let max_risk = conflicts
        .iter()
        .map(|conflict| conflict.risk)
        .max()
        .unwrap_or(RiskLevel::Low);

    Ok(SemanticReport {
        base: base_hash.to_string(),
        ours: ours_hash.to_string(),
        theirs: theirs_hash.to_string(),
        conflicts,
        max_risk,
        graph_stale,
        truncated: ours_reports
            .values()
            .chain(theirs_reports.values())
            .any(|r| r.truncated),
        skipped_paths: skipped.into_iter().collect(),
    })
}

#[allow(clippy::too_many_arguments)]
fn evaluate(
    ours_changed: &BTreeSet<String>,
    theirs_changed: &BTreeSet<String>,
    ours_delta: &SymbolDelta,
    theirs_delta: &SymbolDelta,
    all_symbols: &BTreeMap<String, SymbolInfo>,
    files_with_symbols: &BTreeSet<String>,
    ours_reports: &BTreeMap<String, BlastRadiusReport>,
    theirs_reports: &BTreeMap<String, BlastRadiusReport>,
) -> Vec<SemanticConflict> {
    let ours_touched = ours_delta.touched();
    let theirs_touched = theirs_delta.touched();
    let mut conflicts: BTreeMap<(ConflictKind, Option<String>, String), SemanticConflict> =
        BTreeMap::new();

    // Rule 1: the same definition changed on both sides.
    for uri in ours_touched.intersection(&theirs_touched) {
        let file = symbol_file(all_symbols, uri);
        let risk = combined_risk(ours_reports.get(uri), theirs_reports.get(uri));
        add_conflict(
            &mut conflicts,
            ConflictKind::SameSymbol,
            Some(uri),
            &file,
            risk,
            format!("same symbol modified on both sides: {uri}"),
            std::slice::from_ref(&file),
        );
    }

    // Rule 2 (and the explicit rule 4): a change on one side reaches a caller
    // or dependent touched on the other side.
    for (uri, report) in ours_reports {
        for dependent in dependents(report) {
            let in_theirs = theirs_touched.contains(&dependent.uri)
                || theirs_changed.contains(&dependent.file_path);
            if !in_theirs {
                continue;
            }

            if ours_delta.removed.contains(uri) {
                add_conflict(
                    &mut conflicts,
                    ConflictKind::DeletedSymbol,
                    Some(uri),
                    &dependent.file_path,
                    report.risk,
                    format!(
                        "ours deletes {uri}; theirs calls dependent {}",
                        dependent.uri
                    ),
                    &report.impacted_files,
                );
            } else if theirs_delta.removed.contains(&dependent.uri) {
                add_conflict(
                    &mut conflicts,
                    ConflictKind::DeletedSymbol,
                    Some(uri),
                    &dependent.file_path,
                    report.risk,
                    format!(
                        "ours changes {uri}; theirs deletes dependent {}",
                        dependent.uri
                    ),
                    &report.impacted_files,
                );
            } else {
                add_conflict(
                    &mut conflicts,
                    ConflictKind::CallerImpact,
                    Some(uri),
                    &dependent.file_path,
                    report.risk,
                    format!(
                        "ours changes {uri}; theirs changes a caller in {}",
                        dependent.file_path
                    ),
                    &report.impacted_files,
                );
            }
        }
    }

    for (uri, report) in theirs_reports {
        for dependent in dependents(report) {
            let in_ours = ours_touched.contains(&dependent.uri)
                || ours_changed.contains(&dependent.file_path);
            if !in_ours {
                continue;
            }

            if theirs_delta.removed.contains(uri) {
                add_conflict(
                    &mut conflicts,
                    ConflictKind::DeletedSymbol,
                    Some(uri),
                    &dependent.file_path,
                    report.risk,
                    format!(
                        "theirs deletes {uri}; ours calls dependent {}",
                        dependent.uri
                    ),
                    &report.impacted_files,
                );
            } else if ours_delta.removed.contains(&dependent.uri) {
                add_conflict(
                    &mut conflicts,
                    ConflictKind::DeletedSymbol,
                    Some(uri),
                    &dependent.file_path,
                    report.risk,
                    format!(
                        "theirs changes {uri}; ours deletes dependent {}",
                        dependent.uri
                    ),
                    &report.impacted_files,
                );
            } else {
                add_conflict(
                    &mut conflicts,
                    ConflictKind::CallerImpact,
                    Some(uri),
                    &dependent.file_path,
                    report.risk,
                    format!(
                        "theirs changes {uri}; ours changes a caller in {}",
                        dependent.file_path
                    ),
                    &report.impacted_files,
                );
            }
        }
    }

    // Rule 3: both sides touched a file that defines at least one symbol.
    for path in ours_changed.intersection(theirs_changed) {
        if !files_with_symbols.contains(path) {
            continue;
        }
        add_conflict(
            &mut conflicts,
            ConflictKind::SharedFile,
            None,
            path,
            RiskLevel::Medium,
            format!("file changed on both sides: {path}"),
            std::slice::from_ref(path),
        );
    }

    let mut result: Vec<SemanticConflict> = conflicts.into_values().collect();
    for conflict in &mut result {
        conflict.impacted_files.sort();
        conflict.impacted_files.dedup();
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn add_conflict(
    conflicts: &mut BTreeMap<(ConflictKind, Option<String>, String), SemanticConflict>,
    kind: ConflictKind,
    symbol: Option<&str>,
    file: &str,
    risk: RiskLevel,
    reason: String,
    impacted_files: &[String],
) {
    let key = (kind, symbol.map(str::to_string), file.to_string());
    let entry = conflicts.entry(key).or_insert_with(|| SemanticConflict {
        kind,
        symbol: symbol.map(str::to_string),
        file: file.to_string(),
        risk,
        reasons: Vec::new(),
        impacted_files: Vec::new(),
    });

    if risk > entry.risk {
        entry.risk = risk;
    }
    if !entry.reasons.contains(&reason) {
        entry.reasons.push(reason);
    }
    for path in impacted_files {
        if !entry.impacted_files.contains(path) {
            entry.impacted_files.push(path.clone());
        }
    }
}

fn dependents(report: &BlastRadiusReport) -> impl Iterator<Item = &kg::SymbolRef> {
    report
        .direct_callers
        .iter()
        .chain(&report.transitive_dependents)
}

fn combined_risk(
    ours: Option<&BlastRadiusReport>,
    theirs: Option<&BlastRadiusReport>,
) -> RiskLevel {
    let mut risk = RiskLevel::Low;
    for report in [ours, theirs].into_iter().flatten() {
        if report.risk > risk {
            risk = report.risk;
        }
    }
    risk
}

fn symbol_file(symbols: &BTreeMap<String, SymbolInfo>, uri: &str) -> String {
    symbols
        .get(uri)
        .map(|info| info.file_path.clone())
        .unwrap_or_default()
}

fn merge_reports(
    base: &mut BTreeMap<String, BlastRadiusReport>,
    incoming: BTreeMap<String, BlastRadiusReport>,
) {
    fn union(dest: &mut Vec<kg::SymbolRef>, more: Vec<kg::SymbolRef>) {
        dest.extend(more);
        dest.sort_by(|a, b| a.uri.cmp(&b.uri));
        dest.dedup_by(|a, b| a.uri == b.uri);
    }
    for (uri, report) in incoming {
        let Some(existing) = base.get_mut(&uri) else {
            base.insert(uri, report);
            continue;
        };
        existing.risk = existing.risk.max(report.risk);
        existing.truncated |= report.truncated;
        existing.max_depth = existing.max_depth.max(report.max_depth);
        union(&mut existing.roots, report.roots);
        union(&mut existing.direct_callers, report.direct_callers);
        union(
            &mut existing.transitive_dependents,
            report.transitive_dependents,
        );
        let direct: BTreeSet<_> = existing
            .direct_callers
            .iter()
            .map(|s| s.uri.as_str())
            .collect();
        existing
            .transitive_dependents
            .retain(|s| !direct.contains(s.uri.as_str()));
        for (items, other) in [
            (&mut existing.impacted_files, report.impacted_files),
            (&mut existing.risk_reasons, report.risk_reasons),
        ] {
            items.extend(other);
            items.sort();
            items.dedup();
        }
    }
}

fn reports_for(
    query: &kg::QueryEngine<'_>,
    uris: BTreeSet<String>,
    opts: &BlastRadiusOptions,
) -> Result<BTreeMap<String, BlastRadiusReport>> {
    let mut reports = BTreeMap::new();

    for uri in uris {
        match query.blast_radius_all(&uri, opts.clone()) {
            Ok(report) => {
                reports.insert(uri, report);
            }
            // A symbol that exists only on the other side is absent from the
            // current graph, so it has no callers to warn about yet.
            Err(QueryError::UnknownSymbol { .. }) => {}
            Err(error) => return Err(error.into()),
        }
    }

    Ok(reports)
}

fn build_scratch_engine_for_commit(
    root: &Path,
    repo_path: &Path,
    commit_hash: &str,
    config: &KgConfig,
) -> Result<(kg::Engine, tempfile::TempDir)> {
    crate::path_check::validate_object_hash(commit_hash)?;
    let commit = crate::commit::get_commit(repo_path, commit_hash)?;
    let files = crate::tree::load_tree_files(repo_path, &commit.tree)?;
    build_scratch_engine_for_commit_with_files(
        root,
        repo_path,
        commit_hash,
        &commit.tree,
        &files,
        config,
    )
}

fn build_scratch_engine_for_commit_with_files(
    root: &Path,
    repo_path: &Path,
    commit_hash: &str,
    _tree_hash: &str,
    files: &BTreeMap<String, String>,
    config: &KgConfig,
) -> Result<(kg::Engine, tempfile::TempDir)> {
    crate::path_check::validate_object_hash(commit_hash)?;
    let scratch_dir = tempfile::Builder::new()
        .prefix("rusty-kg-precheck-")
        .tempdir()?;
    let mut scratch_config = config.engine_config();
    scratch_config.store_dir = scratch_dir.path().to_path_buf();
    let mut scratch_engine = kg::Engine::open_with_config(root, scratch_config)?;
    super::hooks::sync_snapshot(
        &mut scratch_engine,
        repo_path,
        config,
        commit_hash,
        files,
        usize::MAX,
    )?;
    anyhow::ensure!(
        !scratch_engine.store().is_stale()?,
        "incomplete semantic graph for {commit_hash}: excluded source paths"
    );
    scratch_engine.store().verify()?;
    Ok((scratch_engine, scratch_dir))
}

fn empty_report(base: &str, ours: &str, theirs: &str, graph_stale: bool) -> SemanticReport {
    SemanticReport {
        base: base.to_string(),
        ours: ours.to_string(),
        theirs: theirs.to_string(),
        conflicts: Vec::new(),
        max_risk: RiskLevel::Low,
        graph_stale,
        truncated: false,
        skipped_paths: Vec::new(),
    }
}

fn print_report(report: &SemanticReport) {
    if report.graph_stale {
        eprintln!(
            "warning: knowledge graph may be missing or stale; \
             the merge pre-check is advisory only"
        );
    }

    if report.truncated {
        eprintln!("warning: semantic impact traversal reached its configured limits");
    }
    if !report.skipped_paths.is_empty() {
        eprintln!(
            "warning: semantic analysis skipped: {}",
            report.skipped_paths.join(", ")
        );
    }
    if report.conflicts.is_empty() {
        return;
    }

    eprintln!(
        "knowledge graph: {} semantic conflict(s), max risk '{}'",
        report.conflicts.len(),
        report.max_risk
    );

    for conflict in &report.conflicts {
        eprintln!(
            "  [{}] {} (risk: {})",
            conflict.kind, conflict.file, conflict.risk
        );
        for reason in &conflict.reasons {
            eprintln!("    - {reason}");
        }
    }

    eprintln!(
        "  note: this check is structural, not type-aware; \
         set semantic_check = \"strict\" to block on risk"
    );
}

fn risk_threshold(threshold: RiskThreshold) -> RiskLevel {
    match threshold {
        RiskThreshold::Low => RiskLevel::Low,
        RiskThreshold::Medium => RiskLevel::Medium,
        RiskThreshold::High => RiskLevel::High,
        RiskThreshold::Critical => RiskLevel::Critical,
    }
}

fn to_vec(paths: &BTreeSet<String>) -> Vec<String> {
    paths.iter().cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kg::SymbolRef;
    use tempfile::tempdir;

    fn symbol(uri: &str, file: &str) -> SymbolInfo {
        SymbolInfo {
            uri: uri.to_string(),
            file_path: file.to_string(),
            name: uri.rsplit('#').next().unwrap_or(uri).to_string(),
            kind: kg::NodeKind::Function,
            signature: None,
            body_hash: "hash".to_string(),
        }
    }

    fn symbol_ref(uri: &str, file: &str) -> SymbolRef {
        SymbolRef {
            uri: uri.to_string(),
            repo: "repo".to_string(),
            name: uri.rsplit('#').next().unwrap_or(uri).to_string(),
            qualified_name: uri.to_string(),
            kind: kg::NodeKind::Function,
            file_path: file.to_string(),
            language: "rust".to_string(),
            start_line: 1,
            end_line: 1,
            signature: None,
            docstring: None,
        }
    }

    fn report(
        root: &str,
        file: &str,
        callers: Vec<SymbolRef>,
        risk: RiskLevel,
    ) -> BlastRadiusReport {
        BlastRadiusReport {
            root: symbol_ref(root, file),
            roots: vec![symbol_ref(root, file)],
            direct_callers: callers,
            transitive_dependents: Vec::new(),
            impacted_files: vec![file.to_string()],
            risk,
            risk_reasons: Vec::new(),
            truncated: false,
            max_depth: 8,
        }
    }

    fn map(entries: &[(&str, &str)]) -> BTreeMap<String, SymbolInfo> {
        entries
            .iter()
            .map(|(uri, file)| ((*uri).to_string(), symbol(uri, file)))
            .collect()
    }

    #[test]
    fn combined_reports_keep_both_sides_and_highest_risk() {
        let mut ours = report(
            "save",
            "lib.rs",
            vec![symbol_ref("a", "a.rs")],
            RiskLevel::Critical,
        );
        ours.transitive_dependents.push(symbol_ref("b", "b.rs"));
        ours.truncated = true;
        ours.risk_reasons.push("critical".into());
        let mut theirs = report(
            "save",
            "lib.rs",
            vec![symbol_ref("b", "b.rs"), symbol_ref("c", "c.rs")],
            RiskLevel::Low,
        );
        theirs.transitive_dependents.push(symbol_ref("d", "d.rs"));
        theirs.impacted_files.push("d.rs".into());
        theirs.risk_reasons.push("other".into());
        let mut combined = BTreeMap::from([("save".into(), ours)]);
        merge_reports(&mut combined, BTreeMap::from([("save".into(), theirs)]));
        let merged = &combined["save"];
        assert_eq!(merged.risk, RiskLevel::Critical);
        assert!(merged.truncated);
        assert_eq!(
            merged
                .direct_callers
                .iter()
                .map(|s| s.uri.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert_eq!(merged.transitive_dependents, [symbol_ref("d", "d.rs")]);
        assert_eq!(merged.risk_reasons, ["critical", "other"]);
        assert_eq!(merged.impacted_files, ["d.rs", "lib.rs"]);
    }

    fn set(paths: &[&str]) -> BTreeSet<String> {
        paths.iter().map(|path| (*path).to_string()).collect()
    }

    fn delta(added: &[&str], removed: &[&str], modified: &[&str]) -> SymbolDelta {
        SymbolDelta {
            added: added.iter().map(|uri| (*uri).to_string()).collect(),
            removed: removed.iter().map(|uri| (*uri).to_string()).collect(),
            modified: modified.iter().map(|uri| (*uri).to_string()).collect(),
        }
    }

    #[test]
    fn same_symbol_on_both_sides_is_reported() {
        let uri = "sym://repo/src/lib.rs#save:fn";
        let all = map(&[(uri, "src/lib.rs")]);
        let conflicts = evaluate(
            &set(&["src/lib.rs"]),
            &set(&["src/lib.rs"]),
            &delta(&[], &[], &[uri]),
            &delta(&[], &[], &[uri]),
            &all,
            &set(&["src/lib.rs"]),
            &BTreeMap::new(),
            &BTreeMap::new(),
        );

        let same = conflicts
            .iter()
            .find(|conflict| conflict.kind == ConflictKind::SameSymbol)
            .expect("same-symbol conflict");
        assert_eq!(same.file, "src/lib.rs");
        assert_eq!(same.symbol.as_deref(), Some(uri));
        // The shared-file rule fires independently for the same path.
        assert!(
            conflicts
                .iter()
                .any(|conflict| conflict.kind == ConflictKind::SharedFile)
        );
    }

    #[test]
    fn cross_side_caller_impact_is_reported() {
        let root = "sym://repo/src/lib.rs#save:fn";
        let caller = "sym://repo/src/main.rs#run:fn";
        let mut ours_reports = BTreeMap::new();
        ours_reports.insert(
            root.to_string(),
            report(
                root,
                "src/lib.rs",
                vec![symbol_ref(caller, "src/main.rs")],
                RiskLevel::High,
            ),
        );

        let conflicts = evaluate(
            &set(&["src/lib.rs"]),
            &set(&["src/main.rs"]),
            &delta(&[], &[], &[root]),
            &delta(&[], &[], &[caller]),
            &map(&[(root, "src/lib.rs"), (caller, "src/main.rs")]),
            &set(&["src/lib.rs", "src/main.rs"]),
            &ours_reports,
            &BTreeMap::new(),
        );

        assert!(
            conflicts
                .iter()
                .any(|conflict| conflict.kind == ConflictKind::CallerImpact
                    && conflict.symbol.as_deref() == Some(root)
                    && conflict.file == "src/main.rs"
                    && conflict.risk == RiskLevel::High)
        );
    }

    #[test]
    fn deleted_symbol_dependent_is_labelled() {
        let root = "sym://repo/src/lib.rs#save:fn";
        let removed = "sym://repo/src/main.rs#run:fn";
        let mut ours_reports = BTreeMap::new();
        ours_reports.insert(
            root.to_string(),
            report(
                root,
                "src/lib.rs",
                vec![symbol_ref(removed, "src/main.rs")],
                RiskLevel::Medium,
            ),
        );

        let conflicts = evaluate(
            &set(&["src/lib.rs"]),
            &set(&["src/main.rs"]),
            &delta(&[], &[], &[root]),
            &delta(&[], &[removed], &[]),
            &map(&[(root, "src/lib.rs"), (removed, "src/main.rs")]),
            &set(&["src/lib.rs", "src/main.rs"]),
            &ours_reports,
            &BTreeMap::new(),
        );

        assert!(
            conflicts
                .iter()
                .any(|conflict| conflict.kind == ConflictKind::DeletedSymbol
                    && conflict.symbol.as_deref() == Some(root))
        );
        assert!(
            !conflicts
                .iter()
                .any(|conflict| conflict.kind == ConflictKind::CallerImpact)
        );
    }

    #[test]
    fn shared_file_with_symbols_is_at_least_medium() {
        let uri = "sym://repo/src/lib.rs#save:fn";
        let conflicts = evaluate(
            &set(&["src/lib.rs"]),
            &set(&["src/lib.rs"]),
            &delta(&[], &[], &[uri]),
            &delta(&[], &[], &[]),
            &map(&[(uri, "src/lib.rs")]),
            &set(&["src/lib.rs"]),
            &BTreeMap::new(),
            &BTreeMap::new(),
        );

        let shared = conflicts
            .iter()
            .find(|conflict| conflict.kind == ConflictKind::SharedFile)
            .expect("shared-file conflict");
        assert_eq!(shared.risk, RiskLevel::Medium);
    }

    #[test]
    fn shared_file_without_symbols_is_not_reported() {
        let conflicts = evaluate(
            &set(&["README.md"]),
            &set(&["README.md"]),
            &delta(&[], &[], &[]),
            &delta(&[], &[], &[]),
            &BTreeMap::new(),
            &BTreeSet::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
        );

        assert!(conflicts.is_empty());
    }

    #[test]
    fn risk_threshold_maps_to_graph_levels() {
        assert_eq!(risk_threshold(RiskThreshold::Low), RiskLevel::Low);
        assert_eq!(risk_threshold(RiskThreshold::Medium), RiskLevel::Medium);
        assert_eq!(risk_threshold(RiskThreshold::High), RiskLevel::High);
        assert_eq!(risk_threshold(RiskThreshold::Critical), RiskLevel::Critical);
    }

    fn write_and_stage(dir: &Path, repo_path: &Path, rel: &str, content: &str) {
        let full = dir.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&full, content).unwrap();

        let hash = crate::objects::hash_objects(&full, repo_path).unwrap();
        let mut index = crate::index::Index::load(repo_path).unwrap();
        index.add(rel.to_string(), hash);
        index.save(repo_path).unwrap();
    }

    fn graph_has_signature(root: &Path, file: &str, name: &str, signature: &str) -> bool {
        let engine =
            kg::Engine::open_with_config(root, KgConfig::default().engine_config()).unwrap();
        engine
            .graph()
            .unwrap()
            .find_nodes_by_file(file)
            .iter()
            .any(|index| {
                engine
                    .graph()
                    .unwrap()
                    .get_node(*index)
                    .is_some_and(|node| node.name() == name && node.signature() == Some(signature))
            })
    }

    #[test]
    fn merge_warns_and_syncs_then_abort_rebuilds() {
        let dir = tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();

        write_and_stage(dir.path(), &repo_path, "src/lib.rs", "pub fn save() {}\n");
        write_and_stage(
            dir.path(),
            &repo_path,
            "src/main.rs",
            "pub fn run() { save(); }\n",
        );
        crate::commit::create_commit(&repo_path, "initial".to_string()).unwrap();
        crate::branch::create_branch(&repo_path, "feature").unwrap();

        write_and_stage(
            dir.path(),
            &repo_path,
            "src/lib.rs",
            "pub fn save(x: u32) {}\n",
        );
        crate::commit::create_commit(&repo_path, "main changes save".to_string()).unwrap();

        crate::checkout::checkout(&repo_path, "feature").unwrap();
        write_and_stage(
            dir.path(),
            &repo_path,
            "src/main.rs",
            "pub fn run() { save(); extra(); }\n",
        );
        crate::commit::create_commit(&repo_path, "feature changes caller".to_string()).unwrap();

        crate::checkout::checkout(&repo_path, "main").unwrap();

        // Warn mode (default) proceeds despite the caller-impact warning.
        crate::merge::merge(&repo_path, "feature", false).unwrap();
        assert!(repo_path.join("MERGE_HEAD").exists());
        assert!(graph_has_signature(
            dir.path(),
            "src/lib.rs",
            "save",
            "pub fn save(x: u32)"
        ));
        assert!(graph_has_signature(
            dir.path(),
            "src/main.rs",
            "run",
            "pub fn run()"
        ));

        // Abort restores HEAD's tree and rebuilds the graph from it.
        crate::merge::merge_abort(&repo_path).unwrap();
        assert!(!repo_path.join("MERGE_HEAD").exists());
        assert!(graph_has_signature(
            dir.path(),
            "src/lib.rs",
            "save",
            "pub fn save(x: u32)"
        ));
    }

    #[test]
    fn strict_precheck_rejects_incomplete_coverage_even_when_cursor_matches() {
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::repository::init_at(dir.path()).unwrap();
        write_and_stage(dir.path(), &repo, "lib.rs", "pub fn old() {}\n");
        let base = crate::commit::create_commit(&repo, "base".into()).unwrap();
        let file = dir.path().join("lib.rs");
        std::fs::write(&file, [0xff]).unwrap();
        let mut index = crate::index::Index::load(&repo).unwrap();
        index.add(
            "lib.rs".into(),
            crate::objects::hash_objects(&file, &repo).unwrap(),
        );
        index.save(&repo).unwrap();
        let ours = crate::commit::create_commit(&repo, "excluded".into()).unwrap();
        let config = KgConfig {
            semantic_check: SemanticCheck::Strict,
            ..Default::default()
        };
        let path = config.engine_config().resolve_graph_path(dir.path());
        assert_eq!(
            kg::GraphStore::open_existing(&path)
                .unwrap()
                .last_commit()
                .unwrap()
                .as_deref(),
            Some(ours.as_str())
        );
        let bytes = std::fs::read(&path).unwrap();
        let error = merge_precheck(&repo, &base, &ours, &base, &config, false).unwrap_err();
        assert!(format!("{error:#}").contains("incomplete semantic graph"));
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn scratch_engine_rejects_unsafe_hash_and_cleans_up_on_drop() {
        let dir = tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();
        write_and_stage(dir.path(), &repo_path, "src/lib.rs", "pub fn ok() {}\n");
        let commit_hash = crate::commit::create_commit(&repo_path, "initial".to_string()).unwrap();

        let config = KgConfig::default();
        let err = build_scratch_engine_for_commit(dir.path(), &repo_path, "../escape", &config)
            .err()
            .expect("traversal hash must be rejected");
        assert!(err.to_string().contains("unsafe object hash"));

        let (engine, scratch_dir) =
            build_scratch_engine_for_commit(dir.path(), &repo_path, &commit_hash, &config).unwrap();
        let scratch_path = scratch_dir.path().to_path_buf();
        assert!(scratch_path.exists());
        drop(engine);
        drop(scratch_dir);
        assert!(!scratch_path.exists());
    }

    #[test]
    fn theirs_new_caller_of_ours_modified_is_reported() {
        let dir = tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();

        write_and_stage(dir.path(), &repo_path, "src/lib.rs", "pub fn save() {}\n");
        let base = crate::commit::create_commit(&repo_path, "base".to_string()).unwrap();
        crate::branch::create_branch(&repo_path, "feature").unwrap();

        write_and_stage(
            dir.path(),
            &repo_path,
            "src/lib.rs",
            "pub fn save(x: u32) {}\n",
        );
        let ours =
            crate::commit::create_commit(&repo_path, "ours modifies save".to_string()).unwrap();

        crate::checkout::checkout(&repo_path, "feature").unwrap();
        write_and_stage(
            dir.path(),
            &repo_path,
            "src/main.rs",
            "pub fn run() { save(); }\n",
        );
        let theirs =
            crate::commit::create_commit(&repo_path, "theirs adds caller".to_string()).unwrap();

        crate::checkout::checkout(&repo_path, "main").unwrap();
        let config = KgConfig::default();
        let engine = open_engine(dir.path(), &config).unwrap();
        let report =
            run_precheck(&repo_path, &engine, &base, &ours, &theirs, &config, false).unwrap();

        assert!(
            report.conflicts.iter().any(|c| {
                c.kind == ConflictKind::CallerImpact
                    && c.file == "src/main.rs"
                    && c.symbol.as_deref().is_some_and(|s| s.contains("save"))
            }),
            "unexpected conflicts: {:?}",
            report.conflicts
        );
    }

    #[test]
    fn theirs_deleted_symbol_ours_new_call_is_reported() {
        let dir = tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();

        write_and_stage(dir.path(), &repo_path, "src/lib.rs", "pub fn helper() {}\n");
        write_and_stage(dir.path(), &repo_path, "src/main.rs", "pub fn run() {}\n");
        let base = crate::commit::create_commit(&repo_path, "base".to_string()).unwrap();
        crate::branch::create_branch(&repo_path, "feature").unwrap();

        write_and_stage(
            dir.path(),
            &repo_path,
            "src/main.rs",
            "pub fn run() { helper(); }\n",
        );
        let ours =
            crate::commit::create_commit(&repo_path, "ours calls helper".to_string()).unwrap();

        crate::checkout::checkout(&repo_path, "feature").unwrap();
        write_and_stage(dir.path(), &repo_path, "src/lib.rs", "pub fn other() {}\n");
        let theirs =
            crate::commit::create_commit(&repo_path, "theirs deletes helper".to_string()).unwrap();

        crate::checkout::checkout(&repo_path, "main").unwrap();
        let config = KgConfig::default();
        let engine = open_engine(dir.path(), &config).unwrap();
        let report =
            run_precheck(&repo_path, &engine, &base, &ours, &theirs, &config, false).unwrap();

        assert!(report.conflicts.iter().any(|c| {
            c.kind == ConflictKind::DeletedSymbol
                && c.file == "src/main.rs"
                && c.symbol.as_deref().is_some_and(|s| s.contains("helper"))
        }));
    }

    #[test]
    fn fast_forward_on_merge_applied_reconciles_to_commit() {
        let dir = tempdir().unwrap();
        let repo_path = crate::repository::init_at(dir.path()).unwrap();

        write_and_stage(dir.path(), &repo_path, "src/lib.rs", "pub fn one() {}\n");
        crate::commit::create_commit(&repo_path, "base".to_string()).unwrap();
        crate::branch::create_branch(&repo_path, "feature").unwrap();

        crate::checkout::checkout(&repo_path, "feature").unwrap();
        write_and_stage(dir.path(), &repo_path, "src/lib.rs", "pub fn two() {}\n");
        let feature_head = crate::commit::create_commit(&repo_path, "feature".to_string()).unwrap();

        crate::checkout::checkout(&repo_path, "main").unwrap();
        let config = KgConfig::default();
        on_merge_applied(&repo_path, Some(&feature_head), &[], &config).unwrap();

        {
            let engine = open_engine(dir.path(), &config).unwrap();
            assert_eq!(
                engine.store().last_commit().unwrap().as_deref(),
                Some(feature_head.as_str())
            );
        }
        assert!(graph_has_signature(
            dir.path(),
            "src/lib.rs",
            "two",
            "pub fn two()"
        ));
    }
}
