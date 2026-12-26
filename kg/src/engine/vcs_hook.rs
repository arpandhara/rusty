//! VCS hook bridge.
//!
//! A hook supplies a list of changed files, either explicitly, on standard
//! input, or by asking the VCS for the changed set. Each file is applied
//! through the same incremental invalidator used by [`super::Engine`], and the
//! hook records the commit that was indexed.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;
use std::process::Command;
use std::str::FromStr;

use super::Engine;
use super::error::EngineError;
use super::invalidator::FileStatus;

/// Supported version-control systems.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VcsKind {
    /// The Rusty VCS.
    Rusty,
    /// Git.
    Git,
}

impl VcsKind {
    /// Stable wire name used by the CLI and reports.
    pub fn as_str(self) -> &'static str {
        match self {
            VcsKind::Rusty => "rusty",
            VcsKind::Git => "git",
        }
    }
}

impl std::fmt::Display for VcsKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for VcsKind {
    type Err = EngineError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "rusty" => Ok(VcsKind::Rusty),
            "git" => Ok(VcsKind::Git),
            other => Err(EngineError::UnknownVcs(other.to_string())),
        }
    }
}

/// Hook lifecycle events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookEvent {
    /// Before a commit is created; usually reads the index/staging area.
    PreCommit,
    /// After a commit exists.
    PostCommit,
    /// After a merge commit.
    PostMerge,
    /// After a branch checkout.
    PostCheckout,
    /// After a rebase moves HEAD to a rewritten commit range.
    PostRebase,
    /// After a cherry-pick creates a commit and advances HEAD.
    PostCherryPick,
    /// After a tag operation records a target commit.
    PostTag,
    /// Explicit/manual invocation.
    Manual,
}

impl HookEvent {
    /// Stable wire name used by the CLI and reports.
    pub fn as_str(self) -> &'static str {
        match self {
            HookEvent::PreCommit => "pre-commit",
            HookEvent::PostCommit => "post-commit",
            HookEvent::PostMerge => "post-merge",
            HookEvent::PostCheckout => "post-checkout",
            HookEvent::PostRebase => "post-rebase",
            HookEvent::PostCherryPick => "post-cherry-pick",
            HookEvent::PostTag => "post-tag",
            HookEvent::Manual => "manual",
        }
    }
}

impl std::fmt::Display for HookEvent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for HookEvent {
    type Err = EngineError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "pre-commit" | "precommit" => Ok(HookEvent::PreCommit),
            "post-commit" | "postcommit" | "commit" => Ok(HookEvent::PostCommit),
            "post-merge" | "postmerge" | "merge" => Ok(HookEvent::PostMerge),
            "post-checkout" | "postcheckout" | "checkout" => Ok(HookEvent::PostCheckout),
            "post-rebase" | "postrebase" | "rebase" => Ok(HookEvent::PostRebase),
            "post-cherry-pick" | "postcherrypick" | "cherry-pick" | "cherrypick"
            | "cherry_pick" => Ok(HookEvent::PostCherryPick),
            "post-tag" | "posttag" | "tag" => Ok(HookEvent::PostTag),
            "manual" => Ok(HookEvent::Manual),
            other => Err(EngineError::UnknownHookEvent(other.to_string())),
        }
    }
}

/// One hook invocation.
#[derive(Debug, Clone)]
pub struct HookRequest {
    pub vcs: VcsKind,
    pub event: HookEvent,
    /// Restrict Git discovery to staged changes.
    pub staged_only: bool,
    /// Commit hash to record in `kg.meta::last_commit`.
    pub commit: Option<String>,
    /// Explicit changed paths. When non-empty, VCS discovery is not used.
    pub files: Vec<String>,
    /// Explicit structured file changes (with status and optional content).
    /// When non-empty, takes precedence over `files`, `read_stdin`, and VCS discovery.
    pub changes: Vec<FileChange>,
    /// Read newline-separated paths from standard input instead of asking the VCS.
    pub read_stdin: bool,
}

impl HookRequest {
    /// Construct a request for one VCS event with no explicit paths.
    pub fn new(vcs: VcsKind, event: HookEvent) -> Self {
        Self {
            vcs,
            event,
            staged_only: false,
            commit: None,
            files: Vec::new(),
            changes: Vec::new(),
            read_stdin: false,
        }
    }

    /// Record the commit that this hook run represents.
    pub fn with_commit(mut self, commit: impl Into<String>) -> Self {
        self.commit = Some(commit.into());
        self
    }

    /// Supply an explicit changed-file list.
    pub fn with_files<I, S>(mut self, files: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.files = files.into_iter().map(Into::into).collect();
        self
    }

    /// Supply explicit structured file changes (status + optional content).
    pub fn with_changes<I>(mut self, changes: I) -> Self
    where
        I: IntoIterator<Item = FileChange>,
    {
        self.changes = changes.into_iter().collect();
        self
    }

    /// Read paths from standard input instead of VCS discovery.
    pub fn from_stdin(mut self) -> Self {
        self.read_stdin = true;
        self
    }
}

/// A file that the hook could not apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookFailure {
    pub path: String,
    pub message: String,
}

/// VCS-reported change kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeStatus {
    /// Newly added.
    Added,
    /// Contents changed.
    Modified,
    /// Removed.
    Deleted,
    /// Moved from `old_path`.
    Renamed,
    /// Copied from `old_path`.
    Copied,
}

impl ChangeStatus {
    /// Stable wire name used by reports.
    pub fn as_str(self) -> &'static str {
        match self {
            ChangeStatus::Added => "added",
            ChangeStatus::Modified => "modified",
            ChangeStatus::Deleted => "deleted",
            ChangeStatus::Renamed => "renamed",
            ChangeStatus::Copied => "copied",
        }
    }
}

/// One changed path, including the source path of a rename or copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub status: ChangeStatus,
    /// Current path (for deletions, the removed path).
    pub path: String,
    /// Previous path for renames and copies.
    pub old_path: Option<String>,
    /// Optional inline file content (e.g. from a committed VCS blob).
    /// When present, the hook indexes this content instead of reading from disk.
    pub content: Option<String>,
}

impl FileChange {
    /// Build a modified-file change for an explicit path.
    pub fn modified(path: impl Into<String>) -> Self {
        Self {
            status: ChangeStatus::Modified,
            path: path.into(),
            old_path: None,
            content: None,
        }
    }

    /// Build an added-file change with inline blob content.
    pub fn added_with_content(path: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            status: ChangeStatus::Added,
            path: path.into(),
            old_path: None,
            content: Some(content.into()),
        }
    }

    /// Build a modified-file change with inline blob content.
    pub fn modified_with_content(path: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            status: ChangeStatus::Modified,
            path: path.into(),
            old_path: None,
            content: Some(content.into()),
        }
    }

    /// Build a deleted-file change.
    pub fn deleted(path: impl Into<String>) -> Self {
        Self {
            status: ChangeStatus::Deleted,
            path: path.into(),
            old_path: None,
            content: None,
        }
    }
}

/// Summary of one hook invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookReport {
    pub vcs: VcsKind,
    pub event: HookEvent,
    pub commit: Option<String>,
    pub files_seen: usize,
    /// Files with no registered language adapter; ignored by design.
    pub skipped: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub missing: usize,
    pub nodes_written: usize,
    pub nodes_removed: usize,
    pub edges_linked: usize,
    /// Import relationships linked by updated files.
    pub imports_linked: usize,
    /// Distinct import source paths that could not be resolved.
    pub unresolved_imports: usize,
    /// Return-type relationships linked by updated files.
    pub returns_linked: usize,
    pub failures: Vec<HookFailure>,
}

/// Split newline- or NUL-separated changed paths.
///
/// Git emits NUL-separated output with `-z`; hook stdin is conventionally
/// newline-separated. Empty entries are discarded and order is preserved.
pub fn parse_changed_paths(input: &str) -> Vec<String> {
    input
        .split(['\n', '\0'])
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// Parse `git diff --name-status -z` output.
///
/// Each record is a status token, then one path, or two paths for renames and
/// copies. Records for unsupported status codes are ignored.
pub fn parse_git_status(input: &str) -> Vec<FileChange> {
    let mut tokens = input
        .split('\0')
        .map(|token| token.trim_end_matches('\r'))
        .filter(|token| !token.is_empty());
    let mut changes = Vec::new();

    while let Some(token) = tokens.next() {
        let status = match token.chars().next() {
            Some('A') => ChangeStatus::Added,
            Some('M' | 'T' | 'U') => ChangeStatus::Modified,
            Some('D') => ChangeStatus::Deleted,
            Some('R') => ChangeStatus::Renamed,
            Some('C') => ChangeStatus::Copied,
            _ => continue,
        };

        match status {
            ChangeStatus::Renamed | ChangeStatus::Copied => {
                let (Some(old_path), Some(new_path)) = (tokens.next(), tokens.next()) else {
                    break;
                };
                changes.push(FileChange {
                    status,
                    path: new_path.to_string(),
                    old_path: Some(old_path.to_string()),
                    content: None,
                });
            }
            _ => {
                let Some(path) = tokens.next() else {
                    break;
                };
                changes.push(FileChange {
                    status,
                    path: path.to_string(),
                    old_path: None,
                    content: None,
                });
            }
        }
    }

    changes
}

/// Ask the VCS for the files changed by an event.
///
/// This is the path-only compatibility wrapper around [`discover_changes`].
/// Renames contribute both the old path (first) and the new path, so a caller
/// that applies each path still removes the stale subgraph.
///
/// Git uses `diff --cached` for pre-commit/staged runs and `diff-tree` for
/// post-commit/merge/checkout. Rusty is invoked with git-compatible arguments;
/// if the installed Rusty build does not support them, pass paths explicitly or
/// on stdin.
pub fn discover_changed_files(
    repo_root: &Path,
    vcs: VcsKind,
    event: HookEvent,
    staged_only: bool,
) -> Result<Vec<String>, EngineError> {
    let mut paths = Vec::new();
    for change in discover_changes(repo_root, vcs, event, staged_only)? {
        if let Some(old_path) = change.old_path.as_deref()
            && old_path != change.path
            && !paths.iter().any(|path| path == old_path)
        {
            paths.push(old_path.to_string());
        }
        if !paths.iter().any(|path| path == &change.path) {
            paths.push(change.path);
        }
    }
    Ok(paths)
}

/// Ask the VCS for structured changed-file records.
///
/// Unlike [`discover_changed_files`], this preserves deletes and the source
/// path of renames, so a hook can remove the old subgraph instead of leaving
/// stale nodes behind.
pub fn discover_changes(
    repo_root: &Path,
    vcs: VcsKind,
    event: HookEvent,
    staged_only: bool,
) -> Result<Vec<FileChange>, EngineError> {
    let arguments: Vec<&str> = if staged_only || event == HookEvent::PreCommit {
        vec![
            "diff",
            "--cached",
            "--name-status",
            "--diff-filter=ACMRTD",
            "-z",
        ]
    } else {
        match event {
            HookEvent::PostCommit
            | HookEvent::Manual
            | HookEvent::PostRebase
            | HookEvent::PostCherryPick
            | HookEvent::PostTag => vec![
                "diff-tree",
                "--root",
                "--no-commit-id",
                "--name-status",
                "-r",
                "-z",
                "HEAD",
            ],
            HookEvent::PostMerge => vec![
                "diff-tree",
                "--root",
                "-m",
                "--no-commit-id",
                "--name-status",
                "-r",
                "-z",
                "HEAD",
            ],
            HookEvent::PostCheckout => vec![
                "diff-tree",
                "--root",
                "--no-commit-id",
                "--name-status",
                "-r",
                "-z",
                "HEAD",
            ],
            HookEvent::PreCommit => unreachable!("pre-commit is handled by staged_only"),
        }
    };

    let program = match vcs {
        VcsKind::Git => "git",
        VcsKind::Rusty => "rusty",
    };
    let command_label = format!("{program} {}", arguments.join(" "));

    let output = Command::new(program)
        .current_dir(repo_root)
        .args(&arguments)
        .output()
        .map_err(|source| EngineError::VcsCommand {
            command: command_label.clone(),
            source,
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(EngineError::VcsFailed {
            command: command_label,
            stderr,
        });
    }

    let stdout = String::from_utf8(output.stdout).map_err(|error| {
        EngineError::HookInput(format!("VCS output is not valid UTF-8: {error}"))
    })?;

    Ok(parse_git_status(&stdout))
}

/// Read hook paths from standard input.
pub fn read_stdin_paths() -> Result<Vec<String>, EngineError> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .map_err(|error| EngineError::HookInput(error.to_string()))?;
    Ok(parse_changed_paths(&input))
}

/// Apply a hook request to an engine.
///
/// Per-file failures are collected instead of aborting the whole hook, so one
/// unreadable file does not block a commit. Paths without a registered language
/// adapter are skipped: VCS change lists routinely include documentation,
/// configuration, and build output. The commit hash is recorded only when no
/// file failed, so a partially applied commit can be retried.
pub fn run_hook(engine: &mut Engine, request: &HookRequest) -> Result<HookReport, EngineError> {
    engine.store().require_writer()?;
    let changes: Vec<FileChange> = if !request.changes.is_empty() {
        request.changes.clone()
    } else if !request.files.is_empty() {
        let unique: BTreeSet<String> = request.files.iter().cloned().collect();
        unique.into_iter().map(FileChange::modified).collect()
    } else if request.read_stdin {
        let unique: BTreeSet<String> = read_stdin_paths()?.into_iter().collect();
        unique.into_iter().map(FileChange::modified).collect()
    } else {
        discover_changes(
            engine.repo_root(),
            request.vcs,
            request.event,
            request.staged_only,
        )?
    };

    let mut report = HookReport {
        vcs: request.vcs,
        event: request.event,
        commit: None,
        files_seen: changes.len(),
        skipped: 0,
        updated: 0,
        unchanged: 0,
        removed: 0,
        missing: 0,
        nodes_written: 0,
        nodes_removed: 0,
        edges_linked: 0,
        imports_linked: 0,
        unresolved_imports: 0,
        returns_linked: 0,
        failures: Vec::new(),
    };

    for change in changes {
        if let Some(failure) = absolute_path_failure(&change) {
            report.failures.push(failure);
            continue;
        }
        apply_change(engine, &change, &mut report);
    }

    // Only the Rusty host can validate a whole Rusty commit against its
    // object store. A list of changed paths cannot attest to that snapshot.
    if request.vcs == VcsKind::Git
        && report.failures.is_empty()
        && let Some(commit) = request.commit.as_deref()
        && !commit.is_empty()
    {
        engine.store().set_last_commit(commit)?;
        report.commit = Some(commit.to_owned());
    }

    Ok(report)
}

/// Reject absolute paths in hook input before they reach the filesystem.
///
/// VCS adapters emit repository-relative paths. An explicit `--file` list or
/// stdin stream is untrusted, so an absolute path (POSIX or Windows-style) is a
/// failure rather than a silent skip.
fn absolute_path_failure(change: &FileChange) -> Option<HookFailure> {
    let absolute = if is_absolute_hook_path(&change.path) {
        Some(change.path.as_str())
    } else {
        change
            .old_path
            .as_deref()
            .filter(|path| is_absolute_hook_path(path))
    }?;

    Some(HookFailure {
        path: absolute.to_string(),
        message: "hook input paths must be repository-relative".to_string(),
    })
}

fn is_absolute_hook_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with('/')
        || path.starts_with('\\')
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

fn apply_change(engine: &mut Engine, change: &FileChange, report: &mut HookReport) {
    match change.status {
        ChangeStatus::Deleted => {
            remove_path(engine, &change.path, report, true);
        }
        ChangeStatus::Renamed => {
            let mut removed_old = true;
            if let Some(old_path) = change.old_path.as_deref()
                && old_path != change.path
                && engine.supports_path(old_path)
            {
                match engine.remove_file(old_path) {
                    Ok(removal) => {
                        if removal.status == FileStatus::Removed {
                            report.removed += 1;
                            report.nodes_removed += removal.nodes_removed;
                        }
                    }
                    Err(error) => {
                        report.failures.push(HookFailure {
                            path: old_path.to_string(),
                            message: error.to_string(),
                        });
                        removed_old = false;
                    }
                }
            }
            if removed_old {
                update_path(engine, change, report);
            }
        }
        ChangeStatus::Added | ChangeStatus::Modified | ChangeStatus::Copied => {
            update_path(engine, change, report);
        }
    }
}

fn update_path(engine: &mut Engine, change: &FileChange, report: &mut HookReport) {
    let path = change.path.as_str();
    if !engine.supports_path(path) || engine.is_ignored(path) {
        report.skipped += 1;
        return;
    }

    if change.content.is_none()
        && let Ok(meta) = std::fs::symlink_metadata(engine.repo_root().join(path))
        && meta.file_type().is_symlink()
    {
        report.skipped += 1;
        return;
    }

    let result = match change.content.as_deref() {
        Some(content) => engine.update_file_content(path, content),
        None => engine.apply_path(path),
    };

    match result {
        Ok(update) => {
            match update.status {
                FileStatus::Updated => report.updated += 1,
                FileStatus::Unchanged => report.unchanged += 1,
                FileStatus::Removed => report.removed += 1,
                FileStatus::Missing => {
                    report.missing += 1;
                    report.failures.push(HookFailure {
                        path: path.to_string(),
                        message: "expected file content for add/modify, but file was missing"
                            .to_string(),
                    });
                }
            }
            report.nodes_written += update.nodes_written;
            report.nodes_removed += update.nodes_removed;
            report.edges_linked += update.edges_linked;
            report.imports_linked += update.imports_linked;
            report.unresolved_imports += update.unresolved_imports;
            report.returns_linked += update.returns_linked;
        }
        Err(EngineError::InvalidUtf8 { .. }) => {
            report.skipped += 1;
        }
        Err(error) => report.failures.push(HookFailure {
            path: path.to_string(),
            message: error.to_string(),
        }),
    }
}

fn remove_path(engine: &mut Engine, path: &str, report: &mut HookReport, count_missing: bool) {
    if !engine.supports_path(path) {
        report.skipped += 1;
        return;
    }

    match engine.remove_file(path) {
        Ok(removal) => match removal.status {
            FileStatus::Removed => {
                report.removed += 1;
                report.nodes_removed += removal.nodes_removed;
            }
            FileStatus::Missing if count_missing => report.missing += 1,
            _ => {}
        },
        Err(EngineError::InvalidUtf8 { .. }) => {
            report.skipped += 1;
        }
        Err(error) => report.failures.push(HookFailure {
            path: path.to_string(),
            message: error.to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn write(root: &Path, path: &str, contents: &str) {
        let full = root.join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(full, contents).unwrap();
    }

    fn engine() -> (tempfile::TempDir, Engine) {
        let directory = tempfile::tempdir().unwrap();
        write(
            directory.path(),
            "src/lib.rs",
            "pub fn load() -> u32 { 1 }\n",
        );
        write(directory.path(), "src/main.rs", "fn main() {}\n");
        let mut engine = Engine::open(directory.path()).unwrap();
        engine.index_repository().unwrap();
        (directory, engine)
    }

    #[test]
    fn test_vcs_and_event_parsing() {
        assert_eq!(VcsKind::from_str("GIT").unwrap(), VcsKind::Git);
        assert_eq!(VcsKind::from_str("rusty").unwrap(), VcsKind::Rusty);
        assert_eq!(
            VcsKind::from_str("hg").unwrap_err().to_string(),
            "unknown VCS 'hg' (expected 'git' or 'rusty')"
        );

        assert_eq!(
            HookEvent::from_str("post-commit").unwrap(),
            HookEvent::PostCommit
        );
        assert_eq!(
            HookEvent::from_str("checkout").unwrap(),
            HookEvent::PostCheckout
        );
        assert_eq!(
            HookEvent::from_str("post-rebase").unwrap(),
            HookEvent::PostRebase
        );
        assert_eq!(
            HookEvent::from_str("cherry-pick").unwrap(),
            HookEvent::PostCherryPick
        );
        assert_eq!(HookEvent::from_str("tag").unwrap(), HookEvent::PostTag);
        assert_eq!(HookEvent::PostRebase.as_str(), "post-rebase");
        assert_eq!(HookEvent::PostCherryPick.as_str(), "post-cherry-pick");
        assert_eq!(HookEvent::PostTag.as_str(), "post-tag");
        assert!(HookEvent::from_str("nope").is_err());
        assert_eq!(HookEvent::PreCommit.as_str(), "pre-commit");
        assert_eq!(VcsKind::Git.as_str(), "git");
    }

    #[test]
    fn test_parse_changed_paths_handles_lines_and_nul() {
        assert_eq!(
            parse_changed_paths("src/a.rs\nsrc/b.rs\n\n"),
            vec!["src/a.rs".to_string(), "src/b.rs".to_string()]
        );
        assert_eq!(
            parse_changed_paths("src/a.rs\0src/b.rs\0"),
            vec!["src/a.rs".to_string(), "src/b.rs".to_string()]
        );
        assert!(parse_changed_paths("").is_empty());
    }

    #[test]
    fn test_parse_git_status_handles_add_modify_delete_rename() {
        let changes = parse_git_status(
            "A\0src/new.rs\0M\0src/edited.rs\0D\0src/gone.rs\0R100\0src/old.rs\0src/renamed.rs\0",
        );

        assert_eq!(changes.len(), 4);
        assert_eq!(changes[0].status, ChangeStatus::Added);
        assert_eq!(changes[0].path, "src/new.rs");
        assert_eq!(changes[1].status, ChangeStatus::Modified);
        assert_eq!(changes[2].status, ChangeStatus::Deleted);
        assert_eq!(changes[3].status, ChangeStatus::Renamed);
        assert_eq!(changes[3].path, "src/renamed.rs");
        assert_eq!(changes[3].old_path.as_deref(), Some("src/old.rs"));
    }

    #[test]
    fn test_rename_change_removes_old_subgraph_and_updates_new_file() {
        let (directory, mut engine) = engine();
        write(
            directory.path(),
            "src/core.rs",
            "pub fn load() -> u32 { 2 }\n",
        );
        std::fs::remove_file(directory.path().join("src/lib.rs")).unwrap();

        let mut report = empty_report();
        apply_change(
            &mut engine,
            &FileChange {
                status: ChangeStatus::Renamed,
                path: "src/core.rs".to_string(),
                old_path: Some("src/lib.rs".to_string()),
                content: None,
            },
            &mut report,
        );

        assert_eq!(report.removed, 1);
        assert_eq!(report.updated, 1);
        assert!(
            engine
                .graph()
                .unwrap()
                .find_nodes_by_file("src/lib.rs")
                .is_empty()
        );
        assert!(
            !engine
                .graph()
                .unwrap()
                .find_nodes_by_file("src/core.rs")
                .is_empty()
        );
        assert_eq!(engine.stored_hash("src/lib.rs").unwrap(), None);
        assert!(engine.stored_hash("src/core.rs").unwrap().is_some());
    }

    #[test]
    fn test_git_rename_is_discovered_and_applied() {
        fn git(directory: &Path, arguments: &[&str]) -> std::process::Output {
            Command::new("git")
                .current_dir(directory)
                .args(arguments)
                .output()
                .unwrap()
        }

        if Command::new("git").arg("--version").output().is_err() {
            return;
        }

        let directory = tempfile::tempdir().unwrap();
        write(
            directory.path(),
            "src/lib.rs",
            "pub fn load() -> u32 { 1 }\n",
        );
        assert!(git(directory.path(), &["init", "-q"]).status.success());
        assert!(
            git(
                directory.path(),
                &["config", "user.email", "test@example.com"]
            )
            .status
            .success()
        );
        assert!(
            git(directory.path(), &["config", "user.name", "Test"])
                .status
                .success()
        );
        assert!(git(directory.path(), &["add", "."]).status.success());
        assert!(
            git(directory.path(), &["commit", "-qm", "initial"])
                .status
                .success()
        );

        let mut engine = Engine::open(directory.path()).unwrap();
        engine.index_repository().unwrap();
        assert!(
            git(directory.path(), &["mv", "src/lib.rs", "src/core.rs"])
                .status
                .success()
        );

        let changes =
            discover_changes(directory.path(), VcsKind::Git, HookEvent::PreCommit, true).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].status, ChangeStatus::Renamed);

        let mut report = empty_report();
        for change in &changes {
            apply_change(&mut engine, change, &mut report);
        }

        assert_eq!(report.removed, 1);
        assert_eq!(report.updated, 1);
        assert!(
            engine
                .graph()
                .unwrap()
                .find_nodes_by_file("src/lib.rs")
                .is_empty()
        );
        assert!(
            !engine
                .graph()
                .unwrap()
                .find_nodes_by_file("src/core.rs")
                .is_empty()
        );
    }

    fn empty_report() -> HookReport {
        HookReport {
            vcs: VcsKind::Git,
            event: HookEvent::Manual,
            commit: None,
            files_seen: 0,
            skipped: 0,
            updated: 0,
            unchanged: 0,
            removed: 0,
            missing: 0,
            nodes_written: 0,
            nodes_removed: 0,
            edges_linked: 0,
            imports_linked: 0,
            unresolved_imports: 0,
            returns_linked: 0,
            failures: Vec::new(),
        }
    }

    #[test]
    fn test_hook_updates_and_removes_explicit_files() {
        let (directory, mut engine) = engine();
        write(
            directory.path(),
            "src/lib.rs",
            "pub fn load() -> u32 { 2 }\n",
        );
        std::fs::remove_file(directory.path().join("src/main.rs")).unwrap();

        let request = HookRequest::new(VcsKind::Git, HookEvent::PostCommit)
            .with_commit("deadbeef")
            .with_files(["src/lib.rs", "src/main.rs"]);
        let report = engine.run_hook(&request).unwrap();

        assert_eq!(report.files_seen, 2);
        assert_eq!(report.updated, 1);
        assert_eq!(report.removed, 1);
        assert_eq!(report.failures, Vec::new());
        assert_eq!(
            engine.store().last_commit().unwrap().as_deref(),
            Some("deadbeef")
        );
        assert!(engine.stored_hash("src/lib.rs").unwrap().is_some());
    }

    #[test]
    fn test_hook_reports_missing_files_as_failure() {
        let (_directory, mut engine) = engine();
        let request =
            HookRequest::new(VcsKind::Git, HookEvent::Manual).with_files(["src/never-existed.rs"]);
        let report = engine.run_hook(&request).unwrap();

        assert_eq!(report.files_seen, 1);
        assert_eq!(report.missing, 1);
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].path, "src/never-existed.rs");
    }

    #[test]
    fn test_hook_skips_unsupported_files() {
        let (directory, mut engine) = engine();
        write(directory.path(), "README.md", "# docs\n");
        let request = HookRequest::new(VcsKind::Git, HookEvent::Manual)
            .with_files(["README.md", "src/lib.rs"]);
        let report = engine.run_hook(&request).unwrap();

        assert_eq!(report.files_seen, 2);
        assert_eq!(report.skipped, 1);
        assert_eq!(report.unchanged, 1);
        assert!(report.failures.is_empty());
    }

    #[test]
    fn test_hook_collects_per_file_failures() {
        let (_directory, mut engine) = engine();
        let request = HookRequest::new(VcsKind::Git, HookEvent::Manual)
            .with_files(["../escape.rs", "src/lib.rs"]);
        let report = engine.run_hook(&request).unwrap();

        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].path, "../escape.rs");
        assert_eq!(report.unchanged, 1);
    }

    #[test]
    fn test_hook_rejects_absolute_paths() {
        let (_directory, mut engine) = engine();
        let request = HookRequest::new(VcsKind::Git, HookEvent::Manual).with_files([
            "/etc/passwd",
            "C:\\secret.rs",
            "src/lib.rs",
        ]);
        let report = engine.run_hook(&request).unwrap();

        assert_eq!(report.failures.len(), 2);
        assert_eq!(report.unchanged, 1);
        assert!(
            report
                .failures
                .iter()
                .all(|failure| failure.message.contains("repository-relative"))
        );
    }

    #[test]
    fn test_hook_does_not_record_commit_when_a_file_fails() {
        let (_directory, mut engine) = engine();
        let request = HookRequest::new(VcsKind::Git, HookEvent::Manual)
            .with_commit("deadbeef")
            .with_files(["../escape.rs"]);
        let report = engine.run_hook(&request).unwrap();

        assert_eq!(report.failures.len(), 1);
        assert_eq!(engine.store().last_commit().unwrap(), None);
    }

    #[test]
    fn test_hook_deduplicates_paths() {
        let (_directory, mut engine) = engine();
        let request = HookRequest::new(VcsKind::Git, HookEvent::Manual).with_files([
            "src/lib.rs",
            "src/lib.rs",
            "./src/lib.rs",
        ]);
        let report = engine.run_hook(&request).unwrap();

        assert_eq!(report.files_seen, 2);
        assert_eq!(report.unchanged, 2);
    }

    #[test]
    fn test_hook_without_files_and_without_vcs_reports_error() {
        let directory = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(directory.path()).unwrap();
        let request = HookRequest::new(VcsKind::Rusty, HookEvent::Manual);

        // An empty repository has no HEAD, so Rusty/Git discovery fails rather
        // than silently indexing nothing.
        assert!(engine.run_hook(&request).is_err());
    }

    #[test]
    fn test_manual_request_uses_explicit_files_even_with_stdin_flag() {
        let (directory, mut engine) = engine();
        write(
            directory.path(),
            "src/lib.rs",
            "pub fn load() -> u32 { 3 }\n",
        );
        let mut request =
            HookRequest::new(VcsKind::Git, HookEvent::Manual).with_files(["src/lib.rs"]);
        request.read_stdin = true;

        let report = engine.run_hook(&request).unwrap();
        assert_eq!(report.updated, 1);
    }

    #[test]
    fn test_hook_skips_ignored_files_like_full_discovery() {
        let (directory, mut engine) = engine();
        write(directory.path(), ".kgignore", "generated/\n");
        write(directory.path(), "generated/code.rs", "pub fn gen() {}\n");

        let request = HookRequest::new(VcsKind::Rusty, HookEvent::PostCommit).with_changes([
            FileChange::added_with_content("generated/code.rs", "pub fn gen() {}\n"),
        ]);
        let report = engine.run_hook(&request).unwrap();
        assert_eq!(report.skipped, 1);
        assert_eq!(report.updated, 0);
        assert!(
            engine
                .graph()
                .unwrap()
                .find_nodes_by_file("generated/code.rs")
                .is_empty()
        );
    }
}
