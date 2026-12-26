//! Bounded breadth-first neighborhood traversal.

use std::collections::{HashMap, HashSet, VecDeque};

#[cfg(test)]
use petgraph::stable_graph::NodeIndex;

#[cfg(test)]
use crate::graph::MemoryGraph;
use crate::model::{EdgeKind, SymbolUri};

use super::source::QuerySource;
use super::{QueryError, SubgraphEdge, SymbolRef, TraversalDirection};

pub const DEFAULT_NEIGHBORHOOD_DEPTH: usize = 2;
pub const DEFAULT_NEIGHBORHOOD_NODES: usize = 200;
pub const HARD_MAX_NEIGHBORHOOD_DEPTH: usize = 5;
pub const HARD_MAX_NEIGHBORHOOD_NODES: usize = 2_000;

/// Options for a neighborhood query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeighborhoodOptions {
    pub max_depth: usize,
    pub direction: TraversalDirection,
    /// `None` uses the default semantic filter (everything except temporal
    /// `CoChangedWith` edges).
    pub edge_kinds: Option<Vec<EdgeKind>>,
    pub max_nodes: usize,
}

impl Default for NeighborhoodOptions {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_NEIGHBORHOOD_DEPTH,
            direction: TraversalDirection::Both,
            edge_kinds: None,
            max_nodes: DEFAULT_NEIGHBORHOOD_NODES,
        }
    }
}

/// The result of a neighborhood traversal.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SubgraphResult {
    /// First root, kept for the common single-symbol case.
    pub root: SymbolRef,
    /// Every root (`--all` can expand several matches).
    pub roots: Vec<SymbolRef>,
    pub nodes: Vec<SymbolRef>,
    pub edges: Vec<SubgraphEdge>,
    pub direction: TraversalDirection,
    pub max_depth: usize,
    pub truncated: bool,
}

type EdgeKey = (SymbolUri, SymbolUri, EdgeKind);

#[cfg(test)]
/// Build a neighborhood from already-resolved graph indices.
pub(crate) fn build(
    graph: &MemoryGraph,
    roots: &[NodeIndex],
    opts: NeighborhoodOptions,
    depth_cap: usize,
    node_cap: usize,
) -> SubgraphResult {
    let root_uris: Vec<SymbolUri> = roots
        .iter()
        .filter_map(|index| graph.get_node(*index).map(|node| node.uri().clone()))
        .collect();
    build_source(graph, &root_uris, opts, depth_cap, node_cap)
        .expect("in-memory graph queries cannot fail")
}

/// Build a neighborhood from canonical root URIs using any query source.
pub(crate) fn build_source<S: QuerySource>(
    source: &S,
    roots: &[SymbolUri],
    opts: NeighborhoodOptions,
    depth_cap: usize,
    node_cap: usize,
) -> Result<SubgraphResult, QueryError> {
    let max_depth = opts
        .max_depth
        .clamp(1, depth_cap.min(HARD_MAX_NEIGHBORHOOD_DEPTH));
    let max_nodes = opts
        .max_nodes
        .clamp(1, node_cap.min(HARD_MAX_NEIGHBORHOOD_NODES));
    if roots.len() > max_nodes {
        return Err(QueryError::BudgetExceeded("neighborhood roots"));
    }

    let allowed = allowed_edges(opts.edge_kinds.as_deref());
    let mut visited: HashMap<SymbolUri, usize> = HashMap::new();
    let mut queue: VecDeque<(SymbolUri, usize)> = VecDeque::new();
    let mut edges: HashMap<EdgeKey, SubgraphEdge> = HashMap::new();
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

        let traverse_outgoing = matches!(
            opts.direction,
            TraversalDirection::Outgoing | TraversalDirection::Both
        );
        let traverse_incoming = matches!(
            opts.direction,
            TraversalDirection::Incoming | TraversalDirection::Both
        );

        let mut candidates: Vec<(SymbolUri, crate::model::CodeEdge)> = Vec::new();
        if traverse_outgoing {
            for edge in source.outgoing_edges(&current)? {
                candidates.push((edge.target_uri().clone(), edge));
            }
        }
        if traverse_incoming {
            for edge in source.incoming_edges(&current)? {
                candidates.push((edge.source_uri().clone(), edge));
            }
        }
        candidates.sort_by(|a, b| {
            rank_edge(b.1.kind())
                .cmp(&rank_edge(a.1.kind()))
                .then_with(|| a.0.as_str().cmp(b.0.as_str()))
        });

        for (neighbor, edge) in candidates {
            if !allowed.contains(&edge.kind()) {
                continue;
            }

            let known = visited.contains_key(&neighbor);
            if !known && visited.len() >= max_nodes {
                truncated = true;
                continue;
            }

            if !known {
                visited.insert(neighbor.clone(), depth + 1);
                queue.push_back((neighbor, depth + 1));
            }

            let key = (
                edge.source_uri().clone(),
                edge.target_uri().clone(),
                edge.kind(),
            );
            edges
                .entry(key)
                .or_insert_with(|| SubgraphEdge::from_code_edge(&edge));
        }
    }

    // Only keep edges whose endpoints survived the node cap.
    let mut edges: Vec<SubgraphEdge> = edges
        .into_values()
        .filter(|edge| {
            let source = edge
                .source_uri
                .parse::<SymbolUri>()
                .expect("edge URI must stay valid");
            let target = edge
                .target_uri
                .parse::<SymbolUri>()
                .expect("edge URI must stay valid");
            visited.contains_key(&source) && visited.contains_key(&target)
        })
        .collect();
    edges.sort_by(|left, right| {
        rank_edge(right.kind)
            .cmp(&rank_edge(left.kind))
            .then_with(|| {
                (&left.source_uri, &left.target_uri, left.kind.as_str()).cmp(&(
                    &right.source_uri,
                    &right.target_uri,
                    right.kind.as_str(),
                ))
            })
    });

    let mut nodes: Vec<SymbolRef> = Vec::new();
    for uri in visited.keys() {
        if let Some(node) = source.get_node(uri)? {
            nodes.push(SymbolRef::from_node(&node));
        }
    }
    nodes.sort_by(|left, right| {
        (&left.file_path, left.start_line, &left.uri).cmp(&(
            &right.file_path,
            right.start_line,
            &right.uri,
        ))
    });

    let mut root_refs = Vec::with_capacity(roots.len());
    for uri in roots {
        if let Some(node) = source.get_node(uri)? {
            root_refs.push(SymbolRef::from_node(&node));
        }
    }

    Ok(SubgraphResult {
        root: root_refs
            .first()
            .cloned()
            .ok_or_else(|| QueryError::Storage("missing neighborhood root".into()))?,
        roots: root_refs,
        nodes,
        edges,
        direction: opts.direction,
        max_depth,
        truncated,
    })
}

pub(crate) fn rank_edge(kind: EdgeKind) -> u8 {
    match kind {
        EdgeKind::Calls => 100,
        EdgeKind::Instantiates => 90,
        EdgeKind::Implements => 85,
        EdgeKind::Extends => 80,
        EdgeKind::ReturnsType => 75,
        EdgeKind::AcceptsType => 70,
        EdgeKind::TypedAs => 65,
        EdgeKind::Imports => 60,
        EdgeKind::ReExports => 55,
        EdgeKind::DependsOn => 50,
        EdgeKind::Reads => 40,
        EdgeKind::Writes => 35,
        EdgeKind::Contains => 20,
        EdgeKind::MemberOf => 15,
        EdgeKind::CoChangedWith => 5,
    }
}

fn allowed_edges(explicit: Option<&[EdgeKind]>) -> HashSet<EdgeKind> {
    match explicit {
        Some(kinds) => kinds.iter().copied().collect(),
        None => [
            EdgeKind::Contains,
            EdgeKind::MemberOf,
            EdgeKind::Calls,
            EdgeKind::Instantiates,
            EdgeKind::Reads,
            EdgeKind::Writes,
            EdgeKind::Implements,
            EdgeKind::Extends,
            EdgeKind::ReturnsType,
            EdgeKind::AcceptsType,
            EdgeKind::TypedAs,
            EdgeKind::Imports,
            EdgeKind::ReExports,
            EdgeKind::DependsOn,
        ]
        .into_iter()
        .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::NodeKind;
    use crate::query::fixtures::Fixture;

    fn chain() -> (
        Fixture,
        crate::model::SymbolUri,
        crate::model::SymbolUri,
        crate::model::SymbolUri,
    ) {
        let mut f = Fixture::new("kg");
        let entry = f.add("src/main.rs", None, "main", NodeKind::Function, 1);
        let load = f.add("src/lib.rs", None, "load", NodeKind::Function, 3);
        let save = f.add("src/store.rs", None, "save", NodeKind::Function, 7);
        f.edge(&entry, &load, EdgeKind::Calls);
        f.edge(&load, &save, EdgeKind::Calls);
        (f, entry, load, save)
    }

    fn run(f: &Fixture, opts: NeighborhoodOptions) -> SubgraphResult {
        let root = f
            .graph
            .get_node_index(&"sym://kg/src/main.rs#main:fn".parse().unwrap())
            .unwrap();
        build(&f.graph, &[root], opts, 5, 200)
    }

    #[test]
    fn traverses_outgoing_calls_to_depth() {
        let (f, entry, load, save) = chain();
        let result = run(
            &f,
            NeighborhoodOptions {
                direction: TraversalDirection::Outgoing,
                max_depth: 2,
                ..Default::default()
            },
        );
        let uris: Vec<_> = result.nodes.iter().map(|node| node.uri.as_str()).collect();
        assert!(uris.contains(&entry.as_str()));
        assert!(uris.contains(&load.as_str()));
        assert!(uris.contains(&save.as_str()));
        assert_eq!(result.edges.len(), 2);
        assert_eq!(result.root.uri, entry.as_str());
    }

    #[test]
    fn one_hop_stops_at_direct_callees() {
        let (f, _, load, save) = chain();
        let result = run(
            &f,
            NeighborhoodOptions {
                direction: TraversalDirection::Outgoing,
                max_depth: 1,
                ..Default::default()
            },
        );
        let uris: Vec<_> = result.nodes.iter().map(|node| node.uri.as_str()).collect();
        assert!(uris.contains(&load.as_str()));
        assert!(!uris.contains(&save.as_str()));
    }

    #[test]
    fn incoming_direction_finds_callers() {
        let mut f = Fixture::new("kg");
        let entry = f.add("src/main.rs", None, "main", NodeKind::Function, 1);
        let load = f.add("src/lib.rs", None, "load", NodeKind::Function, 3);
        f.edge(&entry, &load, EdgeKind::Calls);

        let root = f.graph.get_node_index(&load).unwrap();
        let result = build(
            &f.graph,
            &[root],
            NeighborhoodOptions {
                direction: TraversalDirection::Incoming,
                ..Default::default()
            },
            5,
            200,
        );
        assert!(result.nodes.iter().any(|node| node.uri == entry.as_str()));
        assert_eq!(result.edges.len(), 1);
        assert_eq!(result.edges[0].source_uri, entry.as_str());
    }

    #[test]
    fn edge_filter_removes_unwanted_kinds() {
        let (f, _, _, _) = chain();
        let result = run(
            &f,
            NeighborhoodOptions {
                direction: TraversalDirection::Outgoing,
                edge_kinds: Some(vec![EdgeKind::Imports]),
                ..Default::default()
            },
        );
        assert_eq!(result.nodes.len(), 1);
        assert!(result.edges.is_empty());
    }

    #[test]
    fn cycles_terminate_and_do_not_duplicate_edges() {
        let mut f = Fixture::new("kg");
        let a = f.add("src/a.rs", None, "a", NodeKind::Function, 1);
        let b = f.add("src/b.rs", None, "b", NodeKind::Function, 2);
        f.edge(&a, &b, EdgeKind::Calls);
        f.edge(&b, &a, EdgeKind::Calls);
        let root = f.graph.get_node_index(&a).unwrap();
        let result = build(
            &f.graph,
            &[root],
            NeighborhoodOptions {
                direction: TraversalDirection::Both,
                max_depth: 5,
                ..Default::default()
            },
            5,
            200,
        );
        assert_eq!(result.nodes.len(), 2);
        assert_eq!(result.edges.len(), 2);
    }

    #[test]
    fn self_loop_is_included_once() {
        let mut f = Fixture::new("kg");
        let a = f.add("src/a.rs", None, "a", NodeKind::Function, 1);
        f.edge(&a, &a, EdgeKind::Calls);
        let root = f.graph.get_node_index(&a).unwrap();
        let result = build(&f.graph, &[root], NeighborhoodOptions::default(), 5, 200);
        assert_eq!(result.edges.len(), 1);
    }

    #[test]
    fn node_cap_sets_truncated() {
        let mut f = Fixture::new("kg");
        let root_uri = f.add("src/root.rs", None, "root", NodeKind::Function, 1);
        let mut previous = root_uri.clone();
        for index in 0..5 {
            let next = f.add(
                "src/chain.rs",
                None,
                &format!("step{index}"),
                NodeKind::Function,
                10 + index,
            );
            f.edge(&previous, &next, EdgeKind::Calls);
            previous = next;
        }
        let root = f.graph.get_node_index(&root_uri).unwrap();
        let result = build(
            &f.graph,
            &[root],
            NeighborhoodOptions {
                direction: TraversalDirection::Outgoing,
                max_depth: 5,
                max_nodes: 3,
                ..Default::default()
            },
            5,
            200,
        );
        assert_eq!(result.nodes.len(), 3);
        assert!(result.truncated);
    }

    #[test]
    fn nodes_and_edges_are_deterministically_sorted() {
        let (f, _, _, _) = chain();
        let result = run(&f, NeighborhoodOptions::default());
        assert!(
            result
                .nodes
                .windows(2)
                .all(|pair| (&pair[0].file_path, pair[0].start_line)
                    <= (&pair[1].file_path, pair[1].start_line))
        );
        assert!(result.edges.windows(2).all(|pair| {
            (&pair[0].source_uri, &pair[0].target_uri) <= (&pair[1].source_uri, &pair[1].target_uri)
        }));
    }
}
