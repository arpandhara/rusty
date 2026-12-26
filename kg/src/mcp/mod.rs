//! Embedded, read-only MCP server over newline-delimited JSON-RPC 2.0 on stdio.
//!
//! `kg mcp` adapts [`crate::query::QueryEngine`] into seven read-only tools.
//! A bounded reader handles cancellation while a single worker serves
//! requests in order, opening the store only for the duration of each call.
//!
//! ```no_run
//! # use std::path::PathBuf;
//! # fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! let config = kg::mcp::McpConfig {
//!     repo_path: PathBuf::from("."),
//!     store_dir: PathBuf::from(".kg"),
//!     ..Default::default()
//! };
//! kg::mcp::run_stdio(config)?;
//! # Ok(())
//! # }
//! ```

pub mod protocol;
mod server;
mod snapshot;
pub mod tools;

use std::path::PathBuf;

use crate::query::OutputFormat;

pub use protocol::{LEGACY_PROTOCOL_VERSIONS, MODERN_PROTOCOL_VERSION};
pub use snapshot::{CachedGraph, Freshness, Snapshot, SnapshotError};
pub use tools::{ToolConfig, ToolOutcome};

/// Startup configuration for `kg mcp`.
#[derive(Debug, Clone)]
pub struct McpConfig {
    /// Repository root.
    pub repo_path: PathBuf,
    /// Store directory, relative to the repository unless absolute.
    pub store_dir: PathBuf,
    /// Lower per-response node cap (`--max-nodes`).
    pub max_nodes: usize,
    /// Format used when a tool call omits `format`.
    pub default_format: OutputFormat,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            repo_path: PathBuf::from("."),
            store_dir: PathBuf::from(crate::engine::DEFAULT_STORE_DIR),
            max_nodes: protocol::DEFAULT_MAX_NODES,
            default_format: OutputFormat::LlmCompact,
        }
    }
}

/// Fatal server startup or stdio failures.
#[derive(Debug, thiserror::Error)]
pub enum McpError {
    /// Missing repository, manifest, or graph, or invalid configuration.
    #[error("{0}")]
    Startup(String),

    /// Fatal storage or transport failure after startup.
    #[error("{0}")]
    Fatal(String),
}

impl McpError {
    /// Process exit code for this failure.
    pub fn exit_code(&self) -> i32 {
        match self {
            McpError::Startup(_) => 1,
            McpError::Fatal(_) => 2,
        }
    }
}

/// Serve one client session on stdin/stdout until EOF.
pub fn run_stdio(config: McpConfig) -> Result<(), McpError> {
    run_stdio_with_freshness(config, None)
}

/// Serve with an optional host-specific committed snapshot check.
pub fn run_stdio_with_freshness(
    config: McpConfig,
    freshness: Option<Freshness>,
) -> Result<(), McpError> {
    let mut snapshot = Snapshot::new(&config.repo_path, &config.store_dir)
        .map_err(|error| McpError::Startup(error.to_string()))?;
    snapshot.freshness = freshness;
    let tool_config = ToolConfig {
        default_format: config.default_format,
        max_nodes: config.max_nodes,
    };
    let mut server = server::Server::new(snapshot, tool_config);

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    server
        .run(stdin.lock(), stdout)
        .map_err(|error| McpError::Fatal(format!("stdio failure: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_matches_cli_defaults() {
        let config = McpConfig::default();
        assert_eq!(config.store_dir, PathBuf::from(".kg"));
        assert_eq!(config.max_nodes, protocol::DEFAULT_MAX_NODES);
        assert_eq!(config.default_format, OutputFormat::LlmCompact);
    }

    #[test]
    fn startup_errors_exit_one_and_fatal_errors_exit_two() {
        assert_eq!(McpError::Startup("missing".into()).exit_code(), 1);
        assert_eq!(McpError::Fatal("io".into()).exit_code(), 2);
    }
}
