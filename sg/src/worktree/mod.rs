//! Native Git linked worktrees populated with filesystem copy-on-write clones.
//!
//! `simgit` deliberately has no daemon dependency. Git owns the refs,
//! index, commits, and lifecycle; simgit only avoids repeatedly inflating the
//! same checkout by cloning an immutable cached baseline when the filesystem
//! supports it.

use std::path::{Path, PathBuf};

pub(crate) mod add;
mod cow;
mod doctor;
pub(crate) mod error;
pub(crate) mod fetch;
mod index;
pub(crate) mod locks;
pub(crate) mod maintenance;
pub(crate) mod overlay;
pub(crate) mod registry;
pub(crate) mod remove;
pub(crate) mod repo;
#[cfg(test)]
pub(crate) mod test_support;

pub use add::{AddOptions, Added, Checkout, NewBranch, Warning};
pub use doctor::doctor;
pub(crate) use error::Step;
pub use error::{Claim, Error, LockHolder, Refusal, Result};
pub use locks::{unlock, WorktreeUnlock};
pub use maintenance::{gc, prune, repair, WorktreeGc, WorktreePrune};
pub use registry::list;
pub use remove::remove;

/// What `run` and the hook ask for: the branch's worktree, reused or created
/// with these settings. `Repo::reuse_or_add` replaces it.
pub(crate) struct WorktreeAdd {
    /// The branch, reused, attached or created; `None` lets `run` pick a
    /// worktree.
    pub branch: Option<String>,

    /// Worktree path, relative to the directory `run` started in. Defaults to
    /// a slug of the branch under `../.simgit/<repo>/`.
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

/// A Git repository, found from a directory inside it: its main checkout, a
/// linked worktree, or a submodule.
#[derive(Debug)]
pub struct Repo {
    context: RepoContext,
}

impl Repo {
    /// The repository `dir` is in.
    pub fn discover(dir: &Path) -> Result<Repo> {
        repo::discover_repo(dir)
            .map(|context| Repo { context })
            .map_err(Error::new)
    }

    pub(crate) fn context(&self) -> &RepoContext {
        &self.context
    }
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

/// How a worktree's files were put there.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Mode {
    /// Per-file reflink clone (APFS `clonefile`, Linux reflink).
    CowClone,
    /// `fuse-overlayfs` mount — CoW on any Linux filesystem (incl. ext4).
    Overlay,
    /// Ordinary `git checkout` — a full copy, no CoW benefit.
    GitCheckout,
}

impl Mode {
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

pub(crate) fn emit(value: &serde_json::Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
    );
}
