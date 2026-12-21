//! The arguments of the commands whose work is in the library, and their
//! conversion into its options.

use crate::worktree::{
    AddOptions, BranchDeletion, Checkout, NewBranch, RemoveOptions, WorktreeGc, WorktreePrune,
    WorktreeUnlock,
};
use clap::Args;
use std::path::{Path, PathBuf};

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

impl From<UnlockArgs> for WorktreeUnlock {
    fn from(args: UnlockArgs) -> Self {
        Self {
            target: args.target,
        }
    }
}

#[derive(Args)]
pub struct PruneArgs {
    /// Also delete every cached baseline, including recently used and
    /// still-reachable entries. Fails, to be retried, while an allocation is
    /// using the cache.
    #[arg(long)]
    pub all: bool,
}

impl From<PruneArgs> for WorktreePrune {
    fn from(args: PruneArgs) -> Self {
        Self { all: args.all }
    }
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

impl From<GcArgs> for WorktreeGc {
    fn from(args: GcArgs) -> Self {
        Self {
            include_persistent: args.include_persistent,
            prefix: args.prefix,
            older_than: args.older_than,
            discard_dirty: args.discard_dirty,
            delete_branches: args.delete_branches,
            delete_unmerged: args.delete_unmerged,
            dry_run: args.dry_run,
        }
    }
}
