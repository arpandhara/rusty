# Phase 5 — Release engineering

**Baseline:** `testing` at `2545256`. **Scope:** [audit §14](audit.md#phase-5--release-engineering),
excluding `src/tui/`. The original verdict and finding IDs describe `dcff087`.
The ongoing release procedure is in [RELEASE.md](../RELEASE.md).

## 1. Test contention, not scheduler timing

Phase 2 already replaced the race in P2-55. `kg/src/mcp/snapshot.rs`
releases a real writer from the first retry callback, and a second test
holds it for the entire budget and checks the busy result. The integration
test in `kg/tests/phase3_regressions.rs` also checks recovery after contention.
Keep these tests in the ordinary full suite. No retries, serial harness or
expanded production timeout are needed.

The separate crash-consistency test could pass without testing any durable
write: killing a child after 200 ms could leave the initial empty store.
The child now signals after committing its first batch. The parent waits
for that signal, detects child exit or a bounded timeout, kills the writer
and requires at least one full batch, a single file and no partial batch.

## 2. Run CI from the repository root

The [workflow](../.github/workflows/ci.yml) runs six independent test jobs,
locked source installs, executable documentation, Criterion fixtures,
benchmark parity and dependency checks. Standalone KG is packaged with
its README, locked dependencies, parser queries and both license texts.
The workflow has read-only repository permissions. Scheduled runs catch
advisories published after a merge.

For P2-49, hosted runners check output equivalence. Release comparisons
use the same idle machine, compiler, dimensions, sample policy and harness
for both builds. A fast but incorrect result fails before latency comparison.

## 3. Preserve Rust 1.88 support

KG's open `tree-sitter-language` range allowed standalone resolution to
select 0.1.9, requiring Rust 1.90 (P1-43). Pin 0.1.7, which Rusty already
used, in `kg/Cargo.toml`. Both lockfiles now select it. Review the pin when
changing grammars or MSRV. The supported matrix is Rusty default, Rusty
without default features, and standalone KG on Rust 1.88.0 and stable.
The minimum compiler also verifies the standalone package.

## 4. Review both dependency graphs

For P2-45, both locks move `serde`, `serde_core` and `serde_derive` from
1.0.229 to 1.0.230 and `pin-project-lite` from 0.2.17 to 0.2.19. Remove
KG's unused `memmap2` dependency; Rusty uses its own direct dependency.

The initial RustSec scan also found 17 vulnerability advisories in Rusty's
lock and three in KG's. Both now use `serde_json` 1.0.157. The root lock
also updates QUIC, TLS, URL parsing, runtime and platform dependencies.
The [deny policy](../deny.toml) documents one maintenance exception for
bincode 1.3.3. The separate `cargo audit` job keeps that warning visible.
Changing KG's fixed-width record encoding belongs in a versioned migration.

## 5. Execute the examples readers see

[The example runner](../scripts/check_examples.py) extracts named Bash
blocks from both READMEs and the [diff guide](RUSTY_DIFF_MANUAL_TESTING.md)
into a temporary environment. It checks the branch merge and Mermaid
export, standalone call chain and JSON export, then the plain, rename-aware
and semantic schema-2 documents. The validator checks optional semantic
fields, dictionary-shaped rename statuses, binary metadata and line
termination (P2-48). Rustdoc compiles and runs the KG embedding example.

Document per-operation write guarantees (P2-46), drop unsupported binary
distribution claims and install both projects from the same checkout
(P3-04). Track release records and the executable guide explicitly,
including the previously local Phase 3 record referenced by the audit.
Keep local notes ignored and remove generated Python bytecode (P3-01,
P3-03).

## 6. Verify upgrades separately from new installs

The [upgrade check](../scripts/check_upgrade.py) starts with a previous
executable, not data serialized by the candidate. It verifies a populated
graph, binary content, history, index and worktree across an upgrade.
The candidate must commit just the staged change and refresh the graph
from that commit. Pull requests use their base commit; release dispatches
select a compatible previous version.

Repository history, recovery records, KG storage, record envelopes, JSON
and MCP have distinct compatibility rules. There is no format bump in this
phase. The root path dependency remains a source-install arrangement;
release checks do not imply registry publication or permission to distribute.

## Verification

Local Linux x86-64 results with the final lockfiles, `--locked --offline
--no-fail-fast` and normal Rust test scheduling:

| Toolchain | Rusty default | Graph disabled | Standalone KG | Total |
|---|---:|---:|---:|---:|
| Rust 1.88.0 | 371 | 275 | 383 | 1,029 |
| Stable 1.100.1 | 371 | 275 | 383 | 1,029 |

**2,058 test executions**, zero failed, ignored or filtered out. Each KG
run includes the four doctests, both retry outcomes, integration recovery
and killed-writer verification. After a local linker kill and a temporary
filesystem quota error, builds ran one at a time using a disk-backed Cargo
target. `-j1` limited compiler jobs only. Completed suites were retained.

- `cargo audit` 0.23.0 and `cargo deny` 0.22.3 passed for both lockfiles
  (RustSec database `52ec8d597`). No vulnerabilities or yanked packages
  remained. The bincode maintenance warning above remains visible.
- Rust 1.88.0 packaged and verified standalone KG (88 files, using
  `--allow-dirty` for this uncommitted checkout). The archive includes
  both licenses, the README, lockfile and all eight parser query files.
- Locked release installs of `rusty`, `rty` and `kg` passed the README
  quick starts and the diff JSON contract. The installed candidate passed
  the repository and graph upgrade check against the Phase 4 executable
  verified by its recorded SHA-256.
- Seven Criterion smoke workloads, all eight diff parity scenarios and a
  24 × 4 synthetic graph correctness run passed. Single-sample smoke runs
  provide no new performance comparison.
- `actionlint` 1.7.12, changed-file Rust formatting, local document links
  and `git diff --check` passed. Hosted CI runs after publication.
