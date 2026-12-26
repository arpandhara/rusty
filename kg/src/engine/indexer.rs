//! Whole-repository indexing.
//!
//! Builds a private generation from files on disk in deterministic batches. Used to bootstrap the graph before incremental hooks take
//! over, and as the recovery path when the store is missing or stale.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use rayon::prelude::*;

use crate::graph::MemoryGraph;
use crate::model::{CodeEdge, CodeEntityNode};
use crate::parser::{ImportRecord, LanguageRegistry, PendingCallSite};
use crate::resolver::{Linker, ScopeIndex};
use crate::storage::{GraphStore, WriteBatch, WriteReport};

use super::enrich::{EnrichmentReport, ModuleIndex, link_imports, link_return_types};
use super::error::EngineError;
use super::invalidator::file_hash_key;
use super::{all_graph_edges, hash_source, read_source, set_repo_meta};

/// Directories that never contain source to index.
pub const SKIPPED_DIRECTORIES: &[&str] = &[
    ".git",
    ".kg",
    ".rusty",
    ".hg",
    ".svn",
    "target",
    "node_modules",
    "dist",
    "build",
    "vendor",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".idea",
    ".vscode",
];

/// Options controlling full-repository file discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryOptions {
    /// Honor `.gitignore`, `.git/info/exclude`, `.ignore`, and `.kgignore`.
    pub use_ignore: bool,
    /// Additional repository-relative directories to prune (for example a
    /// custom engine store directory).
    pub extra_skipped_paths: Vec<String>,
    /// Custom ignore filenames in addition to the standard VCS files. Defaults
    /// to `.kgignore`; a host application can add its own name, such as
    /// `.rustyignore`.
    pub ignore_filenames: Vec<String>,
}

impl Default for DiscoveryOptions {
    fn default() -> Self {
        Self {
            use_ignore: true,
            extra_skipped_paths: Vec::new(),
            ignore_filenames: vec![".kgignore".to_string()],
        }
    }
}

/// Summary of one full index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IndexReport {
    /// Files parsed and written.
    pub files_indexed: usize,
    /// Previously indexed files that no longer exist on disk.
    pub files_removed: usize,
    /// Nodes written by the replacement batch.
    pub nodes_written: usize,
    /// Edges written by the replacement batch.
    pub edges_written: usize,
    /// Call sites linked across the repository.
    pub resolved_calls: usize,
    /// Call sites that stayed unresolved.
    pub unresolved_calls: usize,
    /// Import relationships linked to target files.
    pub imports_linked: usize,
    /// Distinct import source paths that could not be resolved.
    pub unresolved_imports: usize,
    /// Return-type relationships linked to local type definitions.
    pub returns_linked: usize,
    /// Underlying atomic write counts.
    pub write: crate::storage::WriteReport,
}

/// List supported source files under `repo_root`, sorted for determinism.
///
/// Symlinks are not followed. Hidden engine/VCS metadata and common build
/// output directories are pruned. `.gitignore`, `.git/info/exclude`, `.ignore`,
/// and `.kgignore` are honored.
pub fn discover_source_files(
    repo_root: &Path,
    registry: &LanguageRegistry,
) -> Result<Vec<String>, EngineError> {
    discover_source_files_with_options(repo_root, registry, &DiscoveryOptions::default())
}

/// List supported source files with explicit discovery options.
pub fn discover_source_files_with_options(
    repo_root: &Path,
    registry: &LanguageRegistry,
    options: &DiscoveryOptions,
) -> Result<Vec<String>, EngineError> {
    if crate::repository::is_bare_repository(repo_root) {
        return Err(EngineError::BareRepository {
            path: repo_root.display().to_string(),
        });
    }

    let mut files = Vec::new();
    let root = repo_root.to_path_buf();
    let extra_skipped: Vec<PathBuf> = options
        .extra_skipped_paths
        .iter()
        .map(|path| root.join(path))
        .collect();

    let mut builder = WalkBuilder::new(repo_root);
    builder
        .follow_links(false)
        .hidden(false)
        .parents(false)
        .require_git(false)
        .git_ignore(options.use_ignore)
        .git_global(false)
        .git_exclude(options.use_ignore)
        .ignore(options.use_ignore);
    if options.use_ignore {
        for filename in &options.ignore_filenames {
            builder.add_custom_ignore_filename(filename.as_str());
        }
    }

    let extra_skipped_for_filter = extra_skipped.clone();
    let root_for_filter = repo_root.to_path_buf();
    builder
        .filter_entry(move |entry| !is_skipped(entry, &root_for_filter, &extra_skipped_for_filter));

    for entry in builder.build() {
        let entry = entry.map_err(|source| EngineError::InspectFile {
            path: repo_root.display().to_string(),
            source: std::io::Error::other(source.to_string()),
        })?;
        if !entry
            .file_type()
            .is_some_and(|file_type| file_type.is_file())
        {
            continue;
        }

        let relative =
            entry
                .path()
                .strip_prefix(repo_root)
                .map_err(|_| EngineError::InvalidPath {
                    path: entry.path().display().to_string(),
                    reason: "file is outside the repository root".to_string(),
                })?;
        let Some(relative) = relative.to_str() else {
            return Err(EngineError::InvalidPath {
                path: entry.path().display().to_string(),
                reason: "path is not valid UTF-8".to_string(),
            });
        };
        let relative = super::normalize_path_key(relative);

        if registry.adapter_for_path(&relative).is_none() {
            continue;
        }
        files.push(relative);
    }

    files.sort();
    files.dedup();
    Ok(files)
}

fn has_nested_repository_marker(directory: &Path) -> bool {
    [".git", ".rusty"]
        .into_iter()
        .any(|marker| std::fs::symlink_metadata(directory.join(marker)).is_ok())
}

fn path_is_inside_nested_repository(repo_root: &Path, relative: &str) -> bool {
    let mut current = repo_root.to_path_buf();
    for component in Path::new(relative).components() {
        let std::path::Component::Normal(part) = component else {
            continue;
        };
        current.push(part);
        if has_nested_repository_marker(&current) {
            return true;
        }
    }
    false
}

fn is_skipped(entry: &ignore::DirEntry, repo_root: &Path, extra_skipped: &[PathBuf]) -> bool {
    if entry.depth() == 0 {
        return false;
    }
    let Some(file_type) = entry.file_type() else {
        return false;
    };
    if !file_type.is_dir() {
        return false;
    }

    let path = entry.path();
    if has_nested_repository_marker(path) {
        return true;
    }
    if extra_skipped
        .iter()
        .any(|skipped| path == skipped || path.starts_with(skipped))
    {
        return true;
    }

    let relative = path.strip_prefix(repo_root).unwrap_or(path);
    relative
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| SKIPPED_DIRECTORIES.contains(&name))
}

/// Shared ignore-rule evaluator for both full discovery and incremental hooks.
pub(crate) struct IgnoreMatcher {
    repo_root: PathBuf,
    use_ignore: bool,
    ignore_filenames: Vec<String>,
    extra_skipped: Vec<String>,
}

impl IgnoreMatcher {
    pub(crate) fn new(
        repo_root: PathBuf,
        use_ignore: bool,
        ignore_filenames: Vec<String>,
        extra_skipped: Vec<String>,
    ) -> Self {
        Self {
            repo_root,
            use_ignore,
            ignore_filenames,
            extra_skipped,
        }
    }

    pub(crate) fn is_ignored(&self, relative: &str) -> bool {
        let normalized = super::normalize_path_key(relative);
        if self.extra_skipped.iter().any(|skipped| {
            let skipped = super::normalize_path_key(skipped);
            normalized == skipped || normalized.starts_with(&format!("{skipped}/"))
        }) {
            return true;
        }

        if path_is_inside_nested_repository(&self.repo_root, &normalized) {
            return true;
        }

        let rel_path = Path::new(&normalized);
        if rel_path.components().any(|component| {
            component
                .as_os_str()
                .to_str()
                .is_some_and(|name| SKIPPED_DIRECTORIES.contains(&name))
        }) {
            return true;
        }

        if !self.use_ignore {
            return false;
        }

        let mut builder = ignore::gitignore::GitignoreBuilder::new(&self.repo_root);
        let mut dirs = vec![self.repo_root.clone()];
        if let Some(parent) = rel_path.parent() {
            let mut cur = self.repo_root.clone();
            for comp in parent.components() {
                cur.push(comp);
                dirs.push(cur.clone());
            }
        }

        for dir in &dirs {
            for name in [".gitignore", ".ignore"]
                .into_iter()
                .chain(self.ignore_filenames.iter().map(String::as_str))
            {
                let ignore_file = dir.join(name);
                if ignore_file.is_file() {
                    let _ = builder.add(&ignore_file);
                }
            }
        }

        for exclude in [
            self.repo_root.join(".git").join("info").join("exclude"),
            self.repo_root.join(".rusty").join("info").join("exclude"),
        ] {
            if exclude.is_file() {
                let _ = builder.add(&exclude);
            }
        }

        let Ok(matcher) = builder.build() else {
            return false;
        };
        matcher
            .matched_path_or_any_parents(self.repo_root.join(rel_path), false)
            .is_ignore()
    }
}

/// Replace the stored graph with a fresh index of `repo_root`.
pub(crate) fn rebuild(
    graph: &mut MemoryGraph,
    store: &GraphStore,
    registry: &LanguageRegistry,
    linker: &Linker,
    repo_root: &Path,
    repo_name: &str,
    options: &DiscoveryOptions,
    chunk_size: usize,
) -> Result<IndexReport, EngineError> {
    rebuild_with_chunk_size(
        graph, store, registry, linker, repo_root, repo_name, options, chunk_size,
    )
}

#[allow(clippy::too_many_arguments)]
fn rebuild_with_chunk_size(
    graph: &mut MemoryGraph,
    store: &GraphStore,
    registry: &LanguageRegistry,
    linker: &Linker,
    repo_root: &Path,
    repo_name: &str,
    options: &DiscoveryOptions,
    chunk_size: usize,
) -> Result<IndexReport, EngineError> {
    let (report, expected) = rebuild_with_committer(
        graph,
        registry,
        linker,
        repo_root,
        repo_name,
        options,
        chunk_size,
        |batch| Ok(store.write_batch(batch)?),
    )?;
    if store.replayable_manifest()? != expected || store.repo_name()?.as_deref() != Some(repo_name)
    {
        return Err(crate::StorageError::Integrity("incomplete file manifest".into()).into());
    }
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn rebuild_with_committer(
    graph: &mut MemoryGraph,
    registry: &LanguageRegistry,
    linker: &Linker,
    repo_root: &Path,
    repo_name: &str,
    options: &DiscoveryOptions,
    chunk_size: usize,
    mut commit: impl FnMut(&WriteBatch) -> Result<WriteReport, EngineError>,
) -> Result<(IndexReport, BTreeMap<String, String>), EngineError> {
    let chunk_size = chunk_size.max(1);
    let files = discover_source_files_with_options(repo_root, registry, options)?;

    // Parse and add extractions in deterministic sorted chunks. Only the
    // pending call sites and imports needed for global resolution are retained
    // after each chunk, so peak temporary memory is bounded by the chunk size.
    let mut fresh = MemoryGraph::new();
    let mut hashes = BTreeMap::new();
    let mut facts = BTreeMap::new();
    let mut pending_calls: Vec<PendingCallSite> = Vec::new();
    let mut imports_by_file: HashMap<String, Vec<ImportRecord>> = HashMap::new();

    for chunk_files in files.chunks(chunk_size) {
        let parsed: Vec<Result<(String, String, crate::parser::RawExtractedFile), EngineError>> =
            chunk_files
                .par_iter()
                .map(|file_path| {
                    let full = repo_root.join(file_path);
                    let source = read_source(&full, file_path)?;
                    let adapter = registry.adapter_for_path(file_path).ok_or_else(|| {
                        EngineError::UnsupportedFile {
                            path: file_path.clone(),
                        }
                    })?;
                    let extraction = adapter.parse_file(repo_name, file_path, &source)?;
                    Ok((file_path.clone(), hash_source(&source), extraction))
                })
                .collect();

        for parsed_file in parsed {
            let (file_path, hash, extraction) = parsed_file?;
            for node in &extraction.nodes {
                fresh.add_node(node.clone())?;
            }
            for edge in &extraction.local_edges {
                fresh.add_edge(edge.clone())?;
            }
            facts.insert(
                file_path.clone(),
                super::invalidator::encode_facts(&extraction)?,
            );
            pending_calls.extend(extraction.pending_calls);
            if !extraction.imports.is_empty() {
                imports_by_file.insert(file_path.clone(), extraction.imports);
            }
            hashes.insert(file_path, hash);
        }
    }

    let scope_index = ScopeIndex::build(&fresh);
    let resolution =
        linker.link_with_scope(&mut fresh, &pending_calls, &imports_by_file, &scope_index)?;

    let module_index = ModuleIndex::build(files.iter().cloned());
    let mut enrichment = EnrichmentReport::default();
    for file_path in &files {
        let imports = imports_by_file
            .get(file_path)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        enrichment.merge(link_imports(
            &mut fresh,
            repo_name,
            &module_index,
            file_path,
            imports,
        )?);
    }
    for file_path in &files {
        enrichment.returns_linked += link_return_types(&mut fresh, file_path)?;
    }

    let edges = all_graph_edges(&fresh)?;

    let write = apply_rebuild_chunks(
        &files,
        &fresh,
        &hashes,
        &facts,
        &edges,
        chunk_size,
        &mut commit,
    )?;

    let mut meta_batch = WriteBatch::new();
    set_repo_meta(&mut meta_batch, repo_name);
    meta_batch.set_meta("snapshot_kind", "worktree");
    let meta_write = commit(&meta_batch)?;
    let write = merge_write_report(write, meta_write);

    *graph = fresh;

    Ok((
        IndexReport {
            files_indexed: hashes.len(),
            files_removed: 0,
            nodes_written: graph.node_count(),
            edges_written: edges.len(),
            resolved_calls: resolution.resolved_count(),
            unresolved_calls: resolution.unresolved_count(),
            imports_linked: enrichment.imports_linked,
            unresolved_imports: enrichment.unresolved_imports,
            returns_linked: enrichment.returns_linked,
            write,
        },
        hashes,
    ))
}

/// Apply a resolved rebuild as deterministic chunked atomic batches.
///
/// Only the private generation is written. Each batch contains the complete
///    nodes for its files plus every edge whose two endpoints exist once that
///    batch is applied. An edge is assigned to the later of its endpoint
///    chunks, so every edge is written exactly once and the store never
///    contains a dangling edge between chunks.
///
/// If any batch fails, the error is returned immediately; the caller leaves
/// both the in-memory graph and any VCS cursor untouched.
fn apply_rebuild_chunks(
    files: &[String],
    fresh: &MemoryGraph,
    hashes: &BTreeMap<String, String>,
    facts: &BTreeMap<String, String>,
    edges: &[CodeEdge],
    chunk_size: usize,
    mut commit: impl FnMut(&WriteBatch) -> Result<WriteReport, EngineError>,
) -> Result<WriteReport, EngineError> {
    let chunk_size = chunk_size.max(1);
    let mut total = WriteReport::default();

    let mut nodes_by_file: HashMap<&str, Vec<&CodeEntityNode>> = HashMap::new();
    let mut node_file: HashMap<&str, &str> = HashMap::new();
    for node in fresh.graph().node_weights() {
        let file_path = node.file_path();
        nodes_by_file.entry(file_path).or_default().push(node);
        node_file.insert(node.uri().as_str(), file_path);
    }

    let chunk_of_file: HashMap<&str, usize> = files
        .iter()
        .enumerate()
        .map(|(index, file_path)| (file_path.as_str(), index / chunk_size))
        .collect();
    let chunk_count = files.len().div_ceil(chunk_size);
    let mut edges_by_chunk: Vec<Vec<&CodeEdge>> = vec![Vec::new(); chunk_count];
    for edge in edges {
        let source_chunk = chunk_of_file
            .get(node_file[edge.source_uri().as_str()])
            .copied()
            .unwrap_or(0);
        let target_chunk = chunk_of_file
            .get(node_file[edge.target_uri().as_str()])
            .copied()
            .unwrap_or(0);
        let chunk = source_chunk.max(target_chunk);
        if let Some(bucket) = edges_by_chunk.get_mut(chunk) {
            bucket.push(edge);
        }
    }

    for (chunk_index, chunk_files) in files.chunks(chunk_size).enumerate() {
        let mut batch = WriteBatch::new();
        for file_path in chunk_files {
            if let Some(nodes) = nodes_by_file.get(file_path.as_str()) {
                for node in nodes {
                    batch.put_node((*node).clone());
                }
            }
            if let Some(hash) = hashes.get(file_path) {
                batch.set_meta(file_hash_key(file_path), hash.clone());
                batch.set_meta(super::invalidator::facts_key(file_path), &facts[file_path]);
            }
        }
        for edge in &edges_by_chunk[chunk_index] {
            batch.put_edge((*edge).clone());
        }
        total = merge_write_report(total, commit(&batch)?);
    }

    Ok(total)
}

fn merge_write_report(mut total: WriteReport, part: WriteReport) -> WriteReport {
    total.nodes_written += part.nodes_written;
    total.edges_written += part.edges_written;
    total.nodes_removed += part.nodes_removed;
    total.edges_removed += part.edges_removed;
    total.files_indexed += part.files_indexed;
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write(root: &Path, path: &str, contents: &str) {
        let full = root.join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(full, contents).unwrap();
    }

    fn engine() -> (tempfile::TempDir, crate::engine::Engine) {
        let directory = tempdir().unwrap();
        write(
            directory.path(),
            "src/lib.rs",
            "pub fn load() -> u32 { 1 }\n\npub fn save(value: u32) -> u32 { value }\n",
        );
        write(
            directory.path(),
            "src/main.rs",
            "use crate::lib::load;\n\nfn main() { let _ = load(); }\n",
        );
        write(
            directory.path(),
            "web/app.tsx",
            "export function App() { return null; }\n",
        );
        write(directory.path(), "README.md", "# not source\n");
        write(directory.path(), ".git/config", "ignored\n");
        let engine = crate::engine::Engine::open(directory.path()).unwrap();
        (directory, engine)
    }

    #[test]
    fn test_discover_source_files_filters_and_sorts() {
        let (directory, _engine) = engine();
        let registry = LanguageRegistry::new().unwrap();
        let files = discover_source_files(directory.path(), &registry).unwrap();

        assert_eq!(
            files,
            vec!["src/lib.rs", "src/main.rs", "web/app.tsx"]
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_index_repository_builds_graph_and_cross_file_calls() {
        let (_directory, mut engine) = engine();
        let report = engine.index_repository().unwrap();

        assert_eq!(report.files_indexed, 3);
        assert_eq!(report.files_removed, 0);
        assert!(report.resolved_calls >= 1);
        assert!(engine.graph().unwrap().node_count() >= 6);
        assert!(engine.graph().unwrap().edge_count() >= 3);
        assert_eq!(engine.store().verify().unwrap().files, 3);
        assert_eq!(
            engine.store().repo_name().unwrap().as_deref(),
            Some(engine.repo_name())
        );
    }

    #[test]
    fn test_reindex_removes_deleted_files_and_stale_hashes() {
        let (directory, mut engine) = engine();
        engine.index_repository().unwrap();
        std::fs::remove_file(directory.path().join("web/app.tsx")).unwrap();

        let report = engine.index_repository().unwrap();

        assert_eq!(report.files_indexed, 2);
        assert_eq!(report.files_removed, 1);
        assert_eq!(engine.stored_hash("web/app.tsx").unwrap(), None);
        assert!(
            engine
                .graph()
                .unwrap()
                .find_nodes_by_file("web/app.tsx")
                .is_empty()
        );
        assert_eq!(engine.store().verify().unwrap().files, 2);
    }

    #[test]
    fn test_reindex_is_deterministic() {
        let (_directory, mut engine) = engine();
        let first = engine.index_repository().unwrap();
        let first_graph = engine.graph().unwrap().clone();
        let second = engine.index_repository().unwrap();

        assert_eq!(first.files_indexed, second.files_indexed);
        assert_eq!(first.nodes_written, second.nodes_written);
        assert_eq!(first.edges_written, second.edges_written);
        assert_eq!(
            first_graph.node_count(),
            engine.graph().unwrap().node_count()
        );
        assert_eq!(
            first_graph.edge_count(),
            engine.graph().unwrap().edge_count()
        );
    }

    #[test]
    fn test_reindex_preserves_store_on_parse_path_failure() {
        let (_directory, mut engine) = engine();
        engine.index_repository().unwrap();
        let before = engine.store().verify().unwrap();

        // A file outside the repository is rejected before any write.
        let error = engine.update_file("../escape.rs").unwrap_err();
        assert!(matches!(error, EngineError::InvalidPath { .. }));
        assert_eq!(engine.store().verify().unwrap(), before);
    }

    #[test]
    fn test_index_report_is_default_when_nothing_changes() {
        let directory = tempdir().unwrap();
        let mut engine = crate::engine::Engine::open(directory.path()).unwrap();
        let report = engine.index_repository().unwrap();

        assert_eq!(
            report,
            IndexReport {
                files_indexed: 0,
                files_removed: 0,
                nodes_written: 0,
                edges_written: 0,
                resolved_calls: 0,
                unresolved_calls: 0,
                imports_linked: 0,
                unresolved_imports: 0,
                returns_linked: 0,
                write: Default::default(),
            }
        );
    }

    #[test]
    fn test_skipped_directories_are_not_indexed() {
        let directory = tempdir().unwrap();
        write(directory.path(), "target/generated.rs", "fn generated() {}");
        write(
            directory.path(),
            "node_modules/pkg/index.ts",
            "export const x = 1;",
        );
        write(directory.path(), "src/lib.rs", "pub fn real() {}");
        let registry = LanguageRegistry::new().unwrap();

        let files = discover_source_files(directory.path(), &registry).unwrap();
        assert_eq!(files, vec!["src/lib.rs".to_string()]);
    }

    #[test]
    fn test_empty_source_file_produces_file_node() {
        let directory = tempdir().unwrap();
        write(directory.path(), "src/empty.rs", "");
        let mut engine = crate::engine::Engine::open(directory.path()).unwrap();

        let report = engine.index_repository().unwrap();

        assert_eq!(report.files_indexed, 1);
        assert_eq!(engine.graph().unwrap().node_count(), 1);
        assert_eq!(
            engine
                .graph()
                .unwrap()
                .find_nodes_by_file("src/empty.rs")
                .len(),
            1
        );
    }

    #[test]
    fn test_discovery_respects_gitignore_and_kgignore() {
        let directory = tempdir().unwrap();
        write(directory.path(), ".gitignore", "src/ignored.rs\n");
        write(directory.path(), ".kgignore", "src/custom.rs\n");
        write(directory.path(), "src/kept.rs", "pub fn kept() {}");
        write(directory.path(), "src/ignored.rs", "pub fn ignored() {}");
        write(directory.path(), "src/custom.rs", "pub fn custom() {}");
        let registry = LanguageRegistry::new().unwrap();

        let files = discover_source_files(directory.path(), &registry).unwrap();
        assert_eq!(files, vec!["src/kept.rs".to_string()]);

        let options = DiscoveryOptions {
            use_ignore: false,
            ..DiscoveryOptions::default()
        };
        let files =
            discover_source_files_with_options(directory.path(), &registry, &options).unwrap();
        assert_eq!(
            files,
            vec![
                "src/custom.rs".to_string(),
                "src/ignored.rs".to_string(),
                "src/kept.rs".to_string()
            ]
        );
    }

    #[test]
    fn test_discovery_honors_custom_ignore_filename() {
        let directory = tempdir().unwrap();
        write(directory.path(), ".rustyignore", "src/runtime.rs\n");
        write(directory.path(), ".kgignore", "src/kg.rs\n");
        write(directory.path(), "src/kept.rs", "pub fn kept() {}");
        write(directory.path(), "src/runtime.rs", "pub fn runtime() {}");
        write(directory.path(), "src/kg.rs", "pub fn kg_only() {}");
        let registry = LanguageRegistry::new().unwrap();

        // Default discovery knows only `.kgignore`.
        let files = discover_source_files(directory.path(), &registry).unwrap();
        assert_eq!(
            files,
            vec!["src/kept.rs".to_string(), "src/runtime.rs".to_string()]
        );

        // A host can add its own ignore filename.
        let options = DiscoveryOptions {
            ignore_filenames: vec![".kgignore".to_string(), ".rustyignore".to_string()],
            ..DiscoveryOptions::default()
        };
        let files =
            discover_source_files_with_options(directory.path(), &registry, &options).unwrap();
        assert_eq!(files, vec!["src/kept.rs".to_string()]);
    }

    #[test]
    fn test_discovery_prunes_extra_store_paths() {
        let directory = tempdir().unwrap();
        write(directory.path(), "src/lib.rs", "pub fn real() {}");
        write(
            directory.path(),
            "custom-store/graph.rs",
            "pub fn stale() {}",
        );
        let registry = LanguageRegistry::new().unwrap();
        let options = DiscoveryOptions {
            extra_skipped_paths: vec!["custom-store".to_string()],
            ..DiscoveryOptions::default()
        };

        let files =
            discover_source_files_with_options(directory.path(), &registry, &options).unwrap();

        assert_eq!(files, vec!["src/lib.rs".to_string()]);
    }

    #[test]
    fn test_discovery_skips_submodules_and_nested_repositories() {
        let directory = tempdir().unwrap();
        let registry = LanguageRegistry::new().unwrap();
        write(directory.path(), "src/lib.rs", "pub fn real() {}");

        // Git submodule: the directory has a `.git` file (gitlink), not a dir.
        write(
            directory.path(),
            "libs/submodule/lib.rs",
            "pub fn submodule_fn() {}",
        );
        write(
            directory.path(),
            "libs/submodule/.git",
            "gitdir: ../../.git/modules/submodule\n",
        );

        // Nested ordinary repository with its own `.git` directory.
        write(directory.path(), "libs/nested/app.rs", "pub fn nested() {}");
        write(
            directory.path(),
            "libs/nested/.git/HEAD",
            "ref: refs/heads/main\n",
        );

        // Nested Rusty repository with its own `.rusty` metadata directory.
        write(
            directory.path(),
            "libs/rusty-child/app.rs",
            "pub fn child() {}",
        );
        write(
            directory.path(),
            "libs/rusty-child/.rusty/HEAD",
            "ref: refs/heads/main\n",
        );

        let files = discover_source_files(directory.path(), &registry).unwrap();
        assert_eq!(files, vec!["src/lib.rs".to_string()]);

        let engine = crate::engine::Engine::open(directory.path()).unwrap();
        assert!(engine.is_ignored("libs/submodule/lib.rs"));
        assert!(engine.is_ignored("libs/nested/app.rs"));
        assert!(engine.is_ignored("libs/rusty-child/app.rs"));
        assert!(!engine.is_ignored("src/lib.rs"));
    }

    #[test]
    fn test_discovery_rejects_bare_repository_layout() {
        let directory = tempdir().unwrap();
        let registry = LanguageRegistry::new().unwrap();
        write(directory.path(), "HEAD", "ref: refs/heads/main\n");
        std::fs::create_dir_all(directory.path().join("objects")).unwrap();
        std::fs::create_dir_all(directory.path().join("refs")).unwrap();

        let error = discover_source_files(directory.path(), &registry).unwrap_err();
        assert!(matches!(error, EngineError::BareRepository { .. }));
        assert!(error.to_string().contains("bare"));
    }

    #[test]
    fn test_index_repository_links_imports_and_counts_unresolved() {
        use crate::model::{EdgeKind, SymbolUri};

        let directory = tempdir().unwrap();
        write(
            directory.path(),
            "src/lib.rs",
            "pub fn load() -> u32 { 1 }\n",
        );
        write(
            directory.path(),
            "src/main.rs",
            "use crate::lib::load;\nuse external_crate::Thing;\n\nfn main() { let _ = load(); }\n",
        );
        let mut engine = crate::engine::Engine::open(directory.path()).unwrap();
        let report = engine.index_repository().unwrap();

        assert!(report.imports_linked >= 1);
        assert!(report.unresolved_imports >= 1);

        let main_uri = SymbolUri::for_file(engine.repo_name(), "src/main.rs").unwrap();
        let lib_uri = SymbolUri::for_file(engine.repo_name(), "src/lib.rs").unwrap();
        let main_index = engine.graph().unwrap().get_node_index(&main_uri).unwrap();
        assert!(
            engine
                .graph()
                .unwrap()
                .outgoing_edges(main_index)
                .any(|(node, edge)| { node.uri() == &lib_uri && edge.kind() == EdgeKind::Imports })
        );
    }

    #[test]
    fn test_index_repository_links_unique_local_return_types() {
        use crate::model::EdgeKind;

        let directory = tempdir().unwrap();
        write(
            directory.path(),
            "src/lib.rs",
            "pub struct Item;\n\npub fn load() -> Item { Item }\n",
        );
        let mut engine = crate::engine::Engine::open(directory.path()).unwrap();
        let report = engine.index_repository().unwrap();

        assert!(report.returns_linked >= 1);
        let load = engine
            .graph()
            .unwrap()
            .find_nodes_by_name("load")
            .iter()
            .copied()
            .find_map(|index| engine.graph().unwrap().get_node(index).cloned())
            .unwrap();
        let item = engine
            .graph()
            .unwrap()
            .find_nodes_by_name("Item")
            .iter()
            .copied()
            .find_map(|index| engine.graph().unwrap().get_node(index).cloned())
            .unwrap();
        let load_index = engine.graph().unwrap().get_node_index(load.uri()).unwrap();
        assert!(
            engine
                .graph()
                .unwrap()
                .outgoing_edges(load_index)
                .any(|(node, edge)| {
                    node.uri() == item.uri() && edge.kind() == EdgeKind::ReturnsType
                })
        );
    }

    #[test]
    fn test_parallel_rebuild_is_deterministic_and_keeps_sorted_file_order() {
        let directory = tempdir().unwrap();
        for index in 0..16 {
            write(
                directory.path(),
                &format!("src/generated_{index:02}.rs"),
                &format!("pub fn generated_{index}() -> u32 {{ {index} }}\n"),
            );
        }
        write(
            directory.path(),
            "src/lib.rs",
            "pub fn load() -> u32 { 1 }\n",
        );
        write(
            directory.path(),
            "src/main.rs",
            "use crate::lib::load;\n\nfn main() { let _ = load(); }\n",
        );

        let mut engine = crate::engine::Engine::open(directory.path()).unwrap();
        let first = engine.index_repository().unwrap();
        let first_nodes: Vec<String> = engine
            .graph()
            .unwrap()
            .graph()
            .node_weights()
            .map(|node| node.uri().to_string())
            .collect();
        let first_edges = all_graph_edges(engine.graph().unwrap()).unwrap();

        let mut file_order: Vec<String> = Vec::new();
        for node in engine.graph().unwrap().graph().node_weights() {
            if file_order.last() != Some(&node.file_path().to_string()) {
                file_order.push(node.file_path().to_string());
            }
        }
        let expected_files: Vec<String> =
            discover_source_files(directory.path(), &LanguageRegistry::new().unwrap()).unwrap();
        assert_eq!(file_order, expected_files);

        let second = engine.index_repository().unwrap();
        let second_nodes: Vec<String> = engine
            .graph()
            .unwrap()
            .graph()
            .node_weights()
            .map(|node| node.uri().to_string())
            .collect();
        let second_edges = all_graph_edges(engine.graph().unwrap()).unwrap();

        assert_eq!(first.files_indexed, second.files_indexed);
        assert_eq!(first.nodes_written, second.nodes_written);
        assert_eq!(first.edges_written, second.edges_written);
        assert_eq!(first_nodes, second_nodes);
        assert_eq!(first_edges, second_edges);
    }

    fn canonical_nodes(graph: &MemoryGraph) -> Vec<CodeEntityNode> {
        let mut nodes: Vec<CodeEntityNode> = graph.graph().node_weights().cloned().collect();
        nodes.sort_by(|left, right| left.uri().as_str().cmp(right.uri().as_str()));
        nodes
    }

    fn canonical_edges(graph: &MemoryGraph) -> Vec<CodeEdge> {
        let mut edges = all_graph_edges(graph).unwrap();
        edges.sort_by(|left, right| {
            (
                left.source_uri().as_str(),
                left.kind().as_str(),
                left.target_uri().as_str(),
            )
                .cmp(&(
                    right.source_uri().as_str(),
                    right.kind().as_str(),
                    right.target_uri().as_str(),
                ))
        });
        edges
    }

    #[test]
    fn test_chunked_rebuild_matches_single_batch_graph() {
        let directory = tempdir().unwrap();
        for index in 0..7 {
            let calls = if index > 0 {
                format!(
                    "use crate::mod_{:02}::helper_{:02};\n",
                    index - 1,
                    index - 1
                )
            } else {
                String::new()
            };
            write(
                directory.path(),
                &format!("src/mod_{index:02}.rs"),
                &format!(
                    "{calls}pub struct Item{index};\npub fn helper_{index:02}() -> Item{index} {{ Item{index} }}\n"
                ),
            );
        }

        let registry = LanguageRegistry::new().unwrap();
        let linker = Linker::default();
        let options = DiscoveryOptions::default();
        let repo_root = directory.path();

        // Baseline: one batch containing every file.
        let baseline_store = GraphStore::open(repo_root.join("baseline.redb")).unwrap();
        let mut baseline_graph = MemoryGraph::new();
        rebuild_with_chunk_size(
            &mut baseline_graph,
            &baseline_store,
            &registry,
            &linker,
            repo_root,
            "kg",
            &options,
            1024,
        )
        .unwrap();
        baseline_store.verify().unwrap();

        for chunk_size in [1usize, 2, 3, 64] {
            let store =
                GraphStore::open(repo_root.join(format!("chunked_{chunk_size}.redb"))).unwrap();
            let mut graph = MemoryGraph::new();
            let report = rebuild_with_chunk_size(
                &mut graph, &store, &registry, &linker, repo_root, "kg", &options, chunk_size,
            )
            .unwrap();
            store.verify().unwrap();

            let loaded = store.load_graph().unwrap();
            assert_eq!(canonical_nodes(&graph), canonical_nodes(&baseline_graph));
            assert_eq!(canonical_edges(&graph), canonical_edges(&baseline_graph));
            assert_eq!(canonical_nodes(&loaded), canonical_nodes(&baseline_graph));
            assert_eq!(canonical_edges(&loaded), canonical_edges(&baseline_graph));
            assert_eq!(report.files_indexed, 7);
            assert_eq!(report.nodes_written, canonical_nodes(&graph).len());
            assert_eq!(report.edges_written, canonical_edges(&graph).len());
            for file_index in 0..7 {
                let path = format!("src/mod_{file_index:02}.rs");
                assert!(store.file_index(&path).unwrap().is_some());
            }
        }
    }

    #[test]
    fn test_chunked_rebuild_failure_keeps_old_graph_and_cursor() {
        let directory = tempdir().unwrap();
        for index in 0..5 {
            write(
                directory.path(),
                &format!("src/mod_{index:02}.rs"),
                &format!("pub fn generated_{index}() -> u32 {{ {index} }}\n"),
            );
        }
        use crate::{Engine, EngineConfig};
        let root = directory.path();
        let mut engine = Engine::open(root).unwrap();
        engine.index_repository().unwrap();
        engine.store().set_last_commit("cursor-commit").unwrap();
        engine.store().set_stale(false).unwrap();
        let old = engine.store().load_all().unwrap();
        drop(engine);
        std::fs::remove_file(root.join("src/mod_00.rs")).unwrap();
        write(root, "src/mod_01.rs", "pub fn replacement() {}\n");
        // Four remaining files, two batches and final metadata. Fail after
        // each successful write, then reopen through the public reader.
        for fail_after in 1..=3 {
            let error = Engine::rebuild_with(root, EngineConfig::default(), |staged| {
                let mut count = 0;
                rebuild_with_committer(
                    &mut MemoryGraph::new(),
                    &LanguageRegistry::new()?,
                    &Linker::default(),
                    root,
                    staged.repo_name(),
                    &DiscoveryOptions::default(),
                    2,
                    |batch| {
                        let result = staged.store().write_batch(batch)?;
                        count += 1;
                        if count == fail_after {
                            return Err(EngineError::HookInput("injected interruption".into()));
                        }
                        Ok(result)
                    },
                )?;
                Ok(())
            })
            .unwrap_err();
            assert!(error.to_string().contains("injected interruption"));
            let reopened = Engine::open_readonly(root, EngineConfig::default()).unwrap();
            reopened.store().verify().unwrap();
            assert_eq!(reopened.store().load_all().unwrap(), old);
            assert_eq!(
                reopened.store().last_commit().unwrap().as_deref(),
                Some("cursor-commit")
            );
            assert!(!reopened.store().is_stale().unwrap());
        }
        Engine::open(root).unwrap().index_repository().unwrap();
        Engine::recover(root, EngineConfig::default()).unwrap();
        let restored = Engine::open_readonly(root, EngineConfig::default()).unwrap();
        assert_eq!(restored.store().load_all().unwrap(), old);
    }
}
