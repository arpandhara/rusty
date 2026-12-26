# Rusty Phase 1 — repository reliability

**Baseline:** `testing` at `e411ed5` · **Date:** 2026-12-20 · **Scope:** the six repository reliability goals in [audit §14](audit.md#14-recommended-implementation-roadmap). The TUI is outside this review.

Phase 1 protects the transition between two repository states. Writers take a common lock, validate their inputs, publish immutable objects first and record enough information to undo interrupted changes to mutable files. A merge conflict or paused rebase is a completed step that the user can resume.

The **before** columns describe [Phase 0](PHASE_0_DECISIONS.md). The **after** columns describe Phase 1. The decision numbers follow the roadmap; the finding IDs in each section refer to the original audit at `dcff087`.

## 1. Share one mutation guard across repository writers

**Context.** Staging, committing and switching branches all depend on the same index and refs. An atomic index replacement alone cannot prevent two writers from reading the same old index and then replacing each other's results. Related findings: P1-01, P1-04, P1-11 and P1-12.

**What was wrong.** Some writers ignored `.rusty/lock`. Others checked operation state before taking it. Reset previews could replay a pending journal or remove backup directories. Pull read the current branch outside the locks used separately by fetch and merge.

**Decision and implementation.** `src/state/lock.rs::begin` acquires the repository lock and checks which operations are permitted. On Unix, an advisory lock on the metadata directory also serializes stale-PID reclamation. Writers check both active journal paths. Pull passes the same guard to fetch and merge. Explicit graph maintenance commands take the guard; graph hooks run inside the owning VCS command.

| Before | After |
|---|---|
| Add, commit, branch creation, cached removal and remote configuration could compete with a checkout or reset. | Competing writers fail before changing the index, refs or configuration. |
| Commands disagreed about what was allowed during a conflict. | A merge permits staging, commit, abort or a full reset. A rebase permits staging and rebase control commands. A normal branch switch or stash is refused. |
| A reset preview could perform recovery. | Reset and reset-recovery previews refuse pending journals and skip orphan cleanup. |

**Trade-offs.** Writers fail immediately on contention. A network request or graph hook can hold the lock for a long time. The PID file remains the portable exclusion mechanism; Unix adds `flock`. External editors and other programs that ignore Rusty's lock can still write. Ordinary readers do not get snapshot isolation.

**Evidence.** `tests/phase1.rs::writers_and_previews_respect_lock_and_pending_journals` compares worktree, config, index, ref and marker bytes across a live PID lock and both types of journal. `conflict_pause_allows_staging_deletion_but_blocks_unrelated_writers` exercises an actual merge pause. `src/state/lock.rs` covers contention, stale PIDs and unknown owners.

## 2. Publish objects before the refs that name them

**Context.** An object name identifies the SHA-256 of its stored bytes within a type namespace. A branch tip is useful only if the referenced commit can be read. Related findings: P1-02, P1-15, P1-16 and P1-18.

**What was wrong.** Local writers used direct file writes or accepted existing filenames without checking content. Commit could publish a new tip over a damaged index snapshot. Fetch had per-ref atomic replacement, but updating one tracking branch and pruning another were separate operations.

**Decision and implementation.** `src/objects.rs::publish` computes the digest and checks existing bytes before reuse. New objects and single-file metadata updates use `src/state/index.rs::write_bytes_atomic`: exclusively create a sibling, write and sync it, rename it over the destination, then attempt to sync the directory. Tree creation verifies staged blobs. Commit and tree readers check the digest before decoding. Ref updates that belong to a larger step use the journal in decision 3. Push verifies reachable local objects and uses the common legacy-aware commit decoder.

| Before | After |
|---|---|
| An interrupted write could expose a truncated blob, tree, commit or branch tip. | Publication exposes the old file or the complete replacement. A corrupt existing object stops the operation and remains available for diagnosis. |
| A failed fetch publication could update some tracking refs and leave others stale. | One undo journal covers the validated tracking updates and deletions. |
| Push could skip a missing descendant or overlook a legacy parent. | A missing or corrupt local object stops collection before the remote ref request. |

**Trade-offs.** Verification adds reads and hashing. A later refusal can leave valid, unreachable objects in the cache. File sync errors are propagated; directory sync is best effort on the host filesystem. Local journaling cannot roll back a remote server's accepted request. The remote existence protocol still uses hashes alone.

**Evidence.** `tests/phase1.rs::corrupt_objects_never_advance_index_or_head` corrupts a pre-existing blob and tree, then checks the stored bytes, index and branch tip. The Phase 0 loopback tests exercise fetch retries and pruning. Implementation also spans `src/tree.rs`, `src/commit.rs`, `src/fetch.rs`, `src/push.rs` and `src/state/refs.rs`.

## 3. Journal checkout, merge, rebase and stash as recoverable steps

**Context.** A checkout changes files, the index and HEAD. A rebase repeats that sequence and must remember which commits remain. A stash pop must preserve the saved entry until its restoration succeeds. Related findings: P1-03, P1-04, P1-06 and P1-11.

**What was wrong.** A process could stop after writing files but before updating metadata. Rebase could detach HEAD before saving `REBASE_STATE`. A conflict could be visible on disk without corresponding resolution state.

**Decision and implementation.** `src/state/transaction.rs` collects changes in memory, saves the previous bytes under `.rusty/transactions/undo-*/` and publishes `.rusty/transactions/active.json` before the first destination write. The journal records each destination, its original and intended digest or absence, and available worktree mode bits. Apply checks the original digest again before replacing a path. Removing the active journal commits the step. Backup cleanup follows the commit point.

| Before | After |
|---|---|
| An interrupted switch could leave the worktree and HEAD on different branches. | Recovery can restore the previous worktree, index, HEAD and presence or absence of a newly created tracking ref. |
| Merge markers, conflict files and index changes were independent writes. | A conflict pause commits them together. `add` updates the index and conflict list together, including resolution by deletion. |
| Aborting a delete/modify conflict could leave the incoming file behind as untracked. | The index provisionally tracks the incoming file. The conflict list still requires explicit resolution. Abort and rebase skip can now restore the correct tree. |
| Rebase could lose its starting point or record replay progress too late. | Start, each replay, conflict pause, continue, skip, abort and final reattachment are separate recoverable steps. |
| A stash operation could stop between changing the store and restoring files. | Push and pop group the store with the index and affected files. Apply leaves the entry in place. |

### Commit points and recovery

| Operation | Preconditions and commit point | After interruption |
|---|---|---|
| Init and clone | Init requires an absent `.rusty` directory. It creates the metadata layout under lock and writes HEAD last. Clone requires a new destination and then configures the remote, fetches and checks out in separate steps. | A partial destination may remain. Inspect it before retrying. A completed fetch survives a failed checkout. |
| Branch creation, remote configuration, cached removal, stash drop/clear | Validate the input and current state under lock. A single atomic replacement publishes the result. | Inspect the destination and retry if the old state remains. |
| `hash-object`, `write-tree`, `fsck --lost-found` | Validate input paths and object IDs. Publish each object or recovery copy independently by rename. Lost-found requires a scan without errors. | Retry to complete the set. Existing copies remain in place. |
| Add, commit, fetch | Publish immutable objects first. Commit the index and conflict list, branch and merge cleanup, or tracking-ref batch by removing the active journal. | Undo the unfinished mutable step. Verified objects can be reused. |
| Pull and push | Pull holds one lock across fetch and merge, with separate commit points. Push checks the attached branch and local history, uploads objects and requests the remote ref update last. | A completed fetch survives a failed merge. After a lost push response, check the remote tip before retrying. |
| Checkout, merge and merge abort | Check tracked state and destinations. Commit the worktree, index and corresponding refs or conflict metadata together. | Undo the unfinished step. A completed conflict pause accepts resolution or abort. |
| Rebase | Start from a clean attached branch. Resume only if the original branch and detached HEAD still match the saved state. Each step commits independently. | Undo only the unfinished step. If the rebase is still active, continue, skip a conflicting commit or abort. |
| Stash push, apply, pop | Capture tracked changes or compare affected paths with the base and saved state. Verify required blobs before restoration. | Undo the unfinished step, including any change to the saved list. |
| Reset | Retain the existing `.rusty/operations/active.json` protocol and its durable `Committed` phase. | Roll back before `Committed`, roll forward afterward. `recover reset` separately restores the ref moved by a completed reset. |
| Graph maintenance | `graph init`, `index`, `update`, `remove` and `hook` take the repository lock. The graph engine owns its own writes. | VCS recovery does not repair a partial graph rebuild. See [audit P1-44](audit.md#p1-44-an-interrupted-rebuild-can-leave-a-partial-store-marked-fresh). |

**Operator procedure.** Run `rusty recover operation` when Rusty reports an interrupted write. A normal apply error first attempts immediate rollback. On restart, recovery checks every required backup and destination before restoring files in reverse order. A destination already at its original value is skipped. If the bytes match neither recorded version, recovery leaves the edit and journal in place. Preserve the edit separately, reconcile the named path with a recorded version and retry. Use `rusty fsck --json` for diagnostics. A normal conflict pause has no active undo journal.

**Trade-offs.** The undo log costs disk space for changed files and can leave orphan backups after a crash. A fully written step is still undone if the process stopped before removing the journal. Replaying the whole rebase from scratch is unnecessary. A graph hook runs after the VCS commit point; its failure can be reported after the VCS change is already durable. Graph generation recovery belongs to Phase 2.

**Evidence.** `src/state/transaction.rs` simulates interruption after every prefix of a five-write switch, including the last write before commit, and checks a file-to-directory transition. It also tests a damaged backup, intervening edits and an interrupted stash pop. `tests/phase1.rs` drives CLI recovery, verifies staged and unstaged stash contents, and exercises merge abort, rebase abort and rebase skip on delete/modify conflicts. `src/rebase.rs` covers replay, conflict resolution and fast-forward. These are deterministic interruption tests, not physical power-loss tests.

## 4. Validate revisions and paths at shared boundaries

**Context.** CLI arguments, downloaded trees, index keys and saved operation state all become filesystem paths. Related findings: P1-07 through P1-10.

**What was wrong.** Merge could interpret an arbitrary metadata-relative filename as a revision. Several paths trusted symbolic HEAD directly. Tree construction could silently replace a file with a directory. A directory named `.rusty` could be the user's credentials directory.

**Decision and implementation.** Use `src/state/revision.rs` to resolve commit expressions for merge, rebase, reset and diff. Validate branch refs and hashes before path construction. `src/path_check.rs` checks path components, reserved metadata names and existing symlinks. Index validation rejects file/directory collisions; tree decoding rejects duplicate names and invalid child IDs. Rebase checks its saved branch and HEAD before resuming. Invalid UTF-8 is treated as binary during conflict handling. New repositories have a `rusty-v1` format marker; discovery accepts older layouts with both `objects/` and `refs/`.

| Before | After |
|---|---|
| Different commands could resolve the same input through different filesystem paths. | Revision lookup uses local and remote ref namespaces, HEAD, unique hash prefixes and ancestry operators. Pull explicitly selects the remote-tracking namespace. |
| A malformed entry could reach a worktree write or disappear while building a tree. | Unsafe paths and contradictory index entries fail before publication. |
| A path-limited reset could combine a valid index containing `a` with a valid target containing `a/b`, producing an unreadable index. | Planning validates the combined result and reports a fatal collision before journaling. Recovery uses the same index-update function. |
| A credentials-only directory could be treated as a checkout. | Discovery requires a recognized marker or the legacy repository layout. |

**Trade-offs.** Previously tolerated malformed refs and placeholder hashes now fail. Legacy repositories remain readable without rewriting them. Path checks do not prevent a non-cooperating process from swapping a directory after validation. A hostile or damaged tree can now fail at decode time before reset produces a preview.

**Evidence.** `tests/phase1.rs::unsafe_branches_revisions_and_index_collisions_fail_before_publish` covers traversal, redirected HEAD and conflicting index paths. `filtered_reset_cannot_create_an_invalid_index` verifies that selecting `a/b` preserves the staged `a` and selecting the whole `a` subtree succeeds. `src/reset/plan.rs` checks early metadata rejection. The log and graph-diff test fixtures now supply valid object IDs.

## 5. Select a maximal common ancestor

**Context.** A three-way merge uses the base to distinguish an unchanged side from a deliberate edit. Related finding: P1-05.

**What was wrong.** The first breadth-first intersection could be an older ancestor reached through a short parent edge. The result could depend on which tip was traversed first.

**Decision and implementation.** In `src/merge.rs::find_common_ancestor`, intersect the two ancestor sets, including the tips. Remove every direct parent of a common ancestor from the candidates. Every ancestor of a common commit is also common, so this eliminates every non-maximal candidate. Return the sole survivor, report unrelated histories for an empty set, or sort and report all surviving IDs if there are multiple best bases.

| Before | After |
|---|---|
| A short edge to an older common ancestor could win. | A newer common descendant disqualifies that older base regardless of traversal order. |
| Criss-cross history could silently choose one of several bases. | Merge and rebase refuse the ambiguity before changing the worktree. Both argument orders produce the same diagnostic. |

**Trade-offs.** Traversal retains ancestor sets and rereads common commits. Refusing multiple bases is conservative; Rusty does not synthesize a virtual base.

**Evidence.** `merge_base_ignores_shortcut_to_older_common_ancestor` and `criss_cross_reports_both_bases_in_stable_order` build commit graphs with explicit parent lists and test both tip orders.

## 6. Include recovery roots in typed integrity checks

**Context.** An object can be required for recovery even though no current branch refers to it. Identical bytes can legitimately exist in two object stores. Related findings: P1-18 through P1-20.

**What was wrong.** `fsck` omitted stash and rebase snapshots, the reset recovery pointer, backup metadata and history. Hash-only maps could conflate a blob with a tree. Read errors could silently shrink the root set.

**Decision and implementation.** `src/state/roots.rs` enumerates detached HEAD, symbolic branch targets through the ref walk, nested local and remote refs, tags, index blobs and merge state. It also reads stash bases and both snapshots, each rebase position, both ends of the last reset and ledger records, the active reset plan, and backed-up index, recovery and transaction metadata. A raw backup of a dirty file is not a reference to a stored blob. `src/fsck.rs` uses `(hash, type)` for the disk inventory, edges, incoming references, reachability and recovery lookup.

| Before | After |
|---|---|
| An object present only in a stash, paused replay or previous index could be classified as dangling. | The saved metadata keeps that specific typed object reachable. |
| A tree could hide a blob with the same digest. | Each store's copy has independent reachability. |
| A malformed root could be skipped and `--lost-found` could act on incomplete information. | Discovery errors make the report fail and suppress lost-found writes. Diagnostic `fsck` can inspect pending journals under lock. |

**Trade-offs.** Scanning history and validating backups costs I/O. Keeping both ends of ledger records retains more history until Rusty defines an expiry policy. Treat reachability counts from a failed scan as incomplete. This phase adds no garbage collector.

**Evidence.** `src/fsck.rs` covers same-digest stores, nine independently rooted commits and malformed roots. `src/state/operation.rs::fsck_retains_staged_blob_from_interrupted_reset` checks an index backup after the live index has been replaced. `src/state/transaction.rs::interrupted_pop_keeps_stash_only_objects_reachable` exercises the equivalent stash case.

## Verification

### Process interruption checks

Separate Linux CLI checks used temporary repositories with graph hooks disabled. Each test watched a directory of 64 tracked files for a worktree rename (`IN_MOVED_TO`) and sent `SIGKILL` to the child process during application. These checks are separate from the Cargo test counts.

| Interrupted command | Verified outcome |
|---|---|
| `checkout main`, a divergent `merge main`, `rebase main` during initial detachment, `stash push`, `stash pop` | The pending journal blocked `add`. `fsck --json` passed. `recover operation` removed the journal and restored the exact pre-step tracked bytes, index, HEAD, branch tips and presence or contents of merge, rebase and stash metadata. |
| `rebase main` during the second replay | After recovery the first replay remained complete, one commit remained pending and the original branch still pointed at its old tip. Branch creation was blocked, `fsck` passed, `rebase --continue` completed the second replay and reattached HEAD, and `fsck` passed again. |
| `reset --hard --yes HEAD^` during the worktree update | `fsck` passed with the journal present. `recover operation` restored all tracked bytes, index and HEAD. The reset writer restored the same branch ID with a trailing newline. A subsequent completed soft reset was independently reversible with `recover reset --yes`. |

### Additional CLI checks

- **Late write failure:** a remote-tracking branch at the filesystem's component length limit made the temporary sibling for the new local ref too long. Checkout failed after applying earlier writes. Immediate rollback restored the exact worktree, index, HEAD and branch bytes, left no local tracking branch or active journal, and allowed `fsck` and a subsequent checkout to succeed.
- **Binary conflicts:** invalid UTF-8 without NUL bytes in both branches remained byte-for-byte intact during merge and rebase conflicts. Aborting restored the original branch contents.
- **Discovery:** a credentials-only parent directory and an unknown format marker were rejected. Staging and commit succeeded in a legacy unmarked repository.

### Cargo suites

| Final suite | Passed | Failed | Ignored |
|---|---:|---:|---:|
| Rusty, default features | 350 | 0 | 0 |
| Rusty, graph disabled | 265 | 0 | 0 |
| Standalone KG | 371 | 0 | 0 |
| **Total** | **986** | **0** | **0** |

Both Rusty configurations passed all seven Phase 0 and eight Phase 1 CLI regressions. The final Rusty runs include the filtered-reset and delete/modify fixes. Formatting checks on the changed Rust files and `git diff --check` passed.

`mcp_query_retries_through_transient_writer_lock` passed under normal scheduling in this run. It failed with `Busy` at `dcff087` and `e411ed5`. No standalone KG code changed, so one passing run does not resolve P2-55. The graph rebuild publication issue (P1-44) remains a separate release blocker.

Run sequentially from the repository root, with the normal test scheduler:

```sh
cargo test --locked --offline --no-fail-fast -j 2
cargo test --locked --offline --no-fail-fast -j 2 --no-default-features
cargo test --locked --offline --no-fail-fast -j 2 --manifest-path kg/Cargo.toml
```
