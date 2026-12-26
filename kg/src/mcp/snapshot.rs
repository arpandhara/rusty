//! Manifest validation, store resolution, and the mtime/size snapshot cache.
//!
//! The MCP server never holds `graph.redb` open between calls. Tool calls use
//! [`Snapshot::with_query`], which stats the file, opens the store read-only
//! under the shared lock, and runs store-backed queries without materializing
//! the full graph. The snapshot state token reflects `(mtime, len)`. [`Snapshot::snapshot`] remains available for
//! callers that explicitly want a cached full in-memory graph.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use thiserror::Error;

use crate::engine::EngineError;
use crate::engine::lock::StoreLock;
use crate::graph::MemoryGraph;
use crate::persistence::SCHEMA_VERSION;
use crate::query::{QueryConfig, QueryEngine};
use crate::storage::{GraphStore, StorageError};

pub const MANIFEST_FILE_NAME: &str = "manifest.json";
pub const MANIFEST_MAGIC: &str = "KG_STORE";
pub const GRAPH_FILE_NAME: &str = "graph.redb";

/// Number of open attempts made when a writer holds the database.
const BUSY_RETRIES: usize = 5;
const BUSY_RETRY_DELAY: Duration = Duration::from_millis(50);

/// A cached graph plus the file identity that produced it.
pub struct CachedGraph {
    pub graph: MemoryGraph,
    pub repo_name: String,
    pub state: String,
    pub stale: bool,
    modified: SystemTime,
    len: u64,
}

impl std::fmt::Debug for CachedGraph {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedGraph")
            .field("nodes", &self.graph.node_count())
            .field("repo_name", &self.repo_name)
            .field("modified", &self.modified)
            .field("len", &self.len)
            .finish()
    }
}

/// Host-specific committed snapshot validation, evaluated under the reader
/// lock on every call. HEAD and the stale sentinel can change independently
/// of the database modification time.
pub type Freshness = fn(&Path, &Path, &GraphStore) -> anyhow::Result<bool>;

/// Startup and per-call failures.
#[derive(Debug, Error)]
pub enum SnapshotError {
    /// The repository, manifest, or graph is missing or invalid.
    #[error("{0}")]
    Startup(String),

    /// The store exists but could not be read for a tool call.
    #[error("{0}")]
    Load(String),

    /// A writer currently holds the database lock.
    #[error("knowledge graph store is busy; retry the tool call")]
    Busy,
}

#[derive(Debug, Deserialize)]
struct ManifestFile {
    magic: String,
    schema_version: u16,
}

/// Read-only view over one repository's store.
#[derive(Debug)]
pub struct Snapshot {
    repo_root: PathBuf,
    store_dir: PathBuf,
    graph_path: PathBuf,
    cached: Option<CachedGraph>,
    pub(super) freshness: Option<Freshness>,
}

impl Snapshot {
    /// Validate the repository, manifest, and graph file without opening the
    /// database.
    pub fn new(
        repo_path: impl AsRef<Path>,
        store_dir: impl AsRef<Path>,
    ) -> Result<Self, SnapshotError> {
        let repo_root = fs::canonicalize(repo_path.as_ref()).map_err(|error| {
            SnapshotError::Startup(format!(
                "repository path does not exist: {}: {error}",
                repo_path.as_ref().display()
            ))
        })?;
        if !repo_root.is_dir() {
            return Err(SnapshotError::Startup(format!(
                "repository path is not a directory: {}",
                repo_root.display()
            )));
        }

        let store_dir = if store_dir.as_ref().is_absolute() {
            store_dir.as_ref().to_path_buf()
        } else {
            repo_root.join(store_dir.as_ref())
        };

        let manifest_path = store_dir.join(MANIFEST_FILE_NAME);
        let manifest_text = fs::read_to_string(&manifest_path).map_err(|error| {
            SnapshotError::Startup(format!(
                "knowledge graph manifest is missing at {}: {error}",
                manifest_path.display()
            ))
        })?;
        let manifest: ManifestFile = serde_json::from_str(&manifest_text).map_err(|error| {
            SnapshotError::Startup(format!(
                "invalid manifest at {}: {error}",
                manifest_path.display()
            ))
        })?;
        if manifest.magic != MANIFEST_MAGIC {
            return Err(SnapshotError::Startup(format!(
                "invalid knowledge graph magic at {}: expected '{MANIFEST_MAGIC}', found '{}'",
                manifest_path.display(),
                manifest.magic
            )));
        }
        if manifest.schema_version < SCHEMA_VERSION {
            return Err(SnapshotError::Startup(format!(
                "knowledge graph manifest at {} uses older schema version {} (expected {SCHEMA_VERSION}); run 'rusty graph index' to rebuild",
                manifest_path.display(),
                manifest.schema_version
            )));
        }
        if manifest.schema_version > SCHEMA_VERSION {
            return Err(SnapshotError::Startup(format!(
                "knowledge graph manifest at {} uses newer schema version {} (supported {SCHEMA_VERSION}); upgrade rusty/kg",
                manifest_path.display(),
                manifest.schema_version
            )));
        }

        let graph_path = store_dir.join(GRAPH_FILE_NAME);
        if !graph_path.is_file() {
            return Err(SnapshotError::Startup(format!(
                "knowledge graph store is missing at {}; run 'kg index' first",
                graph_path.display()
            )));
        }

        Ok(Self {
            repo_root,
            store_dir,
            graph_path,
            cached: None,
            freshness: None,
        })
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    pub fn store_dir(&self) -> &Path {
        &self.store_dir
    }

    pub fn graph_path(&self) -> &Path {
        &self.graph_path
    }

    /// Drop the cached graph so the store handle is definitely closed.
    pub fn clear_cache(&mut self) {
        self.cached = None;
    }

    /// Run a read-only query against a store-backed [`QueryEngine`] without
    /// materializing the full in-memory graph.
    ///
    /// The closure receives the engine, repository name, snapshot state token,
    /// and stale flag. The store is opened read-only under the shared lock and
    /// closed immediately after the closure returns.
    pub fn with_query<T>(
        &mut self,
        run: impl FnOnce(&QueryEngine<'_>, &str, &str, bool) -> T,
    ) -> Result<T, SnapshotError> {
        self.query_with_retry(std::thread::sleep, run)
    }

    fn query_with_retry<T>(
        &self,
        wait: impl FnMut(Duration),
        run: impl FnOnce(&QueryEngine<'_>, &str, &str, bool) -> T,
    ) -> Result<T, SnapshotError> {
        self.with_store(wait, |store, repo_name, state, stale, _, _| {
            let config = QueryConfig {
                repo_name: Some(repo_name.clone()),
                ..QueryConfig::default()
            };
            let query = QueryEngine::from_store(store, repo_name.clone(), config);
            Ok(run(&query, &repo_name, &state, stale))
        })
    }

    /// Reuse the full graph, but always recheck external freshness signals.
    pub fn snapshot(&mut self) -> Result<&CachedGraph, SnapshotError> {
        let (loaded, stale) = self.with_store(
            std::thread::sleep,
            |store, repo_name, state, stale, modified, len| {
                if self
                    .cached
                    .as_ref()
                    .is_some_and(|cache| cache.state == state)
                {
                    return Ok((None, stale));
                }
                let graph = store
                    .load_graph()
                    .map_err(|e| SnapshotError::Load(e.to_string()))?;
                Ok((
                    Some(CachedGraph {
                        graph,
                        repo_name,
                        state,
                        stale,
                        modified,
                        len,
                    }),
                    stale,
                ))
            },
        )?;
        if let Some(loaded) = loaded {
            self.cached = Some(loaded);
        }
        let cached = self
            .cached
            .as_mut()
            .ok_or_else(|| SnapshotError::Load("empty graph cache".into()))?;
        cached.stale = stale;
        Ok(cached)
    }

    fn with_store<T>(
        &self,
        mut wait: impl FnMut(Duration),
        run: impl FnOnce(&GraphStore, String, String, bool, SystemTime, u64) -> Result<T, SnapshotError>,
    ) -> Result<T, SnapshotError> {
        let mut attempt = 0;
        let start = std::time::Instant::now();
        loop {
            let lock = StoreLock::try_acquire_shared(&self.store_dir);
            let _lock = match lock {
                Ok(lock) => lock,
                Err(EngineError::StoreBusy { .. }) if attempt < BUSY_RETRIES => {
                    attempt += 1;
                    wait(BUSY_RETRY_DELAY);
                    continue;
                }
                Err(EngineError::StoreBusy { .. }) => {
                    tracing::debug!(elapsed=?start.elapsed(), attempt, "MCP shared lock retries exhausted");
                    return Err(SnapshotError::Busy);
                }
                Err(error) => return Err(SnapshotError::Load(error.to_string())),
            };
            let store = match GraphStore::open_existing(&self.graph_path) {
                Ok(store) => store,
                Err(error) if is_busy(&error) && attempt < BUSY_RETRIES => {
                    drop(_lock);
                    attempt += 1;
                    wait(BUSY_RETRY_DELAY);
                    continue;
                }
                Err(error) if is_busy(&error) => {
                    tracing::debug!(elapsed=?start.elapsed(), attempt, "MCP database open retries exhausted");
                    return Err(SnapshotError::Busy);
                }
                Err(error) => {
                    return Err(SnapshotError::Load(format!(
                        "failed to open store at {}: {error}",
                        self.graph_path.display()
                    )));
                }
            };
            let metadata =
                fs::metadata(&self.graph_path).map_err(|e| SnapshotError::Load(e.to_string()))?;
            let modified = metadata
                .modified()
                .map_err(|e| SnapshotError::Load(e.to_string()))?;
            let len = metadata.len();
            let state = format!(
                "{:x}-{len}",
                modified
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            );
            let repo_name = store
                .repo_name()
                .map_err(|e| SnapshotError::Load(e.to_string()))?
                .unwrap_or_else(|| {
                    self.repo_root
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("unknown")
                        .to_string()
                });
            let stale = if let Some(fresh) = self.freshness {
                !fresh(&self.repo_root, &self.store_dir, &store)
                    .map_err(|e| SnapshotError::Load(e.to_string()))?
            } else {
                store
                    .is_stale()
                    .map_err(|e| SnapshotError::Load(e.to_string()))?
                    || self
                        .store_dir
                        .join("STALE")
                        .try_exists()
                        .map_err(|e| SnapshotError::Load(e.to_string()))?
            };
            return run(
                &store,
                repo_name,
                format!("{state}-{}", u8::from(stale)),
                stale,
                modified,
                len,
            );
        }
    }
}

fn is_busy(error: &StorageError) -> bool {
    matches!(
        error,
        StorageError::Open(inner)
            if matches!(inner.as_ref(), redb::DatabaseError::DatabaseAlreadyOpen)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CodeEntityNode;
    use crate::model::{NodeKind, SourceSpan, SymbolUri};
    use crate::storage::WriteBatch;
    use tempfile::tempdir;

    fn write_store(repo: &Path) -> PathBuf {
        let store_dir = repo.join(".kg");
        fs::create_dir_all(&store_dir).unwrap();
        fs::write(
            store_dir.join(MANIFEST_FILE_NAME),
            format!(
                r#"{{"magic":"KG_STORE","schema_version":{SCHEMA_VERSION},"generator":"test"}}"#
            ),
        )
        .unwrap();

        let path = store_dir.join(GRAPH_FILE_NAME);
        let store = GraphStore::open(&path).unwrap();
        let uri = SymbolUri::new("repo", "src/lib.rs", None, "load", "fn").unwrap();
        let node = CodeEntityNode::try_new(
            uri,
            "load",
            NodeKind::Function,
            "src/lib.rs",
            "rust",
            SourceSpan::new(1, 0, 1, 10, 0, 10).unwrap(),
        )
        .unwrap();
        let mut batch = WriteBatch::new();
        batch.put_node(node);
        store.write_batch(&batch).unwrap();
        store.set_repo_name("demo").unwrap();
        drop(store);
        path
    }

    #[test]
    fn rejects_missing_repository() {
        let directory = tempdir().unwrap();
        let error = Snapshot::new(directory.path().join("missing"), ".kg").unwrap_err();
        assert!(matches!(error, SnapshotError::Startup(_)));
    }

    #[test]
    fn rejects_missing_manifest_without_creating_store() {
        let directory = tempdir().unwrap();
        let error = Snapshot::new(directory.path(), ".kg").unwrap_err();
        assert!(matches!(error, SnapshotError::Startup(_)));
        assert!(!directory.path().join(".kg").exists());
    }

    #[test]
    fn rejects_missing_graph_file() {
        let directory = tempdir().unwrap();
        let store_dir = directory.path().join(".kg");
        fs::create_dir_all(&store_dir).unwrap();
        fs::write(
            store_dir.join(MANIFEST_FILE_NAME),
            format!(r#"{{"magic":"KG_STORE","schema_version":{SCHEMA_VERSION}}}"#),
        )
        .unwrap();

        let error = Snapshot::new(directory.path(), ".kg").unwrap_err();
        assert!(matches!(error, SnapshotError::Startup(_)));
    }

    #[test]
    fn loads_graph_and_repo_name() {
        let directory = tempdir().unwrap();
        write_store(directory.path());

        let mut snapshot = Snapshot::new(directory.path(), ".kg").unwrap();
        let cached = snapshot.snapshot().unwrap();
        assert_eq!(cached.graph.node_count(), 1);
        assert_eq!(cached.repo_name, "demo");
    }

    #[test]
    fn reuses_cache_until_file_identity_changes() {
        let directory = tempdir().unwrap();
        let path = write_store(directory.path());

        let mut snapshot = Snapshot::new(directory.path(), ".kg").unwrap();
        let first = snapshot.snapshot().unwrap().graph.node_count();
        assert_eq!(first, 1);

        // Rewriting with a different length must invalidate the cache.
        let store = GraphStore::open(&path).unwrap();
        let uri = SymbolUri::new("repo", "src/lib.rs", None, "extra", "fn").unwrap();
        let node = CodeEntityNode::try_new(
            uri,
            "extra",
            NodeKind::Function,
            "src/lib.rs",
            "rust",
            SourceSpan::new(2, 0, 2, 10, 0, 10).unwrap(),
        )
        .unwrap();
        let mut batch = WriteBatch::new();
        batch.put_node(node);
        store.write_batch(&batch).unwrap();
        drop(store);

        let second = snapshot.snapshot().unwrap().graph.node_count();
        assert_eq!(second, 2);
    }

    #[test]
    fn snapshot_respects_exclusive_lock_and_allows_shared_readers() {
        let directory = tempdir().unwrap();
        let _path = write_store(directory.path());
        let store_dir = directory.path().join(".kg");

        let exclusive = StoreLock::acquire(&store_dir).unwrap();
        let mut snapshot = Snapshot::new(directory.path(), ".kg").unwrap();
        let err = snapshot.snapshot().unwrap_err();
        assert!(matches!(err, SnapshotError::Busy));
        drop(exclusive);

        let shared = StoreLock::acquire_shared(&store_dir).unwrap();
        let cached = snapshot.snapshot().unwrap();
        assert_eq!(cached.repo_name, "demo");
        drop(shared);
    }

    #[test]
    fn mcp_query_retries_through_transient_writer_lock() {
        let dir = tempdir().unwrap();
        crate::init_kg_repository(dir.path()).unwrap();
        let mut writer = crate::Engine::open(dir.path()).unwrap();
        writer
            .update_file_content("lib.rs", "pub fn save() {}\n")
            .unwrap();
        let mut held = Some(writer);
        let snapshot = Snapshot::new(dir.path(), ".kg").unwrap();
        // Release on the first observed contention, not after a wall-clock
        // sleep that competes with the scheduler and redb close.
        let found = snapshot
            .query_with_retry(
                |delay| {
                    assert_eq!(delay, BUSY_RETRY_DELAY);
                    drop(held.take().expect("unexpected second retry"));
                },
                |query, _, _, _| query.resolve_symbol("save"),
            )
            .unwrap()
            .unwrap();
        assert!(held.is_none());
        assert_eq!(found.name, "save");
    }

    #[test]
    fn persistent_writer_exhausts_retry_budget() {
        let dir = tempdir().unwrap();
        write_store(dir.path());
        let snapshot = Snapshot::new(dir.path(), ".kg").unwrap();
        let _writer = StoreLock::acquire(snapshot.store_dir()).unwrap();
        let mut delays = vec![];
        let result = snapshot.query_with_retry(|delay| delays.push(delay), |_, _, _, _| ());
        assert!(matches!(result, Err(SnapshotError::Busy)));
        assert_eq!(delays, vec![BUSY_RETRY_DELAY; BUSY_RETRIES]);
    }

    #[test]
    fn with_query_runs_store_backed_queries_without_full_graph_snapshot() {
        let directory = tempdir().unwrap();
        write_store(directory.path());
        let mut snapshot = Snapshot::new(directory.path(), ".kg").unwrap();
        let first = snapshot
            .with_query(|engine, repo_name, state, stale| {
                assert!(engine.is_store_backed());
                assert_eq!(repo_name, "demo");
                assert!(!state.is_empty());
                assert!(!stale);
                engine
                    .overview(crate::query::OverviewOptions::default())
                    .unwrap()
            })
            .unwrap();
        assert_eq!(first.repo_name, "demo");
        assert_eq!(first.nodes, 1);
        assert!(snapshot.cached.is_none());

        let first_state = snapshot
            .with_query(|_, _, state, _| state.to_owned())
            .unwrap();
        assert!(!snapshot.snapshot().unwrap().stale);
        fs::write(directory.path().join(".kg/STALE"), "stale").unwrap();
        assert!(snapshot.snapshot().unwrap().stale);
        let second_state = snapshot
            .with_query(|_, _, state, stale| {
                assert!(stale);
                state.to_string()
            })
            .unwrap();
        assert_ne!(second_state, first_state);
    }
}
