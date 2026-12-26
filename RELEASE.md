# Rusty and KG release policy

Release from a clean, reviewed commit. The [root workflow](.github/workflows/ci.yml)
checks pushes and pull requests, can be dispatched manually and runs weekly
to catch new advisories. It does not publish artifacts.

## Supported builds

The release target is Linux x86-64. Test Rust **1.88.0** (the minimum) and
current stable, edition 2024, with a C toolchain, Git, Bash, GNU sed and
Python 3.11+. Rusty supports the default `knowledge-graph` feature and
`--no-default-features`. Standalone KG uses its own manifest and lockfile;
testing Rusty with KG enabled does not run KG's own tests.

Version Rusty and KG independently. Use `vX.Y.Z` and `kg-vX.Y.Z` respectively.
While a component is at `0.x`, reserve patch releases for compatible fixes;
use a minor release for breaking changes. From 1.0 use SemVer. Announce MSRV
increases in a minor or major release and update both manifests, CI and
installation instructions together. Record the component versions, Git SHA,
`rustc -Vv`, Cargo version, target, features and both lockfile digests with
the release notes.

## Compatibility

Package and data versions are independent. These are the current contracts:

| Surface | Version | Upgrade rule |
|---|---|---|
| `.rusty/format` and history | `rusty-v1`, SHA-256 objects | Preserve existing object bytes, IDs, parent order, index and refs. An incompatible write requires a new format marker and a tested migration. |
| Operation journal, ledger, reset recovery, undo transaction and stash | 1 each | Finish recovery with the originating build before upgrading. Never discard unknown records. |
| KG manifest and record envelope | 1 | Validate versions and retain old decoding fixtures when changing serialization. |
| KG physical storage | 3 | Test migration and reopen on a copy. A derived store may be rebuilt from committed history with `rusty graph rebuild`, or from sources with `kg index` in a fresh store. |
| Diff JSON / KG export JSON | 2 / 1 | Consumers check `schema_version` and tolerate new optional fields. Bump the relevant schema for breaking changes and publish an example. |
| Synthetic / whole-repository benchmark | 4 / 1 | Compare only matching synthetic workloads and sampling policies. Regenerate incompatible baselines with the same harness on both builds. |
| MCP | `2026-07-28` stateless; `2025-11-25` and `2025-06-18` legacy | Exercise both protocol paths. Announce removals before dropping a revision. |

Preserve CLI exit semantics and remote capability negotiation, including
legacy-server fallbacks. Document incompatible changes, recovery steps and
the last supported reader. Back up the **whole repository and worktree**
before migration. For rollback after incompatible writes restore that backup
with the old executable; rebuilding a graph cannot restore history.

## Reproduce the gates

Run from the repository root. Do not filter tests, force serial test threads,
or accept isolated reruns as a substitute for a passing matrix. Run feature
configurations sequentially when sharing a target directory.

```bash
set -euo pipefail
for toolchain in 1.88.0 stable; do
  rustup toolchain install "$toolchain" --profile minimal
  cargo +"$toolchain" test --locked --no-fail-fast
  cargo +"$toolchain" test --locked --no-fail-fast --no-default-features
  cargo +"$toolchain" test --locked --no-fail-fast --manifest-path kg/Cargo.toml
done
cargo +stable test --locked --manifest-path kg/Cargo.toml --bench indexing --bench query
cargo +1.88.0 package --locked --manifest-path kg/Cargo.toml
```

Keep the two lockfiles under review together. Update shared serialization,
parser and storage dependencies in the same change where compatible. Resolve
conflicting MSRVs before relaxing pins. Use targeted `cargo update -p NAME`
in each affected project and review the transitive diff. Never update
dependencies in a release build step.

```bash
cargo +stable install --locked cargo-audit@0.23.0 cargo-deny@0.22.3
cargo audit --deny yanked --file Cargo.lock
cargo audit --deny yanked --file kg/Cargo.lock
cargo deny --locked --all-features --config deny.toml check advisories sources
cargo deny --locked --all-features --config deny.toml --manifest-path kg/Cargo.toml check advisories sources
```

Vulnerabilities, yanks and unknown dependency sources block release. Review
maintenance warnings at every release. The only [exception](deny.toml) is
`RUSTSEC-2025-0141`: bincode 1.3.3 is unmaintained, with no fixed upgrade.
`cargo audit` still reports it. Replacing the codec requires a compatibility
test against existing KG records and a migration plan.

### Install and open a previous repository

Set `PREVIOUS` to the absolute path of the previous compatible, graph-enabled
Rusty release. Pull requests use their base SHA; for release candidates
dispatch the workflow with the previous tag or full commit as `previous`.

```bash
tools=$(mktemp -d)
cargo +stable install --path . --locked --root "$tools"
cargo +stable install --path kg --locked --root "$tools"
python3 scripts/check_examples.py --rusty-dir "$tools/bin" --kg-dir "$tools/bin"
python3 scripts/check_upgrade.py "$PREVIOUS" "$tools/bin/rusty"
```

The upgrade check creates history, binary content, a graph, staged changes
and distinct unstaged edits with the old executable. The candidate must
read the old graph, pass strict integrity checks, commit only staged changes,
preserve ancestry and verify the updated committed graph.

### Performance

Hosted CI checks correctness, not elapsed time. For release comparisons use
one idle, fixed machine with the same compiler, profile and CPU settings.
Use the same harness for both binaries. Retain both reports and their hashes.

```bash
results=$(mktemp -d)
candidate="$tools/bin/rusty"
for build in previous candidate; do
  binary="$PREVIOUS"
  if [[ $build == candidate ]]; then binary="$candidate"; fi
  python3 benchmarks/diff/run_benchmark.py --rusty "$binary" --repeats 7 \
    --json-out "$results/$build-diff.json"
done
args=(graph bench --files 120 --functions 8 --chunk-size 64 --iterations 20 --warmup 5 --json)
"$PREVIOUS" "${args[@]}" --save-baseline "$results/baseline.json" > "$results/previous.json"
"$candidate" "${args[@]}" --baseline "$results/baseline.json" \
  --max-regression-pct 5 > "$results/candidate.json"
sha256sum "$PREVIOUS" "$candidate" "$results"/*.json
```

Require parity for every scenario. Investigate diff regressions and failed
graph gates. A graph performance waiver must name the metric and reason
(`--waive METRIC=REASON`) and appear in release notes. Correctness and
workload mismatches cannot be waived.

## Distribution

Before tagging, require green checks on the exact candidate, review migration
and rollback notes, update the relevant changelog and record benchmark
results. Attach checksums and the matching license texts to any authorized
archives. Rusty requires [written permission](LICENSE). Standalone KG is
[MIT](kg/LICENSE-MIT) or [Apache-2.0](kg/LICENSE-APACHE).

Rusty currently installs from source with a local `kg` dependency. Registry
publication requires verifying the KG package name and ownership, publishing
the matching KG version first, adding a registry version alongside the path,
and testing `cargo package --locked` and `cargo publish --dry-run --locked`
from a clean checkout. Do not substitute an unrelated registry package for KG.
