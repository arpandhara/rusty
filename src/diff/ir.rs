//! Intermediate representation of a diff.
//!
//! The differ produces this IR, and renderers (unified, side-by-side, JSON)
//! consume it. Keeping the IR free of rendering concerns makes output formats
//! interchangeable and keeps binary output out of the terminal by default.

use std::fmt;

use serde::Serialize;

/// Version of the JSON schema emitted by the `json` renderer.
///
/// Bump this when a field is removed, renamed, or changes meaning. Additive
/// fields (for example `semantic`) do not require a bump.
pub const DIFF_SCHEMA_VERSION: u32 = 2;

/// A single line within a hunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiffLine {
    pub r#type: LineType,
    pub content: String,
    /// Whether this line ended in LF. A preceding CR remains in `content`.
    pub terminated: bool,
    /// Line number in the old file (1-based), or `None` for pure additions.
    pub old_lineno: Option<usize>,
    /// Line number in the new file (1-based), or `None` for pure deletions.
    pub new_lineno: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum LineType {
    Context,
    Add,
    Delete,
}

impl fmt::Display for LineType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LineType::Context => write!(f, " "),
            LineType::Add => write!(f, "+"),
            LineType::Delete => write!(f, "-"),
        }
    }
}

/// A contiguous hunk of changes with surrounding context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hunk {
    pub old_start: usize,
    pub old_lines: usize,
    pub new_start: usize,
    pub new_lines: usize,
    pub lines: Vec<DiffLine>,
}

/// Status of a file between the two sides of a diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum FileStatus {
    Added,
    Deleted,
    Modified,
    Renamed { from: String },
}

/// Summary for a binary file (never emitted as raw bytes to a TTY).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BinarySummary {
    pub path: String,
    pub old_size: Option<usize>,
    pub new_size: Option<usize>,
    pub old_hash: Option<String>,
    pub new_hash: Option<String>,
}

/// How a definition changed between the two sides.
#[cfg_attr(not(feature = "knowledge-graph"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SymbolChangeType {
    Added,
    Removed,
    Modified,
}

/// A caller of a changed symbol (semantic diff, `--semantic`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallerRef {
    pub name: String,
    pub qualified_name: String,
    pub file_path: String,
    pub start_line: u32,
}

/// A definition added, removed, or modified between the two sides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SymbolChange {
    pub name: String,
    pub qualified_name: String,
    /// Canonical knowledge-graph URI, when the symbol could be parsed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    /// Canonical kind name (`function`, `struct`, ...).
    pub kind: String,
    pub change: SymbolChangeType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_start: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_end: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_start: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_end: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// Direct callers from the knowledge graph, when available.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub callers: Vec<CallerRef>,
}

/// Symbols that own the changed lines of one hunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HunkSymbols {
    /// Index into `FileDiff::hunks`.
    pub hunk: usize,
    /// Qualified names of the intersecting definitions.
    pub symbols: Vec<String>,
}

/// Semantic annotations for one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SemanticFileDiff {
    pub symbols: Vec<SymbolChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hunk_symbols: Vec<HunkSymbols>,
}

impl SemanticFileDiff {
    #[cfg_attr(not(feature = "knowledge-graph"), allow(dead_code))]
    pub fn is_empty(&self) -> bool {
        self.symbols.is_empty() && self.hunk_symbols.is_empty()
    }
}

/// The diff of a single file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileDiff {
    pub path: String,
    pub status: FileStatus,
    pub old_hash: Option<String>,
    pub new_hash: Option<String>,
    pub binary: Option<BinarySummary>,
    pub hunks: Vec<Hunk>,
    pub added_lines: usize,
    pub deleted_lines: usize,
    /// Populated only with `--semantic` and a `knowledge-graph` build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic: Option<SemanticFileDiff>,
}

/// The complete diff result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Diff {
    /// JSON schema version. Always [`DIFF_SCHEMA_VERSION`] for this build.
    pub schema_version: u32,
    pub from: Option<String>,
    pub to: Option<String>,
    pub files: Vec<FileDiff>,
    pub total_added: usize,
    pub total_deleted: usize,
    pub changed_files: usize,
}

impl Diff {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}
