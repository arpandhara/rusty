# Rusty — Comprehensive Repository Audit

**Final verdict at `dcff087`: hold the release.** Both Rusty configurations passed. Standalone KG failed the same MCP lock-retry test in two full runs. The primary matrix recorded **921 passes, 1 failure and 0 ignored**. All six critical data-preservation, remote-integrity and credential findings were open at that commit. A passing failure-injection test also confirms that an interrupted graph rebuild can leave partial data marked fresh. See §9 for the results and §15 for release criteria.

**Phase 0 follow-up (`e411ed5`):** [Phase 0 decisions and verification](PHASE_0_DECISIONS.md) covers P0-01 through P0-06. Rusty passed 333 default and 248 graph-disabled tests. Standalone KG reproduced the baseline lock-retry failure.

**Phase 1 follow-up (`c378bad`):** [Repository reliability decisions and verification](PHASE_1_DECISIONS.md) covers the six Phase 1 goals in §14, including the new `rusty recover operation` command. The final matrix passed **986** tests: 350 Rusty default, 265 graph-disabled and 371 standalone KG, with no failures or ignored tests. The intermittent KG lock test passed this time; P2-55 and P1-44 were still open at this point.

**Phase 2 follow-up:** [Knowledge graph decisions and verification](PHASE_2_DECISIONS.md) covers the six Phase 2 goals in §14, including verified rebuild publication (P1-44) and `rusty graph verify`, `backup`, `recover` and `rebuild`. The final matrix passed **997** tests: 357 Rusty default, 265 graph-disabled and 375 standalone KG. After reproducing the MCP contention failure, the retry tests were synchronized with observed contention (P2-55). Two consecutive complete KG runs passed. The source locations, test counts and findings below describe the audited commit unless explicitly marked as follow-up.

**Phase 3 follow-up:** [Diff and MCP decisions and verification](PHASE_3_DECISIONS.md) covers the six Phase 3 goals in §14. Diff JSON v2 separates binary summaries from file operations and preserves line endings. MCP now bounds input, page sizes and traversal work, and validates state per query. The final matrix passed **1,015** tests: 364 Rusty default, 270 graph-disabled and 381 standalone KG, with no failures or ignored tests.

**Phase 4 follow-up:** [Performance decisions, measurements and verification](PHASE_4_DECISIONS.md) covers the six Phase 4 goals in §14. All eight corrected diff scenarios passed parity before timing. The largest gains were in filtered worktree comparisons and unique patience anchors. Some small workloads were slower. Synthetic graph benchmarks now require schema v4, matching workloads and passing correctness checks. The final matrix passed **1,028** tests: 371 Rusty default, 275 graph-disabled and 382 standalone KG.

**Phase 5 follow-up:** [Release engineering decisions and verification](PHASE_5_DECISIONS.md) covers the six Phase 5 goals in §14. The [root workflow](../.github/workflows/ci.yml) checks both Rusty configurations and standalone KG. The local matrix passed **1,029 tests per toolchain** on Rust 1.88.0 and stable 1.100.1, including the MCP retry tests under normal scheduling. See the [release policy](../RELEASE.md) for packaging, compatibility and upgrade checks.

## 1. Audit overview

| Property | Details |
|---|---|
| Repository | Rusty |
| Branch | `testing` |
| Commit | `dcff087` (PR #22, `testing` and `origin/testing` at review time) |
| Previous audit baseline | `df4bbda` |
| Audit date | December 20, 2026 |
| Non-TUI tracked files | 168 |
| Rust source files | 135 |
| Source lines inventoried | 64,556 (`.rs`, `.scm`, `.py`) |
| Literal `#[test]` annotations | 689 (not a count of executed tests) |
| Audit method | Review of the pull against the previous audit, verification of changed code paths, test evidence and recorded benchmarks |
| Excluded | `src/tui/` |

The review covers the VCS core, repository state, remote synchronization, authentication, diff engine, knowledge graph, persistence, semantic analysis, MCP, CLI, testing, benchmarks, dependencies, and documentation.

The update covers `git diff df4bbda..dcff087` (41 files, 9,198 insertions, 630 deletions). Findings in unchanged components carry forward from the previous review. Statements about possible failures are source-level assessments unless explicitly identified as observed. See §9 for execution evidence; §10 separates historical measurements from the new benchmark harness.

### What changed after the pull

| Status | Evidence and consequence |
|---|---|
| Critical risks unchanged | Checkout, merge, fetch, remote decoding, recovery and credential handling were untouched. `src/rebase.rs:335,501,620` changes the graph event after fast-forward, abort and completion, not replay safety. |
| Resolved | **P1-29** (cursor advancement) and **P1-38** (reverse-edge verification). The IDs remain below for traceability. |
| Partially addressed | **P1-28** lazy reads, **P2-25** incremental module updates, **P2-35** streaming export and **P2-37** reader tests. The README now lists all seven MCP tools. |
| New high-priority risks | **P1-44–47**: partial rebuild publication, changing catch-up targets, skipped-file freshness and hidden hook failures. |
| New medium-priority risks | **P2-51–55**: fallible lazy reads, baseline overwrite, benchmark comparability, incomplete parity checks and a timing-sensitive MCP retry test. |

At `dcff087` there were **110 open findings** (6 P0, 45 P1, 55 P2, 4 P3) and **2 resolved**. Partially addressed items count as open. The 112 numbered entries retain the original IDs.

### Severity classification

| Priority | Meaning |
|---|---|
| **P0 — Critical** | Potential data loss, repository corruption, or credential exposure |
| **P1 — High** | Incorrect behavior, reliability failures, or invalid results |
| **P2 — Medium** | Performance, scalability, consistency, or maintainability problems |
| **P3 — Low** | Usability, documentation, and engineering improvements |

---

## 2. Critical findings — P0

The following descriptions are the pre-fix baseline. The [Phase 0 decision record](PHASE_0_DECISIONS.md) uses the same IDs for the resulting behavior.

### P0-01. Checkout can permanently discard staged work

**Files:** `src/checkout.rs:73–108`, `src/state/worktree.rs:22–95`

#### Current behavior

Checkout checks whether working-tree files differ from the index. It does not check whether the index differs from HEAD.

Afterward, it removes indexed files absent from the destination branch and replaces the index.

#### Impact

A developer can stage a newly created file, switch branches, and have that file removed from both the working tree and index.

An existing staged modification can similarly be overwritten. Unlike an ordinary untracked file, the staged file passes the current protection checks. Its blob may still exist in the object store, but the path-to-blob association is lost.

#### Recommended solution

- Compare HEAD, index, working tree, and destination tree before checkout.
- Initially reject checkout whenever staged changes exist.
- Subsequently support carrying compatible staged changes across branches.
- Perform all preflight checks before creating a local tracking branch or modifying files.

| Before | After |
|---|---|
| Staged work can disappear during checkout | Staged work is preserved or checkout explicitly refuses |
| Partial changes possible | Validated checkout plan |
| Recovery may require object-store inspection | Existing work remains accessible |

### P0-02. Merge and rebase can overwrite untracked files

**Files:** `src/merge.rs:285–293,346–378`, `src/rebase.rs:691–697,753–767`

#### Current behavior

Merge calculates paths requiring collision protection, but includes conflict paths only when they exist on the current branch.

A delete/modify conflict can involve a path absent from the current branch that is subsequently written using the incoming version.

Rebase also checks untracked collisions before switching to the destination tree, but individual replay operations can introduce additional paths.

#### Impact

An untracked file occupying one of those paths can be overwritten during conflict materialization or replay.

#### Recommended solution

Create a complete worktree mutation plan containing:

- File creations.
- File replacements.
- File deletions.
- Conflict files.
- Directory transitions.
- Temporary files.

Validate every destination against the current filesystem before mutation, including before each rebase replay.

**Expected improvement:** Merge, checkout, and rebase provide consistent protection for existing user files.

### P0-03. Downloaded objects are not consistently verified

**Files:** `src/remote.rs:500–524`, `src/fetch.rs:186–193,228–237,274–303`

#### Current behavior

Rusty verifies legacy unmarked object responses against their SHA-256 hashes. However, explicitly Base64-marked responses return immediately after decoding, bypassing the content-hash comparison.

Fetch then writes the decoded bytes into the object store.

#### Impact

The object store can contain content that does not match its object identifier. That breaks a fundamental VCS invariant: an object's identifier must identify its exact contents.

Subsequent checkout, merge, graph indexing, and push operations can propagate incorrect data.

#### Recommended solution

All wire formats should use one validation pipeline:

1. Decode the response.
2. Validate its requested identity and object type.
3. Compute the digest of the decoded bytes.
4. Compare it against the expected object identifier.
5. Atomically publish the verified object.

Add regression coverage for valid Base64 containing incorrect object content.

**Expected improvement:** Every newly downloaded object is verified before becoming locally available.

### P0-04. Fetch can publish incomplete repository history

**Files:** `src/fetch.rs:43–80,166–286`, `src/remote.rs:532–599`

#### Current behavior

The batch retrieval implementation accepts successfully decoded objects while silently skipping certain malformed or failed responses.

Fetch does not establish that every requested object was returned and that every reachable descendant is available before updating remote-tracking references. Existing local objects are frequently accepted based on file existence alone.

#### Impact

Fetch can report success even though checkout or history traversal subsequently fails because a required blob, tree, or commit is missing.

Retrying fetch may not repair the repository because existing parent objects prevent rediscovery of missing descendants.

#### Recommended solution

- Track requested, received, validated, missing, and failed objects separately.
- Require complete typed batch responses.
- Traverse existing objects when validating connectivity.
- Verify complete reachability from each proposed remote tip.
- Publish remote references only after successful validation.

| Before | After |
|---|---|
| Fetch success can conceal missing objects | Successful fetch guarantees connected history |
| Interrupted transfers may remain incomplete | Retrying repairs missing descendants |
| Remote refs can point to unusable history | Ref publication follows integrity verification |

### P0-05. Crash recovery can destroy newer working-tree changes

**Files:** `src/state/operation.rs:427–468,644–765,948–972`

#### Current behavior

Rollback clears existing paths before restoring their backups. Backup checksum verification occurs during restoration, after the corresponding paths have already been cleared.

Recovery also does not consistently establish whether a current file still contains the operation's expected content or whether the user modified it after interruption.

#### Impact

A recovery attempt can remove newer edits or clear files before discovering that a necessary backup is unavailable or corrupted.

#### Recommended solution

Introduce a recovery preflight phase:

- Verify every required backup before modifying anything.
- Validate journal structure and backup locations.
- Compare current worktree content against original and planned content.
- Preserve unexpected changes in a separate recovery location.
- Refuse ambiguous recovery operations.

**Expected improvement:** Recovery becomes independently safe even when the repository has changed since the interruption.

### P0-06. Credentials are not bound to their authenticated server

**Files:** `src/auth.rs:9–23,196–202`, `src/remote.rs:52–65,245–258`, `src/push.rs:11–17`, `src/fetch.rs:10–21`

#### Current behavior

Credentials include their original authentication server, but remote operations load the stored credentials independently of the configured remote's destination.

The HTTP request helpers automatically attach authentication headers.

#### Impact

Changing repository remote configuration or using multiple Rusty servers can cause credentials to be sent to an unintended destination.

#### Recommended solution

- Associate credentials with a normalized server origin.
- Resolve credentials specifically for the destination server.
- Require secure transport for non-local authenticated connections.
- Restrict authenticated redirects.
- Centralize authentication handling in the remote client.

**Expected improvement:** Authentication becomes isolated per server, with safer support for multiple accounts and installations.

---

## 3. VCS core and repository state

### High-priority findings

| ID | Issue and impact | Recommended solution and benefit |
|---|---|---|
| **P1-01** | **Inconsistent repository locking.** `src/add.rs:9`, `src/commit.rs:183`, `src/checkout.rs:10`, `src/merge.rs:130`. Several mutating commands bypass the locking implemented for reset, stash, and rebase. Concurrent operations can overwrite each other's state. | Introduce a shared mutation guard for all repository writers. Prevent lost index updates and competing ref changes. |
| **P1-02** | **Non-atomic object and reference writes.** `src/objects.rs:24–26`, `src/tree.rs:112–116`, `src/commit.rs:270–280`, `src/merge.rs:229`. Direct writes can leave truncated objects or refs after interruption. | Reuse the atomic-writing infrastructure in `src/state/index.rs`. Publish objects before referencing them and verify existing objects before reuse. |
| **P1-03** | **Rebase state is persisted too late.** `src/rebase.rs:351–374`. The worktree, index, and HEAD are changed before `REBASE_STATE` is saved. | Persist the original state and operation plan first. An interrupted rebase then has a recoverable starting point. |
| **P1-04** | **Incomplete operation isolation.** `src/rebase.rs:106–142`, `src/checkout.rs:10–17`, `src/reset/plan.rs:365`. Commands check merge and rebase state inconsistently. | Implement a central operation-state machine defining permitted commands during merge, rebase, reset, and recovery. |
| **P1-05** | **Incorrect merge-base selection.** `src/merge.rs:721–759`. The first common ancestor encountered may not be the best common ancestor in complex histories. | Identify maximal common ancestors and handle multiple merge bases deterministically. Reduce incorrect conflict decisions and unintended reversions. |
| **P1-06** | **Merge conflict resolution can become stuck.** `src/merge.rs:441–458`, `src/add.rs:127–158`. A delete/modify conflict may have no index entry, making resolution by deletion fail. | Represent unresolved paths independently from ordinary index entries. Allow an explicit staged deletion to resolve a conflict. |
| **P1-07** | **Conflict handling can rewrite non-UTF-8 data.** `src/rebase.rs:707–741`, `src/merge.rs:409–423`. Binary detection depends on NUL bytes, followed by lossy UTF-8 conversion. | Treat invalid UTF-8 as binary unless a supported encoding is selected. Preserve exact bytes throughout conflict handling. |
| **P1-08** | **Tree construction can silently discard conflicting entries.** `src/tree.rs:30–78`. File/directory collisions can replace an existing node during tree construction. | Validate index paths and reject conflicting file/directory entries before producing the tree. Guarantee every staged entry is represented. |
| **P1-09** | **Repository discovery can mistake the user configuration directory for a repository.** `src/lib.rs:38–54`, `src/state/repository.rs:19–50`, `src/auth.rs:18–23`. Both use `.rusty` directories. | Validate repository structure and introduce a repository format marker. Separate global configuration from repository metadata. |
| **P1-10** | **Inconsistent path and ref validation.** `src/branch.rs:7–21`, `src/checkout.rs:23–54`, `src/tree.rs:139–175`, `src/state/revision.rs:168–225`. Some paths bypass the stronger validation helpers already available. | Centralize typed branch names, object identifiers, and repository-relative paths. Apply validation before filesystem access. |
| **P1-11** | **Recovery is not universally enforced.** `src/reset/mod.rs:113–124`, `src/state/lock.rs:35–45`, `src/lib.rs:74–143`. Interrupted reset recovery is primarily handled by reset-related commands. | Add a repository-wide startup check for active journals. Prevent unrelated commands from modifying half-applied state. |
| **P1-12** | **Dry-run can trigger recovery and cleanup.** `src/reset/mod.rs:106–131`, `src/reset/recover.rs:64–71`. Recovery is invoked before the dry-run decision. | Make preview operations report pending recovery without performing mutations. Restore trustworthy automation semantics. |

### Additional improvements

| ID | Current limitation | Improvement |
|---|---|---|
| **P2-01** | `src/index.rs:7–15` and `src/tree.rs:18–28` store hashes without executable modes or file kinds. | Version the tree/index format to preserve executable permissions and explicitly support or reject symlinks. |
| **P2-02** | `src/add.rs:33–70` and `src/ignore/walk.rs:30–55` use different path normalization and lossy filename conversions. | Establish one lossless path model and detect unsupported filenames explicitly. |
| **P2-03** | `src/rm.rs:13–29` canonicalizes relative paths, preventing ordinary removal of missing tracked files. | Use index-aware lexical path resolution, including missing paths. |
| **P2-04** | `src/stash.rs:259–269,430–469` applies multi-file snapshots without transactional rollback. | Extend the operation journal to stash application and restoration. |
| **P2-05** | `src/state/worktree.rs:227–241` removes a predictable temporary sibling before writing. | Use uniquely created temporary files and remove only files owned by the operation. |
| **P2-06** | `src/status.rs:31–45` interprets shared conflict state as a merge even during rebase. | Report operation-specific status and accurate continuation instructions. |
| **P2-07** | `src/log.rs:50–65` limits non-interactive history output to five commits. | Add `--limit`, `--all`, `--oneline`, and structured output for scripting. |
| **P2-08** | `src/blame.rs:713–784` and `src/rebase.rs:971–1042` maintain separate line-alignment implementations with approximate large-input fallbacks. | Extract a shared, tested line-alignment engine with explicit accuracy and resource limits. |

---

## 4. Authentication and remote synchronization

### P1-13. Credential storage remains insufficiently protected

**Files:** `src/auth.rs:18–23,44–54,85–89`

The earlier audit identified unrestricted credential permissions. The current implementation improves this by attempting to set Unix permissions to `0600`.

However:

- Credentials are written before permissions are tightened.
- Permission errors are ignored.
- The containing directory has no explicitly enforced private mode.
- Token input uses ordinary terminal line input.
- Credentials remain stored as plaintext JSON.

#### Solution

Use native credential storage where supported, with a restricted file-based fallback. Create private files with their final permissions, perform atomic replacement, propagate permission failures, and suppress terminal echo for token entry.

**Benefit:** Credential protection becomes reliable throughout the complete save and authentication process.

### Other remote findings

| ID | Issue | Solution and expected improvement |
|---|---|---|
| **P1-14** | `src/remote.rs:267–287`, `src/fetch.rs:31–34`. Malformed branch-list responses can be interpreted as empty repositories, triggering stale-ref pruning. | Deserialize a strict response schema and distinguish invalid responses from valid empty branch lists. Preserve existing refs on protocol errors. |
| **P1-15** | `src/push.rs:131–145`. Missing reachable objects are silently skipped during push collection. | Fail with the missing object and its referencing parent. Prevent successful-looking pushes of incomplete history. |
| **P1-16** | `src/push.rs:140–148` directly deserializes the current commit format, while `src/commit.rs:80–100` supports legacy parents. | Reuse the shared commit decoder everywhere. Preserve older repository history during synchronization. |
| **P1-17** | `src/remote.rs:353–411,455–482,558–599`. Batch fallbacks treat multiple error classes as evidence of an unsupported endpoint. | Fall back only for confirmed unsupported capabilities. Preserve authorization, connection, and server errors with their original context. |
| **P1-18** | `src/fsck.rs:126–129`, `src/push.rs:116–138`, `src/fetch.rs:166–184`. Some object bookkeeping uses only hashes although objects are stored in separate type namespaces. | Use typed object keys throughout traversal and integrity checks. Avoid conflating identical bytes stored as different object types. |
| **P2-09** | `src/push.rs:42–85,112–168` recursively traverses all reachable history and reads blob contents even before discovering missing objects. | Use iterative traversal, remote negotiation, and deferred blob reads. Reduce startup latency, memory consumption, and unnecessary disk I/O. |
| **P2-10** | `src/fetch.rs:197–218` repeatedly scans previously fetched commits while discovering parents. | Process each commit once using a queue and typed visited set. Move toward linear graph traversal. |
| **P2-11** | `src/remote.rs` constructs HTTP clients repeatedly across helper functions. | Introduce a reusable `RemoteClient` containing connection pooling, authentication, timeouts, and protocol capabilities. |
| **P2-12** | `src/push.rs:72–85`, `src/remote.rs:439–453`. Batch sizes are object-count based and can consume substantial memory for large binary objects. | Apply byte-based batch limits and streaming transfers where supported. |
| **P2-13** | `src/clone.rs:29–84`. Clone changes the process working directory and can leave incomplete destinations after failures. Branch fallback examines only direct files. | Clone into a temporary destination, select the advertised default branch, support nested branch names, and publish only after success. |

---

## 5. Repository integrity and `fsck`

### P1-19. Integrity checking does not account for all recovery roots

**File:** `src/fsck.rs:525–622`

`fsck` discovers HEAD, local branches, remote branches, merge state, and index entries.

It does not comprehensively include:

- Stash snapshots.
- Rebase state.
- Reset recovery references.
- Active operation backups and recovery history.

#### Impact

Objects required for recovery can be classified as unreachable or dangling. This becomes especially important before implementing garbage collection.

#### Solution

Create a shared root-discovery service used by `fsck`, recovery, and future garbage collection.

**Benefit:** Integrity reporting reflects everything Rusty still needs to retain.

### P1-20. Filesystem and index errors can be hidden during integrity checks

**File:** `src/fsck.rs:159–165,601–618,631–638,681–683`

Several paths silently discard read, traversal, or parsing errors through `if let Ok`, `.ok()`, and flattened directory iterators.

**Impact:** An incomplete integrity scan can produce an overly optimistic report.

**Solution:** Record every unreadable reference, object, index, and directory as a structured diagnostic. Report an incomplete scan as a failure.

### P2-14. Integrity checking and ordinary object access use different validation rules

`fsck`, tree loading, commit loading, and remote ingestion implement overlapping validation logic.

**Solution:** Create a shared object validation layer covering identity, type, structure, references, duplicate entries, and supported formats.

**Benefit:** Objects accepted during download follow the same rules used during checkout and integrity verification.

---

## 6. Diff engine

The separation between source resolution, algorithms, intermediate representation, semantic analysis, and renderers provides a good foundation. Several correctness and performance issues remain.

### P1-21. Ignored files appear in diffs

**Files:** `src/diff/changeset.rs:215–256`, `src/status.rs:143–215`

The worktree diff implementation recursively scans directories using its own walker, excluding only `.git` and `.rusty`. It does not use Rusty's existing ignore engine.

#### Impact

- A clean `rusty status` can coexist with a non-empty `rusty diff`.
- Ignored build directories can be scanned.
- Ignored local configuration can appear in displayed or exported diffs.
- Large generated files can consume excessive memory.

#### Solution

Reuse `IgnoreEngine` and tracked-file discovery. Continue including tracked files even when they subsequently match ignore rules. Define explicit handling for untracked files.

**Benefit:** Consistent status and diff results with lower memory and I/O costs.

### P1-22. Invalid UTF-8 can appear as empty text

**Files:** `src/diff/binary.rs:11–13`, `src/diff/mod.rs:494–503`

Binary detection checks for NUL bytes within the first 8 KiB. Text conversion subsequently uses:

```rust
std::str::from_utf8(content).unwrap_or("")
```

Invalid UTF-8 without an early NUL byte becomes empty text.

**Impact:** Real modifications can be hidden or displayed as incorrect additions and deletions.

**Solution:** Classify invalid UTF-8 as binary by default and return an explicit binary summary.

### P1-23. Side-by-side rendering can panic on Unicode

**File:** `src/diff/renderer.rs:412–419`

The renderer truncates strings using byte offsets, which may fall inside a multibyte character.

**Solution:** Truncate using valid character boundaries and calculate terminal display width.

**Benefit:** Reliable rendering of multilingual source files and Unicode symbols.

### Additional diff findings

| ID | Issue | Recommended improvement |
|---|---|---|
| **P1-24** | `src/diff/mod.rs:494–503` discards final-newline information. Files differing only by their final newline can produce empty hunks. | Preserve line termination metadata and render missing-newline markers. |
| **P1-25** | `src/diff/differ.rs:733–770` can create overlapping context hunks when changes are separated by more than one context window but less than two. | Merge overlapping context ranges and verify generated patches through application-based tests. |
| **P1-26** | `src/diff/differ.rs:792–803` defaults missing hunk-side line numbers to zero. Zero-context insertions and deletions away from the file start may receive incorrect coordinates. | Track both source cursors explicitly when constructing hunks. |
| **P2-15** | `src/diff/changeset.rs:149–172,260–275` uses a separate revision parser and accepts 40-character identifiers despite Rusty's 64-character object format. | Reuse `src/state/revision.rs` for branches, abbreviated hashes, parent expressions, and remote references. |
| **P2-16** | `src/diff/mod.rs:88–93` performs literal prefix path matching. | Implement component-aware path matching and documented glob support. |
| **P2-17** | `src/cli.rs:93–95`, `src/diff/mod.rs:314` accept similarity values above 100 and silently clamp them. | Validate `0..=100` through Clap and define threshold-zero behavior. |
| **P2-18** | `src/diff/mod.rs:472–489` discards the original file operation when generating a binary summary. | Represent binary content independently of added, deleted, modified, and renamed status. |
| **P2-19** | `src/diff/changeset.rs:121–125,251–253` reads and retains all worktree bytes and clones changed content. | Discover paths first, stream hashes, filter early, and lazily load changed contents. |
| **P2-20** | `src/diff/differ.rs:386–394` repeatedly searches the second input for each unique patience anchor. | Build a line-to-position map to eliminate quadratic anchor discovery. |
| **P2-21** | `src/diff/mod.rs:298–319` performs potentially quadratic exact-rename matching before applying the similarity-pair limit. | Index additions by object identifier before similarity matching. |
| **P2-22** | `src/diff/semantic.rs:244–282` retrieves callers from the current graph without establishing that it represents the compared revisions. | Include graph revision and freshness metadata, or build revision-specific analysis when needed. |
| **P2-23** | `src/diff/renderer.rs:169–184,308–322` ignores certain output errors. | Propagate writer failures consistently so pipelines can detect incomplete output. |

---

## 7. Knowledge graph and persistence

### Changes in PR #22

- **Storage:** physical schema v3 adds persistent lookup tables for names, edge endpoints, files and ordering. Migration backfills the indexes. `KGZ1` compression is optional per record; the decoder still accepts legacy values (`kg/src/storage/db.rs:1087–1157`, `kg/src/storage/schema.rs:167–345`). A valid index proves internal consistency, not that the store represents a complete commit.
- **Reads:** Rusty's graph queries and MCP can use the store without first loading `MemoryGraph`. Rusty's graph export streams to stdout. These changes reduce full-graph allocations, but opening the database and bounding query work remain separate concerns.
- **Updates:** full indexing parses sorted file chunks; the integrated reconciliation hook processes up to 64 changed paths per invocation. These are different mechanisms: rebuild chunks commit directly to the live store, while hook progress is recorded between invocations. Neither limit bounds the total memory of the graph or the cost of comparing two full trees.
- **Integration:** rebase now emits `PostRebase`. Cherry-pick and tag hook functions exist, but are not new user-facing VCS commands (`src/codegraph/hooks.rs:362–407`). Merge pre-checks reuse parsed symbols keyed by blob, repository and path within one check (`src/codegraph/symbols.rs:93–110`, `src/codegraph/merge.rs:302–349`).
- **Discovery:** full scans skip nested Git and Rusty repositories, and incremental ignore checks look for the same markers. Bare layouts are rejected (`kg/src/engine/indexer.rs:112–116,187–234,259–270`, `kg/src/repository.rs:73–85`). Include a nested repository appearing or disappearing between commits in parity tests.

**Version terminology:** `rusty graph status` prints the manifest's schema version (`src/codegraph/mod.rs:267,305–310`). That value comes from the record codec, currently **1** (`kg/src/repository.rs:14–22,43–48`, `kg/src/persistence/codec.rs:12`). The physical database version is **3** (`kg/src/storage/schema.rs:35`), and the benchmark's report version is independent of both. Label the manifest and storage versions separately in status output so maintainers can tell whether a migration ran.

### P1-44. An interrupted rebuild can leave a partial store marked fresh

**Evidence:** `kg/src/engine/indexer.rs:450–476,519–525,561–579,1147–1182`, `kg/src/engine/mod.rs:333–368`.

The indexer prepares a new graph in memory, commits batches removing old files, then commits replacement nodes and edges. It swaps the in-memory graph only after the final metadata write. An error after a successful removal preserves the old in-memory graph, but the database has already changed. The failure-injection test explicitly expects fewer persisted nodes, an unchanged cursor, `stale == false` and successful `verify()`. This is a completeness failure, distinct from the historical redb corruption incident in P1-27.

**Impact:** after reopening, queries can omit callers or symbols without warning. The merge pre-check can trust that store because its cursor still matches the current commit.

**Fix and regression check:** build into a separate generation, verify it against the intended manifest, then atomically switch the active generation and cursor. Until then, persist a rebuild-in-progress marker before the first deletion and refuse fresh reads until completion. Inject failures after removals, additions and finalization, close the engine, and reopen it. Readers should see either a complete generation or an explicit incomplete state.

### P1-45. Changing targets mid-catch-up can leave obsolete symbols

**Evidence:** `src/codegraph/hooks.rs:27–62,174–235,271–312,316–342`.

Progress is reused only when the target and base cursor both match. Each chunk changes the live graph, but the cursor stays at the original base. Switching targets drops the previous plan from consideration without undoing its writes. The next diff compares two commits, ignoring the partially applied graph.

**Example to test:** from A, add 65 source files in B and process one 64-path chunk. Switch to C, which differs from A only by a change to an existing file. The A→C diff omits all B-only paths. The non-empty completion path can stamp C as fresh while those paths remain indexed. Repeatedly advancing HEAD can also keep restarting the first chunk of a large gap.

**Fix:** persist the actual applied manifest or isolate pending writes by generation. On a target change, reconcile all previously touched paths, including paths now absent. Validate the resulting manifest before clearing stale state. Compare the reopened graph with a clean C build, including deletions and reverted modifications.

### P1-46. Skipped files can retain obsolete symbols after the stale flag clears

**Evidence:** `src/codegraph/changes.rs:154–169`, `src/codegraph/hooks.rs:207–215,263–308`, `src/codegraph/merge.rs:120–139`.

A supported file that changes from valid text to invalid UTF-8 is skipped without removing its old graph entries. The hook advances the cursor and marks this target stale. The next unrelated commit starts with a new skip flag and can clear the warning even though the unsupported file is unchanged. The merge check tests cursor equality alone.

**Fix and regression check:** invalidate former symbols and persist exclusions by path and blob until corrected or deleted. Track progress separately from coverage. Commit a valid definition, replace it with undecodable bytes, then edit an unrelated source file. The cursor should advance, the old symbol should disappear, and the exclusion should remain visible until resolved.

### P1-47. Per-file failures can bypass required graph policy

**Evidence:** `kg/src/engine/vcs_hook.rs:530–545,633–661`, `src/codegraph/hooks.rs:70–84,271–312`, `README.md:746`.

The KG hook returns a report containing individual failures. The integration uses their paths to keep work pending but discards the messages and returns `Ok(())`. The required-mode wrapper sees no error. A failing file can be retried indefinitely while automation receives success.

**Fix and regression check:** distinguish deferred work from failed work. Persist retry details, warn in optional mode and propagate an actionable incomplete-sync result in required mode, including whether the VCS operation already committed. Inject a per-file error alongside a successful update, check both policies, and verify a retry completes without repeating the commit.

### P1-27. Graph database corruption lacks a complete recovery mechanism

**Files:** `kg/src/engine/mod.rs:159–188`, `kg/src/storage/db.rs:94–164`, `src/codegraph/hooks.rs:66–92`

A real commit **before this pull** produced a `redb 2.6.4` panic followed by a database corruption error.

Restoring the migration backup recovered:

- 3,667 nodes.
- 8,885 edges.
- 121 files.

The underlying cause remains unconfirmed.

#### Current problems

- Certain incompatible stores are automatically replaced.
- The normal schema migration propagates backup-copy errors, but the incompatible-store replacement branch ignores them.
- The original store can subsequently be removed.
- General database corruption is propagated as an error.
- A normal graph rebuild requires successfully opening the existing engine.

#### Recommended solution

Introduce explicit graph maintenance commands:

```text
rusty graph verify
rusty graph backup
rusty graph recover
rusty graph rebuild
```

A safe rebuild should:

1. Preserve the existing database.
2. Create a separate temporary store.
3. Index the intended repository snapshot.
4. Verify graph integrity and metadata.
5. Atomically replace the active store.
6. Retain a verified previous generation.

**Expected improvement:** Graph corruption becomes a recoverable maintenance event rather than a condition requiring manual database replacement.

### P1-28. Read-only graph operations use writable database initialization

**Partially addressed.** `kg/src/engine/mod.rs:108–115,154–188,204–209,290–300`, `kg/src/storage/db.rs:94–164,182–275`, `kg/src/main.rs:778–789`

`Engine::open_readonly` acquires a shared application lock but subsequently calls `GraphStore::open`. That function uses database creation, write transactions, schema initialization, and potentially migration.

Lazy loading now defers `MemoryGraph` construction. It does not prevent the earlier database writes. The standalone `kg` query command also opens the regular writable engine. MCP's `with_query` instead uses `open_existing` and checks compatibility without running schema migration (`kg/src/mcp/snapshot.rs:217–270`).

#### Impact

- Read operations can initiate database maintenance.
- Concurrent readers may compete for database access.
- Queries can unexpectedly change store state.
- Older-store access can initiate migration during an operation described as read-only.

#### Solution

Separate read-only opening from writer initialization. Reuse the existing `open_existing` pathway where appropriate, prohibit migrations during reads, and enforce storage-level read capabilities through the API.

**Expected improvement:** Status, query, export, and semantic consumers have predictable read-only behavior.

### P1-29. Resolved — non-UTF-8 files no longer block cursor advancement

**Evidence:** `src/codegraph/hooks.rs:53–62,263–309,572–597,821–877`, `tests/codegraph.rs:1030–1053`.

Previously a skipped path prevented recording the target commit. The revised hook counts skipped paths as processed, carries the skip flag across chunks for that target and commits the cursor with `stale=true` when the plan finishes. Valid files can progress. Retain the single-commit and chunked regression tests. P1-46 addresses the distinct problem of coverage across later commits.

### P1-30. Incremental graph updates can miss cross-file relationships

**File:** `kg/src/engine/invalidator.rs:125–174,268–314`

Incremental indexing resolves calls from the changed file and restores previously existing incoming edges when their endpoints still exist.

It does not comprehensively reconsider unchanged files whose unresolved or previously resolved references may now have different targets.

#### Impact

Adding a missing definition, introducing a competing symbol, renaming an imported function, or modifying module resolution can produce a graph that differs from a clean rebuild.

This affects:

- Caller discovery.
- Blast-radius analysis.
- Semantic diff.
- Semantic merge checks.
- MCP responses.

#### Solution

Maintain dependency indexes for unresolved references, imported names, and affected scopes. Re-resolve impacted files after each changed-file batch.

Extend the existing parity fixtures (`tests/codegraph.rs:1217–1353`, `kg/tests/phase3_regressions.rs:422–458`) with an unchanged caller indexed before its missing definition appears, a competing import and a definition added in a later chunk. Compare edge targets and confidence as well as counts.

**Expected improvement:** Incremental indexing provides equivalent structural results to full indexing for supported changes.

### Other graph findings

| ID | Issue | Solution and benefit |
|---|---|---|
| **P1-31** | `src/codegraph/hooks.rs:186–193`. On an empty diff with a mismatched manifest, reconciliation rebuilds from disk, stamps the target commit and clears stale state. | Rebuild from committed blobs and recheck the resulting manifest. Keep uncommitted edits out of committed graph state. |
| **P1-32** | `src/codegraph/mod.rs:236–270`. Status returns HEAD and cursor separately but derives freshness only from stale markers. Metadata read errors can look like clean state. | Include HEAD/cursor disagreement, missing metadata, incomplete plans and read errors in the freshness decision. |
| **P1-33** | `src/codegraph/mod.rs:357–379`, `kg/src/engine/indexer.rs:461–476`. A successful worktree rebuild does not reconcile prior cursor, catch-up plan and stale markers. A subsequent hook may reuse progress from another snapshot. | Record snapshot provenance, invalidate obsolete plans and update freshness together at publication. |
| **P1-34** | `src/codegraph/mod.rs:449–519`, `kg/src/engine/vcs_hook.rs:538–545,628–631`. Manual hooks can associate a commit with paths read from disk and update the cursor independently of automatic catch-up. | Use the same committed-blob reconciliation for commit requests. Label explicit disk updates as worktree snapshots. |
| **P1-35** | `src/codegraph/merge.rs:120–158,649–663`. Semantic pre-checks rely on matching commit identifiers, and combining reports can discard one side's unique dependents. | Validate freshness and union both reports by symbol identity, preserving maximum risk and truncation information. |
| **P1-36** | `src/reset/apply.rs:116–119`, `src/reset/recover.rs:157–161`. Reset paths load raw graph configuration instead of applying the shared configuration resolver. | Use `requested_config` consistently. Honor CLI flags, environment policy, and store-location checks. |
| **P1-37** | `src/commit.rs:280–296`. Required graph failures can be reported after the commit reference has already advanced. | Distinguish successful VCS mutations from failed graph synchronization. Return explicit committed-but-unsynced diagnostics. |
| **P1-38** | **Resolved.** `kg/src/storage/db.rs:816–863,920–940` now derives both endpoint entries from each stored edge and compares them with `TABLE_NODE_EDGES` alongside the v3 indexes. | Missing or extra reverse entries are detectable. Retain migration and update parity tests and explicitly test a missing reverse entry. |
| **P2-24** | `kg/src/engine/indexer.rs:173–184`. Discovery repeatedly uses `Vec::contains` before chunking begins. | Use a set or sort-and-deduplicate to avoid quadratic file discovery. |
| **P2-25** | **Partially addressed.** `kg/src/engine/invalidator.rs:162–212,308–354` updates the module index incrementally and uses file-level undo for edits, but each deletion still clones the full graph. | Use file-level undo for deletions too. Check rollback after failed writes and measure memory on deletion-heavy catch-up. |
| **P2-26** | `kg/src/storage/transaction.rs:304–325`. Updating each file index rescans all nodes in the batch. Chunking limits batch size but the repeated scan remains. | Group incoming nodes by file once before applying the transaction. |
| **P2-27** | `src/codegraph/mod.rs:97–115`. Merge changed-path collection includes unchanged files from the resulting tree. | Compare blob identities and submit only changed, deleted, and conflicted paths. |
| **P2-28** | `kg/src/engine/vcs_hook.rs:395–457`. Standalone Rusty discovery invokes Git-compatible commands such as `diff-tree` that Rusty's CLI does not fully implement. | Use a Rusty-specific discovery adapter or require explicit path input with an actionable message. |
| **P2-29** | `kg/src/parser/tree_sitter_adapter.rs:239–245,395–426`. Parser recovery and skipped duplicate definitions can reduce symbol coverage without prominent diagnostics. | Report parse errors, skipped definitions, and coverage statistics per language. |
| **P2-30** | `kg/src/engine/enrich.rs:148–201`. Ambiguous import candidates can be selected using path ordering and directory depth. | Preserve unresolved ambiguity or expose lower confidence instead of presenting deterministic guesses as authoritative. |
| **P2-31** | `kg/src/resolver/linker.rs:296–325`. Multiple call sites between the same caller and target are reduced to one preferred edge. | Preserve call-site multiplicity separately when precise reference locations are required. |

---

## 8. MCP server and query engine

MCP now opens an existing store for each query, retries transient writer contention and caches metadata instead of requiring a complete graph snapshot (`kg/src/mcp/server.rs:228–247`, `kg/src/mcp/snapshot.rs:197–294`). File-based impact queries use the persistent file index. This improves the read path but does not resolve cache identity or traversal limits.

| ID | Issue and impact | Recommended solution |
|---|---|---|
| **P1-39** | `kg/src/mcp/server.rs:45–58`. Request size is checked after `read_until` has already accumulated the entire line. The advertised 1 MiB limit does not bound input allocation. | Implement bounded incremental framing and discard oversized frames without buffering them completely. |
| **P1-40** | `kg/src/mcp/snapshot.rs:201–235,252–279`. File time and length are sampled before acquiring the shared lock. A writer finishing during retries can leave a fresh query paired with an old state token. A change to `STALE` alone bypasses the metadata refresh. | Read a committed generation under the lock, recheck the sentinel on every request and include freshness in the state token. Test a writer finishing during retry and a sentinel-only change with `if_state`. |
| **P1-41** | `kg/src/mcp/tools.rs:561–608,670–719`. Pagination slices a query result that has already been limited. A cursor can point beyond the initially retrieved result. | Implement traversal-aware pagination or distinguish result exhaustion from graph truncation. |
| **P1-42** | `kg/src/mcp/tools.rs:1206–1322`. Structured responses can be replaced with a small truncation envelope before the adaptive page-size check. | Measure candidate output before truncation and reduce page size until useful structured content fits. |
| **P2-32** | `kg/src/mcp/server.rs:119–134`. Cancellation notifications accumulate identifiers, while synchronous processing cannot interrupt an active query. | Use bounded cancellation tracking and cooperative cancellation for ongoing operations. |
| **P2-33** | `kg/src/mcp/tools.rs:958–1065`. Diff-impact analysis can perform a separate traversal for each resolved symbol. | Deduplicate roots, apply aggregate work limits, and use shared multi-root traversal. |
| **P2-34** | `kg/src/query/callchain.rs:86–160`, `kg/src/query/source.rs:206–211`. Depth and returned paths are bounded, but the queue, distance map, equal-depth predecessors and each fetched adjacency list can grow much larger. | Introduce visited-node, edge, predecessor and execution budgets. Test a wide layered graph and report exhaustion separately from no path. |
| **P2-35** | **Partially addressed.** `src/codegraph/mod.rs:690–707` now streams exports. The default still collects every included URI and pre-counts edges (`kg/src/query/export.rs:215–244`); standalone `kg` still builds a report (`kg/src/main.rs:597–605`). | Skip the membership set when all nodes are included, stream standalone output too and measure peak RSS at increasing graph sizes while preserving byte parity. |
| **P2-36** | `kg/src/mcp/tools.rs:402–431`. Matching `if_state` returns an unchanged response before tool-specific argument validation. | Validate the requested operation first and associate cache validation with the query identity. |
| **P2-51** | `kg/src/engine/mod.rs:257–264`, `kg/src/query/mod.rs:285–294,425–448`, `src/codegraph/mod.rs:748–751`. Explicit lazy graph access and store-backed `export()` use `expect` on storage errors. A failed stats read can fall back to another failing read and panic. | Expose fallible graph access, propagate stats errors and prefer `try_export` or `export_to_writer`. With a malformed record, callers should receive a storage diagnostic rather than a panic. |

### Documentation and privacy

The tool-count discrepancy is fixed: `README.md:116,955–962` and `kg/src/mcp/server.rs:251–261` now agree on **seven tools**, including `kg_diff_impact`. The broad “no source code” language (`README.md:122,1391`) still needs qualification. Symbol responses can contain source-derived signatures and docstrings (`kg/src/mcp/tools.rs:1157–1167`).

Update documentation to describe exactly which source-derived information is exposed, including the existing sanitization and size limits.

---

## 9. Testing and quality assurance

### Full test matrix at `dcff087` — failed

Ran the complete Cargo test suites on Linux with Rust 1.100.1 on December 20, 2026. Both Rusty configurations ran sequentially to avoid shared binary conflicts. The first KG run used its own target directory alongside Rusty. `--no-fail-fast` allowed all remaining targets and doctests to finish after the failure. `-j 2` limits build jobs; test threads used the harness default.

| Configuration | Unit passed | Integration passed | Doctests passed | Total passed | Failed | Ignored | Exit |
|---|---:|---:|---:|---:|---:|---:|---:|
| Rusty, default (`knowledge-graph` enabled) | 257 | 61 | 0 | **318** | 0 | 0 | 0 |
| Rusty, `--no-default-features` | 209 | 24 | 0 | **233** | 0 | 0 | 0 |
| Standalone KG | 341 | 26 | 3 | **370** | **1** | 0 | 101 |
| **Primary matrix** | **807** | **111** | **3** | **921** | **1** | **0** | — |

These are **922 test executions**, including tests shared across Rusty configurations. Reruns and earlier targeted checks are excluded. No tests were filtered out of the primary matrix. This run does not verify Rust 1.88 compatibility, measure release performance or run extended fuzzing.

```sh
cargo test --locked --offline --no-fail-fast -j 2
cargo test --locked --offline --no-fail-fast -j 2 --no-default-features
cargo test --locked --offline --no-fail-fast -j 2 --manifest-path kg/Cargo.toml
```

**Coverage and warnings.** Rusty's CLI, diff and ignore integration suites passed in both configurations. All 39 graph-enabled and both graph-disabled integration tests passed. KG's library, CLI, crash consistency, fuzz smoke, MCP stdio, property, migration and doctest targets passed. Only `phase3_regressions` failed. Cargo reported unused graph configuration and test helpers in the graph-disabled build and an unused `memmap2` dependency in `kg/Cargo.toml:48`.

### P2-55. MCP transient-writer retry test fails under normal test scheduling

**Observed:** `mcp_query_retries_through_transient_writer_lock` failed in both complete KG runs, including a repeat with no Rusty suite running alongside it. Both runs finished **370 passed, 1 failed**. The reader unwrapped `Err(Busy)` at `kg/tests/phase3_regressions.rs:411`; the later panic at line 418 is the parent joining that failed thread, not a second failed test.

| Diagnostic rerun | Result |
|---|---|
| `cargo test --locked --offline -j 2 --manifest-path kg/Cargo.toml --test phase3_regressions mcp_query_retries_through_transient_writer_lock -- --exact --nocapture` | 1 passed, 5 filtered out |
| `cargo test --locked --offline -j 2 --manifest-path kg/Cargo.toml --test phase3_regressions -- --test-threads=1` | 6 passed, 0 failed |

**Interpretation:** the test starts both threads at a barrier, sleeps for 120 ms, then drops the writer (`kg/tests/phase3_regressions.rs:396–418`). The reader shares five 50 ms retry delays between lock acquisition and database opening (`kg/src/mcp/snapshot.rs:29–30,215–235,282–286`). The barrier does not guarantee when the writer finishes releasing its lock. The results suggest timing sensitivity, but do not identify which step exhausted the retries. In production, the MCP handler turns `Busy` into a retryable tool error (`kg/src/mcp/server.rs:240–244`); the observed panic is in the test.

**Fix and acceptance check:** synchronize writer release with the reader's first observed contention using a test-only signal. Test retry exhaustion separately using a controlled clock or injected retry delay. Log elapsed time and the failing step on timeout. Require the normal parallel suite to pass repeatedly, with both successful retry and sustained-contention behavior covered. Serial execution is a diagnostic, not a fix.

### What the new tests establish

- The previously failing `graph_tests::p1_non_utf8_file_does_not_wedge_cursor` passed in the default suite, as did the chunked skip test. This supports closing P1-29. It does not test the later unrelated commit in P1-46.
- `test_chunked_rebuild_failure_keeps_old_graph_and_cursor` passed **because it asserts** a smaller persisted graph with the old cursor and `stale=false` after an injected failure. That result confirms P1-44; a green test alone does not establish safe recovery.
- `kg/tests/phase3_regressions.rs:121–321` exercises secondary-index parity, compressed records, store-backed queries and streaming output. `kg/src/storage/db.rs:1727–1837` covers v2→v3 backfill.
- `kg/tests/phase3_regressions.rs:381–458` exercises transient writer contention and repeatability across two default chunked builds. The distinct single-batch comparison is in `kg/src/engine/indexer.rs:1042–1112`. The adjacent failure test exposes P1-44.
- `src/codegraph/hooks.rs:734–877` drains a fixed target by explicitly repeating calls. Test the real command sequence where a later commit changes that target before completion. `tests/codegraph.rs:931–989,1484–1605` adds rebase and benchmark integration coverage.

### Missing regression coverage at `dcff087`

| Area | Required coverage |
|---|---|
| Checkout | Staged additions, staged modifications, staged deletions, interrupted checkout |
| Merge | Untracked conflict destinations, delete/modify resolution, criss-cross history |
| Rebase | Interruption before state persistence, replay collisions, mixed encodings |
| Stash | Actual push/apply/pop operations, interrupted restoration, cross-branch application |
| Remote | Partial batches, invalid payloads, missing descendants, failed ref updates |
| Authentication | Server isolation, failed secure credential writes, logout behavior |
| Recovery | Corrupted backups, changed files after interruption, repeated recovery |
| Diff | Unicode, missing final newline, overlapping hunks, patch application |
| Graph | Reopen after each failed rebuild phase, retarget a partial plan, add a previously missing callee, check stale state after unrelated commits |
| MCP | Oversized input framing, pagination exhaustion, cancellation, stale sentinel changes and state identity during writer retries |
| Graph benchmark | Reject same-path baseline replacement, mismatched fixtures and false parity flags even when timings improve |

### Specific test-quality findings

#### P2-37. Concurrent-reader test is sequential

**Partially addressed.** `kg/src/engine/lock.rs:88–127` now tests overlapping advisory locks and writer exclusion. `tests/codegraph.rs:1083–1111` still drops the first engine before opening the second. Sequential reopening does not establish that two database-backed queries can coexist.

**Fix:** Keep both readers alive concurrently and execute queries from multiple processes.

#### P2-38. Crash test relies on timing

`kg/tests/crash_consistency.rs:25–45` sleeps for 200 milliseconds before killing the writer. A run with zero committed batches can satisfy its assertions.

**Fix:** Synchronize with the writer and require evidence of a committed batch before fault injection.

#### P2-39. MCP fuzzing checks parsing rather than actual framing

`kg/fuzz/fuzz_targets/mcp_framing.rs:5–12` invokes the JSON-RPC parser directly.

**Fix:** Add a target covering the real bounded stream reader and multiple-request sessions.

#### P2-40. Build configurations require isolated artifacts

Previous simultaneous integration builds with different graph feature configurations interfered through the same executable path.

**Fix:** Use separate target directories or sequential feature-matrix execution.

---

## 10. Performance and benchmarks

### 10.1. Rusty diff versus Git

Recorded results from `benchmarks/diff/results/latest.json`:

| Scenario | Rusty | Git | Git/Rusty ratio |
|---|---:|---:|---:|
| Small working tree | 5.12 ms | 3.71 ms | 0.72× |
| Many unchanged files | 10.84 ms | 4.77 ms | 0.44× |
| Single large file | 64.43 ms | 53.26 ms | 0.83× |
| Rename-heavy | 10.37 ms | 5.97 ms | 0.58× |
| Mixed commit range | 6.03 ms | 5.11 ms | 0.85× |

Git recorded lower wall-clock time in all five measured scenarios.

#### P2-41. Rename comparison is not equivalent

**File:** `benchmarks/diff/run_benchmark.py:220–228,252–264`

The benchmark enables Git's rename detection while Rusty's rename flag is absent from the scenario. The renamed destination files also remain untracked during that worktree comparison.

The tools therefore process different effective changes.

#### P2-42. Correctness comparison covers only two scenarios

**File:** `benchmarks/diff/run_benchmark.py:380–401`

Commit-range and rename scenarios are excluded from parity validation. The recorded results contain parity measurements for only two of five scenarios.

#### P2-43. Large-file fixture metadata is inaccurate

**File:** `benchmarks/diff/run_benchmark.py:71–77,155–175,230–238`

The nominal 60,000-line generator expands some iterations into multiple lines, producing 69,350 actual lines. The single-file scenario also repeatedly rewrites the same file and records 120 changed items.

#### P2-44. Memory measurements are missing

All recorded peak-RSS values are null.

#### Recommended benchmark improvements

- Validate equivalent input changes before timing.
- Measure equivalent rename modes.
- Record actual files and lines changed.
- Include peak memory.
- Record software versions and commit identifiers.
- Publish median, p95, and variability.
- Include cold-cache and warm-cache runs.
- Require correctness checks before accepting performance results.

### 10.2. Knowledge graph token efficiency

Recorded results from `benchmarks/kg_tokens/results/latest_offline.json`:

| Task | Without KG | With KG | Savings | Term coverage |
|---|---:|---:|---:|---:|
| Repository overview | 19,097 | 1,157 | 93.9% | 33.3% |
| Commit impact | 12,874 | 64 | 99.5% | 100% |
| Reconciliation neighborhood | 17,244 | 8,567 | 50.3% | 100% |
| Diff-tree impact | 17,244 | 173 | 99.0% | 50% |
| Commit dry-run feature | 10,203 | 973 | 90.5% | 100% |
| Status JSON feature | 13,071 | 466 | 96.4% | 100% |
| **Total** | **89,733** | **11,400** | **87.3%** | — |

The results demonstrate a promising reduction in estimated context size.

However, the measurement uses approximately four characters per token and predetermined baseline files. The accuracy metric checks expected terms rather than complete answers (`benchmarks/kg_tokens/run_benchmark.py:55–57,77–82,90–135`).

#### Recommended improvement

Use actual model tokenizers, representative agent traces, task-level correctness evaluation, and comparable retrieval strategies.

Report the result as **87.3% estimated context reduction across six offline benchmark tasks**.

### 10.3. Knowledge graph performance

Historical measurements reported in `README.md:1235–1254`. They predate the new storage and query paths. They are not fresh measurements of `dcff087` or output from `rusty graph bench`.

| Metric | Target | Recorded | Status |
|---|---:|---:|---|
| Cold indexing | 1.5 s | 329 ms | Pass |
| Incremental update | 8 ms | 16.7 ms | Miss |
| Hash-gated update | 500 µs | 18.1 µs | Pass |
| Neighborhood | 300 µs | 87.5 µs | Pass |
| Blast radius | 5 ms | 1.15 ms | Pass |
| Overview | 20 ms | 3.77 ms | Pass |
| Peak heap | 30 MiB | 53.2 MiB | Miss |

#### Additional benchmark issues

- `kg/benches/indexing.rs:61–67` replaces a 25-function fixture file with a single-function file rather than modifying only one function body.
- `kg/benches/query.rs:60–70` labels a benchmark as 1,000 impacted nodes, but the configured synthetic graph topology (`kg/src/testing.rs:286–303`) and depth allow at most 424 distinct non-root predecessors.
- Benchmark fixtures should assert their expected workloads before measurements begin.

### 10.4. New `rusty graph bench` suite

The new command creates synthetic repositories, runs workloads in subprocesses, reports latency distributions and peak RSS, and compares saved schema-v3 reports (`README.md:1256–1292`, `src/codegraph/bench.rs:380–605,658–727`). It adds useful comparisons for indexed lookups, store-backed queries, streaming export, rebuilds, catch-up, compression and parse caching. Its four query tasks across four formats use an estimate based on **bytes** divided by four. Do not combine those estimates with the six offline tasks in §10.2 or infer a speedup from the presence of a benchmark.

#### P2-52. Saving a baseline can overwrite the comparison input

**Evidence:** `src/codegraph/bench.rs:312–350`. `--save-baseline` writes the current report before `--baseline` is read. When both refer to the same file, the previous measurement is lost and the gate compares the current run against itself.

**Fix and check:** resolve input and output identities before running, reject aliases, read the reference first and atomically publish an approved replacement only after validation. Test equivalent relative paths and verify the original file survives a rejected comparison. A regression should not pass because the reference changed.

#### P2-53. Matching schemas do not guarantee comparable workloads

**Evidence:** `src/codegraph/bench.rs:66–67,508–509,545–566,1016–1029,1076,2376–2427,2634–2673`. The comparison checks schema and metric names but not fixture size, functions per file, chunk size or sampling policy. A “100 files” hook can process fewer files on a small fixture. Rebuild, merge and catch-up timings use at most five measured samples, and batched percentiles describe averages per batch.

**Fix and check:** record effective batch sizes and a workload identifier; reject incompatible reports or require an explicit exploratory comparison. Test different fixture sizes under the same schema. Use more independent samples for release thresholds and report variability so fixture changes and timing noise are distinguishable from code regressions.

#### P2-54. A performance comparison can pass despite incorrect output

**Evidence:** `src/codegraph/bench.rs:620–656,672–727,1506–1531,2714–2843`. The report records query, export, graph and cache equivalence, but the comparison's `passed` flag depends on latency and token failures. The graph digest covers node identity, name, path and kind plus edge endpoints and kind. It omits fields such as source spans, signatures and edge confidence. Equal digests establish structural agreement only.

This matters for catch-up: `src/codegraph/bench.rs:2207–2227,2341–2355` changes a comment marker in modified files and constructs calls within each file. Skipping one of those body updates could leave its old content hash without changing the digest. Include a signature change, a cross-file call and a comparison of the stored hashes with the target tree.

**Fix and check:** require all correctness invariants before accepting a baseline, with an explicit reason for unsupported checks. Compare canonical query-visible records as well as topology. Inject a failed equivalence flag and a metadata-only difference; both should prevent a passing release comparison even if the measured runtime decreases.

---

## 11. Dependencies and packaging

### P1-43. Standalone KG dependency conflicts with the documented MSRV

**Files:** `kg/Cargo.toml:5`, `kg/Cargo.lock:1400`, `Cargo.lock:3044`

Both manifests advertise Rust 1.88.

The standalone KG lockfile resolves `tree-sitter-language 0.1.9`, whose locally cached registry metadata declares Rust 1.90. The root lockfile resolves version `0.1.7`.

#### Solution

Align the dependency resolution policy and verify both locked builds on the advertised minimum Rust version.

**Benefit:** Users can install Rusty and standalone KG with predictable toolchain requirements.

### P2-45. Yanked dependencies remain locked

Local Cargo registry metadata confirms the following yanked versions in both lockfiles:

| Dependency | Locked version |
|---|---|
| `serde` | `1.0.229` |
| `serde_core` | `1.0.229` |
| `serde_derive` | `1.0.229` |
| `pin-project-lite` | `0.2.17` |

Yanking alone does not establish a security vulnerability.

**Solution:** Move to supported compatible releases, verify serialization compatibility, and introduce automated dependency advisory checks.

### Additional packaging improvements

- Maintain a deliberate dependency synchronization strategy for Rusty and KG.
- Add `cargo audit` and `cargo deny` checks in CI.
- Review unused direct dependencies.
- Establish release versioning for repository formats and graph storage formats.
- Verify packaging of the local `kg` dependency before registry distribution.

### Licensing

The root license requires written permission. KG retains its `MIT OR Apache-2.0` declaration.

The root README explicitly recognizes separately licensed components. Preserve clear component boundaries and include appropriate license files in standalone distributions.

---

## 12. Documentation and repository hygiene

| ID | Issue | Recommended improvement |
|---|---|---|
| **P2-46** | `README.md:80,253,1384` describes atomic reference writes more broadly than implemented. | Document guarantees per operation until atomic handling is universal. |
| **P2-47** | `README.md:525` advertises direct tree comparisons, but the CLI revision parser does not resolve tree specifications. | Implement explicit tree syntax or update the command reference. |
| **P2-48** | `md/RUSTY_DIFF_MANUAL_TESTING.md:1069–1073` requires the optional `semantic` field and performs set membership before checking dictionary-shaped rename statuses. | Correct the validator and execute it as an automated contract test. |
| **P2-49** | `README.md:1222` describes CI benchmark enforcement. The local gate exists, but the KG workflows are ignored below `kg/.github/` and there is no tracked root workflow. | Commit root-level workflows for both projects. Run parity checks on PRs and compare equivalent workloads on a stable release runner. |
| **P2-50** | `benchmarks/kg_tokens/run_benchmark.py:146–190` provides live-model file tools with inconsistent repository-boundary checks. | Centralize canonical path containment and restrict live benchmark access to intended source files. |
| **P3-01** | A generated Python bytecode file is tracked under `benchmarks/diff/__pycache__/`. | Remove generated bytecode from version control and ignore Python cache directories. |
| **P3-02** | `test.rs` and `src/test.rs` contain unrelated Hello World programs. | Remove or relocate these files into intentional examples after confirming their purpose. |
| **P3-03** | Root `.gitignore` excludes documentation and duplicates `md/` rules. | Define a deliberate policy for tracked architecture documents, audits, and local notes. |
| **P3-04** | Root and standalone KG documentation use different build assumptions. | Validate all installation and benchmark commands from a clean checkout. |

---

## 13. Previous audit comparison

The original uppercase report at `md/AUDIT.md` reviewed commit `27d9a9a`. This table tracks those historical findings. The comparison with the previous lowercase report at `df4bbda` is in §1.

| Previous issue | Assessment at `dcff087` |
|---|---|
| Binary corruption during upload | Base64 transfer implemented |
| Remote path validation | Substantially improved; validation gaps remain |
| Checkout losing staged work | Still present |
| Checkout leaving old tracked files | Addressed through worktree restoration |
| Downloaded object verification | Partially addressed |
| Credential permissions | Partially addressed |
| Non-atomic index writes | Addressed |
| Non-atomic reference writes | Still present in several commands |
| Merge conflict dead end | Conflict state implemented; deletion edge cases remain |
| One request per object | Batch synchronization implemented |
| Ignored-directory traversal | Improved for add and status; diff remains inconsistent |
| Minimal testing | Substantially improved |
| Incorrect merge-base selection | Still present |
| Missing README and clone | Addressed |
| Missing commit author and timestamp | Addressed for new commits |
| Missing executable modes | Still present |
| Removing deleted files from index | Partially unresolved |
| Hidden merge ancestry in log | Multi-parent traversal implemented |

---

## 14. Recommended implementation roadmap

### Phase 0 — Protect user data

**Implementation at `e411ed5`:** [decisions, before/after comparisons, trade-offs and tests](PHASE_0_DECISIONS.md).

1. Prevent staged checkout loss.
2. Protect every merge and rebase destination.
3. Verify every downloaded object.
4. Require complete fetch connectivity.
5. Harden crash recovery preflight.
6. Bind credentials to authenticated servers.

**Completion criterion:** Ordinary operations and interrupted transfers cannot silently discard existing user work or publish unverified repository state.

### Phase 1 — Repository reliability

**Implementation:** [decisions, commit points, recovery procedures and tests](PHASE_1_DECISIONS.md).

1. Introduce shared repository mutation guards.
2. Standardize atomic object and reference publication.
3. Extend journaling to checkout, merge, rebase, and stash.
4. Centralize revision and path validation.
5. Correct merge-base selection.
6. Complete `fsck` root discovery.

**Completion criterion:** Every repository mutation has defined preconditions, commit points, and recovery behavior.

### Phase 2 — Knowledge graph correctness

**Implementation:** [decisions, snapshot semantics, maintenance commands and tests](PHASE_2_DECISIONS.md).

1. Publish verified rebuilds as complete generations and retain a recoverable previous store (P1-27, P1-44).
2. Reconcile partially applied plans when targets change. Persist exclusions and surface failed paths (P1-45–47).
3. Separate read-only and writable database opening, and propagate lazy read errors (P1-28, P2-51).
4. Unify committed-snapshot provenance and freshness across status, manual hooks, reset, MCP and semantic checks.
5. Re-resolve unchanged callers when definitions or imports change (P1-30).
6. Correct semantic merge report aggregation and reject incomplete live graphs (P1-35).

**Completion criterion:** Incremental indexing produces equivalent results to a full rebuild, with explicit reporting of incomplete coverage.

### Phase 3 — Diff and MCP correctness

**Implementation:** [decisions, diff JSON migration, MCP limits and tests](PHASE_3_DECISIONS.md).

1. Integrate ignore handling.
2. Preserve encoding and newline information.
3. Fix hunk boundaries and Unicode rendering.
4. Unify revision resolution.
5. Repair MCP pagination and bounded framing.
6. Establish query-wide resource budgets.

**Completion criterion:** Diff output faithfully represents changes, and MCP provides bounded, consistent responses.

### Phase 4 — Performance and scalability

**Implementation:** [decisions, benchmark migration, repeat measurements and tests](PHASE_4_DECISIONS.md).

1. Reduce unnecessary worktree reads.
2. Optimize rename detection and patience anchors.
3. Improve remote object traversal.
4. Reduce deletion-time graph cloning, repeated batch scans and export URI retention.
5. Correct benchmark fixtures and make correctness checks mandatory before comparing speed.
6. Protect baseline files, verify workload identity and collect repeatable post-pull measurements.

**Completion criterion:** Performance improvements are supported by equivalent workloads and reproducible measurements.

### Phase 5 — Release engineering

**Implementation:** [decisions, dependency review and verification](PHASE_5_DECISIONS.md) and [release checklist](../RELEASE.md).

1. Stabilize the MCP retry test (P2-55) and require the complete matrix to pass with normal test scheduling.
2. Establish root-level CI.
3. Verify MSRV and both feature configurations.
4. Update yanked dependencies.
5. Automate documentation examples.
6. Introduce release and compatibility policies.

**Completion criterion:** Both projects build on their declared toolchains, and releases have reproducible test and compatibility checks.

---

## 15. Final audit verdict

**Hold the release at `dcff087`.** Rusty passed both supported feature configurations on the tested toolchain. Standalone KG failed the same lock-retry test twice under default test scheduling. The successful isolated and serial reruns narrow the investigation but do not clear the full-suite failure.

The six P0 findings were source-review findings at `dcff087`, separate from the observed KG test failure. The baseline tests did not establish staged and untracked file preservation, recovery safety, complete verified history, or credential isolation.

**Conditions for revisiting the verdict:**

1. Fix P0-01–06 and demonstrate each protection with regression tests that check file contents, index and ref state, object connectivity and credential destination as applicable.
2. Prevent partial graph generations from being reported as fresh (P1-44). Reopen the store after injected failures and check snapshot completeness, not just internal index integrity.
3. Resolve P2-55 and pass the full §9 matrix under normal test scheduling. Verify the declared minimum toolchain separately before claiming Rust 1.88 support.
