//! `room hook <provider>`: adapt an agent harness's hook payload to room.

use crate::worktree::add::release_allocation_lock;
use crate::worktree::error::{Refusal, Refused};
use crate::worktree::fetch::fetch_change;
use crate::worktree::locks::{ensure_unlocked, refuse_unfinished, BranchClaim};
use crate::worktree::maintenance::drop_branch_if_reached;
use crate::worktree::registry::{list_worktrees, registration_gone, WorktreeEntry};
use crate::worktree::remove::{drop_deleted_registration, teardown_worktree};
use crate::worktree::repo::{
    canonical_path, check_format, default_worktree_path, discover_repo, git_failure,
    git_output_common, legacy_worktree_path, safe_path_component, setting,
};
use crate::worktree::reuse::{resolve_registered, Resolved};
use crate::worktree::{BranchOrigin, Kept, Outcome, Repo, RepoContext, ReuseOptions, Step};
use anyhow::{anyhow, bail, Context, Result};
use clap::{Args, ValueEnum};
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Args)]
pub struct WorktreeHook {
    /// Harness whose hook payload arrives on stdin.
    provider: HookProvider,

    /// Refuse to run on a room older than this X.Y.Z version.
    #[arg(long)]
    requires: String,

    /// Permit removing a worktree with uncommitted changes.
    #[arg(long)]
    discard_dirty: bool,
}

#[derive(ValueEnum, Clone)]
enum HookProvider {
    ClaudeCode,
}

pub fn hook(args: WorktreeHook, json: bool) -> Result<()> {
    if json {
        bail!("--json is not supported with `hook` because the harness defines its output");
    }
    require_version(&args.requires)?;
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("read hook payload from stdin")?;
    let payload: serde_json::Value =
        // Folded into one line: the harness shows stderr to the user.
        serde_json::from_str(&input).map_err(|error| anyhow!("hook payload is not valid JSON: {error}"))?;
    let HookProvider::ClaudeCode = args.provider;
    match payload["hook_event_name"].as_str() {
        Some("SessionStart") => {
            if let Some(message) = crate::cli::update::notice::session_start_message() {
                println!("{}", serde_json::json!({ "systemMessage": message }));
            }
            Ok(())
        }
        Some("WorktreeCreate") => on_worktree_create(&payload),
        Some("WorktreeRemove") => on_worktree_remove(&payload, args.discard_dirty),
        Some("SubagentStop") => on_subagent_stop(&payload),
        _ => Ok(()),
    }
}

/// Refuse to run when this room is older than `required`.
fn require_version(required: &str) -> Result<()> {
    let running = env!("CARGO_PKG_VERSION");
    if !version_at_least(running, required)? {
        bail!("room hook requires room >= {required}, found {running}");
    }
    Ok(())
}

/// The arguments after `hook`, when the raw arguments are a `hook` invocation:
/// the first argument that is not a flag (`--json` is the only global one)
/// names the command.
pub fn hook_arguments(
    arguments: &[std::ffi::OsString],
) -> Option<impl Iterator<Item = &std::ffi::OsString>> {
    let mut arguments = arguments
        .iter()
        .take_while(|argument| *argument != "--")
        .skip_while(|argument| argument.to_str().is_some_and(|text| text.starts_with('-')));
    arguments
        .next()
        .is_some_and(|command| command == "hook")
        .then_some(arguments)
}

/// Check `hook ... --requires X.Y.Z` in raw arguments, before clap parses
/// them: a newer plugin's flags are unknown here, and the person should be
/// told to upgrade rather than shown a usage error. Arguments that are not a
/// `hook` invocation, or name no `--requires` value, are left to clap.
pub fn check_requires_before_parsing(arguments: &[std::ffi::OsString]) -> Result<()> {
    let Some(mut arguments) = hook_arguments(arguments) else {
        return Ok(());
    };
    while let Some(argument) = arguments.next() {
        let Some(argument) = argument.to_str() else {
            continue;
        };
        let required = match argument.strip_prefix("--requires=") {
            Some(value) => value,
            None if argument == "--requires" => match arguments.next().and_then(|v| v.to_str()) {
                Some(value) => value,
                None => return Ok(()),
            },
            None => continue,
        };
        return require_version(required);
    }
    Ok(())
}

/// Compare numeric `X.Y.Z` versions; a malformed `required` is an error.
fn version_at_least(running: &str, required: &str) -> Result<bool> {
    fn parse(version: &str) -> Option<[u64; 3]> {
        let mut parts = version.split('.');
        let parsed = [
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        ];
        parts.next().is_none().then_some(parsed)
    }
    let required = parse(required)
        .with_context(|| format!("--requires must be a version like 1.2.3, got `{required}`"))?;
    let running = parse(running).with_context(|| format!("unparsable room version `{running}`"))?;
    Ok(running >= required)
}

/// The project directory: `$CLAUDE_PROJECT_DIR`, else the payload's `cwd`.
fn project_dir(payload: &serde_json::Value) -> Result<PathBuf> {
    match std::env::var_os("CLAUDE_PROJECT_DIR") {
        Some(dir) if !dir.is_empty() => Ok(dir.into()),
        _ => payload["cwd"]
            .as_str()
            .map(|cwd| Path::new(cwd).to_path_buf())
            .context("hook payload has no cwd and CLAUDE_PROJECT_DIR is unset"),
    }
}

/// The project repository, found from `project_dir`.
fn project_repo(payload: &serde_json::Value) -> Result<RepoContext> {
    discover_repo(&project_dir(payload)?)
}

/// The hook's branches: `room-agent/<name>`, and `simgit/<name>` for those
/// simgit made before the rename, which the hook still owns.
const BRANCH_PREFIX: &str = "room-agent/";
const LEGACY_BRANCH_PREFIX: &str = "simgit/";

/// The branch the hook keeps for a Claude Code worktree name:
/// `simgit/<name>` when simgit made that one before the rename, else
/// `room-agent/<name>`.
fn branch_for_name(repo: &RepoContext, name: &str) -> Result<String> {
    let branch = format!("{BRANCH_PREFIX}{name}");
    let output = git_output_common(repo, ["check-ref-format", "--branch", &branch])?;
    if !output.status.success() {
        bail!("`{name}` is not a valid worktree name: {branch} is not a valid branch name");
    }
    let legacy = format!("{LEGACY_BRANCH_PREFIX}{name}");
    let reference = format!("refs/heads/{legacy}");
    let exists = git_output_common(repo, ["show-ref", "--verify", "--quiet", &reference])?;
    match exists.status.code() {
        Some(0) => Ok(legacy),
        Some(1) => Ok(branch),
        _ => Err(git_failure("look up branch", &exists)),
    }
}

/// Where new worktrees start: the remote's default branch, else `HEAD`.
fn default_base(repo: &RepoContext) -> Result<String> {
    let remote = "refs/remotes/origin/HEAD";
    let output = git_output_common(repo, ["rev-parse", "--verify", "--quiet", remote])?;
    Ok(if output.status.success() {
        remote
    } else {
        "HEAD"
    }
    .to_owned())
}

/// The change number in a `pr-<n>` name: `pr-` plus ASCII digits only, kept as
/// text so it reaches the refspec verbatim whatever its size.
fn change_number(name: &str) -> Option<&str> {
    let digits = name.strip_prefix("pr-")?;
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())).then_some(digits)
}

/// Create or reuse the worktree for the payload's `name` and print its path,
/// which the harness reads from stdout, so nothing else may go there.
fn on_worktree_create(payload: &serde_json::Value) -> Result<()> {
    let name = payload["name"]
        .as_str()
        .context("WorktreeCreate payload has no name")?;
    let repo = project_repo(payload)?;
    check_format(&repo)?;
    let branch = branch_for_name(&repo, name)?;
    let claim = BranchClaim::acquire_blocking(&repo, &branch)?;
    let main = repo.main_worktree.clone();
    // The worktree at the allocation path is this name's whatever branch it
    // is on now, so a `git switch` inside it never leads to a second one.
    let homes = allocation_paths(&repo, &branch)?;
    let reference = format!("refs/heads/{branch}");
    let mut entries = list_worktrees(&repo)?;
    let registered = entries
        .iter()
        .position(|entry| !entry.is_main && homes.contains(&canonical_path(&entry.path)))
        .or_else(|| {
            entries
                .iter()
                .position(|entry| entry.branch.as_deref() == Some(reference.as_str()))
        })
        .map(|index| entries.swap_remove(index));
    // The base applies only to a new branch; reuse and attach reject it.
    let base = match registered {
        Some(_) => None,
        None => {
            let exists = git_output_common(&repo, ["show-ref", "--verify", "--quiet", &reference])?;
            match exists.status.code() {
                Some(0) => None,
                Some(1) => Some(match change_number(name) {
                    Some(number) => fetch_change(&repo, number)?,
                    None => default_base(&repo)?,
                }),
                _ => return Err(git_failure("look up branch", &exists)),
            }
        }
    };
    let options = ReuseOptions {
        // Only for a new worktree, which the library would place from the
        // process's directory; a registered one stays where it is.
        path: registered.is_none().then(|| homes[0].clone()),
        base,
        ..ReuseOptions::default()
    };
    // One deleted by hand is created again at its path, as `run` does.
    let path = match resolve_registered(&repo, &branch, &options, claim, registered)? {
        Resolved::Existing(path) => {
            // An overlay whose mount is gone is not reattached: `room repair`
            // remounts it.
            let resolved = path
                .canonicalize()
                .with_context(|| format!("{} is registered but missing", path.display()))?;
            if resolved == main.canonicalize()? {
                bail!("{} is the main checkout, not a worktree", path.display());
            }
            let lock = ensure_unlocked(&repo, &path)?;
            refuse_unfinished(&repo, &lock, &path)?;
            path
        }
        Resolved::Created(created) => {
            release_allocation_lock(&repo, &created.target)?;
            for warning in &created.warnings {
                eprintln!("{}", super::render::warning(warning));
            }
            eprintln!("mode: {}", created.mode.label());
            created.target
        }
    };
    println!("{}", path.display());
    Ok(())
}

/// The worktree registered at `path`, compared in canonical form so a path
/// that no longer exists still matches.
fn registered_at(repo: &RepoContext, path: &Path) -> Result<Option<WorktreeEntry>> {
    Ok(list_worktrees(repo)?
        .into_iter()
        .find(|entry| canonical_path(&entry.path) == path))
}

/// Where `WorktreeCreate` allocates `branch`: `create_worktree`'s default path,
/// except that a relative `ROOM_WORKTREE_ROOT` names a directory from the
/// main checkout, not from wherever Claude Code started the hook.
fn allocation_path(repo: &RepoContext, branch: &str) -> Result<PathBuf> {
    path_from_main(repo, branch, default_worktree_path)
}

/// `allocation_path`, then where simgit allocated `branch` before the rename.
fn allocation_paths(repo: &RepoContext, branch: &str) -> Result<[PathBuf; 2]> {
    Ok([
        allocation_path(repo, branch)?,
        path_from_main(repo, branch, legacy_worktree_path)?,
    ])
}

/// `default`'s path for `branch`, or under a relative root read from the main
/// checkout.
fn path_from_main(
    repo: &RepoContext,
    branch: &str,
    default: fn(&RepoContext, &str) -> Result<PathBuf>,
) -> Result<PathBuf> {
    let path = match setting("WORKTREE_ROOT") {
        Some((_, root)) if !root.is_empty() && Path::new(&root).is_relative() => repo
            .main_worktree
            .join(root)
            .join(safe_path_component(branch)),
        _ => default(repo, branch)?,
    };
    Ok(canonical_path(&path))
}

/// The `room-agent/<name>` or `simgit/<name>` branch whose allocation path is
/// `path`, whatever branch the worktree there is on now. The directory name
/// spells `<name>` unless it held a character such as `/`; then the hook's
/// branches are searched.
fn allocated_for(repo: &RepoContext, path: &Path) -> Result<Option<String>> {
    let Some(file_name) = path.file_name() else {
        return Ok(None);
    };
    // `safe_path_component` names each one `room-agent-<name>-<digest>`, or
    // `simgit-<name>-<digest>` before the rename.
    let Some(spelled) = file_name.to_str().and_then(|file_name| {
        [BRANCH_PREFIX, LEGACY_BRANCH_PREFIX]
            .into_iter()
            .find_map(|prefix| {
                let rest = file_name.strip_prefix(&prefix.replace('/', "-"))?;
                let (name, _) = rest.rsplit_once('-')?;
                Some(format!("{prefix}{name}"))
            })
    }) else {
        return Ok(None);
    };
    let homes = allocation_paths(repo, &spelled)?;
    if homes.iter().any(|home| home == path) {
        return Ok(Some(spelled));
    }
    if !homes.iter().any(|home| home.parent() == path.parent()) {
        return Ok(None);
    }
    let output = git_output_common(
        repo,
        [
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads/room-agent/",
            "refs/heads/simgit/",
        ],
    )?;
    if !output.status.success() {
        return Err(git_failure("list the hook's branches", &output));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|reference| reference.strip_prefix("refs/heads/"))
        .find(|branch| safe_path_component(branch) == file_name.to_string_lossy())
        .map(str::to_owned))
}

/// Remove the payload's `worktree_path` if it is the hook's: on a
/// `room-agent/*` or `simgit/*` branch, or at the allocation path of one
/// whatever branch it is on now. Then drop that branch unless it holds
/// unreached commits; no
/// other branch is ever dropped. A path that no longer exists is already
/// removed; a registration it left is dropped only when that loses nothing.
fn on_worktree_remove(payload: &serde_json::Value, discard_dirty: bool) -> Result<()> {
    let given = Path::new(
        payload["worktree_path"]
            .as_str()
            .context("WorktreeRemove payload has no worktree_path")?,
    );
    let resolved = canonical_path(given);
    let repo = match discover_repo(&resolved) {
        Ok(repo) => repo,
        // Already gone, perhaps deleted by hand: look for what it left in the
        // project. Without a project there is nothing left to tidy.
        Err(_) if !given.exists() => match project_repo(payload) {
            Ok(repo) => repo,
            Err(_) => return Ok(()),
        },
        Err(error) => return Err(error),
    };
    check_format(&repo)?;
    let Some(entry) = registered_at(&repo, &resolved)? else {
        if given.exists() {
            bail!("{} is not a registered worktree", given.display());
        }
        return Ok(());
    };
    if entry.is_main {
        bail!("{} is the main checkout, not a worktree", given.display());
    }
    let branch_ref = entry.branch.clone();
    let current = branch_ref
        .as_deref()
        .and_then(|branch| branch.strip_prefix("refs/heads/"))
        .filter(|branch| {
            branch.starts_with(BRANCH_PREFIX) || branch.starts_with(LEGACY_BRANCH_PREFIX)
        })
        .map(str::to_owned);
    let branch = match current {
        Some(branch) => Some(branch),
        None => allocated_for(&repo, &resolved)?,
    };
    let Some(branch) = branch else {
        if !entry.path.exists() {
            return Ok(());
        }
        bail!(
            "{} is not on a room-agent/ or simgit/ branch or at a hook allocation path; room leaves it alone",
            given.display()
        );
    };
    // A parallel duplicate of this hook, or a create of the same name, takes
    // the same claim; a duplicate finds the work done once it has it.
    let _claim = BranchClaim::acquire_blocking(&repo, &branch)?;
    let Some(entry) = registered_at(&repo, &resolved)?.filter(|entry| entry.branch == branch_ref)
    else {
        return Ok(());
    };
    // Deleted by hand: the drop `run` uses, which never discards what the
    // registration holds, whatever `--discard-dirty` says.
    if registration_gone(&repo, &entry.path) {
        // There is no `run` to repeat here: name the removal that works by hand.
        drop_deleted_registration(&repo, &entry, Step::Remove)?;
    } else {
        teardown_worktree(&repo, &entry.path, discard_dirty)?;
    }
    drop_branch_if_reached(&repo, &branch)?;
    Ok(())
}

/// Mirror Claude Code's own cleanup for a finished subagent: remove its
/// `room-agent/agent-<agent_id>` (or `simgit/`) worktree and branch when it is clean, unlocked and
/// holds no unreached commit; keep everything otherwise, never discarding.
/// Exit 2 would stop the subagent from finishing, so every problem is one
/// stderr line and the result is always `Ok`.
fn on_subagent_stop(payload: &serde_json::Value) -> Result<()> {
    if let Err(error) = remove_finished_subagent(payload) {
        eprintln!("{}", subagent_stop_note(&error));
    }
    Ok(())
}

fn subagent_stop_note(error: &anyhow::Error) -> String {
    format!(
        "room: SubagentStop: {}",
        super::one_line(&super::render::links(error, super::render::Wording::Hook).join(": "))
    )
}

fn remove_finished_subagent(payload: &serde_json::Value) -> Result<()> {
    // Every subagent stop runs this: one without an id, or outside any
    // repository, names no room worktree, so it has nothing to report. A
    // `.git` Git refuses is a repository, and its refusal is worth the line.
    let Some(id) = payload["agent_id"].as_str() else {
        return Ok(());
    };
    let Ok(dir) = project_dir(payload) else {
        return Ok(());
    };
    if !dir
        .ancestors()
        .any(|dir| std::fs::symlink_metadata(dir.join(".git")).is_ok())
    {
        return Ok(());
    }
    let repo = Repo::discover(&dir)?;
    let context = repo.context()?;
    let branch = branch_for_name(context, &format!("agent-{id}"))?;
    let reference = format!("refs/heads/{branch}");
    // A plain subagent has no branch: leave without listing or claiming, so
    // its stop writes nothing to the repository.
    let exists = git_output_common(context, ["show-ref", "--verify", "--quiet", &reference])?;
    match exists.status.code() {
        Some(0) => {}
        Some(1) => return Ok(()),
        _ => return Err(git_failure("look up branch", &exists)),
    }
    // No worktree on the branch (switched away, or already removed): leave all.
    let Some(worktree) = repo
        .list()?
        .into_iter()
        .find(|worktree| !worktree.main && worktree.branch.as_deref() == Some(branch.as_str()))
    else {
        return Ok(());
    };
    match repo.remove_if_unchanged(&worktree.path, BranchOrigin::Created(branch))? {
        Outcome::Kept(Kept::Uncommitted) => {
            bail!(
                "{} has uncommitted changes; keeping it",
                worktree.path.display()
            )
        }
        Outcome::Kept(Kept::UnreachedCommits { branch }) => {
            bail!("{branch} holds unpushed commits; keeping it")
        }
        Outcome::Kept(Kept::Unmounted) => {
            bail!(
                "{} is an overlay whose mount is gone; keeping it. Run `simgit repair` \
                 to mount it again",
                worktree.path.display()
            )
        }
        Outcome::Kept(Kept::Locked { holder, unfinished }) => {
            let path = worktree.path;
            let refusal = Refusal::Locked {
                path,
                holder,
                unfinished,
            };
            Err(Refused::new(context, refusal).into())
        }
        // Removed, or nothing of this subagent's is left to clean up.
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::maintenance::holds_unreached_commits;
    use std::process::Command;

    // Git's own messages can span lines (on Linux, "Stopping at filesystem
    // boundary ..." follows some); the stop note must still be one stderr line.
    #[test]
    fn subagent_stop_note_is_one_line_for_a_multi_line_git_error() {
        let error = anyhow!("fatal: not a git repository\nStopping at filesystem boundary.")
            .context("not in a Git working tree");
        let note = subagent_stop_note(&error);
        assert_eq!(note.lines().count(), 1, "{note}");
        assert!(note.contains("Stopping at filesystem boundary."), "{note}");
    }

    fn git(dir: &Path, args: &[&str]) {
        crate::worktree::test_support::isolate_git_config();
        let status = Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn version_at_least_accepts_equal_and_newer_and_refuses_older() {
        let at_least = |running, required| version_at_least(running, required).expect("parse");
        assert!(at_least("1.2.3", "1.2.3"));
        for newer in ["1.2.4", "1.3.0", "2.0.0"] {
            assert!(at_least(newer, "1.2.3"), "{newer}");
        }
        for older in ["1.2.2", "1.1.9", "0.9.9"] {
            assert!(!at_least(older, "1.2.3"), "{older}");
        }
        // Numeric, not lexical.
        assert!(at_least("0.10.0", "0.9.0"));
        assert!(!at_least("0.9.0", "0.10.0"));
        for malformed in ["", "1.2", "1.2.3.4", "v1.2.3", "1.x.3", "1.2.-3"] {
            assert!(version_at_least("1.2.3", malformed).is_err(), "{malformed}");
        }
    }

    #[test]
    fn unreached_check_counts_the_branch_while_it_is_checked_out() {
        let root = std::env::temp_dir().join(format!("room-hook-unit-{}", uuid::Uuid::new_v4()));
        let main = root.join("main");
        let linked = root.join("linked");
        std::fs::create_dir_all(&main).expect("mkdir");
        git(&main, &["init", "-q"]);
        git(&main, &["config", "user.email", "t@example.com"]);
        git(&main, &["config", "user.name", "T"]);
        git(&main, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let linked_arg = linked.to_str().expect("utf8");
        git(
            &main,
            &["worktree", "add", "-q", "-b", "simgit/u", linked_arg],
        );
        let repo = discover_repo(&main).expect("repo");
        assert!(!holds_unreached_commits(&repo, "simgit/u").expect("check"));
        git(&linked, &["commit", "-q", "--allow-empty", "-m", "work"]);
        assert!(holds_unreached_commits(&repo, "simgit/u").expect("check"));
        // A symbolic ref to the branch, or to such a ref, is the branch again:
        // it reaches nothing the branch does not.
        git(
            &main,
            &["symbolic-ref", "refs/heads/alias", "refs/heads/simgit/u"],
        );
        git(
            &main,
            &["symbolic-ref", "refs/heads/alias2", "refs/heads/alias"],
        );
        assert!(holds_unreached_commits(&repo, "simgit/u").expect("check"));
        git(&main, &["branch", "copy", "simgit/u"]);
        assert!(!holds_unreached_commits(&repo, "simgit/u").expect("check"));
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    /// A worktree at the path simgit gave a `simgit/<name>` branch before the
    /// rename is still the hook's after its agent switched branches.
    #[test]
    fn simgit_s_old_allocation_path_stays_the_hooks() {
        let root = std::env::temp_dir().join(format!("room-hook-unit-{}", uuid::Uuid::new_v4()));
        let main = root.join("main");
        std::fs::create_dir_all(&main).expect("mkdir");
        git(&main, &["init", "-q"]);
        git(&main, &["config", "user.email", "t@example.com"]);
        git(&main, &["config", "user.name", "T"]);
        git(&main, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let repo = discover_repo(&main).expect("repo");
        let old = legacy_worktree_path(&repo, "simgit/u2").expect("old path");
        assert!(
            old.starts_with(canonical_path(&root).join(".simgit")),
            "{}",
            old.display()
        );
        let old_arg = old.to_str().expect("utf8");
        git(&main, &["worktree", "add", "-q", "-b", "switched", old_arg]);
        assert_eq!(
            allocated_for(&repo, &canonical_path(&old)).expect("lookup"),
            Some("simgit/u2".to_owned())
        );
        let new = allocation_path(&repo, "room-agent/u3").expect("new path");
        assert!(
            new.starts_with(canonical_path(&root).join(".room")),
            "{}",
            new.display()
        );
        std::fs::remove_dir_all(&root).expect("cleanup");
    }
}
