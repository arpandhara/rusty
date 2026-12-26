use thiserror::Error;

use super::SymbolRef;

/// Errors raised while resolving symbols or traversing the graph.
///
/// A missing or ambiguous symbol is a user error, not an engine failure: the
/// CLI maps it to exit code `1` and prints the candidates so the caller can
/// re-run with a qualified name or `--pick`.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum QueryError {
    /// A partial search cannot prove absence of a symbol or a path.
    #[error("query budget exhausted: {0}")]
    BudgetExceeded(&'static str),

    #[error("query cancelled")]
    Cancelled,

    /// No node matched the query.
    #[error("no symbol matched '{query}'")]
    UnknownSymbol {
        query: String,
        /// A small deterministic list of near matches, shown by the CLI.
        suggestions: Vec<String>,
    },

    /// More than one node matched and the caller did not opt into `--all`.
    #[error("'{query}' matches {} symbols", candidates.len())]
    AmbiguousSymbol {
        query: String,
        candidates: Vec<SymbolRef>,
    },

    /// `callchain` could not reach the target within the requested depth.
    #[error(
        "no call path from '{from}' to '{to}' within {max_depth} hop(s); {reachable} symbol(s) reachable"
    )]
    NoPath {
        from: String,
        to: String,
        reachable: usize,
        max_depth: usize,
    },

    /// An option value outside the supported range.
    #[error("invalid query option '{field}': {reason}")]
    InvalidOption { field: String, reason: String },

    /// The persistent graph store could not be read.
    #[error("knowledge graph store error: {0}")]
    Storage(String),
}

impl QueryError {
    /// True when the caller can fix the problem by changing the query.
    pub fn is_user_error(&self) -> bool {
        true
    }
}
