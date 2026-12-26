#!/usr/bin/env python3
"""Open an older Rusty repository and graph with a candidate release."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("previous", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    previous = args.previous.resolve(strict=True)
    candidate = args.candidate.resolve(strict=True)
    if previous.samefile(candidate):
        parser.error("use separate previous and candidate binaries")

    with tempfile.TemporaryDirectory(prefix="rusty-upgrade-") as temp:
        root = Path(temp) / "repo"
        root.mkdir()
        env = {k: v for k, v in os.environ.items() if not k.startswith("RUSTY_")}
        env.update(HOME=temp, XDG_CONFIG_HOME=temp, RUSTY_KG="1", RUSTY_GLOBAL_IGNORE="")

        def run(binary, *command):
            return subprocess.check_output(
                [binary, *command], cwd=root, env=env, timeout=60
            )

        run(previous, "init")
        source = root / "lib.rs"
        source.write_bytes(b"pub fn save() {}\npub fn load() { save(); }\n")
        (root / "data.bin").write_bytes(b"\x00\xff")
        run(previous, "add", ".")
        run(previous, "commit", "-m", "before upgrade")
        branch = root / ".rusty/refs/heads/main"
        original = branch.read_text().strip()
        graph = ("graph", "export", "--format", "json")
        before = json.loads(run(previous, *graph))
        if not before["report"]["nodes"] or not before["report"]["edges"]:
            raise ValueError("previous build did not create a populated graph")

        # Keep the worktree distinct from both HEAD and the staged snapshot.
        source.write_bytes(source.read_bytes() + b"pub fn staged() {}\n")
        run(previous, "add", "lib.rs")
        source.write_bytes(source.read_bytes() + b"pub fn unstaged() {}\n")
        run(candidate, "fsck", "--strict")
        run(candidate, "graph", "verify")
        if json.loads(run(candidate, *graph)) != before:
            raise ValueError("the candidate interpreted the previous graph differently")
        run(candidate, "commit", "-m", "after upgrade")
        head = branch.read_text().strip()
        commit = json.loads((root / ".rusty/objects/commits" / head).read_bytes())
        if commit["parents"] != [original]:
            raise ValueError("previous HEAD was not preserved as the parent")
        for sides, expected in [(("HEAD^", "HEAD"), "staged"), (("index", "worktree"), "unstaged")]:
            diff = json.loads(run(candidate, "diff", "--json", *sides))
            added = [
                line["content"]
                for file in diff["files"]
                for hunk in file["hunks"]
                for line in hunk["lines"]
                if line["type"] == "Add"
            ]
            if added != [f"pub fn {expected}() {{}}"] or diff["total_deleted"]:
                raise ValueError(f"unexpected changes between {sides}: {diff}")
        run(candidate, "fsck", "--strict")
        run(candidate, "graph", "verify")
        names = {n["name"] for n in json.loads(run(candidate, *graph))["report"]["nodes"]}
        if "staged" not in names or "unstaged" in names:
            raise ValueError("graph does not reflect the committed snapshot")
        print("Repository and graph upgrade: OK")


if __name__ == "__main__":
    main()
