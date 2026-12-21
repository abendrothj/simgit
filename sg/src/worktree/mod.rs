//! Native Git linked worktrees populated with filesystem copy-on-write clones.
//!
//! `simgit` deliberately has no daemon dependency. Git owns the refs,
//! index, commits, and lifecycle; simgit only avoids repeatedly inflating the
//! same checkout by cloning an immutable cached baseline when the filesystem
//! supports it.

// The library never writes to a terminal or exits: the CLI layer does both.
#![deny(clippy::print_stdout, clippy::print_stderr, clippy::exit)]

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
pub(crate) mod reuse;
#[cfg(test)]
pub(crate) mod test_support;

pub use add::{AddOptions, Added, Checkout, NewBranch, Warning};
pub use doctor::{doctor, BaselineCache, Doctor, RepositoryReport, StaleRegistration};
pub(crate) use error::Step;
pub use error::{Claim, Error, LockHolder, Refusal, Result};
pub use locks::{Unlocked, WorktreeLock};
pub use maintenance::{GcOptions, GcReport, PruneOptions, PruneReport, RepairReport, SkipReason};
pub use registry::{Lock, Worktree};
pub use remove::{BranchDeletion, BranchOrigin, Kept, Outcome, RemoveOptions, Removed, Target};
pub use reuse::{ReuseOptions, Workspace};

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

    /// The repository, once its simgit state is in a format this simgit
    /// knows: every operation starts here, so each one checks it.
    pub(crate) fn context(&self) -> anyhow::Result<&RepoContext> {
        repo::check_format(&self.context)?;
        Ok(&self.context)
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

    /// The mode a `label` names, `None` for one this version does not know.
    pub(crate) fn from_label(label: &str) -> Option<Mode> {
        [Self::CowClone, Self::Overlay, Self::GitCheckout]
            .into_iter()
            .find(|mode| mode.label() == label)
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

/// Announces a wait that may be long, such as for another allocation's
/// baseline build. The CLI sets it to print to stderr; a library caller is
/// never written to.
pub(crate) static NOTICE: std::sync::OnceLock<fn(&str)> = std::sync::OnceLock::new();
