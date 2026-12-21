//! # simgit — native copy-on-write Git worktrees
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

#[cfg(feature = "cli")]
pub mod cli;
mod worktree;

pub use worktree::{
    AddOptions, Added, BranchDeletion, BranchOrigin, Checkout, Claim, Error, Kept, LockHolder,
    Mode, NewBranch, Outcome, Refusal, RemoveOptions, Removed, Repo, Result, Target, Warning,
};

#[cfg(feature = "cli")]
pub use cli::run_cli;

// The libc signal and session calls used across the crate, declared once. A
// handler is passed as its address, so `SIG_DFL` and `SIG_IGN` fit the same
// parameter.
extern "C" {
    pub(crate) fn signal(signum: std::ffi::c_int, handler: usize) -> usize;
    pub(crate) fn kill(pid: i32, signal: std::ffi::c_int) -> std::ffi::c_int;
    pub(crate) fn setsid() -> i32;
}
