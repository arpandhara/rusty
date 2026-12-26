# kg — code knowledge graph engine

`kg` is an embedded, zero-daemon code intelligence engine. It parses Rust,
Python, TypeScript, and Go repositories into a deterministic knowledge graph and
answers structural questions without a language server, database daemon, or
network listener.

- **One binary.** Index, update, query, export, and serve MCP from `kg`.
- **Incremental.** A content-hash gate makes unchanged files a no-op.
- **Atomic.** Every file update is one `redb` transaction.
- **Read-only queries.** Query and MCP paths never mutate the graph.
- **Bounded.** Every traversal has depth, node, and output caps.

## Install

### From source

Rust 1.88 or newer, Cargo and a C compiler are required. From the Rusty
repository root (the directory containing `kg/`):

```bash
cargo install --path kg --locked
kg --help
```

The binary is installed as `kg` (usually `~/.cargo/bin/kg`).

## Quick start

Run in a new directory. This example indexes a small Rust call chain.

```bash
mkdir kg-demo && cd kg-demo
cat > main.rs <<'EOF'
fn save() {}
fn load() { save(); }
fn main() { load(); }
EOF

kg init
kg index
kg status --stats

kg query overview
kg query neighborhood save --depth 2
kg query impact save --depth 8
kg query callchain --from main --to save

kg export --format json > graph.json
```

Use `kg mcp` to serve newline-delimited JSON-RPC on stdio.
The default store is `.kg/` inside the repository. Use `--store-dir` to place it
elsewhere (for example `.rusty/kg`).

## Embedding

`kg` is also a library, so a VCS can maintain the graph in-process instead of
spawning the binary. The `repository` module exposes the same manifest/init/
status logic the CLI uses, and `EngineConfig` accepts a custom store directory
and ignore filenames:

```rust
use std::path::Path;

use kg::{Engine, EngineConfig, InitOutcome, StatusOutcome};

# fn main() -> anyhow::Result<()> {
let directory = tempfile::tempdir()?;
let root = directory.path();
std::fs::write(root.join("demo.rs"), "pub fn save() {}")?;
let store = Path::new(".rusty/kg");

// Create `.rusty/kg/manifest.json` and the store directory.
match kg::init_kg_repository_with_store(root, Some(store))? {
    InitOutcome::Created { kg_dir, .. } => println!("created {}", kg_dir.display()),
    InitOutcome::AlreadyInitialized { kg_dir, .. } => println!("reused {}", kg_dir.display()),
}

// Report whether an existing store is usable.
if let StatusOutcome::Active { manifest, .. } =
    kg::status_kg_repository_with_store(root, Some(store))?
{
    println!("schema {}", manifest.schema_version);
}

// Open the engine and maintain the graph without a child process.
let mut engine = Engine::open_with_config(
    root,
    EngineConfig {
        store_dir: store.to_path_buf(),
        ignore_filenames: vec![".kgignore".into(), ".rustyignore".into()],
        ..EngineConfig::default()
    },
)?;
let report = engine.index_repository()?;
assert_eq!(report.files_indexed, 1);
assert_eq!(engine.query().resolve_symbol("save")?.name, "save");
# Ok(())
# }
```

`status_kg_repository_with_store` distinguishes `NotInitialized` from a usable
`Active` store without creating files, which lets a caller fail a strict check
instead of silently initializing an empty graph. `init_kg_repository_with_store`
is idempotent and rejects symlinked store directories.

## Commands

| Command | Purpose |
|---|---|
| `kg init` | Create the store and manifest |
| `kg index` | Rebuild the graph from every supported file |
| `kg update <file>...` | Incrementally re-index files |
| `kg remove <file>...` | Remove a file's subgraph |
| `kg status --stats` | Show store status and counts |
| `kg hook` | Apply VCS changes from a git/rusty hook |
| `kg query …` | Neighborhood, impact, overview, callchain |
| `kg export` | JSON, DOT, Mermaid, Markdown, or compact |
| `kg mcp` | Read-only MCP server on stdio |

Add `--verbose` (or `RUST_LOG=debug`) for tracing on stderr.

## Development

Run from `kg/`, using the standalone lockfile:

```bash
cargo test --locked --no-fail-fast
cargo test --locked --bench indexing --bench query
cargo doc --locked --no-deps

cargo bench --locked --bench query -- --quick
cargo bench --locked --bench indexing -- --quick
cargo run --locked --release --example phase8_memory
```

Property tests run with the normal test suite. Optional nightly fuzz targets
live in `fuzz/`; see `fuzz/README.md`.

## License

MIT OR Apache-2.0.
