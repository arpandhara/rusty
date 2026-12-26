//! Binary-file detection and safe summaries.
//!
//! A file is treated as binary if it contains NUL or invalid UTF-8. Binary content is
//! never written raw to a terminal; instead a size/hash summary is emitted.

use crate::diff::ir::BinarySummary;
use crate::objects;

/// Validate the full buffer before treating it as line-oriented text.
pub fn is_binary(bytes: &[u8]) -> bool {
    bytes.contains(&0) || std::str::from_utf8(bytes).is_err()
}

/// Build a `BinarySummary` for a file, given optional old/new content.
pub fn summarize(path: &str, old: Option<&[u8]>, new: Option<&[u8]>) -> BinarySummary {
    BinarySummary {
        path: path.to_string(),
        old_size: old.map(|b| b.len()),
        new_size: new.map(|b| b.len()),
        old_hash: old.map(objects::hash_bytes),
        new_hash: new.map(objects::hash_bytes),
    }
}
