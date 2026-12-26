# Rusty Phase 2 — knowledge graph correctness

**Baseline:** `testing` at `c378bad` · **Date:** 2026-12-21 · **Scope:** the six knowledge graph goals in [audit §14](audit.md#14-recommended-implementation-roadmap). The TUI is outside this review.

Phase 2 distinguishes **integrity** (the records and indexes agree), **progress** (how far synchronization has reached) and **coverage** (which source blobs the graph represents). A consistent database can still be missing part of a commit. A cursor can reach HEAD while an undecodable file remains excluded.

The **before** columns describe [Phase 1](PHASE_1_DECISIONS.md). The decision numbers follow the roadmap; the finding IDs refer to the original audit at `dcff087`.

## 1. Verify a private generation before publishing it

**Context.** A rebuild can require many database transactions. A previous corruption incident required manually restoring a migration backup. Related findings: P1-27 and P1-44.

**What was wrong.** The old rebuild removed live files before adding replacements. After an injected failure, the test accepted fewer persisted nodes, the old cursor and a clean stale flag. Opening some incompatible stores also tried to copy and delete the database without checking whether the backup succeeded.

**Decision and implementation.** `kg/src/engine/indexer.rs` writes sorted chunks into an empty sibling generation. Worktree indexing compares the stored paths and hashes with the parser inputs, checks the repository name, checks counts against the in-memory result and verifies the storage indexes. A committed rebuild uses the reconciliation in decision 2 on a private engine and reopens the result for verification. `kg/src/engine/generation.rs` holds the store writer lock, syncs the candidate, links the old file under a retained name and publishes with a same-filesystem rename. Opening an incompatible schema now returns a diagnostic.

| Before | After |
|---|---|
| An interrupted rebuild could publish some deletions or additions. | Failures before the rename leave the old generation active. The new graph and its metadata become visible together. |
| Recovery required opening the damaged graph or replacing it by hand. | `graph rebuild` reads committed HEAD into a separate database. A readable, verified predecessor becomes `graph.redb.previous`; an unreadable original is retained as `graph.redb.bak` or a numbered sibling. |
| An accidental worktree rebuild could leave an old commit cursor attached. | A new worktree generation has worktree provenance and no prior cursor, plan or exclusions. |

### Maintenance and recovery

| Command | Result |
|---|---|
| `rusty graph status --json` | Inspect provenance, HEAD, cursor, pending count, failures, excluded blobs and both schema versions. |
| `rusty graph verify` | Check records and indexes, then require complete committed coverage at HEAD. A valid worktree graph can fail the second check. |
| `rusty graph backup` | Copy the closed database, verify the copy and rename it over `graph.redb.backup`. This copy is independent of subsequent graph updates. |
| `rusty graph recover` | Verify a private copy of the explicit backup, or use `.previous` if no explicit backup exists. Preserve the displaced database. Inspect status after recovery: the recovered commit can be older than HEAD. |
| `rusty graph rebuild` | Build and verify committed HEAD without requiring a usable live database. The repository, graph directory manifest and source objects must be usable. |
| `rusty graph index` | Rebuild from disk, including eligible uncommitted changes. Use `rusty graph hook` to return to a committed snapshot. |

**Trade-offs.** Rebuilding needs room for a second database. Retention requires hard links and atomic replacement on the store filesystem. A link failure stops publication. A directory sync failure after rename can mean the new generation is visible but its durability is uncertain. A killed process can leave an unused temporary directory. This addresses publication and recovery; it does not identify the root cause of the historical redb failure.

**Evidence.** `test_chunked_rebuild_failure_keeps_old_graph_and_cursor` injects failures after each of two data chunks and the metadata transaction, reopens the active database and compares nodes, edges, cursor and stale state. It also restores the prior generation after a successful replacement. `tests/codegraph.rs::graph_maintenance_preserves_corrupt_original_and_verifies_recovery` exercises an unreadable original, a dirty worktree, explicit backup and refusal of a damaged backup.

## 2. Reconcile the applied manifest and record incomplete coverage

**Context.** Automatic hooks handle up to 64 changed source paths at a time. A different checkout or commit can arrive before synchronization finishes. Related findings: P1-45–47, P1-29 and P1-37.

**What was wrong.** Diffs started from the cursor rather than the files already written. Changing targets could strand paths from the abandoned plan. A per-plan skip bit lost the identity of invalid blobs, and individual errors could be discarded before required policy saw them.

**Decision and implementation.** `src/codegraph/hooks.rs::sync_snapshot` derives the current manifest from the persistent file index, content hashes and resolution facts. It diffs that manifest against the intended source set, writes a pending marker before applying changes and verifies the resulting manifest before recording completion. A plan records the target, remaining count and per-path errors. Previously failed paths go behind other work on retry. Exclusions are a separate path-to-blob map.

| Before | After |
|---|---|
| A partial A→B followed by A→C ignored the applied part of B. | The next diff removes B-only files and restores reverted files even when the cursor still names A. |
| An invalid replacement could leave the old definition visible. | Remove its subgraph, remember the excluded blob and allow cursor advancement with `stale=true`. An unrelated commit retains the exclusion. A correction or deletion clears it. |
| A failed file and a deferred file looked the same. | Optional policy warns; required policy returns a failure identifying the completed VCS operation, target, path, reason and retry command. Other successful file writes survive. |

**Trade-offs.** The 64-path limit bounds changed paths, not manifest comparison or resolution cost. A pending graph is observable and explicitly stale. `rusty graph hook` drains the current target without that limit. A process interruption can leave an older progress count; the next run recomputes work from the actual store.

**Evidence.** `switching_targets_drops_partial_additions_and_relinks_late_definitions` applies 64 of 65 additions, switches targets and compares reopened records with a clean build. `failures_survive_reopen_and_retry_without_repeating_vcs_work` removes one committed blob alongside a successful file, checks both policies and restores the blob for retry. `invalid_blob_removes_symbols_and_exclusion_survives_until_fixed_or_deleted` covers both ways an exclusion can end.

## 3. Give readers a read-only database and return lazy errors

**Context.** Status, queries, exports, MCP and semantic checks share a store with the writer. Related findings: P1-28 and P2-51.

**What was wrong.** A shared engine lock still led to writable initialization. Even redb 2's ordinary open can write bookkeeping data. Lazy full loads and exports could panic on a corrupt record.

**Decision and implementation.** `kg/src/storage/reader.rs` presents redb with a private copy-on-write view of a shared-locked, read-only file. Backend bookkeeping stays in memory. `GraphStore::open_existing` checks schema and tables; its mutation entry points reject writes. Readers never create a lock file or directory. Existing stores without a sidecar still use the database lock. The engine and query `graph()` methods and `QueryEngine::export()` return `Result`; both CLIs propagate statistics errors.

| Before | After |
|---|---|
| Querying could create, stamp or migrate a database. | Only writers initialize and migrate. Missing and incompatible stores produce errors. |
| A failed statistics read could fall back to another failing load. | The caller receives the storage error. Successful explicit loads remain cached. |

**Trade-offs.** This changes the Rust API: callers need `?` or explicit error handling. Each reader has its own redb cache and private bookkeeping ranges. A read cannot persist repairs.

**Evidence.** `readonly_handles_are_concurrent_non_mutating_and_fallible` holds two readers, rejects writes, injects a malformed node and checks failures from graph access, statistics and export. It compares database bytes and modification time after close. The schema migration suite checks writer-only migration and backup creation.

## 4. Use one committed-snapshot freshness decision

**Context.** Status, semantic checks and a long-running MCP process must agree even when a graph-disabled command moves HEAD. Related findings: P1-31–34 and P1-36.

**What was wrong.** Manual hooks could stamp a commit after reading disk. Empty-diff repair could ingest uncommitted edits. Metadata read failures could look fresh, and the MCP cache could miss external changes. Reset bypassed normal configuration resolution.

**Decision and implementation.** `src/codegraph/changes.rs` derives supported paths and ignore rules from the committed tree. Reconciliation reads verified blobs. `hooks::fresh` requires committed provenance, matching HEAD and cursor, an explicit clean flag, no pending plan, sentinel or exclusions, and matching source and indexed manifests. Rusty's MCP host supplies this check under the reader lock on each request. Both reset paths use `requested_config`.

| Before | After |
|---|---|
| An unchanged database implied unchanged freshness. | Moving HEAD or creating `STALE` can change the next response without a database write. |
| `graph hook --file` could attach HEAD to disk contents. | File and stdin hooks, explicit updates and removals describe worktree state. `--commit` conflicts with disk input. A commit-only hook uses the same reconciliation as automatic hooks. |
| One schema number obscured what had been checked. | Status distinguishes manifest/codec version 1 from physical storage version 3. |

**Trade-offs.** Freshness checks read the committed tree, ignore blobs and file-index metadata. A worktree graph is queryable but cannot serve as evidence of complete committed coverage. The standalone KG server has no Rusty revision resolver; the Rusty host supplies that integration.

**Evidence.** `manual_hooks_distinguish_worktree_from_committed_blobs_and_reset_policy` checks status and MCP after a skipped commit, dirty content, an untracked ignore file, explicit disk updates and a graph-disabled reset. The empty-diff regression keeps the working copy dirty. The MCP snapshot test changes the sentinel while reusing the graph.

## 5. Re-resolve unchanged callers from saved syntax

**Context.** A new definition can resolve a formerly missing target, displace a lower-confidence match or introduce ambiguity. Related finding: P1-30.

**What was wrong.** Preserving incoming edges by surviving URI could neither discover a missing edge nor reconsider a still-existing target. Rereading unchanged callers from disk would mix snapshots.

**Decision and implementation.** Full and incremental indexing store pending calls and normalized import records under `resolution_v1:` for each file. `kg/src/engine/invalidator.rs` updates the changed file and scope/module indexes, then replays the saved facts against the new candidate set. It recomputes calls, imports and return types. The write batch removes obsolete edge identities, writes changed and incident edges, and commits the changed nodes, hash and facts together. Failed updates restore the prior file and derived edges.

| Before | After |
|---|---|
| An earlier caller remained unresolved when a later chunk added its callee. | The later update reconsiders the caller, including after reopening the database. |
| Surviving endpoints could retain the wrong relationship or confidence. | Resolution selects targets again; the persisted edge delta includes confidence and call-site changes. |
| Existing hashes could suppress the first replay after upgrade. | Files without the new facts are replayed during committed reconciliation. |

**Trade-offs.** Parsing remains file-local. Resolution conservatively scans repository-wide facts and derived edges for each changed file. This costs CPU, metadata space and temporary memory, especially for large batches. The design favors equivalence over a narrower dependency index that might miss ambiguous candidates.

**Evidence.** `unchanged_callers_relink_across_reopen_ambiguity_and_removal` compares canonical nodes and complete edge records with clean builds across competing definitions, aliased imports, deletion and rename. It also checks persistent secondary indexes. The 65-path fixture covers a definition arriving in a later hook.

## 6. Preserve both sides of semantic analysis

**Context.** The two branches can have different callers of the same symbol. The larger report need not be the riskier one. Related finding: P1-35.

**What was wrong.** Selecting one whole blast-radius report could lose unique callers, downgrade risk or hide truncation. A matching cursor was sufficient to trust a partial live graph.

**Decision and implementation.** `src/codegraph/merge.rs` opens the live graph read-only, checks committed freshness and verifies the indexes before reuse. A stale graph is replaced for the check by a private committed snapshot. Scratch builds reject incomplete coverage. Reports union symbols by URI, giving direct callers precedence over transitive duplicates; files and reasons are deduplicated, risk and depth take the maximum and truncation is preserved.

| Before | After |
|---|---|
| A larger low-risk report could replace a smaller critical one. | Both sets of dependents contribute and the critical risk survives. |
| A stale graph could silently support a strict merge. | A complete scratch graph can substitute. Unavailable or incomplete analysis is reported; strict checks without the missing-graph override fail closed. |

**Trade-offs.** Verification and scratch indexing add merge latency. The union can exceed a single traversal's cap; a truncated side remains explicitly incomplete. The analysis remains structural rather than type-aware.

**Evidence.** `combined_reports_keep_both_sides_and_highest_risk` combines disjoint and overlapping dependents with different risk and truncation. `strict_precheck_rejects_incomplete_coverage_even_when_cursor_matches` checks an excluded blob, strict refusal and byte-for-byte preservation of the live database. Existing cross-branch regressions cover a newly introduced caller and a deleted target.

## Verification

### Reader and fixture regressions found during implementation

- **Missing lock sidecar.** Three MCP fixtures created directly through `GraphStore` had no `.lock`. The reader now takes the database lock without creating a sidecar. A missing store stays missing.
- **Benchmark initialization.** The catch-up fixture had been using a read-only cursor check to create its store. The fixture now invokes the reconciliation writer first. The merge benchmark also prepares `ours` from committed blobs. Both library and CLI benchmark tests passed after the change.
- **MCP contention (P2-55).** The standalone run reproduced `Busy` in the 120 ms sleep-based test. Because the snapshot reader changed in this phase, the retry test was stabilized here. `mcp_query_retries_through_transient_writer_lock` now releases a real writer on the first observed retry using an injected wait function. `persistent_writer_exhausts_retry_budget` checks all five delays independently. `mcp_query_recovers_after_busy_and_reads_the_published_generation` exercises the public path across sustained contention and a later publication. Production still uses five 50 ms waits and logs the failing step and elapsed time at debug level.
- **MCP state (P1-40).** File metadata is sampled after locking. The state token includes the stale bit; changing `STALE` alone invalidates a previously fresh token. The token still uses modification time and length for database identity, not a cryptographic content digest.

### Cargo suites

| Final suite | Passed | Failed | Ignored |
|---|---:|---:|---:|
| Rusty, default features | 357 | 0 | 0 |
| Rusty, graph disabled | 265 | 0 | 0 |
| Standalone KG | 375 | 0 | 0 |
| **Total** | **997** | **0** | **0** |

The complete standalone suite passed twice consecutively with normal test scheduling; the second run is excluded from the total. The disabled build emitted dead-code warnings and standalone KG reported the unused `memmap2` dependency. Formatting of changed Rust files and `git diff --check` passed.

Run sequentially from the repository root:

```sh
cargo test --locked --offline --no-fail-fast -j 2
cargo test --locked --offline --no-fail-fast -j 2 --no-default-features
cargo test --locked --offline --no-fail-fast -j 2 --manifest-path kg/Cargo.toml
```

Publication evidence covers injected write failures, reopen and recovery on Linux. Power-loss behavior, other operating systems and the minimum supported Rust toolchain were not independently tested. Parity is demonstrated on the supported regression fixtures, not as a proof of language-level resolution.
