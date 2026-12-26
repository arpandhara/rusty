#![doc = include_str!("../README.md")]

pub mod engine;
pub mod graph;
pub mod mcp;
pub mod model;
pub mod parser;
pub mod persistence;
pub mod query;
pub mod repository;
pub mod resolver;
pub mod storage;

#[doc(hidden)]
pub mod testing;

// Re-export core abstractions
pub use engine::{
    ChangeStatus, DEFAULT_GRAPH_FILE, DEFAULT_REBUILD_CHUNK_SIZE, DEFAULT_STORE_DIR,
    DiscoveryOptions, Engine, EngineConfig, EngineError, EnrichmentReport, FileChange, FileStatus,
    FileUpdateReport, HookEvent, HookFailure, HookReport, HookRequest, IndexReport,
    META_FILE_HASH_PREFIX, VcsKind, discover_changed_files, discover_changes,
    discover_source_files, discover_source_files_with_options, file_hash_key,
    normalize_relative_path, parse_changed_paths, parse_git_status, run_hook,
};
pub use graph::{GraphEdge, GraphError, GraphStats, MemoryGraph};
pub use mcp::{McpConfig, McpError, run_stdio};
pub use model::{
    CodeEdge, CodeEntityNode, Confidence, EdgeError, EdgeKind, NodeError, NodeKind,
    ParsedSymbolUri, SourceSpan, SpanError, SymbolUri, UriParseError, VcsMetadata, Visibility,
};
pub use parser::{
    GoAdapter, ImportRecord, LanguageAdapter, LanguageRegistry, LanguageSyntax, ParserError,
    PendingCallSite, PythonAdapter, QuerySet, RawExtractedFile, RustAdapter, TreeSitterAdapter,
    TypeScriptAdapter,
};
pub use persistence::{
    CodecError, MAX_RECORD_BYTES, SCHEMA_VERSION, ValidateRecord, decode_record, encode_record,
};
pub use query::{
    BlastRadiusOptions, BlastRadiusReport, CallchainOptions, CallchainPath, CallchainReport,
    CoreTypeSummary, ExportOptions, ExportReport, JSON_SCHEMA_VERSION, LanguageSummary,
    ModuleSummary, NeighborhoodOptions, OutputFormat, OverviewOptions, OverviewReport, QueryConfig,
    QueryEngine, QueryError, QueryOutput, RenderOptions, RiskLevel, StreamedExport, SubgraphEdge,
    SubgraphResult, SymbolRef, TraversalDirection, stream_to_writer,
};
pub use repository::{
    InitOutcome, MANIFEST_FILE_NAME, MANIFEST_MAGIC, Manifest, StatusOutcome, init_kg_repository,
    init_kg_repository_with_store, read_and_validate_manifest, resolve_repo_dir, resolve_store_dir,
    status_kg_repository, status_kg_repository_with_store,
};
pub use resolver::{
    CallSeparator, CallShape, Candidate, Linker, ModuleMatch, RankedCandidate, ResolutionConfig,
    ResolutionReport, ResolutionStrategy, ResolvedCall, ResolverError, ScopeChain, ScopeIndex,
    UnresolvedCall, UnresolvedReason,
};
pub use storage::{
    EncodingStats, FileIndex, GraphStore, META_GRAPH_STALE, META_LAST_COMMIT, META_REPO_NAME,
    META_SCHEMA_VERSION, STORAGE_SCHEMA_VERSION, StorageError, StoreReport, WriteBatch,
    WriteReport, edge_key, migration_backup_path,
};
