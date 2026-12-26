<div align="center">

<img src="./Rusty%20Speed%20Crab%20Logo.png" alt="Rusty the speed crab" width="300" />

# Rusty

### A content-addressed, crash-safe distributed VCS with a built-in code knowledge graph — written in Rust.

**Git-like version control · Semantic code intelligence · Read-only MCP server · Ratatui terminal UI**

[![Rust](https://img.shields.io/badge/Rust-2024%20Edition-orange?logo=rust&style=flat-square)](https://www.rust-lang.org/)
[![MSRV](https://img.shields.io/badge/MSRV-1.88-blue?style=flat-square)](https://www.rust-lang.org/)
[![License: Permission required](https://img.shields.io/badge/License-Permission%20required-orange.svg?style=flat-square)](./LICENSE)
[![TUI](https://img.shields.io/badge/TUI-Ratatui%200.30-purple?style=flat-square)](https://github.com/ratatui-org/ratatui)
[![Storage](https://img.shields.io/badge/Graph-redb-9cf?style=flat-square)](https://github.com/cberner/redb)
[![MCP](https://img.shields.io/badge/MCP-stdio%20%2F%20JSON--RPC-ff69b4?style=flat-square)](https://modelcontextprotocol.io/)
[![Platform](https://img.shields.io/badge/Platform-Linux%20%7C%20macOS%20%7C%20Windows-lightgrey?style=flat-square)](#platform-support)

[Overview](#overview) · [Features](#features) · [Architecture](#architecture) · [Install](#installation) · [Quick Start](#quick-start) · [CLI Reference](#cli-reference) · [Knowledge Graph](#knowledge-graph) · [MCP Guide](#mcp-guide) · [Testing](#testing) · [Benchmarks](#benchmarks) · [Limitations](#design-decisions-and-current-limitations) · [License](#license)

</div>

---

## Table of Contents

1. [Overview](#overview)
2. [Features](#features)
3. [Architecture](#architecture)
   - [High-level design](#high-level-design)
   - [Repository anatomy](#repository-anatomy)
   - [The object model](#the-object-model)
   - [Crash safety and the operation journal](#crash-safety-and-the-operation-journal)
4. [Installation](#installation)
5. [Quick Start](#quick-start)
6. [CLI Reference](#cli-reference)
   - [Command and flag shortcuts](#command-and-flag-shortcuts)
   - [Repository setup and inspection](#repository-setup-and-inspection)
   - [Staging and committing](#staging-and-committing)
   - [Comparing changes](#comparing-changes)
   - [Branching, checkout, and merging](#branching-checkout-and-merging)
   - [Blame, stash, and rebase](#blame-stash-and-rebase)
   - [Reset and recovery](#reset-and-recovery)
   - [Integrity auditing](#integrity-auditing)
   - [Remote and account](#remote-and-account)
   - [Knowledge-graph commands](#knowledge-graph-commands)
   - [Interactive TUI](#interactive-tui)
7. [Knowledge Graph](#knowledge-graph)
   - [How the graph stays current](#how-the-graph-stays-current)
   - [Schema](#schema)
   - [Configuration](#configuration)
   - [Semantic merge pre-check](#semantic-merge-pre-check)
   - [Querying](#querying)
   - [Exporting](#exporting)
8. [MCP Guide](#mcp-guide)
   - [Protocol](#protocol)
   - [Tools](#tools)
   - [Client configuration](#client-configuration)
   - [Safety limits](#safety-limits)
9. [Remote Synchronization Protocol](#remote-synchronization-protocol)
   - [Endpoints](#endpoints)
   - [Authentication](#authentication)
   - [Push, fetch, pull, and clone](#push-fetch-pull-and-clone)
10. [Testing](#testing)
11. [Benchmarks](#benchmarks)
12. [Configuration Reference](#configuration-reference)
13. [Security](#security)
14. [Troubleshooting](#troubleshooting)
15. [Design Decisions and Current Limitations](#design-decisions-and-current-limitations)
16. [Repository Layout and Reading Order](#repository-layout-and-reading-order)
17. [Contributing](#contributing)
18. [License](#license)

---

## Overview

**Rusty** is a from-scratch distributed version control system written in Rust. It implements the primitives you expect from a modern VCS — content-addressed blobs, trees, commits, refs, a staging index, branches, three-way merges, reset, crash recovery, integrity auditing, and a JSON REST remote protocol — and then adds something conventional VCSs do not: a **self-maintaining code knowledge graph** that understands symbols, calls, imports, types, and blast radius across four languages.

Rusty stores objects as JSON or raw bytes and refs as files. You can `cat`, `jq`, and `find` your way through a repository. See [crash safety](#crash-safety-and-the-operation-journal) for the guarantees of each operation and the [release policy](RELEASE.md) for format and toolchain compatibility.

The knowledge graph is **derived state**, not source of truth. It lives beside history under `.rusty/kg`, is rebuilt from the working tree on demand, and is kept in sync by the same lifecycle hooks that write commits and restore checkouts. If the graph fails, your history does not. If you do not want it, one flag turns it off.

**`rusty` is the primary command.** Use `rty` as a shorter name for the same CLI, including the TUI and knowledge graph. The embedded graph engine (`kg`) also has an optional standalone binary for benchmarking, standalone use, and MCP serving.

> **Design center:** correctness over cleverness, explainability over compression, and semantic context over raw line diffs.

---

## Features

### Version control

- **Content addressing with SHA-256** for blobs, trees, and commits.
- **JSON object model** — blobs are raw bytes; trees and commits are inspectable JSON.
- **Explicit three-lever reset** (`--move-ref`, `--index`, `--worktree`) with Git-compatible aliases and path-limited modes.
- **Crash-safe state changes** via atomic file replacement, plus a lock, durable operation journal, checksummed backups, and rollback/roll-forward recovery for reset.
- **Undo for ref-moving resets** with `rusty recover reset`.
- **Line-level diffing** with `rusty diff`: unified, side-by-side, JSON, diffstat, and numstat output; Myers, patience, histogram, minimal, and auto algorithms; rename detection; binary summaries; and optional knowledge-graph symbol/caller annotations (`--semantic`).
- **Integrity auditing** with `rusty fsck`, including connectivity-only checks, strict validation, JSON output, and `--lost-found` extraction.
- **Three-way merges** with deterministic conflict classification and a resumable merge state.
- **Branch-only checkout** with safe restores, untracked-collision checks, and automatic creation from `origin/<branch>`.
- **Remote sync** over a JSON REST protocol with batching, per-object fallback, remote-tracking refs, and credential storage.
- **Interactive Ratatui TUI** with dashboard, status, log, branches, merge, remote views, modals, mouse support, and captured command output.

### Code knowledge graph

- **Four languages:** Rust, Python, TypeScript/TSX, and Go, parsed with Tree-sitter.
- **Deterministic graph:** nodes for files, modules, types, functions, methods, fields, constants, and more; edges for containment, calls, instantiation, reads/writes, imports, re-exports, inheritance, implementations, and type flow.
- **Incremental by default:** content-hash gating makes unchanged files a no-op; each file update is one atomic `redb` transaction.
- **VCS-integrated:** automatically maintained on `init`, `commit`, `checkout`, `merge`, and merge-based `pull`.
- **Semantic merge pre-check:** detects same-symbol edits, caller impact, shared-file edits, and deleted symbols before a merge applies.
- **Bounded queries:** every traversal has depth, node, and output caps.
- **Explainable risk:** blast-radius reports include a risk level and the reasons behind it.
- **Multiple output formats:** compact text, JSON, DOT, Mermaid, Markdown.
- **Read-only MCP server:** exposes seven graph tools over stdio JSON-RPC 2.0.

### Operational properties

- **No daemon**, no network listener, no system service, no external database.
- **No shell execution** for remote operations; all HTTP goes through `reqwest`.
- **MCP data:** graph structure and indexed metadata, including source-derived signatures and docstrings.
- **Graceful degradation:** building with `--no-default-features` removes the graph, and every graph entry point reports that it is unavailable.
- **Panic boundary around graph hooks:** a graph panic can never unwind through a VCS operation.

---

## Architecture

### High-level design

```text
┌──────────────────────────────────────────────────────────────────────┐
│                           rusty / rty CLI                            │
│  clap parser · global --no-graph · subcommand dispatch               │
└───────────────┬──────────────────────────────────┬───────────────────┘
                │                                  │
                ▼                                  ▼
┌───────────────────────────────┐   ┌──────────────────────────────────┐
│        VCS core               │   │      Knowledge-graph layer       │
│                               │   │                                  │
│  objects  → SHA-256 store     │   │  config  → .rusty/config `kg`    │
│  index    → JSON staging map  │   │  hooks   → init/commit/checkout  │
│  tree     → directory catalogs│   │  merge   → semantic pre-check    │
│  commit   → manifests + refs  │   │  query   → neighborhood/impact   │
│  branch / checkout / merge    │   │  export  → JSON/DOT/Mermaid/MD   │
│  reset / journal / recovery   │   │  mcp     → stdio JSON-RPC        │
│  push / fetch / pull / clone  │   │                                  │
│  fsck / status / log          │   │  embedded `kg` crate             │
└───────────────┬───────────────┘   └────────────────┬─────────────────┘
                │                                    │
                ▼                                    ▼
        .rusty/objects, refs, index            .rusty/kg/manifest.json
        .rusty/operations, ledger              .rusty/kg/graph.redb
```

Rusty has two state domains:

1. **Authoritative history** under `.rusty/` — objects, refs, index, merge state, journal, ledger.
2. **Derived intelligence** under `.rusty/kg/` — a manifest and a `redb` graph store.

The VCS never reads the graph to decide history; the graph reads history and the working tree to provide context. Graph failure is non-fatal unless `kg.required` is set.

### Repository anatomy

`rusty init` creates the core skeleton:

```text
.rusty/
├── config                     # JSON: {"remotes": {...}, "kg": {...}}
├── HEAD                       # "ref: refs/heads/main" or a raw commit hash
├── index                      # JSON staging map: path -> {blob_hash}
├── objects/
│   ├── blobs/                 # raw file bytes, named by SHA-256
│   ├── trees/                 # JSON directory catalogs, named by SHA-256
│   └── commits/               # JSON commit manifests, named by SHA-256
└── refs/
    ├── heads/                 # local branches
    └── remotes/
        └── origin/            # remote-tracking branches
```

With the default `knowledge-graph` feature, `rusty init` also creates:

```text
.rusty/kg/
├── manifest.json              # store metadata, magic "KG_STORE", schema version
└── graph.redb                 # embedded graph database
```

These appear only when needed:

```text
.rusty/
├── MERGE_HEAD                 # commit being merged in
├── MERGE_STATE                # JSON conflict list
├── lock                       # PID + timestamp of the reset/recovery process
├── operations/
│   ├── active.json            # durable journal of an in-flight operation
│   └── <operation-id>/backups/
│       ├── files/...
│       ├── index
│       └── last-reset
├── ledger/
│   └── operations.jsonl       # append-only operation history
├── refs/recover/last-reset    # undo pointer for the last ref-moving reset
└── lost-found/
    ├── commits/               # dangling commits copied by fsck --lost-found
    └── other/                 # other dangling objects
```

### The object model

**Blobs.** `rusty hash-object <file>` reads a file, hashes its bytes with SHA-256, stores the bytes under `.rusty/objects/blobs/<hash>`, and prints the hash. The hash is the identity. Identical content is stored once.

**Trees.** `rusty write-tree` converts the index into one or more JSON tree objects and prints the root tree hash. A tree maps entry names to blob and subtree hashes. Entry names are validated against traversal and separator attacks before they are written or flattened.

**Commits.** A commit records a root tree hash, a message, and zero or more parent hashes. Author and timestamp are optional so older commits remain readable. `rusty commit -m "<message>"` reads the index, writes the tree, creates the commit, and advances the current branch ref.

**Refs and HEAD.** `HEAD` is either symbolic (`ref: refs/heads/main`) or detached (a raw commit hash). Branch tips are plain files under `refs/heads/`; remote-tracking tips live under `refs/remotes/origin/`. A ref file contains exactly one lowercase hex hash.

**The index.** `.rusty/index` is a JSON `BTreeMap<String, IndexEntry>`:

```json
{
  "entries": {
    "README.md": { "blob_hash": "a3f..." },
    "src/main.rs": { "blob_hash": "9c2..." }
  }
}
```

It records what the next commit will contain, not what is on disk. `rusty status` compares three snapshots: `HEAD`, the index, and the working tree.

**Configuration.** `.rusty/config` is JSON. It stores remotes and the optional knowledge-graph section:

```json
{
  "remotes": {
    "origin": "http://localhost:3000/repos/alice/demo"
  },
  "kg": {
    "enabled": true,
    "semantic_check": "warn"
  }
}
```

`rusty remote add` is the only writer for the `remotes` object. Most remote commands currently assume the name `origin`.

### Crash safety and the operation journal

Index saves and branch creation use atomic file replacement: write a temporary sibling, sync the file and rename it into place. Parent-directory sync is best effort on Unix. Commit, checkout, fetch-ref publication, merge and rebase use a repository lock and a separate undo journal (`transactions/active.json`) for multi-file steps. Run `rusty recover operation` to recover an interrupted step. Readers can observe different files at different stages of a step.

Reset can touch the ref, the index, and the working tree in one command, so it adds a full transaction on top of atomic writes:

1. **Acquire the repository lock** (`.rusty/lock`). Stale locks are reclaimed by PID check.
2. **Plan.** Compute every read, write, and delete before touching the working tree.
3. **Write a journal** (`operations/active.json`) and checksummed backups.
4. **Apply.** Write files atomically and advance the journal after each phase.
5. **Record.** Append a ledger entry and clear the journal.

Before a reset or recovery proceeds, an existing journal triggers recovery:

- **Rollback** when the operation had not passed its point of no return.
- **Roll-forward** when it had.

`rusty reset` is the most safety-sensitive command, so it has the richest model:

- `--dry-run` prints the plan without mutating.
- `--json` emits the plan and stops.
- `--yes` skips interactive confirmation.
- Path-limited reset uses `-- <paths>` after the destination flags.
- Conflicting or unsafe paths are reported before anything is applied.
- The last ref-moving reset can be undone with `rusty recover reset`.

There is **no implicit mixed mode**. `rusty reset <target>` alone is rejected; you must choose at least one destination:

```bash
rusty reset --soft   <target>   # alias for --move-ref
rusty reset --mixed  <target>   # alias for --move-ref --index
rusty reset --hard   <target>   # alias for --move-ref --index --worktree
rusty reset --index    -- <paths>
rusty reset --worktree -- <paths>
```

---

## Installation

### Requirements

| Requirement | Why |
|---|---|
| **Rust 1.88+** (edition 2024) | The crate uses modern Rust and `rust-version = "1.88"`. |
| **Cargo** | Builds and installs both binaries. |
| **A C compiler** (`cc`, `gcc`, or `clang`) | Tree-sitter grammars compile native C during the build of the default feature set. |
| **Write access to a temp directory** | Tests and benchmarks create isolated stores. |

### Platform support

The [release matrix](.github/workflows/ci.yml) verifies Linux x86-64. macOS and Windows are best effort. Stdout capture for the TUI's command console is Unix-specific, so non-Unix platforms run backend commands directly without capture. The remote client uses `reqwest`.

### Install from source

Obtain [written permission](#license) before cloning or using Rusty under the current terms.

```bash
git clone https://github.com/DeepArnav1102/rusty.git
cd rusty
cargo install --path . --locked
rusty --help
rty --help
```

Cargo installs both `rusty` and `rty` in its bin directory (usually `~/.cargo/bin`). If you're upgrading an existing install, run `cargo install --path . --locked --force` from the project root. If your shell can't find either command, add `export PATH="$HOME/.cargo/bin:$PATH"` to your shell profile and open a new terminal.

### Build without the knowledge graph

If you only want VCS functionality without the Tree-sitter parsers:

```bash
cargo install --path . --locked --no-default-features
```

In this build, `rusty graph ...` returns a clear “unavailable in this build” error, and the knowledge-graph hooks are compiled out.

### Install the standalone `kg` engine (optional)

The embedded graph engine also ships as a standalone binary:

```bash
cargo install --path kg --locked
kg --help
```

This is useful for benchmarking, graph-only workflows, and serving MCP without Rusty.

### Run from the source tree

`cargo run` defaults to `rusty`. Select `rty` explicitly with `--bin`:

```bash
cargo run -- --help
cargo run -- init
cargo run -- graph status --stats
cargo run --bin rty -- status
```

### Verify the installation

```bash
rusty --version
rty --version
rty add --help
rusty graph --help
```

---

## Quick Start

A complete first repository, including a real knowledge-graph query:

```bash
# 1. Create a repository
mkdir demo && cd demo
rusty init

# 2. Write some code
cat > greet.rs <<'EOF'
pub fn hello(name: &str) -> String {
    format!("Hello, {name}!")
}

pub fn main() {
    println!("{}", hello("Rusty"));
}
EOF

# 3. Stage and commit
rusty add greet.rs
rusty status
rusty commit -m "Add greeting"

# 4. Inspect history and the graph
rusty log
rusty graph status --stats
rusty graph query overview
rusty graph query neighborhood hello
rusty graph query impact hello

# 5. Branch and merge
rusty branch feature/greeting
rusty checkout feature/greeting
sed -i 's/Hello/Hi/' greet.rs
rusty add greet.rs
rusty commit -m "Use a shorter greeting"
rusty checkout main
rusty merge feature/greeting

# 6. Export the graph
rusty graph export --format mermaid > graph.mmd
```

Run `rusty graph mcp` to serve the graph to an agent over stdio.

The graph is maintained automatically. Editing and committing a file updates the definitions, calls, and imports that changed; checking out a branch re-synchronizes the graph to the restored tree; merging runs the semantic pre-check and then applies the merged path set.

### Remote example

```bash
# Point Rusty at a compatible JSON REST backend
rusty remote add origin http://localhost:3000/repos/alice/demo

# Authenticate once (personal access token)
rusty login --server http://localhost:3000
rusty whoami

# Publish and collaborate
rusty push
rusty pull
rusty clone http://localhost:3000/repos/alice/demo demo-copy
```

A local mock backend ships as `md/mock_rusty_server.py` in a source checkout for offline testing of login, push, fetch, pull, and clone.

---

## CLI Reference

### Command and flag shortcuts

Replace `rusty` with `rty` in any example. Both commands use the same `.rusty` repository, index, configuration, and graph. Running either name without a subcommand opens the TUI.

```bash
rty init
printf 'Build passed\n' > build.log
rty status
rty add --f build.log             # rusty add --force build.log
rty commit --m "Track build log"  # rusty commit --message "Track build log"
printf 'Tests passed\n' >> build.log
rusty add build.log
rty diff -c --j                   # rusty diff --cached --json
rty graph status --s              # rusty graph status --stats
```

Each shortcut below works with **one or two dashes**: `-f`, `--f`, and `--force` are equivalent on `add`. Letters are case-sensitive and scoped to the command: `diff -s` shows statistics, while `diff -S` shows semantic changes. Run `rty <command> --help` for values and defaults. Help and version use the standard `-h` / `--help` and `-V` / `--version` forms.

| Command | Shortcuts (letter → long option) |
|---|---|
| All commands | `g` → `--no-graph` (disable graph updates for this invocation) |
| `add`, `graph update` | `f` → `--force` |
| `status` / `check-ignore` | `i` → `--ignored` / `v` → `--verbose` |
| `commit`, `stash`, `stash push` | `m` → `--message` |
| `rm` | `c` → `--cached`, `r` → `--recursive` |
| `branch` | `a` → `--all`, `r` → `--remote` |
| `login` | `s` → `--server` |
| `diff` | `c` → `--cached`, `a` → `--algorithm`, `u` → `--context`, `M` → `--find-renames`, `r` → `--rename-similarity`, `m` → `--minimal`, `w` → `--ignore-whitespace`, `S` → `--semantic` |
| `diff` output | `f` → `--format`, `s` → `--stat`, `n` → `--numstat`, `j` → `--json`, `C` → `--color` |
| `merge` | `a` → `--abort`, `s` → `--semantic-check`, `m` → `--allow-missing-graph` |
| `blame` | `L` → `--line-range`, `f` → `--first-parent`, `s` → `--short`, `m` → `--show-message`, `w` → `--working-tree`, `j` → `--json` |
| `stash show` | `p` → `--patch` |
| `rebase` | `o` → `--onto`, `c` → `--continue`, `s` → `--skip`, `a` → `--abort`, `n` → `--dry-run`, `j` → `--json` |
| `reset` | `r` → `--move-ref`, `i` → `--index`, `w` → `--worktree`, `s` → `--soft`, `m` → `--mixed`, `H` → `--hard` |
| `reset`, `recover reset` | `n` → `--dry-run`, `j` → `--json`, `y` → `--yes` |
| `fsck` | `d` → `--dangling`, `u` → `--unreachable`, `c` → `--connectivity-only`, `s` → `--strict`, `l` → `--lost-found`, `j` → `--json` |
| `graph status` | `s` → `--stats`, `j` → `--json` |
| `graph index` | `i` → `--no-ignore` |
| `graph hook` | `c` → `--commit`, `f` → `--file`, `s` → `--stdin` |
| `graph export`, `graph mcp` | `f` → `--format`, `n` → `--max-nodes`; export also accepts `e` → `--edges`, `E` → `--max-edges` |
| `graph query neighborhood`, `graph query impact` | `d` → `--depth`, `n` → `--max-nodes`, `f` → `--format`, `p` → `--pick`, `a` → `--all` |
| `graph query neighborhood` | `D` → `--direction`, `e` → `--edges` |
| `graph query impact` | `s` → `--include-structural` |
| `graph query overview` | `m` → `--max-modules`, `f` → `--format` |
| `graph query callchain` | `F` → `--from`, `t` → `--to`, `d` → `--max-depth`, `p` → `--max-paths`, `f` → `--format` |

### Repository setup and inspection

From inside a repository, both commands walk upward to find `.rusty`.

| Command | Description |
|---|---|
| `rusty init` | Create `.rusty/` in the current directory, plus `.rusty/kg` with the default feature set. Refuses if already initialized. |
| `rusty status` | Compare `HEAD`, the index, and the working tree. Shows staged, unstaged, untracked, and merge/conflict state. |
| `rusty status --ignored` | Also show ignored paths and tracked files matching ignore rules. |
| `rusty check-ignore -v <path>...` | Show the ignore rule and source file for matching paths. |
| `rusty hash-object <file>` | Hash a file with SHA-256, store it as a blob, and print the hash. |
| `rusty write-tree` | Convert the index into tree objects and print the root tree hash. |

**Notes**

- `rusty add <path>` accepts files, directories, and `.`. It also stages deletions detected on disk.
- `rusty status` is hash-based; use `rusty diff` for line-level changes.

### Staging and committing

| Command | Description |
|---|---|
| `rusty add <path>` | Stage a file or directory, or stage a deletion. |
| `rusty add .` | Stage everything under the current directory, respecting `.rustyignore`. |
| `rusty add --force <path>` | Stage an ignored file explicitly. |
| `rusty rm --cached <path>` | Remove a path from the index while leaving the working-tree file untouched. |
| `rusty commit -m "<message>"` | Create a commit from the index and advance the current branch. Completes an in-progress merge when conflicts are resolved. |
| `rusty log` | Show up to five commits from `HEAD`, with merge markers and compact line-change stats. On a TTY, offers interactive commit search and optional per-commit change views. |

**Staging model**

```bash
rusty add src/lib.rs
rusty add src/            # directory
rusty add .               # current subtree
rusty rm --cached old.rs  # unstage only
rusty commit -m "Refactor"
```

`rusty commit` refuses while `MERGE_STATE` still lists unresolved conflicts. Staging a conflicted path removes it from the conflict list, which is how Rusty records resolution.

### Comparing changes

| Command | Description |
|---|---|
| `rusty diff` | Compare `HEAD` to the working tree, including non-ignored untracked files. |
| `rusty diff --cached` | Compare the index against `HEAD` (staged changes only). |
| `rusty diff <commit>` | Compare `<commit>` against the working tree. |
| `rusty diff <a> <b>` | Compare revisions, `tree:<64-hex-id>`, `index` or `worktree`. |
| `rusty diff -- <path>...` | Restrict by repo-relative file, directory or quoted glob. `*` stays within one component; `**` spans directories. |

Files tracked in HEAD or the index remain visible under new ignore rules. A literal directory `src` includes `src/lib.rs`, never `src2/lib.rs`. For example, `rusty diff HEAD~2 team/topic -- 'src/**/*.rs'` compares Rust files using the same revision syntax as other commands. A rename can match either path.

**Output formats** (`--format`, or the shorthands `--json`, `--stat`, and `--numstat`):

```bash
rusty diff                                  # unified patch
rusty diff --format side-by-side            # two-column review view
rusty diff --json                           # schema_version 2 JSON
rusty diff --stat                           # per-file diffstat
rusty diff --numstat                        # added/deleted counts for tooling
```

**Diff options**

```bash
rusty diff --algorithm patience             # myers | patience | histogram | minimal | auto
rusty diff --algorithm auto                 # patience for source, Myers otherwise
rusty diff --minimal                        # smallest edit script (slower)
rusty diff -u 5                             # context lines (default 3)
rusty diff --find-renames                   # detect renames (default similarity 50%)
rusty diff --find-renames --rename-similarity 80
rusty diff --ignore-whitespace              # omit whitespace-only changes
rusty diff --semantic                       # definitions + caller impact (graph builds)
```

`--semantic` requires a graph-enabled build. Definition changes come from the compared files. Callers are included only when the fresh committed graph matches the old tree. `--find-renames` pairs byte-identical blobs first, then falls back to line similarity. `--rename-similarity` accepts 0–100; zero selects exact matches only.

**JSON v2 migration:** `files[].status` describes the operation even for binary content. Check for a non-null `binary` summary instead of comparing `status` with `"Binary"`. NUL or invalid UTF-8 anywhere on either side selects binary output. Each hunk line has a `terminated` flag: append LF to `content` only when true. CR in CRLF remains in `content`. Unified patches mark unterminated lines with `\ No newline at end of file`.

**Semantic output**

```text
semantic: definitions
  ~ function save (1 -> 1)
    callers: load (src/lib.rs:5)
@@ -1,5 +1,5 @@ save
```

The `@@` suffix names the definitions that own the hunk, and JSON consumers get the same data under `files[].semantic`. Binary files are summarized by size and hash instead of being written to the terminal.

### Branching, checkout, and merging

| Command | Description |
|---|---|
| `rusty branch <name>` | Create a branch at `HEAD`. |
| `rusty branch` | List local branches; `*` marks the current branch. |
| `rusty branch -r` / `--remote` | List remote-tracking branches. |
| `rusty branch -a` / `--all` | List local and remote branches. |
| `rusty checkout <branch>` | Switch branches. Creates a local branch from `origin/<branch>` when needed. |
| `rusty merge <branch>` | Fast-forward or three-way merge a branch, hash, or remote ref. |
| `rusty merge --abort` | Restore the pre-merge tree and clear merge state. |
| `rusty pull` | Fetch `origin`, then merge `origin/<current-branch>`. |

**Merge pre-check options**

```bash
rusty merge feature/x --semantic-check off
rusty merge feature/x --semantic-check warn
rusty merge feature/x --semantic-check strict
rusty merge feature/x --allow-missing-graph
```

- `off` skips the semantic check.
- `warn` reports conflicts and risk but proceeds.
- `strict` blocks when the maximum risk meets `kg.semantic_check_threshold`.
- `--allow-missing-graph` downgrades a missing/unusable graph to an advisory instead of failing a strict request.

**Merge behavior**

Rusty performs a three-way merge using a BFS common ancestor. It classifies conflicts as both-modified, modify-delete, both-added, and binary. Text conflicts are written with conflict markers and recorded in `MERGE_STATE`; binary conflicts keep “ours.” Resolve files, stage them, then commit.

`rusty checkout` refuses to overwrite dirty tracked files or colliding untracked files. Use `rusty stash` to save tracked changes before switching branches.

### Blame, stash, and rebase

| Command | Description |
|---|---|
| `rusty blame -L 10,20 <file> [rev]` | Show who last changed lines 10–20, defaulting to `HEAD`. |
| `rusty stash push -m "Work in progress"` | Save staged and working-tree changes to tracked files. `rusty stash` also saves changes. |
| `rusty stash list` / `rusty stash show -p` | List saved stashes or inspect the latest patch. |
| `rusty stash apply` / `rusty stash pop` | Restore a stash; `pop` also removes it on success. |
| `rusty stash drop` / `rusty stash clear` | Delete one stash or all stashes. |
| `rusty rebase <upstream> --dry-run` | Preview the commits to replay. Omit `--dry-run` to start the rebase. |
| `rusty rebase --continue` / `--skip` / `--abort` | Continue after resolving conflicts, skip a commit, or restore the original branch. |

### Reset and recovery

Reset is explicit and plan-oriented.

| Command | Description |
|---|---|
| `rusty reset --soft <target>` | Move the ref only (compatibility alias for `--move-ref`). |
| `rusty reset --mixed <target>` | Move the ref and update the index (alias for `--move-ref --index`). |
| `rusty reset --hard <target>` | Move the ref, update the index, and restore the working tree (alias for `--move-ref --index --worktree`). |
| `rusty reset --move-ref <target>` | Move the current branch ref (or detached `HEAD`) to the target commit. |
| `rusty reset --index <target>` | Update the staging index to the target tree. |
| `rusty reset --worktree <target>` | Restore working-tree files to the target blobs. |
| `rusty reset ... -- <paths>` | Limit index and/or worktree changes to literal paths. |
| `rusty reset ... --dry-run` | Print the plan and safety checks without mutating. |
| `rusty reset ... --json` | Print the plan as JSON and stop. |
| `rusty reset ... -y` / `--yes` | Skip interactive confirmation. |
| `rusty recover reset` | Inspect or restore the ref moved by the most recent completed reset. |
| `rusty recover reset --dry-run` | Preview recovery. |
| `rusty recover reset --json` | Machine-readable preview. |
| `rusty recover reset --yes` | Restore without a prompt. |

**Target syntax:** a branch name, a full commit hash, `HEAD`, `HEAD^`, `HEAD~2`, or a remote ref such as `origin/main`.

**Important:** `rusty reset <target>` with no destination is rejected. At least one of `--move-ref`, `--index`, `--worktree`, or an alias is required. This is intentional: reset should never guess how much state to destroy.

```bash
rusty reset --mixed HEAD~1 --dry-run
rusty reset --hard origin/main --yes
rusty reset --index -- src/lib.rs Cargo.toml
rusty recover reset --dry-run
```

### Integrity auditing

| Command | Description |
|---|---|
| `rusty fsck` | Verify objects, refs, and connectivity. Dangling objects are reported by default. |
| `rusty fsck --dangling false` | Suppress the dangling-object section. |
| `rusty fsck --unreachable` | Print objects unreachable from any ref. |
| `rusty fsck --connectivity-only` | Check graph connectivity without hashing blob payloads (faster). |
| `rusty fsck --strict` | Enable extra tree-entry-name, hash-syntax, and commit-message checks. |
| `rusty fsck --lost-found` | Copy dangling objects into `.rusty/lost-found/`. |
| `rusty fsck --json` | Emit a structured report for tooling. |

`fsck` exits non-zero when the report is not clean, making it suitable for CI.

### Remote and account

| Command | Description |
|---|---|
| `rusty login [-s\|--server <url>]` | Prompt for email and personal access token, verify against the server, and store credentials. |
| `rusty logout` | Delete stored credentials. |
| `rusty whoami` | Print the logged-in email, optional username, and server. |
| `rusty remote add <name> <url>` | Add or update a remote in `.rusty/config`. |
| `rusty clone <url> [directory]` | Clone a repository into a new directory. |
| `rusty fetch` | Download all remote branches and update remote-tracking refs. |
| `rusty push` | Upload missing reachable objects and update the remote current branch. |
| `rusty pull` | Fetch, then merge `origin/<current-branch>`. |

**Notes**

- Credentials are stored at `~/.rusty/credentials.json` with mode `0600` on Unix.
- `push` sends the entire reachable lineage, using batch existence checks to avoid redundant uploads. There is no force push and no multi-branch push.
- `fetch` updates tracking refs only after all objects for all branches have arrived.
- `clone` chooses `main`, then `master`, then the first available remote branch.
- Most commands assume the remote name `origin`.

### Knowledge-graph commands

| Command | Description |
|---|---|
| `rusty graph init` | Create the graph store without touching VCS metadata. |
| `rusty graph verify` | Check graph records, indexes and committed coverage. |
| `rusty graph backup` | Save an independent verified graph backup. |
| `rusty graph recover` | Restore a verified backup or a previous generation. |
| `rusty graph rebuild` | Replace the graph from committed `HEAD`, including when the existing store cannot be opened. |
| `rusty graph status [--stats] [--json]` | Report whether the store exists and is usable; `--stats` adds node/edge/file counts by kind. |
| `rusty graph index [--no-ignore]` | Rebuild the graph from the current working tree. |
| `rusty graph update [--force] <files...>` | Incrementally update one or more files. `--force` bypasses the content-hash gate. |
| `rusty graph remove <files...>` | Remove files and their symbols from the graph. |
| `rusty graph hook [--commit H] [--file F]... [--stdin]` | Apply an incremental hook update; with no files, synchronize to `HEAD`. |
| `rusty graph query <subcommand>` | Run read-only structural queries. |
| `rusty graph export [--format F]` | Export the graph as JSON, DOT, Mermaid, Markdown, or compact text. |
| `rusty graph mcp` | Serve read-only MCP tools over stdio. |
| `rusty graph bench` | Run the isolated synthetic performance suite and optional baseline gate, or `--repo PATH` for a read-only whole-repository latency and token benchmark. |

See the [Knowledge Graph](#knowledge-graph) and [MCP Guide](#mcp-guide) sections for full details.

### Interactive TUI

Launch with `rusty tui` or simply `rusty`.

| Key | Action |
|---|---|
| `1` / `Esc` | Dashboard |
| `2` / `s` | Status |
| `3` / `a` | Add / stage |
| `4` / `c` | Commit |
| `5` / `l` | Log |
| `6` / `b` | Branches / create branch |
| `7` / `o` | Checkout |
| `8` / `m` | Merge |
| `9` / `p` | Push |
| `x` | Abort merge (merge view) or clear output |
| `f` | Fetch |
| `u` | Pull |
| `r` | Remote |
| `Tab` | Login modal |
| `i` | Initialize repository (or confirm re-init) |
| `w` | Whoami |
| `O` | Logout |
| `R` | `rm --cached` |
| `?` / `h` | Help |
| `q` / `Ctrl+C` | Quit |
| `↑`/`k`, `↓`/`j` | Move sidebar selection |
| `Enter` | Activate selected action |
| `PageUp` / `PageDown` | Scroll command output |
| Mouse | Click sidebar items, quick actions, list selections, modal buttons |

The TUI captures backend command output so it does not corrupt the alternate screen. On non-Unix platforms, backend commands run directly without capture.

---

## Knowledge Graph

Rusty's knowledge graph is a deterministic, embedded, incremental code-intelligence engine. It answers structural questions — who calls this, what breaks if I change it, how are these symbols connected — without a language server, database daemon, or network listener.

The engine lives in [`kg/`](./kg) and is embedded behind the default-on `knowledge-graph` feature. It can also be installed and used as a standalone `kg` binary against the same store.

### How the graph stays current

The graph is updated by VCS lifecycle hooks **after** the durable VCS write succeeds:

| Trigger | Graph action |
|---|---|
| `rusty init` | Creates `.rusty/kg` and its manifest/store. |
| `rusty commit` | Applies the committed path set and records the new commit. |
| `rusty checkout` | Re-synchronizes to the restored tree. |
| `rusty merge` | Runs the semantic pre-check, then applies the merged path set. |
| `rusty pull` | Runs merge-based synchronization after the pull merge. |

Every hook is wrapped in a panic boundary. By default, a graph failure prints a warning and the VCS operation still succeeds. With `"kg": { "required": true }`, graph failures become VCS errors so CI notices integration breakage.

Manual maintenance is available through:

```bash
rusty graph init                 # create the store
rusty graph index                # full rebuild from the working tree
rusty graph index --no-ignore    # include ignored files
rusty graph update src/lib.rs    # incremental update
rusty graph update --force src/lib.rs
rusty graph remove src/old.rs
rusty graph hook --file src/lib.rs
printf 'src/a.rs\nsrc/b.rs\n' | rusty graph hook --stdin
rusty graph hook --commit <hash>
```

`rusty graph index` applies discovery ignore rules by default, honoring `.kgignore` and `.rustyignore` (configurable). `--no-ignore` disables them.

### Schema

The graph models source code as typed nodes and edges.

**Node kinds**

- **Structural:** Repository, Directory, File, Module
- **Types:** Class, Struct, Enum, EnumVariant, Interface, Trait, TypeAlias
- **Executable:** Function, Method, Constructor, Closure, Macro
- **Variables and attributes:** Field, Property, GlobalVariable, Constant

**Edge kinds**

| Edge | Meaning |
|---|---|
| `CONTAINS` | Structural containment (file → module → item). |
| `MEMBER_OF` | A method or field belongs to a type or module. |
| `CALLS` | A callable invokes another callable. |
| `INSTANTIATES` | A callable constructs a type. |
| `READS` / `WRITES` | Data access relationships. |
| `IMPLEMENTS` | A type implements a trait or interface. |
| `EXTENDS` | A type inherits from another. |
| `RETURNS_TYPE` | A callable returns a type. |
| `ACCEPTS_TYPE` | A callable accepts a type. |
| `TYPED_AS` | A variable or field has a declared type. |
| `IMPORTS` | A module imports another module or symbol. |
| `RE_EXPORTS` | A module re-exports a symbol. |
| `DEPENDS_ON` | A file-level dependency derived from imports. |
| `CO_CHANGED_WITH` | Files that historically change together. |

Symbols are addressed by URI. Queries accept a full URI, a qualified name such as `Linker::link`, or a unique short name such as `link`. Ambiguous names are reported rather than guessed; use `--pick <uri>` to choose a specific match or `--all` to union every match.

### Configuration

Knowledge-graph settings live in `.rusty/config` under `kg`:

```json
{
  "remotes": {},
  "kg": {
    "enabled": true,
    "required": false,
    "store_dir": ".rusty/kg",
    "semantic_check": "warn",
    "semantic_check_threshold": "high",
    "max_impact_depth": 8,
    "max_impact_nodes": 500,
    "ignore_files": [".kgignore", ".rustyignore"]
  }
}
```

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `true` | Runtime opt-out. |
| `required` | `false` | Turn graph failures into VCS failures. |
| `store_dir` | `.rusty/kg` | Repository-relative graph store directory. |
| `semantic_check` | `warn` | Merge pre-check policy: `off`, `warn`, or `strict`. |
| `semantic_check_threshold` | `high` | Minimum risk that blocks a strict merge: `low`, `medium`, `high`, `critical`. |
| `max_impact_depth` | `8` | Default blast-radius depth. |
| `max_impact_nodes` | `500` | Default blast-radius node cap. |
| `ignore_files` | `[".kgignore", ".rustyignore"]` | Ignore filenames applied during full discovery. |

**Precedence:** CLI flag → environment variable → `.rusty/config` → default.

Environment variables:

```text
RUSTY_KG=true|false
RUSTY_KG_REQUIRED=true|false
RUSTY_KG_STORE_DIR=.rusty/kg
```

Invalid config values warn and fall back to defaults rather than aborting a VCS command.

### Semantic merge pre-check

Before a merge is applied, Rusty compares the definitions touched on each side and asks the graph for their blast radii. It reports four conflict kinds:

| Kind | Meaning |
|---|---|
| `same-symbol` | Both sides modified the same symbol. |
| `caller-impact` | A change on one side affects callers of a symbol changed on the other. |
| `shared-file` | Both sides touched the same file. |
| `deleted-symbol` | One side deleted a symbol the other side still references. |

Each finding carries a risk level. `warn` prints the report and proceeds; `strict` blocks when the maximum risk is at or above the configured threshold. The pre-check reads committed trees, never the working tree, and never writes repository content. It may synchronize the derived graph to `HEAD`.

### Querying

All query subcommands are read-only and accept `--format compact|json|mermaid|dot|markdown` where meaningful.

#### `neighborhood`

```bash
rusty graph query neighborhood hello
rusty graph query neighborhood hello --depth 3 --direction callers
rusty graph query neighborhood hello --edges calls,imports --max-nodes 100
rusty graph query neighborhood hello --format json
rusty graph query neighborhood hello --pick 'file:///repo/src/lib.rs#hello'
rusty graph query neighborhood hello --all
```

| Flag | Default | Meaning |
|---|---|---|
| `--depth` | `2` | Maximum hops (hard cap 5). |
| `--direction` | `both` | `both`, `callers`, or `callees`. |
| `--edges` | all | Comma-separated edge kinds. |
| `--max-nodes` | `200` | Node cap. |
| `--format` | `compact` | Output format. |
| `--pick <uri>` | — | Use an exact URI. |
| `--all` | false | Union every match. |

#### `impact`

```bash
rusty graph query impact hello
rusty graph query impact hello --depth 4 --max-nodes 300
rusty graph query impact hello --include-structural
rusty graph query impact hello --format markdown
```

Impact reports direct and transitive dependents, affected files, and an explainable risk level. Defaults come from `kg.max_impact_depth` and `kg.max_impact_nodes`. `--include-structural` adds containment edges to the reverse traversal.

#### `overview`

```bash
rusty graph query overview
rusty graph query overview --max-modules 50 --format json
```

Summarizes languages, modules, core types, and entrypoints. The default format is Markdown; the module cap defaults to 20 and is hard-capped at 200.

#### `callchain`

```bash
rusty graph query callchain --from load --to save
rusty graph query callchain --from load --to save --max-depth 12 --max-paths 3
```

Finds shortest call paths. Defaults: depth 8 (hard cap 32), one path (hard cap 5).

### Exporting

```bash
rusty graph export                              # JSON (default)
rusty graph export --format dot > graph.dot
rusty graph export --format mermaid > graph.mmd
rusty graph export --format markdown > graph.md
rusty graph export --format compact --edges calls
rusty graph export --max-nodes 1000 --max-edges 5000
```

`--edges` accepts a comma-separated list of edge kinds. `--max-nodes` and `--max-edges` default to no limit; use them for large repositories or prompt-sized exports.

---

## MCP Guide

Rusty can serve its knowledge graph to AI clients through the **Model Context Protocol** over standard input/output. The server is read-only, local, and daemonless: one process serves one client session, and EOF on `stdin` shuts it down.

Two entry points read the same store:

```bash
# Serve through Rusty (respects .rusty/config and .rusty/kg)
rusty graph mcp

# Serve through the standalone engine
kg mcp --path /path/to/repo --store-dir .rusty/kg
```

### Protocol

- **Transport:** newline-delimited JSON-RPC 2.0 on `stdin`/`stdout`.
- **Modern protocol:** `2026-07-28`, stateless, with `server/discover`, per-request `_meta`, and `result.resultType = "complete"`.
- **Legacy protocol:** `2025-11-25` and `2025-06-18`, selected by an `initialize` handshake, with `notifications/initialized` and `tools/*`.
- **Stream discipline:** `stdout` carries protocol messages only; logs and diagnostics go to `stderr`.
- **Shutdown:** EOF on `stdin`, with best-effort handling of `SIGTERM`.

Era selection is per process:

- A request carrying modern `params._meta` (`io.modelcontextprotocol/protocolVersion`) is served in modern mode.
- A request without modern `_meta` is served in legacy mode; `initialize` starts the legacy handshake.
- Once `initialize` succeeds, the process stays legacy-only; mixing modern metadata afterward is rejected.
- `ping` is always allowed.

Protocol errors use standard JSON-RPC codes plus `-32022 UnsupportedProtocolVersionError` with `data.supported`.

### Tools

| Tool | Purpose | Required arguments |
|---|---|---|
| `kg_get_overview` | Summarize repository shape: counts, languages, modules, core types, entrypoints. Call this first to orient. | none |
| `kg_query_neighborhood` | Show callers, callees, and related symbols within k hops of one symbol. | `symbol` |
| `kg_blast_radius` | Report direct and transitive dependents, affected files, and risk. | `symbol` |
| `kg_find_callers` | List direct callers with file and line locations. | `symbol` |
| `kg_callchain` | Find the shortest call path(s) between two symbols. | `from`, `to` |
| `kg_diff_impact` | Blast radius for symbols in supplied paths or symbols, aggregated across changed files. | `paths` or `symbols` |
| `kg_get_symbol` | Look up one symbol's URI, kind, file, span, signature, and docstring. | `symbol` |

**Common parameters**

- `symbol`: full URI, qualified name (`Linker::link`), or unique short name (`link`).
- `format`: `llm` (prompt-friendly), `compact`, or `json` on tools that support formatted output.
- `depth` / `max_depth`: traversal depth, bounded by tool-specific caps.
- `max_nodes` / `max_results`: output size bounds. For `kg_diff_impact`, unique roots and dependents share one node allowance.
- `token_budget`: approximate payload budget at four bytes per token; default 4,096 tokens. Smaller pages are tried before returning a byte-limit notice.
- `if_state`: replay the `state` from a previous result with the **same tool and arguments**, including cursor and format. Changing arguments, graph identity or freshness prevents an `unchanged` response.

For `kg_query_neighborhood` and `kg_blast_radius`, pass `next_cursor` back as `cursor` until it is absent. The server reruns a deterministic bounded query on each call. Restart pagination if the graph changes. `graph_truncated: true` in JSON means the traversal hit its cap; a final page can be truncated without a continuation. Neighborhood edges can reference nodes from earlier pages. Impact files are page-local; risk covers the traversal.

Tool schemas reject unknown properties. `kg_diff_impact.paths` accepts repository-relative paths for lookup in the graph's file index.

### Client configuration

For an MCP client that launches stdio servers, use the Rusty entry point for a Rusty-managed repository:

```json
{
  "mcpServers": {
    "rusty": {
      "command": "rusty",
      "args": ["graph", "mcp"]
    }
  }
}
```

`rusty graph mcp` discovers the repository from its working directory. Launch the client with the repository as the current directory, or configure the client's working directory accordingly. It reads the store location from `.rusty/config`.

To serve the same store through the standalone engine, pass the store directory explicitly (the `kg` default is `.kg`, not `.rusty/kg`):

```json
{
  "mcpServers": {
    "kg": {
      "command": "kg",
      "args": ["mcp", "--path", "/path/to/repo", "--store-dir", ".rusty/kg"]
    }
  }
}
```

If `kg.store_dir` is customized in `.rusty/config`, use that path instead.

**CLI flags for `kg mcp`**

| Flag | Default | Meaning |
|---|---|---|
| `--path` | `.` | Repository root. |
| `--store-dir` | `.kg` | Store directory, relative to the repository unless absolute. |
| `--max-nodes` | `200` | Lower the per-response node cap (never above 1,000). |
| `--format` | `llm` | Default tool output format. |
| `--log-level` | `info` | Tracing filter; logs go to `stderr`. |

**CLI flags for `rusty graph mcp`**

| Flag | Default | Meaning |
|---|---|---|
| `--max-nodes` | `200` | Lower the per-response node cap. |
| `--format` | `llm` | Default tool output format (`llm`, `compact` or `json`). |

### Safety limits

| Limit | Value |
|---|---|
| Default nodes per response | 200 |
| Hard node cap | 1,000 |
| Neighborhood depth cap | 5 |
| Impact depth cap | 32 |
| Callchain depth cap | 32 |
| Callchain paths cap | 5 |
| Request size cap | 1 MiB |
| Response size cap | 1 MiB |
| Tool payload cap (text and structured data) | 768 KiB |
| Graph reads per tool call | 100,000 nodes and 100,000 edges |
| Per lookup | 5,000 indexed nodes or 8,192 adjacent edges |
| Callchain search | 5,000 visited nodes and 16,384 predecessor candidates |
| Graph execution deadline | 5 seconds, checked cooperatively |

The effective page size is at most `min(tool max_nodes, --max-nodes, 1000)`. Exhausting a search budget returns a tool error rather than claiming there is no path. Oversized input is drained through the next newline. A bounded queue keeps responses ordered; `notifications/cancelled` targets only pending or active tool IDs.

Additional guarantees:

- The server holds a shared lock during a query, releases it between calls and reports persistent writer contention as retryable.
- It refuses to start unless the repository, manifest, and `graph.redb` exist and validate. It never creates a store.
- Responses can include indexed paths, names, source locations, signatures and docstrings. `kg_get_symbol` labels signature and docstring text as untrusted, filters controls and limits those fields to 256 and 512 characters respectively. Structured graph reports can also contain indexed symbol fields.
- Store paths, environment variables, and stack traces go to `stderr`, never into protocol messages.
- The store is treated as untrusted and validated by the storage codec on load.
- No network listener, no shell, no daemon.

**Startup failures** exit `1` for a missing repository/manifest/graph or invalid flags, and `2` for fatal storage/internal errors. Per-request protocol and tool errors keep the process alive.

**Test the server without a client:**

```bash
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}' \
  | rusty graph mcp
```

For a modern-protocol exchange, start with `server/discover` and include `_meta.io.modelcontextprotocol/protocolVersion` on every request.

---

## Remote Synchronization Protocol

Rusty talks to a JSON REST server. A repository URL is stored in `.rusty/config` and normally looks like:

```text
http://localhost:3000/repos/<owner>/<repo>
```

Authentication is separate: `rusty login` talks to the server root (`http://localhost:3000`).

### Endpoints

| Method | Path | Purpose |
|---|---|---|
| `POST` | `/api/v1/auth/cli/login` | Verify email + PAT and return user info. |
| `POST` | `/api/v1/auth/cli-login` | Fallback login endpoint if the first returns 404. |
| `POST` | `/auth/verify-token` | Last-resort verification fallback. |
| `GET` | `<repo>/refs` | List all remote branches and commit hashes. |
| `POST` | `<repo>/refs` | Update one branch ref to a commit hash. |
| `GET` | `<repo>/objects/<hash>/exists` | Single-object existence check. |
| `POST` | `<repo>/objects` | Upload one object. |
| `GET` | `<repo>/objects/<hash>` | Download one object. |
| `POST` | `<repo>/objects/batch-check` | Batch existence check (with per-object fallback). |
| `POST` | `<repo>/objects/batch-store` | Batch upload (with per-object fallback). |
| `POST` | `<repo>/objects/batch-get` | Batch download (with per-object fallback). |

### Authentication

Every remote object/ref request includes:

```http
Authorization: Bearer <PAT>
X-Rusty-Email: <email>
X-Rusty-Token: <PAT>
```

Credentials are stored at `~/.rusty/credentials.json`:

```json
{
  "email": "alice@example.com",
  "token": "<PAT>",
  "server": "http://localhost:3000",
  "username": "alice"
}
```

The file is written with mode `0600` on Unix. The token is a personal access token, not a password, and is sent as both a bearer token and compatibility headers.

### Wire encoding

Objects are sent as JSON:

```json
{
  "type": "blob",
  "hash": "9f86...",
  "data": "<base64>",
  "encoding": "base64"
}
```

On download, Rusty decodes base64 directly when `encoding == "base64"`; otherwise it tries raw text and then base64. For unmarked payloads it verifies the decoded bytes' SHA-256 against the expected hash and refuses corrupted objects. Base64-marked payloads are currently decoded without a hash comparison — a known hardening gap, documented below.

### Push, fetch, pull, and clone

**Push**

1. Require stored credentials and an `origin` remote.
2. Require an attached `HEAD` with a current branch and commit.
3. Recursively collect every object reachable from the branch tip (commit → tree + parents; tree → children).
4. Batch-check which hashes the remote already has.
5. Upload missing objects in chunks of 100, falling back to one-by-one if batching fails.
6. Update the remote branch ref.
7. Report a clear “remote has newer work, pull first” error on `409`/`400`.

Push sends the entire reachable lineage, not just “new since last push.” There is no force push and no multi-branch push.

**Fetch**

1. Require credentials and `origin`.
2. `GET /refs` for all remote branches.
3. Fetch objects level by level: commits, then trees, then blobs, using batch calls with fallbacks.
4. Update remote-tracking refs only after all objects for all branches are present.
5. Validate every branch name before using it as a path.
6. Prune tracking refs that no longer exist on the server.

**Pull**

`pull` = `fetch` + `merge origin/<current-branch>`. It requires an attached `HEAD`, refuses during an active merge, and requires the tracking branch to exist.

**Clone**

1. Choose the target directory (argument or last URL segment).
2. Refuse if it exists.
3. Create it and enter it.
4. Run `init`, add `origin`, and `fetch`.
5. Choose `main`, then `master`, then the first available remote branch.
6. Check out that branch.

`clone` changes the process working directory and is designed as a one-shot command.

---

## Testing

Rusty has three test surfaces: VCS unit/integration tests, knowledge-graph tests, and scripted end-to-end/manual tests.

### Automated tests

```bash
# Rusty, both supported feature sets
cargo test --locked --no-fail-fast
cargo test --locked --no-fail-fast --no-default-features

# Shared CLI and cross-command integration
cargo test --lib
cargo test --test cli

# A specific module or test
cargo test merge
cargo test reset::tests

# With captured output
cargo test -- --nocapture

# Knowledge-graph crate
cargo test --locked --no-fail-fast --manifest-path kg/Cargo.toml
```

The suites use `tempfile` for isolated repositories and stores. Coverage includes:

- shared repository state and flag aliases across `rusty` and `rty`;
- ignore-rule matching (root, nested, wildcard, directory);
- tree entry-name rejection (traversal, separators);
- merge conflict classification and state round-trips;
- revision parsing (`^`, `~`, errors);
- ref validation and recovery records;
- atomic writes and index checksums;
- journal round-trip, rollback, roll-forward, and file↔directory transitions;
- reset plan generation for soft/mixed/hard and path filters;
- non-interactive confirmation refusal;
- remote base64/legacy/corrupt object decoding;
- lock acquisition, stale-lock reclamation, and recovery-lock bypass;
- graph configuration precedence and invalid-config fallback;
- hook idempotence and panic containment;
- semantic merge conflict detection and strict-mode blocking;
- parser coverage for Rust, Python, TypeScript/TSX, and Go;
- query caps, symbol resolution, serializers, and MCP protocol behavior.

### Manual and end-to-end testing

CI executes the quick starts in both READMEs and the [diff guide's JSON contract](md/RUSTY_DIFF_MANUAL_TESTING.md#11-json-contract-checks) in temporary directories. To run them locally from the root:

```bash
cargo build --locked --bins
cargo build --locked --manifest-path kg/Cargo.toml --bin kg
python3 scripts/check_examples.py
```

The [release checklist](RELEASE.md) includes the full locked test matrix, dependency checks and release benchmark procedure.

### Benchmarks as tests

Run the Criterion workloads locally. For a fixture and correctness smoke check without timing, use `cargo test --locked --manifest-path kg/Cargo.toml --bench indexing --bench query`.

```bash
cd kg
cargo bench --locked --bench indexing -- --quick
cargo bench --locked --bench query -- --quick
cargo run --locked --release --example phase8_memory
```

---

## Benchmarks

Baseline from `kg/md/PHASE_8_PERFORMANCE.md`, measured on a low-power two-core AMD A9-9420 laptop APU. Absolute numbers vary by host; compare trends on the same machine.

| Benchmark | Target | Measured | Status |
|---|---:|---:|---|
| Cold index, ~10k LOC | < 1.5 s | **329 ms** | ✅ |
| Incremental update, 25 functions replaced by one (historical fixture) | < 8 ms | **16.7 ms** | ❌ missed |
| Hash-gated no-op | < 500 µs | **18.1 µs** | ✅ |
| 2-hop neighborhood, 5k nodes | < 300 µs | **87.5 µs** | ✅ |
| Blast radius, 424 impacted (1k cap) | < 5 ms | **1.15 ms** | ✅ |
| Overview, 500 files | < 20 ms | **3.77 ms** | ✅ |
| Peak heap, ~50k LOC | < 30 MiB | **53.2 MiB** | ❌ missed |

**Environment:** Linux x86_64, Rust 1.98.0, `bench`/`release` profile, thin LTO, one codegen unit, Criterion 0.5.1, deterministic synthetic fixture from `kg::testing`.

Two budgets are documented misses:

- **Incremental update** at 16.7 ms versus an 8 ms target. The corrected fixture alternates one return value while retaining all 25 functions. Remeasure before comparing it to that target.
- **Peak heap** at 53.2 MiB versus a 30 MiB target for ~50k LOC. The graph is bounded and released after indexing, but in-memory resolution structures dominate peak usage.

These are tracked, not hidden. The benchmark suite exists so regressions are visible and the misses can be closed with evidence.

### `rusty graph bench` (isolated, reproducible suite)

`rusty graph bench` builds a deterministic synthetic repository in a temporary directory. With `--repo PATH` it instead indexes an existing repository into an isolated temporary store and benchmarks its real files, symbols, calls, and rendered query outputs. Synthetic schema v4 reports `p50_ms`, `p95_ms`, `p99_ms`, `stddev_ms`, `samples`, and `ops_per_sample`. When an operation is batched, percentiles and standard deviation describe the per-operation averages of the timed batches. Rebuild, merge and catch-up now use the full requested sample count. Whole-repository mode emits schema v1.

```bash
rusty graph bench --files 1000 --functions 3 --iterations 5 --warmup 2
rusty graph bench --json --save-baseline bench-baseline.json > bench.json
rusty graph bench --baseline bench-baseline.json --max-regression-pct 5
rusty graph bench --repo . --iterations 20 --warmup 5 --json > repo-bench.json
```

| Option | Default | Purpose |
|---|---:|---|
| `--repo PATH` | — | Benchmark the existing repository at `PATH` read-only instead of a synthetic fixture (whole-repository schema v1). |
| `--files` | `1000` | Synthetic source files (large enough for index and memory effects to separate); ignored by `--repo`. |
| `--functions` | `3` | Functions per synthetic file. |
| `--iterations` / `--warmup` | `5` / `2` | Measured and warmup samples; timing-sensitive workloads batch multiple operations per sample. |
| `--chunk-size` | `64` | Files per atomic rebuild chunk for the F3 comparison. |
| `--baseline PATH` | — | Compare current p95 latencies and token counts against a saved schema-v4 report. |
| `--save-baseline PATH` | — | Publish a validated report atomically. Must be distinct from the input baseline, including links and path aliases. |
| `--max-regression-pct PCT` | `5` | Reject p95 regressions above this threshold (exit code is nonzero). |
| `--waive METRIC=REASON` | — | Document an accepted regression; repeated waivers are recorded in the report. |
| `--json` | — | Emit only the machine-readable report. |

What the suite measures directly, with the invariant that guards each optimization:

- **Fixed hook workload (F8):** alternates two revisions that preserve the same symbols for up to 1, 10, and 100 files. `hook_batch_files` gives the actual counts. Each sample must update those files; `hook_graph_stable` checks node/edge/file counts and store integrity.
- **Lazy store-backed reads (F5):** measures read-only `Engine::open_readonly` cold open, first lazy query, store-backed neighborhood/impact/overview queries (`query_store_backed`, `query_graph_loaded_after == false`), and eager writer open (`eager_open_ms`). `query_store_equivalence` renders the store-backed and in-memory query results to identical JSON.
- **Streaming export (F2):** compares `export_to_writer` (`export_json_ms`) with materialized report rendering (`export_materialized_json_ms`) for the same options; `export_bytes_equal` checks byte length and SHA-256 parity.
- **Persistent indices vs scans (F1):** times `nodes_for_file` and `edges_touching_file` against full store scans (`f1_node_speedup`, `f1_edge_speedup`) after comparing indexed versus scan results on multiple files (`f1_nodes_equivalent`, `f1_edges_equivalent`, `f1_store_verified`).
- **Chunked rebuild (F3):** runs full rebuilds with `--chunk-size` and with a single batch, comparing `p95` latency, isolated peak RSS, verification counts, and a deterministic graph digest (`f3_graph_equal`).
- **Multi-chunk catch-up (F4):** exercises deletions, additions, signature changes and cross-file calls, then drains a stale cursor through bounded hook invocations. `f4_graph_equal` compares full ordered records against a rebuild. `f4_manifest_equal` compares both stores' file hashes against the target commit.
- **Encoding (F6):** reads `GraphStore::encoding_stats()` directly, reporting raw codec bytes, `KGZ1`-encoded bytes, compressed record counts, compression ratio, and file-index presence (`encoding`). This is separate from `store_bytes`, which includes redb overhead and an empty-database floor.
- **Cross-commit parse cache (F7):** compares uncached symbol extraction (`parse_cache_uncached_ms`) with a warmed `SymbolParseCache` (`parse_cache_cached_ms`), reporting hits/misses and symbol equality (`parse_cache_equivalence`).
- **Merge pre-check:** times `run_precheck` on a fixture whose side branches overlap paths so the cross-tree parse cache is exercised (`merge_precheck_ms`).
- **Isolated peak RSS:** memory-sensitive workloads each run in a fresh subprocess and report their own `VmHWM`/`getrusage` peak under `isolated_peak_rss` (`hook`, `query_store`, `query_eager`, `export_stream`, `export_materialized`, `f1_indices`, `rebuild_chunked`, `rebuild_single`, `f4_catchup`, `merge_precheck`, `token_queries`). Top-level `peak_rss_bytes` is kept only as a diagnostic process-wide value.
- **Combined latency + token usage (`token_queries`):** runs the 4 core store-backed queries (`overview`, `neighborhood`, `impact`, `callchain`) across all 4 agent/human formats (`compact`, `llm`, `json`, `markdown`) with `RenderOptions::default()`, reporting warm query+render latency, cold open+query+render latency, exact output bytes/chars/lines, deterministic token estimate (`bytes.div_ceil(4)` via `kg::query::estimate_tokens`), render SHA-256 determinism, and expected symbol presence. Each task is compared against an oracle raw-source lower bound derived from the exact files containing the query's answer (plus timed raw file reads).

The baseline gate requires matching workload IDs, fixture and graph dimensions, chunking, query targets, and sampling policies. It rejects failed equivalence checks on either side before comparing p95 latency and token counts. `--waive METRIC=REASON` applies only to individual performance regressions. The JSON report includes `comparison.passed`, `failed_metrics`, `token_comparisons`, and waiver reasons. Regenerate v3 baselines with v4. For release measurements, use the same idle host and build profile, increase `--iterations` (for example, 20), and inspect variability before setting thresholds.

**Whole-repository mode (`--repo PATH`, schema v1).** This mode discovers the repository's source files using the same ignore rules as indexing, indexes them into a temporary `.redb` store (verified node/edge/file counts), and records full-index latency as `index_repository_ms`. It selects one `overview` target plus deterministic cohorts of real callables for `neighborhood`, `impact`, and reachable `callchain` workloads, spread across URI-sorted repository symbols and identified by exact `sym://` URIs in `task_targets`. Each `(task, format)` entry aggregates all targets for that task (`queries` gives the target count): `warm_query_render_ms` times individual query+render calls on a warm store-backed engine, and `cold_open_query_render_ms` times a fresh read-only engine open plus query+render per sample. Both report p50/p95/p99 with one operation per sample (samples = `queries * iterations`), so tail percentiles reflect individual query latency rather than batched averages. Output metrics include exact bytes/chars/lines, `estimated_tokens` using the documented `bytes.div_ceil(4)` estimator (not a model-specific tokenizer), render SHA-256, determinism, expected-symbol presence, JSON schema validity (applicable to `json`; true by definition for other formats), and an oracle raw-source baseline for the exact files needed to answer each target (`oracle_files` counts per-target reads; `oracle_unique_files` is their union). `repo_raw_bytes`/`repo_raw_tokens` cover all discovered source files. `peak_rss_bytes` is the isolated worker's peak RSS. Whole-repository mode does not support `--baseline`, `--save-baseline`, or `--waive`; use the synthetic suite for p95 regression gates. On hybrid-core or noisy desktop hosts, pin the process to one core (for example `taskset -c 1 rusty graph bench --repo . --iterations 30 --warmup 5 --json`) so p95/p99 tails are not distorted by cross-core migration or background load.

### `rusty diff` vs `git diff`

The [diff benchmark](benchmarks/diff/README.md) validates each tool's per-path line counts and rename pairs against the expected changes **before timing**. Eight scenarios cover worktree and commit comparisons, path filtering, exact and edited renames, a 60,000-line file, and unique patience anchors. Run `python3 benchmarks/diff/run_benchmark.py --repeats 7` after a release build. The [latest report](benchmarks/diff/results/latest.json) includes individual warm-cache timings, medians, peak RSS, and tool identity. A ratio above `1.00×` favors Rusty.

---

## Configuration Reference

### `.rusty/config`

```json
{
  "remotes": {
    "origin": "http://localhost:3000/repos/alice/demo"
  },
  "kg": {
    "enabled": true,
    "required": false,
    "store_dir": ".rusty/kg",
    "semantic_check": "warn",
    "semantic_check_threshold": "high",
    "max_impact_depth": 8,
    "max_impact_nodes": 500,
    "ignore_files": [".kgignore", ".rustyignore"]
  }
}
```

**Top-level keys**

| Key | Type | Meaning |
|---|---|---|
| `remotes` | object | Remote name → URL. `origin` is assumed by most commands. |
| `kg` | object | Knowledge-graph settings. Omit for defaults. |

Unknown keys are ignored for backward compatibility. Invalid values warn and fall back to defaults.

### Ignore rules

`.rustyignore` understands:

- blank lines and `#` comments;
- exact file names;
- directory rules ending in `/`;
- `*.ext` wildcards;
- nested paths.

It does **not** support negation (`!`) or `**` globstars, and it is not `.gitignore`-compatible. The graph separately honors `.kgignore` and `.rustyignore` during discovery, configurable via `kg.ignore_files`.

### Environment variables

| Variable | Values | Effect |
|---|---|---|
| `RUSTY_KG` | `true` / `false` | Enable or disable graph integration. |
| `RUSTY_KG_REQUIRED` | `true` / `false` | Turn graph failures into VCS failures. |
| `RUSTY_KG_STORE_DIR` | path | Override the graph store directory. |

CLI flags override environment variables, which override `.rusty/config`, which overrides defaults.

---

## Security

Rusty's trust boundary is the repository and the remote server. The codebase applies validation at every path where untrusted names or bytes become filesystem paths or object identities.

### Path validation

- Rejects absolute paths where a relative repository path is expected.
- Rejects `..` traversal and path separators in tree entry names.
- Rejects metadata paths during reset and restore.
- Refuses symlinks and special files during working-tree inspection, writes, and deletion.
- Uses `safe_join` for all working-tree writes in merge, checkout, and reset.
- Validates every downloaded object hash before using it as a filename.
- Validates every remote branch name before creating a ref file.
- Validates every tree entry name before flattening.

### Other properties

- **Atomic replacement** protects individual index saves, branch creation and journal updates. See [crash safety](#crash-safety-and-the-operation-journal) for multi-file recovery.
- **Checksums** on backups prevent restoring corrupted data.
- **Hash verification** on unmarked downloads rejects content that does not match its claimed hash.
- **Advisory locking** serializes reset and recovery operations.
- **No shell execution** for remote operations; all HTTP uses `reqwest`.
- **Credential permissions** are `0600` on Unix.
- **Recovery refuses to overwrite** files it cannot prove it owns.
- **MCP is read-only** and can return source-derived symbol metadata.

---

**Useful inspection commands**

```bash
cat .rusty/HEAD
cat .rusty/refs/heads/main
cat .rusty/index | jq .
cat .rusty/config | jq .
cat .rusty/MERGE_STATE | jq .        # during a merge
cat .rusty/ledger/operations.jsonl | jq -c .
find .rusty/objects -type f | wc -l
rusty graph status --stats
```

---

## Design Decisions and Current Limitations

### Deliberate choices

| Choice | Rationale |
|---|---|
| **Inspectable objects and refs** | JSON trees/commits, raw blobs, plain-file refs; no proprietary binary format for history. |
| **SHA-256 content addressing** | Strong collision resistance and a clean identity model. |
| **Explicit reset destinations** | Reset should never guess how much state to destroy. |
| **Derived graph** | History remains authoritative; the graph can be rebuilt at any time. |
| **Embedded `redb`** | No daemon, no external database, atomic transactions. |
| **Read-only MCP** | An AI client can inspect code structure without the ability to mutate history. |
| **Bounded traversals** | Responses stay prompt-sized and predictable. |
| **No packfiles or delta compression** | Simplicity and transparency over storage density. |
| **Panic boundary on graph hooks** | A graph bug cannot corrupt or abort a VCS operation by default. |

---

## Repository Layout and Reading Order

```text
rusty/
├── Cargo.toml                 # rusty package, default feature knowledge-graph
├── README.md                  # this document
├── LICENSE                    # written permission and usage terms
├── Rusty Speed Crab Logo.png  # mascot
├── src/
│   ├── main.rs / bin/rty.rs   # rusty and rty entry points
│   ├── lib.rs                 # shared CLI dispatch and default TUI
│   ├── cli.rs                 # clap definitions for every command
│   ├── repository.rs          # init and repo discovery
│   ├── objects.rs             # hashing and blob storage
│   ├── add.rs / rm.rs         # staging
│   ├── index.rs               # JSON index
│   ├── tree.rs                # tree construction and flattening
│   ├── commit.rs              # commit creation
│   ├── log.rs                 # commit walk and summaries
│   ├── status.rs              # three-way status
│   ├── branch.rs              # branch creation and listing
│   ├── checkout.rs            # safe branch restore
│   ├── merge.rs               # three-way merge
│   ├── pull.rs / push.rs / fetch.rs / clone.rs
│   ├── remote.rs / auth.rs    # remote config and credentials
│   ├── reset/                 # planning, apply, recovery
│   ├── state/                 # lock, journal, refs, atomic writes
│   ├── fsck.rs                # integrity audit
│   ├── diff/                  # diff IR, algorithms, renderers, semantic layer
│   ├── ignore.rs / path_check.rs
│   ├── tui/                   # Ratatui app, UI, state, theme, capture
│   └── codegraph/             # config, hooks, merge, symbols, CLI graph
├── benchmarks/
│   ├── kg_tokens/             # graph context/token benchmarks
│   └── diff/                  # rusty diff vs git diff benchmark harness
├── tests/
│   ├── cli.rs                 # rusty and rty interoperability
│   ├── codegraph.rs           # graph integration tests
│   ├── diff.rs                # CLI diff integration and parity tests
│   └── ignore.rs              # ignore-rule integration tests
├── kg/                        # embedded knowledge-graph engine
│   ├── src/
│   │   ├── model/             # nodes, edges, URIs
│   │   ├── parser/            # Tree-sitter languages
│   │   ├── graph/             # in-memory graph
│   │   ├── storage/           # redb store, manifest, codec
│   │   ├── engine/            # indexing, invalidation, hooks, locking
│   │   ├── query/             # neighborhood, impact, callchain, overview
│   │   ├── export/            # compact, JSON, DOT, Mermaid, Markdown
│   │   └── mcp/               # protocol, server, tools, snapshot
│   ├── benches/               # Criterion indexing and query benchmarks
│   ├── examples/              # MCP and memory examples
│   └── md/                    # design, testing, performance, MCP docs
└── md/                        # Rusty architecture and manual test guides
```

### Suggested reading order

1. `src/cli.rs` and `src/lib.rs` — the command surface and shared dispatch.
2. `src/repository.rs`, `src/objects.rs`, `src/tree.rs`, `src/commit.rs` — the object model.
3. `src/state/` — locking, atomic writes, journals, recovery.
4. `src/reset/` — the most safety-sensitive command.
5. `src/merge.rs` — three-way reconciliation.
6. `src/push.rs`, `src/fetch.rs`, `src/pull.rs`, `src/clone.rs` — the remote protocol.
7. `src/diff/` — revision resolution, line algorithms, renderers, and the semantic layer.
8. `src/codegraph/` — how the graph attaches to VCS lifecycle events.
9. `kg/src/parser/`, `kg/src/engine/`, `kg/src/query/` — graph construction and traversal.
10. `kg/src/mcp/` — the read-only protocol server.

### How to add a command

1. Add a variant to `Commands` in `src/cli.rs`.
2. Add a module and handler in `src/`.
3. Dispatch it in `src/lib.rs` so both `rusty` and `rty` support it.
4. Add unit tests in the module and an end-to-end case to `md/RUSTY_MANUAL_TESTING.md`.

### How to add a graph query

1. Add the query type to `kg/src/query/`.
2. Add a serializer for each supported output format.
3. Expose it through `kg`'s CLI and `rusty graph query`.
4. If it should be agent-facing, add a tool descriptor and handler in `kg/src/mcp/tools.rs`.

---

## Contributing

Contributions are welcome. Before opening a pull request:

```bash
cargo fmt --all
cargo clippy --all-targets --all-features
cargo test
cd kg && cargo test && cargo clippy --all-targets --all-features
```

Guidelines:

- Keep history formats inspectable. If you add a new object type, document its JSON shape.
- Route every working-tree write through the existing safety helpers (`safe_join`, path validation, atomic writes).
- Never let the graph become a prerequisite for core VCS correctness unless `kg.required` is explicitly set.
- Add tests for both the success path and the failure mode.
- Update the relevant guide under `md/` or `kg/md/` when behavior changes.
- Keep query traversals bounded; add caps when introducing a new traversal.
- Prefer clear errors over silent fallbacks in user-facing commands.

Bug reports should include:

- the exact command and working directory;
- `rusty --version` and `rustc --version`;
- whether the build used default features;
- relevant `.rusty/config` (redact remotes and credentials);
- `rusty fsck --json` output when history integrity is in question;
- `rusty graph status --stats` when the graph is involved.

---

## License

Rusty requires **prior written permission** to use, copy, modify, or redistribute its code or documentation. Permission does not allow you to use these materials as a blueprint for a clone. To request permission, contact the project maintainers through this repository and describe your intended use.

See [`LICENSE`](./LICENSE) for the full terms. Earlier releases and separately licensed components such as [`kg`](./kg/Cargo.toml) retain their original licenses.


---

<div align="center">

**Rusty** — history you can read, structure you can query, and a crab that moves fast.

<img src="./Rusty%20Speed%20Crab%20Logo.png" alt="Rusty the speed crab" width="96" />

</div>
