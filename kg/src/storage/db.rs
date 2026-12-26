//! `redb`-backed persistent graph storage.
//!
//! [`GraphStore`] owns one redb [`Database`] with four tables defined in
//! [`super::schema`]. Writes always flow through a [`WriteBatch`] and commit in
//! one transaction with immediate durability; reads always use a redb read
//! transaction, which provides a consistent snapshot of nodes and edges.
//!
//! The store never decodes a record without the codec's size, version, and
//! validation checks, and it never writes an edge whose endpoints are absent
//! from the post-write node set.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::Path;

use redb::{Database, ReadTransaction, ReadableTable, ReadableTableMetadata, WriteTransaction};
use serde::{Deserialize, Serialize};

use crate::graph::{GraphStats, MemoryGraph};
use crate::model::{CodeEdge, CodeEntityNode, EdgeKind, SymbolUri};

use super::error::StorageError;
use super::schema::{
    self, FileIndex, META_LAST_COMMIT, META_REPO_NAME, META_SCHEMA_VERSION, STORAGE_SCHEMA_VERSION,
    TABLE_EDGE_FILES, TABLE_EDGE_ORDER, TABLE_EDGE_SOURCES, TABLE_EDGE_TARGETS, TABLE_EDGES,
    TABLE_FILE_INDEX, TABLE_META, TABLE_NODE_EDGES, TABLE_NODE_NAMES, TABLE_NODES,
};
use super::transaction::{WriteBatch, WriteReport};

/// Summary returned by [`GraphStore::verify`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StoreReport {
    /// Number of node records in the store.
    pub nodes: usize,
    /// Number of edge records in the store.
    pub edges: usize,
    /// Number of distinct file index records.
    pub files: usize,
}

/// Raw versus encoded payload sizes for the persisted graph records.
///
/// Keys and index entries are excluded; this measures the record value codec
/// (including `KGZ1` compression) so storage reduction can be benchmarked
/// independently of `redb` page allocation and file preallocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EncodingStats {
    pub node_records: usize,
    pub edge_records: usize,
    pub file_index_records: usize,
    pub total_records: usize,
    pub raw_bytes: u64,
    pub encoded_bytes: u64,
    pub compressed_records: usize,
}

impl EncodingStats {
    /// Ratio of encoded value bytes to raw codec bytes.
    pub fn compression_ratio(&self) -> f64 {
        if self.raw_bytes == 0 {
            1.0
        } else {
            self.encoded_bytes as f64 / self.raw_bytes as f64
        }
    }
}

/// A persistent code knowledge graph.
///
/// The in-memory graph is not held open by the store. Callers load with
/// [`GraphStore::load_graph`] or [`GraphStore::load_all`], mutate in memory, and
/// persist with [`GraphStore::write_batch`] or [`GraphStore::save_batch`].
/// Because redb permits only one writer at a time, concurrent callers serialize
/// on [`GraphStore::write_batch`] without corrupting the store.
pub struct GraphStore {
    db: Database,
    readonly: bool,
}

impl fmt::Debug for GraphStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GraphStore")
            .field("schema_version", &STORAGE_SCHEMA_VERSION)
            .finish_non_exhaustive()
    }
}

impl GraphStore {
    /// Open an existing store or create a new one at `path`.
    ///
    /// The parent directory is created when missing. Tables are opened inside a
    /// write transaction, which creates them if needed, and the physical schema
    /// version is stamped into `TABLE_META`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let db = Database::create(path)?;

        // Inspect the version in an aborted write transaction. Opening every
        // table creates it if missing, so a brand-new store can be inspected
        // without committing the table definitions yet.
        let stored_version = {
            let transaction = db.begin_write()?;
            create_tables(&transaction)?;
            let has_nodes = {
                let nodes = transaction.open_table(TABLE_NODES)?;
                nodes.len()? > 0
            };
            let stored_version = read_stored_version(&transaction)?;

            if stored_version.is_none() && has_nodes {
                return Err(StorageError::CorruptMetadata {
                    key: META_SCHEMA_VERSION.to_string(),
                    reason: "nodes exist but no schema version is recorded".to_string(),
                });
            }

            // Dropping the transaction aborts it; the migration and stamping
            // transaction below creates the tables for real.
            stored_version
        };

        match stored_version {
            Some(found) if found > STORAGE_SCHEMA_VERSION => {
                return Err(StorageError::SchemaTooNew {
                    found,
                    supported: STORAGE_SCHEMA_VERSION,
                });
            }
            Some(found) if found < STORAGE_SCHEMA_VERSION => {
                // Close the handle before copying so the backup is a complete
                // file and Windows can copy it. The migration itself is one
                // atomic redb transaction.
                drop(db);
                let backup = migration_backup_path(path, found);
                std::fs::copy(path, &backup)?;
                tracing::info!(
                    from = found,
                    to = STORAGE_SCHEMA_VERSION,
                    backup = %backup.display(),
                    "migrating knowledge graph store"
                );

                let db = Database::create(path)?;
                let transaction = db.begin_write()?;
                create_tables(&transaction)?;
                migrate(&transaction, found)?;
                stamp_version(&transaction)?;
                transaction.commit()?;
                return Ok(Self {
                    db,
                    readonly: false,
                });
            }
            _ => {}
        }

        let transaction = db.begin_write()?;
        create_tables(&transaction)?;
        stamp_version(&transaction)?;
        transaction.commit()?;
        Ok(Self {
            db,
            readonly: false,
        })
    }

    /// Open an existing database without creating, migrating, or stamping it.
    ///
    /// Uses a private redb view and read transactions only. Returns
    /// `StorageError::NotFound` when the file is absent,
    /// `StorageError::SchemaTooNew` when the store is newer than this binary,
    /// and `StorageError::SchemaTooOld` when it needs a writer-run migration.
    ///
    /// This differs from [`GraphStore::open`] in five important ways:
    /// - Missing file: `open` creates a new database; `open_existing` returns `NotFound`.
    /// - Missing tables: `open` creates them; `open_existing` returns a `Table` error.
    /// - Schema migration: `open` runs `migrate` and stamps the version; `open_existing`
    ///   refuses newer and older versions without a write transaction.
    /// - Unstamped store with nodes: both return `CorruptMetadata`.
    /// - Transactions: `open` starts with a write transaction; `open_existing` uses
    ///   read transactions only.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref();

        // Check if the file exists before attempting to open it.
        // Database::open on a non-existent file returns a NotFound error that
        // we can map, but we want a clean error message with the path.
        if !path.exists() {
            return Err(StorageError::NotFound {
                path: path.to_path_buf(),
            });
        }

        // redb 2 asserts internal layout invariants on some truncated
        // headers. Keep those failures on the same diagnostic path as other
        // unreadable stores, including when inspecting an old generation.
        let db = std::panic::catch_unwind(|| -> Result<_, StorageError> {
            Ok(Database::builder().create_with_backend(super::reader::Reader::open(path)?)?)
        })
        .map_err(|_| {
            StorageError::Integrity(format!("invalid database layout at {}", path.display()))
        })??;

        // Verify the base tables exist before reading metadata/version. Newer
        // secondary-index tables are checked after version compatibility so an
        // older store reports SchemaTooOld and an unstamped store reports
        // CorruptMetadata rather than a raw missing-table error.
        {
            let transaction = db.begin_read()?;
            let _ = transaction.open_table(TABLE_NODES)?;
            let _ = transaction.open_table(TABLE_EDGES)?;
            let _ = transaction.open_table(TABLE_FILE_INDEX)?;
            let _ = transaction.open_table(TABLE_META)?;
        }

        // Read and verify the schema version without migrating.
        let stored_version = {
            let transaction = db.begin_read()?;
            let meta = transaction.open_table(TABLE_META)?;
            match meta.get(META_SCHEMA_VERSION)? {
                Some(value) => {
                    let text = std::str::from_utf8(value.value()).map_err(|error| {
                        StorageError::CorruptMetadata {
                            key: META_SCHEMA_VERSION.to_string(),
                            reason: error.to_string(),
                        }
                    })?;
                    Some(
                        text.parse::<u32>()
                            .map_err(|error| StorageError::CorruptMetadata {
                                key: META_SCHEMA_VERSION.to_string(),
                                reason: error.to_string(),
                            })?,
                    )
                }
                None => None,
            }
        };

        match stored_version {
            None => {
                // Unstamped store. Check if it has nodes to distinguish from
                // a corrupt empty store (open() would have stamped it).
                let has_nodes = {
                    let transaction = db.begin_read()?;
                    let nodes = transaction.open_table(TABLE_NODES)?;
                    nodes.len()? > 0
                };
                if has_nodes {
                    return Err(StorageError::CorruptMetadata {
                        key: META_SCHEMA_VERSION.to_string(),
                        reason: "nodes exist but no schema version is recorded".to_string(),
                    });
                }
                // Empty unstamped store is valid but unusual; accept it.
            }
            Some(found) if found > STORAGE_SCHEMA_VERSION => {
                return Err(StorageError::SchemaTooNew {
                    found,
                    supported: STORAGE_SCHEMA_VERSION,
                });
            }
            Some(found) if found < STORAGE_SCHEMA_VERSION => {
                return Err(StorageError::SchemaTooOld {
                    found,
                    supported: STORAGE_SCHEMA_VERSION,
                });
            }
            Some(_) => {}
        }

        {
            let transaction = db.begin_read()?;
            let _ = transaction.open_table(TABLE_NODE_EDGES)?;
            let _ = transaction.open_table(TABLE_EDGE_SOURCES)?;
            let _ = transaction.open_table(TABLE_EDGE_TARGETS)?;
            let _ = transaction.open_table(TABLE_EDGE_FILES)?;
            let _ = transaction.open_table(TABLE_EDGE_ORDER)?;
            let _ = transaction.open_table(TABLE_NODE_NAMES)?;
        }

        Ok(Self { db, readonly: true })
    }

    pub(crate) fn require_writer(&self) -> Result<(), StorageError> {
        if self.readonly {
            return Err(StorageError::ReadOnly);
        }
        Ok(())
    }

    /// Read the physical schema version recorded in the store.
    pub fn schema_version(&self) -> Result<u32, StorageError> {
        let raw =
            self.get_meta(META_SCHEMA_VERSION)?
                .ok_or_else(|| StorageError::CorruptMetadata {
                    key: META_SCHEMA_VERSION.to_string(),
                    reason: "metadata key is missing".to_string(),
                })?;
        raw.parse::<u32>()
            .map_err(|error| StorageError::CorruptMetadata {
                key: META_SCHEMA_VERSION.to_string(),
                reason: error.to_string(),
            })
    }

    /// Persist a collection of nodes and edges as one atomic batch.
    ///
    /// The file index is maintained automatically. Edges whose endpoints are
    /// not present after the batch are rejected and the whole batch is aborted.
    pub fn save_batch(
        &self,
        nodes: &[CodeEntityNode],
        edges: &[CodeEdge],
    ) -> Result<WriteReport, StorageError> {
        let mut batch = WriteBatch::new();
        for node in nodes {
            batch.put_node(node.clone());
        }
        for edge in edges {
            batch.put_edge(edge.clone());
        }
        self.write_batch(&batch)
    }

    /// Persist every node and edge currently in a [`MemoryGraph`].
    ///
    /// This is an upsert, not a replacement: rows that are absent from the
    /// graph remain in the store. Use [`WriteBatch::remove_file`] or
    /// [`WriteBatch::remove_node`] to delete records.
    pub fn save_graph(&self, graph: &MemoryGraph) -> Result<WriteReport, StorageError> {
        let mut batch = WriteBatch::new();
        for node in graph.graph().node_weights() {
            batch.put_node(node.clone());
        }

        for edge_index in graph.graph().edge_indices() {
            let (source_index, target_index) =
                graph.graph().edge_endpoints(edge_index).ok_or_else(|| {
                    StorageError::Integrity(format!("graph edge {edge_index:?} has no endpoints"))
                })?;
            let source = graph.get_node(source_index).ok_or_else(|| {
                StorageError::Integrity(format!(
                    "graph edge {edge_index:?} has a missing source node"
                ))
            })?;
            let target = graph.get_node(target_index).ok_or_else(|| {
                StorageError::Integrity(format!(
                    "graph edge {edge_index:?} has a missing target node"
                ))
            })?;
            let weight = graph.get_edge(edge_index).ok_or_else(|| {
                StorageError::Integrity(format!("graph edge {edge_index:?} has no weight"))
            })?;

            let mut edge = CodeEdge::new(source.uri().clone(), target.uri().clone(), weight.kind())
                .with_confidence(weight.confidence().value())?;
            if let Some(span) = weight.call_site() {
                edge = edge.with_call_site(span);
            }
            batch.put_edge(edge);
        }

        self.write_batch(&batch)
    }

    /// Apply a [`WriteBatch`] atomically.
    ///
    /// Removals are resolved and applied before inserts. Edge endpoints are
    /// checked against the post-write node set, and any failure aborts the whole
    /// batch.
    pub fn write_batch(&self, batch: &WriteBatch) -> Result<WriteReport, StorageError> {
        self.require_writer()?;
        super::transaction::apply(&self.db, batch)
    }

    /// Load all nodes and edges from one consistent snapshot.
    pub fn load_all(&self) -> Result<(Vec<CodeEntityNode>, Vec<CodeEdge>), StorageError> {
        let transaction = self.db.begin_read()?;
        Ok((read_nodes(&transaction)?, read_edges(&transaction)?))
    }

    /// Load a fresh [`MemoryGraph`] from one consistent snapshot.
    pub fn load_graph(&self) -> Result<MemoryGraph, StorageError> {
        let transaction = self.db.begin_read()?;
        let nodes = read_nodes(&transaction)?;
        let edges = read_edges(&transaction)?;

        let mut graph = MemoryGraph::new();
        for node in nodes {
            graph.add_node(node)?;
        }
        for edge in edges {
            graph.add_edge(edge)?;
        }
        Ok(graph)
    }

    /// Read one node by canonical URI.
    pub fn get_node(&self, uri: &SymbolUri) -> Result<Option<CodeEntityNode>, StorageError> {
        let transaction = self.db.begin_read()?;
        let table = transaction.open_table(TABLE_NODES)?;
        match table.get(uri.as_str())? {
            Some(value) => Ok(Some(schema::decode_node(value.value())?)),
            None => Ok(None),
        }
    }

    /// Read one edge by its primary edge key.
    pub fn get_edge_by_key(&self, key: &str) -> Result<Option<CodeEdge>, StorageError> {
        let transaction = self.db.begin_read()?;
        let table = transaction.open_table(TABLE_EDGES)?;
        match table.get(key)? {
            Some(value) => Ok(Some(schema::decode_edge(value.value())?)),
            None => Ok(None),
        }
    }

    /// Read all nodes matching an unqualified symbol name using the persistent
    /// name index. Results are sorted by canonical URI.
    pub fn nodes_by_name(&self, name: &str) -> Result<Vec<CodeEntityNode>, StorageError> {
        self.nodes_by_name_limit(name, usize::MAX)
    }

    pub(crate) fn nodes_by_name_limit(
        &self,
        name: &str,
        limit: usize,
    ) -> Result<Vec<CodeEntityNode>, StorageError> {
        let transaction = self.db.begin_read()?;
        let names = transaction.open_table(TABLE_NODE_NAMES)?;
        let nodes = transaction.open_table(TABLE_NODES)?;
        let mut uris = Vec::new();
        for entry in names.range((name, "")..)?.take(limit) {
            let (key, _) = entry?;
            let (indexed_name, uri) = key.value();
            if indexed_name != name {
                break;
            }
            uris.push(uri.to_string());
        }
        uris.sort();
        uris.dedup();
        let mut result = Vec::with_capacity(uris.len());
        for uri in uris {
            let Some(value) = nodes.get(uri.as_str())? else {
                return Err(StorageError::Integrity(format!(
                    "node name index references missing node '{uri}'"
                )));
            };
            result.push(schema::decode_node(value.value())?);
        }
        Ok(result)
    }

    /// All node URIs in key order without decoding node bodies.
    pub fn all_node_uris(&self) -> Result<Vec<String>, StorageError> {
        let transaction = self.db.begin_read()?;
        let nodes = transaction.open_table(TABLE_NODES)?;
        let mut uris = Vec::with_capacity(nodes.len()? as usize);
        for entry in nodes.iter()? {
            let (key, _) = entry?;
            uris.push(key.value().to_string());
        }
        Ok(uris)
    }

    /// Edges whose canonical source URI is `source`, ordered by edge key.
    pub fn edges_from_source(&self, source: &SymbolUri) -> Result<Vec<CodeEdge>, StorageError> {
        self.adjacent_edges(source, false, usize::MAX)
    }

    /// Edges whose canonical target URI is `target`, ordered by edge key.
    pub fn edges_into_target(&self, target: &SymbolUri) -> Result<Vec<CodeEdge>, StorageError> {
        self.adjacent_edges(target, true, usize::MAX)
    }

    /// Edges with at least one endpoint in `file_path`, deduplicated and
    /// ordered by primary edge key.
    pub fn edges_touching_file(&self, file_path: &str) -> Result<Vec<CodeEdge>, StorageError> {
        let transaction = self.db.begin_read()?;
        let files = transaction.open_table(TABLE_EDGE_FILES)?;
        let edges = transaction.open_table(TABLE_EDGES)?;
        let mut keys = BTreeSet::new();
        for entry in files.range((file_path, "")..)? {
            let (key, _) = entry?;
            let (indexed_file, edge_key) = key.value();
            if indexed_file != file_path {
                break;
            }
            keys.insert(edge_key.to_string());
        }
        let mut result = Vec::with_capacity(keys.len());
        for key in keys {
            let Some(value) = edges.get(key.as_str())? else {
                return Err(StorageError::Integrity(format!(
                    "edge file index references missing edge '{key}'"
                )));
            };
            result.push(schema::decode_edge(value.value())?);
        }
        Ok(result)
    }

    pub(crate) fn adjacent_edges(
        &self,
        node: &SymbolUri,
        incoming: bool,
        limit: usize,
    ) -> Result<Vec<CodeEdge>, StorageError> {
        let definition = if incoming {
            TABLE_EDGE_TARGETS
        } else {
            TABLE_EDGE_SOURCES
        };
        let uri = node.as_str();
        let transaction = self.db.begin_read()?;
        let index = transaction.open_table(definition)?;
        let edges = transaction.open_table(TABLE_EDGES)?;
        let mut keys = Vec::new();
        for entry in index.range((uri, "")..)?.take(limit) {
            let (key, _) = entry?;
            let (indexed_uri, edge_key) = key.value();
            if indexed_uri != uri {
                break;
            }
            keys.push(edge_key.to_string());
        }
        keys.sort();
        keys.dedup();
        let mut result = Vec::with_capacity(keys.len());
        for key in keys {
            let Some(value) = edges.get(key.as_str())? else {
                return Err(StorageError::Integrity(format!(
                    "edge index references missing edge '{key}'"
                )));
            };
            result.push(schema::decode_edge(value.value())?);
        }
        Ok(result)
    }

    /// Visit every persisted node in URI order. The callback returns `false`
    /// to stop early. Memory use stays bounded by one decoded record.
    pub fn for_each_node(
        &self,
        mut visit: impl FnMut(CodeEntityNode) -> Result<bool, StorageError>,
    ) -> Result<(), StorageError> {
        let transaction = self.db.begin_read()?;
        let table = transaction.open_table(TABLE_NODES)?;
        for entry in table.iter()? {
            let (_, value) = entry?;
            let node = schema::decode_node(value.value())?;
            if !visit(node)? {
                break;
            }
        }
        Ok(())
    }

    /// Visit every persisted edge in deterministic export order
    /// `(source, kind, target)`. The callback returns `false` to stop early.
    pub fn for_each_edge_ordered(
        &self,
        mut visit: impl FnMut(CodeEdge) -> Result<bool, StorageError>,
    ) -> Result<(), StorageError> {
        let transaction = self.db.begin_read()?;
        let order = transaction.open_table(TABLE_EDGE_ORDER)?;
        let edges = transaction.open_table(TABLE_EDGES)?;
        for entry in order.iter()? {
            let (_, edge_key) = entry?;
            let key = edge_key.value();
            let Some(value) = edges.get(key)? else {
                return Err(StorageError::Integrity(format!(
                    "edge order index references missing edge '{key}'"
                )));
            };
            let edge = schema::decode_edge(value.value())?;
            if !visit(edge)? {
                break;
            }
        }
        Ok(())
    }

    /// Read one edge by its identity.
    pub fn get_edge(
        &self,
        source: &SymbolUri,
        target: &SymbolUri,
        kind: EdgeKind,
    ) -> Result<Option<CodeEdge>, StorageError> {
        let key = schema::edge_key(source, target, kind);
        let transaction = self.db.begin_read()?;
        let table = transaction.open_table(TABLE_EDGES)?;
        match table.get(key.as_str())? {
            Some(value) => Ok(Some(schema::decode_edge(value.value())?)),
            None => Ok(None),
        }
    }

    /// Read the file index for one file.
    pub fn file_index(&self, file_path: &str) -> Result<Option<FileIndex>, StorageError> {
        let transaction = self.db.begin_read()?;
        read_file_index(&transaction, file_path)
    }

    /// Read all nodes for one file, ordered by canonical URI.
    pub fn nodes_for_file(&self, file_path: &str) -> Result<Vec<CodeEntityNode>, StorageError> {
        self.nodes_for_file_limit(file_path, usize::MAX)
    }

    pub(crate) fn nodes_for_file_limit(
        &self,
        file_path: &str,
        limit: usize,
    ) -> Result<Vec<CodeEntityNode>, StorageError> {
        let transaction = self.db.begin_read()?;
        let Some(index) = read_file_index(&transaction, file_path)? else {
            return Ok(Vec::new());
        };

        let table = transaction.open_table(TABLE_NODES)?;
        let mut nodes = Vec::with_capacity(index.len().min(limit));
        for uri in index.nodes().iter().take(limit) {
            match table.get(uri.as_str())? {
                Some(value) => nodes.push(schema::decode_node(value.value())?),
                None => {
                    return Err(StorageError::Integrity(format!(
                        "file index for '{file_path}' references missing node '{uri}'"
                    )));
                }
            }
        }
        Ok(nodes)
    }

    /// Read the node URIs indexed for one file.
    pub fn node_uris_for_file(&self, file_path: &str) -> Result<Vec<SymbolUri>, StorageError> {
        let transaction = self.db.begin_read()?;
        Ok(read_file_index(&transaction, file_path)?
            .map(|index| index.nodes().to_vec())
            .unwrap_or_default())
    }

    /// Number of persisted nodes.
    pub fn node_count(&self) -> Result<usize, StorageError> {
        let transaction = self.db.begin_read()?;
        let table = transaction.open_table(TABLE_NODES)?;
        Ok(table.len()? as usize)
    }

    /// Number of persisted edges.
    pub fn edge_count(&self) -> Result<usize, StorageError> {
        let transaction = self.db.begin_read()?;
        let table = transaction.open_table(TABLE_EDGES)?;
        Ok(table.len()? as usize)
    }

    /// Compute graph statistics without materializing an in-memory graph.
    ///
    /// Results match [`MemoryGraph::stats`] while decoding one record at a
    /// time from one consistent read snapshot.
    pub fn stats(&self) -> Result<GraphStats, StorageError> {
        let transaction = self.db.begin_read()?;
        let nodes_table = transaction.open_table(TABLE_NODES)?;
        let edges_table = transaction.open_table(TABLE_EDGES)?;
        let mut stats = GraphStats {
            total_nodes: nodes_table.len()? as usize,
            total_edges: edges_table.len()? as usize,
            ..GraphStats::default()
        };

        let mut files = HashSet::new();
        let mut nodes_by_kind: HashMap<&'static str, usize> = HashMap::new();
        for entry in nodes_table.iter()? {
            let (_, value) = entry?;
            let node = schema::decode_node(value.value())?;
            files.insert(node.file_path().to_string());
            *nodes_by_kind.entry(node.kind().as_str()).or_default() += 1;
            if node.kind().is_callable() {
                stats.total_callables += 1;
            }
            if node.kind().is_type_definition() {
                stats.total_types += 1;
            }
        }
        stats.total_files = files.len();
        stats.nodes_by_kind = nodes_by_kind
            .into_iter()
            .map(|(kind, count)| (kind.to_string(), count))
            .collect();

        let mut edges_by_kind: HashMap<&'static str, usize> = HashMap::new();
        for entry in edges_table.iter()? {
            let (_, value) = entry?;
            let edge = schema::decode_edge(value.value())?;
            *edges_by_kind.entry(edge.kind().as_str()).or_default() += 1;
        }
        stats.edges_by_kind = edges_by_kind
            .into_iter()
            .map(|(kind, count)| (kind.to_string(), count))
            .collect();
        Ok(stats)
    }

    /// Measure raw codec bytes versus encoded value bytes for graph records.
    ///
    /// This reads the compressed-record header when present and does not
    /// decode records, so it is cheap enough for status/benchmark diagnostics.
    pub fn encoding_stats(&self) -> Result<EncodingStats, StorageError> {
        let transaction = self.db.begin_read()?;
        let mut stats = EncodingStats::default();

        let accumulate = |value: &[u8], stats: &mut EncodingStats| {
            let encoded = value.len() as u64;
            let (raw, compressed) = if value.len() >= 8 && &value[..4] == b"KGZ1" {
                let original = u32::from_le_bytes([value[4], value[5], value[6], value[7]]) as u64;
                (original, true)
            } else {
                (encoded, false)
            };
            stats.total_records += 1;
            stats.raw_bytes += raw;
            stats.encoded_bytes += encoded;
            if compressed {
                stats.compressed_records += 1;
            }
        };

        let nodes = transaction.open_table(TABLE_NODES)?;
        for entry in nodes.iter()? {
            let (_, value) = entry?;
            stats.node_records += 1;
            accumulate(value.value(), &mut stats);
        }
        let edges = transaction.open_table(TABLE_EDGES)?;
        for entry in edges.iter()? {
            let (_, value) = entry?;
            stats.edge_records += 1;
            accumulate(value.value(), &mut stats);
        }
        let files = transaction.open_table(TABLE_FILE_INDEX)?;
        for entry in files.iter()? {
            let (_, value) = entry?;
            stats.file_index_records += 1;
            accumulate(value.value(), &mut stats);
        }
        Ok(stats)
    }

    /// Actual indexed paths, including legacy or damaged entries that still
    /// have nodes but lack a hash. An empty hash never matches a target blob.
    pub fn file_manifest(&self) -> Result<BTreeMap<String, String>, StorageError> {
        let tx = self.db.begin_read()?;
        let files = tx.open_table(TABLE_FILE_INDEX)?;
        let meta = tx.open_table(TABLE_META)?;
        let mut result = BTreeMap::new();
        for row in files.iter()? {
            let (path, _) = row?;
            let key = crate::file_hash_key(path.value());
            let value = meta.get(key.as_str())?;
            let hash = value
                .as_ref()
                .map(|v| {
                    std::str::from_utf8(v.value()).map_err(|error| StorageError::CorruptMetadata {
                        key,
                        reason: error.to_string(),
                    })
                })
                .transpose()?
                .unwrap_or_default();
            result.insert(path.value().to_owned(), hash.to_owned());
        }
        Ok(result)
    }

    /// Pre-resolution-facts stores need a one-time replay from the intended
    /// snapshot even where the old content hash still matches.
    pub fn replayable_manifest(&self) -> Result<BTreeMap<String, String>, StorageError> {
        let mut manifest = self.file_manifest()?;
        let tx = self.db.begin_read()?;
        let meta = tx.open_table(TABLE_META)?;
        for (path, hash) in &mut manifest {
            if meta
                .get(format!("resolution_v1:{path}").as_str())?
                .is_none()
            {
                hash.clear();
            }
        }
        Ok(manifest)
    }

    pub(crate) fn meta_prefix(
        &self,
        prefix: &str,
    ) -> Result<BTreeMap<String, String>, StorageError> {
        let tx = self.db.begin_read()?;
        let meta = tx.open_table(TABLE_META)?;
        let mut values = BTreeMap::new();
        for row in meta.range(prefix..)? {
            let (key, value) = row?;
            let Some(path) = key.value().strip_prefix(prefix) else {
                break;
            };
            let text = std::str::from_utf8(value.value()).map_err(|error| {
                StorageError::CorruptMetadata {
                    key: key.value().to_owned(),
                    reason: error.to_string(),
                }
            })?;
            values.insert(path.to_owned(), text.to_owned());
        }
        Ok(values)
    }

    /// Read a UTF-8 metadata value.
    pub fn get_meta(&self, key: &str) -> Result<Option<String>, StorageError> {
        let transaction = self.db.begin_read()?;
        let table = transaction.open_table(TABLE_META)?;
        match table.get(key)? {
            Some(value) => std::str::from_utf8(value.value())
                .map(|text| Some(text.to_string()))
                .map_err(|error| StorageError::CorruptMetadata {
                    key: key.to_string(),
                    reason: error.to_string(),
                }),
            None => Ok(None),
        }
    }

    /// Set a UTF-8 metadata value in its own immediate transaction.
    pub fn set_meta(&self, key: &str, value: &str) -> Result<(), StorageError> {
        self.require_writer()?;
        let mut transaction = self.db.begin_write()?;
        transaction.set_durability(redb::Durability::Immediate);
        {
            let mut table = transaction.open_table(TABLE_META)?;
            table.insert(key, value.as_bytes())?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Record the last indexed VCS commit (used by Phase 5).
    pub fn set_last_commit(&self, commit: &str) -> Result<(), StorageError> {
        self.set_meta(META_LAST_COMMIT, commit)
    }

    /// Read the last indexed VCS commit, if one has been recorded.
    pub fn last_commit(&self) -> Result<Option<String>, StorageError> {
        self.get_meta(META_LAST_COMMIT)
    }

    /// Record whether the graph is known to be stale after a failed hook.
    pub fn set_stale(&self, stale: bool) -> Result<(), StorageError> {
        self.set_meta(
            super::schema::META_GRAPH_STALE,
            if stale { "true" } else { "false" },
        )
    }

    /// Check whether the graph is marked stale.
    pub fn is_stale(&self) -> Result<bool, StorageError> {
        Ok(self.get_meta(super::schema::META_GRAPH_STALE)?.as_deref() == Some("true"))
    }

    /// Record the repository name associated with this store.
    pub fn set_repo_name(&self, name: &str) -> Result<(), StorageError> {
        self.set_meta(META_REPO_NAME, name)
    }

    /// Read the repository name associated with this store.
    pub fn repo_name(&self) -> Result<Option<String>, StorageError> {
        self.get_meta(META_REPO_NAME)
    }

    /// Compact the underlying database file.
    ///
    /// Returns `true` when compaction changed the file. Compaction requires an
    /// exclusive `&mut self` because redb rewrites the backing file.
    pub fn compact(&mut self) -> Result<bool, StorageError> {
        self.require_writer()?;
        self.db.compact().map_err(StorageError::from)
    }

    /// Validate table contents and cross-table references.
    ///
    /// Checks that every record decodes, every primary key matches its record
    /// identity, every edge endpoint exists, every node appears in exactly one
    /// file index, and every index entry points back to a node in the same file.
    pub fn verify(&self) -> Result<StoreReport, StorageError> {
        let transaction = self.db.begin_read()?;

        let node_table = transaction.open_table(TABLE_NODES)?;
        let mut node_files = BTreeMap::new();
        let mut expected_node_names = BTreeSet::new();
        let mut node_count = 0usize;
        for entry in node_table.iter()? {
            let (key, value) = entry?;
            let node = schema::decode_node(value.value())?;
            if key.value() != node.uri().as_str() {
                return Err(StorageError::Integrity(format!(
                    "node key '{}' does not match record URI '{}'",
                    key.value(),
                    node.uri()
                )));
            }
            expected_node_names.insert((node.name().to_string(), node.uri().as_str().to_string()));
            if node_files
                .insert(node.uri().clone(), node.file_path().to_string())
                .is_some()
            {
                return Err(StorageError::Integrity(format!(
                    "node '{}' is stored more than once",
                    node.uri()
                )));
            }
            node_count += 1;
        }

        let edge_table = transaction.open_table(TABLE_EDGES)?;
        let mut expected_sources = BTreeSet::new();
        let mut expected_targets = BTreeSet::new();
        let mut expected_files = BTreeSet::new();
        let mut expected_order = BTreeSet::new();
        let mut expected_node_edges = BTreeSet::new();
        let mut edge_count = 0usize;
        for entry in edge_table.iter()? {
            let (key, value) = entry?;
            let edge = schema::decode_edge(value.value())?;

            let expected = schema::edge_key(edge.source_uri(), edge.target_uri(), edge.kind());
            if key.value() != expected {
                return Err(StorageError::Integrity(format!(
                    "edge key '{}' does not match its stored identity",
                    key.value()
                )));
            }

            if !node_files.contains_key(edge.source_uri()) {
                return Err(StorageError::Integrity(format!(
                    "edge source '{}' is not stored",
                    edge.source_uri()
                )));
            }
            if !node_files.contains_key(edge.target_uri()) {
                return Err(StorageError::Integrity(format!(
                    "edge target '{}' is not stored",
                    edge.target_uri()
                )));
            }
            let key_text = expected.clone();
            let source = edge.source_uri();
            let target = edge.target_uri();
            expected_sources.insert((source.as_str().to_string(), key_text.clone()));
            expected_targets.insert((target.as_str().to_string(), key_text.clone()));
            expected_node_edges.insert((source.as_str().to_string(), key_text.clone()));
            expected_node_edges.insert((target.as_str().to_string(), key_text.clone()));
            expected_order.insert((
                schema::edge_order_key(source, edge.kind(), target),
                key_text.clone(),
            ));
            for uri in [source, target] {
                if let Ok(parsed) = uri.parse() {
                    expected_files.insert((parsed.file_path, key_text.clone()));
                }
            }
            edge_count += 1;
        }

        let file_table = transaction.open_table(TABLE_FILE_INDEX)?;
        let mut indexed = BTreeSet::new();
        let mut files = 0usize;

        for entry in file_table.iter()? {
            let (key, value) = entry?;
            let index = schema::decode_file_index(value.value())?;
            if index.file_path() != key.value() {
                return Err(StorageError::Integrity(format!(
                    "file index key '{}' does not match record path '{}'",
                    key.value(),
                    index.file_path()
                )));
            }

            files += 1;
            for uri in index.nodes() {
                if !indexed.insert(uri.clone()) {
                    return Err(StorageError::Integrity(format!(
                        "node '{uri}' appears in more than one file index"
                    )));
                }
                match node_files.get(uri) {
                    Some(file_path) if file_path == index.file_path() => {}
                    Some(file_path) => {
                        return Err(StorageError::Integrity(format!(
                            "node '{uri}' is indexed under '{}' but stored under '{file_path}'",
                            index.file_path()
                        )));
                    }
                    None => {
                        return Err(StorageError::Integrity(format!(
                            "file index '{}' references missing node '{uri}'",
                            index.file_path()
                        )));
                    }
                }
            }
        }

        if indexed.len() != node_files.len() || !node_files.keys().all(|uri| indexed.contains(uri))
        {
            let missing: Vec<_> = node_files
                .keys()
                .filter(|uri| !indexed.contains(*uri))
                .map(ToString::to_string)
                .collect();
            return Err(StorageError::Integrity(format!(
                "{} stored nodes are absent from the file index: {}",
                missing.len(),
                missing.join(", ")
            )));
        }

        verify_pair_index(
            &transaction,
            TABLE_NODE_NAMES,
            "node name",
            &expected_node_names,
        )?;
        verify_pair_index(
            &transaction,
            TABLE_NODE_EDGES,
            "node edge",
            &expected_node_edges,
        )?;
        verify_pair_index(
            &transaction,
            TABLE_EDGE_SOURCES,
            "edge source",
            &expected_sources,
        )?;
        verify_pair_index(
            &transaction,
            TABLE_EDGE_TARGETS,
            "edge target",
            &expected_targets,
        )?;
        verify_pair_index(&transaction, TABLE_EDGE_FILES, "edge file", &expected_files)?;
        verify_string_index(
            &transaction,
            TABLE_EDGE_ORDER,
            "edge order",
            &expected_order,
        )?;

        Ok(StoreReport {
            nodes: node_count,
            edges: edge_count,
            files,
        })
    }
}

fn verify_pair_index(
    transaction: &ReadTransaction,
    definition: redb::TableDefinition<(&str, &str), ()>,
    label: &str,
    expected: &BTreeSet<(String, String)>,
) -> Result<(), StorageError> {
    let table = transaction.open_table(definition)?;
    let mut actual = BTreeSet::new();
    for entry in table.iter()? {
        let (key, _) = entry?;
        actual.insert((key.value().0.to_string(), key.value().1.to_string()));
    }
    if &actual != expected {
        return Err(StorageError::Integrity(format!(
            "{label} index does not match the stored graph (expected {} entries, found {})",
            expected.len(),
            actual.len()
        )));
    }
    Ok(())
}

fn verify_string_index(
    transaction: &ReadTransaction,
    definition: redb::TableDefinition<&str, &str>,
    label: &str,
    expected: &BTreeSet<(String, String)>,
) -> Result<(), StorageError> {
    let table = transaction.open_table(definition)?;
    let mut actual = BTreeSet::new();
    for entry in table.iter()? {
        let (key, value) = entry?;
        actual.insert((key.value().to_string(), value.value().to_string()));
    }
    if &actual != expected {
        return Err(StorageError::Integrity(format!(
            "{label} index does not match the stored graph (expected {} entries, found {})",
            expected.len(),
            actual.len()
        )));
    }
    Ok(())
}

fn read_nodes(transaction: &ReadTransaction) -> Result<Vec<CodeEntityNode>, StorageError> {
    let table = transaction.open_table(TABLE_NODES)?;
    let mut nodes = Vec::with_capacity(table.len()? as usize);
    for entry in table.iter()? {
        let (_, value) = entry?;
        nodes.push(schema::decode_node(value.value())?);
    }
    Ok(nodes)
}

fn read_edges(transaction: &ReadTransaction) -> Result<Vec<CodeEdge>, StorageError> {
    let table = transaction.open_table(TABLE_EDGES)?;
    let mut edges = Vec::with_capacity(table.len()? as usize);
    for entry in table.iter()? {
        let (_, value) = entry?;
        edges.push(schema::decode_edge(value.value())?);
    }
    Ok(edges)
}

fn read_file_index(
    transaction: &ReadTransaction,
    file_path: &str,
) -> Result<Option<FileIndex>, StorageError> {
    let table = transaction.open_table(TABLE_FILE_INDEX)?;
    match table.get(file_path)? {
        Some(value) => Ok(Some(schema::decode_file_index(value.value())?)),
        None => Ok(None),
    }
}

/// Path of the backup written before migrating a store from `from`.
///
/// The backup sits next to the database (for example
/// `graph.redb.bak-v0`) and is a byte-for-byte copy made while no transaction
/// is active. A failed migration leaves the original database and this backup
/// in place.
pub fn migration_backup_path(path: impl AsRef<Path>, from: u32) -> std::path::PathBuf {
    let mut name = path.as_ref().as_os_str().to_os_string();
    name.push(format!(".bak-v{from}"));
    std::path::PathBuf::from(name)
}

fn create_tables(transaction: &WriteTransaction) -> Result<(), StorageError> {
    let _ = transaction.open_table(TABLE_NODES)?;
    let _ = transaction.open_table(TABLE_EDGES)?;
    let _ = transaction.open_table(TABLE_NODE_EDGES)?;
    let _ = transaction.open_table(TABLE_EDGE_SOURCES)?;
    let _ = transaction.open_table(TABLE_EDGE_TARGETS)?;
    let _ = transaction.open_table(TABLE_EDGE_FILES)?;
    let _ = transaction.open_table(TABLE_EDGE_ORDER)?;
    let _ = transaction.open_table(TABLE_NODE_NAMES)?;
    let _ = transaction.open_table(TABLE_FILE_INDEX)?;
    let _ = transaction.open_table(TABLE_META)?;
    Ok(())
}

fn read_stored_version(transaction: &WriteTransaction) -> Result<Option<u32>, StorageError> {
    let meta = transaction.open_table(TABLE_META)?;
    match meta.get(META_SCHEMA_VERSION)? {
        Some(value) => {
            let text = std::str::from_utf8(value.value()).map_err(|error| {
                StorageError::CorruptMetadata {
                    key: META_SCHEMA_VERSION.to_string(),
                    reason: error.to_string(),
                }
            })?;
            text.parse::<u32>()
                .map(Some)
                .map_err(|error| StorageError::CorruptMetadata {
                    key: META_SCHEMA_VERSION.to_string(),
                    reason: error.to_string(),
                })
        }
        None => Ok(None),
    }
}

fn stamp_version(transaction: &WriteTransaction) -> Result<(), StorageError> {
    let mut meta = transaction.open_table(TABLE_META)?;
    meta.insert(
        META_SCHEMA_VERSION,
        STORAGE_SCHEMA_VERSION.to_string().as_bytes(),
    )?;
    Ok(())
}

/// Apply physical-schema migrations in order.
///
/// Version `0` is the implicit layout written before metadata existed; it is
/// upgraded to `1` without touching table contents. Future versions add a
/// contiguous arm here. A missing arm is a typed error rather than a silent
/// partial upgrade.
fn migrate(transaction: &WriteTransaction, from: u32) -> Result<(), StorageError> {
    let mut version = from;
    while version < STORAGE_SCHEMA_VERSION {
        match version {
            0 => version = 1,
            1 => {
                backfill_node_edges(transaction)?;
                version = 2;
            }
            2 => {
                backfill_v3_indices(transaction)?;
                version = 3;
            }
            _ => return Err(StorageError::MissingMigration { from: version }),
        }
    }
    Ok(())
}

fn backfill_node_edges(transaction: &WriteTransaction) -> Result<(), StorageError> {
    let edge_table = transaction.open_table(TABLE_EDGES)?;
    let mut node_edge_table = transaction.open_table(TABLE_NODE_EDGES)?;
    for entry in edge_table.iter()? {
        let (key, value) = entry?;
        let edge = schema::decode_edge(value.value())?;
        let key_str = key.value();
        node_edge_table.insert((edge.source_uri().as_str(), key_str), ())?;
        node_edge_table.insert((edge.target_uri().as_str(), key_str), ())?;
    }
    Ok(())
}

fn backfill_v3_indices(transaction: &WriteTransaction) -> Result<(), StorageError> {
    {
        let node_table = transaction.open_table(TABLE_NODES)?;
        let mut name_table = transaction.open_table(TABLE_NODE_NAMES)?;
        for entry in node_table.iter()? {
            let (key, value) = entry?;
            let node = schema::decode_node(value.value())?;
            let uri = key.value();
            name_table.insert((node.name(), uri), ())?;
        }
    }

    let edge_table = transaction.open_table(TABLE_EDGES)?;
    let mut source_table = transaction.open_table(TABLE_EDGE_SOURCES)?;
    let mut target_table = transaction.open_table(TABLE_EDGE_TARGETS)?;
    let mut file_table = transaction.open_table(TABLE_EDGE_FILES)?;
    let mut order_table = transaction.open_table(TABLE_EDGE_ORDER)?;
    for entry in edge_table.iter()? {
        let (key, value) = entry?;
        let edge = schema::decode_edge(value.value())?;
        let key_str = key.value();
        let source = edge.source_uri();
        let target = edge.target_uri();
        source_table.insert((source.as_str(), key_str), ())?;
        target_table.insert((target.as_str(), key_str), ())?;
        order_table.insert(
            schema::edge_order_key(source, edge.kind(), target).as_str(),
            key_str,
        )?;
        for uri in [source, target] {
            if let Ok(parsed) = uri.parse() {
                file_table.insert((parsed.file_path.as_str(), key_str), ())?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{NodeKind, SourceSpan};
    use tempfile::tempdir;

    fn node(file_path: &str, name: &str, kind: NodeKind) -> CodeEntityNode {
        let uri = SymbolUri::new("repo", file_path, None, name, kind.default_uri_suffix()).unwrap();
        CodeEntityNode::try_new(
            uri,
            name,
            kind,
            file_path,
            "rust",
            SourceSpan::new(1, 0, 2, 0, 0, 10).unwrap(),
        )
        .unwrap()
    }

    fn edge(source: &CodeEntityNode, target: &CodeEntityNode) -> CodeEdge {
        CodeEdge::new(source.uri().clone(), target.uri().clone(), EdgeKind::Calls)
            .with_confidence(0.9)
            .unwrap()
            .with_call_site(SourceSpan::new(1, 4, 1, 12, 4, 12).unwrap())
    }

    fn store() -> (tempfile::TempDir, GraphStore) {
        let directory = tempdir().unwrap();
        let store = GraphStore::open(directory.path().join("graph.redb")).unwrap();
        (directory, store)
    }

    #[test]
    fn test_open_stamps_schema_and_reopens() {
        let (directory, store) = store();
        assert_eq!(store.schema_version().unwrap(), STORAGE_SCHEMA_VERSION);
        assert_eq!(store.node_count().unwrap(), 0);
        assert_eq!(store.edge_count().unwrap(), 0);
        assert_eq!(store.verify().unwrap(), StoreReport::default());
        drop(store);

        let reopened = GraphStore::open(directory.path().join("graph.redb")).unwrap();
        assert_eq!(reopened.schema_version().unwrap(), STORAGE_SCHEMA_VERSION);
    }

    #[test]
    fn test_save_and_load_roundtrip() {
        let (_directory, store) = store();
        let source = node("src/a.rs", "run", NodeKind::Function);
        let target = node("src/b.rs", "load", NodeKind::Function);
        let call = edge(&source, &target);

        let report = store
            .save_batch(
                &[source.clone(), target.clone()],
                std::slice::from_ref(&call),
            )
            .unwrap();
        assert_eq!(report.nodes_written, 2);
        assert_eq!(report.edges_written, 1);
        assert_eq!(report.files_indexed, 2);
        assert_eq!(store.node_count().unwrap(), 2);
        assert_eq!(store.edge_count().unwrap(), 1);

        assert_eq!(store.get_node(source.uri()).unwrap(), Some(source.clone()));
        assert_eq!(
            store
                .get_edge(source.uri(), target.uri(), EdgeKind::Calls)
                .unwrap(),
            Some(call.clone())
        );

        let (nodes, edges) = store.load_all().unwrap();
        assert_eq!(nodes.len(), 2);
        assert_eq!(edges, vec![call]);
        assert_eq!(store.verify().unwrap().nodes, 2);
    }

    #[test]
    fn test_file_index_tracks_nodes_and_removal() {
        let (_directory, store) = store();
        let first = node("src/a.rs", "first", NodeKind::Function);
        let second = node("src/a.rs", "second", NodeKind::Function);
        let other = node("src/b.rs", "other", NodeKind::Function);

        store
            .save_batch(&[first.clone(), second.clone(), other.clone()], &[])
            .unwrap();

        assert_eq!(store.node_uris_for_file("src/a.rs").unwrap().len(), 2);
        assert_eq!(store.nodes_for_file("src/a.rs").unwrap().len(), 2);
        assert!(store.nodes_for_file("src/missing.rs").unwrap().is_empty());

        store
            .save_batch(&[first.clone(), other.clone()], &[])
            .unwrap();
        assert_eq!(store.node_uris_for_file("src/a.rs").unwrap().len(), 2);
    }

    #[test]
    fn test_save_is_idempotent_and_updates_metadata() {
        let (_directory, store) = store();
        let source = node("src/a.rs", "run", NodeKind::Function);
        let mut updated = source.clone().with_signature("fn run() -> u32");

        let first = store
            .save_batch(std::slice::from_ref(&source), &[])
            .unwrap();
        let second = store
            .save_batch(std::slice::from_ref(&source), &[])
            .unwrap();
        assert_eq!(first.nodes_written, second.nodes_written);
        assert_eq!(store.node_count().unwrap(), 1);

        updated = updated.with_visibility(crate::model::Visibility::Public);
        store
            .save_batch(std::slice::from_ref(&updated), &[])
            .unwrap();
        let loaded = store.get_node(source.uri()).unwrap().unwrap();
        assert_eq!(loaded.signature(), Some("fn run() -> u32"));
        assert_eq!(loaded.visibility(), crate::model::Visibility::Public);
        assert_eq!(store.node_count().unwrap(), 1);
    }

    #[test]
    fn test_remove_file_removes_nodes_edges_and_index() {
        let (_directory, store) = store();
        let source = node("src/a.rs", "run", NodeKind::Function);
        let target = node("src/b.rs", "load", NodeKind::Function);
        let call = edge(&source, &target);
        store
            .save_batch(&[source.clone(), target.clone()], &[call])
            .unwrap();

        let mut batch = WriteBatch::new();
        batch.remove_file("src/a.rs");
        let report = store.write_batch(&batch).unwrap();

        assert_eq!(report.nodes_removed, 1);
        assert_eq!(report.edges_removed, 1);
        assert!(store.get_node(source.uri()).unwrap().is_none());
        assert!(store.get_node(target.uri()).unwrap().is_some());
        assert_eq!(store.node_count().unwrap(), 1);
        assert_eq!(store.edge_count().unwrap(), 0);
        assert!(store.file_index("src/a.rs").unwrap().is_none());
        assert_eq!(store.file_index("src/b.rs").unwrap().unwrap().len(), 1);
        assert_eq!(store.verify().unwrap().nodes, 1);
    }

    #[test]
    fn test_remove_node_updates_index() {
        let (_directory, store) = store();
        let first = node("src/a.rs", "first", NodeKind::Function);
        let second = node("src/a.rs", "second", NodeKind::Function);
        store
            .save_batch(&[first.clone(), second.clone()], &[])
            .unwrap();

        let mut batch = WriteBatch::new();
        batch.remove_node(first.uri());
        store.write_batch(&batch).unwrap();

        let uris = store.node_uris_for_file("src/a.rs").unwrap();
        assert_eq!(uris, vec![second.uri().clone()]);
        assert_eq!(store.verify().unwrap().nodes, 1);
    }

    #[test]
    fn test_dangling_edge_aborts_the_whole_batch() {
        let (_directory, store) = store();
        let source = node("src/a.rs", "run", NodeKind::Function);
        let missing = node("src/missing.rs", "missing", NodeKind::Function);
        let bad = edge(&source, &missing);

        let error = store
            .save_batch(std::slice::from_ref(&source), std::slice::from_ref(&bad))
            .unwrap_err();
        assert!(matches!(error, StorageError::DanglingEdge { .. }));
        assert_eq!(store.node_count().unwrap(), 0);
        assert_eq!(store.edge_count().unwrap(), 0);
        assert!(store.file_index("src/a.rs").unwrap().is_none());
    }

    #[test]
    fn test_save_graph_roundtrip_preserves_edge_metadata() {
        let (_directory, store) = store();
        let source = node("src/a.rs", "run", NodeKind::Function);
        let target = node("src/b.rs", "load", NodeKind::Function);
        let call = edge(&source, &target);

        let mut graph = MemoryGraph::new();
        graph.add_node(source.clone()).unwrap();
        graph.add_node(target.clone()).unwrap();
        graph.add_edge(call.clone()).unwrap();

        store.save_graph(&graph).unwrap();
        let loaded = store.load_graph().unwrap();
        assert_eq!(loaded.node_count(), 2);
        assert_eq!(loaded.edge_count(), 1);

        let source_index = loaded.get_node_index(source.uri()).unwrap();
        let stored = loaded
            .outgoing_edges(source_index)
            .find(|(node, _)| node.uri() == target.uri())
            .map(|(_, edge)| edge)
            .unwrap();
        assert_eq!(stored.kind(), EdgeKind::Calls);
        assert_eq!(stored.confidence().value(), 0.9);
        assert_eq!(
            stored.call_site().unwrap(),
            SourceSpan::new(1, 4, 1, 12, 4, 12).unwrap()
        );
    }

    #[test]
    fn test_newer_schema_version_is_rejected() {
        let (directory, store) = store();
        store.set_meta(META_SCHEMA_VERSION, "999").unwrap();
        drop(store);

        let error = GraphStore::open(directory.path().join("graph.redb")).unwrap_err();
        assert!(matches!(
            error,
            StorageError::SchemaTooNew { found: 999, .. }
        ));
    }

    #[test]
    fn test_metadata_helpers_and_compaction() {
        let (_directory, mut store) = store();
        assert_eq!(store.last_commit().unwrap(), None);
        store.set_last_commit("abc123").unwrap();
        store.set_repo_name("rusty").unwrap();
        assert_eq!(store.last_commit().unwrap().as_deref(), Some("abc123"));
        assert_eq!(store.repo_name().unwrap().as_deref(), Some("rusty"));
        assert!(store.compact().is_ok());
    }

    #[test]
    fn test_batch_sets_and_removes_metadata_atomically() {
        let (_directory, store) = store();
        let source = node("src/a.rs", "run", NodeKind::Function);

        let mut batch = WriteBatch::new();
        batch.put_node(source);
        batch.set_meta("file_hash:src/a.rs", "abc");
        store.write_batch(&batch).unwrap();
        assert_eq!(
            store.get_meta("file_hash:src/a.rs").unwrap().as_deref(),
            Some("abc")
        );

        let mut batch = WriteBatch::new();
        batch.remove_file("src/a.rs");
        batch.remove_meta("file_hash:src/a.rs");
        store.write_batch(&batch).unwrap();

        assert_eq!(store.get_meta("file_hash:src/a.rs").unwrap(), None);
        assert_eq!(store.node_count().unwrap(), 0);
        assert_eq!(store.verify().unwrap(), StoreReport::default());
    }

    #[test]
    fn test_batch_meta_remove_then_set_wins() {
        let (_directory, store) = store();
        store.set_meta("k", "old").unwrap();

        let mut batch = WriteBatch::new();
        batch.remove_meta("k");
        assert!(!batch.is_empty());
        batch.set_meta("k", "new");
        store.write_batch(&batch).unwrap();

        assert_eq!(store.get_meta("k").unwrap().as_deref(), Some("new"));
    }

    #[test]
    fn test_save_order_does_not_change_load_order() {
        let (_directory, store) = store();
        let first = node("src/a.rs", "first", NodeKind::Function);
        let second = node("src/b.rs", "second", NodeKind::Function);

        store
            .save_batch(&[second.clone(), first.clone()], &[])
            .unwrap();
        let (nodes, _) = store.load_all().unwrap();
        assert_eq!(nodes, vec![first, second]);
    }

    #[test]
    fn test_verify_rejects_corrupt_record() {
        let (_directory, store) = store();
        {
            let transaction = store.db.begin_write().unwrap();
            {
                let mut table = transaction.open_table(TABLE_NODES).unwrap();
                table.insert("corrupt", b"not a record".as_slice()).unwrap();
            }
            transaction.commit().unwrap();
        }

        assert!(matches!(store.verify(), Err(StorageError::Codec(_))));
    }

    #[test]
    fn test_verify_rejects_mismatched_primary_key() {
        let (_directory, store) = store();
        let node = node("src/a.rs", "run", NodeKind::Function);
        let bytes = schema::encode_node(&node).unwrap();

        {
            let transaction = store.db.begin_write().unwrap();
            {
                let mut table = transaction.open_table(TABLE_NODES).unwrap();
                table.insert("wrong-key", bytes.as_slice()).unwrap();
            }
            transaction.commit().unwrap();
        }

        assert!(matches!(store.verify(), Err(StorageError::Integrity(_))));
    }

    #[test]
    fn test_remove_file_and_reinsert_in_one_batch() {
        let (_directory, store) = store();
        let old = node("src/a.rs", "old", NodeKind::Function);
        let target = node("src/b.rs", "target", NodeKind::Function);
        let old_call = edge(&old, &target);
        store
            .save_batch(&[old.clone(), target.clone()], &[old_call])
            .unwrap();

        let replacement = node("src/a.rs", "new", NodeKind::Function);
        let new_call = edge(&replacement, &target);

        let mut batch = WriteBatch::new();
        batch.put_node(replacement.clone());
        batch.put_edge(new_call.clone());
        batch.remove_file("src/a.rs");
        let report = store.write_batch(&batch).unwrap();

        assert_eq!(report.nodes_removed, 1);
        assert_eq!(report.edges_removed, 1);
        assert_eq!(report.nodes_written, 1);
        assert_eq!(report.edges_written, 1);
        assert_eq!(report.files_indexed, 1);

        assert!(store.get_node(old.uri()).unwrap().is_none());
        assert_eq!(
            store.get_node(replacement.uri()).unwrap(),
            Some(replacement.clone())
        );
        assert!(
            store
                .get_edge(old.uri(), target.uri(), EdgeKind::Calls)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .get_edge(replacement.uri(), target.uri(), EdgeKind::Calls)
                .unwrap(),
            Some(new_call)
        );
        assert_eq!(
            store.node_uris_for_file("src/a.rs").unwrap(),
            vec![replacement.uri().clone()]
        );
        assert_eq!(store.verify().unwrap().nodes, 2);
    }

    #[test]
    fn test_write_batch_last_write_wins() {
        let (_directory, store) = store();
        let original = node("src/a.rs", "run", NodeKind::Function);
        let updated = original.clone().with_signature("fn run() -> u32");

        let mut batch = WriteBatch::new();
        batch.put_node(original);
        batch.put_node(updated);
        store.write_batch(&batch).unwrap();

        assert_eq!(store.node_count().unwrap(), 1);
        let path = "src/a.rs";
        assert_eq!(
            store.nodes_for_file(path).unwrap()[0].signature(),
            Some("fn run() -> u32")
        );
    }

    #[test]
    fn test_open_existing_rejects_missing_file() {
        let directory = tempdir().unwrap();
        let missing = directory.path().join("missing.redb");

        let error = GraphStore::open_existing(&missing).unwrap_err();
        assert!(matches!(error, StorageError::NotFound { path } if path == missing));
    }

    #[test]
    fn test_open_existing_opens_valid_store() {
        let (directory, store) = store();
        drop(store);

        let path = directory.path().join("graph.redb");
        let reopened = GraphStore::open_existing(&path).unwrap();
        assert_eq!(reopened.schema_version().unwrap(), STORAGE_SCHEMA_VERSION);
        assert_eq!(reopened.node_count().unwrap(), 0);
        assert_eq!(reopened.edge_count().unwrap(), 0);
    }

    #[test]
    fn test_open_existing_rejects_newer_schema() {
        let (directory, store) = store();
        store.set_meta(META_SCHEMA_VERSION, "999").unwrap();
        drop(store);

        let path = directory.path().join("graph.redb");
        let error = GraphStore::open_existing(&path).unwrap_err();
        assert!(matches!(
            error,
            StorageError::SchemaTooNew { found: 999, .. }
        ));
    }

    #[test]
    fn test_open_existing_rejects_older_schema() {
        let (directory, store) = store();
        store.set_meta(META_SCHEMA_VERSION, "0").unwrap();
        drop(store);

        let path = directory.path().join("graph.redb");
        let error = GraphStore::open_existing(&path).unwrap_err();
        assert!(matches!(
            error,
            StorageError::SchemaTooOld {
                found: 0,
                supported: STORAGE_SCHEMA_VERSION
            }
        ));
    }

    #[test]
    fn test_open_existing_rejects_unstamped_store_with_nodes() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("graph.redb");

        // Create a database with nodes but no schema version.
        let db = Database::create(&path).unwrap();
        {
            let transaction = db.begin_write().unwrap();
            let _ = transaction.open_table(TABLE_NODES).unwrap();
            let _ = transaction.open_table(TABLE_EDGES).unwrap();
            let _ = transaction.open_table(TABLE_FILE_INDEX).unwrap();
            let _ = transaction.open_table(TABLE_META).unwrap();
            // Insert a node without stamping schema version.
            let node = node("src/a.rs", "run", NodeKind::Function);
            let bytes = schema::encode_node(&node).unwrap();
            {
                let mut table = transaction.open_table(TABLE_NODES).unwrap();
                table.insert(node.uri().as_str(), bytes.as_slice()).unwrap();
            }
            transaction.commit().unwrap();
        }
        drop(db);

        let error = GraphStore::open_existing(&path).unwrap_err();
        assert!(
            matches!(
                error,
                StorageError::CorruptMetadata { ref key, .. } if key == META_SCHEMA_VERSION
            ),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn test_open_migrates_old_schema_and_writes_backup() {
        let (directory, store) = store();
        let node = node("src/a.rs", "run", NodeKind::Function);
        store.save_batch(std::slice::from_ref(&node), &[]).unwrap();
        store.set_meta(META_SCHEMA_VERSION, "0").unwrap();
        drop(store);

        let path = directory.path().join("graph.redb");
        let backup = migration_backup_path(&path, 0);
        assert!(!backup.exists());

        let migrated = GraphStore::open(&path).unwrap();
        assert_eq!(migrated.schema_version().unwrap(), STORAGE_SCHEMA_VERSION);
        assert_eq!(migrated.node_count().unwrap(), 1);
        assert_eq!(migrated.get_node(node.uri()).unwrap(), Some(node));
        assert!(backup.is_file());
        assert!(std::fs::metadata(&backup).unwrap().len() > 0);
    }

    #[test]
    fn test_open_rejects_corrupt_schema_version_text() {
        let (directory, store) = store();
        store.set_meta(META_SCHEMA_VERSION, "not-a-number").unwrap();
        drop(store);

        let error = GraphStore::open(directory.path().join("graph.redb")).unwrap_err();
        assert!(matches!(
            error,
            StorageError::CorruptMetadata { ref key, .. } if key == META_SCHEMA_VERSION
        ));
    }

    #[test]
    fn test_open_existing_old_schema_message_mentions_migration() {
        let (directory, store) = store();
        store.set_meta(META_SCHEMA_VERSION, "0").unwrap();
        drop(store);

        let error = GraphStore::open_existing(directory.path().join("graph.redb")).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("run a writer command to migrate")
        );
    }

    #[test]
    fn test_v1_to_v2_migration_backfills_node_edges_and_removes_incident_edges() {
        let (directory, store) = store();
        let src = node("src/a.rs", "alpha", NodeKind::Function);
        let dst = node("src/b.rs", "beta", NodeKind::Function);
        let edge = CodeEdge::new(src.uri().clone(), dst.uri().clone(), EdgeKind::Calls);

        let mut batch = WriteBatch::new();
        batch.put_node(src.clone());
        batch.put_node(dst.clone());
        batch.put_edge(edge);
        batch.set_meta(META_SCHEMA_VERSION, "1");
        store.write_batch(&batch).unwrap();

        // Simulate a pre-v2 store by clearing TABLE_NODE_EDGES directly.
        {
            let tx = store.db.begin_write().unwrap();
            {
                let mut table = tx.open_table(TABLE_NODE_EDGES).unwrap();
                let keys: Vec<(String, String)> = table
                    .iter()
                    .unwrap()
                    .map(|entry| {
                        let (k, _) = entry.unwrap();
                        (k.value().0.to_string(), k.value().1.to_string())
                    })
                    .collect();
                for (u, k) in keys {
                    table.remove((u.as_str(), k.as_str())).unwrap();
                }
            }
            tx.commit().unwrap();
        }
        drop(store);

        let migrated = GraphStore::open(directory.path().join("graph.redb")).unwrap();
        assert_eq!(migrated.schema_version().unwrap(), STORAGE_SCHEMA_VERSION);

        let mut remove_batch = WriteBatch::new();
        remove_batch.remove_file("src/a.rs");
        let report = migrated.write_batch(&remove_batch).unwrap();
        assert_eq!(report.nodes_removed, 1);
        assert_eq!(report.edges_removed, 1);
        assert_eq!(migrated.edge_count().unwrap(), 0);
    }

    #[test]
    fn test_v2_to_v3_migration_backfills_all_secondary_indices() {
        let (directory, store) = store();
        let alpha = node("src/a.rs", "alpha", NodeKind::Function);
        let beta = node("src/a.rs", "beta", NodeKind::Function);
        let gamma = node("src/b.rs", "gamma", NodeKind::Function);
        let calls = edge(&alpha, &gamma);
        let imports = CodeEdge::new(beta.uri().clone(), gamma.uri().clone(), EdgeKind::Imports);

        store
            .save_batch(
                &[alpha.clone(), beta.clone(), gamma.clone()],
                &[calls.clone(), imports.clone()],
            )
            .unwrap();

        // Simulate a v2 store with the v3 index tables empty.
        {
            let tx = store.db.begin_write().unwrap();
            let mut sources = tx.open_table(TABLE_EDGE_SOURCES).unwrap();
            let keys: Vec<(String, String)> = sources
                .iter()
                .unwrap()
                .map(|entry| {
                    let (k, _) = entry.unwrap();
                    (k.value().0.to_string(), k.value().1.to_string())
                })
                .collect();
            for (a, b) in keys {
                sources.remove((a.as_str(), b.as_str())).unwrap();
            }
            drop(sources);

            let mut targets = tx.open_table(TABLE_EDGE_TARGETS).unwrap();
            let keys: Vec<(String, String)> = targets
                .iter()
                .unwrap()
                .map(|entry| {
                    let (k, _) = entry.unwrap();
                    (k.value().0.to_string(), k.value().1.to_string())
                })
                .collect();
            for (a, b) in keys {
                targets.remove((a.as_str(), b.as_str())).unwrap();
            }
            drop(targets);

            let mut files = tx.open_table(TABLE_EDGE_FILES).unwrap();
            let keys: Vec<(String, String)> = files
                .iter()
                .unwrap()
                .map(|entry| {
                    let (k, _) = entry.unwrap();
                    (k.value().0.to_string(), k.value().1.to_string())
                })
                .collect();
            for (a, b) in keys {
                files.remove((a.as_str(), b.as_str())).unwrap();
            }
            drop(files);

            let mut order = tx.open_table(TABLE_EDGE_ORDER).unwrap();
            let keys: Vec<String> = order
                .iter()
                .unwrap()
                .map(|entry| entry.unwrap().0.value().to_string())
                .collect();
            for key in keys {
                order.remove(key.as_str()).unwrap();
            }
            drop(order);

            let mut names = tx.open_table(TABLE_NODE_NAMES).unwrap();
            let keys: Vec<(String, String)> = names
                .iter()
                .unwrap()
                .map(|entry| {
                    let (k, _) = entry.unwrap();
                    (k.value().0.to_string(), k.value().1.to_string())
                })
                .collect();
            for (a, b) in keys {
                names.remove((a.as_str(), b.as_str())).unwrap();
            }
            drop(names);

            tx.open_table(TABLE_META)
                .unwrap()
                .insert(META_SCHEMA_VERSION, "2".as_bytes())
                .unwrap();
            tx.commit().unwrap();
        }
        drop(store);

        let migrated = GraphStore::open(directory.path().join("graph.redb")).unwrap();
        assert_eq!(migrated.schema_version().unwrap(), STORAGE_SCHEMA_VERSION);
        assert_eq!(migrated.verify().unwrap().edges, 2);
        assert_eq!(
            migrated.edges_from_source(alpha.uri()).unwrap(),
            vec![calls.clone()]
        );
        assert_eq!(
            migrated.edges_from_source(beta.uri()).unwrap(),
            vec![imports.clone()]
        );
        assert_eq!(migrated.edges_into_target(gamma.uri()).unwrap().len(), 2);
        assert_eq!(migrated.edges_touching_file("src/a.rs").unwrap().len(), 2);
        assert_eq!(migrated.nodes_by_name("alpha").unwrap(), vec![alpha]);
        assert_eq!(migrated.nodes_by_name("gamma").unwrap(), vec![gamma]);
    }

    #[test]
    fn test_secondary_index_lookups_match_full_scan() {
        let (_directory, store) = store();
        let alpha = node("src/a.rs", "alpha", NodeKind::Function);
        let beta = node("src/a.rs", "beta", NodeKind::Function);
        let gamma = node("src/b.rs", "gamma", NodeKind::Function);
        let delta = node("src/c.rs", "delta", NodeKind::Function);
        let edges = vec![
            edge(&alpha, &gamma),
            CodeEdge::new(alpha.uri().clone(), gamma.uri().clone(), EdgeKind::Imports),
            CodeEdge::new(beta.uri().clone(), alpha.uri().clone(), EdgeKind::Calls),
            CodeEdge::new(gamma.uri().clone(), delta.uri().clone(), EdgeKind::Calls),
        ];
        store
            .save_batch(
                &[alpha.clone(), beta.clone(), gamma.clone(), delta.clone()],
                &edges,
            )
            .unwrap();

        let (all_nodes, all_edges) = store.load_all().unwrap();

        for node in &all_nodes {
            let mut expected: Vec<_> = all_nodes
                .iter()
                .filter(|candidate| candidate.name() == node.name())
                .cloned()
                .collect();
            expected.sort_by(|a, b| a.uri().cmp(b.uri()));
            assert_eq!(store.nodes_by_name(node.name()).unwrap(), expected);
        }

        for node in &all_nodes {
            let uri = node.uri();
            let mut expected_from: Vec<_> = all_edges
                .iter()
                .filter(|edge| edge.source_uri() == uri)
                .cloned()
                .collect();
            expected_from.sort_by_key(|edge| {
                schema::edge_key(edge.source_uri(), edge.target_uri(), edge.kind())
            });
            assert_eq!(store.edges_from_source(uri).unwrap(), expected_from);

            let mut expected_into: Vec<_> = all_edges
                .iter()
                .filter(|edge| edge.target_uri() == uri)
                .cloned()
                .collect();
            expected_into.sort_by_key(|edge| {
                schema::edge_key(edge.source_uri(), edge.target_uri(), edge.kind())
            });
            assert_eq!(store.edges_into_target(uri).unwrap(), expected_into);
        }

        for file in ["src/a.rs", "src/b.rs", "src/c.rs", "src/missing.rs"] {
            let mut expected: Vec<_> = all_edges
                .iter()
                .filter(|edge| {
                    edge.source_uri()
                        .parse()
                        .map(|parsed| parsed.file_path == file)
                        .unwrap_or(false)
                        || edge
                            .target_uri()
                            .parse()
                            .map(|parsed| parsed.file_path == file)
                            .unwrap_or(false)
                })
                .cloned()
                .collect();
            expected.sort_by_key(|edge| {
                schema::edge_key(edge.source_uri(), edge.target_uri(), edge.kind())
            });
            expected.dedup();
            assert_eq!(store.edges_touching_file(file).unwrap(), expected);
        }

        let mut streamed_edges = Vec::new();
        store
            .for_each_edge_ordered(|edge| {
                streamed_edges.push(edge);
                Ok(true)
            })
            .unwrap();
        let mut expected_order = all_edges.clone();
        expected_order.sort_by(|a, b| {
            schema::edge_order_key(a.source_uri(), a.kind(), a.target_uri()).cmp(
                &schema::edge_order_key(b.source_uri(), b.kind(), b.target_uri()),
            )
        });
        assert_eq!(streamed_edges, expected_order);

        let mut streamed_uris = Vec::new();
        store
            .for_each_node(|node| {
                streamed_uris.push(node.uri().to_string());
                Ok(true)
            })
            .unwrap();
        assert_eq!(streamed_uris, store.all_node_uris().unwrap());
    }

    #[test]
    fn test_node_replacement_and_removal_clean_name_index() {
        let (_directory, store) = store();
        let original = node("src/a.rs", "alpha", NodeKind::Function);
        store
            .save_batch(std::slice::from_ref(&original), &[])
            .unwrap();
        assert_eq!(
            store.nodes_by_name("alpha").unwrap(),
            vec![original.clone()]
        );

        let updated = original.clone().with_signature("fn alpha(x: u32)");
        store
            .save_batch(std::slice::from_ref(&updated), &[])
            .unwrap();
        assert_eq!(store.nodes_by_name("alpha").unwrap(), vec![updated]);

        let beta = node("src/a.rs", "beta", NodeKind::Function);
        store.save_batch(std::slice::from_ref(&beta), &[]).unwrap();
        assert_eq!(store.nodes_by_name("beta").unwrap(), vec![beta.clone()]);
        assert_eq!(store.verify().unwrap().nodes, 2);

        let mut batch = WriteBatch::new();
        batch.remove_file("src/a.rs");
        store.write_batch(&batch).unwrap();
        assert!(store.nodes_by_name("alpha").unwrap().is_empty());
        assert!(store.nodes_by_name("beta").unwrap().is_empty());
        assert_eq!(store.verify().unwrap(), StoreReport::default());
    }
}
