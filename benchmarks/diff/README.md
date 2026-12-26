# `rusty diff` vs `git diff` benchmark suite

Compares wall-clock time, peak memory, and per-file line-count parity between
`rusty diff` and `git diff` on repositories of different shapes.

The runner builds each scenario twice — once under Rusty and once under Git —
in an isolated temporary directory, commits a baseline, applies the same
mutation, and then times a warm-cache diff. Graph updates are disabled
(`RUSTY_KG=0`) so the measurement covers the diff pipeline rather than the
knowledge-graph hook.

## Quick start

```bash
# Use the same build profile for each measurement.
cargo build --release

python3 benchmarks/diff/run_benchmark.py
```

Useful flags:

```bash
# One scenario, ten timed runs per tool
python3 benchmarks/diff/run_benchmark.py --only many-unchanged --repeats 10

# Compare a specific build, keep the generated repositories for inspection
python3 benchmarks/diff/run_benchmark.py \
    --rusty target/release/rusty --git /usr/bin/git --keep

# Write the JSON summary somewhere else
python3 benchmarks/diff/run_benchmark.py --json-out /tmp/rusty-diff.json
```

The default JSON summary replaces `benchmarks/diff/results/latest.json`.
Use separate `--json-out` paths for before/after measurements.

## Scenarios

| Scenario | Shape | What it stresses |
|---|---|---|
| `small-worktree` | 40 files × 80 lines, 4 edited | Normal interactive use; process startup and small-repo scan |
| `many-unchanged` | 1,500 files between two commits, 8 edited | Hash-gated changed-path discovery; only changed blobs are read |
| `single-large-file` | one 60k-line file, 120 edited lines | Line-diff algorithm throughput and mmap blob reads |
| `rename-heavy` | 120 files, 30 renamed with a small edit | Rename similarity detection (`--find-renames` / `git diff -M`) |
| `mixed-commit-range` | 300 files between commits, edits + add + delete | Commit-to-commit tree diff without touching the worktree |
| `filtered-worktree` | One selected path out of 128 × 10,000 lines | Early path filtering and resident memory |
| `unique-patience` | 12,000 unique lines, 24 edits | Patience anchor lookup on both tools |
| `exact-renames` | 600 unchanged files moved between commits | Hash-based matching |

## Method

1. Write deterministic synthetic source files (`src/file_NNNNN.rs`).
2. Create the baseline commit under the selected VCS.
3. For commit-range scenarios, mark the baseline with a `base` branch, mutate,
   then commit again; the measured command is `diff base HEAD`.
4. For worktree scenarios, mutate files without committing and diff against
   `HEAD`.
5. Check Rusty JSON and Git `--numstat -z` against expected paths, counts
   and rename pairs. Both rename scenarios commit the destinations and pass
   `-M` to both tools. A mismatch stops the run before timing that scenario.
6. Warm up once, then collect `--repeats` individual timings and their median.
7. Measure peak RSS separately per tool via `wait4` from a minimal helper on
   Unix, with GNU time as a fallback. Small processes can hit the helper's
   memory floor. Report `null` when neither method is available.

A speedup greater than `1.00x` means Rusty was faster. Memory figures are the
maximum resident set size of the child process, not the parent shell.

## Reading the results

The suite measures warm-cache wall time. It does **not** drop the OS page cache
(that requires root), so cold-start storage latency is not represented. Run it
on an idle machine and compare medians, not single runs.

`numstat` parity is a correctness smoke test, not a formatting comparison:
Rusty intentionally emits a stable JSON schema and its own side-by-side layout
instead of byte-for-byte `git diff` text.

## Results

See [the measured samples](results/latest.json) for the platform, Git version,
binary and harness SHA-256, exact changed file/line counts, and per-run timings.
Only compare reports made with the same harness and sampling policy. Older
five-scenario reports used different fixtures and omitted some parity checks.
