//! Native Git linked worktrees populated with filesystem copy-on-write clones.
//!
//! `simgit` deliberately has no daemon dependency. Git owns the refs,
//! index, commits, and lifecycle; simgit only avoids repeatedly inflating the
//! same checkout by cloning an immutable cached baseline when the filesystem
//! supports it.

use std::path::PathBuf;

pub(crate) mod add;
mod cow;
mod doctor;
pub(crate) mod error;
pub(crate) mod fetch;
mod index;
pub(crate) mod locks;
mod maintenance;
pub(crate) mod overlay;
pub(crate) mod registry;
pub(crate) mod remove;
pub(crate) mod repo;
#[cfg(test)]
pub(crate) mod test_support;

pub use add::add;
pub use doctor::doctor;
pub(crate) use error::Step;
pub use error::{Claim, Error, LockHolder, Refusal};
pub use locks::{unlock, WorktreeUnlock};
pub use maintenance::{gc, prune, repair, WorktreeGc, WorktreePrune};
pub use registry::list;
pub use remove::remove;

pub struct WorktreeAdd {
    /// Branch name to create (for example, feat/my-feature). When omitted,
    /// creates a unique `agent/<uuid>` branch unless --detach is used. With
    /// --attach, an existing branch to check out instead.
    pub branch: Option<String>,

    /// Create a detached worktree without creating or deleting a branch.
    pub detach: bool,

    /// Check out an existing branch at its current commit instead of creating
    /// one. Refused when the branch is missing or already checked out.
    pub attach: bool,

    /// Worktree path. Defaults to a slug of the branch under
    /// `../.simgit/<repo>/`.
    pub path: Option<PathBuf>,

    /// Check out only these directories (Git cone-mode sparse checkout).
    /// Repeatable. Cuts the worktree's metadata cost proportionally.
    pub sparse: Vec<String>,

    /// Commit-ish to start from. Defaults to HEAD.
    pub base: Option<String>,

    /// Fail instead of using a normal Git checkout when CoW is unavailable.
    pub require_cow: bool,

    /// Mark the worktree as ephemeral so `gc` can reap it automatically.
    pub ephemeral: bool,
}

pub struct WorktreeRemove {
    /// Worktree path or branch name. Defaults to the worktree containing the
    /// current directory.
    pub target: Option<String>,

    /// Commit all changes before removing the worktree.
    pub commit: bool,

    /// Commit message for --commit.
    pub message: String,

    /// Discard uncommitted changes. Without this flag, removal refuses a dirty
    /// worktree.
    pub discard_dirty: bool,

    /// Delete the worktree branch too.
    pub delete_branch: bool,

    /// Permit deleting a branch that is not merged. Requires --delete-branch.
    pub delete_unmerged: bool,
}

#[derive(Debug)]
pub(super) struct RepoContext {
    pub(super) top_level: PathBuf,
    pub(super) common_git_dir: PathBuf,
    /// The main working tree; the parent of a bare repository named `.git`;
    /// else the common git dir. See `find_main_worktree`.
    pub(super) main_worktree: PathBuf,
    /// The outermost superproject when this is a submodule.
    pub(super) superproject: Option<Superproject>,
}

/// Where a submodule's default worktrees go; see `find_superproject`.
#[derive(Debug)]
pub(super) struct Superproject {
    /// The outermost working tree enclosing the submodule's checkout.
    working_tree: PathBuf,
    /// That superproject's main working tree, which the worktrees go beside.
    main_worktree: PathBuf,
    /// The submodule's directory under `.modules`.
    module_dir: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PopulateMode {
    /// Per-file reflink clone (APFS `clonefile`, Linux reflink).
    CowClone,
    /// `fuse-overlayfs` mount — CoW on any Linux filesystem (incl. ext4).
    Overlay,
    /// Ordinary `git checkout` — a full copy, no CoW benefit.
    GitCheckout,
}

impl PopulateMode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::CowClone => "cow-clone",
            Self::Overlay => "overlay",
            Self::GitCheckout => "git-checkout",
        }
    }
}

/// `text` as one shell word, for a command a person pastes: bare when it has
/// only characters no shell treats specially, else single-quoted.
pub(crate) fn shell_quote(text: impl AsRef<std::ffi::OsStr>) -> String {
    let text = text.as_ref().to_string_lossy();
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+=:,@%".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        text.into_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

pub(super) fn emit(value: &serde_json::Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
    );
}
