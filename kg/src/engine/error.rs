use thiserror::Error;

use crate::graph::GraphError;
use crate::model::{EdgeError, UriParseError};
use crate::parser::ParserError;
use crate::resolver::ResolverError;
use crate::storage::StorageError;

/// Errors raised by the incremental indexing engine.
///
/// A call that cannot be linked is not an error: it is reported in the
/// resolution report, exactly as in Phase 3. This type covers failures that
/// prevent a file or repository from being indexed at all, plus VCS command
/// failures from the hook bridge.
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("graph generation I/O failed: {0}")]
    Generation(#[from] std::io::Error),

    #[error(transparent)]
    Storage(#[from] StorageError),

    #[error(transparent)]
    Parser(#[from] ParserError),

    #[error(transparent)]
    Resolver(#[from] ResolverError),

    #[error(transparent)]
    Graph(#[from] GraphError),

    #[error(transparent)]
    Edge(#[from] EdgeError),

    #[error(transparent)]
    Uri(#[from] UriParseError),

    #[error("failed to read '{path}': {source}")]
    ReadFile {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to inspect '{path}': {source}")]
    InspectFile {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("source file '{path}' is not valid UTF-8")]
    InvalidUtf8 { path: String },

    #[error("no language adapter handles '{path}'")]
    UnsupportedFile { path: String },

    #[error("invalid repository-relative path '{path}': {reason}")]
    InvalidPath { path: String, reason: String },

    #[error(
        "repository '{path}' is bare (no working tree); the knowledge graph requires a checked-out working tree"
    )]
    BareRepository { path: String },

    #[error("failed to run '{command}': {source}")]
    VcsCommand {
        command: String,
        #[source]
        source: std::io::Error,
    },

    #[error("VCS command failed: {command}: {stderr}")]
    VcsFailed { command: String, stderr: String },

    #[error(
        "automatic change discovery is not available for '{vcs}'; pass file paths or read them from stdin"
    )]
    VcsDiscoveryUnavailable { vcs: String },

    #[error("unknown VCS '{0}' (expected 'git' or 'rusty')")]
    UnknownVcs(String),

    #[error(
        "unknown hook event '{0}' (expected pre-commit, post-commit, post-merge, post-checkout, post-rebase, post-cherry-pick, post-tag, or manual)"
    )]
    UnknownHookEvent(String),

    #[error("failed to read hook input: {0}")]
    HookInput(String),

    #[error(
        "the knowledge graph store is busy (lock held at '{path}'); wait for the other kg process to finish"
    )]
    StoreBusy { path: String },

    #[error("invalid engine configuration: {reason}")]
    InvalidConfig { reason: String },

    #[error("{reason}")]
    StoreIncompatible { reason: String },
}
