# Rusty Phase 0 — data preservation and remote integrity

**Baseline:** `testing` at `dcff087` · **Date:** 2026-12-20 · **Scope:** P0-01 through P0-06 in the [repository audit](audit.md). The TUI is outside this review.

Phase 0 gives each operation a point at which it must stop rather than guess. Checkout checks staged work before switching. Merge and rebase check the paths they will actually write. Fetch verifies the reachable object graph before publishing refs. Reset recovery checks its evidence before restoring anything. Authenticated requests check their destination before attaching credentials.

The **before** columns describe the audited source at `dcff087`. The **after** columns describe Phase 0 at `e411ed5`. The evidence below comes from regression tests in isolated repositories, with loopback servers for network tests. [Phase 1](PHASE_1_DECISIONS.md) extends these protections to multi-file publication and recovery.

## P0-01 — Refuse checkout when the index differs from HEAD

**Context.** Checkout rebuilds the entire index from the destination tree. The index can contain the only association between a staged file's name and its blob.

**What was wrong.** A file matching the index passed the worktree check even if it was newly staged or modified relative to HEAD. A staged deletion was invisible to a loop over the remaining entries. Looking up a remote branch also created its local ref before checking safety.

**Decision and implementation.** Under the repository lock, resolve the target without creating a ref. Compare the index's complete path/hash mapping with HEAD, using an empty tree for unborn HEAD. Reject differences, missing or modified tracked files, unsafe destinations and missing target blobs before restoration. After restoring the worktree and saving the index, create the local tracking ref if needed and write HEAD atomically.

| Before | After |
|---|---|
| Staged additions, modifications or deletions could be lost. | Checkout refuses and leaves the index and worktree available to commit or stash. |
| A failed safety check could leave a new local branch. | Preflight refusal leaves HEAD and local branch names alone. |

**Trade-offs.** Even compatible staged changes block checkout. Comparing HEAD and the index costs a tree read. An I/O failure during application can still interrupt a multi-file switch; a checkout journal belongs to Phase 1.

**Evidence.** `tests/phase0.rs::checkout_preserves_staged_add_modify_and_delete_before_tracking` compares file, index and HEAD bytes and checks that the local tracking branch was never created. Implementation: `src/checkout.rs`, `src/state/worktree.rs`.

## P0-02 — Check every write, including conflict files and replay steps

**Context.** The clean result tree is only part of a merge's output. A rebase also moves through intermediate trees whose files may not exist at either endpoint.

**What was wrong.** If our side deleted a path that their side modified, the incoming file could be written over an untracked replacement. Rebase checked the initial destination but missed later writes. Worktree writes also removed a predictable temporary sibling on the assumption that Rusty owned it.

**Decision and implementation.** Check tracked removals, planned files, conflict-only paths and ancestors against the current index and filesystem. Reject untracked occupants, symlinks, blocking parents and contradictory file/directory targets. Perform the check before writing merge state, at the initial rebase switch, before each replay and on restoration during skip or abort. Recheck cleanliness on replay. Use exclusive randomized sibling files for worktree writes and persist them atomically. Only clean up temporary files created by this writer.

| Before | After |
|---|---|
| A delete/modify collision could be noticed only after other files changed. | An occupied conflict destination blocks the entire merge or replay step before its first worktree write. |
| Only the initial rebase tree was checked. | An intermediate addition is protected even when the final commit deletes it again. |
| A matching temporary filename was treated as proof of ownership. | Existing lookalike files survive writes and recovery. |

**Trade-offs.** Rechecking each replay costs filesystem reads. A directory occupying a file destination is conservatively refused. A late collision can leave an in-progress rebase at its last safe step; move the blocking file aside and use `rusty rebase --continue`, or use `rusty rebase --abort`. A crash can leave an unused temporary file.

**Evidence.** `tests/phase0.rs` covers delete/modify merge refusal, clean and conflict-only replay collisions, abort after a blocked replay, an untracked parent and a temporary-name lookalike. Implementation: `src/merge.rs`, `src/rebase.rs`, `src/state/worktree.rs`, `src/state/index.rs`.

## P0-03 — Verify decoded bytes against the requested object

**Context.** Rusty identifies an object by the SHA-256 of its exact bytes. The wire protocol supports explicitly marked Base64, legacy unmarked Base64 and raw UTF-8.

**What was wrong.** Marked Base64 returned immediately after decoding. A valid encoding of the wrong content could be saved under a trusted hash. A server-supplied hash or type alone did not establish that the object was requested.

**Decision and implementation.** Require the response hash to be a member of the requested set for the expected type. For unmarked data, accept raw bytes only if their digest matches; otherwise try Base64. Require marked data to decode as Base64 and match the digest. Reject unknown encodings. Validate the structure and outgoing links of downloaded commits and trees before publishing each object via the atomic writer.

| Before | After |
|---|---|
| Valid Base64 could store the wrong bytes. | A digest mismatch aborts the batch and the bad object never appears in the store. |
| Response metadata could select an unexpected object. | The requested type and digest constrain the destination. |

**Trade-offs.** Verification costs CPU and the verified batch is held in memory. Legacy compatibility can require two digest checks. SHA-256 establishes byte identity; it does not establish who authored a commit.

**Evidence.** `src/remote.rs` tests marked corruption, malformed Base64, binary and legacy round trips, duplicate, unsolicited, missing and wrong-type responses. `tests/phase0.rs` checks the store and refs after corrupt content. Implementation: `src/remote.rs`, `src/fetch.rs`, `src/commit.rs`.

## P0-04 — Verify all reachable history before updating or pruning refs

**Context.** A fetch may stop after caching a commit or tree but before its descendants arrive. Multiple tips can share ancestors, and equal byte sequences can appear in different typed stores.

**What was wrong.** Existence was treated as proof of connectivity. Partial responses, malformed entries and failed individual downloads could be skipped. An invalid branch list could look like an empty repository and trigger pruning.

**Decision and implementation.** Parse the complete advertisement, reject invalid, duplicate or conflicting refs and validate tracking destinations. Start an iterative traversal at every advertised tip. Deduplicate by `(kind, hash)`, rehash cached bytes, parse both modern and legacy parent links, and walk every tree entry. Request missing objects in groups of up to 100 per type. Require exactly one valid result per requested ID. Use individual downloads only when batch retrieval is unsupported (HTTP 404, 405 or 501); propagate individual failures. Publish tracking refs atomically one file at a time, then prune, only after traversal succeeds.

| Before | After |
|---|---|
| Partial history could advance refs and remain incomplete on retry. | Failed validation leaves tracking refs intact. A retry walks cached parents and fetches missing children. |
| Malformed branch data could imply that every branch was deleted. | Only a valid, explicitly empty branch list means an empty remote. |
| A cached filename was sufficient. | Corrupt cache entries stop fetch and identify the offending object. |

**Trade-offs.** Warm fetches now read all reachable objects. Verified objects can remain cached after a later error. Missing objects are retried; existing corrupt bytes are preserved for diagnosis. Atomic publication is per ref, so an I/O failure during final publication can leave some validated refs updated. A multi-ref transaction is separate work.

**Evidence.** The loopback fetch test in `tests/phase0.rs` exercises an omitted blob, wrong bytes, failed fallback, successful retry, pruning, cache corruption and malformed refs. `src/fetch.rs` tests legacy parents and identical hashes in two typed stores. Implementation: `src/fetch.rs`, `src/remote.rs`, `src/commit.rs`.

## P0-05 — Validate recovery before changing any destination

**Context.** An interrupted reset rolls back before its durable commit marker and rolls forward afterward. A user can edit files between the crash and the next command.

**What was wrong.** Rollback cleared paths before verifying all required backups. Both directions could overwrite newer edits. A later corrupt backup could leave earlier files already removed.

**Decision and implementation.** Run a shared preflight under the recovery lock for immediate rollback, startup rollback and committed replay. Check operation IDs, selected destinations, paths, backup coverage, exact backup locations and required checksums. Compare the index, ref and previous-reset pointer with the original and planned states where applicable. Validate roll-forward target blobs. Check each affected worktree path, including file/directory transitions, before restoring anything. Remove only operation-created paths during rollback and atomically replace modified files.

| Before | After |
|---|---|
| A corrupt second backup could be discovered after clearing the first file. | Preflight rejects the operation and retains the active journal and backups. |
| Recovery could replace intervening edits. | Unexpected regular-file contents stay in place. Recovery saves a separate copy and stops. |
| Replacing a modified file required clearing its path first. | The original is restored by atomic replacement. |

**Where edits go.** Rescue copies use `.rusty/recovery/<operation-id>/<sha256>/<relative-path>`, outside the operation cleanup directory. A retry reuses an identical copy and refuses to overwrite a different one. Inspect the reported path and `.rusty/operations/active.json` before reconciling the affected state. If copying fails, recovery stops with the working file still in place.

**Trade-offs.** Recovery now reads backups and current content before replay and may require extra disk space. Missing checksums, unexpected deletions, unsafe paths or ambiguous metadata require manual intervention. Content equal to an original or planned version is indistinguishable from that version. A repository lock cannot stop an external editor from writing after preflight.

**Evidence.** `src/state/operation.rs` tests both recovery directions with later edits, a corrupt second backup, a redirected backup path and a newer index. Existing tests exercise file/directory transitions, ref restoration and committed replay. Implementation: `src/state/operation/preflight.rs`, `src/state/operation.rs`, `src/state/worktree.rs`.

## P0-06 — Scope credentials to the authenticated origin

**Context.** A repository chooses its remote URL, while login credentials belong to the user. A repository configuration change must not authorize a new server to receive a token.

**What was wrong.** Remote helpers attached bearer and custom authentication headers independently of the saved login server. Automatic redirects could also forward sensitive headers or a login request body.

**Decision and implementation.** Parse and normalize the login and destination origins (scheme, host and effective port). Check the configured origin when loading credentials and the final URL before constructing each authenticated request. Centralize headers and disable redirects for login and remote requests. Require HTTPS except for `localhost` and literal loopback addresses, bypass proxies for local HTTP, and reject embedded credentials, queries and fragments. New logins store the normalized origin; existing server URLs are normalized on use.

| Before | After |
|---|---|
| A different host or port could receive credentials from the current login. | Mismatched origins fail before network access. Repository paths on the same origin are allowed. |
| Plain HTTP and redirects could carry secrets elsewhere. | Non-local HTTP is rejected. Redirects are returned to the caller without following them. |

**Trade-offs.** Users must configure the final endpoint directly, even for same-origin redirects. Rusty still has one active login; switching origins requires logging in again. Local HTTP is intended for development. Credential storage and interactive token entry are separate concerns.

**Evidence.** `src/auth.rs` tests normalization, port and scheme changes, lookalike hosts and loopback exceptions. `tests/phase0.rs` uses separate listeners to check mismatched push/fetch destinations and HTTP 307 redirects of both authenticated fetch and login. Implementation: `src/auth.rs`, `src/remote.rs`, `src/fetch.rs`, `src/push.rs`.

## Verification

At `e411ed5` the default Rusty suite passed **333** tests and the graph-disabled suite passed **248**, including all seven Phase 0 CLI regressions in each configuration. Standalone KG passed **370** and failed **1**. There were no ignored tests. The failure was the same `Busy` error at `kg/tests/phase3_regressions.rs:411` in `mcp_query_retries_through_transient_writer_lock` as at `dcff087`.

Run the suites sequentially from the repository root:

```sh
cargo test --locked --offline --no-fail-fast -j 2
cargo test --locked --offline --no-fail-fast -j 2 --no-default-features
cargo test --locked --offline --no-fail-fast -j 2 --manifest-path kg/Cargo.toml
```
