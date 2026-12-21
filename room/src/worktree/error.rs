//! Errors. A refusal is a decision room made to protect work or state, and
//! carries the facts a caller needs to word its own way forward; its message
//! states the fact and names no room flag or command. Anything else (a `git`
//! failure, an I/O error) is an error without a refusal.

use super::{shell_quote, RepoContext};
use std::fmt;
use std::path::PathBuf;

/// An error from a room operation.
pub struct Error(anyhow::Error);

/// The result of a room operation.
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub(crate) fn new(error: anyhow::Error) -> Self {
        Self(error)
    }

    /// The chain inside, for the CLI layer to word.
    #[cfg(feature = "cli")]
    pub(crate) fn inner(&self) -> &anyhow::Error {
        &self.0
    }

    /// The refusal behind this error, if room refused rather than failed.
    pub fn refusal(&self) -> Option<&Refusal> {
        refusal_of(&self.0)
    }
}

/// The refusal anywhere in `error`'s chain: context may wrap it.
pub(crate) fn refusal_of(error: &anyhow::Error) -> Option<&Refusal> {
    refused_of(error).map(|refused| &refused.refusal)
}

/// `refusal_of` with what travels with the refusal inside room.
pub(crate) fn refused_of(error: &anyhow::Error) -> Option<&Refused> {
    error.chain().find_map(|cause| cause.downcast_ref())
}

/// A refusal as it travels inside room, with what the CLI layer needs to
/// word the way forward and a library caller already knows: the repository
/// and the operation that refused.
#[derive(Debug)]
pub(crate) struct Refused {
    pub(crate) refusal: Refusal,
    #[cfg(feature = "cli")]
    pub(crate) main_checkout: PathBuf,
    #[cfg(feature = "cli")]
    pub(crate) step: Option<Step>,
}

impl Refused {
    #[cfg(feature = "cli")]
    pub(crate) fn new(repo: &RepoContext, refusal: Refusal) -> Self {
        Self {
            refusal,
            main_checkout: repo.main_worktree.clone(),
            step: None,
        }
    }

    /// Without the CLI layer nothing words the way forward.
    #[cfg(not(feature = "cli"))]
    pub(crate) fn new(_: &RepoContext, refusal: Refusal) -> Self {
        Self { refusal }
    }

    #[cfg(feature = "cli")]
    pub(crate) fn at(self, step: Step) -> Self {
        Self {
            step: Some(step),
            ..self
        }
    }

    #[cfg(not(feature = "cli"))]
    pub(crate) fn at(self, _: Step) -> Self {
        self
    }
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.refusal.fmt(f)
    }
}

impl std::error::Error for Refused {}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.0)
    }
}

impl std::error::Error for Error {}

/// The operation that refused, where the way forward differs between them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Step {
    /// Removing a worktree.
    Remove,
    /// Recreating a worktree deleted by hand, to work in it again.
    Reattach,
    /// Handing out an existing worktree to work in.
    Reuse,
    /// Clearing a lock room left behind.
    Unlock,
    /// Taking the in-use lock, as `run` does.
    Lock,
}

/// Who holds a worktree's lock.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum LockHolder {
    /// Git's own lock (`git worktree lock`), with the reason it was given.
    #[non_exhaustive]
    Git { reason: Option<String> },
    /// A room (or, before the rename, simgit) process: `pid` is `None` for a
    /// lock written before simgit recorded one, and `alive` whether that
    /// process still runs; `false` without a pid, since there is nothing to
    /// check and `unlock` clears it.
    #[non_exhaustive]
    Room { pid: Option<i32>, alive: bool },
}

/// What an allocation holds while it creates a worktree, so that a second one
/// for the same path or branch fails at once.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Claim {
    Path(PathBuf),
    Branch(String),
}

/// A decision room made to protect work or state.
#[derive(Debug)]
#[non_exhaustive]
pub enum Refusal {
    /// The worktree has uncommitted changes; `branch` is the one it is on.
    #[non_exhaustive]
    Dirty {
        path: PathBuf,
        branch: Option<String>,
    },
    /// The worktree was never populated, as after an allocation killed part-way.
    #[non_exhaustive]
    Unfinished { path: PathBuf },
    /// The worktree is locked; `unfinished` when it was also never populated.
    #[non_exhaustive]
    Locked {
        path: PathBuf,
        holder: LockHolder,
        unfinished: bool,
    },
    /// The worktree's lock is there but cannot be read.
    #[non_exhaustive]
    LockUnreadable { lock: PathBuf, error: String },
    /// The registration of an overlay worktree holds submodule repositories or
    /// refs of its own.
    #[non_exhaustive]
    RegistrationHoldsWork { path: PathBuf },
    /// The worktree was deleted by hand, but its registration (`admin`) still
    /// holds work: staged changes, an operation in progress, submodule
    /// repositories or refs.
    #[non_exhaustive]
    DeletedRegistrationHoldsWork {
        path: PathBuf,
        admin: PathBuf,
        branch: Option<String>,
    },
    /// The worktree is detached at `head`, which no branch or tag reaches;
    /// `gitfile` when the worktree's own `.git` file is still there. Without
    /// it, the commit is kept from `main_checkout`.
    #[non_exhaustive]
    UnreachedCommits {
        path: PathBuf,
        head: Option<String>,
        gitfile: bool,
        main_checkout: PathBuf,
    },
    /// Committing the detached worktree's changes would make a commit no
    /// branch reaches.
    #[non_exhaustive]
    DetachedCommit { path: PathBuf },
    /// The sparse checkout of a worktree deleted by hand cannot be read back:
    /// not cone mode, or (`quoted`) a directory name Git quotes.
    #[non_exhaustive]
    SparseUnreadable { path: PathBuf, quoted: bool },
    /// The destination holds something; an empty directory does not count.
    #[non_exhaustive]
    Occupied { path: PathBuf },
    /// A new branch was asked for, and it already exists.
    #[non_exhaustive]
    BranchExists { branch: String },
    /// An existing branch was asked for, and there is none.
    #[non_exhaustive]
    BranchMissing { branch: String },
    /// The branch is already checked out, `at` that worktree.
    #[non_exhaustive]
    BranchCheckedOut { branch: String, at: PathBuf },
    /// The main checkout is not a worktree room removes.
    #[non_exhaustive]
    MainCheckout { path: PathBuf },
    /// The worktree is detached, so it has no branch to delete.
    #[non_exhaustive]
    Detached { path: PathBuf },
    /// The directory is not a worktree of this repository, and is not empty.
    #[non_exhaustive]
    NotAWorktree { path: PathBuf },
    /// Deleting the branch would drop commits no other branch has.
    #[non_exhaustive]
    Unmerged { branch: String },
    /// The branch is `main` or `master`, which room never deletes.
    #[non_exhaustive]
    PrimaryBranch { branch: String },
    /// Another allocation is creating a worktree with this path or branch.
    #[non_exhaustive]
    ClaimHeld { what: Claim },
    /// Copy-on-write was required, and no method for it is available.
    CowUnavailable,
    /// A newer room wrote this repository's room state in format `found`;
    /// this one knows formats up to `known`.
    #[non_exhaustive]
    UnknownFormat { found: u32, known: u32 },
}

impl std::error::Error for Refusal {}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::Dirty { path, .. } => {
                write!(f, "worktree has uncommitted changes: {}", path.display())
            }
            Refusal::Unfinished { path, .. } => write!(
                f,
                "{} was never populated: Git has no index for it, as after an allocation \
                 killed part-way",
                path.display()
            ),
            Refusal::Locked { path, holder, .. } => match holder {
                LockHolder::Git { reason } => write!(
                    f,
                    "worktree is locked by Git{}: {}\nrelease it with: git worktree unlock {}",
                    reason
                        .as_deref()
                        .map(|reason| format!(" (reason: {reason})"))
                        .unwrap_or_default(),
                    path.display(),
                    shell_quote(path)
                ),
                LockHolder::Room {
                    pid: Some(pid),
                    alive: false,
                } => write!(
                    f,
                    "worktree is locked by a room process that is no longer running \
                     (pid {pid}): {}",
                    path.display()
                ),
                LockHolder::Room { .. } => write!(
                    f,
                    "worktree is locked (a command may be running): {}",
                    path.display()
                ),
            },
            Refusal::LockUnreadable { lock, error } => write!(
                f,
                "worktree is locked, but its lock {} cannot be read: {error}\n\
                 Git cannot read or clear it either; if nothing holds it, remove it with: rm {}",
                lock.display(),
                lock.display()
            ),
            Refusal::RegistrationHoldsWork { path, .. } => write!(
                f,
                "the registration of {} holds submodule repositories or refs of its own",
                path.display()
            ),
            Refusal::DeletedRegistrationHoldsWork { path, admin, .. } => {
                write!(f, "{}", deleted_registration_holds_work(path, admin))
            }
            Refusal::UnreachedCommits {
                path,
                head,
                gitfile,
                main_checkout,
                ..
            } => write!(
                f,
                "{}",
                unreached_head(path, head.as_deref(), *gitfile, main_checkout)
            ),
            Refusal::DetachedCommit { path } => write!(
                f,
                "{} is detached, so committing its changes would make a commit no branch \
                 reaches\nkeep the work by creating a branch with `git -C {} switch -c <name>` \
                 first",
                path.display(),
                shell_quote(path)
            ),
            Refusal::SparseUnreadable { path, quoted, .. } => write!(
                f,
                "cannot read the sparse checkout of {}: {}",
                path.display(),
                match quoted {
                    true => "a directory name is quoted",
                    false => "its sparse checkout is not in cone mode",
                }
            ),
            Refusal::Occupied { path } => {
                write!(f, "worktree path already exists: {}", path.display())
            }
            Refusal::BranchExists { branch } => write!(f, "branch '{branch}' already exists"),
            Refusal::BranchMissing { branch } => write!(f, "branch '{branch}' does not exist"),
            Refusal::BranchCheckedOut { branch, at } => write!(
                f,
                "branch '{branch}' is already checked out at {}",
                at.display()
            ),
            Refusal::MainCheckout { path } => {
                write!(f, "{} is the main checkout, not a worktree", path.display())
            }
            Refusal::Detached { path } => write!(
                f,
                "{} is detached, so it has no branch to delete",
                path.display()
            ),
            Refusal::NotAWorktree { path } => write!(
                f,
                "{} is not a worktree of this repository, and it is not empty\n\
                 room does not delete directories it does not manage; inspect it and \
                 remove it yourself",
                path.display()
            ),
            Refusal::Unmerged { branch } => write!(
                f,
                "branch '{branch}' is not fully merged: deleting it would drop commits\n\
                 merge it first"
            ),
            Refusal::PrimaryBranch { branch } => {
                write!(f, "refusing to delete primary branch '{branch}'")
            }
            Refusal::ClaimHeld {
                what: Claim::Path(path),
            } => write!(
                f,
                "another room process is already creating a worktree at {}\n\
                 wait for it to finish, or allocate a different path",
                path.display()
            ),
            Refusal::ClaimHeld {
                what: Claim::Branch(branch),
            } => write!(
                f,
                "another room process is already creating a worktree for branch '{branch}'\n\
                 wait for it to finish, then work in that worktree"
            ),
            Refusal::CowUnavailable => write!(
                f,
                "no CoW method available: reflink cloning is unsupported here and \
                 fuse-overlayfs is not installed"
            ),
            Refusal::UnknownFormat { found, known } => write!(
                f,
                "this repository's room state is format {found}; room {} knows formats \
                 up to {known}; upgrade room",
                env!("CARGO_PKG_VERSION")
            ),
        }
    }
}

/// What a deleted worktree's registration still holds, and the `git` commands
/// that show it; the way to discard it is the caller's to add.
fn deleted_registration_holds_work(path: &std::path::Path, admin: &std::path::Path) -> String {
    let quoted = shell_quote(admin);
    format!(
        "{} was deleted, but its registration {admin} still holds staged changes, a merge, \
         rebase, cherry-pick or revert in progress, submodule repositories (`modules/`) \
         or refs of its own (`refs/worktree`, `refs/bisect`, `refs/rewritten`)\n\
         inspect what is staged with `git --git-dir={quoted} diff --cached --stat`, \
         its refs with `git --git-dir={quoted} for-each-ref refs/worktree/ refs/bisect/ \
         refs/rewritten/`, and its submodule repositories under {admin}/modules",
        path.display(),
        admin = admin.display(),
    )
}

/// The refusal of a detached worktree at a commit nothing reaches, with the
/// `git` command that keeps the commit; the step after it is the caller's.
/// Without its gitfile, git run in the worktree walks up to another
/// repository, so the commit is then named from the main checkout.
fn unreached_head(
    path: &std::path::Path,
    head: Option<&str>,
    gitfile: bool,
    main_checkout: &std::path::Path,
) -> String {
    let keep = match gitfile {
        true => format!("git -C {} branch <name>", shell_quote(path)),
        false => format!(
            "git -C {} branch <name> {}",
            shell_quote(main_checkout),
            head.unwrap_or_default()
        ),
    };
    format!(
        "{} is detached at a commit no branch or tag reaches; removing it would \
         lose that work. Keep it with `{keep}`",
        path.display()
    )
}

/// An error that is not a refusal, whose way out the CLI layer names in its
/// own terms: a flag or a room command, where this message names neither.
#[derive(Debug)]
pub(crate) enum Problem {
    /// Overlay worktrees cannot be sparse.
    SparseOverlay,
    /// `SIMGIT_POPULATE=checkout` and required copy-on-write contradict.
    CheckoutWithoutCow,
    /// A sparse directory names nothing that is a directory in the commit.
    SparseNotADirectory { directory: String },
    /// A sparse directory is empty.
    SparseEmpty,
    /// A sparse directory leaves the repository.
    SparseOutside { entry: String },
    /// A cached baseline was left half-built.
    BaselineIncomplete { path: PathBuf },
    /// The repository's directory has no parent to put worktrees beside.
    NoWorktreeRoot { home: PathBuf },
    /// The worktree went, but deleting its `branch` failed with `cause`; the
    /// path no longer names the branch, so a retry has to.
    BranchKept {
        branch: String,
        cause: anyhow::Error,
    },
    /// A failed allocation kept its lock on `path`. `context` leads the
    /// message, ending in its own separator; `cause` is what failed.
    StillLocked {
        path: PathBuf,
        context: String,
        cause: anyhow::Error,
    },
    /// The lock on `path` changed between reading and clearing it.
    Relocked { path: PathBuf },
    /// A base, sparse directories or required copy-on-write were given for a
    /// worktree that is reused, not created.
    CreationOnly,
    /// The path `given` is not where `branch`'s worktree is registered.
    PathMismatch {
        given: PathBuf,
        registered: PathBuf,
        branch: Option<String>,
    },
    /// A base was given for a branch that exists.
    BaseOnExistingBranch,
    /// The main checkout cannot be marked ephemeral or persistent.
    LifetimeOnMain { path: PathBuf },
    /// Recreating `path`, deleted by hand, failed with `cause` after its
    /// registration was dropped, losing these settings.
    ReattachDropped {
        path: PathBuf,
        ephemeral: bool,
        sparse: Vec<String>,
        cause: anyhow::Error,
    },
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::SparseOverlay => write!(
                f,
                "a sparse checkout is not supported by the fuse-overlayfs backend: the lower \
                 layer is the whole baseline, so nothing is saved by narrowing the view. Use \
                 SIMGIT_POPULATE=reflink or =checkout."
            ),
            Problem::CheckoutWithoutCow => write!(
                f,
                "SIMGIT_POPULATE=checkout conflicts with requiring copy-on-write"
            ),
            Problem::SparseNotADirectory { directory } => write!(
                f,
                "sparse directory {directory} is not a directory in this commit"
            ),
            Problem::SparseEmpty => write!(
                f,
                "a sparse checkout needs a directory inside the repository"
            ),
            Problem::SparseOutside { entry } => write!(
                f,
                "sparse directory {entry} must be a path inside the repository"
            ),
            Problem::BaselineIncomplete { path } => write!(
                f,
                "cached baseline {} is incomplete; prune every cached baseline to rebuild it",
                path.display()
            ),
            Problem::NoWorktreeRoot { home } => write!(
                f,
                "{} has no parent directory for worktrees; give the worktree a path or set \
                 SIMGIT_WORKTREE_ROOT",
                home.display()
            ),
            Problem::BranchKept { branch, .. } => write!(
                f,
                "the worktree is removed, but branch {branch} was not deleted; remove the \
                 branch by name to retry"
            ),
            Problem::StillLocked { path, context, .. } => write!(
                f,
                "{context}{} is still locked; release its lock to remove it",
                path.display()
            ),
            Problem::Relocked { path } => write!(
                f,
                "{} was locked again while it was being unlocked; unlock it again to see \
                 what holds it",
                path.display()
            ),
            Problem::CreationOnly => write!(
                f,
                "a base, sparse directories and required copy-on-write apply only when \
                 creating a worktree"
            ),
            Problem::PathMismatch {
                given,
                registered,
                branch,
            } => write!(
                f,
                "{} does not match the worktree registered for {}: {}",
                given.display(),
                branch
                    .as_deref()
                    .map_or("it".to_owned(), |branch| format!("branch '{branch}'")),
                registered.display()
            ),
            Problem::BaseOnExistingBranch => {
                write!(
                    f,
                    "a base applies only to a new branch, not one that exists"
                )
            }
            Problem::LifetimeOnMain { path } => write!(
                f,
                "only a linked worktree can be marked ephemeral or persistent, and {} is the \
                 main checkout",
                path.display()
            ),
            Problem::ReattachDropped {
                path,
                ephemeral,
                sparse,
                ..
            } => {
                let mut lost = Vec::new();
                if *ephemeral {
                    lost.push("as ephemeral".to_owned());
                }
                if !sparse.is_empty() {
                    lost.push(format!("with sparse directories {}", sparse.join(", ")));
                }
                let lost = match lost.is_empty() {
                    true => String::new(),
                    false => format!("; to keep its settings, create it {}", lost.join(" and ")),
                };
                write!(
                    f,
                    "the registration of {}, which was deleted by hand, was dropped before \
                     this failed{lost}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for Problem {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Problem::BranchKept { cause, .. }
            | Problem::StillLocked { cause, .. }
            | Problem::ReattachDropped { cause, .. } => Some(cause.as_ref()),
            _ => None,
        }
    }
}

/// `failure`, which happened while handling `cause`, such as a rollback that
/// failed too: one message, `context` then `failure`'s chain, ahead of the
/// cause. A refusal or problem in `failure` is still worded by the CLI layer.
#[derive(Debug)]
pub(crate) struct AlsoFailed {
    pub(crate) context: String,
    pub(crate) failure: anyhow::Error,
    cause: anyhow::Error,
}

/// `cause`, the error to report, with `failure` that followed it.
pub(crate) fn also_failed(
    cause: anyhow::Error,
    context: &str,
    failure: anyhow::Error,
) -> anyhow::Error {
    AlsoFailed {
        context: context.to_owned(),
        failure,
        cause,
    }
    .into()
}

impl fmt::Display for AlsoFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{:#}", self.context, self.failure)
    }
}

impl std::error::Error for AlsoFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A library caller shows these as they are: no room flag or command.
    #[test]
    fn problems_name_no_room_flag_or_command() {
        let problems = [
            Problem::SparseOverlay,
            Problem::CheckoutWithoutCow,
            Problem::SparseNotADirectory {
                directory: "docs".to_owned(),
            },
            Problem::SparseEmpty,
            Problem::SparseOutside {
                entry: "../up".to_owned(),
            },
            Problem::BaselineIncomplete {
                path: PathBuf::from("/b"),
            },
            Problem::NoWorktreeRoot {
                home: PathBuf::from("/"),
            },
            Problem::StillLocked {
                path: PathBuf::from("/wt"),
                context: String::new(),
                cause: anyhow::anyhow!("failed"),
            },
            Problem::BranchKept {
                branch: "agent/x".to_owned(),
                cause: anyhow::anyhow!("failed"),
            },
            Problem::Relocked {
                path: PathBuf::from("/wt"),
            },
            Problem::CreationOnly,
            Problem::PathMismatch {
                given: PathBuf::from("/a"),
                registered: PathBuf::from("/b"),
                branch: Some("feat".to_owned()),
            },
            Problem::BaseOnExistingBranch,
            Problem::LifetimeOnMain {
                path: PathBuf::from("/repo"),
            },
            Problem::ReattachDropped {
                path: PathBuf::from("/wt"),
                ephemeral: true,
                sparse: vec!["docs".to_owned()],
                cause: anyhow::anyhow!("failed"),
            },
        ];
        for problem in problems {
            let text = problem.to_string();
            assert!(!text.contains("--") && !text.contains("room "), "{text}");
        }
    }
}
