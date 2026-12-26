#!/usr/bin/env python3
"""Benchmark `rusty diff` against `git diff`.

The suite builds isolated repositories for each scenario, commits a baseline,
applies a mutation, and measures the median wall time of a diff over several
warm-cache runs. Rename scenarios pass the rename-detection flag to both tools,
and commit-to-commit scenarios compare two real commits.

Usage:
    cargo build --release
    python3 benchmarks/diff/run_benchmark.py

    # Only one scenario, more repetitions, JSON summary
    python3 benchmarks/diff/run_benchmark.py --only many-unchanged --repeats 10

The script is dependency-free (Python 3.9+) and never touches the current
repository: every scenario runs in a fresh temporary directory.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_RESULTS = Path(__file__).resolve().parent / "results" / "latest.json"


@dataclass
class Scenario:
    name: str
    description: str
    files: int
    lines_per_file: int
    modify: int
    rename: int = 0
    edits: int = 1
    mixed: bool = False
    commit_range: bool = False
    diff_args: list[str] = field(default_factory=list)

    @property
    def extra_args(self) -> list[str]:
        return list(self.diff_args)


SCENARIOS: list[Scenario] = [
    Scenario(
        name="small-worktree",
        description="40 small files, 4 edited in the working tree",
        files=40,
        lines_per_file=80,
        modify=4,
    ),
    Scenario(
        name="many-unchanged",
        description="1500 files between two commits, 8 edited (hash-gated blobs)",
        files=1500,
        lines_per_file=16,
        modify=8,
        commit_range=True,
    ),
    Scenario(
        name="single-large-file",
        description="one 60k-line file with 120 edited lines",
        files=1,
        lines_per_file=60_000,
        modify=1,
        edits=120,
    ),
    Scenario(
        name="rename-heavy",
        description="120 files, 30 renamed with a one-line edit",
        files=120,
        lines_per_file=40,
        modify=0,
        rename=30,
        commit_range=True,
    ),
    Scenario(
        name="mixed-commit-range",
        description="300 files between two commits: edits, adds, deletes",
        files=300,
        lines_per_file=30,
        modify=20,
        mixed=True,
        commit_range=True,
    ),
    Scenario("filtered-worktree", "one selected edit among 128 large files",
             128, 10_000, 1, diff_args=["--", "src/file_00000.rs"]),
    Scenario("unique-patience", "12k unique lines with 24 edits using patience",
             1, 12_000, 1, edits=24, diff_args=["--diff-algorithm=patience"]),
    Scenario("exact-renames", "600 unchanged files moved between commits",
             600, 16, 0, rename=600, edits=0, commit_range=True),
]


def is_runnable(path: str | Path) -> bool:
    """Reject missing, corrupt, or non-executable entries.

    Some tools (including older `rusty` builds) exit non-zero for `--version`,
    so only a signal termination counts as not runnable.
    """
    try:
        result = subprocess.run(
            [str(path), "--version"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=20,
        )
        return result.returncode >= 0
    except (OSError, subprocess.SubprocessError):
        return False


def find_binary(explicit: str | None, name: str) -> str:
    if explicit:
        return str(Path(shutil.which(explicit) or explicit).resolve())
    for profile in ("release", "debug"):
        candidate = ROOT / "target" / profile / name
        if candidate.is_file() and is_runnable(candidate):
            return str(candidate)
    found = shutil.which(name)
    if found and is_runnable(found):
        return found
    raise SystemExit(
        f"could not find a runnable `{name}`; build it with `cargo build --release` "
        "or pass --rusty/--git"
    )


def run(cmd: list[str], cwd: Path, env: dict[str, str] | None = None) -> None:
    result = subprocess.run(
        cmd,
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    if result.returncode != 0:
        raise RuntimeError(
            f"command failed ({result.returncode}): {' '.join(cmd)}\n"
            f"stdout:\n{result.stdout}\nstderr:\n{result.stderr}"
        )


def write_text(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body, encoding="utf-8")


def body_for(file_index: int, lines: int) -> str:
    """Deterministic pseudo-source with distinctive per-file lines."""
    out = []
    for line in range(lines):
        if line % 7 == 0:
            out.append(f"// module {file_index} line {line} marker-{file_index}-{line}")
        elif line % 11 == 0:
            out.append(f"pub fn func_{file_index}_{line}() -> u32 {{ {file_index * 1000 + line} }}")
        else:
            out.append(f"let value_{file_index}_{line} = {file_index + line};")
    return "\n".join(out) + "\n"


def mutate_body(body: str, file_index: int, edits: int) -> str:
    lines = body.splitlines()
    if not lines:
        return body
    step = max(1, len(lines) // max(1, edits))
    for edit in range(edits):
        index = (edit * step) % len(lines)
        lines[index] = f"let changed_{file_index}_{edit} = {edit};"
    return "\n".join(lines) + "\n"


def init_vcs(root: Path, kind: str, rusty: str, git: str, env: dict[str, str]) -> None:
    if kind == "git":
        run([git, "init", "-q"], root)
        run([git, "config", "user.email", "bench@example.com"], root)
        run([git, "config", "user.name", "diff bench"], root)
        run([git, "config", "core.autocrlf", "false"], root)
    else:
        run([rusty, "init"], root, env)


def commit(root: Path, kind: str, rusty: str, git: str, message: str, env: dict[str, str]) -> None:
    if kind == "git":
        run([git, "add", "-A"], root)
        run([git, "commit", "-qm", message], root)
    else:
        run([rusty, "add", "."], root, env)
        run([rusty, "commit", "-m", message], root, env)


def build_repo(
    root: Path,
    scenario: Scenario,
    kind: str,
    rusty: str,
    git: str,
    env: dict[str, str],
) -> list[str]:
    """Populate and commit a scenario. Returns the diff command tail."""
    init_vcs(root, kind, rusty, git, env)

    paths: list[Path] = []
    for index in range(scenario.files):
        path = root / "src" / f"file_{index:05}.rs"
        write_text(path, body_for(index, scenario.lines_per_file))
        paths.append(path)

    commit(root, kind, rusty, git, "baseline", env)

    if scenario.commit_range:
        branch = [git, "branch", "base"] if kind == "git" else [rusty, "branch", "base"]
        run(branch, root, env if kind == "rusty" else None)

    if scenario.rename:
        for index in range(scenario.rename):
            old = paths[index]
            new = old.with_name(f"renamed_{index:05}.rs")
            os.replace(old, new)
            new.write_text(
                mutate_body(new.read_text(encoding="utf-8"), index, scenario.edits),
                encoding="utf-8",
            )

    for index in range(scenario.rename, scenario.rename + scenario.modify):
        path = paths[index]
        path.write_text(
            mutate_body(path.read_text(encoding="utf-8"), index, scenario.edits),
            encoding="utf-8",
        )

    if scenario.commit_range:
        if scenario.mixed:
            write_text(root / "src" / "added_note.rs", body_for(999_999, 8))
            paths[-1].unlink()

        commit(root, kind, rusty, git, "change", env)
        return ["base", "HEAD"] + scenario.extra_args

    return scenario.extra_args


def diff_command(
    scenario: Scenario,
    kind: str,
    rusty: str,
    git: str,
    tail: list[str],
) -> list[str]:
    flags = ["-M"] if scenario.rename else (["--no-renames"] if kind == "git" else [])
    return [rusty if kind == "rusty" else git, "diff", *flags, *tail]


def verify_changes(scenario: Scenario, commands: dict, root: Path, env: dict) -> dict:
    """Check both tools against the fixture, including exact old/new rename pairs."""
    expected = {}
    for i in range(scenario.rename + scenario.modify):
        old = f"src/file_{i:05}.rs"
        new = f"src/renamed_{i:05}.rs" if i < scenario.rename else old
        expected[new] = (scenario.edits, scenario.edits, old)
    if scenario.mixed:
        deleted = f"src/file_{scenario.files - 1:05}.rs"
        expected[deleted] = (0, scenario.lines_per_file, deleted)
        expected["src/added_note.rs"] = (8, 0, "src/added_note.rs")

    for kind, command in commands.items():
        flag = ["--json"] if kind == "rusty" else ["--numstat", "-z"]
        out = subprocess.check_output(command[:2] + flag + command[2:],
                                      cwd=root / kind, env=env, text=True)
        actual = {}
        if kind == "rusty":
            for file in json.loads(out)["files"]:
                path, status = file["path"], file["status"]
                old = status["Renamed"]["from"] if isinstance(status, dict) else path
                actual[path] = (file["added_lines"], file["deleted_lines"], old)
        else:
            fields = iter(out.rstrip("\0").split("\0"))
            for row in fields:
                adds, dels, path = row.split("\t")
                old = path
                if not path:
                    old, path = next(fields), next(fields)
                actual[path] = (int(adds), int(dels), old)
        if actual != expected:
            diff = sorted(set(actual.items()) ^ set(expected.items()))
            raise RuntimeError(f"{scenario.name}: {kind} fixture mismatch: {diff[:5]}")
    return {"changed": len(expected), "renames": scenario.rename, "numstat_match": True,
            "added_lines": sum(row[0] for row in expected.values()),
            "deleted_lines": sum(row[1] for row in expected.values())}


def time_command(
    cmd: list[str],
    cwd: Path,
    env: dict[str, str],
    repeats: int,
) -> list[float]:
    run(cmd, cwd, env)  # warm-up
    samples: list[float] = []
    for _ in range(repeats):
        start = time.perf_counter()
        result = subprocess.run(
            cmd,
            cwd=cwd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        samples.append((time.perf_counter() - start) * 1000.0)
        if result.returncode != 0:
            raise RuntimeError(
                f"command failed: {' '.join(cmd)}\n{result.stderr}"
            )
    return samples


def peak_rss_mb(cmd: list[str], cwd: Path, env: dict[str, str]) -> float | None:
    if hasattr(os, "wait4"):
        # Fork from a fresh, minimal process: Linux includes the forking
        # parent's resident pages in the child's high-water mark before exec.
        helper = """
import os, sys
pid = os.fork()
if not pid:
    os.dup2(os.open(os.devnull, os.O_WRONLY), 1)
    os.execv(sys.argv[1], sys.argv[1:])
_, status, usage = os.wait4(pid, 0)
print(usage.ru_maxrss)
sys.exit(os.waitstatus_to_exitcode(status))
"""
        rss = subprocess.check_output([sys.executable, "-S", "-c", helper, *cmd],
                                      cwd=cwd, env=env, text=True)
        return int(rss) / (1024**2 if sys.platform == "darwin" else 1024)
    time_bin = Path("/usr/bin/time")
    if not time_bin.is_file():
        return None
    with tempfile.NamedTemporaryFile(delete=False) as handle:
        stats_path = Path(handle.name)
    try:
        result = subprocess.run(
            [str(time_bin), "-f", "%M", "-o", str(stats_path), *cmd],
            cwd=cwd,
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        if result.returncode != 0:
            return None
        kb = int(stats_path.read_text(encoding="utf-8").strip().splitlines()[-1])
        return kb / 1024.0
    finally:
        stats_path.unlink(missing_ok=True)


def run_scenario(
    scenario: Scenario,
    rusty: str,
    git: str,
    repeats: int,
    keep: bool,
) -> dict:
    temp_root = Path(tempfile.mkdtemp(prefix=f"rusty-diff-{scenario.name}-"))
    env = dict(os.environ)
    env["RUSTY_KG"] = "0"
    env.setdefault("RUSTY_GLOBAL_IGNORE", "")

    record: dict = {
        "scenario": scenario.name,
        "description": scenario.description,
        "files": scenario.files,
        "lines_per_file": scenario.lines_per_file,
        "diff_args": scenario.extra_args,
        "commit_range": scenario.commit_range,
    }

    try:
        print(f"  preparing {scenario.name} ...", flush=True)
        tails: dict[str, list[str]] = {}
        for kind in ("rusty", "git"):
            repo = temp_root / kind
            repo.mkdir()
            tails[kind] = build_repo(repo, scenario, kind, rusty, git, env)

        commands = {k: diff_command(scenario, k, rusty, git, tail) for k, tail in tails.items()}
        record.update(verify_changes(scenario, commands, temp_root, env))
        print(f"  timing {scenario.name} ...", flush=True)
        for kind, cmd in commands.items():
            repo = temp_root / kind
            samples = time_command(cmd, repo, env, repeats)
            record[f"{kind}_samples_ms"] = samples
            record[f"{kind}_ms"] = round(statistics.median(samples), 2)
            record[f"{kind}_peak_rss_mb"] = peak_rss_mb(cmd, repo, env)

        record["speedup"] = round(record["git_ms"] / record["rusty_ms"], 2)

        return record
    finally:
        if keep:
            print(f"  kept {temp_root}")
        else:
            shutil.rmtree(temp_root, ignore_errors=True)


def format_table(records: list[dict]) -> str:
    header = (
        f"{'scenario':<22} {'rusty':>10} {'git':>10} {'speedup':>9} "
        f"{'rusty RSS':>10} {'git RSS':>9} {'parity':>7}"
    )
    lines = [header, "-" * len(header)]
    for record in records:
        rusty_rss = record.get("rusty_peak_rss_mb")
        git_rss = record.get("git_peak_rss_mb")
        parity = record.get("numstat_match")
        parity_text = "n/a" if parity is None else ("yes" if parity else "NO")
        lines.append(
            f"{record['scenario']:<22} "
            f"{record['rusty_ms']:>8.1f}ms {record['git_ms']:>8.1f}ms "
            f"{record['speedup']:>8.2f}x "
            f"{(f'{rusty_rss:.0f} MB' if rusty_rss else '-'):>10} "
            f"{(f'{git_rss:.0f} MB' if git_rss else '-'):>9} "
            f"{parity_text:>7}"
        )
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rusty", help="path to the rusty binary")
    parser.add_argument("--git", default="git", help="path to the git binary")
    parser.add_argument("--repeats", type=int, default=5, help="timed runs per tool")
    parser.add_argument("--only", action="append", help="run only these scenarios")
    parser.add_argument(
        "--json-out",
        type=Path,
        default=DEFAULT_RESULTS,
        help="where to write the JSON summary",
    )
    parser.add_argument("--keep", action="store_true", help="keep temporary repos")
    args = parser.parse_args()
    if args.repeats < 1:
        parser.error("--repeats must be positive")

    rusty = find_binary(args.rusty, "rusty")
    git = find_binary(args.git, "git")
    selected = [
        scenario
        for scenario in SCENARIOS
        if not args.only or scenario.name in args.only
    ]
    if not selected:
        raise SystemExit(f"unknown scenario; choose from: {', '.join(s.name for s in SCENARIOS)}")

    print(f"rusty: {rusty}")
    print(f"git:   {git}")
    print(f"cpu:   {os.cpu_count()} logical cores")
    print()

    records = []
    for scenario in selected:
        print(f"[{scenario.name}] {scenario.description}")
        records.append(run_scenario(scenario, rusty, git, args.repeats, args.keep))
        record = records[-1]
        print(
            f"  rusty {record['rusty_ms']:.1f} ms | "
            f"git {record['git_ms']:.1f} ms | "
            f"{record['speedup']:.2f}x"
        )

    print()
    print(format_table(records))

    summary = {
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "rusty": rusty,
        "rusty_sha256": hashlib.sha256(Path(rusty).read_bytes()).hexdigest(),
        "harness_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
        "git": git,
        "git_version": subprocess.check_output([git, "--version"], text=True).strip(),
        "platform": platform.platform(),
        "python": platform.python_version(),
        "cpu_count": os.cpu_count(),
        "repeats": args.repeats,
        "warm_cache": True,
        "results": records,
    }
    args.json_out.parent.mkdir(parents=True, exist_ok=True)
    args.json_out.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print(f"\nwrote {args.json_out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
