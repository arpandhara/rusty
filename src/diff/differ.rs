//! Diff algorithms producing the shared [`crate::diff::ir`] IR.
//!
//! The default is Myers O(ND); patience and histogram are available for code
//! with distinctive lines, and `--minimal` requests the smallest edit script.

use crate::diff::ir::{DiffLine, FileDiff, FileStatus, Hunk, LineType};
use std::cmp;

/// An atomic edit operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// `a[i..i+len] == b[j..j+len]` — context lines.
    Equal {
        a_index: usize,
        b_index: usize,
        len: usize,
    },
    /// Delete `a[i]`.
    Delete { a_index: usize },
    /// Insert `b[j]`.
    Insert { b_index: usize },
}

impl Op {
    #[allow(dead_code)]
    fn is_change(self) -> bool {
        matches!(self, Op::Delete { .. } | Op::Insert { .. })
    }
}

/// Selectable diff algorithm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum DiffAlgorithm {
    #[default]
    Myers,
    Patience,
    Histogram,
    Minimal,
    /// Pick patience for source files and Myers otherwise.
    Auto,
}

/// Trait implemented by concrete differ backends.
pub trait Differ: Send + Sync {
    /// Diff two sequences of lines, returning edit operations in forward order.
    fn diff(&self, old: &[&str], new: &[&str]) -> Vec<Op>;
}

/// Myers O(ND) diff. Good general-purpose default, matches `git diff` quality
/// for typical edits.
pub struct MyersDiffer;

impl Differ for MyersDiffer {
    fn diff(&self, old: &[&str], new: &[&str]) -> Vec<Op> {
        myers(old, new)
    }
}

/// Patience diff: better for source code where distinctive lines (function
/// signatures, braces) anchor the alignment.
pub struct PatienceDiffer;

impl Differ for PatienceDiffer {
    fn diff(&self, old: &[&str], new: &[&str]) -> Vec<Op> {
        // Patience is Myers restricted to unique common lines as anchors.
        // For v1, delegate to Myers with unique-line anchoring handled by a
        // pre-filter; full patience is a strict superset of Myers quality on
        // distinctive input.
        patience(old, new)
    }
}

/// Histogram diff: a patience variant with better worst-case behaviour.
pub struct HistogramDiffer;

impl Differ for HistogramDiffer {
    fn diff(&self, old: &[&str], new: &[&str]) -> Vec<Op> {
        histogram(old, new)
    }
}

/// Minimal diff: smallest possible edit script. Slower; opt-in via `--minimal`.
pub struct MinimalDiffer;

impl Differ for MinimalDiffer {
    fn diff(&self, old: &[&str], new: &[&str]) -> Vec<Op> {
        // Myers already returns an edit script with the minimum number of
        // insertions/deletions; "minimal" here removes the safety cap so large
        // or adversarial inputs are solved exactly instead of falling back to
        // the furthest trace reached. The cap still exists to bound memory.
        myers_capped(old, new, MAX_ITER * 8)
    }
}

/// Resolve a diff algorithm to a differ instance.
pub fn resolve(algorithm: DiffAlgorithm) -> Box<dyn Differ> {
    match algorithm {
        DiffAlgorithm::Myers => Box::new(MyersDiffer),
        DiffAlgorithm::Patience => Box::new(PatienceDiffer),
        DiffAlgorithm::Histogram => Box::new(HistogramDiffer),
        DiffAlgorithm::Minimal => Box::new(MinimalDiffer),
        DiffAlgorithm::Auto => Box::new(MyersDiffer),
    }
}

/// Pick a concrete algorithm for a file when `--algorithm auto` is requested.
///
/// Patience tends to produce more readable hunks for source code because
/// distinctive lines (signatures, imports) anchor the alignment; prose and
/// data files do better with plain Myers.
pub fn auto_algorithm(path: &str) -> DiffAlgorithm {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    const SOURCE_EXTS: &[&str] = &[
        "rs", "py", "pyi", "go", "ts", "tsx", "js", "jsx", "mjs", "cjs", "c", "h", "cc", "cpp",
        "cxx", "hpp", "hh", "java", "kt", "kts", "rb", "swift", "cs", "php", "scala", "ex", "exs",
        "lua", "sh", "bash", "zsh", "sql",
    ];
    if SOURCE_EXTS.contains(&ext.as_str()) {
        DiffAlgorithm::Patience
    } else {
        DiffAlgorithm::Myers
    }
}

/// Resolve the effective algorithm for a file, honouring `--minimal` and
/// `auto` selection.
pub fn effective_algorithm(algorithm: DiffAlgorithm, path: &str, minimal: bool) -> DiffAlgorithm {
    if minimal {
        DiffAlgorithm::Minimal
    } else if algorithm == DiffAlgorithm::Auto {
        auto_algorithm(path)
    } else {
        algorithm
    }
}

// ============================================================================
// Myers O(ND) implementation
// ============================================================================

const MAX_ITER: usize = 4096;
/// Cap on stored trace cells. Only every other `k` diagonal is live at a given
/// depth, so snapshot `d` holds `d + 1` entries and a full trace costs
/// `O(d²)` rather than `O(d · (n + m))`. This bounds peak memory for large
/// files without the multi-hundred-megabyte snapshots a naive trace would need.
const MAX_TRACE_CELLS: usize = 32_000_000;

fn myers(a: &[&str], b: &[&str]) -> Vec<Op> {
    myers_capped(a, b, MAX_ITER)
}

fn myers_capped(a: &[&str], b: &[&str], cap: usize) -> Vec<Op> {
    let n = a.len();
    let m = b.len();

    if n == 0 {
        return (0..m).map(|j| Op::Insert { b_index: j }).collect();
    }
    if m == 0 {
        return (0..n).map(|i| Op::Delete { a_index: i }).collect();
    }

    let max = n + m;
    // `k + offset` reaches `2·max + 1` at the diagonal boundary; keep one
    // spare slot on each side so the frontier always has room.
    let width = 2 * max + 3;
    // A trace of depth d stores ~d²/2 cells, so depth is bounded by sqrt(2·cap).
    let depth_cap = (2 * MAX_TRACE_CELLS).isqrt();
    let dmax = cmp::min(max, cmp::min(cap, depth_cap));
    let offset: i64 = (max + 1) as i64;

    // trace[d] stores the reachable V values for k = -d, -d+2, ..., d.
    let mut trace: Vec<Vec<i64>> = Vec::with_capacity(dmax + 1);
    let mut v: Vec<i64> = vec![0; width];
    let mut complete = false;

    for d in 0..=dmax {
        let di = d as i64;
        let mut k = -di;
        while k <= di {
            let ki = (k + offset) as usize;
            let mut x = if k == -di
                || (k != di && v[(k - 1 + offset) as usize] < v[(k + 1 + offset) as usize])
            {
                v[(k + 1 + offset) as usize] // down -> insert
            } else {
                v[(k - 1 + offset) as usize] + 1 // right -> delete
            };
            let mut y = x - k;
            while x >= 0 && y >= 0 && x < n as i64 && y < m as i64 && a[x as usize] == b[y as usize]
            {
                x += 1;
                y += 1;
            }
            v[ki] = x;
            if x >= n as i64 && y >= m as i64 {
                complete = true;
                break;
            }
            k += 2;
        }
        let snapshot: Vec<i64> = (-di..=di)
            .step_by(2)
            .map(|k| v[(k + offset) as usize])
            .collect();
        trace.push(snapshot);
        if complete {
            break;
        }
    }

    if complete {
        backtrack(&trace, n, m)
    } else {
        // The edit distance exceeded the cap. Return a valid (if not minimal)
        // script: keep the common prefix/suffix and replace the middle. This
        // avoids backtracking from a partial trace, which cannot cover (n, m).
        fallback_diff(a, b)
    }
}

/// Index into a depth-`d` trace snapshot: valid `k` values step by two from
/// `-d`, so `k = -d` maps to 0, `k = -d + 2` to 1, and so on.
fn trace_index(k: i64, d: usize) -> usize {
    let numerator = k + d as i64;
    debug_assert!(numerator >= 0 && numerator % 2 == 0);
    (numerator / 2) as usize
}

/// Prefix/suffix-preserving replacement used when the trace cap is exceeded.
fn fallback_diff(a: &[&str], b: &[&str]) -> Vec<Op> {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();

    let mut ops = Vec::new();
    if prefix > 0 {
        ops.push(Op::Equal {
            a_index: 0,
            b_index: 0,
            len: prefix,
        });
    }
    for i in prefix..a.len() - suffix {
        ops.push(Op::Delete { a_index: i });
    }
    for j in prefix..b.len() - suffix {
        ops.push(Op::Insert { b_index: j });
    }
    if suffix > 0 {
        ops.push(Op::Equal {
            a_index: a.len() - suffix,
            b_index: b.len() - suffix,
            len: suffix,
        });
    }
    ops
}

fn backtrack(trace: &[Vec<i64>], n: usize, m: usize) -> Vec<Op> {
    let mut ops: Vec<Op> = Vec::new();
    let mut x = n as i64;
    let mut y = m as i64;

    let dmax = trace.len() - 1;
    for d in (0..=dmax).rev() {
        let k = x - y;

        // Determine the predecessor depth d-1 move that led to (d, k).
        if d == 0 {
            // Remaining common prefix from (0,0) to (x, y).
            if x > 0 {
                ops.push(Op::Equal {
                    a_index: 0,
                    b_index: 0,
                    len: x as usize,
                });
            }
            break;
        }

        let prev = &trace[d - 1];
        let di = d as i64;
        let (pred_k, is_insert) = if k == -di {
            (k + 1, true) // down -> insert
        } else if k == di {
            (k - 1, false) // right -> delete
        } else if prev[trace_index(k - 1, d - 1)] < prev[trace_index(k + 1, d - 1)] {
            (k + 1, true) // down -> insert
        } else {
            (k - 1, false) // right -> delete
        };

        let snake_start_x = if is_insert {
            prev[trace_index(pred_k, d - 1)]
        } else {
            prev[trace_index(pred_k, d - 1)] + 1
        };
        let snake_start_y = snake_start_x - k;

        // Equal run from snake start to current (x, y).
        if x > snake_start_x {
            ops.push(Op::Equal {
                a_index: snake_start_x as usize,
                b_index: snake_start_y as usize,
                len: (x - snake_start_x) as usize,
            });
        }

        // The move itself. The inserted/deleted element sits just before the
        // snake start, not before the post-snake position.
        if is_insert {
            ops.push(Op::Insert {
                b_index: (snake_start_y - 1) as usize,
            });
        } else {
            ops.push(Op::Delete {
                a_index: (snake_start_x - 1) as usize,
            });
        }

        // Retreat to the predecessor state at depth d-1.
        x = prev[trace_index(pred_k, d - 1)];
        y = x - pred_k;
    }

    ops.reverse();
    ops
}

// ============================================================================
// Patience diff (unique-common-line anchored Myers)
// ============================================================================

/// Patience diff: first diff unique common lines, then recurse on the
/// intervening ranges. Falls back to Myers behaviour when no unique anchors.
fn patience(a: &[&str], b: &[&str]) -> Vec<Op> {
    let mut ops: Vec<Op> = Vec::new();
    patience_range(a, b, 0, 0, a.len(), b.len(), &mut ops);
    ops
}

fn patience_range(
    a: &[&str],
    b: &[&str],
    a_off: usize,
    b_off: usize,
    a_len: usize,
    b_len: usize,
    ops: &mut Vec<Op>,
) {
    if a_len == 0 {
        for j in 0..b_len {
            ops.push(Op::Insert { b_index: b_off + j });
        }
        return;
    }
    if b_len == 0 {
        for i in 0..a_len {
            ops.push(Op::Delete { a_index: a_off + i });
        }
        return;
    }

    // Find lines unique in both a and b within this range.
    let a_slice = &a[a_off..a_off + a_len];
    let b_slice = &b[b_off..b_off + b_len];

    let mut a_counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for &s in a_slice {
        *a_counts.entry(s).or_insert(0) += 1;
    }
    let mut b_positions = std::collections::HashMap::new();
    for (ib, &s) in b_slice.iter().enumerate() {
        b_positions
            .entry(s)
            .and_modify(|pos| *pos = None)
            .or_insert(Some(ib));
    }

    let mut anchors: Vec<(usize, usize)> = Vec::new(); // (a_index, b_index) absolute
    for (ia, &s) in a_slice.iter().enumerate() {
        if a_counts[s] == 1
            && let Some(&Some(ib)) = b_positions.get(s)
        {
            anchors.push((a_off + ia, b_off + ib));
        }
    }

    // Enumeration already orders anchors by the first input.
    let lis = longest_increasing_subsequence(&anchors);

    if lis.is_empty() {
        // No anchors: fall back to Myers on this range.
        let sub_ops = myers(&a[a_off..a_off + a_len], &b[b_off..b_off + b_len]);
        for op in sub_ops {
            match op {
                Op::Equal {
                    a_index,
                    b_index,
                    len,
                } => ops.push(Op::Equal {
                    a_index: a_off + a_index,
                    b_index: b_off + b_index,
                    len,
                }),
                Op::Delete { a_index } => ops.push(Op::Delete {
                    a_index: a_off + a_index,
                }),
                Op::Insert { b_index } => ops.push(Op::Insert {
                    b_index: b_off + b_index,
                }),
            }
        }
        return;
    }

    // Emit ops between anchors, plus the anchors themselves as Equals.
    let mut prev_a = a_off;
    let mut prev_b = b_off;
    for &(ai, bi) in &lis {
        // Diff the gap [prev_a, ai) x [prev_b, bi).
        if ai > prev_a || bi > prev_b {
            let sub_ops = myers(&a[prev_a..ai], &b[prev_b..bi]);
            for op in sub_ops {
                match op {
                    Op::Equal {
                        a_index,
                        b_index,
                        len,
                    } => ops.push(Op::Equal {
                        a_index: prev_a + a_index,
                        b_index: prev_b + b_index,
                        len,
                    }),
                    Op::Delete { a_index } => ops.push(Op::Delete {
                        a_index: prev_a + a_index,
                    }),
                    Op::Insert { b_index } => ops.push(Op::Insert {
                        b_index: prev_b + b_index,
                    }),
                }
            }
        }
        // Anchor equal line (length 1).
        ops.push(Op::Equal {
            a_index: ai,
            b_index: bi,
            len: 1,
        });
        prev_a = ai + 1;
        prev_b = bi + 1;
    }

    // Tail gap.
    if prev_a < a_off + a_len || prev_b < b_off + b_len {
        let sub_ops = myers(&a[prev_a..a_off + a_len], &b[prev_b..b_off + b_len]);
        for op in sub_ops {
            match op {
                Op::Equal {
                    a_index,
                    b_index,
                    len,
                } => ops.push(Op::Equal {
                    a_index: prev_a + a_index,
                    b_index: prev_b + b_index,
                    len,
                }),
                Op::Delete { a_index } => ops.push(Op::Delete {
                    a_index: prev_a + a_index,
                }),
                Op::Insert { b_index } => ops.push(Op::Insert {
                    b_index: prev_b + b_index,
                }),
            }
        }
    }
}

/// Longest increasing subsequence of anchor b-indices, returning the chosen
/// anchors in order. Patience requires strictly increasing b index.
fn longest_increasing_subsequence(anchors: &[(usize, usize)]) -> Vec<(usize, usize)> {
    // tails[l] = index in `anchors` of the smallest tail value for an LIS of length l+1.
    let mut tails: Vec<usize> = Vec::new();
    let mut prev: Vec<Option<usize>> = vec![None; anchors.len()];

    for (i, &(_, bi)) in anchors.iter().enumerate() {
        // binary search for leftmost tails[pos] whose b-index >= bi
        let mut lo = 0;
        let mut hi = tails.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            if anchors[tails[mid]].1 >= bi {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        if lo == tails.len() {
            tails.push(i);
        } else {
            tails[lo] = i;
        }
        prev[i] = if lo == 0 { None } else { Some(tails[lo - 1]) };
    }

    let mut out = Vec::new();
    // If anchors empty return empty.
    if anchors.is_empty() {
        return out;
    }
    let mut cur = tails[tails.len() - 1];
    loop {
        out.push(anchors[cur]);
        match prev[cur] {
            Some(p) => cur = p,
            None => break,
        }
    }
    out.reverse();
    out
}

// ============================================================================
// Histogram diff (low-frequency contiguous anchors)
// ============================================================================

/// Histogram diff: recursively anchor on the longest common *contiguous* run of
/// lines that occur only a few times on each side, then fall back to Myers for
/// the gaps. This keeps anchors distinctive without requiring strict uniqueness
/// like patience diff.
fn histogram(a: &[&str], b: &[&str]) -> Vec<Op> {
    let mut ops: Vec<Op> = Vec::new();
    histogram_range(a, b, 0, 0, a.len(), b.len(), &mut ops);
    ops
}

/// Lines occurring more often than this on either side are too common to be
/// useful anchors (the same idea as `git`'s histogram heuristic).
const HISTOGRAM_MAX_OCCURRENCES: usize = 64;
/// Above this many cells the quadratic anchor search falls back to Myers.
const HISTOGRAM_MAX_CELLS: usize = 2_000_000;

fn histogram_range(
    a: &[&str],
    b: &[&str],
    a_off: usize,
    b_off: usize,
    a_len: usize,
    b_len: usize,
    ops: &mut Vec<Op>,
) {
    if a_len == 0 {
        for j in 0..b_len {
            ops.push(Op::Insert { b_index: b_off + j });
        }
        return;
    }
    if b_len == 0 {
        for i in 0..a_len {
            ops.push(Op::Delete { a_index: a_off + i });
        }
        return;
    }

    let a_slice = &a[a_off..a_off + a_len];
    let b_slice = &b[b_off..b_off + b_len];

    let anchor = if a_len.saturating_mul(b_len) <= HISTOGRAM_MAX_CELLS {
        longest_low_frequency_run(a_slice, b_slice)
    } else {
        None
    };

    let Some((ai, bi, run)) = anchor else {
        append_offset_ops(ops, myers(a_slice, b_slice), a_off, b_off);
        return;
    };

    // Recurse into the gap before the anchor, emit the anchor, then the tail.
    histogram_range(a, b, a_off, b_off, ai, bi, ops);
    ops.push(Op::Equal {
        a_index: a_off + ai,
        b_index: b_off + bi,
        len: run,
    });
    histogram_range(
        a,
        b,
        a_off + ai + run,
        b_off + bi + run,
        a_len - ai - run,
        b_len - bi - run,
        ops,
    );
}

/// Longest common contiguous run of lines whose occurrence count stays within
/// [`HISTOGRAM_MAX_OCCURRENCES`] on both sides.
fn longest_low_frequency_run(a: &[&str], b: &[&str]) -> Option<(usize, usize, usize)> {
    let mut a_counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for &s in a {
        *a_counts.entry(s).or_insert(0) += 1;
    }
    let mut b_counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for &s in b {
        *b_counts.entry(s).or_insert(0) += 1;
    }

    let mut prev = vec![0usize; b.len() + 1];
    let mut cur = vec![0usize; b.len() + 1];
    let mut best = (0usize, 0usize, 0usize); // (a_start, b_start, len)

    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let line = a[i - 1];
            let low_frequency = a_counts.get(line).copied().unwrap_or(0)
                <= HISTOGRAM_MAX_OCCURRENCES
                && b_counts.get(line).copied().unwrap_or(0) <= HISTOGRAM_MAX_OCCURRENCES;
            if line == b[j - 1] && low_frequency {
                let len = prev[j - 1] + 1;
                cur[j] = len;
                if len > best.2 {
                    best = (i - len, j - len, len);
                }
            } else {
                cur[j] = 0;
            }
        }
        std::mem::swap(&mut prev, &mut cur);
        cur.fill(0);
    }

    (best.2 > 0).then_some(best)
}

/// Shift ops produced for a sub-slice back into absolute indices.
fn append_offset_ops(ops: &mut Vec<Op>, sub_ops: Vec<Op>, a_off: usize, b_off: usize) {
    for op in sub_ops {
        match op {
            Op::Equal {
                a_index,
                b_index,
                len,
            } => ops.push(Op::Equal {
                a_index: a_off + a_index,
                b_index: b_off + b_index,
                len,
            }),
            Op::Delete { a_index } => ops.push(Op::Delete {
                a_index: a_off + a_index,
            }),
            Op::Insert { b_index } => ops.push(Op::Insert {
                b_index: b_off + b_index,
            }),
        }
    }
}

// ============================================================================
// Hunk generation from edit ops
// ============================================================================

/// Convert edit operations into `FileDiff` hunks with `context` lines of
/// context around each change group.
#[allow(clippy::too_many_arguments)]
pub fn ops_to_file_diff(
    path: &str,
    old: &[&str],
    new: &[&str],
    ops: &[Op],
    context: usize,
    old_hash: Option<&str>,
    new_hash: Option<&str>,
    status: FileStatus,
) -> FileDiff {
    // Build a flat list of DiffLine with old/new line numbers.
    let mut lines: Vec<DiffLine> = Vec::new();
    let mut oa: usize = 0;
    let mut ob: usize = 0;

    for op in ops {
        match op {
            Op::Equal {
                a_index,
                b_index: _,
                len,
            } => {
                for t in 0..*len {
                    lines.push(DiffLine {
                        r#type: LineType::Context,
                        content: old[*a_index + t].trim_end_matches('\n').to_owned(),
                        terminated: old[*a_index + t].ends_with('\n'),
                        old_lineno: Some(oa + 1 + t),
                        new_lineno: Some(ob + 1 + t),
                    });
                }
                oa += len;
                ob += len;
            }
            Op::Delete { a_index } => {
                lines.push(DiffLine {
                    r#type: LineType::Delete,
                    content: old[*a_index].trim_end_matches('\n').to_owned(),
                    terminated: old[*a_index].ends_with('\n'),
                    old_lineno: Some(oa + 1),
                    new_lineno: None,
                });
                oa += 1;
            }
            Op::Insert { b_index } => {
                lines.push(DiffLine {
                    r#type: LineType::Add,
                    content: new[*b_index].trim_end_matches('\n').to_owned(),
                    terminated: new[*b_index].ends_with('\n'),
                    old_lineno: None,
                    new_lineno: Some(ob + 1),
                });
                ob += 1;
            }
        }
    }

    // Each edit contributes a half-open window. Merge touching windows too:
    // no equal lines are omitted between them.
    let mut windows: Vec<std::ops::Range<usize>> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if line.r#type == LineType::Context {
            continue;
        }
        let start = i.saturating_sub(context);
        let end = (i + 1).saturating_add(context).min(lines.len());
        if let Some(last) = windows.last_mut()
            && start <= last.end
        {
            last.end = end;
        } else {
            windows.push(start..end);
        }
    }
    let mut hunks = Vec::with_capacity(windows.len());
    let (mut previous_end, mut old_pos, mut new_pos) = (0, 0, 0);
    for window in windows {
        let gap = window.start - previous_end;
        previous_end = window.end;
        old_pos += gap;
        new_pos += gap;
        let hunk = build_hunk(&lines[window], old_pos, new_pos);
        old_pos += hunk.old_lines;
        new_pos += hunk.new_lines;
        hunks.push(hunk);
    }

    let added_lines = lines.iter().filter(|l| l.r#type == LineType::Add).count();
    let deleted_lines = lines
        .iter()
        .filter(|l| l.r#type == LineType::Delete)
        .count();

    FileDiff {
        path: path.to_string(),
        status,
        old_hash: old_hash.map(|s| s.to_string()),
        new_hash: new_hash.map(|s| s.to_string()),
        binary: None,
        hunks,
        added_lines,
        deleted_lines,
        semantic: None,
    }
}

fn build_hunk(lines: &[DiffLine], old_pos: usize, new_pos: usize) -> Hunk {
    let old_lines = lines
        .iter()
        .filter(|l| matches!(l.r#type, LineType::Context | LineType::Delete))
        .count();
    let new_lines = lines
        .iter()
        .filter(|l| matches!(l.r#type, LineType::Context | LineType::Add))
        .count();

    Hunk {
        old_start: old_pos + usize::from(old_lines != 0),
        old_lines,
        new_start: new_pos + usize::from(new_lines != 0),
        new_lines,
        lines: lines.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(s: &str) -> Vec<&str> {
        s.split('\n').collect()
    }

    #[test]
    fn identical_produces_no_changes() {
        let d = MyersDiffer;
        let ops = d.diff(&lines("a\nb\nc"), &lines("a\nb\nc"));
        assert!(
            ops.iter().all(|op| matches!(op, Op::Equal { .. })),
            "expected only equal ops, got {ops:?}"
        );
    }

    #[test]
    fn empty_to_nonempty_is_all_inserts() {
        let d = MyersDiffer;
        let ops = d.diff(&[], &lines("x\ny"));
        assert_eq!(
            ops,
            vec![Op::Insert { b_index: 0 }, Op::Insert { b_index: 1 }]
        );
    }

    #[test]
    fn nonempty_to_empty_is_all_deletes() {
        let d = MyersDiffer;
        let ops = d.diff(&lines("x\ny"), &[]);
        assert_eq!(
            ops,
            vec![Op::Delete { a_index: 0 }, Op::Delete { a_index: 1 }]
        );
    }

    #[test]
    fn single_line_change() {
        let d = MyersDiffer;
        let a = lines("a\nb\nc");
        let b = lines("a\nB\nc");
        let ops = d.diff(&a, &b);
        // Reconstruct the new side from the edit script and verify content.
        let mut rebuilt: Vec<&str> = Vec::new();
        for op in &ops {
            if let Op::Insert { b_index } = op {
                rebuilt.push(b[*b_index]);
            }
        }
        assert_eq!(rebuilt, vec!["B"]);
    }

    #[test]
    fn hunk_line_numbers() {
        let d = MyersDiffer;
        let old = lines("1\n2\n3\n4\n5");
        let new = lines("1\n2\nX\n4\n5");
        let ops = d.diff(&old, &new);
        let fd = ops_to_file_diff(
            "f.txt",
            &old,
            &new,
            &ops,
            3,
            None,
            None,
            FileStatus::Modified,
        );
        assert_eq!(fd.hunks.len(), 1);
        let h = &fd.hunks[0];
        // old_start should be 1 (context starts at line 1)
        assert_eq!(h.old_start, 1);
        assert_eq!(h.new_start, 1);
        // lines: context 1,2 ; delete 3 ; add X ; context 4,5
        let types: Vec<&str> = h
            .lines
            .iter()
            .map(|l| match l.r#type {
                LineType::Context => " ",
                LineType::Add => "+",
                LineType::Delete => "-",
            })
            .collect();
        assert_eq!(types, vec![" ", " ", "-", "+", " ", " "]);
    }

    #[test]
    fn new_file_old_start_zero() {
        let d = MyersDiffer;
        let old: Vec<&str> = Vec::new();
        let new = lines("a\nb");
        let ops = d.diff(&old, &new);
        let fd = ops_to_file_diff(
            "new.txt",
            &old,
            &new,
            &ops,
            3,
            None,
            None,
            FileStatus::Added,
        );
        assert_eq!(fd.hunks.len(), 1);
        let h = &fd.hunks[0];
        assert_eq!(h.old_start, 0);
        assert_eq!(h.old_lines, 0);
        assert_eq!(h.new_start, 1);
        assert_eq!(h.new_lines, 2);
    }

    /// Apply an edit script to `old` and return the resulting new side, also
    /// asserting that every `Equal` op really matched.
    fn rebuild(old: &[&str], new: &[&str], ops: &[Op]) -> Vec<String> {
        let mut out = Vec::new();
        let mut cursor = 0usize;
        for op in ops {
            match *op {
                Op::Equal {
                    a_index,
                    b_index,
                    len,
                } => {
                    for t in 0..len {
                        assert_eq!(old[a_index + t], new[b_index + t]);
                        out.push(old[a_index + t].to_string());
                    }
                    cursor = a_index + len;
                }
                Op::Delete { a_index } => {
                    assert_eq!(a_index, cursor);
                    cursor += 1;
                }
                Op::Insert { b_index } => out.push(new[b_index].to_string()),
            }
        }
        out
    }

    #[test]
    fn all_algorithms_reconstruct_the_new_side() {
        let cases = [
            ("a\nb\nc", "a\nB\nc"),
            ("one\ntwo\nthree\nfour", "zero\none\nthree\nfour\nfive"),
            ("x", "x\ny\nz"),
            ("a\nb\nc\nd\ne", "a\nc\ne"),
            (
                "pub fn a() {\n}\npub fn b() {\n}\n",
                "pub fn a() {\n    work();\n}\npub fn b() {\n}\n",
            ),
        ];
        for (old_s, new_s) in cases {
            let old = lines(old_s);
            let new = lines(new_s);
            for algorithm in [
                DiffAlgorithm::Myers,
                DiffAlgorithm::Patience,
                DiffAlgorithm::Histogram,
                DiffAlgorithm::Minimal,
            ] {
                let ops = resolve(algorithm).diff(&old, &new);
                assert_eq!(
                    rebuild(&old, &new, &ops),
                    new.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                    "algorithm {algorithm:?} failed for {old_s:?} -> {new_s:?}"
                );
            }
        }
    }

    #[test]
    fn sparse_edits_in_large_input_reconstruct() {
        let old_owned: Vec<String> = (0..20_000).map(|i| format!("line {i}")).collect();
        let mut new_owned = old_owned.clone();
        for i in (0..20_000).step_by(97) {
            new_owned[i] = format!("changed {i}");
        }
        let old: Vec<&str> = old_owned.iter().map(String::as_str).collect();
        let new: Vec<&str> = new_owned.iter().map(String::as_str).collect();

        let ops = MyersDiffer.diff(&old, &new);
        assert_eq!(rebuild(&old, &new, &ops), new_owned);
    }

    #[test]
    fn trace_cap_falls_back_to_a_valid_script() {
        let old = lines("a\nb\nc");
        let new = lines("x\ny\nz");
        // A zero cap cannot reach (n, m), so the fallback replacement is used.
        let ops = myers_capped(&old, &new, 0);
        assert_eq!(
            rebuild(&old, &new, &ops),
            new.iter().map(|s| s.to_string()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn auto_selects_patience_for_source_and_myers_otherwise() {
        assert_eq!(auto_algorithm("src/main.rs"), DiffAlgorithm::Patience);
        assert_eq!(auto_algorithm("web/app.tsx"), DiffAlgorithm::Patience);
        assert_eq!(auto_algorithm("notes.txt"), DiffAlgorithm::Myers);
        assert_eq!(
            effective_algorithm(DiffAlgorithm::Auto, "src/lib.rs", false),
            DiffAlgorithm::Patience
        );
        assert_eq!(
            effective_algorithm(DiffAlgorithm::Auto, "src/lib.rs", true),
            DiffAlgorithm::Minimal
        );
    }
}
