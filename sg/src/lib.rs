//! # simgit — native copy-on-write Git worktrees
//!
//! Real linked Git worktrees whose unchanged files share an immutable baseline
//! through filesystem copy-on-write (APFS `clonefile`, Linux reflink), with an
//! ordinary checkout when the filesystem cannot clone. No daemon and no
//! server: Git owns the refs, the filesystem owns the data.
//!
//! This crate is the library under the `simgit` command line, whose layer is
//! the `cli` module behind the default `cli` feature. To link the library
//! alone:
//!
//! ```toml
//! [dependencies]
//! simgit-cli = { version = "0.6", default-features = false }
//! ```
//!
//! One disposable worktree for one job:
//!
//! ```no_run
//! use simgit::{AddOptions, Checkout, NewBranch, Outcome, Repo};
//! use std::path::{Path, PathBuf};
//!
//! # fn main() -> simgit::Result<()> {
//! let repo = Repo::discover(Path::new("/src/project"))?;
//! let mut options = AddOptions::new(Checkout::New(NewBranch::Generated));
//! options.path = Some(PathBuf::from("/work/project-job-1"));
//! options.ephemeral = true;
//! let added = repo.add(&options)?;
//! // Run the job with its working directory at `added.path`.
//! if let Outcome::Kept(why) = repo.remove_if_unchanged(&added.path, added.origin())? {
//!     eprintln!("kept {}: {why:?}", added.path.display());
//! }
//! # Ok(())
//! # }
//! ```
//!
//! ## Operations
//!
//! - [`Repo::discover`] finds the repository containing a directory.
//! - [`Repo::add`] creates a worktree on a new, existing or no branch.
//! - [`Repo::remove`] removes one, optionally committing first and deleting
//!   its branch; a target already gone is a result, not an error.
//! - [`Repo::remove_if_unchanged`] removes one, and the branch the caller
//!   created, only when that loses nothing; otherwise it says why it kept them.
//! - [`Repo::list`] lists every worktree: branch, mode, lock, and whether its
//!   directory is gone.
//! - [`Repo::unlock`] clears a lock a simgit process left when it died.
//! - [`doctor`] reports what a directory's filesystem, and its repository if
//!   it is in one, are ready for.
//!
//! `run`'s workspaces, `gc`, `prune` and `repair` are still command-line only.
//!
//! ## Errors
//!
//! Every operation returns [`Error`]. [`Error::refusal`] is `Some` when simgit
//! declined in order to protect work or state, as a typed [`Refusal`] whose
//! message states the fact and names no flag; the fix in your own terms is
//! yours to word. Without a refusal it is a failure (`git`, I/O), its message
//! the chain of what failed.
//!
//! ## Contract
//!
//! - Pass absolute paths: `add`, `remove` and `remove_if_unchanged` refuse
//!   relative ones. No operation changes the current directory, prints, or
//!   exits. The current directory is read only to resolve a relative
//!   `SIMGIT_WORKTREE_ROOT`, or a relative directory given to `discover`.
//! - These environment variables are read: `SIMGIT_POPULATE`,
//!   `SIMGIT_WORKTREE_ROOT`, `SIMGIT_REQUIRE_REFLINK`, Git's own configuration
//!   lookup, and `PATH` for `fuse-overlayfs`.
//! - [`Repo`] is `Send + Sync`. Concurrent operations are serialized by file
//!   locks held per open file, so two threads conflict exactly as two
//!   processes do. A child process forked while another thread holds one keeps
//!   it until it execs: a [`Refusal::ClaimHeld`] in that window passes on retry.
//! - Exactly two options destroy work Git cannot give back:
//!   [`RemoveOptions::discard_dirty`] and [`BranchDeletion::Unmerged`].
//! - Public types are `#[non_exhaustive]`: new fields and variants are not
//!   breaking changes. So are the struct variants of the result and error
//!   types (`Refusal`, `LockHolder`, `Outcome`, `Kept`, `Warning`): match
//!   their fields with `..`. Tuple variants, and the variants of the option
//!   types you build (`Checkout`, `NewBranch`, `Target`, `BranchOrigin`), keep
//!   the fields they have.

#[cfg(feature = "cli")]
pub mod cli;
mod worktree;

pub use worktree::{
    doctor, AddOptions, Added, BaselineCache, BranchDeletion, BranchOrigin, Checkout, Claim,
    Doctor, Error, GcOptions, GcReport, Kept, Lock, LockHolder, Mode, NewBranch, Outcome,
    PruneOptions, PruneReport, Refusal, RemoveOptions, Removed, RepairReport, Repo,
    RepositoryReport, Result, ReuseOptions, SkipReason, StaleRegistration, Target, Unlocked,
    Warning, Workspace, Worktree, WorktreeLock,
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
