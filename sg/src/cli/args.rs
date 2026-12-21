//! The arguments of the commands whose work is in the library, and their
//! conversion into its options.

use crate::worktree::{AddOptions, BranchDeletion, Checkout, GcOptions, NewBranch, RemoveOptions};
use anyhow::{bail, Context};
use clap::Args;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Args)]
pub struct AddArgs {
    /// Branch name to create (for example, feat/my-feature). When omitted,
    /// creates a unique `agent/<uuid>` branch unless --detach is used. With
    /// --attach, an existing branch to check out instead.
    pub branch: Option<String>,

    /// Create a detached worktree without creating or deleting a branch.
    #[arg(long, conflicts_with = "branch")]
    pub detach: bool,

    /// Check out an existing branch at its current commit instead of creating
    /// one. Refused when the branch is missing or already checked out.
    #[arg(long, requires = "branch", conflicts_with = "base")]
    pub attach: bool,

    /// Worktree path. Defaults to a slug of the branch under
    /// `../.simgit/<repo>/`.
    #[arg(long, value_name = "PATH")]
    pub path: Option<PathBuf>,

    /// Check out only these directories (Git cone-mode sparse checkout).
    /// Repeatable. Cuts the worktree's metadata cost proportionally.
    #[arg(long = "sparse", value_name = "DIR")]
    pub sparse: Vec<String>,

    /// Commit-ish to start from. Defaults to HEAD.
    #[arg(long)]
    pub base: Option<String>,

    /// Fail instead of using a normal Git checkout when CoW is unavailable.
    #[arg(long)]
    pub require_cow: bool,

    /// Mark the worktree as ephemeral so `gc` can reap it automatically.
    #[arg(long)]
    pub ephemeral: bool,
}

impl AddArgs {
    /// The options these arguments ask for, a relative `--path` resolved
    /// against `cwd`. Clap has already refused `--attach` without a branch and
    /// `--detach` with one.
    pub(super) fn options(self, cwd: &Path) -> AddOptions {
        let checkout = match (self.detach, self.attach, self.branch) {
            (true, _, _) => Checkout::Detached,
            (false, true, Some(branch)) => Checkout::Attach(branch),
            (false, _, Some(branch)) => Checkout::New(NewBranch::Named(branch)),
            (false, _, None) => Checkout::New(NewBranch::Generated),
        };
        AddOptions {
            checkout,
            path: self.path.map(|path| cwd.join(path)),
            base: self.base,
            sparse: self.sparse,
            require_cow: self.require_cow,
            ephemeral: self.ephemeral,
        }
    }
}

#[derive(Args)]
pub struct RemoveArgs {
    /// Worktree path or branch name. Defaults to the worktree containing the
    /// current directory.
    pub target: Option<String>,

    /// Commit all changes before removing the worktree.
    #[arg(long)]
    pub commit: bool,

    /// Commit message for --commit.
    #[arg(short, long, default_value = "simgit remove")]
    pub message: String,

    /// Discard uncommitted changes. Without this flag, removal refuses a dirty
    /// worktree.
    #[arg(long, conflicts_with = "commit")]
    pub discard_dirty: bool,

    /// Delete the worktree branch too.
    #[arg(long)]
    pub delete_branch: bool,

    /// Permit deleting a branch that is not merged. Requires --delete-branch.
    #[arg(long)]
    pub delete_unmerged: bool,
}

impl RemoveArgs {
    /// The options these flags ask for.
    pub(super) fn options(&self) -> anyhow::Result<RemoveOptions> {
        let delete_branch = match (self.delete_branch, self.delete_unmerged) {
            (false, false) => None,
            (true, false) => Some(BranchDeletion::Merged),
            (true, true) => Some(BranchDeletion::Unmerged),
            // Refused before touching the repository: on its own it silently
            // promises something it cannot do.
            (false, true) => anyhow::bail!(
                "--delete-unmerged only relaxes branch deletion; pass --delete-branch too"
            ),
        };
        Ok(RemoveOptions {
            commit: self.commit.then(|| self.message.clone()),
            discard_dirty: self.discard_dirty,
            delete_branch,
        })
    }
}

#[derive(Args)]
pub struct UnlockArgs {
    /// Worktree path or branch name. Defaults to the worktree containing the
    /// current directory.
    pub target: Option<String>,
}

#[derive(Args)]
pub struct PruneArgs {
    /// Also delete every cached baseline, including recently used and
    /// still-reachable entries. Fails, to be retried, while an allocation is
    /// using the cache.
    #[arg(long)]
    pub all: bool,
}

#[derive(Args)]
pub struct GcArgs {
    /// Also allow GC to remove persistent worktrees. Without it, only
    /// ephemeral worktrees are reaped.
    #[arg(long)]
    pub include_persistent: bool,

    /// Only reap worktrees whose branch starts with this prefix.
    #[arg(long)]
    pub prefix: Option<String>,

    /// Reap worktrees idle at least this long (e.g. 90s, 30m, 24h, 7d).
    #[arg(long, default_value = "24h")]
    pub older_than: String,

    /// Reap worktrees with uncommitted changes, discarding those changes.
    #[arg(long)]
    pub discard_dirty: bool,

    /// Delete each reaped worktree's branch.
    #[arg(long)]
    pub delete_branches: bool,

    /// Permit deleting branches that are not merged. Requires
    /// --delete-branches.
    #[arg(long)]
    pub delete_unmerged: bool,

    /// Report what would be reaped without removing anything.
    #[arg(long)]
    pub dry_run: bool,
}

impl GcArgs {
    /// The options these flags ask for.
    pub(super) fn options(&self) -> anyhow::Result<GcOptions> {
        let delete_branches = match (self.delete_branches, self.delete_unmerged) {
            (false, false) => None,
            (true, false) => Some(BranchDeletion::Merged),
            (true, true) => Some(BranchDeletion::Unmerged),
            // Refused before reaping anything: on its own it relaxes a
            // deletion that is never attempted.
            (false, true) => {
                bail!("--delete-unmerged only relaxes branch deletion; pass --delete-branches too")
            }
        };
        Ok(GcOptions {
            include_persistent: self.include_persistent,
            prefix: self.prefix.clone(),
            discard_dirty: self.discard_dirty,
            delete_branches,
            dry_run: self.dry_run,
            ..GcOptions::new(parse_duration(&self.older_than)?)
        })
    }
}

/// `--older-than`: a count of seconds, minutes, hours or days (`90s`, `30m`,
/// `24h`, `7d`); a bare count is seconds.
fn parse_duration(text: &str) -> anyhow::Result<Duration> {
    let text = text.trim();
    let split = text
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(text.len());
    let (value, unit) = text.split_at(split);
    let count: u64 = value
        .parse()
        .with_context(|| format!("invalid duration '{text}'"))?;
    let multiplier = match unit {
        "s" | "" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        other => bail!("invalid duration unit '{other}' (use s, m, h, or d)"),
    };
    let seconds = count
        .checked_mul(multiplier)
        .with_context(|| format!("duration '{text}' is too large"))?;
    Ok(Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_duration_accepts_units_and_rejects_overflow() {
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("30m").unwrap(), Duration::from_secs(1800));
        assert_eq!(parse_duration("24h").unwrap(), Duration::from_secs(86_400));
        assert_eq!(parse_duration("7d").unwrap(), Duration::from_secs(604_800));
        assert_eq!(parse_duration("45").unwrap(), Duration::from_secs(45));
        assert!(parse_duration("5w").is_err());
        assert!(parse_duration("abc").is_err());
        assert!(parse_duration("18446744073709551615d").is_err());
    }
}
