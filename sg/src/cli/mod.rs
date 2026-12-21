//! The command-line layer: argument parsing, output, and the commands that
//! concern the executable or a terminal rather than a repository.
//!
//! A command-line tool for native copy-on-write Git worktrees. `simgit add`
//! creates real linked worktrees whose unchanged extents share an immutable
//! baseline via filesystem CoW (APFS `clonefile` / Linux reflink), falling
//! back to an ordinary `git checkout` when the filesystem can't clone.
//!
//! It has no daemon and no server: Git owns the refs, the filesystem owns the
//! data. Agents work in separate Git worktrees in parallel and integrate through
//! normal Git merges.
//!
//! The canonical binary is `simgit`; `sg` is installed as an alias and accepts
//! exactly the same arguments.
//!
//! ## Commands
//!
//! - `simgit doctor` — report identity, repository, filesystem, populate mode,
//!   default worktree root, Git worktree support, stale registrations, and the
//!   baseline cache (`--json` for machine-readable output). Outside a Git
//!   worktree it still succeeds, reporting the repository-dependent fields as
//!   null
//! - `simgit add [branch]` — create a CoW linked worktree. Omitting the branch
//!   generates a unique `agent/<uuid>` branch; `--attach` checks out an
//!   existing branch instead; `--detach` creates a detached
//!   worktree and no ref at all (`--ephemeral` marks it for automatic `gc`,
//!   `--json` reports `path`/`worktree`/`cleanup_token` and `branch`, which is
//!   null when detached)
//! - `simgit list` — list worktrees
//! - `simgit remove <branch|path>` — remove a worktree (optionally committing
//!   first); removing a target that is already gone succeeds
//! - `simgit run [branch] -- <command>` — create, reuse, or pick a workspace
//!   and launch any command inside it
//! - `simgit unlock [branch|path]` — clear simgit's own `run` or
//!   allocation lock left behind by a killed process, unless the process holding
//!   it is still alive; a lock set with `git worktree lock` is refused
//! - `simgit hook claude-code --requires X.Y.Z` — handle one Claude Code hook
//!   payload read from stdin, refusing to run on an older simgit
//! - `simgit gc` — reap idle/ephemeral worktrees and optionally branches
//! - `simgit repair` — remount interrupted Linux overlay worktrees
//! - `simgit prune` — prune stale worktree registrations and cached baselines
//!   unused for seven days or whose commit nothing reaches, never one an
//!   allocation is using
//!
//! `--json` is a global flag: it is accepted before or after the command name.
//! `run` and `hook` reject it. `docs/reference.md` has the full semantics.
//!
//! ## Example
//!
//! ```bash
//! # Create a linked worktree on a generated agent branch and cd into it
//! cd "$(simgit add --json --ephemeral | jq -r .path)"
//!
//! git add <files>
//! git commit -m "feature work"
//!
//! simgit remove --commit   # commit and remove
//! ```

mod args;
mod hook;
mod launch;
mod render;
pub mod update;

use crate::worktree::locks::unlock_reference;
use crate::worktree::remove::remove_reference;
use crate::worktree::{emit, LockHolder, Mode, Repo, Worktree};
use clap::{Parser, Subcommand};
use render::Wording;
use serde_json::json;

/// simgit — native copy-on-write Git worktrees.
#[derive(Parser)]
#[command(
    name = "simgit",
    version,
    about = "simgit — native copy-on-write Git worktrees"
)]
struct Cli {
    /// Output machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Diagnose repository, filesystem, and worktree-provider readiness.
    Doctor,
    /// Create a real Git linked worktree, using CoW clones when supported.
    Add(args::AddArgs),
    /// List linked worktrees using Git's native registry.
    List,
    /// Remove a linked worktree, by path or by branch name.
    Remove(args::RemoveArgs),
    /// Run any command in a workspace; omit the branch to choose interactively.
    Run(launch::WorktreeRun),
    /// Clear a stranded `run` or allocation lock, by path or by branch name.
    Unlock(args::UnlockArgs),
    /// Handle an agent harness's hook payload read from stdin.
    Hook(hook::WorktreeHook),
    /// Reap idle/ephemeral worktrees (e.g. abandoned agent sandboxes).
    Gc(args::GcArgs),
    /// Prune stale Git registrations and old or unreachable cached baselines.
    Prune(args::PruneArgs),
    /// Remount overlay-backed worktrees after a reboot or interrupted mount.
    Repair,
    /// Check for, or install, a newer simgit release.
    Update(update::Update),
}

/// Restore the default disposition for `SIGPIPE`.
///
/// Rust's runtime sets `SIGPIPE` to `SIG_IGN` before `main`, so writing to a
/// closed pipe returns `EPIPE` and the printing macros escalate that into a
/// panic and exit 101. `list` writes one line per worktree, so `simgit list |
/// head -1` would panic where every other line-oriented tool simply stops.
fn restore_default_sigpipe() {
    // SIGPIPE and SIG_DFL as libc defines them on the supported targets:
    // signal number 13, and the reserved null value of the pointer-sized
    // handler type.
    const SIGPIPE: std::ffi::c_int = 13;
    const SIG_DFL: usize = 0;
    // SAFETY: `SIG_DFL` is the reserved default-disposition value, not a
    // handler this process owns, so the call dereferences nothing. Resetting a
    // signal to its default is the documented way to undo the runtime's
    // `SIG_IGN`, and its previous-handler return value is of no use here.
    unsafe {
        crate::signal(SIGPIPE, SIG_DFL);
    }
}

/// Preserve error context while keeping machine-facing diagnostics on one line.
///
/// Only line breaks are replaced, each by one space, and blank lines dropped;
/// all other whitespace is kept, because it can be part of a path the
/// diagnostic names, and a path is only useful verbatim.
fn one_line(diagnostic: &str) -> String {
    diagnostic
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse this process's arguments, execute the requested command and return the
/// process exit code. Both the canonical `simgit` binary and its `sg` alias are
/// one-line wrappers around this, so the CLI is compiled and tested once.
///
/// Errors are printed here, in the format `main` returning `Err` would use,
/// because that path appends a backtrace whenever `RUST_BACKTRACE` or
/// `RUST_LIB_BACKTRACE` is set, which breaks the one-line machine contract.
pub fn run_cli() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(diagnostic) => {
            eprintln!("{diagnostic}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// `Error: <message>`, then the causes under `Caused by:`, as anyhow's debug
/// output lays them out, without the backtrace it would add. `links` is the
/// error's chain, worded by `render::links`.
fn format_error(links: &[String]) -> String {
    let mut text = format!("Error: {}", links[0]);
    let mut causes = links.iter().skip(1).enumerate().peekable();
    if causes.peek().is_some() {
        text.push_str("\n\nCaused by:");
        let numbered = links.len() > 2;
        for (index, cause) in causes {
            if numbered {
                text.push_str(&format!("\n{index:>5}: {cause}"));
            } else {
                text.push_str(&format!("\n    {cause}"));
            }
        }
    }
    text
}

/// `simgit add`: create the worktree and print it.
fn add(args: args::AddArgs, json: bool) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let repo = Repo::discover(&cwd)?;
    let added = repo.add(&args.options(&cwd))?;
    for warning in &added.warnings {
        eprintln!("{}", render::warning(warning));
    }
    if json {
        let path = added.path.display().to_string();
        emit(&json!({
            "worktree": path,
            "path": path,
            "cleanup_token": path,
            "branch": added.branch,
            "base": added.base,
            "mode": added.mode.label(),
            "ephemeral": added.ephemeral,
        }));
    } else {
        eprintln!("mode: {}", added.mode.label());
        println!("{}", added.path.display());
    }
    Ok(())
}

/// `simgit remove`: remove the worktree and print what went.
fn doctor(json: bool) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let report = crate::worktree::doctor(&cwd)?;
    let Some(repository) = &report.repository else {
        if json {
            emit(&json!({
                "product": "simgit",
                "version": report.version,
                "identity": "simgit",
                "repository": null,
                "repository_details": null,
                "filesystem": report.filesystem,
                "cow_supported": report.cow_supported,
                "populate_mode": null,
                "populate_error": null,
                "default_worktree_root": null,
                "default_worktree_root_inside_repository": null,
                "git_worktree_supported": null,
                "stale_worktree_registrations": [],
                "baseline_cache": null,
            }));
        } else {
            println!("simgit {}", report.version);
            println!(
                "repository: none ({} is not in a Git working tree)",
                cwd.display()
            );
            println!("filesystem: {}", report.filesystem);
            println!("CoW: {}", cow_status(report.cow_supported));
            println!(
                "worktree root, populate mode, Git worktree support and baseline cache: \
                 run simgit doctor inside a repository"
            );
        }
        return Ok(());
    };
    let top_level = repository.top_level.display().to_string();
    let populate_mode = repository.populate_mode.map(Mode::label);
    let cache = &repository.baseline_cache;
    if json {
        let stale: Vec<_> = repository
            .stale_registrations
            .iter()
            .map(|stale| json!({ "worktree": stale.path.display().to_string(), "reason": stale.reason }))
            .collect();
        emit(&json!({
            "product": "simgit",
            "version": report.version,
            "identity": "simgit",
            "repository": top_level,
            "repository_details": {
                "top_level": top_level,
                "common_git_dir": repository.common_git_dir.display().to_string(),
                "common_git_owner": repository.main_worktree.display().to_string(),
                "is_main_worktree": repository.is_main_worktree,
            },
            "filesystem": report.filesystem,
            "cow_supported": report.cow_supported,
            "populate_mode": populate_mode,
            "populate_error": repository.populate_error,
            "default_worktree_root": repository.default_worktree_root.display().to_string(),
            "default_worktree_root_inside_repository":
                repository.default_worktree_root_inside_repository,
            "git_worktree_supported": repository.git_worktree_supported,
            "stale_worktree_registrations": stale,
            "baseline_cache": {
                "root": cache.root.display().to_string(),
                "retained": cache.retained,
                "retained_count": cache.retained.len(),
                "retained_bytes": cache.retained_bytes,
            },
        }));
        return Ok(());
    }
    println!("simgit {}", report.version);
    println!("repository: {top_level}");
    println!("common git dir: {}", repository.common_git_dir.display());
    println!("filesystem: {}", report.filesystem);
    println!("CoW: {}", cow_status(report.cow_supported));
    match (populate_mode, &repository.populate_error) {
        (Some(mode), _) => println!("populate mode: {mode}"),
        (None, reason) => println!(
            "populate mode: unavailable ({})",
            reason.as_deref().unwrap_or("unknown")
        ),
    }
    println!(
        "worktree root: {} ({})",
        repository.default_worktree_root.display(),
        if repository.default_worktree_root_inside_repository {
            "unsafe: inside repository"
        } else {
            "safe"
        }
    );
    println!(
        "Git worktrees: {} ({} stale registration(s))",
        if repository.git_worktree_supported {
            "supported"
        } else {
            "unavailable"
        },
        repository.stale_registrations.len()
    );
    println!(
        "baseline cache: {} retained ({:.1} MiB)",
        cache.retained.len(),
        cache.retained_bytes as f64 / (1024.0 * 1024.0)
    );
    Ok(())
}

/// How `doctor` words a copy-on-write verdict. "Unavailable" is a measured
/// answer, so an unmeasurable one must not borrow it: reporting `filesystem:
/// apfs, CoW: unavailable` because a probe could not be written contradicts
/// itself.
fn cow_status(supported: Option<bool>) -> &'static str {
    match supported {
        Some(true) => "supported",
        Some(false) => "unavailable",
        None => "unknown (cannot write a probe here)",
    }
}

fn unlock(args: args::UnlockArgs, json: bool) -> anyhow::Result<()> {
    let repo = Repo::discover(&std::env::current_dir()?)?;
    let unlocked = unlock_reference(&repo, args.target.as_deref())?;
    // An absent target is said back as given.
    let label = match &unlocked.path {
        Some(path) => path.display().to_string(),
        None => args.target.unwrap_or_default(),
    };
    if json {
        emit(&json!({
            "unlocked": label,
            "was_locked": unlocked.was_locked,
            "owner_pid": unlocked.owner_pid,
        }));
    } else if unlocked.was_locked {
        println!("{label}");
    } else {
        println!("{label} (was not locked)");
    }
    Ok(())
}

fn list(json: bool) -> anyhow::Result<()> {
    let worktrees = Repo::discover(&std::env::current_dir()?)?.list()?;
    if !json {
        for worktree in &worktrees {
            println!("{}", describe(worktree));
        }
        return Ok(());
    }
    let entries: Vec<_> = worktrees.iter().map(listed).collect();
    println!("{}", serde_json::to_string_pretty(&entries)?);
    Ok(())
}

/// One `list` line, also the picker's: branch, path, persistence and lock,
/// mode. Mode is appended, not inserted: existing scripts read fields 1-3.
fn describe(worktree: &Worktree) -> String {
    let branch = worktree.branch.as_deref().unwrap_or("(detached)");
    let persistence = match worktree.ephemeral {
        true => "ephemeral",
        false => "persistent",
    };
    let locked = if worktree.lock.is_some() {
        " locked"
    } else {
        ""
    };
    let mode = worktree.mode.map_or("-", Mode::label);
    format!(
        "{branch}\t{}\t{persistence}{locked}\t{mode}",
        worktree.path.to_string_lossy().escape_debug()
    )
}

/// One `list --json` entry: Git's porcelain fields, then simgit's.
fn listed(worktree: &Worktree) -> serde_json::Value {
    let mut entry = serde_json::Map::new();
    let path = worktree.path.display().to_string();
    entry.insert("worktree".into(), json!(path));
    if let Some(head) = &worktree.head {
        entry.insert("HEAD".into(), json!(head));
    }
    match &worktree.branch {
        Some(branch) => entry.insert("branch".into(), json!(format!("refs/heads/{branch}"))),
        None if worktree.bare => entry.insert("bare".into(), json!(true)),
        None => entry.insert("detached".into(), json!(true)),
    };
    if let Some(lock) = &worktree.lock {
        // Git's words for a lock it reports, `true` when it gives none. A lock
        // Git does not see (the main checkout's, an unreadable one) is simgit's.
        let locked = match (&lock.reason, &lock.holder) {
            (Some(reason), _) => json!(reason),
            (None, Some(LockHolder::Git { .. })) => json!(true),
            (None, _) => json!("simgit: workspace in use"),
        };
        entry.insert("locked".into(), locked);
    }
    if let Some(reason) = &worktree.prunable {
        let prunable = match reason.is_empty() {
            true => json!(true),
            false => json!(reason),
        };
        entry.insert("prunable".into(), prunable);
    }
    entry.insert("ephemeral".into(), json!(worktree.ephemeral));
    entry.insert("mode".into(), json!(worktree.mode.map(Mode::label)));
    serde_json::Value::Object(entry)
}

fn remove(args: args::RemoveArgs, json: bool) -> anyhow::Result<()> {
    let options = args.options()?;
    let repo = Repo::discover(&std::env::current_dir()?)?;
    let reference = args.target.as_deref();
    let removed = remove_reference(&repo, reference, &options)?;
    if removed.nothing_to_commit && !json {
        eprintln!("no changes to commit");
    }
    // Nothing resolved: the reference is said back as given.
    let removed_text = match &removed.path {
        Some(path) => path.display().to_string(),
        None => reference.unwrap_or_default().to_owned(),
    };
    if json {
        emit(&json!({
            "removed": removed_text,
            "already_absent": removed.already_absent,
            "committed": removed.commit.is_some(),
            "commit": removed.commit,
            "branch_deleted": removed.branch_deleted,
        }));
    } else if removed.already_absent {
        println!("{removed_text} (already absent)");
    } else {
        println!("{removed_text}");
    }
    Ok(())
}

/// Runs the command; a failure comes back as the diagnostic to print.
fn run() -> std::result::Result<(), String> {
    restore_default_sigpipe();
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    hook::check_requires_before_parsing(&arguments)
        .map_err(|error| format_error(&render::links(&error, Wording::Cli)))?;
    let cli = Cli::try_parse().unwrap_or_else(|error| {
        // Clap prints usage and hints on several lines. In JSON mode, and for
        // a hook, which the harness shows the person, a failed invocation has
        // no stdout and exactly one stderr diagnostic instead.
        let json = arguments
            .iter()
            .take_while(|argument| *argument != "--")
            .any(|argument| argument == "--json");
        let one_line_usage = json || hook::hook_arguments(&arguments).is_some();
        if one_line_usage && error.use_stderr() {
            let diagnostic = error.to_string();
            let primary = diagnostic.split("\n\n").next().unwrap_or(&diagnostic);
            eprintln!("{}", one_line(primary));
            std::process::exit(error.exit_code());
        }
        error.exit()
    });
    let json = cli.json;
    // The harness shows a failed hook's stderr to the person: one line, too.
    let is_hook = matches!(cli.command, Commands::Hook(_));
    let one_line_errors = json || is_hook;
    // A program reads what `run` and `hook` print, and `update` reports itself.
    let quiet = matches!(
        cli.command,
        Commands::Run(_) | Commands::Hook(_) | Commands::Update(_)
    );
    let result = match cli.command {
        Commands::Doctor => doctor(json),
        Commands::Add(args) => add(args, json),
        Commands::List => list(json),
        Commands::Remove(args) => remove(args, json),
        Commands::Run(args) => launch::run_in_worktree(args, json),
        Commands::Unlock(args) => unlock(args, json),
        Commands::Hook(args) => hook::hook(args, json),
        Commands::Gc(args) => crate::worktree::gc(args.into(), json),
        Commands::Prune(args) => crate::worktree::prune(args.into(), json),
        Commands::Repair => crate::worktree::repair(json),
        Commands::Update(args) => update::update(args, json),
    };
    if result.is_ok() {
        update::notice::after_command(json, quiet);
    }
    let wording = match is_hook {
        true => Wording::Hook,
        false => Wording::Cli,
    };
    result.map_err(|error| {
        let links = render::links(&error, wording);
        match one_line_errors {
            true => one_line(&links.join(": ")),
            false => format_error(&links),
        }
    })
}
