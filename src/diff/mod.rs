//! `rusty diff` service: resolves the two sides of a diff, computes changed
//! paths, line-diffs only the changed files, and hands the IR to a renderer.
//!
//! Phases 0–3 of the `rusty diff` design: unified/side-by-side/JSON/stat
//! renderers, rename detection, parallel per-file diffing with mmap blob reads,
//! Myers/patience/histogram/minimal algorithms, and an optional knowledge-graph
//! semantic layer (`--semantic`).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use anyhow::Result;
use rayon::prelude::*;

pub mod binary;
pub mod changeset;
pub mod differ;
pub mod ir;
pub mod renderer;
pub mod semantic;

use crate::diff::binary::{is_binary, summarize};
use crate::diff::changeset::{
    ChangedPaths, Side, TreeSpec, diff_object_sides, load_side, resolve_spec,
};
use crate::diff::differ::{DiffAlgorithm, effective_algorithm, resolve};
use crate::diff::ir::{Diff, FileDiff, FileStatus};
use crate::diff::renderer::{ColorChoice, DiffFormat, build_renderer};

pub struct DiffArgs {
    pub from: Option<String>,
    pub to: Option<String>,
    pub cached: bool,
    pub pathspec: Vec<String>,
    pub algorithm: DiffAlgorithm,
    pub context: usize,
    pub find_renames: bool,
    pub rename_similarity: u8,
    pub minimal: bool,
    pub ignore_whitespace: bool,
    /// Annotate changed definitions and caller impact (`--semantic`).
    pub semantic: bool,
    pub format: DiffFormat,
    pub color: ColorChoice,
}

/// Run `rusty diff` against the repository at `repo_path` (the `.rusty`
/// directory) and write the rendered result to `out`.
pub fn run_diff(repo_path: &Path, args: &DiffArgs, out: &mut dyn Write) -> Result<()> {
    let diff = build_diff(repo_path, args)?;
    let renderer = build_renderer(args.format, args.color);
    renderer.render(&diff, out)?;
    Ok(())
}

/// Build the `Diff` IR for the given arguments.
pub fn build_diff(repo_path: &Path, args: &DiffArgs) -> Result<Diff> {
    anyhow::ensure!(
        args.rename_similarity <= 100,
        "rename similarity must be 0..=100"
    );
    semantic::ensure_available(args.semantic)?;
    let mut patterns = globset::GlobSetBuilder::new();
    let mut literals = std::collections::BTreeSet::new();
    for path in &args.pathspec {
        let path = path.trim_start_matches("./").trim_end_matches('/');
        if path.contains(['*', '?', '[', '{']) {
            patterns.add(
                globset::GlobBuilder::new(path)
                    .literal_separator(true)
                    .build()?,
            );
        } else {
            literals.insert(Path::new(if path == "." { "" } else { path }));
        }
    }
    let patterns = patterns.build()?;
    let matches = |path: &str| {
        args.pathspec.is_empty()
            || patterns.is_match(path)
            || Path::new(path).ancestors().any(|p| literals.contains(p))
    };
    let (from_spec, to_spec) = resolve_defaults(repo_path, args)?;

    // A rename can cross the pathspec boundary, so preserve all candidates
    // when -M is active and filter the paired result below.
    let include = |path: &str| args.find_renames || matches(path);
    let from_side = load_side(repo_path, &from_spec, &include)?;
    let to_side = load_side(repo_path, &to_spec, &include)?;
    let changed = diff_object_sides(&from_side, &to_side, &include);
    if changed.is_empty() {
        return Ok(Diff {
            schema_version: crate::diff::ir::DIFF_SCHEMA_VERSION,
            from: spec_label(&from_spec),
            to: spec_label(&to_spec),
            files: Vec::new(),
            total_added: 0,
            total_deleted: 0,
            changed_files: 0,
        });
    }

    let (changed, renames) = apply_renames(args, repo_path, &from_side, &to_side, changed);

    let semantic_registry = if args.semantic {
        semantic::registry()
    } else {
        None
    };
    let semantic_repo = repo_name(repo_path);

    let touched: Vec<String> = changed
        .touched()
        .into_iter()
        .filter(|path| matches(path) || renames.get(path).is_some_and(|old| matches(old)))
        .collect();

    // Diff changed files in parallel. Each task is independent: it reads its own
    // blob(s), runs the line algorithm, and optionally parses symbols.
    let built: Result<Vec<Option<FileDiff>>> = touched
        .par_iter()
        .map(|path| {
            let old_path = renames
                .get(path)
                .map(|s| s.as_str())
                .unwrap_or(path.as_str());
            let old_hash = from_side.blob_hash(old_path);
            let new_hash = to_side.blob_hash(path);
            let old_source = if old_hash.is_some() {
                Some(from_side.source(repo_path, old_path)?)
            } else {
                None
            };
            // An exact object-to-object rename references one immutable blob.
            // Worktree sides must still be checked against their discovery hash.
            let shared = old_hash == new_hash
                && !matches!(from_side, Side::Worktree { .. })
                && !matches!(to_side, Side::Worktree { .. });
            let new_source = if !shared && new_hash.is_some() {
                Some(to_side.source(repo_path, path)?)
            } else {
                None
            };
            let old_bytes = old_source.as_ref().map(|s| s.as_slice());
            let new_bytes = if shared {
                old_bytes
            } else {
                new_source.as_deref()
            };

            let status = if let Some(src) = renames.get(path) {
                FileStatus::Renamed { from: src.clone() }
            } else {
                match (old_bytes, new_bytes) {
                    (None, Some(_)) => FileStatus::Added,
                    (Some(_), None) => FileStatus::Deleted,
                    _ => FileStatus::Modified,
                }
            };

            if old_bytes.is_some_and(is_binary) || (!shared && new_bytes.is_some_and(is_binary)) {
                return Ok(Some(binary_file(path, old_bytes, new_bytes, status)));
            }
            let mut file = text_file(path, old_bytes, new_bytes, args, status, old_hash, new_hash)?;

            // A whitespace-only modification ignored via `-w` yields no hunks;
            // omit it from the changeset entirely (matches `git diff -w`).
            if args.ignore_whitespace
                && file.hunks.is_empty()
                && file.binary.is_none()
                && !matches!(
                    file.status,
                    FileStatus::Added | FileStatus::Deleted | FileStatus::Renamed { .. }
                )
            {
                return Ok(None);
            }

            if let Some(registry) = semantic_registry.as_ref()
                && let Some(semantic) = semantic::annotate(
                    registry,
                    path,
                    old_path,
                    old_bytes,
                    new_bytes,
                    &file.hunks,
                    &semantic_repo,
                )
            {
                file.semantic = Some(semantic);
            }

            Ok(Some(file))
        })
        .collect();

    let mut files: Vec<FileDiff> = built?.into_iter().flatten().collect();
    if args.semantic
        && let Side::Tree { tree_hash, .. } = &from_side
    {
        semantic::attach_callers(repo_path, tree_hash, &mut files);
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));

    let total_added = files.iter().map(|f| f.added_lines).sum();
    let total_deleted = files.iter().map(|f| f.deleted_lines).sum();
    let changed_files = files.len();

    Ok(Diff {
        schema_version: crate::diff::ir::DIFF_SCHEMA_VERSION,
        from: spec_label(&from_spec),
        to: spec_label(&to_spec),
        files,
        total_added,
        total_deleted,
        changed_files,
    })
}

/// Repository name used for symbol URIs; matches the knowledge graph's derived
/// name for flat repositories and is only used as a key.
fn repo_name(repo_path: &Path) -> String {
    let root = repo_path.parent().unwrap_or(repo_path);
    let raw = root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("repo");
    raw.chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | '#' | ':') {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// Resolve default `from`/`to` when the user did not supply both.
///
/// - `--cached`: index vs HEAD
/// - no args: worktree vs HEAD
/// - one arg `<a>`: `<a>` vs worktree (matches `git diff <a>`)
/// - two args: `<a>` vs `<b>`
fn resolve_defaults(repo_path: &Path, args: &DiffArgs) -> Result<(TreeSpec, TreeSpec)> {
    let head_spec = TreeSpec::Commit("HEAD".to_string());

    match (args.cached, args.from.as_deref(), args.to.as_deref()) {
        (true, _, _) => {
            // `rusty diff --cached`: HEAD vs index.
            if args.from.is_some() || args.to.is_some() {
                anyhow::bail!("`--cached` cannot be combined with explicit revisions");
            }
            Ok((head_spec, TreeSpec::Index))
        }
        (false, Some(a), Some(b)) => Ok((resolve_spec(a)?, resolve_spec(b)?)),
        (false, Some(a), None) => {
            // `rusty diff <a>`: <a> vs worktree (matches `git diff <a>`).
            Ok((resolve_spec(a)?, TreeSpec::Worktree))
        }
        (false, None, Some(b)) => {
            // `rusty diff <b>` (to only): HEAD vs <b>.
            Ok((head_spec, resolve_spec(b)?))
        }
        (false, None, None) => {
            // `rusty diff`: HEAD vs worktree (equivalent to `git diff HEAD`;
            // `git diff` without arguments compares the index instead).
            let _ = repo_path;
            Ok((head_spec, TreeSpec::Worktree))
        }
    }
}

/// Human-readable label for a spec, used in the `Diff` metadata.
fn spec_label(spec: &TreeSpec) -> Option<String> {
    match spec {
        TreeSpec::Tree(h) => Some(format!("tree:{h}")),
        TreeSpec::Index => Some("index".to_string()),
        TreeSpec::Worktree => Some("worktree".to_string()),
        TreeSpec::Commit(s) => Some(s.clone()),
    }
}

/// Optional rename detection.
///
/// Pass 1 pairs deleted/added paths with identical blob hashes. Pass 2 pairs
/// the remainder by line similarity above `--rename-similarity` (default 50),
/// which catches renames with small edits and works for worktree sides too.
/// Returns a map of `new_path -> old_path` plus the updated changeset.
fn apply_renames(
    args: &DiffArgs,
    repo_path: &Path,
    from: &Side,
    to: &Side,
    mut changed: ChangedPaths,
) -> (ChangedPaths, BTreeMap<String, String>) {
    let mut renames: BTreeMap<String, String> = BTreeMap::new();
    if !args.find_renames {
        return (changed, renames);
    }

    let deleted = std::mem::take(&mut changed.deleted);
    let added = std::mem::take(&mut changed.added);
    let mut deleted_used = vec![false; deleted.len()];
    let mut added_used = vec![false; added.len()];

    // Pass 1: exact content match (also handles binary files).
    // Reverse insertion preserves the lexicographically first unused match.
    let mut by_hash = std::collections::HashMap::<&str, Vec<usize>>::new();
    for (ai, path) in added.iter().enumerate().rev() {
        if let Some(hash) = to.blob_hash(path) {
            by_hash.entry(hash).or_default().push(ai);
        }
    }
    for (di, old_path) in deleted.iter().enumerate() {
        let Some(old_hash) = from.blob_hash(old_path) else {
            continue;
        };
        if let Some(ai) = by_hash.get_mut(old_hash).and_then(Vec::pop) {
            added_used[ai] = true;
            deleted_used[di] = true;
            renames.insert(added[ai].clone(), old_path.clone());
        }
    }

    // Pass 2: similarity for the remaining candidates. Skip when the candidate
    // matrix is too large to avoid pathological O(deleted × added) blob reads.
    const MAX_SIMILARITY_PAIRS: usize = 2500;
    let threshold = args.rename_similarity as usize;
    let remaining_deleted: Vec<usize> = (0..deleted.len()).filter(|&i| !deleted_used[i]).collect();
    let remaining_added: Vec<usize> = (0..added.len()).filter(|&i| !added_used[i]).collect();
    if threshold > 0
        && !remaining_deleted.is_empty()
        && !remaining_added.is_empty()
        && remaining_deleted
            .len()
            .saturating_mul(remaining_added.len())
            <= MAX_SIMILARITY_PAIRS
    {
        let mut old_lines: BTreeMap<usize, Option<Vec<String>>> = BTreeMap::new();
        let mut new_lines: BTreeMap<usize, Option<Vec<String>>> = BTreeMap::new();

        for (di, old_path) in deleted.iter().enumerate() {
            if deleted_used[di] {
                continue;
            }
            old_lines.insert(di, load_text_lines(from, repo_path, old_path));
        }
        for (ai, new_path) in added.iter().enumerate() {
            if added_used[ai] {
                continue;
            }
            new_lines.insert(ai, load_text_lines(to, repo_path, new_path));
        }

        for &di in &remaining_deleted {
            let Some(old) = old_lines.get(&di).and_then(|lines| lines.as_deref()) else {
                continue;
            };
            let mut best: Option<(usize, usize)> = None; // (similarity, added index)
            for &ai in &remaining_added {
                if added_used[ai] {
                    continue;
                }
                let Some(new) = new_lines.get(&ai).and_then(|lines| lines.as_deref()) else {
                    continue;
                };
                let score = similarity_ratio(old, new);
                if score >= threshold && best.is_none_or(|(best_score, _)| score > best_score) {
                    best = Some((score, ai));
                }
            }
            if let Some((_, ai)) = best {
                added_used[ai] = true;
                deleted_used[di] = true;
                renames.insert(added[ai].clone(), deleted[di].clone());
            }
        }
    }

    for (ai, path) in added.into_iter().enumerate() {
        if added_used[ai] {
            changed.modified.push(path);
        } else {
            changed.added.push(path);
        }
    }
    for (di, path) in deleted.into_iter().enumerate() {
        if !deleted_used[di] {
            changed.deleted.push(path);
        }
    }

    changed.modified.sort();
    changed.modified.dedup();
    (changed, renames)
}

/// Read a side's content as text lines, or `None` for binary/invalid UTF-8.
fn load_text_lines(side: &Side, repo_path: &Path, path: &str) -> Option<Vec<String>> {
    let source = side.source(repo_path, path).ok()?;
    if is_binary(&source) {
        return None;
    }
    let text = std::str::from_utf8(&source).ok()?;
    Some(text.split_inclusive('\n').map(str::to_owned).collect())
}

/// Line-similarity percentage: common lines (multiset intersection) relative to
/// the larger file. Mirrors `git diff -M`'s rough scoring.
fn similarity_ratio(old: &[String], new: &[String]) -> usize {
    if old.is_empty() && new.is_empty() {
        return 100;
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for line in old {
        *counts.entry(line.as_str()).or_insert(0) += 1;
    }
    let mut common = 0usize;
    for line in new {
        if let Some(count) = counts.get_mut(line.as_str())
            && *count > 0
        {
            *count -= 1;
            common += 1;
        }
    }
    common * 100 / old.len().max(new.len()).max(1)
}

/// Build a text `FileDiff` by line-diffing old and new content.
fn text_file(
    path: &str,
    old: Option<&[u8]>,
    new: Option<&[u8]>,
    args: &DiffArgs,
    status: FileStatus,
    old_hash: Option<&str>,
    new_hash: Option<&str>,
) -> Result<FileDiff> {
    if old_hash == new_hash {
        return Ok(differ::ops_to_file_diff(
            path,
            &[],
            &[],
            &[],
            args.context,
            old_hash,
            new_hash,
            status,
        ));
    }
    let old_lines = to_lines(old.unwrap_or_default())?;
    let new_lines = to_lines(new.unwrap_or_default())?;

    // With `--ignore-whitespace`, diff normalized lines but keep the original
    // text for rendering. Normalization preserves line indices, so the ops
    // remain valid against `old_lines`/`new_lines`.
    let differ = resolve(effective_algorithm(args.algorithm, path, args.minimal));
    let ops = if args.ignore_whitespace {
        let old_norm: Vec<_> = old_lines.iter().map(|l| normalize_ws(l)).collect();
        let new_norm: Vec<_> = new_lines.iter().map(|l| normalize_ws(l)).collect();
        let old_cmp: Vec<_> = old_norm.iter().map(String::as_str).collect();
        let new_cmp: Vec<_> = new_norm.iter().map(String::as_str).collect();
        differ.diff(&old_cmp, &new_cmp)
    } else {
        differ.diff(&old_lines, &new_lines)
    };

    Ok(crate::diff::differ::ops_to_file_diff(
        path,
        &old_lines,
        &new_lines,
        &ops,
        args.context,
        old_hash,
        new_hash,
        status,
    ))
}

/// Build a binary `FileDiff` with a safe summary (no raw bytes).
fn binary_file(path: &str, old: Option<&[u8]>, new: Option<&[u8]>, status: FileStatus) -> FileDiff {
    let summary = summarize(path, old, new);
    FileDiff {
        path: path.to_string(),
        status,
        old_hash: summary.old_hash.clone(),
        new_hash: summary.new_hash.clone(),
        binary: Some(summary),
        hunks: Vec::new(),
        added_lines: 0,
        deleted_lines: 0,
        semantic: None,
    }
}

/// Include the terminator in the comparison key for every algorithm.
pub(crate) fn to_lines(content: &[u8]) -> Result<Vec<&str>> {
    Ok(std::str::from_utf8(content)?
        .split_inclusive('\n')
        .collect())
}

/// Collapse runs of whitespace to a single space and trim the ends, so
/// `--ignore-whitespace` comparisons treat spacing-only changes as equal.
fn normalize_ws(line: &str) -> String {
    let mut key = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.ends_with('\n') {
        key.push('\n');
    }
    key
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects;

    #[test]
    fn to_lines_handles_trailing_newline_and_empty() {
        assert!(to_lines(b"").unwrap().is_empty());
        assert_eq!(to_lines(b"a\nb\n").unwrap(), vec!["a\n", "b\n"]);
        assert_eq!(to_lines(b"a\nb").unwrap(), vec!["a\n", "b"]);
        assert_eq!(to_lines(b"a\n\nb").unwrap(), vec!["a\n", "\n", "b"]);
    }

    #[test]
    fn similarity_ratio_scores_common_lines() {
        let old: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        let same: Vec<String> = old.clone();
        let half: Vec<String> = ["a", "b", "x"].iter().map(|s| s.to_string()).collect();
        let none: Vec<String> = ["x", "y", "z"].iter().map(|s| s.to_string()).collect();

        assert_eq!(similarity_ratio(&old, &same), 100);
        assert_eq!(similarity_ratio(&old, &half), 66);
        assert_eq!(similarity_ratio(&old, &none), 0);
        assert_eq!(similarity_ratio(&[], &[]), 100);
    }

    fn rename_args(threshold: u8) -> DiffArgs {
        DiffArgs {
            from: None,
            to: None,
            cached: false,
            pathspec: Vec::new(),
            algorithm: DiffAlgorithm::Myers,
            context: 3,
            find_renames: true,
            rename_similarity: threshold,
            minimal: false,
            ignore_whitespace: false,
            semantic: false,
            format: DiffFormat::Unified,
            color: ColorChoice::Never,
        }
    }

    fn worktree(root: &Path, files: &[(&str, &str)]) -> Side {
        Side::Worktree {
            files: files
                .iter()
                .map(|(path, body)| {
                    std::fs::write(root.join(path), body).unwrap();
                    ((*path).to_string(), objects::hash_bytes(body.as_bytes()))
                })
                .collect(),
        }
    }

    #[test]
    fn lazy_worktree_reads_detect_changes_and_pair_duplicate_hashes_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join(".rusty");
        let old = worktree(dir.path(), &[("a", "x"), ("b", "x")]);
        let new = worktree(dir.path(), &[("c", "x"), ("d", "x")]);
        let changed = diff_object_sides(&old, &new, &|_| true);
        let (_, pairs) = apply_renames(&rename_args(50), &repo, &old, &new, changed);
        assert_eq!(pairs["c"], "a");
        assert_eq!(pairs["d"], "b");
        std::fs::write(dir.path().join("d"), "y").unwrap();
        assert!(
            new.source(&repo, "d")
                .unwrap_err()
                .to_string()
                .contains("changed during diff")
        );
    }

    #[test]
    fn similarity_rename_pairs_edited_file() {
        let dir = tempfile::tempdir().unwrap();
        let from = worktree(
            dir.path(),
            &[("old.rs", "fn a() {}\nfn b() {}\nfn c() {}\n")],
        );
        let to = worktree(
            dir.path(),
            &[("new.rs", "fn a() {}\nfn b() {}\nfn C() {}\n")],
        );
        let changed = ChangedPaths {
            added: vec!["new.rs".to_string()],
            modified: Vec::new(),
            deleted: vec!["old.rs".to_string()],
        };

        let (changed, renames) = apply_renames(
            &rename_args(50),
            &dir.path().join(".rusty"),
            &from,
            &to,
            changed,
        );

        assert_eq!(renames.get("new.rs").map(String::as_str), Some("old.rs"));
        assert!(changed.added.is_empty());
        assert!(changed.deleted.is_empty());
        assert_eq!(changed.modified, vec!["new.rs".to_string()]);
    }

    #[test]
    fn similarity_rename_respects_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let from = worktree(dir.path(), &[("old.rs", "one\ntwo\nthree\nfour\n")]);
        let to = worktree(dir.path(), &[("new.rs", "alpha\nbeta\ngamma\ndelta\n")]);
        let changed = ChangedPaths {
            added: vec!["new.rs".to_string()],
            modified: Vec::new(),
            deleted: vec!["old.rs".to_string()],
        };

        let (changed, renames) = apply_renames(
            &rename_args(50),
            &dir.path().join(".rusty"),
            &from,
            &to,
            changed,
        );

        assert!(renames.is_empty());
        assert_eq!(changed.added, vec!["new.rs".to_string()]);
        assert_eq!(changed.deleted, vec!["old.rs".to_string()]);
    }
}
