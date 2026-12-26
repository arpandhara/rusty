# Rusty `diff` — End-to-End Manual Test Guide

> **Binary under test:** a build from this repository (`target/debug/rusty` or an
> installed `rusty`)
> **Design record:** [Phase 3 diff decisions](PHASE_3_DECISIONS.md)
> **Automated counterparts:** `tests/diff.rs`, `src/diff/*`, and
> `benchmarks/diff/`

This guide exercises the complete `rusty diff` feature by hand on a throwaway
repository. It covers every public diff flag, every output format, the three
side kinds (commit, index, working tree), binary safety, rename detection,
semantic annotations, JSON-schema checks, and the expected failure modes.

The interactive TUI is intentionally out of scope: Phase 4 kept the diff
feature CLI-only. Nothing here modifies the Rusty source tree or an existing
repository.

---

## 0. What this verifies

| Phase | Capability | Sections |
|---|---|---|
| 0 | Revision resolution, hash-gated changed paths, unified hunks | 2, 4 |
| 1 | Side-by-side, JSON, stat, numstat, colour, binary safety, renames | 3, 5, 6, 7 |
| 2 | Myers/patience/histogram/minimal/auto, rename similarity | 6, 9 |
| 3 | `--semantic` definitions, hunk ownership, caller impact | 10 |
| 4 | JSON schema version, CLI shorthands, failure modes, commit ranges | 3, 11, 12, 13 |

Pass criteria are the printed output shape, counts, exit codes, and state
checks below. Hashes differ on every run; only their shape and consistency
matter.

---

## 1. Setup

### 1.1 Build and select the binary

Run from the repository root:

```bash
export SOURCE_ROOT="$PWD"
cargo build --locked
export RUSTY="$PWD/target/debug/rusty"
"$RUSTY" --version
"$RUSTY" diff --help | sed -n '1,12p'
```

Expected:

```text
rusty 0.1.0
Show changes between commits, the index, or the working tree

Usage: rusty diff [OPTIONS] [FROM] [TO] [-- <PATHSPEC>...]
```

If you prefer the installed binary:

```bash
cargo install --path . --force --locked --debug
export RUSTY="$(command -v rusty)"
```

Use a release build when checking performance, but use the same binary for
every command in a section.

### 1.2 Isolate the test environment

```bash
export RUSTY_GLOBAL_IGNORE=""
export RUSTY_KG=1
export LAB
LAB=$(mktemp -d /tmp/rusty-diff-e2e-XXXX)
cd "$LAB"
echo "lab: $LAB"
```

`RUSTY_KG=1` keeps the knowledge graph up to date so the semantic section can
show caller information. The rest of the diff command works with the graph
disabled as well.

### 1.3 Create the fixture repository

This single block creates one committed baseline and one dirty working tree.
The dirty tree deliberately contains a modification, an addition, a deletion,
a rename with an edit, a binary change, a whitespace-only change, and a staged
file.

```bash
mkdir diff-lab
cd diff-lab
"$RUSTY" init

mkdir -p src docs

cat > src/lib.rs <<'EOF'
pub fn save() -> u32 {
    1
}

pub fn load() -> u32 {
    save()
}
EOF

cat > src/math.rs <<'EOF'
pub fn add(a: i32, b: i32) -> i32 {
    a + b
}
EOF

printf 'line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\n' > src/context.txt
printf 'delete me\n' > src/obsolete.rs
printf 'old name\nbody\n' > src/old_name.rs
printf 'space  here\n' > src/space.txt
printf 'not changed\n' > src/same.txt
printf 'stable\n' > docs/guide.txt
printf 'head\0old\0tail' > assets.bin

"$RUSTY" add .
"$RUSTY" commit --message "baseline"
"$RUSTY" branch base

# ---- dirty working tree ----
sed -i 's/    1/    2/' src/lib.rs

cat >> src/math.rs <<'EOF'

pub fn multiply(a: i32, b: i32) -> i32 {
    a * b
}
EOF

printf 'line 1\nline 2\nline 3\nCHANGED 4\nline 5\nline 6\nline 7\n' > src/context.txt
printf 'brand new\n' > src/new_file.rs
rm src/obsolete.rs
mv src/old_name.rs src/new_name.rs
sed -i 's/old name/new name/' src/new_name.rs
printf 'space here\n' > src/space.txt
printf 'head\0new\0tail!' > assets.bin

# A staged value that differs from both HEAD and the working tree.
printf 'staged\n' > docs/guide.txt
"$RUSTY" add docs/guide.txt
printf 'worktree\n' > docs/guide.txt
```

### 1.4 Confirm the fixture

```bash
"$RUSTY" status
```

Expected shape:

```text
Changes to be committed:
  M  docs/guide.txt (staged modification)

Changes not staged for commit:
  M  assets.bin (unstaged modification)
  M  docs/guide.txt (unstaged modification)
  M  src/context.txt (unstaged modification)
  M  src/lib.rs (unstaged modification)
  M  src/math.rs (unstaged modification)
  M  src/space.txt (unstaged modification)
  D  src/obsolete.rs (unstaged deletion)
  D  src/old_name.rs (unstaged deletion)

Untracked files:
  U  src/new_file.rs
  U  src/new_name.rs
```

The important detail is that `docs/guide.txt` has **three** values:

| Side | Content |
|---|---|
| `HEAD` | `stable` |
| index | `staged` |
| working tree | `worktree` |

That lets later sections prove which two sides a command compares.

---

## 2. Smoke tests

### 2.1 Default unified diff

```bash
"$RUSTY" diff
```

Expected file headers, in path order:

```text
diff --git a/assets.bin b/assets.bin
diff --git a/docs/guide.txt b/docs/guide.txt
diff --git a/src/context.txt b/src/context.txt
diff --git a/src/lib.rs b/src/lib.rs
diff --git a/src/math.rs b/src/math.rs
diff --git a/src/new_file.rs b/src/new_file.rs
diff --git a/src/new_name.rs b/src/new_name.rs
diff --git a/src/obsolete.rs b/src/obsolete.rs
diff --git a/src/old_name.rs b/src/old_name.rs
diff --git a/src/space.txt b/src/space.txt
```

Check one example of each kind:

```text
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,5 +1,5 @@
 pub fn save() -> u32 {
-    1
+    2
 }

 pub fn load() -> u32 {
```

```text
diff --git a/src/new_file.rs b/src/new_file.rs
--- /dev/null
+++ b/src/new_file.rs
@@ -0,0 +1,1 @@
+brand new
```

```text
diff --git a/src/obsolete.rs b/src/obsolete.rs
--- a/src/obsolete.rs
+++ /dev/null
@@ -1,1 +0,0 @@
-delete me
```

Expected checks:

- `src/same.txt` is absent because its content hash did not change.
- `docs/guide.txt` changes from `stable` to `worktree`, not to `staged`.
- `src/context.txt` keeps three context lines on each side of the edit.
- `assets.bin` is summarized as a binary change and no raw NUL byte appears.
- `src/new_file.rs` appears even though it is untracked (see section 14).

### 2.2 No-change behaviour

```bash
"$RUSTY" diff HEAD HEAD
echo "exit=$?"
```

Expected:

```text
exit=0
```

Unified, stat, and numstat renderers print nothing for an empty diff:

```bash
"$RUSTY" diff HEAD HEAD --stat
"$RUSTY" diff HEAD HEAD --numstat
```

JSON still prints a complete empty document:

```bash
"$RUSTY" diff HEAD HEAD --json
```

Expected payload:

```json
{
  "schema_version": 2,
  "from": "HEAD",
  "to": "HEAD",
  "files": [],
  "total_added": 0,
  "total_deleted": 0,
  "changed_files": 0
}
```

---

## 3. Output formats

All format commands in this section observe the same dirty working tree.

### 3.1 `--stat`

```bash
"$RUSTY" diff --stat
```

Expected:

```text
assets.bin      |    0    0 =
docs/guide.txt  |    1    1 ##=
src/context.txt |    1    1 ##=
src/lib.rs      |    1    1 ##=
src/math.rs     |    4    0 ####+
src/new_file.rs |    1    0 #+
src/new_name.rs |    2    0 ##+
src/obsolete.rs |    0    1 #-
src/old_name.rs |    0    2 ##-
src/space.txt   |    1    1 ##=
                |   11    7
```

The columns are path, added lines, deleted lines, a capped change bar, and a
direction marker (`+`, `-`, or `=`). Binary files currently contribute `0/0`
to stat; use `--numstat` or JSON for their identity.

### 3.2 `--numstat`

```bash
"$RUSTY" diff --numstat
```

Expected (tabs between columns):

```text
-\t-\tassets.bin
1\t1\tdocs/guide.txt
1\t1\tsrc/context.txt
1\t1\tsrc/lib.rs
4\t0\tsrc/math.rs
1\t0\tsrc/new_file.rs
2\t0\tsrc/new_name.rs
0\t1\tsrc/obsolete.rs
0\t2\tsrc/old_name.rs
1\t1\tsrc/space.txt
```

Verify the actual separator with:

```bash
"$RUSTY" diff --numstat | od -An -c | head -3
```

The `-\t-\t` form is the conventional binary-file marker.

### 3.3 Side-by-side

```bash
"$RUSTY" diff --format side-by-side -- src/context.txt
```

Expected shape (spaces are part of the layout):

```text
diff --git a/src/context.txt b/src/context.txt
--- a/src/context.txt
+++ b/src/context.txt
   1   line 1                                                                       | line 1                                                                       1
   2   line 2                                                                       | line 2                                                                       2
   3   line 3                                                                       | line 3                                                                       3
   4 - line 4                                                                       |
     +                                                                              | CHANGED 4                                                                    4
   5   line 5                                                                       | line 5                                                                       5
   6   line 6                                                                       | line 6                                                                       6
   7   line 7                                                                       | line 7                                                                       7
```

Check that:

- old and new line numbers are on the far left and far right;
- `-` lines have content only on the left;
- `+` lines have content only on the right;
- every row has a `|` separator.

### 3.4 JSON

Save the document first so a JSON parser is not reading from a pipe that is
also being used by a heredoc:

```bash
"$RUSTY" diff --json > /tmp/rusty-diff.json
python3 - <<'PY'
import json
from pathlib import Path

d = json.loads(Path("/tmp/rusty-diff.json").read_text())
print("schema:", d["schema_version"])
print("range:", d["from"], "->", d["to"])
print("files:", d["changed_files"], "added:", d["total_added"], "deleted:", d["total_deleted"])
for f in d["files"]:
    print(f["path"], f["status"], f["added_lines"], f["deleted_lines"], "binary=" + str(f["binary"] is not None))
PY
```

Expected summary:

```text
schema: 2
range: HEAD -> worktree
files: 10 added: 11 deleted: 7
assets.bin Modified 0 0 binary=True
docs/guide.txt Modified 1 1 binary=False
src/context.txt Modified 1 1 binary=False
src/lib.rs Modified 1 1 binary=False
src/math.rs Modified 4 0 binary=False
src/new_file.rs Added 1 0 binary=False
src/new_name.rs Added 2 0 binary=False
src/obsolete.rs Deleted 0 1 binary=False
src/old_name.rs Deleted 0 2 binary=False
src/space.txt Modified 1 1 binary=False
```

For a modified text file, confirm the hashes and line records:

```bash
python3 - <<'PY'
import json
from pathlib import Path

d = json.loads(Path("/tmp/rusty-diff.json").read_text())
f = next(x for x in d["files"] if x["path"] == "src/lib.rs")
print(f["old_hash"])
print(f["new_hash"])
print(json.dumps(f["hunks"][0]["lines"][:4], indent=2))
PY
```

Expected properties:

- both hashes are 64 lowercase hex characters;
- the first hunk starts at `old_start: 1`, `new_start: 1`;
- the line types are `Context`, `Delete`, `Add`, `Context`;
- `Delete` lines have `old_lineno` and `new_lineno: null`;
- `Add` lines have `old_lineno: null` and `new_lineno`.

### 3.5 Shorthands are equivalent

```bash
test "$("$RUSTY" diff --stat)" = "$("$RUSTY" diff --format stat)" && echo "stat: same"
test "$("$RUSTY" diff --numstat)" = "$("$RUSTY" diff --format numstat)" && echo "numstat: same"
test "$("$RUSTY" diff --json)" = "$("$RUSTY" diff --format json)" && echo "json: same"
```

Expected:

```text
stat: same
numstat: same
json: same
```

### 3.6 Colour

```bash
"$RUSTY" diff --color always -- src/context.txt | python3 -c 'import sys; print("always escapes:", sys.stdin.buffer.read().count(b"\x1b"))'
"$RUSTY" diff --color never  -- src/context.txt | python3 -c 'import sys; print("never escapes:", sys.stdin.buffer.read().count(b"\x1b"))'
"$RUSTY" diff --color auto   -- src/context.txt | python3 -c 'import sys; print("piped auto escapes:", sys.stdin.buffer.read().count(b"\x1b"))'
```

Expected:

```text
always escapes: 4
never escapes: 0
piped auto escapes: 0
```

The four escapes are colour start/reset pairs around the deleted and added
line prefixes. `auto` only emits colour when stdout is a terminal.

---

## 4. Side resolution

The fixture makes the three sides distinguishable. Run each command and check
the removed/added values for `docs/guide.txt`.

### 4.1 Side matrix

| Command | Old side | New side |
|---|---|---|
| `"$RUSTY" diff` | `HEAD` | working tree |
| `"$RUSTY" diff --cached` | `HEAD` | index |
| `"$RUSTY" diff HEAD` | `HEAD` | working tree |
| `"$RUSTY" diff base` | `base` | working tree |
| `"$RUSTY" diff HEAD index` | `HEAD` | index |
| `"$RUSTY" diff index worktree` | index | working tree |
| `"$RUSTY" diff HEAD worktree` | `HEAD` | working tree |
| `"$RUSTY" diff worktree HEAD` | working tree | `HEAD` |

### 4.2 Commands with expected content

```bash
"$RUSTY" diff --cached -- docs/guide.txt
```

```text
-stable
+staged
```

```bash
"$RUSTY" diff HEAD -- docs/guide.txt
```

```text
-stable
+worktree
```

```bash
"$RUSTY" diff index worktree -- docs/guide.txt
```

```text
-staged
+worktree
```

```bash
"$RUSTY" diff HEAD index -- docs/guide.txt
```

```text
-stable
+staged
```

```bash
"$RUSTY" diff worktree HEAD -- docs/guide.txt
```

```text
-worktree
+stable
```

### 4.3 Important default divergence

`git diff` compares the working tree to the **index**. `rusty diff` compares
the working tree to **`HEAD`**. That is why the default command above includes
the staged `docs/guide.txt` change as well as all unstaged changes.

Use `rusty diff --cached` for staged-only output and `rusty diff index
worktree` for the literal worktree-vs-index view.

---

## 5. Context and whitespace

### 5.1 Context lines

```bash
"$RUSTY" diff -u 0 -- src/context.txt
```

Expected hunk:

```text
@@ -4,1 +4,1 @@
-line 4
+CHANGED 4
```

```bash
"$RUSTY" diff -u 1 -- src/context.txt
```

Expected:

```text
@@ -3,3 +3,3 @@
 line 3
-line 4
+CHANGED 4
 line 5
```

The default (`-u 3`) shows the entire seven-line hunk.

### 5.2 Ignore whitespace

The fixture changes `space  here` (two spaces) to `space here`.

```bash
"$RUSTY" diff -- src/space.txt
```

Expected change:

```text
-space  here
+space here
```

```bash
"$RUSTY" diff --ignore-whitespace -- src/space.txt
echo "exit=$?"
```

Expected: no output and `exit=0`.

The file is omitted from the whole changeset, not just rendered empty:

```bash
"$RUSTY" diff --ignore-whitespace --numstat | grep space || echo "space.txt omitted"
```

Expected:

```text
space.txt omitted
```

---

## 6. Rename detection

The fixture deletes `src/old_name.rs` and creates `src/new_name.rs` with one of
two lines changed. The common line is `body`, so line similarity is 50%.

### 6.1 Without rename detection

```bash
"$RUSTY" diff -- src/old_name.rs src/new_name.rs
```

Expected: two independent entries, `src/new_name.rs` added and
`src/old_name.rs` deleted.

```text
diff --git a/src/new_name.rs b/src/new_name.rs
--- /dev/null
+++ b/src/new_name.rs
@@ -0,0 +1,2 @@
+new name
+body
diff --git a/src/old_name.rs b/src/old_name.rs
--- a/src/old_name.rs
+++ /dev/null
@@ -1,2 +0,0 @@
-old name
-body
```

### 6.2 Default similarity threshold

```bash
"$RUSTY" diff --find-renames -- src/old_name.rs src/new_name.rs
```

Expected:

```text
diff --git a/src/old_name.rs b/src/new_name.rs
rename from src/old_name.rs
rename to src/new_name.rs
--- a/src/old_name.rs
+++ b/src/new_name.rs
@@ -1,2 +1,2 @@
-old name
+new name
 body
```

`--numstat` should report the rename target only:

```bash
"$RUSTY" diff --find-renames --numstat -- src/old_name.rs src/new_name.rs
```

Expected:

```text
1\t1\tsrc/new_name.rs
```

### 6.3 Raise the threshold above the score

```bash
"$RUSTY" diff --find-renames --rename-similarity 51 -- src/old_name.rs src/new_name.rs
```

Expected: the pair is no longer detected; the added and deleted entries return.

### 6.4 JSON status

```bash
"$RUSTY" diff --find-renames --json -- src/old_name.rs src/new_name.rs
```

The rename target has a tagged status object:

```json
{
  "status": {
    "Renamed": {
      "from": "src/old_name.rs"
    }
  }
}
```

### 6.5 Exact-hash rename (optional)

On a fresh repository, rename an **unchanged** file:

```bash
printf 'same\n' > exact.txt
"$RUSTY" add exact.txt
"$RUSTY" commit --message "exact rename base"
mv exact.txt moved.txt
"$RUSTY" diff --find-renames -- exact.txt moved.txt
```

Expected: `rename from exact.txt`, `rename to moved.txt`, and no hunks. This
exercises the exact-hash pass before similarity is considered.

---

## 7. Binary safety

```bash
"$RUSTY" diff -- assets.bin
```

Expected:

```text
diff --git a/assets.bin b/assets.bin
--- a/assets.bin
+++ b/assets.bin
Binary files assets.bin and assets.bin differ (13 bytes vs 14 bytes)
```

No raw bytes are written:

```bash
"$RUSTY" diff -- assets.bin | python3 -c 'import sys; print("NUL bytes:", sys.stdin.buffer.read().count(b"\x00"))'
```

Expected:

```text
NUL bytes: 0
```

Numstat and JSON preserve the binary identity:

```bash
"$RUSTY" diff --numstat -- assets.bin
"$RUSTY" diff --json -- assets.bin > /tmp/rusty-diff-binary.json
python3 - <<'PY'
import json
from pathlib import Path

f = json.loads(Path("/tmp/rusty-diff-binary.json").read_text())["files"][0]
print(f["status"], f["binary"]["old_size"], f["binary"]["new_size"])
print(f["binary"]["old_hash"][:12], f["binary"]["new_hash"][:12])
print("hunks:", f["hunks"])
PY
```

Expected shape:

```text
-\t-\tassets.bin
Modified 13 14
<12 hex chars> <12 hex chars>
hunks: []
```

Binary deletion and addition are also summarized, with one side's size absent.
To check:

```bash
cp assets.bin binary-added.bin
"$RUSTY" diff -- binary-added.bin
```

Expected: `Binary files binary-added.bin and binary-added.bin differ (- bytes
vs 14 bytes)` (the exact text uses `-` for the missing side).

---

## 8. Pathspec filtering

Pathspecs are supplied after `--`:

```bash
"$RUSTY" diff -- src/lib.rs
"$RUSTY" diff -- src
"$RUSTY" diff -- src/lib.rs src/math.rs
"$RUSTY" diff --numstat -- src
```

Expected:

- the first command shows only `src/lib.rs`;
- the second shows every changed file under `src` but not `docs/guide.txt` or
  `assets.bin`;
- the third shows only the two named files;
- the fourth prints eight `src/...` rows and no root or `docs/` rows.

A non-matching path is not an error:

```bash
"$RUSTY" diff -- src/does_not_exist.rs
echo "exit=$?"
```

Expected: no output, `exit=0`.

### 8.1 Do not omit `--`

Because pathspecs are declared with `#[arg(last = true)]`, a bare path is parsed
as the `FROM` revision:

```bash
"$RUSTY" diff src/lib.rs 2>&1 | head -3
```

Expected: a revision error unless that path also names a revision.

Always use `rusty diff -- <path>` unless you mean a revision.

Literal pathspecs respect component boundaries. Quote globs for Rusty:

```bash
"$RUSTY" diff --numstat -- 'src/*.rs'
```

Expected: changed `.rs` files directly under `src/`. Use `src/**/*.rs` to include nested directories.

---

## 9. Algorithms

All five algorithm names must parse and produce a valid script:

```bash
for alg in myers patience histogram minimal auto; do
  echo "== $alg =="
  "$RUSTY" diff --algorithm "$alg" --numstat -- src/context.txt
done
```

Expected for every algorithm:

```text
1\t1\tsrc/context.txt
```

`--minimal` is a separate flag that overrides the selected algorithm:

```bash
"$RUSTY" diff --minimal --numstat -- src/context.txt
```

The visible alias must work:

```bash
"$RUSTY" diff --diff-algorithm patience --numstat -- src/context.txt
```

Expected: the same one-line count. `auto` chooses patience for source-file
extensions such as `.rs` and Myers otherwise; that choice is internal and is
covered by the unit tests in `src/diff/differ.rs`.

---

## 10. Semantic annotations

This section requires a default-feature build (`knowledge-graph`) and a graph
that was updated during the baseline commit.

### 10.1 Confirm the graph

```bash
"$RUSTY" graph status --stats
```

Expected shape:

```text
knowledge graph: active at .../.rusty/kg (manifest schema version 1, storage schema version 3, snapshot: committed, status: synced, last_commit: <hash>, pending: 0)
Graph at .../.rusty/kg/graph.redb: 7 nodes, 4 edges, 4 files
  node file: 4
  node function: 3
  edge CALLS: 1
  edge CONTAINS: 3
```

The exact counts belong to this fixture. `synced` and a non-empty
`last_commit` are the important properties.

### 10.2 Definitions and callers

```bash
"$RUSTY" diff --semantic -- src/lib.rs src/math.rs
```

Expected:

```text
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
semantic: definitions
  ~ function save (1 -> 1)
    callers: load (src/lib.rs:5)
@@ -1,5 +1,5 @@ save
 pub fn save() -> u32 {
-    1
+    2
 }

 pub fn load() -> u32 {
diff --git a/src/math.rs b/src/math.rs
--- a/src/math.rs
+++ b/src/math.rs
semantic: definitions
  + function multiply (line 5)
@@ -1,3 +1,7 @@ multiply
 pub fn add(a: i32, b: i32) -> i32 {
     a + b
 }
+
+pub fn multiply(a: i32, b: i32) -> i32 {
+    a * b
+}
```

Checks:

- `save` is `~` modified and keeps the same span;
- `save` lists the direct caller `load` from the baseline graph;
- `multiply` is `+` added at line 5;
- each `@@` header names the definition that owns the changed lines;
- the line diff itself is unchanged from the non-semantic output.

### 10.3 Semantic JSON

```bash
"$RUSTY" diff --semantic --json -- src/lib.rs > /tmp/rusty-diff-semantic.json
python3 - <<'PY'
import json
from pathlib import Path

f = json.loads(Path("/tmp/rusty-diff-semantic.json").read_text())["files"][0]
s = f["semantic"]
print("symbols:", [(x["name"], x["change"], x["kind"]) for x in s["symbols"]])
print("hunk_symbols:", s["hunk_symbols"])
print("callers:", [(c["name"], c["file_path"], c["start_line"]) for c in s["symbols"][0]["callers"]])
PY
```

Expected:

```text
symbols: [('save', 'modified', 'function')]
hunk_symbols: [{'hunk': 0, 'symbols': ['save']}]
callers: [('load', 'src/lib.rs', 5)]
```

`semantic` is absent from files that were diffed without `--semantic`, and is
also absent for unsupported files. Check:

```bash
"$RUSTY" diff --semantic --json -- src/space.txt | python3 -c 'import json,sys; print("semantic" in json.load(sys.stdin)["files"][0])'
```

Expected:

```text
False
```

### 10.4 Graceful degradation without a graph

Create a second repository with graph creation disabled, then add and commit
without a graph:

```bash
N=$(mktemp -d /tmp/rusty-diff-nograph-XXXX)
cd "$N"
RUSTY_KG=0 "$RUSTY" init
printf 'fn a() {}\n' > a.rs
RUSTY_KG=0 "$RUSTY" add .
RUSTY_KG=0 "$RUSTY" commit --message "no graph"
printf 'fn a() {}\nfn b() {}\n' > a.rs

RUSTY_KG=0 "$RUSTY" graph status
RUSTY_KG=0 "$RUSTY" diff --semantic
```

Expected:

- `graph status` reports `knowledge graph: disabled` and does not fail;
- `diff --semantic` still prints `semantic: definitions` and
  `+ function b (line 2)`;
- no `callers:` line appears, and the exit status is 0.

This proves that definition-level semantics come from parsing the two sources,
and only caller impact depends on a graph.

### 10.5 Feature-off build

Build without the graph feature and run the same command:

```bash
cd "$SOURCE_ROOT"
cargo build --locked --no-default-features
cd "$LAB/diff-lab"
"$SOURCE_ROOT/target/debug/rusty" diff --semantic -- src/lib.rs 2>&1 | head -2
echo "exit=${PIPESTATUS[0]}"

# Restore the default build before continuing.
cd "$SOURCE_ROOT"
cargo build --locked
cd "$LAB/diff-lab"
```

Expected:

```text
Error: `--semantic` requires a build with the `knowledge-graph` feature (try `cargo build --features knowledge-graph`)
exit=1
```

---

## 11. JSON contract checks

Run this in the dirty fixture from §1.3. `scripts/check_examples.py` executes
the same fixture and validator from this document in CI.

```bash
python3 - <<'PY'
import json
import os
import subprocess

def check(*args):
    d = json.loads(subprocess.check_output([os.environ["RUSTY"], "diff", "--json", *args]))
    assert d["schema_version"] == 2 and (d["from"], d["to"]) == ("HEAD", "worktree")
    files = {f["path"]: f for f in d["files"]}
    assert d["changed_files"] == len(files) == len(d["files"])
    for kind in ("added", "deleted"):
        assert d["total_" + kind] == sum(f[kind + "_lines"] for f in files.values())
    for f in files.values():
        required = {"path", "status", "old_hash", "new_hash", "binary", "hunks", "added_lines", "deleted_lines"}
        assert required <= f.keys()
        if "--semantic" not in args:
            assert "semantic" not in f
        status = f["status"]
        if isinstance(status, dict):
            assert set(status) == {"Renamed"} and isinstance(status["Renamed"]["from"], str)
        else:
            assert status in {"Added", "Deleted", "Modified"}
        if f["binary"] is not None:
            assert not f["hunks"]
        for h in f["hunks"]:
            assert {"old_start", "old_lines", "new_start", "new_lines", "lines"} <= h.keys()
            for line in h["lines"]:
                assert isinstance(line["terminated"], bool) and isinstance(line["content"], str)
                assert line["type"] in {"Context", "Add", "Delete"}
                for side, absent in [("old", "Add"), ("new", "Delete")]:
                    number = line[side + "_lineno"]
                    assert (number is None) if line["type"] == absent else (type(number) is int and number > 0)
    return files

plain = check()
assert len(plain) == 10 and plain["assets.bin"]["status"] == "Modified"
assert plain["assets.bin"]["binary"]["new_size"] == 14
assert check("-M")["src/new_name.rs"]["status"] == {"Renamed": {"from": "src/old_name.rs"}}
symbols = check("--semantic", "--", "src/lib.rs")["src/lib.rs"]["semantic"]["symbols"]
save = next(s for s in symbols if s["name"] == "save")
assert save["change"] == "modified" and any(c["name"] == "load" for c in save["callers"])
print("JSON contract: OK")
PY
```

Expected:

```text
JSON contract: OK
```

The validator covers plain, rename-aware and semantic output. Binary content
is described separately from the operation in schema 2.

---

## 12. Failure and boundary cases

These commands are expected to fail (exit 2 for clap validation, exit 1 for
runtime errors). Exact wording is current behaviour and may be improved later.

| Test | Command | Expected |
|---|---|---|
| Conflicting shorthands | `"$RUSTY" diff --stat --json` | exit 2, “cannot be used with” |
| Format plus shorthand | `"$RUSTY" diff --format json --numstat` | exit 2, conflict |
| Cached plus revision | `"$RUSTY" diff --cached HEAD` | exit 1, `` `--cached` cannot be combined with explicit revisions `` |
| Cached plus pathspec | `"$RUSTY" diff --cached -- src/lib.rs` | succeeds, filters to that path |
| Unknown algorithm | `"$RUSTY" diff --algorithm nope` | exit 2, possible values listed |
| Unknown format | `"$RUSTY" diff --format nope` | exit 2, possible values listed |
| Unknown colour | `"$RUSTY" diff --color nope` | exit 2, possible values listed |
| Invalid context | `"$RUSTY" diff --context nope` | exit 2, invalid digit |
| Similarity overflow | `"$RUSTY" diff --rename-similarity 101` | exit 2, outside `0..=100` |
| Invalid ancestor | `"$RUSTY" diff HEAD~xyz` | exit 1, invalid revision |
| Outside a repository | `cd /tmp && "$RUSTY" diff` | exit 1, `Not a rusty repository` |
| Empty pathspec | `"$RUSTY" diff --` | succeeds with the normal diff |
| No matching path | `"$RUSTY" diff -- nope.rs` | succeeds with no output |

Example of the conflict output:

```text
error: the argument '--stat' cannot be used with '--json'

Usage: rusty diff --stat [FROM] [TO] [-- <PATHSPEC>...]

For more information, try '--help'.
```

Example of the cached/revision error:

```text
Error: `--cached` cannot be combined with explicit revisions
```

Revision parsing supports `HEAD`, branch names, SHA-256 commit IDs, `index`,
`worktree`, `tree:<64-hex-id>` and ancestry expressions such as `HEAD~1` or `HEAD^`.

---

## 13. Commit-to-commit comparison

This is the final stateful test. It commits the dirty fixture and compares the
two commits directly.

```bash
cd "$LAB/diff-lab"

"$RUSTY" add .
"$RUSTY" commit --message "second"

"$RUSTY" diff
echo "worktree-exit=$?"
```

Expected: no output, `worktree-exit=0`.

```bash
"$RUSTY" diff base HEAD --numstat
```

Expected: the same ten rows and counts as the dirty worktree (section 3.2),
because `base` is the baseline commit and `HEAD` is now the second commit.

```bash
"$RUSTY" diff base HEAD --find-renames --numstat
```

Expected: the old/new rename pair is replaced by one target row:

```text
-\t-\tassets.bin
1\t1\tdocs/guide.txt
1\t1\tsrc/context.txt
1\t1\tsrc/lib.rs
4\t0\tsrc/math.rs
1\t0\tsrc/new_file.rs
1\t1\tsrc/new_name.rs
0\t1\tsrc/obsolete.rs
1\t1\tsrc/space.txt
```

Check unified commit-to-commit output:

```bash
"$RUSTY" diff base HEAD -- src/lib.rs
```

Expected: `-    1` and `+    2` with the same hunk shape as the working-tree
diff. Check JSON metadata:

```bash
"$RUSTY" diff base HEAD --json | python3 -c 'import json,sys; d=json.load(sys.stdin); print(d["from"], d["to"], d["changed_files"])'
```

Expected:

```text
base HEAD 10
```

Finally, the index now matches `HEAD`, so:

```bash
"$RUSTY" diff --cached
echo "cached-exit=$?"
```

Expected: no output, `cached-exit=0`.

---

## 14. Known parity observations

Use the dirty fixture from §1.3 for the untracked-file example, before
committing the changes in §13.

### 14.1 Untracked files are part of the worktree side

`rusty diff` walks the working tree, so an untracked file appears as an added
file:

```bash
"$RUSTY" diff --numstat -- src/new_file.rs
```

Expected:

```text
1\t0\tsrc/new_file.rs
```

`git diff` does not show untracked files. This is intentional in the current
source model: the worktree is a content source, not just the index overlay.

### 14.2 Ignored untracked files are omitted

The worktree walk applies `.rustyignore`. Tracked files remain visible:

```bash
T=$(mktemp -d /tmp/rusty-diff-ignore-XXXX)
cd "$T"
RUSTY_KG=0 "$RUSTY" init
printf '*.log\n' > .rustyignore
printf 'tracked\n' > tracked.txt
RUSTY_KG=0 "$RUSTY" add .
RUSTY_KG=0 "$RUSTY" commit --message "ignore base"
printf 'secret\n' > ignored.log
RUSTY_KG=0 "$RUSTY" diff --numstat
RUSTY_KG=0 "$RUSTY" status
```

Expected: `diff --numstat` prints nothing, and status reports:

```text
Working tree is clean
```

### 14.3 Stat treats binary changes as zero lines

Binary modifications should be identified with `--numstat` or JSON. `--stat`
prints `0 0` for them, which is a display choice, not a claim that nothing
changed.

### 14.4 Empty added files have no hunk

Adding a zero-byte file produces a file header and no `@@` hunk:

```bash
printf '' > empty.txt
"$RUSTY" diff -- empty.txt
```

Expected:

```text
diff --git a/empty.txt b/empty.txt
--- /dev/null
+++ b/empty.txt
```

This is valid: there are no lines to add.

---

## 15. Final checklist

Mark each item after running its section.

- [ ] `rusty --version` and `rusty diff --help` work.
- [ ] Baseline repository initializes and commits with the graph enabled.
- [ ] Default unified diff shows modified, added, deleted, renamed-pair, and
      binary entries.
- [ ] Unchanged `src/same.txt` is absent.
- [ ] `--stat` totals are `11 added / 7 deleted`.
- [ ] `--numstat` matches the stat totals and uses `-\t-` for binary.
- [ ] Side-by-side has two columns and a `|` separator.
- [ ] JSON has `schema_version: 2`, stable field names, and valid line records.
- [ ] `--json`, `--stat`, and `--numstat` match their `--format` equivalents.
- [ ] `--color always` emits ANSI escapes; `--color never` and piped `auto` do
      not.
- [ ] `--cached` shows `stable -> staged`; default shows `stable -> worktree`.
- [ ] `index worktree`, `HEAD index`, and reversed sides all match the matrix.
- [ ] `-u 0`, `-u 1`, and default context produce the expected hunk spans.
- [ ] `--ignore-whitespace` omits the whitespace-only file entirely.
- [ ] `--find-renames` reports old/new names and edits; threshold 51 disables
      this pair.
- [ ] Binary output contains no NUL bytes and reports sizes/hashes in JSON.
- [ ] Pathspec works with `--`, filters directories, and empty matches exit 0.
- [ ] All five algorithms and `--minimal` produce valid one-line counts.
- [ ] `--semantic` shows modified/added definitions, hunk ownership, and the
      direct caller `load`.
- [ ] `--semantic --json` exposes the same data under `files[].semantic`.
- [ ] A graph-disabled repository still gets definitions but no callers.
- [ ] A `--no-default-features` build rejects `--semantic` with the feature
      error.
- [ ] Invalid flags exit 2; invalid runtime state exits 1 with a clear message.
- [ ] After committing, `base..HEAD` shows the same changes and worktree diff is
      empty.
- [ ] No files under `src/tui/` were needed for any test.

If every box is checked, the diff feature is working end to end for the CLI.

---

## 16. Cleanup

```bash
cd /
rm -rf "$LAB" /tmp/rusty-diff.json /tmp/rusty-diff-binary.json /tmp/rusty-diff-semantic.json
```

If you built without default features, finish with a normal build:

```bash
cd "$SOURCE_ROOT"
cargo build --locked
```
