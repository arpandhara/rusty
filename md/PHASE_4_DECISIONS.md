# Phase 4 — Performance and scalability

Baseline: `3aa5845` on `testing`. Scope: [audit §14](audit.md), excluding `src/tui/`. The historical audit and its original measurements describe the code at review time. The results below use the corrected fixtures.

## 1. Worktree reads (P2-19)

Discovery still includes tracked paths under ignored directories. Apply pathspecs before opening files unless rename detection needs candidates outside the selection. Stream each selected file into SHA-256, retain only the path and digest, and borrow the ordered maps during comparison. Read changed worktree files on demand and reject a different digest with a retry diagnostic. Small object reads reuse the open handle; mapped and buffered blobs are both verified. Output still materializes changed hunks, so memory depends on the changes as well as the path inventory.

## 2. Renames and patience (P2-20–21)

Index destinations by digest and pop the first lexicographic unused match for each source. Exact object-to-object renames share a verified read and skip text edit construction. Binary summaries and semantic annotations remain available. The 2,500-pair cap applies only to remaining similarity candidates. Patience records unique positions in the second input, marks duplicates, and feeds anchors in first-input order to the increasing-subsequence step. This removes repeated linear searches within each range.

## 3. Remote traversal (P2-09–12)

Push reuses fetch's iterative, typed traversal and legacy commit decoder. It checks blob metadata during discovery, negotiates up to 100 hashes per request and verifies missing payloads before upload. A remote hit saves a blob read; use `rusty fsck` for a full local integrity check. Because the existing existence endpoint is hash-only, locally ambiguous digests are sent under each reachable type. Incomplete, duplicate or unexpected check results abort publication.

Uploads are limited to 100 objects and 8 MiB of raw bytes per batch, with oversized objects sent individually. JSON/base64 still requires a complete object in memory, and the download protocol does not advertise sizes in advance. Cached fetch blobs use streaming verification. Each sync operation shares one origin-checked HTTP client and caches unsupported batch endpoints (404, 405 or 501); authorization, transport and server errors propagate. Tests cover a 256-commit chain, missing and corrupt blobs, upload boundaries and a loopback server that rejects invalid negotiation and failed writes.

## 4. Graph updates and export (P2-24–26, P2-35)

Phase 2 already routed deletion through file-level undo. Resolution replay now walks only the required edge kinds and marks survivors in a single rollback map. It avoids collecting all edges twice, while still replaying global syntactic facts to preserve caller correctness. A rejected write after in-memory deletion verifies restored callers, node count, module index and stored hash. Discovery sorts and deduplicates once; transactions group incoming node URIs by file once.

Both CLIs stream export. Full exports use table lengths and rely on the store's endpoint invariant. Node-limited exports retain the selected prefix, filtered exports count eligible edges, and Mermaid still needs numeric node IDs. Tests compare every format against materialized output, including empty stores, caps and filters.

## 5. Fixtures and parity (P2-41–44, P2-54)

The [diff harness](../benchmarks/diff/README.md) generates exactly the requested line count, changes each selected file once, and commits rename destinations. It checks expected path pairs and per-file additions/deletions independently against Rusty JSON and Git's NUL-delimited numstat before timing each scenario. Both tools use `-M` for renames. The [recorded run](../benchmarks/diff/results/latest.json) includes samples, harness and binary hashes, tool versions and peak RSS.

Criterion alternates one return value in the original 25-function file. The depth-32 query asserts 424 dependents on the fixed stride graph. The synthetic graph suite checks actual updates per hook sample, including transitions between batch sizes. Catch-up changes signatures and cross-file calls and removes up to a quarter of the changed cohort. It compares ordered, full serialized nodes and edges with a rebuild and checks both persisted file manifests against the target tree. A signature-only mutation changes the graph digest.

## 6. Baselines and measurements (P2-52–54)

Regenerate synthetic v3 baselines. Schema v4 includes a workload ID, actual hook sizes, sample counts, operations per sample and population standard deviation. Rebuild, merge and catch-up honor the full requested sample count. Batched percentiles describe per-operation averages within timed batches. Whole-repository mode remains v1.

Read and validate the reference before starting workers. Reject aliases including hard links. Require matching workload dimensions, graph counts, sampling, query targets and estimator. Correctness checks on either report cannot be waived. Publish a candidate by writing and syncing a sibling temporary file and renaming it only after the gate passes. Tests exercise aliased paths, mismatched dimensions and sample counts, incorrect parity, performance waivers, and preservation of an existing candidate on failure.

### Diff measurements

Linux x86-64, two logical CPUs, rustc 1.100.1, Git 2.56.1, Python 3.14.10, release builds, graph hooks disabled. Build the baseline binary at `3aa5845` separately, then run **the same corrected script** on both binaries. Each round used one warm-up and seven timed runs per tool. All eight workloads passed in both rounds on both builds. File counts, line counts, arguments, rename counts and harness SHA-256 matched. RSS is a separate invocation per tool per round.

```sh
cargo build --release --locked --offline --bin rusty
python3 benchmarks/diff/run_benchmark.py --rusty /path/to/rusty-3aa5845 --repeats 7 --json-out before.json
python3 benchmarks/diff/run_benchmark.py --rusty target/release/rusty --repeats 7 --json-out after.json
```

Rusty median wall time in milliseconds. Each pair is **before → after**, with the final column pooling 14 samples per binary.

| Scenario | Round 1 | Round 2 | Pooled median |
|---|---:|---:|---:|
| Small worktree | 7.58 → 10.74 | 11.54 → 24.78 | 10.18 → 20.80 |
| Many unchanged | 14.99 → 18.19 | 23.24 → 18.08 | 18.68 → 18.17 |
| 60,000 lines, 120 edits | 63.13 → 74.11 | 77.50 → 74.75 | 69.15 → 74.17 |
| 30 edited renames | 17.54 → 16.87 | 18.29 → 15.79 | 18.13 → 16.36 |
| Mixed commit range | 7.91 → 13.33 | 11.73 → 12.00 | 11.44 → 13.15 |
| Filtered worktree | 247.55 → 20.82 | 303.17 → 19.84 | 293.85 → 20.33 |
| Unique patience anchors | 251.68 → 24.79 | 343.63 → 25.86 | 294.12 → 25.32 |
| 600 exact renames | 47.75 → 24.46 | 85.68 → 34.56 | 74.88 → 33.76 |

Filtered-worktree peak RSS fell from 45.58 to 9.64 MiB and from 42.98 to 10.09 MiB. The pooled medians improved by 14.46× for filtering, 11.61× for patience and 2.22× for exact renames. Small worktree and mixed-range timings regressed in both rounds. The single-large-file median also increased overall. These local runs show substantial scheduling variation; they do not establish a general speedup or a release threshold.

### Graph measurements

Run `target/release/rusty graph bench --files 24 --functions 4 --chunk-size 16 --iterations 7 --warmup 1 --json` and repeat with `--files 120 --functions 8`. Each export sample averages two operations. Peak RSS is measured in isolated workers. Comparisons here are between equivalent outputs on the same build; v3 catch-up used a different fixture.

| Files × functions | Nodes / edges | Stream / materialized p50 ms | Stream / materialized peak MiB | Catch-up p50 ms / peak MiB |
|---|---:|---:|---:|---:|
| 24 × 4 | 120 / 149 | 1.76 / 1.61 | 18.41 / 18.68 | 260.65 / 24.98 |
| 120 × 8 | 1,080 / 1,446 | 19.60 / 17.21 | 18.55 / 18.91 | 1,739.49 / 43.28 |

Streaming used slightly less peak memory and took longer on both fixtures. Byte lengths and SHA-256 matched (107,408 and 1,017,766 bytes respectively). Catch-up required one and two invocations, with six and thirty deletions. Both graph and target manifest checks passed.

## Verification

| Configuration | Passed | Failed | Ignored |
|---|---:|---:|---:|
| Rusty default | 371 | 0 | 0 |
| Rusty `--no-default-features` | 275 | 0 | 0 |
| Standalone `--manifest-path kg/Cargo.toml` | 382 | 0 | 0 |
| **Total** | **1,028** | **0** | **0** |

Commands used `cargo test --locked --offline --no-fail-fast` with normal test scheduling. Default unit and integration suites finished before an interruption at doc tests; `cargo test --locked --offline --doc` completed separately. The seven Criterion smoke workloads passed via `cargo test --locked --offline --manifest-path kg/Cargo.toml --bench indexing --bench query`. Existing graph-disabled dead-code warnings and standalone KG's unused `memmap2` warning remain. Changed Rust files passed `rustfmt --check`; `git diff --check` passed.
