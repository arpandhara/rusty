//! Shortest call paths between two symbols.

use std::collections::{HashMap, VecDeque};

#[cfg(test)]
use petgraph::stable_graph::NodeIndex;

#[cfg(test)]
use crate::graph::MemoryGraph;
use crate::model::{EdgeKind, SymbolUri};

use super::source::QuerySource;
use super::{QueryError, SubgraphEdge, SymbolRef};

pub const DEFAULT_CALLCHAIN_DEPTH: usize = 8;
pub const DEFAULT_CALLCHAIN_PATHS: usize = 1;
pub const HARD_MAX_CALLCHAIN_DEPTH: usize = 32;
pub const HARD_MAX_CALLCHAIN_PATHS: usize = 5;
const MAX_VISITED: usize = 5_000;
const MAX_PREDECESSORS: usize = 16_384;

/// Options for a callchain query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallchainOptions {
    pub max_depth: usize,
    pub max_paths: usize,
}

impl Default for CallchainOptions {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_CALLCHAIN_DEPTH,
            max_paths: DEFAULT_CALLCHAIN_PATHS,
        }
    }
}

/// One call path: ordered symbols and the edges between them.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CallchainPath {
    pub symbols: Vec<SymbolRef>,
    pub edges: Vec<SubgraphEdge>,
}

/// The result of a callchain query.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CallchainReport {
    pub from: SymbolRef,
    pub to: SymbolRef,
    pub paths: Vec<CallchainPath>,
    pub max_depth: usize,
    pub truncated: bool,
}

// A predecessor entry is the previous node plus the edge that reached `node`.
type Predecessors = HashMap<SymbolUri, Vec<(SymbolUri, SubgraphEdge)>>;

#[cfg(test)]
pub(crate) fn build(
    graph: &MemoryGraph,
    from: NodeIndex,
    to: NodeIndex,
    opts: CallchainOptions,
    depth_cap: usize,
    path_cap: usize,
) -> Result<CallchainReport, QueryError> {
    let from_uri = graph
        .get_node(from)
        .expect("callchain endpoints must exist in the graph")
        .uri()
        .clone();
    let to_uri = graph
        .get_node(to)
        .expect("callchain endpoints must exist in the graph")
        .uri()
        .clone();
    build_source(graph, &from_uri, &to_uri, opts, depth_cap, path_cap)
}

pub(crate) fn build_source<S: QuerySource>(
    source: &S,
    from: &SymbolUri,
    to: &SymbolUri,
    opts: CallchainOptions,
    depth_cap: usize,
    path_cap: usize,
) -> Result<CallchainReport, QueryError> {
    let max_depth = opts
        .max_depth
        .clamp(1, depth_cap.min(HARD_MAX_CALLCHAIN_DEPTH));
    let max_paths = opts
        .max_paths
        .clamp(1, path_cap.min(HARD_MAX_CALLCHAIN_PATHS));

    let from_ref = from_node(source, from)?;
    let to_ref = from_node(source, to)?;

    if from == to {
        return Ok(CallchainReport {
            from: from_ref.clone(),
            to: to_ref,
            paths: vec![CallchainPath {
                symbols: vec![from_ref],
                edges: Vec::new(),
            }],
            max_depth,
            truncated: false,
        });
    }

    let mut distances: HashMap<SymbolUri, usize> = HashMap::new();
    let mut predecessors: Predecessors = HashMap::new();
    let mut queue: VecDeque<(SymbolUri, usize)> = VecDeque::new();
    let mut found_depth: Option<usize> = None;
    let mut remaining = MAX_PREDECESSORS;

    distances.insert(from.clone(), 0);
    queue.push_back((from.clone(), 0));

    while let Some((current, depth)) = queue.pop_front() {
        if found_depth.is_some_and(|target_depth| depth >= target_depth) {
            continue;
        }
        if depth >= max_depth {
            continue;
        }

        for edge in source.outgoing_edges(&current)? {
            if !matches!(edge.kind(), EdgeKind::Calls | EdgeKind::Instantiates) {
                continue;
            }
            let neighbor = edge.target_uri().clone();
            let next_depth = depth + 1;
            let existing = distances.get(&neighbor).copied();

            match existing {
                None => {
                    if distances.len() == MAX_VISITED {
                        return Err(QueryError::BudgetExceeded("visited nodes"));
                    }
                    distances.insert(neighbor.clone(), next_depth);
                    add_predecessor(
                        source,
                        &mut predecessors,
                        &current,
                        &neighbor,
                        &edge,
                        &mut remaining,
                    )?;
                    if &neighbor == to {
                        found_depth = Some(next_depth);
                    }
                    queue.push_back((neighbor, next_depth));
                }
                Some(value) if value == next_depth => {
                    add_predecessor(
                        source,
                        &mut predecessors,
                        &current,
                        &neighbor,
                        &edge,
                        &mut remaining,
                    )?;
                }
                Some(_) => {}
            }
        }
    }

    let Some(target_depth) = found_depth else {
        return Err(QueryError::NoPath {
            from: from_ref.uri,
            to: to_ref.uri,
            reachable: distances.len(),
            max_depth,
        });
    };

    for bucket in predecessors.values_mut() {
        bucket.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.kind.as_str().cmp(right.1.kind.as_str()))
        });
    }
    let (paths, exhausted) = reconstruct(source, from, to, target_depth, &predecessors, max_paths)?;
    let truncated = !exhausted;

    Ok(CallchainReport {
        from: from_ref,
        to: to_ref,
        paths,
        max_depth,
        truncated,
    })
}

fn add_predecessor<S: QuerySource>(
    source: &S,
    predecessors: &mut Predecessors,
    from: &SymbolUri,
    to: &SymbolUri,
    edge: &crate::model::CodeEdge,
    remaining: &mut usize,
) -> Result<(), QueryError> {
    *remaining = remaining
        .checked_sub(1)
        .ok_or(QueryError::BudgetExceeded("predecessors"))?;
    if source.get_node(from)?.is_none() || source.get_node(to)?.is_none() {
        return Ok(());
    }
    let edge = SubgraphEdge::from_code_edge(edge);
    let bucket = predecessors.entry(to.clone()).or_default();
    if bucket.iter().any(|(node, existing)| {
        node == from && existing.kind == edge.kind && existing.call_site == edge.call_site
    }) {
        return Ok(());
    }
    bucket.push((from.clone(), edge));
    Ok(())
}

/// Enumerate shortest paths backwards from the target. Returns the paths and
/// whether the predecessor tree was fully consumed.
fn reconstruct<S: QuerySource>(
    source: &S,
    from: &SymbolUri,
    to: &SymbolUri,
    target_depth: usize,
    predecessors: &Predecessors,
    max_paths: usize,
) -> Result<(Vec<CallchainPath>, bool), QueryError> {
    // DFS stores one cursor per level, not one cloned path per sibling.
    let mut stack = vec![(to, 0usize)];
    let mut edges_rev = Vec::new();
    let mut paths: Vec<CallchainPath> = Vec::new();

    while let Some(&(current, next)) = stack.last() {
        if current == from {
            if paths.len() == max_paths {
                return Ok((paths, false));
            }
            let symbols = stack
                .iter()
                .rev()
                .map(|(uri, _)| from_node(source, uri))
                .collect::<Result<_, _>>()?;
            let edges = edges_rev.iter().rev().cloned().collect();
            paths.push(CallchainPath { symbols, edges });
        } else if stack.len() <= target_depth
            && let Some((pred, edge)) = predecessors
                .get(current)
                .and_then(|bucket| bucket.get(next))
        {
            stack.last_mut().unwrap().1 += 1;
            stack.push((pred, 0));
            edges_rev.push(edge.clone());
            continue;
        }
        stack.pop();
        edges_rev.pop();
    }

    Ok((paths, true))
}

fn from_node<S: QuerySource>(source: &S, uri: &SymbolUri) -> Result<SymbolRef, QueryError> {
    let node = source
        .get_node(uri)?
        .ok_or_else(|| QueryError::Storage(format!("missing node '{uri}'")))?;
    Ok(SymbolRef::from_node(&node))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{NodeKind, SymbolUri};
    use crate::query::fixtures::Fixture;

    fn chain() -> (Fixture, SymbolUri, SymbolUri, SymbolUri) {
        let mut f = Fixture::new("kg");
        let entry = f.add("src/main.rs", None, "main", NodeKind::Function, 1);
        let load = f.add("src/lib.rs", None, "load", NodeKind::Function, 3);
        let save = f.add("src/store.rs", None, "save", NodeKind::Function, 7);
        f.edge(&entry, &load, EdgeKind::Calls);
        f.edge(&load, &save, EdgeKind::Calls);
        (f, entry, load, save)
    }

    #[test]
    fn wide_layers_exhaust_predecessors_instead_of_claiming_no_path() {
        let mut f = Fixture::new("wide");
        let start = f.add("a.rs", None, "start", NodeKind::Function, 1);
        let end = f.add("a.rs", None, "end", NodeKind::Function, 2);
        let mut left = Vec::new();
        let mut right = Vec::new();
        for i in 1..=128 {
            let node = f.add("l.rs", None, &format!("l{i}"), NodeKind::Function, i);
            f.edge(&start, &node, EdgeKind::Calls);
            left.push(node);
            right.push(f.add("r.rs", None, &format!("r{i}"), NodeKind::Function, i));
        }
        for a in &left {
            for b in &right {
                f.edge(a, b, EdgeKind::Calls);
            }
        }
        let engine = crate::query::QueryEngine::new(&f.graph, Default::default());
        assert!(matches!(
            engine.callchain(start.as_str(), end.as_str(), Default::default()),
            Err(QueryError::BudgetExceeded("predecessors"))
        ));
    }

    fn run(
        f: &Fixture,
        from: &SymbolUri,
        to: &SymbolUri,
        opts: CallchainOptions,
    ) -> Result<CallchainReport, QueryError> {
        build(
            &f.graph,
            f.graph.get_node_index(from).unwrap(),
            f.graph.get_node_index(to).unwrap(),
            opts,
            32,
            5,
        )
    }

    #[test]
    fn returns_shortest_path() {
        let (f, entry, _, save) = chain();
        let out = run(&f, &entry, &save, CallchainOptions::default()).unwrap();
        assert_eq!(out.paths.len(), 1);
        assert_eq!(out.paths[0].symbols.len(), 3);
        assert_eq!(out.paths[0].edges.len(), 2);
        assert_eq!(out.paths[0].symbols[0].uri, entry.as_str());
        assert_eq!(out.paths[0].symbols[2].uri, save.as_str());
    }

    #[test]
    fn reports_no_path_with_reachable_count() {
        let mut f = Fixture::new("kg");
        let entry = f.add("src/main.rs", None, "main", NodeKind::Function, 1);
        let island = f.add("src/island.rs", None, "island", NodeKind::Function, 5);
        let err = run(&f, &entry, &island, CallchainOptions::default()).unwrap_err();
        match err {
            QueryError::NoPath {
                reachable,
                max_depth,
                ..
            } => {
                assert_eq!(reachable, 1);
                assert_eq!(max_depth, 8);
            }
            other => panic!("expected NoPath, got {other:?}"),
        }
    }

    #[test]
    fn depth_limit_prevents_long_paths() {
        let (f, entry, _, save) = chain();
        let err = run(
            &f,
            &entry,
            &save,
            CallchainOptions {
                max_depth: 1,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(err, QueryError::NoPath { .. }));
    }

    #[test]
    fn same_symbol_is_a_zero_length_path() {
        let (f, entry, _, _) = chain();
        let out = run(&f, &entry, &entry, CallchainOptions::default()).unwrap();
        assert_eq!(out.paths.len(), 1);
        assert_eq!(out.paths[0].symbols.len(), 1);
        assert!(out.paths[0].edges.is_empty());
    }

    #[test]
    fn multiple_shortest_paths_are_deterministic() {
        let mut f = Fixture::new("kg");
        let entry = f.add("src/main.rs", None, "main", NodeKind::Function, 1);
        let left = f.add("src/a.rs", None, "left", NodeKind::Function, 3);
        let right = f.add("src/b.rs", None, "right", NodeKind::Function, 3);
        let save = f.add("src/store.rs", None, "save", NodeKind::Function, 7);
        f.edge(&entry, &left, EdgeKind::Calls);
        f.edge(&entry, &right, EdgeKind::Calls);
        f.edge(&left, &save, EdgeKind::Calls);
        f.edge(&right, &save, EdgeKind::Calls);

        let out = run(
            &f,
            &entry,
            &save,
            CallchainOptions {
                max_paths: 5,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(out.paths.len(), 2);
        assert!(!out.truncated);
        assert_eq!(out.paths[0].symbols[1].name, "left");
        assert_eq!(out.paths[1].symbols[1].name, "right");
    }

    #[test]
    fn path_cap_sets_truncated() {
        let mut f = Fixture::new("kg");
        let entry = f.add("src/main.rs", None, "main", NodeKind::Function, 1);
        let save = f.add("src/store.rs", None, "save", NodeKind::Function, 7);
        for index in 0..3 {
            let middle = f.add(
                "src/mid.rs",
                None,
                &format!("mid{index}"),
                NodeKind::Function,
                3 + index,
            );
            f.edge(&entry, &middle, EdgeKind::Calls);
            f.edge(&middle, &save, EdgeKind::Calls);
        }
        let out = run(
            &f,
            &entry,
            &save,
            CallchainOptions {
                max_paths: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(out.paths.len(), 1);
        assert!(out.truncated);
    }

    #[test]
    fn non_call_edges_are_ignored() {
        let mut f = Fixture::new("kg");
        let a = f.add("src/a.rs", None, "a", NodeKind::Function, 1);
        let b = f.add("src/b.rs", None, "b", NodeKind::Function, 2);
        f.edge(&a, &b, EdgeKind::Imports);
        let err = run(&f, &a, &b, CallchainOptions::default()).unwrap_err();
        assert!(matches!(err, QueryError::NoPath { .. }));
    }
}
