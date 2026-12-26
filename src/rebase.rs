use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::codegraph;
use crate::commit::{CommitMetadata, get_commit, get_commit_details};
use crate::index::Index;
use crate::merge::{
    MergeConflict, MergeConflictKind, MergeState, find_common_ancestor, is_ancestor,
    is_merge_in_progress,
};
use crate::objects;
use crate::path_check::{safe_join, validate_object_hash};
use crate::state::lock::{Mutation, begin};
use crate::state::revision::resolve_revision;
use crate::state::transaction::Transaction;
#[cfg(test)]
use crate::state::worktree::restore_working_tree;
use crate::state::worktree::{check_destinations, read_blob};
use crate::tree::{load_tree_files, write_tree};

const MAX_LCS_CELLS: usize = 250_000;
const REBASE_STATE_FILE: &str = "REBASE_STATE";

#[derive(Debug, Clone)]
pub struct RebaseOptions {
    pub upstream: Option<String>,
    pub onto: Option<String>,
    pub continue_rebase: bool,
    pub skip: bool,
    pub abort: bool,
    pub dry_run: bool,
    pub json: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RebaseState {
    pub orig_branch_ref: String,
    pub orig_head: String,
    pub onto: String,
    pub current_head: String,
    pub current_commit: Option<String>,
    pub remaining: Vec<String>,
    pub conflicts: Vec<MergeConflict>,
    pub skipped_commits: usize,
    pub replayed_commits: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct RebasePlanCommit {
    pub commit: String,
    pub short_commit: String,
    pub author: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RebasePlanPreview {
    pub branch: String,
    pub orig_head: String,
    pub onto: String,
    pub mode: String,
    pub commits_to_replay: Vec<RebasePlanCommit>,
}

#[derive(Serialize)]
struct RebasedStoredCommit {
    tree: String,
    message: String,
    parents: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timestamp: Option<u64>,
}

impl RebaseState {
    pub fn load(repo_path: &Path) -> Result<Option<Self>> {
        let path = safe_join(repo_path, REBASE_STATE_FILE)?;
        if !path.try_exists()? {
            return Ok(None);
        }
        let data = fs::read_to_string(&path)?;
        let state: RebaseState =
            serde_json::from_str(&data).context("Invalid REBASE_STATE file")?;
        crate::state::refs::validate_branch_ref(&state.orig_branch_ref)?;
        for conflict in &state.conflicts {
            crate::path_check::validate_worktree_path(&conflict.path)?;
        }
        let branch = safe_join(repo_path, &state.orig_branch_ref)?;
        for hash in [&state.orig_head, &state.current_head, &state.onto]
            .into_iter()
            .chain(&state.remaining)
            .chain(&state.current_commit)
        {
            validate_object_hash(hash)?;
        }
        if fs::read_to_string(branch)?.trim() != state.orig_head
            || fs::read_to_string(safe_join(repo_path, "HEAD")?)?.trim() != state.current_head
        {
            bail!("Branch or detached HEAD changed since the last rebase step");
        }
        Ok(Some(state))
    }
}

pub fn is_rebase_in_progress(repo_path: &Path) -> bool {
    repo_path.join(REBASE_STATE_FILE).exists()
}

pub fn run_rebase(repo_path: &Path, options: &RebaseOptions) -> Result<()> {
    let action_count =
        (options.continue_rebase as u8) + (options.skip as u8) + (options.abort as u8);
    if action_count > 1 {
        bail!("Use only one of --continue, --skip, or --abort at a time");
    }

    if action_count > 0 {
        if options.upstream.is_some() || options.onto.is_some() || options.dry_run {
            bail!(
                "--continue, --skip, and --abort cannot be combined with <upstream>, --onto, or --dry-run"
            );
        }
        if options.abort {
            return rebase_abort(repo_path);
        }
        if options.skip {
            return rebase_skip(repo_path);
        }
        return rebase_continue(repo_path);
    }

    if is_rebase_in_progress(repo_path) {
        bail!(
            "A rebase is already in progress. Run 'rusty rebase --continue', \
             'rusty rebase --skip', or 'rusty rebase --abort'."
        );
    }

    if is_merge_in_progress(repo_path) {
        bail!(
            "Merge in progress. Commit the merge or abort it first \
             (rusty merge --abort)."
        );
    }

    let upstream_input = match &options.upstream {
        Some(u) => u.clone(),
        None => {
            if !io::stdin().is_terminal() {
                bail!("Missing <UPSTREAM>. Usage: rusty rebase <UPSTREAM> [--onto <NEWBASE>]");
            }
            match prompt_for_upstream(repo_path)? {
                Some(u) => u,
                None => return Ok(()),
            }
        }
    };

    rebase_start(repo_path, &upstream_input, options)
}

fn prompt_for_upstream(repo_path: &Path) -> Result<Option<String>> {
    let head = fs::read_to_string(safe_join(repo_path, "HEAD")?)?;
    let current_branch = head.strip_prefix("ref: refs/heads/").unwrap_or("").trim();

    let mut branches = Vec::new();
    let heads_dir = safe_join(repo_path, "refs/heads")?;
    if heads_dir.is_dir() {
        collect_ref_names(&heads_dir, &heads_dir, "", &mut branches)?;
    }
    let remotes_dir = safe_join(repo_path, "refs/remotes/origin")?;
    if remotes_dir.is_dir() {
        collect_ref_names(&remotes_dir, &remotes_dir, "origin/", &mut branches)?;
    }
    branches.sort();

    println!("Available branches to rebase onto:");
    let mut shown = 0usize;
    for b in &branches {
        if b == current_branch {
            continue;
        }
        println!("  {}", b);
        shown += 1;
    }
    if shown == 0 {
        println!("  (no other branches found; you may enter a commit hash or revision)");
    }

    let stdin = io::stdin();
    let mut reader = stdin.lock();
    loop {
        print!("\nEnter upstream branch or commit to rebase onto (or 'e' to exit): ");
        io::stdout().flush()?;

        let mut input = String::new();
        if reader.read_line(&mut input)? == 0 {
            return Ok(None);
        }
        let trimmed = input.trim();
        if trimmed.eq_ignore_ascii_case("e") {
            return Ok(None);
        }
        if trimmed.is_empty() {
            println!("Please enter an upstream branch/commit, or 'e' to exit.");
            continue;
        }
        return Ok(Some(trimmed.to_string()));
    }
}

fn collect_ref_names(
    root: &Path,
    current: &Path,
    prefix: &str,
    out: &mut Vec<String>,
) -> Result<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_ref_names(root, &path, prefix, out)?;
        } else if entry.file_type()?.is_file() {
            let rel = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            out.push(format!("{}{}", prefix, rel));
        }
    }
    Ok(())
}

fn rebase_start(repo_path: &Path, upstream_spec: &str, options: &RebaseOptions) -> Result<()> {
    let _lock = begin(repo_path, Mutation::Normal)?;

    let branch_ref = read_attached_branch_ref(repo_path)?;
    crate::state::refs::validate_branch_ref(&branch_ref)?;
    let branch_name = branch_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(&branch_ref);

    let branch_path = safe_join(repo_path, &branch_ref)?;
    if !branch_path.is_file() {
        bail!("Current branch '{}' has no commits", branch_name);
    }
    let orig_head = fs::read_to_string(&branch_path)?.trim().to_string();
    if orig_head.is_empty() {
        bail!("Current branch '{}' has no commits", branch_name);
    }
    validate_object_hash(&orig_head)?;

    let upstream_hash = resolve_revision(repo_path, upstream_spec)?.commit_id;
    let onto_hash = match &options.onto {
        Some(spec) => resolve_revision(repo_path, spec)?.commit_id,
        None => upstream_hash.clone(),
    };

    // Require common ancestor so unrelated histories aren't silently rewritten.
    if find_common_ancestor(repo_path, &orig_head, &upstream_hash)?.is_none() {
        bail!(
            "No common ancestor found between '{}' and '{}'",
            branch_name,
            upstream_spec
        );
    }

    if options.onto.is_none() && is_ancestor(repo_path, &upstream_hash, &orig_head)? {
        if options.json {
            let preview = RebasePlanPreview {
                branch: branch_name.to_string(),
                orig_head,
                onto: onto_hash,
                mode: "up_to_date".to_string(),
                commits_to_replay: Vec::new(),
            };
            println!("{}", serde_json::to_string_pretty(&preview)?);
        } else {
            println!("Current branch '{}' is up to date.", branch_name);
        }
        return Ok(());
    }

    let can_fast_forward =
        options.onto.is_none() && is_ancestor(repo_path, &orig_head, &upstream_hash)?;

    let commits_to_replay = if can_fast_forward {
        Vec::new()
    } else {
        collect_replay_commits(repo_path, &orig_head, &upstream_hash)?
    };

    if options.dry_run || options.json {
        let mut plan_commits = Vec::with_capacity(commits_to_replay.len());
        for hash in &commits_to_replay {
            let (c, meta) = get_commit_details(repo_path, hash)?;
            plan_commits.push(RebasePlanCommit {
                short_commit: short_hash(hash).to_string(),
                commit: hash.clone(),
                author: meta.author.unwrap_or_else(|| "unknown".to_string()),
                message: c.message.lines().next().unwrap_or("").to_string(),
            });
        }
        let mode = if can_fast_forward {
            "fast_forward"
        } else if plan_commits.is_empty() {
            "up_to_date"
        } else {
            "replay"
        };
        let preview = RebasePlanPreview {
            branch: branch_name.to_string(),
            orig_head,
            onto: onto_hash,
            mode: mode.to_string(),
            commits_to_replay: plan_commits,
        };
        if options.json {
            println!("{}", serde_json::to_string_pretty(&preview)?);
        } else {
            print_dry_run_preview(&preview);
        }
        return Ok(());
    }

    ensure_clean_working_tree_and_index(repo_path, &orig_head)?;

    if can_fast_forward {
        let target_commit = get_commit(repo_path, &onto_hash)?;
        let target_files = load_tree_files(repo_path, &target_commit.tree)?;
        check_destinations(repo_path, target_files.keys())?;
        let mut tx = Transaction::new(repo_path, "rebase fast-forward");
        tx.tree(&target_files)?;
        tx.metadata(&branch_ref, &onto_hash);
        tx.commit()?;

        let kg_config = codegraph::requested_config(repo_path);
        codegraph::on_rebase(repo_path, &onto_hash, &kg_config)?;

        println!(
            "Fast-forwarded '{}' to {}.",
            branch_name,
            short_hash(&onto_hash)
        );
        return Ok(());
    }

    if commits_to_replay.is_empty() {
        println!("Current branch '{}' is up to date.", branch_name);
        return Ok(());
    }

    // Checkout onto base (detached HEAD) before replaying commits.
    let onto_commit = get_commit(repo_path, &onto_hash)?;
    let onto_files = load_tree_files(repo_path, &onto_commit.tree)?;
    check_destinations(repo_path, onto_files.keys())?;
    let mut tx = Transaction::new(repo_path, "rebase start");
    tx.tree(&onto_files)?;
    tx.metadata("HEAD", format!("{onto_hash}\n"));

    let state = RebaseState {
        orig_branch_ref: branch_ref,
        orig_head,
        onto: onto_hash.clone(),
        current_head: onto_hash,
        current_commit: None,
        remaining: commits_to_replay,
        conflicts: Vec::new(),
        skipped_commits: 0,
        replayed_commits: 0,
    };
    tx.json(REBASE_STATE_FILE, &state)?;
    tx.commit()?;

    drive_rebase_loop(repo_path, state)
}

fn rebase_continue(repo_path: &Path) -> Result<()> {
    let _lock = begin(repo_path, Mutation::Rebase)?;
    let mut tx = Transaction::new(repo_path, "rebase continue");

    let mut state = RebaseState::load(repo_path)?.context("No rebase in progress.")?;

    let merge_state = MergeState::load(repo_path)?;
    anyhow::ensure!(
        merge_state.as_ref().map(|s| &s.merge_head) == state.current_commit.as_ref(),
        "Inconsistent rebase conflict state"
    );
    if merge_state.is_some_and(|s| s.has_unresolved_conflicts()) {
        bail!(
            "Unresolved conflicts remain. Resolve them and run 'rusty add <files>' \
             before running 'rusty rebase --continue'."
        );
    }

    // Also guard against leftover conflict markers in previously conflicted paths.
    let repo_root = repo_path
        .parent()
        .context("Invalid repository path")?
        .canonicalize()?;
    for conflict in &state.conflicts {
        let full_path = safe_join(&repo_root, &conflict.path)?;
        if full_path.is_file()
            && let Ok(text) = fs::read_to_string(&full_path)
            && text.lines().any(|line| line.starts_with("<<<<<<< "))
        {
            bail!(
                "Conflict markers still present in '{}'. Resolve them and stage with 'rusty add'.",
                conflict.path
            );
        }
    }

    if let Some(commit_hash) = state.current_commit.take() {
        let (orig_commit, orig_meta) = get_commit_details(repo_path, &commit_hash)?;
        let new_tree = write_tree(repo_path)?;
        let head_commit = get_commit(repo_path, &state.current_head)?;

        if new_tree == head_commit.tree {
            println!(
                "  skipping empty commit {} ({})",
                short_hash(&commit_hash),
                first_line(&orig_commit.message)
            );
            state.skipped_commits += 1;
        } else {
            let new_hash = write_rebased_commit(
                repo_path,
                &new_tree,
                &orig_commit.message,
                &state.current_head,
                &orig_meta,
            )?;
            println!(
                "  replayed {} -> {} ({})",
                short_hash(&commit_hash),
                short_hash(&new_hash),
                first_line(&orig_commit.message)
            );
            state.current_head = new_hash;
            state.replayed_commits += 1;
            tx.metadata("HEAD", format!("{}\n", state.current_head));
        }
    }

    state.conflicts.clear();
    tx.remove("MERGE_STATE");
    tx.json(REBASE_STATE_FILE, &state)?;
    tx.commit()?;

    drive_rebase_loop(repo_path, state)
}

fn rebase_skip(repo_path: &Path) -> Result<()> {
    let _lock = begin(repo_path, Mutation::Rebase)?;

    let mut state = RebaseState::load(repo_path)?.context("No rebase in progress.")?;

    let skipped = state
        .current_commit
        .take()
        .context("No active conflicting commit to skip")?;

    let head_commit = get_commit(repo_path, &state.current_head)?;
    let head_files = load_tree_files(repo_path, &head_commit.tree)?;
    check_destinations(repo_path, head_files.keys())?;
    let mut tx = Transaction::new(repo_path, "rebase skip");
    tx.tree(&head_files)?;

    state.conflicts.clear();
    state.skipped_commits += 1;
    tx.remove("MERGE_STATE");
    tx.json(REBASE_STATE_FILE, &state)?;
    tx.commit()?;

    println!("Skipped commit {}.", short_hash(&skipped));

    drive_rebase_loop(repo_path, state)
}

fn rebase_abort(repo_path: &Path) -> Result<()> {
    let _lock = begin(repo_path, Mutation::Rebase)?;

    let state = RebaseState::load(repo_path)?.context("No rebase in progress.")?;

    let orig_commit = get_commit(repo_path, &state.orig_head)?;
    let orig_files = load_tree_files(repo_path, &orig_commit.tree)?;

    check_destinations(repo_path, orig_files.keys())?;
    let mut tx = Transaction::new(repo_path, "rebase abort");
    tx.tree(&orig_files)?;
    tx.metadata("HEAD", format!("ref: {}\n", state.orig_branch_ref));
    tx.remove("MERGE_STATE");
    tx.remove(REBASE_STATE_FILE);
    tx.commit()?;

    let kg_config = codegraph::requested_config(repo_path);
    codegraph::on_rebase(repo_path, &state.orig_head, &kg_config)?;

    let branch_name = state
        .orig_branch_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(&state.orig_branch_ref);
    println!(
        "Rebase aborted. Restored '{}' to {}.",
        branch_name,
        short_hash(&state.orig_head)
    );
    Ok(())
}

fn drive_rebase_loop(repo_path: &Path, mut state: RebaseState) -> Result<()> {
    while !state.remaining.is_empty() {
        // A stopped replay can be resumed after the index or disk changed.
        ensure_clean_working_tree_and_index(repo_path, &state.current_head)?;
        let commit_hash = state.remaining.remove(0);
        let (orig_commit, orig_meta) = get_commit_details(repo_path, &commit_hash)?;
        let parent_files = match orig_commit.parents.first() {
            Some(p) => {
                let p_commit = get_commit(repo_path, p)?;
                load_tree_files(repo_path, &p_commit.tree)?
            }
            None => BTreeMap::new(),
        };
        let theirs_files = load_tree_files(repo_path, &orig_commit.tree)?;

        let head_commit = get_commit(repo_path, &state.current_head)?;
        let ours_files = load_tree_files(repo_path, &head_commit.tree)?;

        let mut tx = Transaction::new(repo_path, "rebase replay");
        let outcome = plan_cherry_pick(
            repo_path,
            &mut tx,
            &parent_files,
            &ours_files,
            &theirs_files,
            short_hash(&state.current_head),
            short_hash(&commit_hash),
        )?;

        if outcome.conflicts.is_empty() {
            let new_tree = crate::tree::write_index_tree(repo_path, &outcome.index)?;
            if new_tree == head_commit.tree {
                println!(
                    "  skipping already-applied commit {} ({})",
                    short_hash(&commit_hash),
                    first_line(&orig_commit.message)
                );
                state.skipped_commits += 1;
            } else {
                let new_hash = write_rebased_commit(
                    repo_path,
                    &new_tree,
                    &orig_commit.message,
                    &state.current_head,
                    &orig_meta,
                )?;
                println!(
                    "  replayed {} -> {} ({})",
                    short_hash(&commit_hash),
                    short_hash(&new_hash),
                    first_line(&orig_commit.message)
                );
                state.current_head = new_hash;
                state.replayed_commits += 1;
                tx.metadata("HEAD", format!("{}\n", state.current_head));
            }
            tx.json(REBASE_STATE_FILE, &state)?;
            tx.commit()?;
        } else {
            let merge_state = MergeState {
                merge_head: commit_hash.clone(),
                conflicts: outcome.conflicts.clone(),
            };
            tx.json("MERGE_STATE", &merge_state)?;

            state.current_commit = Some(commit_hash.clone());
            state.conflicts = outcome.conflicts.clone();
            tx.json(REBASE_STATE_FILE, &state)?;
            tx.commit()?;

            println!(
                "\nRebase stopped at {} ({}) due to {} conflict(s):",
                short_hash(&commit_hash),
                first_line(&orig_commit.message),
                outcome.conflicts.len()
            );
            for conflict in &outcome.conflicts {
                println!("  CONFLICT ({}): {}", conflict.kind, conflict.path);
            }
            println!(
                "\nResolve conflicts, run 'rusty add <files>', then 'rusty rebase --continue'\n\
                 (or 'rusty rebase --skip' / 'rusty rebase --abort')."
            );
            return Ok(());
        }
    }

    // Rebase completed cleanly: update original branch ref and re-attach HEAD.
    let mut tx = Transaction::new(repo_path, "rebase finish");
    tx.metadata(&state.orig_branch_ref, &state.current_head);
    tx.metadata("HEAD", format!("ref: {}\n", state.orig_branch_ref));
    tx.remove("MERGE_STATE");
    tx.remove(REBASE_STATE_FILE);
    tx.commit()?;

    let kg_config = codegraph::requested_config(repo_path);
    codegraph::on_rebase(repo_path, &state.current_head, &kg_config)?;

    let branch_name = state
        .orig_branch_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(&state.orig_branch_ref);
    println!(
        "\nSuccessfully rebased '{}' onto {} ({} replayed, {} skipped).",
        branch_name,
        short_hash(&state.onto),
        state.replayed_commits,
        state.skipped_commits
    );

    Ok(())
}

struct CherryPickOutcome {
    conflicts: Vec<MergeConflict>,
    index: Index,
}

fn plan_cherry_pick(
    repo_path: &Path,
    tx: &mut Transaction<'_>,
    base: &BTreeMap<String, String>,
    ours: &BTreeMap<String, String>,
    theirs: &BTreeMap<String, String>,
    ours_label: &str,
    theirs_label: &str,
) -> Result<CherryPickOutcome> {
    let mut all_paths: Vec<String> = base
        .keys()
        .chain(ours.keys())
        .chain(theirs.keys())
        .cloned()
        .collect();
    all_paths.sort();
    all_paths.dedup();

    let mut final_clean_files = BTreeMap::new();
    let mut conflicts = Vec::new();
    let mut conflict_disk_writes: Vec<(String, Vec<u8>)> = Vec::new();
    let mut conflict_index_entries: Vec<(String, String)> = Vec::new();

    for path in all_paths {
        let base_h = base.get(&path);
        let ours_h = ours.get(&path);
        let theirs_h = theirs.get(&path);

        match (base_h, ours_h, theirs_h) {
            (_, Some(o), Some(t)) if o == t => {
                final_clean_files.insert(path, o.clone());
            }
            (_, None, None) => {}
            (b, o, t) if o == b => {
                if let Some(h) = t {
                    final_clean_files.insert(path, h.clone());
                }
            }
            (b, o, t) if t == b => {
                if let Some(h) = o {
                    final_clean_files.insert(path, h.clone());
                }
            }
            (Some(_), Some(o), None) => {
                final_clean_files.insert(path.clone(), o.clone());
                conflicts.push(MergeConflict {
                    path,
                    kind: MergeConflictKind::ModifyDelete,
                });
            }
            (Some(_), None, Some(t)) => {
                // Track the incoming file provisionally so skip and abort can
                // restore the previous tree. MERGE_STATE still blocks continue.
                conflict_index_entries.push((path.clone(), t.clone()));
                conflicts.push(MergeConflict {
                    path,
                    kind: MergeConflictKind::DeleteModify,
                });
            }
            (b, Some(o), Some(t)) => {
                let base_bytes = match b {
                    Some(bh) => read_blob(repo_path, bh)?,
                    None => Vec::new(),
                };
                let ours_bytes = read_blob(repo_path, o)?;
                let theirs_bytes = read_blob(repo_path, t)?;

                if is_binary(&base_bytes) || is_binary(&ours_bytes) || is_binary(&theirs_bytes) {
                    final_clean_files.insert(path.clone(), o.clone());
                    let kind = if b.is_some() {
                        MergeConflictKind::BothModified
                    } else {
                        MergeConflictKind::AddAdd
                    };
                    conflicts.push(MergeConflict { path, kind });
                    continue;
                }

                let base_text = String::from_utf8_lossy(&base_bytes);
                let ours_text = String::from_utf8_lossy(&ours_bytes);
                let theirs_text = String::from_utf8_lossy(&theirs_bytes);

                let (merged_text, has_conflict) = merge_three_way_text(
                    &base_text,
                    &ours_text,
                    &theirs_text,
                    ours_label,
                    theirs_label,
                );

                if has_conflict {
                    conflict_disk_writes.push((path.clone(), merged_text.into_bytes()));
                    conflict_index_entries.push((path.clone(), o.clone()));
                    let kind = if b.is_some() {
                        MergeConflictKind::BothModified
                    } else {
                        MergeConflictKind::AddAdd
                    };
                    conflicts.push(MergeConflict { path, kind });
                } else {
                    let merged_hash = store_blob_bytes(repo_path, merged_text.as_bytes())?;
                    final_clean_files.insert(path, merged_hash);
                }
            }
            (None, None, Some(t)) => {
                final_clean_files.insert(path, t.clone());
            }
            (None, Some(o), None) => {
                final_clean_files.insert(path, o.clone());
            }
        }
    }

    let mut disk_target = final_clean_files;
    for (p, h) in conflict_index_entries {
        disk_target.insert(p, h);
    }
    // A replay may introduce a path that was absent from both the original
    // tip and the onto tree. Check before restoring even the clean paths.
    check_destinations(
        repo_path,
        disk_target
            .keys()
            .chain(conflict_disk_writes.iter().map(|(path, _)| path)),
    )?;
    let index = tx.tree(&disk_target)?;

    for (rel_path, bytes) in conflict_disk_writes {
        tx.bytes(&rel_path, bytes);
    }

    Ok(CherryPickOutcome { conflicts, index })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiffEdit {
    base_start: usize,
    base_end: usize,
    replacement: Vec<String>,
}

/// Three-way line-level merge using LCS hunks relative to `base`.
/// Non-overlapping changes merge cleanly; overlapping/conflicting hunks emit
/// `<<<<<<<` / `=======` / `>>>>>>>` conflict markers.
fn merge_three_way_text(
    base: &str,
    ours: &str,
    theirs: &str,
    ours_label: &str,
    theirs_label: &str,
) -> (String, bool) {
    let base_lines = split_lines(base);
    let ours_lines = split_lines(ours);
    let theirs_lines = split_lines(theirs);

    let ours_edits = diff_edits(&base_lines, &ours_lines);
    let theirs_edits = diff_edits(&base_lines, &theirs_lines);

    let mut out: Vec<String> = Vec::new();
    let mut has_conflict = false;
    let mut base_pos = 0usize;
    let (mut i, mut j) = (0usize, 0usize);

    while i < ours_edits.len() || j < theirs_edits.len() {
        let take_ours_only = match (ours_edits.get(i), theirs_edits.get(j)) {
            (Some(oe), Some(te)) => {
                oe.base_end < te.base_start
                    && !(oe.base_start == te.base_start && oe.base_end == te.base_end)
            }
            (Some(_), None) => true,
            _ => false,
        };
        if take_ours_only {
            let oe = &ours_edits[i];
            out.extend(base_lines[base_pos..oe.base_start].iter().cloned());
            out.extend(oe.replacement.iter().cloned());
            base_pos = oe.base_end;
            i += 1;
            continue;
        }

        let take_theirs_only = match (ours_edits.get(i), theirs_edits.get(j)) {
            (Some(oe), Some(te)) => {
                te.base_end < oe.base_start
                    && !(oe.base_start == te.base_start && oe.base_end == te.base_end)
            }
            (None, Some(_)) => true,
            _ => false,
        };
        if take_theirs_only {
            let te = &theirs_edits[j];
            out.extend(base_lines[base_pos..te.base_start].iter().cloned());
            out.extend(te.replacement.iter().cloned());
            base_pos = te.base_end;
            j += 1;
            continue;
        }

        let mut cluster_start = usize::MAX;
        let mut cluster_end = 0usize;
        if let Some(oe) = ours_edits.get(i) {
            cluster_start = cluster_start.min(oe.base_start);
            cluster_end = cluster_end.max(oe.base_end);
        }
        if let Some(te) = theirs_edits.get(j) {
            cluster_start = cluster_start.min(te.base_start);
            cluster_end = cluster_end.max(te.base_end);
        }

        let i_start = i;
        let j_start = j;
        loop {
            let mut grew = false;
            while i < ours_edits.len() && edits_overlap(cluster_start, cluster_end, &ours_edits[i])
            {
                cluster_start = cluster_start.min(ours_edits[i].base_start);
                cluster_end = cluster_end.max(ours_edits[i].base_end);
                i += 1;
                grew = true;
            }
            while j < theirs_edits.len()
                && edits_overlap(cluster_start, cluster_end, &theirs_edits[j])
            {
                cluster_start = cluster_start.min(theirs_edits[j].base_start);
                cluster_end = cluster_end.max(theirs_edits[j].base_end);
                j += 1;
                grew = true;
            }
            if !grew {
                break;
            }
        }

        out.extend(base_lines[base_pos..cluster_start].iter().cloned());

        let ours_chunk = render_cluster(
            &base_lines,
            cluster_start,
            cluster_end,
            &ours_edits[i_start..i],
        );
        let theirs_chunk = render_cluster(
            &base_lines,
            cluster_start,
            cluster_end,
            &theirs_edits[j_start..j],
        );

        if ours_chunk == theirs_chunk {
            out.extend(ours_chunk);
        } else {
            has_conflict = true;
            out.push(format!("<<<<<<< {}", ours_label));
            out.extend(ours_chunk);
            out.push("=======".to_string());
            out.extend(theirs_chunk);
            out.push(format!(">>>>>>> {}", theirs_label));
        }

        base_pos = cluster_end;
    }

    out.extend(base_lines[base_pos..].iter().cloned());

    let mut result = out.join("\n");
    let had_trailing_newline = ours.ends_with('\n') || theirs.ends_with('\n');
    if had_trailing_newline && (!result.is_empty() || has_conflict) {
        result.push('\n');
    }

    (result, has_conflict)
}

fn edits_overlap(cluster_start: usize, cluster_end: usize, edit: &DiffEdit) -> bool {
    if cluster_start == cluster_end && edit.base_start == edit.base_end {
        return cluster_start == edit.base_start;
    }
    edit.base_start <= cluster_end && edit.base_end >= cluster_start
}

fn render_cluster(
    base_lines: &[String],
    cluster_start: usize,
    cluster_end: usize,
    edits: &[DiffEdit],
) -> Vec<String> {
    let mut out = Vec::new();
    let mut pos = cluster_start;
    for edit in edits {
        if edit.base_start > pos {
            out.extend(base_lines[pos..edit.base_start].iter().cloned());
        }
        out.extend(edit.replacement.iter().cloned());
        pos = edit.base_end;
    }
    if pos < cluster_end {
        out.extend(base_lines[pos..cluster_end].iter().cloned());
    }
    out
}

fn split_lines(text: &str) -> Vec<String> {
    text.lines().map(str::to_string).collect()
}

fn diff_edits(base: &[String], target: &[String]) -> Vec<DiffEdit> {
    let matches = align_lines(base, target);
    let mut edits = Vec::new();
    let (mut b_pos, mut t_pos) = (0usize, 0usize);

    for (mb, mt) in matches {
        if b_pos < mb || t_pos < mt {
            edits.push(DiffEdit {
                base_start: b_pos,
                base_end: mb,
                replacement: target[t_pos..mt].to_vec(),
            });
        }
        b_pos = mb + 1;
        t_pos = mt + 1;
    }

    if b_pos < base.len() || t_pos < target.len() {
        edits.push(DiffEdit {
            base_start: b_pos,
            base_end: base.len(),
            replacement: target[t_pos..].to_vec(),
        });
    }

    edits
}

fn align_lines(old_lines: &[String], new_lines: &[String]) -> Vec<(usize, usize)> {
    let old_len = old_lines.len();
    let new_len = new_lines.len();

    let mut prefix = 0usize;
    while prefix < old_len && prefix < new_len && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while prefix + suffix < old_len
        && prefix + suffix < new_len
        && old_lines[old_len - 1 - suffix] == new_lines[new_len - 1 - suffix]
    {
        suffix += 1;
    }

    let mut matches = Vec::with_capacity(prefix + suffix);
    for i in 0..prefix {
        matches.push((i, i));
    }

    let old_mid_end = old_len - suffix;
    let new_mid_end = new_len - suffix;
    let old_mid = &old_lines[prefix..old_mid_end];
    let new_mid = &new_lines[prefix..new_mid_end];

    if !old_mid.is_empty() && !new_mid.is_empty() {
        if old_mid.len().saturating_mul(new_mid.len()) <= MAX_LCS_CELLS {
            let n = old_mid.len();
            let m = new_mid.len();
            let mut dp = vec![vec![0usize; m + 1]; n + 1];
            for i in (0..n).rev() {
                for j in (0..m).rev() {
                    dp[i][j] = if old_mid[i] == new_mid[j] {
                        1 + dp[i + 1][j + 1]
                    } else {
                        dp[i + 1][j].max(dp[i][j + 1])
                    };
                }
            }

            let (mut i, mut j) = (0usize, 0usize);
            while i < n && j < m {
                if old_mid[i] == new_mid[j] {
                    matches.push((prefix + i, prefix + j));
                    i += 1;
                    j += 1;
                } else if dp[i + 1][j] >= dp[i][j + 1] {
                    i += 1;
                } else {
                    j += 1;
                }
            }
        } else {
            let mut old_cursor = 0usize;
            for (j, new_line) in new_mid.iter().enumerate() {
                if let Some(rel_i) = old_mid[old_cursor..].iter().position(|l| l == new_line) {
                    let i = old_cursor + rel_i;
                    matches.push((prefix + i, prefix + j));
                    old_cursor = i + 1;
                }
            }
        }
    }

    for k in 0..suffix {
        matches.push((old_mid_end + k, new_mid_end + k));
    }

    matches
}

fn collect_replay_commits(
    repo_path: &Path,
    orig_head: &str,
    upstream_hash: &str,
) -> Result<Vec<String>> {
    let mut commits = Vec::new();
    let mut visited = HashSet::new();
    let mut current = orig_head.to_string();

    loop {
        if is_ancestor(repo_path, &current, upstream_hash)? {
            break;
        }
        if !visited.insert(current.clone()) {
            bail!("Cycle detected while walking commits for rebase");
        }

        let commit = get_commit(repo_path, &current)?;
        if commit.parents.len() > 1 {
            bail!(
                "Cannot rebase merge commit {} ({}); only linear commit ranges are supported",
                short_hash(&current),
                first_line(&commit.message)
            );
        }

        commits.push(current.clone());
        match commit.parents.first() {
            Some(parent) => current = parent.clone(),
            None => break,
        }
    }

    commits.reverse();
    Ok(commits)
}

fn write_rebased_commit(
    repo_path: &Path,
    tree_hash: &str,
    message: &str,
    parent_hash: &str,
    orig_meta: &CommitMetadata,
) -> Result<String> {
    validate_object_hash(tree_hash)?;
    validate_object_hash(parent_hash)?;

    let timestamp = orig_meta.timestamp.or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs())
    });

    let stored = RebasedStoredCommit {
        tree: tree_hash.to_string(),
        message: message.to_string(),
        parents: vec![parent_hash.to_string()],
        author: orig_meta.author.clone(),
        timestamp,
    };

    let data = serde_json::to_vec(&stored)?;
    objects::publish(repo_path, "commits", &data)
}

fn store_blob_bytes(repo_path: &Path, data: &[u8]) -> Result<String> {
    objects::publish(repo_path, "blobs", data)
}

#[cfg(test)]
fn rebuild_and_save_index(repo_path: &Path, files: &BTreeMap<String, String>) -> Result<()> {
    let mut index = Index::new();
    for (path, hash) in files {
        index.add(path.clone(), hash.clone());
    }
    index.save(repo_path)
}

fn read_attached_branch_ref(repo_path: &Path) -> Result<String> {
    let head_content = fs::read_to_string(safe_join(repo_path, "HEAD")?)?;
    let branch_ref = head_content
        .trim()
        .strip_prefix("ref: ")
        .context("Cannot rebase while HEAD is detached")?
        .trim()
        .to_string();

    if !branch_ref.starts_with("refs/heads/") {
        bail!("Invalid HEAD reference '{}'", branch_ref);
    }
    Ok(branch_ref)
}

fn ensure_clean_working_tree_and_index(repo_path: &Path, current_hash: &str) -> Result<()> {
    let index = Index::load(repo_path)?;
    let current_commit = get_commit(repo_path, current_hash)?;
    let head_files = load_tree_files(repo_path, &current_commit.tree)?;

    if index.entries.len() != head_files.len() {
        bail!("Cannot rebase: you have staged changes. Commit or reset them first.");
    }
    for (path, entry) in &index.entries {
        if head_files.get(path) != Some(&entry.blob_hash) {
            bail!("Cannot rebase: you have staged changes. Commit or reset them first.");
        }
    }

    let repo_root = repo_path
        .parent()
        .context("Invalid repository path")?
        .canonicalize()?;

    for (path, expected_hash) in &head_files {
        let full_path = safe_join(&repo_root, path)?;
        if !full_path.exists() {
            bail!(
                "Cannot rebase: '{}' was deleted locally. Commit or restore it first.",
                path
            );
        }
        if !full_path.is_file() {
            bail!("Cannot rebase: '{}' is not a regular file.", path);
        }
        let actual_hash = objects::hash_file(&full_path)?;
        if &actual_hash != expected_hash {
            bail!(
                "Cannot rebase: '{}' has uncommitted changes. Commit or restore it first.",
                path
            );
        }
    }

    Ok(())
}

fn print_dry_run_preview(preview: &RebasePlanPreview) {
    println!("Rebase preview for branch '{}':", preview.branch);
    println!("  Current HEAD : {}", short_hash(&preview.orig_head));
    println!("  Target onto  : {}", short_hash(&preview.onto));
    println!("  Mode         : {}", preview.mode);
    if preview.commits_to_replay.is_empty() {
        println!("  Commits      : (none)");
    } else {
        println!("  Commits ({}) :", preview.commits_to_replay.len());
        for c in &preview.commits_to_replay {
            println!("    pick {}  {} ({})", c.short_commit, c.message, c.author);
        }
    }
}

fn is_binary(data: &[u8]) -> bool {
    data.iter().take(8000).any(|&b| b == 0) || std::str::from_utf8(data).is_err()
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

fn short_hash(hash: &str) -> &str {
    &hash[..8.min(hash.len())]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::hash_objects;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn setup_repo() -> (TempDir, PathBuf, PathBuf) {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo_path = root.join(".rusty");
        fs::create_dir_all(repo_path.join("objects/blobs")).unwrap();
        fs::create_dir_all(repo_path.join("objects/trees")).unwrap();
        fs::create_dir_all(repo_path.join("objects/commits")).unwrap();
        fs::create_dir_all(repo_path.join("refs/heads")).unwrap();
        fs::create_dir_all(repo_path.join("refs/remotes/origin")).unwrap();
        fs::write(repo_path.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(repo_path.join("index"), "").unwrap();
        fs::write(repo_path.join("config"), r#"{"remotes":{}}"#).unwrap();
        (dir, root, repo_path)
    }

    fn commit_on_current_branch(
        repo_path: &Path,
        root: &Path,
        files: &[(&str, &[u8])],
        deleted: &[&str],
        msg: &str,
        author: Option<&str>,
        timestamp: Option<u64>,
    ) -> String {
        let mut index = Index::load(repo_path).unwrap();
        for (rel, content) in files {
            let full = root.join(rel);
            if let Some(p) = full.parent() {
                fs::create_dir_all(p).unwrap();
            }
            fs::write(&full, content).unwrap();
            let hash = hash_objects(&full, repo_path).unwrap();
            index.add((*rel).to_string(), hash);
        }
        for rel in deleted {
            index.remove(rel);
            let full = root.join(rel);
            if full.exists() {
                fs::remove_file(full).unwrap();
            }
        }
        index.save(repo_path).unwrap();
        let tree = write_tree(repo_path).unwrap();

        let branch_ref = read_attached_branch_ref(repo_path).unwrap();
        let branch_path = repo_path.join(&branch_ref);
        let parents = if branch_path.is_file() {
            let h = fs::read_to_string(&branch_path).unwrap().trim().to_string();
            if h.is_empty() { vec![] } else { vec![h] }
        } else {
            vec![]
        };

        let stored = RebasedStoredCommit {
            tree,
            message: msg.to_string(),
            parents,
            author: author.map(str::to_string),
            timestamp,
        };
        let data = serde_json::to_vec(&stored).unwrap();
        let mut hasher = Sha256::new();
        hasher.update(&data);
        let hash = hex::encode(hasher.finalize());
        fs::write(repo_path.join("objects/commits").join(&hash), data).unwrap();
        fs::write(branch_path, &hash).unwrap();
        hash
    }

    fn checkout_branch_in_test(repo_path: &Path, branch: &str) {
        let target_hash = fs::read_to_string(repo_path.join("refs/heads").join(branch))
            .unwrap()
            .trim()
            .to_string();
        let commit = get_commit(repo_path, &target_hash).unwrap();
        let files = load_tree_files(repo_path, &commit.tree).unwrap();
        restore_working_tree(repo_path, &files).unwrap();
        rebuild_and_save_index(repo_path, &files).unwrap();
        fs::write(
            repo_path.join("HEAD"),
            format!("ref: refs/heads/{}\n", branch),
        )
        .unwrap();
    }

    fn opts_for(upstream: &str) -> RebaseOptions {
        RebaseOptions {
            upstream: Some(upstream.to_string()),
            onto: None,
            continue_rebase: false,
            skip: false,
            abort: false,
            dry_run: false,
            json: false,
        }
    }

    #[test]
    fn rebase_replays_linear_commits_onto_updated_upstream() {
        let (_dir, root, repo_path) = setup_repo();
        let c0 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("base.txt", b"v0\n")],
            &[],
            "base",
            Some("alice"),
            Some(100),
        );
        fs::write(repo_path.join("refs/heads/feature"), &c0).unwrap();

        let main_c1 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("main.txt", b"from main\n")],
            &[],
            "main work",
            Some("alice"),
            Some(200),
        );

        checkout_branch_in_test(&repo_path, "feature");
        let feat_c1 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("feat.txt", b"f1\n")],
            &[],
            "feat 1",
            Some("bob"),
            Some(300),
        );
        let feat_c2 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("feat2.txt", b"f2\n")],
            &[],
            "feat 2",
            Some("bob"),
            Some(400),
        );

        run_rebase(&repo_path, &opts_for("main")).unwrap();

        let new_head = fs::read_to_string(repo_path.join("refs/heads/feature"))
            .unwrap()
            .trim()
            .to_string();
        assert_ne!(new_head, feat_c2);
        assert!(root.join("main.txt").is_file());
        assert!(root.join("feat.txt").is_file());
        assert!(root.join("feat2.txt").is_file());

        let (c_top, _) = get_commit_details(&repo_path, &new_head).unwrap();
        assert_eq!(c_top.message, "feat 2");

        let (c_mid, _) = get_commit_details(&repo_path, &c_top.parents[0]).unwrap();
        assert_eq!(c_mid.message, "feat 1");
        assert_ne!(c_top.parents[0], feat_c1);
        assert_eq!(c_mid.parents, vec![main_c1]);
    }

    #[test]
    fn rebase_fast_forwards_when_branch_is_behind() {
        let (_dir, root, repo_path) = setup_repo();
        let c0 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("a.txt", b"1\n")],
            &[],
            "c0",
            Some("alice"),
            Some(100),
        );
        fs::write(repo_path.join("refs/heads/feature"), &c0).unwrap();
        let main_c1 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("a.txt", b"2\n")],
            &[],
            "c1",
            Some("alice"),
            Some(200),
        );

        checkout_branch_in_test(&repo_path, "feature");
        run_rebase(&repo_path, &opts_for("main")).unwrap();

        let feat_head = fs::read_to_string(repo_path.join("refs/heads/feature"))
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(feat_head, main_c1);
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "2\n");
    }

    #[test]
    fn rebase_reports_already_up_to_date_when_ahead() {
        let (_dir, root, repo_path) = setup_repo();
        let c0 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("a.txt", b"1\n")],
            &[],
            "c0",
            Some("alice"),
            Some(100),
        );
        fs::write(repo_path.join("refs/heads/feature"), &c0).unwrap();

        checkout_branch_in_test(&repo_path, "feature");
        let feat_c1 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("b.txt", b"2\n")],
            &[],
            "c1",
            Some("bob"),
            Some(200),
        );

        run_rebase(&repo_path, &opts_for("main")).unwrap();
        let feat_head = fs::read_to_string(repo_path.join("refs/heads/feature"))
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(feat_head, feat_c1);
    }

    #[test]
    fn rebase_merges_non_overlapping_changes_in_same_file_cleanly() {
        let (_dir, root, repo_path) = setup_repo();
        let c0 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("shared.txt", b"line1\nline2\nline3\nline4\nline5\n")],
            &[],
            "base",
            Some("alice"),
            Some(100),
        );
        fs::write(repo_path.join("refs/heads/feature"), &c0).unwrap();

        commit_on_current_branch(
            &repo_path,
            &root,
            &[("shared.txt", b"line1-main\nline2\nline3\nline4\nline5\n")],
            &[],
            "main top edit",
            Some("alice"),
            Some(200),
        );

        checkout_branch_in_test(&repo_path, "feature");
        commit_on_current_branch(
            &repo_path,
            &root,
            &[("shared.txt", b"line1\nline2\nline3\nline4\nline5-feat\n")],
            &[],
            "feat bottom edit",
            Some("bob"),
            Some(300),
        );

        run_rebase(&repo_path, &opts_for("main")).unwrap();
        assert!(!is_rebase_in_progress(&repo_path));
        assert_eq!(
            fs::read_to_string(root.join("shared.txt")).unwrap(),
            "line1-main\nline2\nline3\nline4\nline5-feat\n"
        );
    }

    #[test]
    fn rebase_skips_commit_already_applied_upstream() {
        let (_dir, root, repo_path) = setup_repo();
        let c0 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("f.txt", b"base\n")],
            &[],
            "base",
            Some("alice"),
            Some(100),
        );
        fs::write(repo_path.join("refs/heads/feature"), &c0).unwrap();

        let main_c1 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("f.txt", b"same-change\n")],
            &[],
            "applied on main",
            Some("alice"),
            Some(200),
        );

        checkout_branch_in_test(&repo_path, "feature");
        commit_on_current_branch(
            &repo_path,
            &root,
            &[("f.txt", b"same-change\n")],
            &[],
            "duplicate change",
            Some("bob"),
            Some(300),
        );

        run_rebase(&repo_path, &opts_for("main")).unwrap();
        let feat_head = fs::read_to_string(repo_path.join("refs/heads/feature"))
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(feat_head, main_c1);
    }

    #[test]
    fn rebase_pauses_on_conflict_and_continues_after_resolution() {
        let (_dir, root, repo_path) = setup_repo();
        let c0 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("c.txt", b"a\nb\nc\n")],
            &[],
            "base",
            Some("alice"),
            Some(100),
        );
        fs::write(repo_path.join("refs/heads/feature"), &c0).unwrap();

        commit_on_current_branch(
            &repo_path,
            &root,
            &[("c.txt", b"a\nb-main\nc\n")],
            &[],
            "main change",
            Some("alice"),
            Some(200),
        );

        checkout_branch_in_test(&repo_path, "feature");
        commit_on_current_branch(
            &repo_path,
            &root,
            &[("c.txt", b"a\nb-feat\nc\n")],
            &[],
            "feat conflict",
            Some("bob"),
            Some(300),
        );

        run_rebase(&repo_path, &opts_for("main")).unwrap();
        assert!(is_rebase_in_progress(&repo_path));

        let disk = fs::read_to_string(root.join("c.txt")).unwrap();
        assert!(disk.contains("<<<<<<<"));
        assert!(disk.contains("b-main"));
        assert!(disk.contains("b-feat"));

        let cont_opts = RebaseOptions {
            upstream: None,
            onto: None,
            continue_rebase: true,
            skip: false,
            abort: false,
            dry_run: false,
            json: false,
        };
        assert!(run_rebase(&repo_path, &cont_opts).is_err());

        fs::write(root.join("c.txt"), b"a\nb-resolved\nc\n").unwrap();
        let blob = hash_objects(&root.join("c.txt"), &repo_path).unwrap();
        let mut idx = Index::load(&repo_path).unwrap();
        idx.add("c.txt".to_string(), blob);
        idx.save(&repo_path).unwrap();
        if let Some(mut ms) = MergeState::load(&repo_path).unwrap() {
            ms.resolve_path("c.txt");
            ms.save(&repo_path).unwrap();
        }

        run_rebase(&repo_path, &cont_opts).unwrap();
        assert!(!is_rebase_in_progress(&repo_path));
        assert_eq!(
            fs::read_to_string(root.join("c.txt")).unwrap(),
            "a\nb-resolved\nc\n"
        );
    }

    #[test]
    fn rebase_skip_drops_conflicting_commit_and_completes() {
        let (_dir, root, repo_path) = setup_repo();
        let c0 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("c.txt", b"base\n")],
            &[],
            "base",
            Some("alice"),
            Some(100),
        );
        fs::write(repo_path.join("refs/heads/feature"), &c0).unwrap();

        let main_c1 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("c.txt", b"main\n")],
            &[],
            "main",
            Some("alice"),
            Some(200),
        );

        checkout_branch_in_test(&repo_path, "feature");
        commit_on_current_branch(
            &repo_path,
            &root,
            &[("c.txt", b"feat\n")],
            &[],
            "feat1",
            Some("bob"),
            Some(300),
        );
        commit_on_current_branch(
            &repo_path,
            &root,
            &[("extra.txt", b"keep\n")],
            &[],
            "feat2",
            Some("bob"),
            Some(400),
        );

        run_rebase(&repo_path, &opts_for("main")).unwrap();
        assert!(is_rebase_in_progress(&repo_path));

        let skip_opts = RebaseOptions {
            upstream: None,
            onto: None,
            continue_rebase: false,
            skip: true,
            abort: false,
            dry_run: false,
            json: false,
        };
        run_rebase(&repo_path, &skip_opts).unwrap();
        assert!(!is_rebase_in_progress(&repo_path));
        assert_eq!(fs::read_to_string(root.join("c.txt")).unwrap(), "main\n");
        assert!(root.join("extra.txt").is_file());

        let final_head = fs::read_to_string(repo_path.join("refs/heads/feature"))
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(
            get_commit(&repo_path, &final_head).unwrap().parents,
            vec![main_c1]
        );
    }

    #[test]
    fn rebase_abort_restores_original_branch_and_worktree() {
        let (_dir, root, repo_path) = setup_repo();
        let c0 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("c.txt", b"base\n")],
            &[],
            "base",
            Some("alice"),
            Some(100),
        );
        fs::write(repo_path.join("refs/heads/feature"), &c0).unwrap();

        commit_on_current_branch(
            &repo_path,
            &root,
            &[("c.txt", b"main\n")],
            &[],
            "main",
            Some("alice"),
            Some(200),
        );

        checkout_branch_in_test(&repo_path, "feature");
        let feat_c1 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("c.txt", b"feat\n")],
            &[],
            "feat1",
            Some("bob"),
            Some(300),
        );

        run_rebase(&repo_path, &opts_for("main")).unwrap();
        assert!(is_rebase_in_progress(&repo_path));

        let abort_opts = RebaseOptions {
            upstream: None,
            onto: None,
            continue_rebase: false,
            skip: false,
            abort: true,
            dry_run: false,
            json: false,
        };
        run_rebase(&repo_path, &abort_opts).unwrap();
        assert!(!is_rebase_in_progress(&repo_path));
        assert_eq!(
            fs::read_to_string(repo_path.join("refs/heads/feature"))
                .unwrap()
                .trim(),
            feat_c1
        );
        assert_eq!(fs::read_to_string(root.join("c.txt")).unwrap(), "feat\n");
    }

    #[test]
    fn rebase_onto_replays_only_range_after_old_upstream() {
        let (_dir, root, repo_path) = setup_repo();
        let c0 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("base.txt", b"0\n")],
            &[],
            "base",
            Some("alice"),
            Some(100),
        );
        fs::write(repo_path.join("refs/heads/old_base"), &c0).unwrap();
        fs::write(repo_path.join("refs/heads/new_base"), &c0).unwrap();

        checkout_branch_in_test(&repo_path, "new_base");
        let nb1 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("new.txt", b"nb\n")],
            &[],
            "new base work",
            Some("alice"),
            Some(200),
        );

        checkout_branch_in_test(&repo_path, "old_base");
        let ob1 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("old.txt", b"ob\n")],
            &[],
            "old base work",
            Some("alice"),
            Some(300),
        );
        fs::write(repo_path.join("refs/heads/topic"), &ob1).unwrap();

        checkout_branch_in_test(&repo_path, "topic");
        commit_on_current_branch(
            &repo_path,
            &root,
            &[("topic.txt", b"topic\n")],
            &[],
            "topic work",
            Some("bob"),
            Some(400),
        );

        let mut onto_opts = opts_for("old_base");
        onto_opts.onto = Some("new_base".to_string());
        run_rebase(&repo_path, &onto_opts).unwrap();

        assert!(root.join("new.txt").is_file());
        assert!(root.join("topic.txt").is_file());
        assert!(!root.join("old.txt").exists());
        let final_head = fs::read_to_string(repo_path.join("refs/heads/topic"))
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(
            get_commit(&repo_path, &final_head).unwrap().parents,
            vec![nb1]
        );
    }

    #[test]
    fn rebase_preserves_original_author_and_timestamp() {
        let (_dir, root, repo_path) = setup_repo();
        let c0 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("base.txt", b"0\n")],
            &[],
            "base",
            Some("alice"),
            Some(1_700_000_000),
        );
        fs::write(repo_path.join("refs/heads/feature"), &c0).unwrap();

        commit_on_current_branch(
            &repo_path,
            &root,
            &[("main.txt", b"m\n")],
            &[],
            "main",
            Some("alice"),
            Some(1_700_000_100),
        );

        checkout_branch_in_test(&repo_path, "feature");
        commit_on_current_branch(
            &repo_path,
            &root,
            &[("feat.txt", b"f\n")],
            &[],
            "authored feat",
            Some("charlie <charlie@example.com>"),
            Some(1_700_000_250),
        );

        run_rebase(&repo_path, &opts_for("main")).unwrap();
        let new_head = fs::read_to_string(repo_path.join("refs/heads/feature"))
            .unwrap()
            .trim()
            .to_string();
        let (commit, meta) = get_commit_details(&repo_path, &new_head).unwrap();
        assert_eq!(commit.message, "authored feat");
        assert_eq!(
            meta.author.as_deref(),
            Some("charlie <charlie@example.com>")
        );
        assert_eq!(meta.timestamp, Some(1_700_000_250));
    }

    #[test]
    fn rebase_refuses_dirty_working_tree_and_merge_in_progress() {
        let (_dir, root, repo_path) = setup_repo();
        let c0 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("a.txt", b"1\n")],
            &[],
            "c0",
            Some("alice"),
            Some(100),
        );
        fs::write(repo_path.join("refs/heads/feature"), &c0).unwrap();
        commit_on_current_branch(
            &repo_path,
            &root,
            &[("b.txt", b"2\n")],
            &[],
            "c1",
            Some("alice"),
            Some(200),
        );

        checkout_branch_in_test(&repo_path, "feature");
        commit_on_current_branch(
            &repo_path,
            &root,
            &[("c.txt", b"3\n")],
            &[],
            "feat",
            Some("bob"),
            Some(300),
        );

        // Dirty worktree refuses rebase.
        fs::write(root.join("c.txt"), b"dirty\n").unwrap();
        assert!(run_rebase(&repo_path, &opts_for("main")).is_err());

        // Restore clean worktree, then simulate active merge.
        fs::write(root.join("c.txt"), b"3\n").unwrap();
        fs::write(repo_path.join("MERGE_HEAD"), &c0).unwrap();
        let err = run_rebase(&repo_path, &opts_for("main")).unwrap_err();
        assert!(err.to_string().contains("Merge in progress"));
    }

    #[test]
    fn rebase_dry_run_and_json_do_not_mutate_repo() {
        let (_dir, root, repo_path) = setup_repo();
        let c0 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("a.txt", b"1\n")],
            &[],
            "c0",
            Some("alice"),
            Some(100),
        );
        fs::write(repo_path.join("refs/heads/feature"), &c0).unwrap();
        commit_on_current_branch(
            &repo_path,
            &root,
            &[("b.txt", b"2\n")],
            &[],
            "c1",
            Some("alice"),
            Some(200),
        );

        checkout_branch_in_test(&repo_path, "feature");
        let feat_c1 = commit_on_current_branch(
            &repo_path,
            &root,
            &[("c.txt", b"3\n")],
            &[],
            "feat",
            Some("bob"),
            Some(300),
        );

        let mut dry = opts_for("main");
        dry.dry_run = true;
        run_rebase(&repo_path, &dry).unwrap();

        let mut json_opts = opts_for("main");
        json_opts.json = true;
        run_rebase(&repo_path, &json_opts).unwrap();

        assert!(!is_rebase_in_progress(&repo_path));
        assert_eq!(
            fs::read_to_string(repo_path.join("refs/heads/feature"))
                .unwrap()
                .trim(),
            feat_c1
        );
        assert!(!root.join("b.txt").exists());
    }
}
