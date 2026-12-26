mod add;
mod auth;
mod blame;
mod branch;
mod checkout;
mod cli;
mod clone;
mod codegraph;
mod commit;
mod diff;
mod fetch;
mod fsck;
mod ignore;
mod index;
mod log;
mod merge;
mod objects;
mod path_check;
mod pull;
mod push;
mod rebase;
mod remote;
mod repository;
mod reset;
mod rm;
mod stash;
mod state;
mod status;
mod tree;
mod tui;

use anyhow::Result;
use clap::Parser;
use cli::{Cli, Commands};
use std::path::PathBuf;

fn find_repo_path() -> Result<PathBuf> {
    Ok(state::Repository::discover()?.rusty_dir)
}

/// Run the shared CLI for both `rusty` and `rty`.
pub fn run() -> Result<()> {
    let cli = Cli::parse();

    let semantic_check = match &cli.command {
        Some(Commands::Merge { semantic_check, .. }) => *semantic_check,
        _ => None,
    };
    codegraph::set_cli_overrides(codegraph::CliOverrides {
        no_graph: cli.no_graph,
        semantic_check,
    });

    let cmd = match cli.command {
        Some(cmd) => cmd,
        None => Commands::Tui,
    };

    match cmd {
        Commands::Tui => {
            tui::run_tui()?;
        }

        Commands::Init => {
            repository::init()?;
        }

        Commands::HashObject { file } => {
            let repo_path = find_repo_path()?;
            let _guard = state::lock::begin(&repo_path, state::lock::Mutation::Normal)?;

            let hash = objects::hash_objects(&PathBuf::from(file), &repo_path)?;

            println!("Hash = {}", hash);
        }

        Commands::Add { file, force } => {
            let repo_path = find_repo_path()?;

            add::add_file(&PathBuf::from(file), &repo_path, force)?;
        }

        Commands::Status { ignored } => {
            let repo_path = find_repo_path()?;

            status::check_status(&repo_path, ignored)?;
        }

        Commands::CheckIgnore { verbose, paths } => {
            let repo_path = find_repo_path()?;

            if !ignore::check_ignore(&repo_path, &paths, verbose)? {
                std::process::exit(1);
            }
        }

        Commands::WriteTree => {
            let repo_path = find_repo_path()?;
            let _guard = state::lock::begin(&repo_path, state::lock::Mutation::Stage)?;

            let hash = tree::write_tree(&repo_path)?;

            println!("Root tree: {}", hash);
        }

        Commands::Commit { message } => {
            let repo_path = find_repo_path()?;

            let hash = commit::create_commit(&repo_path, message)?;

            println!("Created commit: {}", hash);
        }

        Commands::Log => {
            let repo_path = find_repo_path()?;

            log::show_log(&repo_path)?;
        }

        Commands::Push => {
            let repo_path = find_repo_path()?;

            push::push(&repo_path)?;
        }

        Commands::Fetch => {
            let repo_path = find_repo_path()?;

            fetch::fetch(&repo_path)?;
        }

        Commands::Diff {
            from,
            to,
            cached,
            pathspec,
            algorithm,
            context,
            find_renames,
            rename_similarity,
            minimal,
            ignore_whitespace,
            semantic,
            format,
            stat,
            numstat,
            json,
            color,
        } => {
            let repo_path = find_repo_path()?;

            let format = if json {
                diff::renderer::DiffFormat::Json
            } else if stat {
                diff::renderer::DiffFormat::Stat
            } else if numstat {
                diff::renderer::DiffFormat::Numstat
            } else {
                format.unwrap_or_default()
            };

            let args = diff::DiffArgs {
                from,
                to,
                cached,
                pathspec,
                algorithm,
                context,
                find_renames,
                rename_similarity,
                minimal,
                ignore_whitespace,
                semantic,
                format,
                color,
            };

            diff::run_diff(&repo_path, &args, &mut std::io::stdout())?;
        }

        Commands::Clone { url, directory } => {
            clone::clone(&url, directory)?;
        }

        Commands::Login { server } => {
            auth::login(server.as_deref())?;
        }

        Commands::Logout => {
            auth::logout()?;
        }

        Commands::Whoami => match auth::load_credentials()? {
            Some(creds) => {
                println!("Logged in as: {}", creds.email);

                if let Some(username) = creds.username {
                    println!("Username:     {}", username);
                }

                println!("Server:       {}", creds.server);
            }

            None => {
                println!("Not logged in. Run `rusty login` to authenticate.");
            }
        },

        Commands::Remote { command } => {
            let repo_path = find_repo_path()?;

            match command {
                cli::RemoteCommands::Add { name, url } => {
                    remote::add_remote(&repo_path, &name, &url)?;
                }
            }
        }
        Commands::Checkout { branch } => {
            let repo_path = find_repo_path()?;

            checkout::checkout(&repo_path, &branch)?;
        }
        Commands::Rm {
            cached,
            recursive,
            path,
        } => {
            let repo_path = find_repo_path()?;

            if cached {
                if recursive {
                    rm::rm_cached_recursive(&path, &repo_path)?;
                } else {
                    rm::rm_cached(&path, &repo_path)?;
                }
            } else {
                anyhow::bail!("only 'rm --cached' is currently supported");
            }
        }
        Commands::Merge {
            branch,
            abort,
            allow_missing_graph,
            semantic_check: _,
        } => {
            let repo_path = find_repo_path()?;
            if abort {
                merge::merge_abort(&repo_path)?;
            } else if let Some(branch_name) = branch {
                merge::merge(&repo_path, &branch_name, allow_missing_graph)?;
            } else {
                anyhow::bail!("Usage: rusty merge <branch> | rusty merge --abort");
            }
        }
        Commands::Branch { name, remote, all } => {
            let repo_path = find_repo_path()?;

            if remote && all {
                anyhow::bail!("Use either --remote or --all, not both");
            }

            if name.is_some() && (remote || all) {
                anyhow::bail!("Branch creation cannot be combined with --remote or --all");
            }

            match name {
                Some(name) => {
                    branch::create_branch(&repo_path, &name)?;
                }

                None => {
                    branch::list_branches(&repo_path, remote, all)?;
                }
            }
        }
        Commands::Pull => {
            let repo_path = find_repo_path()?;

            pull::pull(&repo_path)?;
        }
        Commands::Fsck {
            dangling,
            unreachable,
            connectivity_only,
            strict,
            lost_found,
            json,
        } => {
            let repo_path = find_repo_path()?;
            let options = fsck::FsckOptions {
                dangling,
                unreachable,
                connectivity_only,
                strict,
                lost_found,
                json,
            };
            let report = fsck::run_fsck(&repo_path, &options)?;
            fsck::print_fsck_report(&report, &options);
            if !report.is_clean {
                std::process::exit(1);
            }
        }
        Commands::Reset {
            target,
            move_ref,
            index,
            worktree,
            soft,
            mixed,
            hard,
            dry_run,
            json,
            yes,
            paths,
        } => {
            let (destinations, alias) =
                reset::resolve_destinations(move_ref, index, worktree, soft, mixed, hard)?;

            if let Some(alias) = alias {
                eprintln!(
                    "Note: {} is a compatibility alias for {}.",
                    alias.flag(),
                    alias.git_equivalent()
                );
            }

            let repo = state::Repository::discover()?;
            let request = reset::ResetRequest {
                target,
                destinations,
                paths,
                dry_run,
                json,
                yes,
            };

            reset::run_reset(&repo, &request)?;
        }
        Commands::Recover { command } => {
            let repo = state::Repository::discover()?;

            match command {
                cli::RecoverCommands::Operation => {
                    if let Some(outcome) = state::operation::recover_if_needed(&repo)? {
                        println!("Recovery: {outcome}.");
                    } else {
                        state::transaction::recover(&repo)?;
                    }
                }
                cli::RecoverCommands::Reset { dry_run, json, yes } => {
                    reset::recover::run_recover_reset(
                        &repo,
                        &reset::recover::RecoverOptions { dry_run, json, yes },
                    )?;
                }
            }
        }
        Commands::Graph { command } => {
            // The benchmark builds its own isolated fixture and must also work
            // outside a Rusty repository (including its hidden worker mode).
            if let cli::GraphCommands::Bench {
                json,
                repo,
                iterations,
                files,
                functions,
                warmup,
                chunk_size,
                baseline,
                save_baseline,
                max_regression_pct,
                waive,
                worker,
                worker_repo,
                worker_store,
                worker_base,
                worker_ours,
                worker_theirs,
                worker_target,
            } = command
            {
                codegraph::run_bench(codegraph::BenchOptions {
                    json,
                    repo,
                    iterations,
                    files,
                    functions,
                    warmup,
                    chunk_size,
                    baseline,
                    save_baseline,
                    max_regression_pct,
                    waive,
                    worker,
                    worker_repo,
                    worker_store,
                    worker_base,
                    worker_ours,
                    worker_theirs,
                    worker_target,
                    isolate_memory: true,
                })?;
                return Ok(());
            }

            let repo_path = find_repo_path()?;

            let _guard = match &command {
                cli::GraphCommands::Init
                | cli::GraphCommands::Backup
                | cli::GraphCommands::Recover
                | cli::GraphCommands::Rebuild
                | cli::GraphCommands::Index { .. }
                | cli::GraphCommands::Update { .. }
                | cli::GraphCommands::Remove { .. }
                | cli::GraphCommands::Hook { .. } => Some(state::lock::begin(
                    &repo_path,
                    state::lock::Mutation::Normal,
                )?),
                _ => None,
            };
            match command {
                cli::GraphCommands::Init => codegraph::run_graph_init(&repo_path)?,
                cli::GraphCommands::Verify
                | cli::GraphCommands::Backup
                | cli::GraphCommands::Recover
                | cli::GraphCommands::Rebuild => codegraph::maintenance(&repo_path, command)?,
                cli::GraphCommands::Status { stats, json } => {
                    codegraph::run_status(&repo_path, stats, json)?
                }
                cli::GraphCommands::Index { no_ignore } => {
                    codegraph::run_index(&repo_path, no_ignore)?
                }
                cli::GraphCommands::Update { force, files } => {
                    codegraph::run_update(&repo_path, &files, force)?
                }
                cli::GraphCommands::Remove { files } => codegraph::run_remove(&repo_path, &files)?,
                cli::GraphCommands::Hook {
                    commit,
                    files,
                    stdin,
                } => codegraph::run_hook(&repo_path, commit.as_deref(), &files, stdin)?,
                cli::GraphCommands::Query { command } => codegraph::run_query(&repo_path, command)?,
                cli::GraphCommands::Export {
                    format,
                    edges,
                    max_nodes,
                    max_edges,
                } => codegraph::run_export(&repo_path, format, &edges, max_nodes, max_edges)?,
                cli::GraphCommands::Mcp { max_nodes, format } => {
                    codegraph::run_mcp(&repo_path, max_nodes, format)?
                }
                cli::GraphCommands::Bench { .. } => unreachable!("handled above"),
            }
        }
        Commands::Blame {
            file,
            rev,
            lines,
            first_parent,
            short,
            show_message,
            working_tree,
            json,
        } => {
            let repo_path = find_repo_path()?;
            let options = blame::BlameOptions {
                file,
                rev,
                lines,
                first_parent,
                short,
                show_message,
                working_tree,
                json,
            };
            blame::run_blame(&repo_path, &options)?;
        }
        Commands::Stash { message, command } => {
            let repo_path = find_repo_path()?;
            stash::run_stash(&repo_path, message, command)?;
        }
        Commands::Rebase {
            upstream,
            onto,
            continue_rebase,
            skip,
            abort,
            dry_run,
            json,
        } => {
            let repo_path = find_repo_path()?;
            let options = rebase::RebaseOptions {
                upstream,
                onto,
                continue_rebase,
                skip,
                abort,
                dry_run,
                json,
            };
            rebase::run_rebase(&repo_path, &options)?;
        }
    }

    Ok(())
}
