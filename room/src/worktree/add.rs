//! `add`: allocating a worktree and populating it.

use super::error::{also_failed, Error, Problem, Refusal, Refused};
use super::locks::{
    allocation_lock_reason, read_lock, remove_read_lock, worktree_lock_path, BranchClaim,
    PathClaim, RegistryLock,
};
use super::maintenance::delete_branch_unguarded;
use super::registry::{mark_ephemeral, mark_mode, worktree_admin_dir, worktree_path_for_branch};
use super::remove::{remove_worktree_force, teardown_worktree, BranchOrigin};
use super::repo::{
    canonical_path, default_worktree_path, enclosing_working_tree, git_command_at,
    git_common_command, git_failure, git_output_at, git_output_common, git_path_output,
    resolve_commit, run_command, run_git_at, setting, utf8_path,
};
use super::{cow, index, overlay, Mode, Repo, RepoContext};
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use uuid::Uuid;

/// What a new worktree checks out.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Checkout {
    /// A new branch, created at the base.
    New(NewBranch),
    /// An existing branch at its current commit. Refused when it is missing or
    /// already checked out: Git allows one worktree per branch.
    Attach(String),
    /// The base commit, on no branch.
    Detached,
}

/// The name of a new branch.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum NewBranch {
    /// A unique `agent/<uuid>`.
    Generated,
    /// This name, which must not be taken.
    Named(String),
}

/// How to create a worktree; `AddOptions::new` gives the defaults.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct AddOptions {
    pub checkout: Checkout,
    /// The worktree directory, absolute; `None` puts it under the default root
    /// beside the repository. It may exist only as an empty directory.
    pub path: Option<PathBuf>,
    /// The commit-ish a new branch or detached worktree starts at; `None` is
    /// `HEAD`. Refused with `Checkout::Attach`.
    pub base: Option<String>,
    /// Directories to check out, as a cone-mode sparse checkout; empty is all.
    pub sparse: Vec<String>,
    /// Fail instead of falling back to a full checkout without copy-on-write.
    pub require_cow: bool,
    /// Let `gc` remove the worktree once it is idle and clean.
    pub ephemeral: bool,
}

impl AddOptions {
    pub fn new(checkout: Checkout) -> Self {
        Self {
            checkout,
            path: None,
            base: None,
            sparse: Vec::new(),
            require_cow: false,
            ephemeral: false,
        }
    }
}

/// The worktree `Repo::add` created.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Added {
    /// The worktree directory, symlinks resolved.
    pub path: PathBuf,
    /// Its branch, `None` when detached.
    pub branch: Option<String>,
    /// Whether `add` created `branch` (`Checkout::New`) rather than attaching
    /// one that was there before.
    pub branch_created: bool,
    /// The commit it was created at.
    pub base: String,
    pub mode: Mode,
    pub ephemeral: bool,
    pub warnings: Vec<Warning>,
}

impl Added {
    /// What to pass `Repo::remove_if_unchanged`: `Created` only for a branch
    /// this `add` made, so an attached branch is never deleted.
    pub fn origin(&self) -> BranchOrigin {
        match &self.branch {
            Some(branch) if self.branch_created => BranchOrigin::Created(branch.clone()),
            _ => BranchOrigin::Existing,
        }
    }
}

/// Something about a new worktree its creator should know.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Warning {
    /// The worktree lies inside the working tree of `repository`.
    #[non_exhaustive]
    InsideRepository { path: PathBuf, repository: PathBuf },
}

impl std::fmt::Display for Warning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Warning::InsideRepository { path, repository } => write!(
                f,
                "{} is inside the repository at {}\n\
                 it will show up as untracked clutter in git status and can be removed by git clean",
                path.display(),
                repository.display()
            ),
        }
    }
}

impl Repo {
    /// Create a worktree.
    pub fn add(&self, options: &AddOptions) -> crate::worktree::Result<Added> {
        let repo = self.context().map_err(Error::new)?;
        let created = create_worktree(repo, options, None).map_err(Error::new)?;
        // Only now, with every marker written: until then gc and prune must
        // see the worktree locked. Keep it last; see
        // `create_worktree_writes_its_markers_before_releasing_the_lock`.
        release_allocation_lock(repo, &created.target).map_err(Error::new)?;
        Ok(Added {
            path: created.target,
            branch: created.branch,
            branch_created: created.branch_created,
            base: created.base,
            mode: created.mode,
            ephemeral: options.ephemeral,
            warnings: created.warnings,
        })
    }
}

pub(crate) struct CreatedWorktree {
    pub(crate) target: PathBuf,
    pub(crate) branch: Option<String>,
    pub(crate) branch_created: bool,
    pub(super) base: String,
    pub(crate) mode: Mode,
    pub(crate) ephemeral: bool,
    pub(crate) warnings: Vec<Warning>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum WorktreeKind {
    NewBranch,
    ExistingBranch,
    Detached,
}

/// Create a worktree for `options`. A `claim` the caller already holds on the
/// branch is used as is; with `None`, one is acquired without waiting.
///
/// The worktree is returned still under its allocation lock. The caller
/// releases it with `release_allocation_lock`, or `run` takes it over with
/// `WorktreeLock::take_over_allocation`, so gc never sees it unlocked first.
pub(crate) fn create_worktree(
    repo: &RepoContext,
    options: &AddOptions,
    claim: Option<BranchClaim>,
) -> Result<CreatedWorktree> {
    check_creation_args(options)?;
    let (kind, branch) = match &options.checkout {
        Checkout::New(NewBranch::Generated) => (
            WorktreeKind::NewBranch,
            Some(format!("agent/{}", Uuid::new_v4())),
        ),
        Checkout::New(NewBranch::Named(name)) => (WorktreeKind::NewBranch, Some(name.clone())),
        Checkout::Attach(name) => (WorktreeKind::ExistingBranch, Some(name.clone())),
        Checkout::Detached => (WorktreeKind::Detached, None),
    };
    let branch = branch.as_deref();
    // Checked and registered under one claim, so two allocations can never
    // both find the branch free; see `BranchClaim`.
    let _branch_claim = match (claim, branch) {
        (Some(claim), _) => Some(claim),
        (None, Some(name)) if kind != WorktreeKind::Detached => {
            Some(BranchClaim::acquire(repo, name)?)
        }
        _ => None,
    };
    match (kind, branch) {
        (WorktreeKind::NewBranch, Some(name)) => validate_new_branch(repo, name)?,
        (WorktreeKind::ExistingBranch, Some(name)) => validate_existing_branch(repo, name)?,
        _ => {}
    }
    let reference = branch.map(|name| format!("refs/heads/{name}"));
    // An attached branch starts where it is.
    let base = match (kind, &reference) {
        (WorktreeKind::ExistingBranch, Some(reference)) => reference.as_str(),
        _ => options.base.as_deref().unwrap_or("HEAD"),
    };
    let base = resolve_commit(repo, base)?;
    let path_label = branch
        .map(str::to_owned)
        .unwrap_or_else(|| format!("detached-{}", Uuid::new_v4()));
    let target = canonical_path(&match &options.path {
        Some(path) => path.clone(),
        None => default_worktree_path(repo, &path_label)?,
    });
    utf8_path(&target)?;

    // One allocation at a time per destination. Two `add --path <same>` runs
    // interleaving through `git worktree add` both used to succeed, leaving
    // two registrations for one directory and a reported branch that was not
    // the one checked out there.
    let _claim = PathClaim::acquire(repo, &target)?;

    refuse_occupied(repo, &target)?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create worktree parent {}", parent.display()))?;
    }

    let target_parent = target.parent().context("worktree path has no parent")?;
    let mode = select_populate_mode(repo, target_parent, options.require_cow)?;

    let sparse = validate_sparse(&options.sparse)?;
    refuse_sparse_overlay(&sparse, mode)?;

    let branch_arg = branch.unwrap_or("");
    let populated = match mode {
        Mode::CowClone => allocate_cow_worktree(repo, branch_arg, &target, &base, kind, &sparse),
        Mode::Overlay => allocate_overlay_worktree(repo, branch_arg, &target, &base, kind),
        Mode::GitCheckout => allocate_git_worktree(repo, branch_arg, &target, &base, kind, &sparse),
    };
    // Registration can fail after another process creates the branch. Git can
    // also leave a branch behind on a partial failure; existence alone cannot
    // tell which process owns it. Never delete an unproven ref here.
    populated?;

    // Best effort: a worktree that works but cannot report its mode is far
    // better than tearing down a good checkout over a marker file.
    let _ = mark_mode(&target, mode);

    if options.ephemeral {
        if let Err(error) = mark_ephemeral(&target) {
            let mut error = error.context("mark worktree ephemeral");
            // Teardown refuses a locked worktree.
            let teardown = release_allocation_lock(repo, &target)
                .and_then(|()| teardown_worktree(repo, &target, true));
            if let Err(teardown) = teardown {
                return Err(also_failed(
                    error,
                    "cleanup after ephemeral marker failure: ",
                    teardown,
                ));
            }
            if kind == WorktreeKind::NewBranch {
                // This call created the branch and still holds its claim, so
                // the primary-branch guard has nothing to protect.
                let deleted = match reference.as_deref() {
                    Some(reference) => {
                        let branch = reference.strip_prefix("refs/heads/").unwrap_or(reference);
                        delete_branch_unguarded(repo, branch, true)
                    }
                    None => Err(anyhow::anyhow!("new branch has no reference")),
                };
                if let Err(delete) = deleted {
                    error = also_failed(error, "delete the new branch: ", delete);
                }
            }
            return Err(error);
        }
    }
    // `git worktree add` runs `post-checkout` whatever filled the directory.
    // As there, a failing hook fails the allocation but keeps the worktree.
    if let Err(error) = run_post_checkout_hook(&target) {
        return Err(match release_allocation_lock(repo, &target) {
            Ok(()) => error,
            Err(unlock) => also_failed(error, "", unlock),
        });
    }
    let warnings = inside_repository(repo, &target).into_iter().collect();

    Ok(CreatedWorktree {
        target,
        branch: branch.map(str::to_owned),
        branch_created: kind == WorktreeKind::NewBranch,
        base,
        mode,
        ephemeral: options.ephemeral,
        warnings,
    })
}

/// The checks of `options` that need nothing but the options, so a caller can
/// make them before it changes anything.
pub(crate) fn check_creation_args(options: &AddOptions) -> Result<()> {
    if matches!(options.checkout, Checkout::Attach(_)) && options.base.is_some() {
        bail!("a base applies only to a new branch or a detached worktree");
    }
    if let Some(path) = options.path.as_deref().filter(|path| !path.is_absolute()) {
        bail!("the worktree path must be absolute: {}", path.display());
    }
    validate_sparse(&options.sparse).map(drop)
}

pub(crate) fn refuse_sparse_overlay(sparse: &[String], mode: Mode) -> Result<()> {
    if !sparse.is_empty() && mode == Mode::Overlay {
        return Err(Problem::SparseOverlay.into());
    }
    Ok(())
}

/// Refuse a destination that holds something. An empty directory holds
/// nothing to lose, and harnesses routinely pre-create one per job; anything
/// else is someone's data.
pub(crate) fn refuse_occupied(repo: &RepoContext, target: &Path) -> Result<()> {
    if target.exists() && !directory_is_empty(target) {
        let refusal = Refusal::Occupied {
            path: target.to_path_buf(),
        };
        return Err(Refused::new(repo, refusal).into());
    }
    Ok(())
}

/// Choose how to populate the worktree. Prefers per-file reflink, then
/// fuse-overlayfs, then a plain checkout. `ROOM_POPULATE` (reflink | overlay |
/// checkout) forces a specific mode and errors if it is unavailable.
pub(crate) fn select_populate_mode(
    repo: &RepoContext,
    target_parent: &Path,
    require_cow: bool,
) -> Result<Mode> {
    if let Some((variable, forced)) = setting("POPULATE") {
        return match forced.to_string_lossy().to_lowercase().as_str() {
            "reflink" | "cow" | "cow-clone" => {
                if cow::clone_supported(&repo.common_git_dir, target_parent)? {
                    Ok(Mode::CowClone)
                } else {
                    bail!("{variable}=reflink but reflink cloning is unsupported here")
                }
            }
            "overlay" => {
                if overlay::supported() {
                    Ok(Mode::Overlay)
                } else {
                    bail!("{variable}=overlay but fuse-overlayfs is not installed")
                }
            }
            "checkout" | "git-checkout" => {
                if require_cow {
                    return Err(Problem::CheckoutWithoutCow.into());
                }
                Ok(Mode::GitCheckout)
            }
            other => bail!("unknown {variable}={other} (use reflink, overlay, or checkout)"),
        };
    }

    // A directory no probe can be written in has no CoW to offer; only
    // `doctor` tells that apart from "unsupported".
    if cow::clone_supported(&repo.common_git_dir, target_parent).unwrap_or(false) {
        Ok(Mode::CowClone)
    } else if overlay::supported() {
        Ok(Mode::Overlay)
    } else if require_cow {
        Err(Refused::new(repo, Refusal::CowUnavailable).into())
    } else {
        Ok(Mode::GitCheckout)
    }
}

fn validate_new_branch(repo: &RepoContext, branch: &str) -> Result<()> {
    let format = git_output_common(repo, ["check-ref-format", "--branch", branch])?;
    if !format.status.success() {
        bail!("invalid branch name '{branch}'");
    }
    let reference = format!("refs/heads/{branch}");
    let exists = git_output_common(repo, ["show-ref", "--verify", "--quiet", &reference])?;
    match exists.status.code() {
        Some(1) => Ok(()),
        Some(0) => {
            let branch = branch.to_owned();
            Err(Refused::new(repo, Refusal::BranchExists { branch }).into())
        }
        _ => Err(git_failure("git show-ref --verify", &exists)),
    }
}

/// An attached branch must exist and must not be checked out anywhere yet:
/// Git allows one worktree per branch, and the cleanup token `add` returns has
/// to name a worktree this allocation created, never someone else's.
fn validate_existing_branch(repo: &RepoContext, branch: &str) -> Result<()> {
    let reference = format!("refs/heads/{branch}");
    let exists = git_output_common(repo, ["show-ref", "--verify", "--quiet", &reference])?;
    match exists.status.code() {
        Some(0) => {}
        Some(1) => {
            let branch = branch.to_owned();
            return Err(Refused::new(repo, Refusal::BranchMissing { branch }).into());
        }
        _ => return Err(git_failure("git show-ref --verify", &exists)),
    }
    if let Some(at) = worktree_path_for_branch(repo, branch)?
        .or_else(|| overlay::worktree_for_branch(repo, branch))
    {
        let branch = branch.to_owned();
        let refusal = Refusal::BranchCheckedOut { branch, at };
        return Err(Refused::new(repo, refusal).into());
    }
    Ok(())
}

/// Register an empty worktree. Population happens afterwards, outside the
/// registry lock, so allocations still fill their worktrees in parallel.
///
/// The registration stays locked until `create_worktree` has marked the
/// worktree and calls `release_allocation_lock`: CoW population takes `.git`
/// away while it clones, Git's prune drops an unlocked registration whose
/// `.git` is missing, and gc must not reap a worktree before it is whole.
fn register_worktree(
    repo: &RepoContext,
    branch: &str,
    target: &Path,
    base: &str,
    kind: WorktreeKind,
) -> Result<()> {
    let mut command = git_common_command(repo);
    command
        .args(["worktree", "add", "--no-checkout", "--lock", "--reason"])
        .arg(allocation_lock_reason());
    match kind {
        WorktreeKind::NewBranch => {
            command.args(["-b", branch]);
        }
        WorktreeKind::Detached => {
            command.arg("--detach");
        }
        WorktreeKind::ExistingBranch => {}
    }
    command.arg(target).arg(match kind {
        WorktreeKind::ExistingBranch => branch,
        WorktreeKind::NewBranch | WorktreeKind::Detached => base,
    });
    let _registry = RegistryLock::exclusive(repo)?;
    run_command(&mut command, "create linked worktree")
}

/// Drop the lock `register_worktree` took, once the worktree is whole or its
/// allocation has failed.
pub(crate) fn release_allocation_lock(repo: &RepoContext, target: &Path) -> Result<()> {
    // Remove this allocation's own lock file directly. `git worktree unlock`
    // does no more, but reads every registration to find it, under the
    // registry lock, which made each allocation wait on all the others.
    (|| {
        let path = worktree_lock_path(repo, target)?;
        match read_lock(repo, &path)? {
            None => Ok(()),
            Some(read) if read.contents.trim_end() == allocation_lock_reason() => {
                remove_read_lock(repo, &path, &read, target)
            }
            // Cleared by hand and locked again since: that lock is not ours.
            Some(_) => bail!("{} is now locked by something else", target.display()),
        }
    })()
    .map_err(|cause| still_locked(target, String::new(), cause))
}

/// The failure `cause` of an allocation that keeps its lock on `target`, led
/// by `context`, which ends in its own separator.
pub(super) fn still_locked(target: &Path, context: String, cause: anyhow::Error) -> anyhow::Error {
    Problem::StillLocked {
        path: target.to_path_buf(),
        context,
        cause,
    }
    .into()
}

/// Register and populate a worktree by cloning the baseline. On success the
/// registration is still locked; on failure it is rolled back, or kept locked
/// for recovery. The same holds for the other two backends.
pub(super) fn allocate_cow_worktree(
    repo: &RepoContext,
    branch: &str,
    target: &Path,
    base: &str,
    kind: WorktreeKind,
    sparse: &[String],
) -> Result<()> {
    // The guard keeps `prune` off the baseline until population is done.
    let baseline = cow::ensure_baseline(repo, base)?;
    register_worktree(repo, branch, target, base, kind)?;

    let populate_result = if sparse.is_empty() {
        populate_cow_worktree(target, &baseline.tree)
    } else {
        populate_sparse_cow_worktree(target, &baseline.tree, sparse)
    };

    if let Err(error) = populate_result {
        return Err(rolled_back(
            repo,
            target,
            branch,
            kind == WorktreeKind::NewBranch,
            error,
        ));
    }
    Ok(())
}

/// Populate only `sparse` directories, cloning each from the baseline.
///
/// The point is to never materialize the rest: a worktree costs filesystem and
/// index metadata per path, so checking out a tenth of the tree costs about a
/// tenth as much. Two things have to be narrow for that to hold — the files on
/// disk *and* the index. Cone patterns are written while the index is still
/// empty so Git checks nothing out from the object store; the directories are
/// then cloned from the baseline; and `reapply` under `index.sparse` both
/// marks everything outside the cone `skip-worktree` and collapses those paths
/// into single directory entries instead of listing all of them.
fn populate_sparse_cow_worktree(target: &Path, baseline: &Path, sparse: &[String]) -> Result<()> {
    for directory in sparse {
        if !baseline.join(directory).is_dir() {
            let directory = directory.clone();
            return Err(Problem::SparseNotADirectory { directory }.into());
        }
    }
    configure_sparse(target, sparse)?;
    run_git_at(target, ["read-tree", "HEAD"]).context("initialize linked-worktree index")?;

    for directory in sparse {
        let destination = target.join(directory);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).context("create sparse parent directory")?;
        }
        clone_cone_ancestor_files(target, baseline, Path::new(directory))?;
        if cow::ROOT_CLONE {
            cow::clone_root(&baseline.join(directory), &destination)
        } else {
            fs::create_dir_all(&destination)?;
            cow::clone_tree(&baseline.join(directory), &destination)
        }
        .with_context(|| format!("clone sparse directory {directory}"))?;
    }

    reapply_sparse(target)?;
    ensure_clean(target).context("verify sparse worktree")
}

/// Clone the loose files Git's cone mode keeps alongside a sparse directory.
///
/// `sparse-checkout set services/api` writes the patterns `/*`, `!/*/`,
/// `/services/`, `!/services/*/`, `/services/api/`: every file directly in the
/// repository root and in each ancestor of the cone is *inside* the cone, only
/// their sibling directories are not. Cloning just the cone directory
/// therefore leaves those files missing, and `ensure_clean` reports them as
/// deleted. Directories are skipped here; the cone directory itself is cloned
/// by the caller.
fn clone_cone_ancestor_files(target: &Path, baseline: &Path, directory: &Path) -> Result<()> {
    let mut ancestor = PathBuf::new();
    let parents = directory.parent().unwrap_or(Path::new(""));
    // The repository root first, then every directory above the cone.
    for component in std::iter::once(None).chain(parents.components().map(Some)) {
        if let Some(component) = component {
            ancestor.push(component);
        }
        let source = baseline.join(&ancestor);
        let destination = target.join(&ancestor);
        fs::create_dir_all(&destination)
            .with_context(|| format!("create {}", destination.display()))?;
        for entry in fs::read_dir(&source)
            .with_context(|| format!("read baseline directory {}", source.display()))?
        {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                continue;
            }
            let to = destination.join(entry.file_name());
            if to.exists() {
                continue;
            }
            cow::clone_path(&entry.path(), &to)?;
        }
    }
    Ok(())
}

/// Turn on cone-mode sparse checkout. Called before the index has entries on
/// the CoW path (so nothing is written from the object store) and after it is
/// populated on the plain-checkout path (so Git materializes the cone itself).
fn configure_sparse(target: &Path, sparse: &[String]) -> Result<()> {
    run_git_at(target, ["sparse-checkout", "init", "--cone"])
        .context("enable cone-mode sparse checkout")?;
    let mut command = git_command_at(target)?;
    command.args(["sparse-checkout", "set"]).args(sparse);
    run_command(&mut command, "set sparse-checkout directories")
}

/// Rewrite the index in sparse format: one entry per collapsed directory
/// rather than one per path outside the cone. On a 100k-path tree that is the
/// difference between a 7.9 MiB index per worktree and 0.8 MiB.
///
/// `--sparse-index` records `index.sparse` in this worktree's own config; a
/// plain `git config` here would write the shared repository config instead.
fn reapply_sparse(target: &Path) -> Result<()> {
    run_git_at(target, ["sparse-checkout", "reapply", "--sparse-index"])
        .context("apply sparse patterns to the worktree index")
}

/// Validate and collapse overlapping cones so no directory is cloned twice.
fn validate_sparse(sparse: &[String]) -> Result<Vec<String>> {
    let mut clean: Vec<String> = Vec::with_capacity(sparse.len());
    for entry in sparse {
        let trimmed = entry.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(Problem::SparseEmpty.into());
        }
        let path = Path::new(trimmed);
        if path.is_absolute() || path.components().any(|part| part.as_os_str() == "..") {
            let entry = entry.clone();
            return Err(Problem::SparseOutside { entry }.into());
        }
        if clean
            .iter()
            .any(|parent| path.starts_with(Path::new(parent)))
        {
            continue;
        }
        clean.retain(|child| !Path::new(child).starts_with(path));
        clean.push(trimmed.to_owned());
    }
    Ok(clean)
}

/// Fill a registered, empty linked worktree from the cached baseline.
///
/// Prefers one directory-level clone where the platform supports it, falling
/// back to per-file clones. Both paths then adopt the baseline's
/// stat-refreshed index, which makes the worktree's first `git status` an
/// order of magnitude cheaper than building an index with `read-tree` and
/// leaving Git to rescan every file.
fn populate_cow_worktree(target: &Path, baseline: &Path) -> Result<()> {
    if cow::ROOT_CLONE {
        match root_clone_worktree(target, baseline) {
            Ok(()) => return ensure_clean(target).context("verify cloned worktree"),
            Err(error) => {
                if !is_empty_linked_worktree(target) {
                    return Err(error);
                }
            }
        }
    }
    populate_by_file(target, baseline)
}

/// A root-clone failure may fall back only after the original Git registration
/// has been restored and the target contains no cloned entries.
fn is_empty_linked_worktree(target: &Path) -> bool {
    if !target.join(".git").is_file() {
        return false;
    }
    let Ok(entries) = fs::read_dir(target) else {
        return false;
    };
    entries
        .filter_map(Result::ok)
        .all(|entry| entry.file_name() == ".git")
}

/// Per-file population for filesystems without directory-level cloning:
/// clone every file from the baseline in parallel, then adopt the baseline's
/// published index. Caches published by versions that wrote no index fall
/// back to `read-tree`, which leaves Git to rescan on first use.
fn populate_by_file(target: &Path, baseline: &Path) -> Result<()> {
    cow::clone_tree(baseline, target).context("clone cached baseline")?;
    if adopt_baseline_index(target, baseline).is_err() {
        run_git_at(target, ["read-tree", "HEAD"]).context("initialize linked-worktree index")?;
    }
    ensure_clean(target).context("verify cloned worktree")
}

/// Install the baseline's published, stat-refreshed index as this worktree's
/// index, re-recorded to describe the clone's own inodes; see `index`.
fn adopt_baseline_index(target: &Path, baseline: &Path) -> Result<()> {
    let index = cow::baseline_index(baseline).context("baseline has no published index")?;
    let git_dir = PathBuf::from(git_path_output(
        target,
        ["rev-parse", "--absolute-git-dir"],
    )?);
    let worktree_index = git_dir.join("index");
    fs::copy(&index, &worktree_index).context("install baseline index")?;
    if let Err(error) = index::adopt_stat_data(&worktree_index, target) {
        // Leave no half-adopted index behind; the caller's `read-tree`
        // fallback rebuilds one from scratch.
        let _ = fs::remove_file(&worktree_index);
        return Err(error).context("adopt cloned worktree stat data");
    }
    Ok(())
}

/// Replace the empty registered worktree with a whole-tree clone.
///
/// `clonefile(2)` requires a destination that does not exist, so the
/// directory Git just created is removed and its `.git` pointer restored
/// afterwards. Any failure restores the empty worktree so the caller can fall
/// back without leaving a half-populated checkout behind.
fn root_clone_worktree(target: &Path, baseline: &Path) -> Result<()> {
    // Check before the pointer dance: without a published index the per-file
    // path is no worse, and nothing destructive has happened yet.
    cow::baseline_index(baseline).context("baseline has no published index")?;
    let pointer = target.join(".git");
    let pointer_bytes = fs::read(&pointer).context("read linked-worktree pointer")?;

    fs::remove_file(&pointer).context("detach linked-worktree pointer")?;
    if let Err(error) = fs::remove_dir(target) {
        fs::write(&pointer, &pointer_bytes)?;
        return Err(error).context("registered worktree was not empty");
    }
    if let Err(error) = cow::clone_root(baseline, target) {
        restore_empty_worktree(target, &pointer_bytes)?;
        return Err(error);
    }

    let result = (|| {
        fs::write(&pointer, &pointer_bytes).context("restore linked-worktree pointer")?;
        adopt_baseline_index(target, baseline)
    })();
    if let Err(error) = result {
        // The clone exists by this point. Restore the empty linked worktree so
        // the caller's per-file fallback never walks into a populated target.
        if let Err(cleanup) = restore_empty_worktree(target, &pointer_bytes) {
            return Err(error).context(format!("restore failed root clone: {cleanup}"));
        }
        return Err(error);
    }
    Ok(())
}

fn restore_empty_worktree(target: &Path, pointer_bytes: &[u8]) -> Result<()> {
    if target.exists() {
        fs::remove_dir_all(target).context("remove failed cloned worktree")?;
    }
    fs::create_dir_all(target).context("recreate empty linked worktree")?;
    fs::write(target.join(".git"), pointer_bytes).context("restore linked-worktree pointer")?;
    Ok(())
}

pub(super) fn allocate_git_worktree(
    repo: &RepoContext,
    branch: &str,
    target: &Path,
    base: &str,
    kind: WorktreeKind,
    sparse: &[String],
) -> Result<()> {
    // Without CoW there is nothing to clone, so Git does the whole job. The
    // index is built first and the cone configured after it, which is the
    // order in which `sparse-checkout set` materializes the cone itself.
    register_worktree(repo, branch, target, base, kind)?;
    if sparse.is_empty() {
        // The checkout `git worktree add` itself would have run.
        if let Err(error) = run_git_at(
            target,
            ["reset", "--hard", "--no-recurse-submodules", "--quiet"],
        ) {
            return Err(rolled_back(
                repo,
                target,
                branch,
                kind == WorktreeKind::NewBranch,
                error.context("check out linked worktree"),
            ));
        }
    }
    let populate = (|| -> Result<()> {
        if !sparse.is_empty() {
            run_git_at(target, ["read-tree", "HEAD"])
                .context("initialize linked-worktree index")?;
            configure_sparse(target, sparse)?;
            reapply_sparse(target)?;
            // `sparse-checkout` only writes paths whose sparsity *changed*, so
            // files that were in the cone all along — everything directly in
            // the repository root and in the cone's ancestors — are never
            // materialized in a `--no-checkout` worktree. Reset to write them;
            // it honors skip-worktree, so nothing outside the cone appears,
            // and unlike `checkout -- .` it runs no post-checkout hook.
            run_git_at(
                target,
                ["reset", "--hard", "--no-recurse-submodules", "--quiet"],
            )
            .context("materialize in-cone files")?;
        }
        ensure_clean(target)
    })();
    if let Err(error) = populate {
        return Err(rolled_back(
            repo,
            target,
            branch,
            kind == WorktreeKind::NewBranch,
            error,
        ));
    }
    Ok(())
}

/// Run the `post-checkout` hook the way `git worktree add` does after its own
/// checkout: from the new worktree, with a null old HEAD and the branch flag,
/// and with the variables that name a repository cleared, so the hook finds
/// the new worktree the way any other program would.
fn run_post_checkout_hook(target: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    // One git: the variables Git clears, the hook file (core.hooksPath and
    // its /dev/null spelling included), and the new HEAD.
    let found = git_path_output(
        target,
        [
            "rev-parse",
            "--local-env-vars",
            "--git-path",
            "hooks/post-checkout",
            "HEAD",
        ],
    )?;
    let mut lines: Vec<&str> = found.lines().collect();
    let head = lines
        .pop()
        .context("git rev-parse printed no HEAD")?
        .to_owned();
    let cleared = lines.iter().take_while(|line| is_env_name(line)).count();
    let hook_path = lines[cleared..].join("\n");
    let repository_env = &lines[..cleared];
    let null = "0".repeat(head.len());

    if has_config_defined_hook(target)? {
        // `git hook run` is the only way to run hooks defined in config. It
        // also runs the hook file, but exports this worktree's GIT_DIR to both.
        let mut command = Command::new("git");
        command
            .current_dir(target)
            .args(["hook", "run", "--ignore-missing", "post-checkout", "--"])
            .args([&null, &head, "1"]);
        return run_command(&mut command, "post-checkout hook");
    }

    let hook = target.join(hook_path);
    let installed = fs::metadata(&hook)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
    if !installed {
        return Ok(());
    }
    let command = |program: &Path| {
        let mut command = Command::new(program);
        command.current_dir(target);
        for name in repository_env {
            command.env_remove(name);
        }
        command
    };
    let mut direct = command(&hook);
    direct.args([&null, &head, "1"]);
    let output = match direct.output() {
        // No `#!` line: Git runs such a hook with the shell.
        Err(error) if error.raw_os_error() == Some(ENOEXEC) => {
            let mut shell = command(Path::new("/bin/sh"));
            shell.arg(&hook).args([&null, &head, "1"]);
            shell.output()
        }
        other => other,
    }
    .context("post-checkout hook")?;
    if output.status.success() {
        Ok(())
    } else {
        Err(git_failure("post-checkout hook", &output))
    }
}

/// `ENOEXEC`: the same value on Linux and macOS.
const ENOEXEC: i32 = 8;

fn is_env_name(line: &str) -> bool {
    line.starts_with("GIT_") && line.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
}

/// Whether config defines a `post-checkout` hook (`hook.<name>.event`), which
/// only Git itself can run.
fn has_config_defined_hook(target: &Path) -> Result<bool> {
    let output = git_command_at(target)?
        .args([
            "config",
            "--get-regexp",
            r"^hook\..*\.event$",
            "^post-checkout$",
        ])
        .output()
        .context("read hook configuration")?;
    match output.status.code() {
        Some(0) => Ok(!output.stdout.is_empty()),
        Some(1) => Ok(false),
        _ => Err(git_failure("read hook configuration", &output)),
    }
}

/// Create a linked worktree whose files are served by a fuse-overlayfs mount:
/// `lowerdir` is the shared read-only baseline, and a per-worktree `upperdir`
/// captures writes. Unchanged files cost no disk, on any Linux filesystem.
fn allocate_overlay_worktree(
    repo: &RepoContext,
    branch: &str,
    target: &Path,
    base: &str,
    kind: WorktreeKind,
) -> Result<()> {
    // The guard keeps `prune` off the baseline until the marker below names it
    // as this overlay's lower; from then on the marker protects it.
    let baseline = cow::ensure_baseline(repo, base)?;

    let overlay_dir = overlay::root(&repo.common_git_dir).join(Uuid::new_v4().to_string());
    let upper = overlay_dir.join("upper");
    let work = overlay_dir.join("work");
    fs::create_dir_all(&upper).context("create overlay upperdir")?;
    fs::create_dir_all(&work).context("create overlay workdir")?;

    if let Err(error) = register_worktree(repo, branch, target, base, kind) {
        fs::remove_dir_all(&overlay_dir).context("cleanup unused overlay state")?;
        return Err(error);
    }

    let populate = (|| -> Result<()> {
        // The `.git` gitlink file must survive the overlay mount (which replaces
        // the directory view), so stage it into the upperdir before mounting.
        fs::rename(target.join(".git"), upper.join(".git"))
            .context("stage worktree gitlink into overlay upperdir")?;
        overlay::mount(&baseline.tree, &upper, &work, target)?;
        run_git_at(target, ["read-tree", "HEAD"]).context("initialize overlay worktree index")?;
        ensure_clean(target).context("verify overlay worktree")?;
        let admin = worktree_admin_dir(target)?;
        overlay::write_marker(
            &admin,
            &overlay::State {
                overlay_dir: overlay_dir.clone(),
                lower: Some(baseline.tree.clone()),
            },
        )?;
        Ok(())
    })();

    // A failure that cannot roll back keeps the allocation lock, so prune
    // cannot drop a registration whose `.git` may exist only in the upperdir.
    // As in `rolled_back`, the population failure stays the cause.
    if let Err(error) = populate {
        if let Err(unmount) = overlay::unmount(target) {
            return Err(still_locked(
                target,
                format!("detach failed overlay: {unmount:#}; workspace retained for recovery; "),
                error,
            ));
        }
        // Restore Git's link before asking Git to remove its registration.
        if !target.join(".git").exists() && upper.join(".git").exists() {
            if let Err(restore) = fs::rename(upper.join(".git"), target.join(".git")) {
                return Err(still_locked(
                    target,
                    format!("restore the gitlink of a failed overlay: {restore}; "),
                    error,
                ));
            }
        }
        let error = rolled_back(repo, target, branch, kind == WorktreeKind::NewBranch, error);
        return Err(match fs::remove_dir_all(&overlay_dir) {
            Ok(()) => error,
            Err(cleanup) => error.context(format!("cleanup failed overlay state: {cleanup}")),
        });
    }
    Ok(())
}

/// True for an existing directory with no entries. A harness that pre-creates
/// one directory per job has put nothing in it yet, so taking it over loses
/// nothing; anything else at that path is someone's data.
fn directory_is_empty(path: &Path) -> bool {
    fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}

/// Warn — on stderr, never in the JSON record — when a worktree lands inside
/// the repository it branches from. Git reports the whole checkout as
/// untracked content of the source tree, `git clean` can delete it, and
/// builds and searches walk the tree twice. The path is the caller's choice,
/// so this does not refuse it.
fn inside_repository(repo: &RepoContext, target: &Path) -> Option<Warning> {
    let source = canonical_path(enclosing_working_tree(repo));
    canonical_path(target)
        .starts_with(&source)
        .then(|| Warning::InsideRepository {
            path: target.to_path_buf(),
            repository: source,
        })
}

fn ensure_clean(worktree: &Path) -> Result<()> {
    let output = git_output_at(worktree, ["status", "--porcelain"])?;
    if !output.status.success() {
        return Err(git_failure("git status --porcelain", &output));
    }
    if !output.stdout.is_empty() {
        bail!(
            "populated worktree does not match its index:\n{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
    Ok(())
}

/// Roll back a failed allocation and return `error`, the cause. A failing
/// rollback is added as context, so the cause is never replaced by it.
fn rolled_back(
    repo: &RepoContext,
    target: &Path,
    branch: &str,
    new_branch: bool,
    error: anyhow::Error,
) -> anyhow::Error {
    match rollback_created_worktree(repo, target, branch, new_branch) {
        Ok(()) => error,
        Err(rollback) => also_failed(error, "", rollback),
    }
}

fn rollback_created_worktree(
    repo: &RepoContext,
    target: &Path,
    branch: &str,
    new_branch: bool,
) -> Result<()> {
    // One `--force` removes a worktree only once it is unlocked. Should the
    // unlock fail, the removal's own error says why.
    let _ = release_allocation_lock(repo, target);
    remove_worktree_force(repo, target).context("rollback incomplete worktree")?;
    if new_branch {
        // This call created the branch and holds its claim, so no commit can
        // be on it: the primary-branch guard has nothing to protect.
        delete_branch_unguarded(repo, branch, true)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::locks::{allocation_lock_reason, lock_state, BranchClaim};
    use crate::worktree::registry::list_worktrees;
    use crate::worktree::remove::remove_worktree_force;
    use crate::worktree::repo::{
        discover_repo, git_common_command, git_output_common, git_path_output, resolve_commit,
        run_command,
    };
    use crate::worktree::test_support::{
        add_cow_worktree, add_git_worktree, branch_exists, git, Fixture,
    };
    use crate::worktree::{cow, overlay};
    use anyhow::{Context, Result};
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;

    fn options_at(checkout: Checkout, path: PathBuf) -> AddOptions {
        let mut options = AddOptions::new(checkout);
        options.path = Some(path);
        options
    }

    fn branch_of(worktree: &std::path::Path) -> Result<String> {
        let output = git_output_at(worktree, ["branch", "--show-current"])?;
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    #[test]
    fn add_returns_the_worktree_it_created_for_each_checkout() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = Repo::discover(&fixture.repo)?;
        let head = resolve_commit(repo.context()?, "HEAD")?;
        let add = |checkout, name: &str| repo.add(&options_at(checkout, fixture.root.join(name)));

        let named = add(Checkout::New(NewBranch::Named("feat".into())), "feat")?;
        assert_eq!(named.path, fixture.root.join("feat").canonicalize()?);
        assert_eq!(named.branch.as_deref(), Some("feat"));
        assert_eq!(named.base, head);
        assert!(!named.ephemeral);
        assert!(named.warnings.is_empty(), "{:?}", named.warnings);
        assert_eq!(branch_of(&named.path)?, "feat");
        // Released: gc and remove see an ordinary worktree.
        assert_eq!(lock_state(repo.context()?, &named.path), Some(false));

        let generated = add(Checkout::New(NewBranch::Generated), "generated")?;
        let branch = generated.branch.clone().context("a generated branch")?;
        assert!(branch.starts_with("agent/"), "{branch}");
        assert_eq!(branch_of(&generated.path)?, branch);

        git(&fixture.repo, ["branch", "topic"])?;
        let attached = add(Checkout::Attach("topic".into()), "topic")?;
        assert_eq!(attached.branch.as_deref(), Some("topic"));
        assert_eq!(branch_of(&attached.path)?, "topic");

        let mut detached = options_at(Checkout::Detached, fixture.root.join("detached"));
        detached.ephemeral = true;
        let detached = repo.add(&detached)?;
        assert_eq!(detached.branch, None);
        assert_eq!(detached.base, head);
        assert!(detached.ephemeral);
        assert_eq!(branch_of(&detached.path)?, "");
        Ok(())
    }

    #[test]
    fn add_refuses_options_it_cannot_honour_and_creates_nothing() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = Repo::discover(&fixture.repo)?;
        let relative = options_at(
            Checkout::New(NewBranch::Named("relative".into())),
            PathBuf::from("relative/wt"),
        );
        let error = repo.add(&relative).unwrap_err();
        assert!(error.to_string().contains("absolute"), "{error}");
        assert!(!branch_exists(repo.context()?, "relative")?);

        git(&fixture.repo, ["branch", "topic"])?;
        let target = fixture.root.join("topic");
        let mut attach = options_at(Checkout::Attach("topic".into()), target.clone());
        attach.base = Some("HEAD".into());
        let error = repo.add(&attach).unwrap_err();
        assert!(error.to_string().contains("base"), "{error}");
        assert!(!target.exists());
        Ok(())
    }

    #[test]
    fn add_warns_of_a_worktree_inside_the_repository() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = Repo::discover(&fixture.repo)?;
        let inside = fixture.repo.join("inside");
        let added = repo.add(&options_at(Checkout::Detached, inside.clone()))?;
        assert_eq!(
            added.warnings,
            [Warning::InsideRepository {
                path: inside.canonicalize()?,
                repository: fixture.repo.canonicalize()?,
            }]
        );
        Ok(())
    }

    #[test]
    fn an_allocation_for_a_claimed_branch_fails_at_once() -> Result<()> {
        use crate::worktree::error::{Claim, Refusal};
        let fixture = Fixture::new()?;
        let repo = Repo::discover(&fixture.repo)?;
        let options = options_at(
            Checkout::New(NewBranch::Named("race".into())),
            fixture.root.join("race"),
        );
        let claim = BranchClaim::acquire(repo.context()?, "race")?;
        let started = std::time::Instant::now();
        let error = std::thread::scope(|scope| {
            scope
                .spawn(|| repo.add(&options))
                .join()
                .expect("the thread finishes")
        })
        .unwrap_err();
        assert!(
            matches!(
                error.refusal(),
                Some(Refusal::ClaimHeld { what: Claim::Branch(branch) }) if branch == "race"
            ),
            "{error}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        drop(claim);
        // Released, and nothing of the refused allocation holds it. Blocking:
        // a child forked by a parallel test holds the claim's file until it
        // execs, so a fail-fast acquire can lose that race.
        drop(BranchClaim::acquire_blocking(repo.context()?, "race")?);
        assert!(!branch_exists(repo.context()?, "race")?);
        Ok(())
    }

    #[test]
    fn two_threads_allocating_one_branch_create_one_worktree() -> Result<()> {
        use crate::worktree::error::{Claim, Refusal};
        let fixture = Fixture::new()?;
        let repo = &Repo::discover(&fixture.repo)?;
        let root = &fixture.root;
        let results: Vec<_> = std::thread::scope(|scope| {
            let threads: Vec<_> = ["a", "b"]
                .map(|name| {
                    scope.spawn(move || {
                        let checkout = Checkout::New(NewBranch::Named("race".into()));
                        repo.add(&options_at(checkout, root.join(name)))
                    })
                })
                .into();
            threads
                .into_iter()
                .map(|thread| thread.join().expect("the thread finishes"))
                .collect()
        });
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        let refused = results
            .iter()
            .find_map(|result| result.as_ref().err())
            .context("one refusal")?;
        // The loser either finds the claim held or, if the winner finished
        // first, the branch taken.
        assert!(
            matches!(
                refused.refusal(),
                Some(
                    Refusal::ClaimHeld {
                        what: Claim::Branch(_)
                    } | Refusal::BranchExists { .. }
                )
            ),
            "{refused}"
        );
        let on_branch = list_worktrees(repo.context()?)?
            .into_iter()
            .filter(|entry| entry.branch.as_deref() == Some("refs/heads/race"))
            .count();
        assert_eq!(on_branch, 1);
        Ok(())
    }

    #[test]
    fn destination_and_branch_refusals_are_typed() -> Result<()> {
        use crate::worktree::error::{refusal_of, Refusal};
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let refused = |result: Result<()>| {
            let error = result.unwrap_err();
            format!("{:?}", refusal_of(&error))
        };

        let occupied = fixture.root.join("occupied");
        fs::create_dir_all(&occupied)?;
        fs::write(occupied.join("work.txt"), "someone's")?;
        assert_eq!(
            refused(refuse_occupied(&repo, &occupied)),
            format!("{:?}", Some(&Refusal::Occupied { path: occupied }))
        );

        let base = resolve_commit(&repo, "HEAD")?;
        let at = fixture.root.join("taken");
        add_git_worktree(&repo, "taken", &at, &base, WorktreeKind::NewBranch, &[])?;
        let taken = || "taken".to_owned();
        assert_eq!(
            refused(validate_new_branch(&repo, "taken")),
            format!("{:?}", Some(&Refusal::BranchExists { branch: taken() }))
        );
        assert_eq!(
            refused(validate_existing_branch(&repo, "absent")),
            format!(
                "{:?}",
                Some(&Refusal::BranchMissing {
                    branch: "absent".to_owned()
                })
            )
        );
        assert_eq!(
            refused(validate_existing_branch(&repo, "taken")),
            format!(
                "{:?}",
                Some(&Refusal::BranchCheckedOut {
                    branch: taken(),
                    at: at.canonicalize()?
                })
            )
        );
        Ok(())
    }

    #[test]
    fn worktree_paths_with_spaces_are_supported() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let target = fixture.root.join("path with spaces");
        add_git_worktree(
            &repo,
            "spaces",
            &target,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        ensure_clean(&target)?;
        assert_eq!(fs::read_to_string(target.join("file.txt"))?, "content\n");
        Ok(())
    }

    /// gc and prune judge an unlocked worktree by its markers, so they must all be
    /// written while the allocation lock holds: `create_worktree` returns with
    /// both in place, and its callers release the lock only afterwards.
    #[test]
    fn create_worktree_writes_its_markers_before_releasing_the_lock() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let mut args = options_at(
            Checkout::New(NewBranch::Named("agent/marked".to_owned())),
            fixture.root.join("marked"),
        );
        args.ephemeral = true;
        let created = create_worktree(&repo, &args, None)?;
        let admin = overlay::admin_dir(&repo, &created.target).context("admin dir")?;
        assert!(admin.join("simgit-ephemeral").is_file());
        assert!(admin.join("simgit-mode").is_file());
        assert_eq!(
            fs::read_to_string(admin.join("locked"))?.trim_end(),
            allocation_lock_reason()
        );
        release_allocation_lock(&repo, &created.target)?;
        Ok(())
    }

    #[test]
    fn native_worktree_fallback_is_clean_and_registered() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let target = fixture.root.join("fallback");
        let base = resolve_commit(&repo, "HEAD")?;
        add_git_worktree(
            &repo,
            "fallback-test",
            &target,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        ensure_clean(&target)?;
        let listed = git_output_common(&repo, ["worktree", "list", "--porcelain"])?;
        assert!(String::from_utf8_lossy(&listed.stdout).contains(target.to_string_lossy().as_ref()));
        Ok(())
    }

    #[test]
    fn cow_worktree_is_clean_when_filesystem_supports_clones() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        if !cow::clone_supported(&repo.common_git_dir, &fixture.root)? {
            return Ok(());
        }
        let target = fixture.root.join("cow");
        let base = resolve_commit(&repo, "HEAD")?;
        add_cow_worktree(
            &repo,
            "cow-test",
            &target,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        ensure_clean(&target)?;
        assert_eq!(fs::read_to_string(target.join("file.txt"))?, "content\n");
        assert_eq!(
            fs::read_to_string(target.join("archive-excluded.txt"))?,
            "still part of a checkout\n"
        );
        assert_eq!(
            fs::read_to_string(target.join("filtered.txt"))?,
            "smudged:content\n"
        );
        #[cfg(unix)]
        assert!(fs::symlink_metadata(target.join("file-link"))?
            .file_type()
            .is_symlink());
        Ok(())
    }

    #[test]
    fn create_worktree_accepts_a_claim_its_caller_holds() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let claim = BranchClaim::acquire(&repo, "held/branch")?;
        let args = options_at(
            Checkout::New(NewBranch::Named("held/branch".to_owned())),
            fixture.root.join("held"),
        );
        let created = create_worktree(&repo, &args, Some(claim))?;
        assert_eq!(created.branch.as_deref(), Some("held/branch"));
        Ok(())
    }

    #[test]
    fn root_clone_failure_restores_empty_worktree_before_fallback() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        if !cow::ROOT_CLONE || !cow::clone_supported(&repo.common_git_dir, &fixture.root)? {
            return Ok(());
        }
        let base = resolve_commit(&repo, "HEAD")?;
        let baseline = cow::ensure_baseline(&repo, &base)?.tree;
        let published = cow::baseline_index(&baseline).context("baseline publishes an index")?;
        fs::write(published, b"corrupt index")?;

        let target = fixture.root.join("root-fallback");
        register_worktree(
            &repo,
            "root-fallback",
            &target,
            &base,
            WorktreeKind::NewBranch,
        )?;
        populate_cow_worktree(&target, &baseline)?;

        ensure_clean(&target)?;
        assert_eq!(fs::read_to_string(target.join("file.txt"))?, "content\n");
        assert!(target.join(".git").is_file());
        Ok(())
    }

    #[test]
    fn per_file_adopted_stat_data_matches_git_refresh() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        if !cow::clone_supported(&repo.common_git_dir, &fixture.root)? {
            return Ok(());
        }
        let base = resolve_commit(&repo, "HEAD")?;
        let baseline = cow::ensure_baseline(&repo, &base)?.tree;
        let target = fixture.root.join("per-file-index");
        register_worktree(
            &repo,
            "per-file-index",
            &target,
            &base,
            WorktreeKind::NewBranch,
        )?;
        populate_by_file(&target, &baseline)?;

        let git_dir = PathBuf::from(git_path_output(
            &target,
            ["rev-parse", "--absolute-git-dir"],
        )?);
        let installed = git_dir.join("index");
        let adopted = fixture.root.join("per-file-adopted.index");
        fs::copy(&installed, &adopted)?;
        let refreshed = fixture.root.join("per-file-refreshed.index");
        fs::copy(&installed, &refreshed)?;
        let mut refresh = Command::new("git");
        refresh
            .env("GIT_INDEX_FILE", &refreshed)
            .arg(format!("--git-dir={}", repo.common_git_dir.display()))
            .arg(format!("--work-tree={}", target.display()))
            .args(["update-index", "--really-refresh"]);
        run_command(&mut refresh, "git update-index --really-refresh")?;

        assert_eq!(
            fs::read(&adopted)?,
            fs::read(&refreshed)?,
            "per-file stat adoption differs from Git's own refresh"
        );
        Ok(())
    }

    #[test]
    fn per_file_population_is_clean_and_preserves_file_kinds() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        if !cow::clone_supported(&repo.common_git_dir, &fixture.root)? {
            return Ok(());
        }
        let base = resolve_commit(&repo, "HEAD")?;
        let baseline = cow::ensure_baseline(&repo, &base)?.tree;
        let target = fixture.root.join("per-file");
        register_worktree(&repo, "per-file", &target, &base, WorktreeKind::NewBranch)?;
        populate_by_file(&target, &baseline)?;
        assert_eq!(fs::read_to_string(target.join("file.txt"))?, "content\n");
        assert_eq!(
            fs::read_to_string(target.join("filtered.txt"))?,
            "smudged:content\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(fs::symlink_metadata(target.join("file-link"))?
                .file_type()
                .is_symlink());
            let mode = fs::metadata(target.join("tool.sh"))?.permissions().mode();
            assert_ne!(
                mode & 0o100,
                0,
                "executable bit must survive the per-file clone"
            );
        }
        Ok(())
    }

    /// Baseline caches published before the stat-refreshed index existed must
    /// still populate correctly through the `read-tree` fallback.
    #[test]
    fn per_file_population_survives_a_baseline_without_published_index() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        if !cow::clone_supported(&repo.common_git_dir, &fixture.root)? {
            return Ok(());
        }
        let base = resolve_commit(&repo, "HEAD")?;
        let baseline = cow::ensure_baseline(&repo, &base)?.tree;
        let published = cow::baseline_index(&baseline).context("baseline publishes an index")?;
        fs::remove_file(published)?;
        let target = fixture.root.join("pre-index");
        register_worktree(&repo, "pre-index", &target, &base, WorktreeKind::NewBranch)?;
        populate_by_file(&target, &baseline)?;
        assert_eq!(fs::read_to_string(target.join("file.txt"))?, "content\n");
        Ok(())
    }

    #[test]
    fn cow_attachment_and_failed_population_preserve_existing_branch() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        if !cow::clone_supported(&repo.common_git_dir, &fixture.root)? {
            return Ok(());
        }
        let base = resolve_commit(&repo, "HEAD")?;
        run_command(
            git_common_command(&repo).args(["branch", "existing", &base]),
            "git",
        )?;
        let target = fixture.root.join("attached");
        add_cow_worktree(
            &repo,
            "existing",
            &target,
            &base,
            WorktreeKind::ExistingBranch,
            &[],
        )?;
        ensure_clean(&target)?;
        assert_eq!(resolve_commit(&discover_repo(&target)?, "HEAD")?, base);
        remove_worktree_force(&repo, &target)?;

        // Corrupt only the disposable fixture's baseline to force verification failure.
        let baseline = cow::ensure_baseline(&repo, &base)?.tree;
        fs::write(baseline.join("file.txt"), "incorrect baseline")?;
        assert!(add_cow_worktree(
            &repo,
            "existing",
            &target,
            &base,
            WorktreeKind::ExistingBranch,
            &[]
        )
        .is_err());
        assert!(!target.exists());
        assert_eq!(resolve_commit(&repo, "refs/heads/existing")?, base);
        Ok(())
    }
}
