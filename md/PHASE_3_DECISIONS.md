# Rusty Phase 3 — diff and MCP correctness

**Baseline:** `testing` at `5f90b70` · **Date:** 2026-12-21 · **Scope:** the six Phase 3 goals in [audit §14](audit.md#14-recommended-implementation-roadmap), excluding `src/tui/`.

The finding IDs below refer to the historical audit at `dcff087`. The implementation builds on the [Phase 2 snapshot and read-only query model](PHASE_2_DECISIONS.md). User-facing migration notes are in [Comparing changes](../README.md#comparing-changes) and the [MCP guide](../README.md#mcp-guide).

## 1. Use the same ignore rules as status

**Context (P1-21, P2-16).** The private worktree walker read ignored files and could print their contents. Simply pruning ignored directories would incorrectly report already-tracked files as deleted.

**Decision.** `src/diff/changeset.rs` uses `IgnoreConfig` and `IgnoreEngine::discover` for untracked paths. It adds paths from HEAD and the index separately, including tracked files inside pruned directories. Missing files remain absent, and unsafe paths and unexpected I/O errors propagate. Worktree diffs still include non-ignored untracked files. Object-only comparisons use the selected snapshots independently of local ignore rules.

Literal pathspecs select a file or a whole directory component. Quoted globs use `/` as the separator: `src/*.rs` selects one level and `src/**/*.rs` includes nested files. Either side of a detected rename can match. Filtering the final changes preserves rename pairing across a directory boundary. Streaming worktree hashes, lazy file contents and algorithm optimizations belong to Phase 4 (P2-19–21).

**Evidence.** `ignored_directories_still_include_tracked_files_and_globs_respect_components` checks a modified tracked file under an ignored directory, an ignored sibling and nested secret, a visible untracked file and a similarly prefixed directory.

## 2. Preserve bytes and line endings

**Context (P1-22, P1-24, P2-17–18, P2-23).** Invalid UTF-8 could turn into empty text. Splitting away the last LF erased real edits. A binary summary replaced the file operation, and its renderer discarded write failures.

**Decision.** The binary check covers both complete buffers, including NUL beyond 8 KiB. Binary files keep their actual operation, sizes and hashes. Both text renderers use the same fallible summary writer. Rename similarity accepts `0..=100`; zero disables similarity matching while preserving exact pairs.

`diff` and `stash show --patch` use inclusive LF splitting. The differ sees the terminator even during whitespace normalization. The IR stores LF separately from the original line body; CR in CRLF stays in the body. Unified output writes those bytes and adds the conventional `\ No newline at end of file` marker. An existing zero-byte file has its own hash; an absent side has none.

**Compatibility.** Diff JSON is now schema **2** because `status` no longer substitutes `"Binary"` for an operation. Consumers should inspect `binary` for the summary, `status` for the operation and `hunks[].lines[].terminated` for LF. This version is independent of graph storage, MCP and benchmark schemas.

**Evidence.** `invalid_utf8_and_late_nul_keep_binary_operations` covers a rename, deletion and addition. The patch round trip in decision 3 includes a file changed only by its final LF.

## 3. Build non-overlapping hunks and display Unicode safely

**Context (P1-23, P1-25–26).** Context windows could overlap, and a zero-length hunk side could start at zero in the middle of a file. A byte offset used for truncation could split a Unicode scalar.

**Decision.** `src/diff/differ.rs` merges touching or overlapping half-open edit windows before constructing hunks. It advances both source cursors across equal gaps, then advances each by its own hunk count. Nonempty ranges are one-based; empty ranges name the preceding line. Context arithmetic saturates. The side-by-side renderer measures display cells, expands tabs and cuts only between grapheme clusters, reserving room for the ellipsis.

**Evidence.** `unified_patches_apply_with_touching_context_zero_ranges_and_missing_lf` sends actual CLI output to `git apply --unidiff-zero` at context sizes 0, 2, 3 and 9 and checks both files byte-for-byte. This integration test requires Git. `unicode_columns_align_at_grapheme_boundaries` checks a wide character at the former slicing boundary, combining marks and joined emoji.

## 4. Resolve revisions once and use the correct caller graph

**Context (P2-15, P2-22, P2-47).** Rewriting names as local refs bypassed remote lookup. The live graph could supply unrelated callers for a historical comparison.

**Decision.** Only `index`, `worktree` and `tree:<full validated hash>` are diff-specific. `src/state/revision.rs` resolves all other expressions, including non-`origin` remotes, unique prefixes and parent modifiers. A short hexadecimal string is a candidate prefix, never a separate object format. Semantic definitions still come from the compared bytes. Caller enrichment requires a fresh committed store whose recorded commit has the same tree as the old side. Otherwise the definition diff remains available on its own.

**Evidence.** `shared_revisions_accept_non_origin_remotes_and_ancestry` compares the output for `team/topic`, `HEAD^`, `HEAD~1` and a unique prefix. The graph-enabled and graph-disabled suites exercise semantic availability separately.

## 5. Bound framing and make cursors describe real pages

**Context (P1-39–42, P2-32, P2-36, P2-39).** Checking length after `read_until` did not limit memory. A page could advertise rows already discarded by the traversal, and replacing oversized JSON with a small diagnostic defeated adaptive sizing.

**Decision.** `kg/src/mcp/protocol.rs::read_frame` consumes chunks through LF or EOF, retaining at most 1 MiB plus a possible CR. It drains excess bytes without accumulating them and reports one error per oversized frame. The ordered worker accepts four queued jobs. The reader can signal active and queued tool calls. Weak references expire with each job; unknown cancellation IDs do not accumulate. Cancellation and time checks are cooperative, not preemption of a blocking storage operation.

Neighborhood and impact queries compute a deterministic window of up to 1,000 rows independently of the requested page size. The impact root is separate from the dependent rows. `next_cursor` advances by the number actually shown and exists only while more rows are available. `graph_truncated` distinguishes a limited traversal from page exhaustion. The root comes first in neighborhoods; an edge belongs to the page with its later endpoint, so JSON clients can assemble edges across one-row pages. Impact file lists describe the current page, while risk describes the bounded traversal.

Each candidate is measured before fallback, including the text summary, structured payload and space for state. The page size halves until it fits or one row remains. A single oversized structured result gets an explicit truncation diagnostic. Text reserves space for its truncation marker. The final serialized JSON-RPC response also has a 1 MiB ceiling.

`if_state` now uses the token from the same tool and argument set. It includes the Phase 2 snapshot identity and stale flag, the tool, sorted arguments except `if_state`, and server output settings. Handlers validate arguments before returning a hit. Old snapshot-only tokens miss safely. Cursors are offsets, not pinned snapshots: restart a paginated query after a graph change.

**Evidence.** Fragmented input tests drain a 12 MiB line and accept an exact-limit CRLF frame and an unterminated final frame. The stable fuzz smoke suite and optional fuzz target exercise the transport reader. Pagination tests collect every row and edge at fixed and byte-reduced sizes and check terminal traversal truncation. The cancellation test blocks the first response, cancels a queued call and successfully reuses its ID.

## 6. Share traversal work across each tool call

**Context (P2-33–34).** Per-root searches multiplied work, and limiting returned paths did not bound the breadth of a shortest-path search.

**Decision.** `kg/src/query/source.rs` meters graph reads across symbol resolution, scans and traversal. The memory backend checks buckets or iterator counts before collecting, and store lookups fetch at most the remaining allowance plus one overflow record. An incomplete search returns `QueryError::BudgetExceeded` instead of a false unique match or `NoPath`.

| Resource | Limit |
|---|---:|
| Node reads / edge reads per request | 100,000 each |
| Indexed nodes per name or file lookup | 5,000 |
| Edges per adjacency lookup | 8,192 |
| Cooperative execution deadline | 5 seconds |
| Callchain visited nodes / predecessor candidates | 5,000 / 16,384 |
| Diff-impact input entries per array | 1,000 |

`kg_diff_impact` deduplicates normalized paths, symbol arguments and canonical URIs, then runs one multi-root reverse traversal. Roots consume the same node budget as dependents. Too many roots produce a diagnostic rather than silently dropping targets. Callchain sorts predecessor buckets once and reconstructs paths using a depth-first stack of cursors instead of cloning partial paths for siblings.

**Evidence.** A 128-by-128 layered call graph exhausts the predecessor allowance. A shared memory/store fixture verifies aggregate read limits and cancellation during a scan. Diff-impact tests combine duplicate paths and symbols and verify that changed roots are excluded from callers.

## Verification

The complete suites ran on Linux using normal test scheduling. `-j 2` limits build jobs. The Rusty configurations ran sequentially because their CLI tests share executable paths.

| Command | Passed | Failed | Ignored |
|---|---:|---:|---:|
| `cargo test --locked --offline --no-fail-fast -j 2` | 364 | 0 | 0 |
| `cargo test --locked --offline --no-fail-fast -j 2 --no-default-features` | 270 | 0 | 0 |
| `cargo test --locked --offline --no-fail-fast -j 2 --manifest-path kg/Cargo.toml` | 381 | 0 | 0 |
| **Total** | **1,015** | **0** | **0** |

The standalone suite includes the deterministic framing smoke corpus. `cargo check --manifest-path kg/fuzz/Cargo.toml --bin mcp_framing` also passed; this was a compile check, not a sustained fuzz campaign. The disabled build emitted existing dead-code warnings and standalone KG reported the unused `memmap2` dependency. Changed Rust files passed `rustfmt --check` and the patch passed `git diff --check`. All 112 historical finding IDs and the separate uppercase audit were preserved.
