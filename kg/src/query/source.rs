//! Read-only graph access shared by the in-memory and store-backed queries.
//!
//! The query algorithms are written against [`QuerySource`] so they can run
//! either over an already-loaded [`MemoryGraph`] or directly against the
//! persistent [`GraphStore`]. The store implementation uses the persistent
//! name/edge/file indices and only materializes records touched by the query,
//! avoiding a full graph load for read-only commands.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use crate::graph::MemoryGraph;
use crate::model::{CodeEdge, CodeEntityNode, SymbolUri};
use crate::storage::{GraphStore, StorageError};

use super::QueryError;

/// Minimal read surface needed by symbol resolution and bounded traversals.
pub(crate) trait QuerySource {
    fn get_node(&self, uri: &SymbolUri) -> Result<Option<CodeEntityNode>, QueryError>;

    fn nodes_by_name(&self, name: &str) -> Result<Vec<CodeEntityNode>, QueryError>;

    fn nodes_for_file(&self, file_path: &str) -> Result<Vec<CodeEntityNode>, QueryError>;

    fn for_each_node(
        &self,
        visit: &mut dyn FnMut(CodeEntityNode) -> Result<(), QueryError>,
    ) -> Result<(), QueryError>;

    fn for_each_edge(
        &self,
        visit: &mut dyn FnMut(CodeEdge) -> Result<(), QueryError>,
    ) -> Result<(), QueryError>;

    fn outgoing_edges(&self, source: &SymbolUri) -> Result<Vec<CodeEdge>, QueryError>;

    fn incoming_edges(&self, target: &SymbolUri) -> Result<Vec<CodeEdge>, QueryError>;

    fn node_count(&self) -> Result<usize, QueryError>;

    fn edge_count(&self) -> Result<usize, QueryError>;
}

fn storage_error(error: StorageError) -> QueryError {
    QueryError::Storage(error.to_string())
}

impl QuerySource for MemoryGraph {
    fn get_node(&self, uri: &SymbolUri) -> Result<Option<CodeEntityNode>, QueryError> {
        Ok(MemoryGraph::get_node_by_uri(self, uri).cloned())
    }

    fn nodes_by_name(&self, name: &str) -> Result<Vec<CodeEntityNode>, QueryError> {
        let bucket = MemoryGraph::find_nodes_by_name(self, name);
        let mut nodes: Vec<CodeEntityNode> = bucket
            .iter()
            .filter_map(|index| MemoryGraph::get_node(self, *index).cloned())
            .collect();
        nodes.sort_by(|left, right| left.uri().cmp(right.uri()));
        Ok(nodes)
    }

    fn nodes_for_file(&self, file_path: &str) -> Result<Vec<CodeEntityNode>, QueryError> {
        let bucket = MemoryGraph::find_nodes_by_file(self, file_path);
        let mut nodes: Vec<CodeEntityNode> = bucket
            .iter()
            .filter_map(|index| MemoryGraph::get_node(self, *index).cloned())
            .collect();
        nodes.sort_by(|left, right| left.uri().cmp(right.uri()));
        Ok(nodes)
    }

    fn for_each_node(
        &self,
        visit: &mut dyn FnMut(CodeEntityNode) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        for node in self.graph().node_weights() {
            visit(node.clone())?;
        }
        Ok(())
    }

    fn for_each_edge(
        &self,
        visit: &mut dyn FnMut(CodeEdge) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let petgraph = self.graph();
        for edge_index in petgraph.edge_indices() {
            let Some((source_index, target_index)) = petgraph.edge_endpoints(edge_index) else {
                continue;
            };
            let (Some(source), Some(target), Some(edge)) = (
                self.get_node(source_index),
                self.get_node(target_index),
                self.get_edge(edge_index),
            ) else {
                continue;
            };
            let code_edge =
                crate::engine::code_edge_from_graph(source, target, edge).map_err(|error| {
                    QueryError::Storage(format!("failed to decode graph edge: {error}"))
                })?;
            visit(code_edge)?;
        }
        Ok(())
    }

    fn outgoing_edges(&self, source: &SymbolUri) -> Result<Vec<CodeEdge>, QueryError> {
        let Some(index) = self.get_node_index(source) else {
            return Ok(Vec::new());
        };
        let mut edges = Vec::new();
        for (target, edge) in self.outgoing_edges(index) {
            let source_node = self
                .get_node(index)
                .ok_or_else(|| QueryError::Storage(format!("missing source node '{source}'")))?;
            let code_edge = crate::engine::code_edge_from_graph(source_node, target, edge)
                .map_err(|error| {
                    QueryError::Storage(format!("failed to decode graph edge: {error}"))
                })?;
            edges.push(code_edge);
        }
        Ok(edges)
    }

    fn incoming_edges(&self, target: &SymbolUri) -> Result<Vec<CodeEdge>, QueryError> {
        let Some(index) = self.get_node_index(target) else {
            return Ok(Vec::new());
        };
        let mut edges = Vec::new();
        for (source_node, edge) in self.incoming_edges(index) {
            let target_node = self
                .get_node(index)
                .ok_or_else(|| QueryError::Storage(format!("missing target node '{target}'")))?;
            let code_edge = crate::engine::code_edge_from_graph(source_node, target_node, edge)
                .map_err(|error| {
                    QueryError::Storage(format!("failed to decode graph edge: {error}"))
                })?;
            edges.push(code_edge);
        }
        Ok(edges)
    }

    fn node_count(&self) -> Result<usize, QueryError> {
        Ok(self.node_count())
    }

    fn edge_count(&self) -> Result<usize, QueryError> {
        Ok(self.edge_count())
    }
}

impl QuerySource for GraphStore {
    fn get_node(&self, uri: &SymbolUri) -> Result<Option<CodeEntityNode>, QueryError> {
        GraphStore::get_node(self, uri).map_err(storage_error)
    }

    fn nodes_by_name(&self, name: &str) -> Result<Vec<CodeEntityNode>, QueryError> {
        GraphStore::nodes_by_name(self, name).map_err(storage_error)
    }

    fn nodes_for_file(&self, file_path: &str) -> Result<Vec<CodeEntityNode>, QueryError> {
        GraphStore::nodes_for_file(self, file_path).map_err(storage_error)
    }

    fn for_each_node(
        &self,
        visit: &mut dyn FnMut(CodeEntityNode) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let mut visit_error = None;
        let result = GraphStore::for_each_node(self, |node| match visit(node) {
            Ok(()) => Ok(true),
            Err(error) => {
                visit_error = Some(error);
                Ok(false)
            }
        });
        match result {
            Ok(()) => match visit_error {
                Some(error) => Err(error),
                None => Ok(()),
            },
            Err(error) => Err(storage_error(error)),
        }
    }

    fn for_each_edge(
        &self,
        visit: &mut dyn FnMut(CodeEdge) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let mut visit_error = None;
        let result = GraphStore::for_each_edge_ordered(self, |edge| match visit(edge) {
            Ok(()) => Ok(true),
            Err(error) => {
                visit_error = Some(error);
                Ok(false)
            }
        });
        match result {
            Ok(()) => match visit_error {
                Some(error) => Err(error),
                None => Ok(()),
            },
            Err(error) => Err(storage_error(error)),
        }
    }

    fn outgoing_edges(&self, source: &SymbolUri) -> Result<Vec<CodeEdge>, QueryError> {
        GraphStore::edges_from_source(self, source).map_err(storage_error)
    }

    fn incoming_edges(&self, target: &SymbolUri) -> Result<Vec<CodeEdge>, QueryError> {
        GraphStore::edges_into_target(self, target).map_err(storage_error)
    }

    fn node_count(&self) -> Result<usize, QueryError> {
        GraphStore::node_count(self).map_err(storage_error)
    }

    fn edge_count(&self) -> Result<usize, QueryError> {
        GraphStore::edge_count(self).map_err(storage_error)
    }
}

/// Adapter used by [`super::QueryEngine`] when it may be backed by either the
/// loaded graph or the persistent store.
#[derive(Clone, Copy)]
pub(crate) enum QuerySourceRef<'g> {
    Memory(&'g MemoryGraph),
    Store(&'g GraphStore),
}

impl QuerySource for QuerySourceRef<'_> {
    fn get_node(&self, uri: &SymbolUri) -> Result<Option<CodeEntityNode>, QueryError> {
        match self {
            Self::Memory(graph) => QuerySource::get_node(*graph, uri),
            Self::Store(store) => QuerySource::get_node(*store, uri),
        }
    }

    fn nodes_by_name(&self, name: &str) -> Result<Vec<CodeEntityNode>, QueryError> {
        match self {
            Self::Memory(graph) => QuerySource::nodes_by_name(*graph, name),
            Self::Store(store) => QuerySource::nodes_by_name(*store, name),
        }
    }

    fn nodes_for_file(&self, file_path: &str) -> Result<Vec<CodeEntityNode>, QueryError> {
        match self {
            Self::Memory(graph) => QuerySource::nodes_for_file(*graph, file_path),
            Self::Store(store) => QuerySource::nodes_for_file(*store, file_path),
        }
    }

    fn for_each_node(
        &self,
        visit: &mut dyn FnMut(CodeEntityNode) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        match self {
            Self::Memory(graph) => QuerySource::for_each_node(*graph, visit),
            Self::Store(store) => QuerySource::for_each_node(*store, visit),
        }
    }

    fn for_each_edge(
        &self,
        visit: &mut dyn FnMut(CodeEdge) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        match self {
            Self::Memory(graph) => QuerySource::for_each_edge(*graph, visit),
            Self::Store(store) => QuerySource::for_each_edge(*store, visit),
        }
    }

    fn outgoing_edges(&self, source: &SymbolUri) -> Result<Vec<CodeEdge>, QueryError> {
        match self {
            Self::Memory(graph) => QuerySource::outgoing_edges(*graph, source),
            Self::Store(store) => QuerySource::outgoing_edges(*store, source),
        }
    }

    fn incoming_edges(&self, target: &SymbolUri) -> Result<Vec<CodeEdge>, QueryError> {
        match self {
            Self::Memory(graph) => QuerySource::incoming_edges(*graph, target),
            Self::Store(store) => QuerySource::incoming_edges(*store, target),
        }
    }

    fn node_count(&self) -> Result<usize, QueryError> {
        match self {
            Self::Memory(graph) => QuerySource::node_count(*graph),
            Self::Store(store) => QuerySource::node_count(*store),
        }
    }

    fn edge_count(&self) -> Result<usize, QueryError> {
        match self {
            Self::Memory(graph) => QuerySource::edge_count(*graph),
            Self::Store(store) => QuerySource::edge_count(*store),
        }
    }
}

/// A single allowance for symbol resolution, scans and every traversal in
/// one request. The extra record in indexed reads detects overflow, never
/// silently turning a partial lookup into a unique match or "no path".
pub(super) struct Budget {
    nodes: AtomicUsize,
    edges: AtomicUsize,
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
}

impl Budget {
    pub(super) fn new(cancelled: Arc<AtomicBool>) -> Self {
        Self {
            nodes: AtomicUsize::new(100_000),
            edges: AtomicUsize::new(100_000),
            deadline: Instant::now() + Duration::from_secs(5),
            cancelled,
        }
    }

    fn check(&self) -> Result<(), QueryError> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(QueryError::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(QueryError::BudgetExceeded("execution time"));
        }
        Ok(())
    }

    fn charge(&self, count: usize, edges: bool) -> Result<(), QueryError> {
        self.check()?;
        let (remaining, label) = if edges {
            (&self.edges, "edge reads")
        } else {
            (&self.nodes, "node reads")
        };
        #[allow(deprecated)] // try_update is newer than the Rust 1.88 MSRV.
        remaining
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_sub(count)
            })
            .map(|_| ())
            .map_err(|_| QueryError::BudgetExceeded(label))
    }
}

pub(super) struct BoundedSource<'g> {
    pub(super) source: QuerySourceRef<'g>,
    pub(super) budget: Arc<Budget>,
}

impl BoundedSource<'_> {
    fn indexed_nodes(&self, key: &str, by_file: bool) -> Result<Vec<CodeEntityNode>, QueryError> {
        self.budget.check()?;
        let limit = self.budget.nodes.load(Ordering::Relaxed).min(5_000);
        let nodes = match self.source {
            QuerySourceRef::Memory(graph) => {
                let bucket = if by_file {
                    graph.find_nodes_by_file(key)
                } else {
                    graph.find_nodes_by_name(key)
                };
                if bucket.len() > limit {
                    return Err(QueryError::BudgetExceeded("indexed nodes"));
                }
                if by_file {
                    self.source.nodes_for_file(key)?
                } else {
                    self.source.nodes_by_name(key)?
                }
            }
            QuerySourceRef::Store(store) => if by_file {
                store.nodes_for_file_limit(key, limit + 1)
            } else {
                store.nodes_by_name_limit(key, limit + 1)
            }
            .map_err(storage_error)?,
        };
        if nodes.len() > limit {
            return Err(QueryError::BudgetExceeded("indexed nodes"));
        }
        self.budget.charge(nodes.len(), false)?;
        Ok(nodes)
    }

    fn adjacent(&self, uri: &SymbolUri, incoming: bool) -> Result<Vec<CodeEdge>, QueryError> {
        self.budget.check()?;
        let limit = self.budget.edges.load(Ordering::Relaxed).min(8_192);
        let edges = match self.source {
            QuerySourceRef::Memory(graph) => {
                let Some(idx) = graph.get_node_index(uri) else {
                    return Ok(Vec::new());
                };
                let count = if incoming {
                    graph.incoming_edges(idx).take(limit + 1).count()
                } else {
                    graph.outgoing_edges(idx).take(limit + 1).count()
                };
                if count > limit {
                    return Err(QueryError::BudgetExceeded("adjacent edges"));
                }
                if incoming {
                    self.source.incoming_edges(uri)?
                } else {
                    self.source.outgoing_edges(uri)?
                }
            }
            QuerySourceRef::Store(store) => store
                .adjacent_edges(uri, incoming, limit + 1)
                .map_err(storage_error)?,
        };
        if edges.len() > limit {
            return Err(QueryError::BudgetExceeded("adjacent edges"));
        }
        self.budget.charge(edges.len(), true)?;
        Ok(edges)
    }
}

impl QuerySource for BoundedSource<'_> {
    fn get_node(&self, uri: &SymbolUri) -> Result<Option<CodeEntityNode>, QueryError> {
        self.budget.charge(1, false)?;
        self.source.get_node(uri)
    }
    fn nodes_by_name(&self, name: &str) -> Result<Vec<CodeEntityNode>, QueryError> {
        self.indexed_nodes(name, false)
    }
    fn nodes_for_file(&self, path: &str) -> Result<Vec<CodeEntityNode>, QueryError> {
        self.indexed_nodes(path, true)
    }
    fn for_each_node(
        &self,
        visit: &mut dyn FnMut(CodeEntityNode) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        self.source.for_each_node(&mut |node| {
            self.budget.charge(1, false)?;
            visit(node)
        })
    }
    fn for_each_edge(
        &self,
        visit: &mut dyn FnMut(CodeEdge) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        self.source.for_each_edge(&mut |edge| {
            self.budget.charge(1, true)?;
            visit(edge)
        })
    }
    fn outgoing_edges(&self, uri: &SymbolUri) -> Result<Vec<CodeEdge>, QueryError> {
        self.adjacent(uri, false)
    }
    fn incoming_edges(&self, uri: &SymbolUri) -> Result<Vec<CodeEdge>, QueryError> {
        self.adjacent(uri, true)
    }
    fn node_count(&self) -> Result<usize, QueryError> {
        self.source.node_count()
    }
    fn edge_count(&self) -> Result<usize, QueryError> {
        self.source.edge_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EdgeKind, NodeKind};
    use crate::query::fixtures::Fixture;

    #[test]
    fn both_backends_share_allowances_and_observe_cancellation_during_scans() {
        let mut f = Fixture::new("budget");
        let a = f.add("lib.rs", None, "a", NodeKind::Function, 1);
        let b = f.add("lib.rs", None, "b", NodeKind::Function, 2);
        let c = f.add("lib.rs", None, "c", NodeKind::Function, 3);
        f.edge(&a, &b, EdgeKind::Calls);
        f.edge(&a, &c, EdgeKind::Calls);
        let dir = tempfile::tempdir().unwrap();
        let store = GraphStore::open(dir.path().join("graph.redb")).unwrap();
        store.save_graph(&f.graph).unwrap();
        for source in [
            QuerySourceRef::Memory(&f.graph),
            QuerySourceRef::Store(&store),
        ] {
            let budget = Arc::new(Budget::new(Default::default()));
            budget.edges.store(2, Ordering::Relaxed);
            budget.nodes.store(3, Ordering::Relaxed);
            let read = BoundedSource {
                source,
                budget: budget.clone(),
            };
            assert_eq!(read.incoming_edges(&b).unwrap().len(), 1);
            assert!(matches!(
                read.outgoing_edges(&a),
                Err(QueryError::BudgetExceeded(_))
            ));
            assert_eq!(read.nodes_by_name("b").unwrap().len(), 1);
            assert!(matches!(
                read.nodes_for_file("lib.rs"),
                Err(QueryError::BudgetExceeded(_))
            ));
            let mut count = 0;
            let result = read.for_each_node(&mut |_| {
                count += 1;
                budget.cancelled.store(true, Ordering::Relaxed);
                Ok(())
            });
            assert_eq!(result, Err(QueryError::Cancelled));
            assert_eq!(count, 1);
        }
    }
}
