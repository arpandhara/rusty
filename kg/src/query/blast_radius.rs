//! Reverse reachability and explainable risk scoring.
//!
//! A blast radius walks incoming semantic edges: callers, implementors, and
//! type users. Structural containment is opt-in because "the file contains the
//! symbol" is not a refactoring dependency.

use std::collections::{HashMap, HashSet, VecDeque};

#[cfg(test)]
use petgraph::stable_graph::NodeIndex;

#[cfg(test)]
use crate::graph::MemoryGraph;
use crate::model::{EdgeKind, SymbolUri};

use super::source::QuerySource;
use super::{QueryError, SymbolRef, is_entrypoint};

pub const DEFAULT_IMPACT_DEPTH: usize = 8;
pub const DEFAULT_IMPACT_NODES: usize = 500;
pub const HARD_MAX_IMPACT_DEPTH: usize = 32;
pub const HARD_MAX_IMPACT_NODES: usize = 5_000;

/// Risk thresholds are versioned constants so the rule list and its tests move
/// together. They are intentionally not a hidden score.
pub const RISK_DIRECT_MEDIUM_MIN: usize = 3;
pub const RISK_DIRECT_HIGH_MIN: usize = 11;
pub const RISK_DIRECT_CRITICAL_ABOVE: usize = 30;
pub const RISK_FILES_MEDIUM_MIN: usize = 2;
pub const RISK_FILES_HIGH_MIN: usize = 4;
pub const RISK_FILES_CRITICAL_ABOVE: usize = 6;

/// Ordered risk level. Higher variants dominate when several rules fire.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum RiskLevel {
    Low,
    Medium,
    High,
    Critical,
}

impl RiskLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            RiskLevel::Low => "low",
            RiskLevel::Medium => "medium",
            RiskLevel::High => "high",
            RiskLevel::Critical => "critical",
        }
    }
}

impl std::fmt::Display for RiskLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Options for a blast-radius query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlastRadiusOptions {
    pub max_depth: usize,
    pub max_nodes: usize,
    /// Include `Contains` / `MemberOf` reverse edges.
    pub include_structural: bool,
}

impl Default for BlastRadiusOptions {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_IMPACT_DEPTH,
            max_nodes: DEFAULT_IMPACT_NODES,
            include_structural: false,
        }
    }
}

/// The result of a blast-radius query.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BlastRadiusReport {
    /// First root, kept for the common single-symbol case.
    pub root: SymbolRef,
    pub roots: Vec<SymbolRef>,
    pub direct_callers: Vec<SymbolRef>,
    pub transitive_dependents: Vec<SymbolRef>,
    pub impacted_files: Vec<String>,
    pub risk: RiskLevel,
    pub risk_reasons: Vec<String>,
    pub truncated: bool,
    pub max_depth: usize,
}

#[cfg(test)]
pub(crate) fn build(
    graph: &MemoryGraph,
    roots: &[NodeIndex],
    opts: BlastRadiusOptions,
    depth_cap: usize,
    node_cap: usize,
) -> BlastRadiusReport {
    let root_uris: Vec<SymbolUri> = roots
        .iter()
        .filter_map(|index| graph.get_node(*index).map(|node| node.uri().clone()))
        .collect();
    build_source(graph, &root_uris, opts, depth_cap, node_cap)
        .expect("in-memory graph queries cannot fail")
}

pub(crate) fn build_source<S: QuerySource>(
    source: &S,
    roots: &[SymbolUri],
    opts: BlastRadiusOptions,
    depth_cap: usize,
    node_cap: usize,
) -> Result<BlastRadiusReport, QueryError> {
    let max_depth = opts
        .max_depth
        .clamp(1, depth_cap.min(HARD_MAX_IMPACT_DEPTH));
    let max_nodes = opts.max_nodes.clamp(1, node_cap.min(HARD_MAX_IMPACT_NODES));
    if roots.len() > max_nodes {
        return Err(QueryError::BudgetExceeded("impact roots"));
    }

    let allowed = allowed_edges(opts.include_structural);
    let root_set: HashSet<SymbolUri> = roots.iter().cloned().collect();
    let mut visited: HashMap<SymbolUri, usize> = HashMap::new();
    let mut queue: VecDeque<(SymbolUri, usize)> = VecDeque::new();
    let mut truncated = false;

    for root in roots {
        if visited.insert(root.clone(), 0).is_none() {
            queue.push_back((root.clone(), 0));
        }
    }

    while let Some((current, depth)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }
        let mut candidates: Vec<(SymbolUri, crate::model::CodeEntityNode, EdgeKind)> = Vec::new();
        for edge in source.incoming_edges(&current)? {
            if !allowed.contains(&edge.kind()) {
                continue;
            }
            let neighbor = edge.source_uri().clone();
            if let Some(node) = source.get_node(&neighbor)? {
                candidates.push((neighbor, node, edge.kind()));
            }
        }
        candidates.sort_by(|a, b| {
            let a_entry = is_entrypoint(&a.1);
            let b_entry = is_entrypoint(&b.1);
            let a_test = is_test_path(a.1.file_path());
            let b_test = is_test_path(b.1.file_path());
            b_entry
                .cmp(&a_entry)
                .then_with(|| a_test.cmp(&b_test))
                .then_with(|| {
                    super::neighborhood::rank_edge(b.2).cmp(&super::neighborhood::rank_edge(a.2))
                })
                .then_with(|| a.1.uri().cmp(b.1.uri()))
        });
        for (neighbor, _, _) in candidates {
            if visited.contains_key(&neighbor) {
                continue;
            }
            if visited.len() >= max_nodes {
                truncated = true;
                continue;
            }
            visited.insert(neighbor.clone(), depth + 1);
            queue.push_back((neighbor, depth + 1));
        }
    }

    let mut direct: Vec<SymbolRef> = Vec::new();
    let mut transitive: Vec<SymbolRef> = Vec::new();
    let mut impacted_files: HashSet<String> = HashSet::new();
    let mut entrypoint_hits: Vec<SymbolRef> = Vec::new();

    for (uri, &depth) in &visited {
        let Some(node) = source.get_node(uri)? else {
            continue;
        };
        impacted_files.insert(node.file_path().to_string());
        if root_set.contains(uri) {
            continue;
        }
        let symbol = SymbolRef::from_node(&node);
        if depth == 1 {
            direct.push(symbol.clone());
        } else {
            transitive.push(symbol.clone());
        }
        if is_entrypoint(&node) {
            entrypoint_hits.push(symbol);
        }
    }

    sort_symbols(&mut direct);
    sort_symbols(&mut transitive);
    sort_symbols(&mut entrypoint_hits);
    let mut impacted_files: Vec<String> = impacted_files.into_iter().collect();
    impacted_files.sort();

    let (risk, risk_reasons) = score_risk(direct.len(), impacted_files.len(), &entrypoint_hits);
    let mut root_refs = Vec::with_capacity(roots.len());
    for uri in roots {
        if let Some(node) = source.get_node(uri)? {
            root_refs.push(SymbolRef::from_node(&node));
        }
    }

    Ok(BlastRadiusReport {
        root: root_refs
            .first()
            .cloned()
            .ok_or_else(|| QueryError::Storage("missing impact root".into()))?,
        roots: root_refs,
        direct_callers: direct,
        transitive_dependents: transitive,
        impacted_files,
        risk,
        risk_reasons,
        truncated,
        max_depth,
    })
}

fn is_test_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    normalized.starts_with("tests/")
        || normalized.contains("/tests/")
        || normalized.ends_with("_test.rs")
        || normalized.ends_with("_test.go")
        || normalized.contains(".test.")
        || normalized.contains(".spec.")
}

fn score_risk(direct: usize, files: usize, entrypoints: &[SymbolRef]) -> (RiskLevel, Vec<String>) {
    let mut risk = RiskLevel::Low;
    let mut reasons = Vec::new();

    if direct > RISK_DIRECT_CRITICAL_ABOVE {
        risk = RiskLevel::Critical;
        reasons.push(format!(
            "{direct} direct callers (> {RISK_DIRECT_CRITICAL_ABOVE})"
        ));
    } else if direct >= RISK_DIRECT_HIGH_MIN {
        risk = RiskLevel::High;
        reasons.push(format!(
            "{direct} direct callers ({RISK_DIRECT_HIGH_MIN}-{RISK_DIRECT_CRITICAL_ABOVE})"
        ));
    } else if direct >= RISK_DIRECT_MEDIUM_MIN {
        risk = RiskLevel::Medium;
        reasons.push(format!(
            "{direct} direct callers ({RISK_DIRECT_MEDIUM_MIN}-{})",
            RISK_DIRECT_HIGH_MIN - 1
        ));
    } else {
        reasons.push(format!(
            "{direct} direct callers (0-{})",
            RISK_DIRECT_MEDIUM_MIN - 1
        ));
    }

    if files > RISK_FILES_CRITICAL_ABOVE {
        risk = risk.max(RiskLevel::Critical);
        reasons.push(format!(
            "impact spans {files} files (> {RISK_FILES_CRITICAL_ABOVE})"
        ));
    } else if files >= RISK_FILES_HIGH_MIN {
        risk = risk.max(RiskLevel::High);
        reasons.push(format!(
            "impact spans {files} files ({RISK_FILES_HIGH_MIN}-{RISK_FILES_CRITICAL_ABOVE})"
        ));
    } else if files >= RISK_FILES_MEDIUM_MIN {
        risk = risk.max(RiskLevel::Medium);
        reasons.push(format!(
            "impact spans {files} files ({RISK_FILES_MEDIUM_MIN}-{})",
            RISK_FILES_HIGH_MIN - 1
        ));
    }

    if !entrypoints.is_empty() {
        risk = RiskLevel::Critical;
        for entrypoint in entrypoints {
            reasons.push(format!("entrypoint {} reached", entrypoint.qualified_name));
        }
    }

    (risk, reasons)
}

fn allowed_edges(include_structural: bool) -> HashSet<EdgeKind> {
    let mut kinds: HashSet<EdgeKind> = [
        EdgeKind::Calls,
        EdgeKind::Instantiates,
        EdgeKind::Implements,
        EdgeKind::Extends,
        EdgeKind::ReturnsType,
        EdgeKind::AcceptsType,
        EdgeKind::TypedAs,
    ]
    .into_iter()
    .collect();
    if include_structural {
        kinds.insert(EdgeKind::Contains);
        kinds.insert(EdgeKind::MemberOf);
    }
    kinds
}

fn sort_symbols(symbols: &mut Vec<SymbolRef>) {
    symbols.sort_by(|left, right| {
        (&left.file_path, left.start_line, &left.uri).cmp(&(
            &right.file_path,
            right.start_line,
            &right.uri,
        ))
    });
    symbols.dedup_by(|left, right| left.uri == right.uri);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::NodeKind;
    use crate::query::fixtures::Fixture;

    fn report(
        f: &Fixture,
        root: &crate::model::SymbolUri,
        opts: BlastRadiusOptions,
    ) -> BlastRadiusReport {
        let idx = f.graph.get_node_index(root).unwrap();
        build(&f.graph, &[idx], opts, 32, 5_000)
    }

    #[test]
    fn separates_direct_from_transitive_dependents() {
        let mut f = Fixture::new("kg");
        let save = f.add("src/store.rs", None, "save", NodeKind::Function, 7);
        let load = f.add("src/lib.rs", None, "load", NodeKind::Function, 3);
        let entry = f.add("src/main.rs", None, "main", NodeKind::Function, 1);
        f.edge(&load, &save, EdgeKind::Calls);
        f.edge(&entry, &load, EdgeKind::Calls);

        let out = report(&f, &save, BlastRadiusOptions::default());
        assert_eq!(out.direct_callers.len(), 1);
        assert_eq!(out.direct_callers[0].uri, load.as_str());
        assert_eq!(out.transitive_dependents.len(), 1);
        assert_eq!(out.transitive_dependents[0].uri, entry.as_str());
        assert!(out.impacted_files.contains(&"src/store.rs".to_string()));
    }

    #[test]
    fn low_risk_for_small_isolated_change() {
        let mut f = Fixture::new("kg");
        let save = f.add("src/store.rs", None, "save", NodeKind::Function, 7);
        let out = report(&f, &save, BlastRadiusOptions::default());
        assert_eq!(out.risk, RiskLevel::Low);
        assert_eq!(out.direct_callers.len(), 0);
        assert!(out.risk_reasons[0].contains("0 direct callers"));
    }

    #[test]
    fn direct_caller_thresholds_escalate_risk() {
        let mut f = Fixture::new("kg");
        let save = f.add("src/store.rs", None, "save", NodeKind::Function, 7);
        for index in 0..12 {
            let caller = f.add(
                "src/callers.rs",
                None,
                &format!("caller{index}"),
                NodeKind::Function,
                20 + index,
            );
            f.edge(&caller, &save, EdgeKind::Calls);
        }
        let out = report(&f, &save, BlastRadiusOptions::default());
        assert_eq!(out.risk, RiskLevel::High);
        assert!(
            out.risk_reasons
                .iter()
                .any(|reason| reason.contains("12 direct callers"))
        );
    }

    #[test]
    fn entrypoint_reach_is_critical() {
        let mut f = Fixture::new("kg");
        let save = f.add("src/store.rs", None, "save", NodeKind::Function, 7);
        let entry = f.add("src/main.rs", None, "main", NodeKind::Function, 1);
        f.edge(&entry, &save, EdgeKind::Calls);
        let out = report(&f, &save, BlastRadiusOptions::default());
        assert_eq!(out.risk, RiskLevel::Critical);
        assert!(
            out.risk_reasons
                .iter()
                .any(|reason| reason.contains("entrypoint main"))
        );
    }

    #[test]
    fn file_spread_escalates_risk() {
        let mut f = Fixture::new("kg");
        let save = f.add("src/store.rs", None, "save", NodeKind::Function, 7);
        for index in 0..5 {
            let caller = f.add(
                &format!("src/caller{index}.rs"),
                None,
                "caller",
                NodeKind::Function,
                3,
            );
            f.edge(&caller, &save, EdgeKind::Calls);
        }
        let out = report(&f, &save, BlastRadiusOptions::default());
        assert_eq!(out.risk, RiskLevel::High);
        assert!(
            out.risk_reasons
                .iter()
                .any(|reason| reason.contains("impact spans 6 files"))
        );
    }

    #[test]
    fn structural_edges_are_opt_in() {
        let mut f = Fixture::new("kg");
        let save = f.add("src/store.rs", None, "save", NodeKind::Function, 7);
        let file = f.add("src/store.rs", None, "file", NodeKind::File, 1);
        f.edge(&file, &save, EdgeKind::Contains);

        let without = report(&f, &save, BlastRadiusOptions::default());
        assert!(without.direct_callers.is_empty());
        let with = report(
            &f,
            &save,
            BlastRadiusOptions {
                include_structural: true,
                ..Default::default()
            },
        );
        assert_eq!(with.direct_callers.len(), 1);
    }

    #[test]
    fn cycles_reach_each_dependent_once() {
        let mut f = Fixture::new("kg");
        let a = f.add("src/a.rs", None, "a", NodeKind::Function, 1);
        let b = f.add("src/b.rs", None, "b", NodeKind::Function, 2);
        let c = f.add("src/c.rs", None, "c", NodeKind::Function, 3);
        f.edge(&a, &b, EdgeKind::Calls);
        f.edge(&b, &c, EdgeKind::Calls);
        f.edge(&c, &a, EdgeKind::Calls);

        let out = report(&f, &a, BlastRadiusOptions::default());
        let mut uris: Vec<_> = out
            .direct_callers
            .iter()
            .chain(out.transitive_dependents.iter())
            .map(|symbol| symbol.uri.clone())
            .collect();
        uris.sort();
        uris.dedup();
        assert_eq!(uris.len(), 2);
    }

    #[test]
    fn node_cap_sets_truncated() {
        let mut f = Fixture::new("kg");
        let save = f.add("src/store.rs", None, "save", NodeKind::Function, 7);
        for index in 0..10 {
            let caller = f.add(
                "src/callers.rs",
                None,
                &format!("caller{index}"),
                NodeKind::Function,
                20 + index,
            );
            f.edge(&caller, &save, EdgeKind::Calls);
        }
        let out = build(
            &f.graph,
            &[f.graph.get_node_index(&save).unwrap()],
            BlastRadiusOptions {
                max_nodes: 3,
                ..Default::default()
            },
            32,
            5_000,
        );
        assert!(out.truncated);
    }

    #[test]
    fn root_is_not_listed_as_its_own_dependent() {
        let mut f = Fixture::new("kg");
        let a = f.add("src/a.rs", None, "a", NodeKind::Function, 1);
        f.edge(&a, &a, EdgeKind::Calls);
        let out = report(&f, &a, BlastRadiusOptions::default());
        assert!(out.direct_callers.is_empty());
        assert!(out.transitive_dependents.is_empty());
    }

    #[test]
    fn risk_level_display_and_serialization_are_stable() {
        assert_eq!(RiskLevel::Critical.to_string(), "critical");
        assert_eq!(
            serde_json::to_string(&RiskLevel::Medium).unwrap(),
            "\"medium\""
        );
    }
}
