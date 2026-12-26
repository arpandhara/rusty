use anyhow::Result;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;

use crate::commit::{Commit, get_commit};
use crate::repository::get_head_commit;
use crate::tree::load_tree_files;

const DEFAULT_MAX_LOG_COMMITS: usize = 5;
const MAX_DIFF_LINES_PER_FILE: usize = 40;
const GREEN: &str = "\x1b[32m";
const RED: &str = "\x1b[31m";
const RESET: &str = "\x1b[0m";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub hash: String,
    pub commit: Commit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileChangeKind {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    pub kind: FileChangeKind,
    pub old_hash: Option<String>,
    pub new_hash: Option<String>,
}

pub fn show_log(repo_path: &Path) -> Result<()> {
    let start_hash = match get_head_commit(repo_path)? {
        Some(hash) => hash,
        None => {
            println!("No commits yet");
            return Ok(());
        }
    };

    // ------------------------------------------------------------
    // 1. Show top 5 commits from HEAD
    // ------------------------------------------------------------
    let (top_entries, has_more) =
        collect_matching_commits(repo_path, &start_hash, None, Some(DEFAULT_MAX_LOG_COMMITS))?;

    if top_entries.is_empty() {
        println!("No commits yet");
        return Ok(());
    }

    print_entries(repo_path, &top_entries);

    if has_more {
        println!("... (showing top {} commits)", DEFAULT_MAX_LOG_COMMITS);
    }

    // Skip interactive prompt when stdin is not a terminal (e.g. piped/scripts).
    if !io::stdin().is_terminal() {
        return Ok(());
    }

    // ------------------------------------------------------------
    // 2. Interactive search by commit name ('e' to exit)
    // ------------------------------------------------------------
    let stdin = io::stdin();
    let mut reader = stdin.lock();

    'search_loop: loop {
        print!("\nSearch commit by name (or press 'e' to exit): ");
        io::stdout().flush()?;

        let mut input = String::new();
        let bytes_read = reader.read_line(&mut input)?;
        if bytes_read == 0 {
            break;
        }

        let query = input.trim();
        if query.eq_ignore_ascii_case("e") {
            break;
        }

        if query.is_empty() {
            println!("Please enter a commit name to search, or 'e' to exit.");
            continue;
        }

        let (matches, _) = collect_matching_commits(repo_path, &start_hash, Some(query), None)?;
        if matches.is_empty() {
            println!("No commits found matching \"{}\"", query);
        } else {
            println!();
            for entry in &matches {
                print_entry(repo_path, entry);

                print!("       See changes? (y = yes, n = skip, e = exit): ");
                io::stdout().flush()?;

                let mut choice = String::new();
                let choice_bytes = reader.read_line(&mut choice)?;
                if choice_bytes == 0 {
                    break 'search_loop;
                }

                let choice = choice.trim();
                if choice.eq_ignore_ascii_case("e") {
                    break 'search_loop;
                } else if choice.eq_ignore_ascii_case("y") || choice.eq_ignore_ascii_case("yes") {
                    print_commit_changes(repo_path, entry)?;
                }
                println!();
            }
        }
    }

    Ok(())
}

fn print_entry(repo_path: &Path, entry: &LogEntry) {
    println!("commit {}", entry.hash);
    println!("       {}", entry.commit.message);

    if entry.commit.parents.len() > 1 {
        println!("       merge parents: {}", entry.commit.parents.join(", "));
    }

    if let Ok((added, deleted)) = get_commit_line_stats(repo_path, &entry.commit) {
        println!(
            "       {}+{} lines changed/added{}, {}-{} lines deleted{}",
            GREEN, added, RESET, RED, deleted, RESET
        );
    }
}

fn print_entries(repo_path: &Path, entries: &[LogEntry]) {
    for entry in entries {
        print_entry(repo_path, entry);
        println!();
    }
}

/// Computes the file-level changes introduced by `commit` compared to its first parent
/// (or an empty tree if it is the initial commit).
pub fn get_commit_changes(repo_path: &Path, commit: &Commit) -> Result<Vec<FileChange>> {
    let current_files = load_tree_files(repo_path, &commit.tree)?;

    let parent_files: BTreeMap<String, String> = match commit.parents.first() {
        Some(parent_hash) => {
            let parent_commit = get_commit(repo_path, parent_hash)?;
            load_tree_files(repo_path, &parent_commit.tree)?
        }
        None => BTreeMap::new(),
    };

    let mut changes = Vec::new();

    for (path, new_hash) in &current_files {
        match parent_files.get(path) {
            None => changes.push(FileChange {
                path: path.clone(),
                kind: FileChangeKind::Added,
                old_hash: None,
                new_hash: Some(new_hash.clone()),
            }),
            Some(old_hash) if old_hash != new_hash => changes.push(FileChange {
                path: path.clone(),
                kind: FileChangeKind::Modified,
                old_hash: Some(old_hash.clone()),
                new_hash: Some(new_hash.clone()),
            }),
            _ => {}
        }
    }

    for (path, old_hash) in &parent_files {
        if !current_files.contains_key(path) {
            changes.push(FileChange {
                path: path.clone(),
                kind: FileChangeKind::Deleted,
                old_hash: Some(old_hash.clone()),
                new_hash: None,
            });
        }
    }

    changes.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(changes)
}

/// Counts total added/changed lines and deleted lines across all text files in `commit`.
pub fn get_commit_line_stats(repo_path: &Path, commit: &Commit) -> Result<(usize, usize)> {
    let changes = get_commit_changes(repo_path, commit)?;
    let mut total_added = 0usize;
    let mut total_deleted = 0usize;

    for change in &changes {
        let old_text = match &change.old_hash {
            Some(h) => match read_blob_text(repo_path, h) {
                Some(t) => t,
                None => continue,
            },
            None => String::new(),
        };

        let new_text = match &change.new_hash {
            Some(h) => match read_blob_text(repo_path, h) {
                Some(t) => t,
                None => continue,
            },
            None => String::new(),
        };

        for line in compute_line_diff(&old_text, &new_text) {
            if line.starts_with("+ ") {
                total_added += 1;
            } else if line.starts_with("- ") {
                total_deleted += 1;
            }
        }
    }

    Ok((total_added, total_deleted))
}

fn print_commit_changes(repo_path: &Path, entry: &LogEntry) -> Result<()> {
    let changes = match get_commit_changes(repo_path, &entry.commit) {
        Ok(c) => c,
        Err(err) => {
            println!("       (could not load commit changes: {})", err);
            return Ok(());
        }
    };

    if changes.is_empty() {
        println!("       (no file changes)");
        return Ok(());
    }

    println!("       Changes:");
    for change in &changes {
        let label = match change.kind {
            FileChangeKind::Added => "A",
            FileChangeKind::Modified => "M",
            FileChangeKind::Deleted => "D",
        };
        println!("         {}  {}", label, change.path);
        print_blob_diff(repo_path, change);
    }

    Ok(())
}

fn read_blob_text(repo_path: &Path, hash: &str) -> Option<String> {
    let bytes = crate::state::worktree::read_blob(repo_path, hash).ok()?;
    String::from_utf8(bytes).ok()
}

fn print_blob_diff(repo_path: &Path, change: &FileChange) {
    let old_text = match &change.old_hash {
        Some(h) => match read_blob_text(repo_path, h) {
            Some(t) => t,
            None => {
                println!("            (binary or missing previous blob)");
                return;
            }
        },
        None => String::new(),
    };

    let new_text = match &change.new_hash {
        Some(h) => match read_blob_text(repo_path, h) {
            Some(t) => t,
            None => {
                println!("            (binary or missing new blob)");
                return;
            }
        },
        None => String::new(),
    };

    let diff_lines = compute_line_diff(&old_text, &new_text);
    if diff_lines.is_empty() {
        return;
    }

    for line in diff_lines.iter().take(MAX_DIFF_LINES_PER_FILE) {
        if line.starts_with("+ ") {
            println!("            {}{}{}", GREEN, line, RESET);
        } else if line.starts_with("- ") {
            println!("            {}{}{}", RED, line, RESET);
        } else {
            println!("            {}", line);
        }
    }
    if diff_lines.len() > MAX_DIFF_LINES_PER_FILE {
        println!(
            "            ... ({} more diff lines)",
            diff_lines.len() - MAX_DIFF_LINES_PER_FILE
        );
    }
}

fn compute_line_diff(old_text: &str, new_text: &str) -> Vec<String> {
    let old_lines: Vec<&str> = old_text.lines().collect();
    let new_lines: Vec<&str> = new_text.lines().collect();

    // Guard against quadratic memory/time on very large files.
    if old_lines.len().saturating_mul(new_lines.len()) > 250_000 {
        return vec![format!(
            "(diff too large: {} old lines -> {} new lines)",
            old_lines.len(),
            new_lines.len()
        )];
    }

    let n = old_lines.len();
    let m = new_lines.len();
    let mut dp = vec![vec![0usize; m + 1]; n + 1];

    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if old_lines[i] == new_lines[j] {
                1 + dp[i + 1][j + 1]
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if old_lines[i] == new_lines[j] {
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            out.push(format!("- {}", old_lines[i]));
            i += 1;
        } else {
            out.push(format!("+ {}", new_lines[j]));
            j += 1;
        }
    }
    while i < n {
        out.push(format!("- {}", old_lines[i]));
        i += 1;
    }
    while j < m {
        out.push(format!("+ {}", new_lines[j]));
        j += 1;
    }

    out
}

/// Traverses the commit DAG starting from `start_hash` (BFS) and returns
/// commits whose message matches `query` (case-insensitive substring),
/// up to `limit` results.
pub fn collect_matching_commits(
    repo_path: &Path,
    start_hash: &str,
    query: Option<&str>,
    limit: Option<usize>,
) -> Result<(Vec<LogEntry>, bool)> {
    let needle = query
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(str::to_lowercase);

    let mut queue = VecDeque::new();
    let mut visited = HashSet::new();
    let mut results = Vec::new();
    let mut has_more = false;

    queue.push_back(start_hash.to_string());

    while let Some(current_hash) = queue.pop_front() {
        if let Some(max) = limit {
            if results.len() >= max {
                has_more = true;
                break;
            }
        }

        // Prevent visiting the same commit multiple times.
        if !visited.insert(current_hash.clone()) {
            continue;
        }

        let commit = get_commit(repo_path, &current_hash)?;

        let matches = match &needle {
            Some(q) => commit.message.to_lowercase().contains(q),
            None => true,
        };

        if matches {
            results.push(LogEntry {
                hash: current_hash,
                commit: commit.clone(),
            });
        }

        // Always enqueue parents so older matching commits are still found.
        for parent_hash in &commit.parents {
            if !visited.contains(parent_hash) {
                queue.push_back(parent_hash.clone());
            }
        }
    }

    Ok((results, has_more))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn store(repo: &Path, kind: &str, value: &impl serde::Serialize) -> String {
        crate::objects::publish(repo, kind, &serde_json::to_vec(value).unwrap()).unwrap()
    }

    fn history(repo: &Path, messages: &[&str]) -> Vec<String> {
        let mut ids = Vec::new();
        for message in messages {
            let commit = Commit {
                tree: "a".repeat(64),
                message: message.to_string(),
                parents: ids.last().cloned().into_iter().collect(),
            };
            ids.push(store(repo, "commits", &commit));
        }
        ids
    }

    #[test]
    fn top_five_limit_returns_has_more() {
        let tmp = TempDir::new().unwrap();
        let repo_path = tmp.path();

        let ids = history(
            repo_path,
            &["first", "second", "third", "fourth", "fifth", "sixth"],
        );

        let (entries, has_more) =
            collect_matching_commits(repo_path, &ids[5], None, Some(DEFAULT_MAX_LOG_COMMITS))
                .unwrap();

        assert!(has_more);
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].hash, ids[5]);
        assert_eq!(entries[4].hash, ids[1]);
    }

    #[test]
    fn search_commits_by_name_case_insensitive() {
        let tmp = TempDir::new().unwrap();
        let repo_path = tmp.path();

        let ids = history(
            repo_path,
            &[
                "Initial commit",
                "Add Login Flow",
                "Fix typo in README",
                "Refactor login validation",
                "Bump version",
                "Update docs",
            ],
        );

        let (entries, has_more) =
            collect_matching_commits(repo_path, &ids[5], Some("login"), None).unwrap();

        assert!(!has_more);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].hash, ids[3]);
        assert_eq!(entries[1].hash, ids[1]);
    }

    #[test]
    fn search_commits_no_match_returns_empty() {
        let tmp = TempDir::new().unwrap();
        let repo_path = tmp.path();

        let ids = history(repo_path, &["Initial commit"]);

        let (entries, has_more) =
            collect_matching_commits(repo_path, &ids[0], Some("nonexistent"), None).unwrap();

        assert!(!has_more);
        assert!(entries.is_empty());
    }

    #[test]
    fn commit_changes_detects_added_modified_deleted() {
        use crate::tree::{Tree, TreeEntry};

        let tmp = TempDir::new().unwrap();
        let repo_path = tmp.path();
        fs::create_dir_all(repo_path.join("objects").join("trees")).unwrap();
        fs::create_dir_all(repo_path.join("objects").join("commits")).unwrap();

        let tree1 = Tree {
            entries: vec![
                TreeEntry {
                    name: "keep.txt".to_string(),
                    object_hash: "a".repeat(64),
                    object_type: "blob".to_string(),
                },
                TreeEntry {
                    name: "modify.txt".to_string(),
                    object_hash: "b".repeat(64),
                    object_type: "blob".to_string(),
                },
                TreeEntry {
                    name: "delete.txt".to_string(),
                    object_hash: "c".repeat(64),
                    object_type: "blob".to_string(),
                },
            ],
        };
        let tree2 = Tree {
            entries: vec![
                TreeEntry {
                    name: "keep.txt".to_string(),
                    object_hash: "a".repeat(64),
                    object_type: "blob".to_string(),
                },
                TreeEntry {
                    name: "modify.txt".to_string(),
                    object_hash: "d".repeat(64),
                    object_type: "blob".to_string(),
                },
                TreeEntry {
                    name: "add.txt".to_string(),
                    object_hash: "e".repeat(64),
                    object_type: "blob".to_string(),
                },
            ],
        };

        let c1 = Commit {
            tree: store(repo_path, "trees", &tree1),
            message: "first".to_string(),
            parents: vec![],
        };
        let c2 = Commit {
            tree: store(repo_path, "trees", &tree2),
            message: "second".to_string(),
            parents: vec![store(repo_path, "commits", &c1)],
        };

        let changes = get_commit_changes(repo_path, &c2).unwrap();
        assert_eq!(changes.len(), 3);
        assert_eq!(changes[0].path, "add.txt");
        assert_eq!(changes[0].kind, FileChangeKind::Added);
        assert_eq!(changes[1].path, "delete.txt");
        assert_eq!(changes[1].kind, FileChangeKind::Deleted);
        assert_eq!(changes[2].path, "modify.txt");
        assert_eq!(changes[2].kind, FileChangeKind::Modified);
    }

    #[test]
    fn line_diff_shows_removed_and_added_lines() {
        let diff = compute_line_diff("line1\nold\nline3\n", "line1\nnew\nline3\n");
        assert_eq!(diff, vec!["- old", "+ new"]);
    }

    #[test]
    fn commit_line_stats_counts_added_and_deleted_lines() {
        use crate::tree::{Tree, TreeEntry};

        let tmp = TempDir::new().unwrap();
        let repo_path = tmp.path();
        fs::create_dir_all(repo_path.join("objects").join("trees")).unwrap();
        fs::create_dir_all(repo_path.join("objects").join("commits")).unwrap();
        fs::create_dir_all(repo_path.join("objects").join("blobs")).unwrap();

        let b1 = crate::objects::publish(repo_path, "blobs", b"line1\nold1\nold2\n").unwrap();
        let b2 = crate::objects::publish(repo_path, "blobs", b"line1\nnew1\n").unwrap();

        let tree1 = Tree {
            entries: vec![TreeEntry {
                name: "file.txt".to_string(),
                object_hash: b1,
                object_type: "blob".to_string(),
            }],
        };
        let tree2 = Tree {
            entries: vec![TreeEntry {
                name: "file.txt".to_string(),
                object_hash: b2,
                object_type: "blob".to_string(),
            }],
        };

        let c1 = Commit {
            tree: store(repo_path, "trees", &tree1),
            message: "first".to_string(),
            parents: vec![],
        };
        let c2 = Commit {
            tree: store(repo_path, "trees", &tree2),
            message: "second".to_string(),
            parents: vec![store(repo_path, "commits", &c1)],
        };

        let (added, deleted) = get_commit_line_stats(repo_path, &c2).unwrap();
        assert_eq!(added, 1);
        assert_eq!(deleted, 2);
    }
}
