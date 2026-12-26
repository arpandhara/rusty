#!/usr/bin/env python3
"""Execute the documented local examples with the selected checkout's binaries."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[1]


def example(document, heading):
    """Select the first Bash block in one explicitly named section."""
    text = (ROOT / document).read_text(encoding="utf-8")
    sections = re.split(rf"^{re.escape(heading)}$", text, flags=re.MULTILINE)
    if len(sections) != 2:
        raise ValueError(f"missing or ambiguous heading in {document}: {heading}")
    # Only treat headings before the fence as section boundaries. A shell
    # comment inside the example can itself look like a Markdown heading.
    match = re.match(r"(?:\n(?!#|```)[^\n]*)*\n```bash\n(.*?)^```$", sections[1],
                     re.MULTILINE | re.DOTALL)
    if not match:
        raise ValueError(f"missing bash example: {heading}")
    return match.group(1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rusty-dir", type=Path, default=ROOT / "target/debug")
    parser.add_argument("--kg-dir", type=Path, default=ROOT / "kg/target/debug")
    args = parser.parse_args()
    rusty_dir, kg_dir = args.rusty_dir.resolve(), args.kg_dir.resolve()
    with tempfile.TemporaryDirectory(prefix="rusty-docs-") as temp:
        root = Path(temp)
        env = {k: v for k, v in os.environ.items() if not k.startswith("RUSTY_")}
        env.update(
            HOME=temp, XDG_CONFIG_HOME=temp, RUSTY_KG="1", RUSTY_GLOBAL_IGNORE="",
            RUSTY=str(rusty_dir / "rusty"), LAB=temp,
            PATH=os.pathsep.join([str(rusty_dir), str(kg_dir), env["PATH"]]),
        )
        env.pop("PYTHONOPTIMIZE", None)
        for binary in (rusty_dir / "rusty", rusty_dir / "rty", kg_dir / "kg"):
            subprocess.run([binary, "--help"], check=True, cwd=root, env=env,
                           stdout=subprocess.DEVNULL)

        def run(document, heading, cwd=root):
            print(f"Checking {document}: {heading}", flush=True)
            subprocess.run(
                ["bash", "-euo", "pipefail", "-c", example(document, heading)],
                cwd=cwd, env=env, stdin=subprocess.DEVNULL, check=True, timeout=120,
            )

        run("README.md", "## Quick Start")
        demo = root / "demo"
        if "Hi, " not in (demo / "greet.rs").read_text() or "hello" not in (demo / "graph.mmd").read_text():
            raise ValueError("Rusty quick start did not merge and export the greeting")
        run("kg/README.md", "## Quick start")
        export = json.loads((root / "kg-demo/graph.json").read_text())
        names = {node["name"] for node in export["report"]["nodes"]}
        if export["schema_version"] != 1 or not {"save", "load", "main"} <= names:
            raise ValueError("KG quick start did not export the documented call chain")
        guide = "md/RUSTY_DIFF_MANUAL_TESTING.md"
        run(guide, "### 1.3 Create the fixture repository")
        run(guide, "## 11. JSON contract checks", root / "diff-lab")


if __name__ == "__main__":
    main()
