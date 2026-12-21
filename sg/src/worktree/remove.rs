//! `remove` and teardown, including registrations whose directory is gone.

use super::error::{Error, Problem, Refusal, Refused, Step};
use super::locks::{ensure_unlocked, unfinished, unfinished_worktree, RegistryLock, WorktreeLock};
use super::maintenance::{delete_local_branch, drop_branch_if_reached};
use super::registry::{
    admin_head, git_at_admin, list_worktrees, lookup_target, lookup_worktree_target_in,
    registration_gone, short_branch, spec_is_path, worktree_dirty, AdminHead, TargetLookup,
    WorktreeEntry,
};
use super::repo::{
    default_worktree_path, git_common_command, git_failure, git_output_at, git_output_common,
    git_path_output, run_command, run_git_at, run_retrying_half_written_registration,
};
use super::{overlay, Repo, RepoContext};
use anyhow::{bail, Context, Result};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

/// Recheck dirty state at teardown so a command finishing during GC selection
/// cannot turn a previously clean workspace into silently discarded work.
pub(crate) fn teardown_worktree(
    repo: &RepoContext,
    target: &Path,
    discard_dirty: bool,
) -> Result<()> {
    let lock = ensure_unlocked(repo, target)?;
    // Every caller is covered, and a commit landing after the caller's own
    // check cannot turn a dirty worktree into a clean one that dangles it.
    refuse_unreached_head(repo, target)?;
    // An unpopulated worktree shows every file as deleted: never offer to
    // commit that.
    let dirty_refusal = || match unfinished(&lock) {
        true => unfinished_worktree(repo, target, Step::Remove),
        false => uncommitted_changes(repo, target),
    };
    if registration_gone(repo, target) {
        // Deleted by hand: only this registration is left to drop.
        {
            let _registry = RegistryLock::exclusive(repo)?;
            drop_gone_registration(repo, target, discard_dirty, None, Step::Remove)?;
        }
        prune_empty_worktree_dirs(repo, target);
        return Ok(());
    }
    // Report uncommitted work in simgit's own terms on every path: Git's
    // `worktree remove` only knows about --force, not about --commit.
    if !discard_dirty && worktree_dirty(target)? {
        return Err(dirty_refusal());
    }
    let result = if let Some(state) = overlay::state(repo, target) {
        let lock = WorktreeLock::acquire(repo, target)?;
        if !discard_dirty && worktree_dirty(target)? {
            return Err(dirty_refusal());
        }
        // Dropping the registration below would refuse this only after the
        // files are gone.
        if !discard_dirty && registration_holds_uncommitted(repo, target)? {
            let refusal = Refusal::RegistrationHoldsWork {
                path: target.to_path_buf(),
            };
            return Err(Refused::new(repo, refusal).into());
        }
        overlay::unmount(target)?;
        remove_dir_if_present(target)?;
        remove_dir_if_present(&state.overlay_dir)?;
        lock.release()?;
        let _registry = RegistryLock::exclusive(repo)?;
        drop_gone_registration(repo, target, discard_dirty, None, Step::Remove)
    } else if discard_dirty {
        remove_worktree_force(repo, target)
    } else {
        let mut command = git_common_command(repo);
        command.args(["worktree", "remove"]).arg(target);
        run_retrying_half_written_registration(&mut command, "git worktree remove")
    };
    if result.is_ok() {
        prune_empty_worktree_dirs(repo, target);
    }
    result
}

/// The refusal of a worktree with uncommitted changes, naming its branch.
fn uncommitted_changes(repo: &RepoContext, target: &Path) -> anyhow::Error {
    let branch = list_worktrees(repo)
        .ok()
        .and_then(|entries| entries.into_iter().find(|entry| entry.path == target))
        .and_then(|entry| entry.branch)
        .or_else(|| overlay::branch(repo, target));
    let refusal = Refusal::Dirty {
        path: target.to_path_buf(),
        branch,
    };
    Refused::new(repo, refusal).into()
}

/// Drop the registration of a worktree whose directory is gone, and only that
/// one; the caller holds the exclusive registry lock. The directory is checked
/// again last, since Git would delete one that reappeared if it is clean. Git
/// refuses a registration that was locked meanwhile. A refusal of what the
/// registration holds names `branch` and `step` for the way to discard it.
fn drop_gone_registration(
    repo: &RepoContext,
    target: &Path,
    discard_dirty: bool,
    branch: Option<String>,
    step: Step,
) -> Result<()> {
    let holds = !discard_dirty
        && registration_holds_uncommitted(repo, target).with_context(|| {
            format!(
                "cannot tell whether the registration of {} holds work",
                target.display()
            )
        })?;
    if holds {
        let refusal = Refusal::DeletedRegistrationHoldsWork {
            path: target.to_path_buf(),
            admin: overlay::admin_dir(repo, target).unwrap_or_default(),
            branch,
        };
        return Err(Refused::new(repo, refusal).at(step).into());
    }
    if !matches!(target.try_exists(), Ok(false)) {
        bail!(
            "{} reappeared while its registration was being dropped; run the command again",
            target.display()
        );
    }
    let mut command = git_common_command(repo);
    command.args(["worktree", "remove"]).arg(target);
    run_command(&mut command, "drop the registration of a deleted worktree")
}

/// Drop the registration of a worktree deleted by hand, so that it can be
/// allocated again, with `remove`'s refusals of whatever that would lose: a
/// lock, a detached HEAD no ref reaches, or work the registration holds, each
/// refused for `step`: the removal of the worktree, or recreating it.
pub(crate) fn drop_deleted_registration(
    repo: &RepoContext,
    entry: &WorktreeEntry,
    step: Step,
) -> Result<()> {
    ensure_unlocked(repo, &entry.path)?;
    if entry.branch.is_none() {
        refuse_unreached_entry(repo, entry, step)?;
    }
    let branch = entry
        .branch
        .as_deref()
        .map(|reference| short_branch(reference).to_owned());
    let _registry = RegistryLock::exclusive(repo)?;
    drop_gone_registration(repo, &entry.path, false, branch, step)
}

/// What a deleted worktree's registration records that reattaching keeps:
/// whether it is ephemeral, and its cone-mode sparse directories (read only
/// when `sparse` is true). An entry whose settings cannot be read is an error.
pub(crate) fn deleted_worktree_settings(
    repo: &RepoContext,
    entry: &WorktreeEntry,
    sparse: bool,
) -> Result<(bool, Vec<String>)> {
    let target = &entry.path;
    let admin = overlay::admin_dir(repo, target)
        .with_context(|| format!("cannot find the registration of {}", target.display()))?;
    let marker = admin.join("simgit-ephemeral");
    let ephemeral = marker
        .try_exists()
        .with_context(|| format!("check {}", marker.display()))?;
    if !sparse {
        return Ok((ephemeral, Vec::new()));
    }
    let unreadable = || format!("cannot read the sparse checkout of {}", target.display());
    let config = git_at_admin(
        repo,
        &admin,
        &["config", "--get-regexp", "^core\\.sparsecheckout"],
    )?;
    let settings = match config.status.code() {
        Some(0) => String::from_utf8(config.stdout).with_context(unreadable)?,
        Some(1) => String::new(),
        _ => return Err(git_failure("git config", &config)).with_context(unreadable),
    };
    let set = |key: &str| settings.lines().any(|line| line == format!("{key} true"));
    if !set("core.sparsecheckout") {
        return Ok((ephemeral, Vec::new()));
    }
    let refused = |quoted| {
        let refusal = Refusal::SparseUnreadable {
            path: target.to_path_buf(),
            quoted,
        };
        Refused::new(repo, refusal)
    };
    if !set("core.sparsecheckoutcone") {
        return Err(refused(false).into());
    }
    let list = git_at_admin(repo, &admin, &["sparse-checkout", "list"])?;
    if !list.status.success() {
        return Err(git_failure("git sparse-checkout list", &list)).with_context(unreadable);
    }
    let directories: Vec<String> = String::from_utf8(list.stdout)
        .with_context(unreadable)?
        .lines()
        .map(str::to_owned)
        .collect();
    // Git quotes a name it cannot print plainly; never guess at its unquoting.
    if directories.iter().any(|dir| dir.starts_with('"')) {
        return Err(refused(true).into());
    }
    Ok((ephemeral, directories))
}

/// Whether a worktree's registration holds uncommitted work of its own: an
/// operation in progress, submodule repositories, per-worktree refs, or an
/// index that differs from HEAD. It reads only the registration, so it answers
/// for a worktree whose directory is gone.
pub(super) fn registration_holds_uncommitted(repo: &RepoContext, worktree: &Path) -> Result<bool> {
    let admin = overlay::admin_dir(repo, worktree)
        .with_context(|| format!("cannot find the registration of {}", worktree.display()))?;
    admin_holds_uncommitted(repo, &admin)
}

/// `registration_holds_uncommitted` for the admin dir `admin`.
pub(super) fn admin_holds_uncommitted(repo: &RepoContext, admin: &Path) -> Result<bool> {
    const IN_PROGRESS: [&str; 6] = [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
    ];
    // An entry that cannot be checked is not known to be absent.
    let present = |name: &str| {
        let path = admin.join(name);
        path.try_exists()
            .with_context(|| format!("check {}", path.display()))
    };
    for name in IN_PROGRESS {
        if present(name)? {
            return Ok(true);
        }
    }
    // The worktree's submodule repositories live here, and may hold the only
    // copy of a commit.
    if holds_a_file(&admin.join("modules"))? {
        return Ok(true);
    }
    let git = |args: &[&str]| git_at_admin(repo, admin, args);
    // So do its own refs, which may be all that reaches a commit. Git lists
    // them, since under reftable they are not files of their own.
    let refs = git(&[
        "for-each-ref",
        "--count=1",
        "--format=%(refname)",
        "refs/worktree/",
        "refs/bisect/",
        "refs/rewritten/",
    ])?;
    if !refs.status.success() {
        return Err(git_failure("git for-each-ref", &refs));
    }
    if !refs.stdout.is_empty() {
        return Ok(true);
    }
    // Nothing was ever staged without an index.
    if !present("index")? {
        return Ok(false);
    }
    let head = git(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])?;
    match head.status.code() {
        Some(0) => {
            let head = String::from_utf8(head.stdout)?;
            let diff = git(&["diff-index", "--cached", "--quiet", head.trim()])?;
            match diff.status.code() {
                Some(0) => Ok(false),
                Some(1) => Ok(true),
                _ => Err(git_failure("git diff-index --cached", &diff)),
            }
        }
        // An unborn HEAD has no commit to compare with: any entry is staged.
        Some(1) => {
            let files = git(&["ls-files", "-z"])?;
            if !files.status.success() {
                return Err(git_failure("git ls-files", &files));
            }
            Ok(!files.stdout.is_empty())
        }
        _ => Err(git_failure("git rev-parse HEAD", &head)),
    }
}

/// Whether `dir` holds a file at any depth. A missing `dir` holds none; one
/// that cannot be read is an error, never an answer.
fn holds_a_file(dir: &Path) -> Result<bool> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("read {}", dir.display())),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("read {}", dir.display()))?;
        let file_type = entry
            .file_type()
            .with_context(|| format!("check {}", entry.path().display()))?;
        if !file_type.is_dir() || holds_a_file(&entry.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Drop the `.simgit/<repo>` scaffolding once its last worktree is gone, so
/// removing every worktree leaves no empty directories beside the repository.
/// Only empty directories are removed, and only up to the `.simgit` root.
fn prune_empty_worktree_dirs(repo: &RepoContext, target: &Path) {
    if std::env::var_os("SIMGIT_WORKTREE_ROOT").is_some() {
        // A directory the user chose is theirs to keep, empty or not.
        return;
    }
    let Some(root) = default_worktree_path(repo, "unused")
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
    else {
        return;
    };
    if target.parent() != Some(root.as_path())
        || !root
            .ancestors()
            .any(|dir| dir.file_name() == Some(OsStr::new(".simgit")))
    {
        return;
    }
    // Up to and including `.simgit`, stopping at the first that is not empty.
    for dir in root.ancestors() {
        if fs::remove_dir(dir).is_err() || dir.file_name() == Some(OsStr::new(".simgit")) {
            break;
        }
    }
}

fn remove_dir_if_present(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}

pub(crate) fn remove_file_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}

/// Which worktree `Repo::remove` removes.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Target {
    /// The worktree at this absolute path.
    Path(PathBuf),
    /// The worktree this branch is checked out in.
    Branch(String),
}

/// Whether `Repo::remove` deletes the worktree's branch too.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum BranchDeletion {
    /// When Git counts it merged, as `git branch -d` does; otherwise refused.
    Merged,
    /// When no commit on it would be lost, every one reached from another
    /// ref; otherwise the branch is kept, which is no error.
    NoCommitLost,
    /// Whatever it holds. Destructive: commits no other ref reaches are lost.
    Unmerged,
}

/// How to remove a worktree; the default commits nothing, discards nothing
/// and keeps the branch.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct RemoveOptions {
    /// Commit everything in the worktree first, with this message.
    pub commit: Option<String>,
    /// Discard uncommitted changes instead of refusing. Destructive.
    pub discard_dirty: bool,
    pub delete_branch: Option<BranchDeletion>,
}

/// What `Repo::remove` did.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Removed {
    /// The worktree, symlinks resolved; `None` when the target named none.
    pub path: Option<PathBuf>,
    /// Nothing was left to remove: the target named no worktree, or its
    /// directory was gone or empty.
    pub already_absent: bool,
    /// The commit `RemoveOptions::commit` made.
    pub commit: Option<String>,
    /// A commit was asked for, and there was nothing to commit.
    pub nothing_to_commit: bool,
    pub branch_deleted: bool,
}

impl Repo {
    /// Remove a worktree. A target already gone is no error: `Removed` says so.
    pub fn remove(
        &self,
        target: &Target,
        options: &RemoveOptions,
    ) -> crate::worktree::Result<Removed> {
        (|| {
            let repo = self.context();
            if let Target::Path(path) = target {
                if !path.is_absolute() {
                    bail!("the worktree path must be absolute: {}", path.display());
                }
            }
            // One listing serves the lookup and the entry: each reads every
            // registration.
            let entries = list_worktrees(repo)?;
            let lookup = lookup_target(repo, &entries, target);
            let branch = match target {
                Target::Branch(branch) => Some(branch.as_str()),
                Target::Path(_) => None,
            };
            remove_resolved(repo, entries, lookup, branch, options)
        })()
        .map_err(Error::new)
    }
}

/// `remove` for the CLI's reference: a path relative to where it runs, else a
/// branch, or (`None`) the worktree it runs in.
pub(crate) fn remove_reference(
    repo: &Repo,
    reference: Option<&str>,
    options: &RemoveOptions,
) -> Result<Removed> {
    let repo = repo.context();
    let entries = list_worktrees(repo)?;
    let lookup = lookup_worktree_target_in(repo, &entries, reference)?;
    // A path that is gone names no branch; a name that is not a path may.
    let branch = reference.filter(|reference| !spec_is_path(reference));
    remove_resolved(repo, entries, lookup, branch, options)
}

/// Remove what `lookup` found among `entries`. `branch` is the branch an
/// absent target names, for deleting it all the same.
fn remove_resolved(
    repo: &RepoContext,
    entries: Vec<WorktreeEntry>,
    lookup: TargetLookup,
    branch: Option<&str>,
    options: &RemoveOptions,
) -> Result<Removed> {
    let (target, gone) = match lookup {
        TargetLookup::Found(path) => (path, false),
        // Deleted by hand: only the registration is left, and it still names
        // the branch for --delete-branch.
        TargetLookup::Gone(path) => (path, true),
        // Removing what is already gone is the state the caller asked for. An
        // agent that crashed mid-cleanup, or handed the same cleanup token
        // back twice, must not have to tell the two cases apart.
        TargetLookup::Absent(spec) => return remove_absent(repo, &spec, branch, options),
        // A directory that is no longer registered is not a worktree, however
        // much it looks like one: finishing that teardown is its own path.
        TargetLookup::Stray(path) => return remove_stray(repo, &path, options),
    };
    let entry = entries.into_iter().find(|entry| entry.path == target);
    // Git cannot remove the main worktree, so refuse before --commit commits
    // the user's files in it and teardown then fails. First, so a main entry
    // with no lock to find (a bare repository) is still named as such.
    if entry.as_ref().is_some_and(|entry| entry.is_main) {
        let refusal = Refusal::MainCheckout { path: target };
        return Err(Refused::new(repo, refusal).into());
    }
    let lock = ensure_unlocked(repo, &target)?;
    let committing = options.commit.as_deref().filter(|_| !gone);
    // Committing an unpopulated worktree would record every file as deleted.
    if committing.is_some() && unfinished(&lock) {
        return Err(unfinished_worktree(repo, &target, Step::Remove));
    }
    let branch = entry
        .and_then(|entry| entry.branch)
        .or_else(|| overlay::branch(repo, &target));
    // Fail before anything is torn down: a detached worktree has no branch to
    // delete, and silently reporting success would hide the mistake.
    if options.delete_branch.is_some() && branch.is_none() {
        let refusal = Refusal::Detached { path: target };
        return Err(Refused::new(repo, refusal).into());
    }
    // Before committing; teardown rechecks in case a commit lands between
    // here and there.
    refuse_unreached_head(repo, &target)?;
    // A detached worktree's commit would be reached by no ref, so teardown
    // would refuse it, after the commit, on every retry.
    if committing.is_some() && branch.is_none() && worktree_dirty(&target)? {
        return Err(Refused::new(repo, Refusal::DetachedCommit { path: target }).into());
    }
    // A commit that succeeded is never rolled back when a later step fails: it
    // is the work the caller asked to keep, and an "atomic" remove that
    // un-commits it would trade a visible seam for destroyed work. The failure
    // says so instead.
    let mut commit = None;
    let mut nothing_to_commit = false;
    // A deleted worktree holds nothing left to commit.
    if let Some(message) = committing {
        run_git_at(&target, ["add", "-A"]).context("stage worktree changes")?;
        let diff = git_output_at(&target, ["diff", "--cached", "--quiet"])?;
        match diff.status.code() {
            Some(0) => nothing_to_commit = true,
            Some(1) => {
                run_git_at(&target, ["commit", "-m", message])
                    .context("commit worktree changes")?;
                commit = Some(git_path_output(&target, ["rev-parse", "HEAD"])?);
            }
            _ => return Err(git_failure("git diff --cached --quiet", &diff)),
        }
    }

    teardown_worktree(repo, &target, options.discard_dirty)
        .map_err(|error| annotate_commit_kept(error, commit.as_deref(), branch.as_deref()))?;

    let branch_deleted = match (options.delete_branch, branch) {
        (Some(deletion), Some(reference)) => {
            delete_branch(repo, &reference, deletion).map_err(|cause| {
                // The worktree is gone by now, so a retry by path can no
                // longer name this branch.
                let branch = short_branch(&reference).to_owned();
                anyhow::Error::from(Problem::BranchKept { branch, cause })
            })?
        }
        _ => false,
    };
    Ok(Removed {
        path: Some(target),
        already_absent: gone,
        commit,
        nothing_to_commit,
        branch_deleted,
    })
}

/// Delete the branch `reference` as `deletion` allows; whether it went.
fn delete_branch(repo: &RepoContext, reference: &str, deletion: BranchDeletion) -> Result<bool> {
    match deletion {
        BranchDeletion::Merged => delete_local_branch(repo, reference, false).map(|()| true),
        BranchDeletion::Unmerged => delete_local_branch(repo, reference, true).map(|()| true),
        BranchDeletion::NoCommitLost => drop_branch_if_reached(repo, short_branch(reference)),
    }
}

/// Report a target `spec` that names no worktree, and still delete `branch`
/// on request — the ref outliving its checkout is exactly the leftover branch
/// deletion exists to clean up.
fn remove_absent(
    repo: &RepoContext,
    spec: &str,
    branch: Option<&str>,
    options: &RemoveOptions,
) -> Result<Removed> {
    let mut branch_deleted = false;
    if let Some(deletion) = options.delete_branch {
        // A path that is gone names no branch: the registration that mapped
        // one to the other went with it. Reporting `branch_deleted: false`
        // here reads as "there was nothing to delete", which is a guess.
        let Some(branch) = branch else {
            bail!(
                "cannot infer a branch from an already-removed path; pass the branch name\n\
                 {spec} no longer exists, so nothing records which branch it held"
            );
        };
        // `show-ref --verify` failing means the ref is gone too, and then
        // nothing of this workspace is left to delete.
        let reference = format!("refs/heads/{branch}");
        let exists = git_output_common(repo, ["show-ref", "--verify", "--quiet", &reference])?;
        if exists.status.success() {
            branch_deleted = delete_branch(repo, &reference, deletion)?;
        }
    }
    Ok(Removed {
        path: None,
        already_absent: true,
        commit: None,
        nothing_to_commit: false,
        branch_deleted,
    })
}

/// Finish a teardown Git left half-done.
///
/// `git worktree remove` can delete a worktree's contents and its registration
/// and still fail to unlink the directory itself — a read-only parent is
/// enough. What survives is an empty directory that is no longer a worktree,
/// and a retried cleanup has to converge on it instead of asking Git about a
/// checkout Git has already forgotten.
fn remove_stray(repo: &RepoContext, path: &Path, options: &RemoveOptions) -> Result<Removed> {
    if options.delete_branch.is_some() {
        bail!(
            "cannot infer a branch from a path that is no longer a worktree; pass the branch name\n\
             {} is not registered, so nothing records which branch it held",
            path.display()
        );
    }
    // Emptiness is the whole safety argument for deleting this at all.
    if !is_empty_dir(path)? {
        let refusal = Refusal::NotAWorktree {
            path: path.to_path_buf(),
        };
        return Err(Refused::new(repo, refusal).into());
    }
    // Best effort: whatever stopped Git from unlinking this directory stops
    // simgit too, and the worktree the caller asked about is gone either way.
    let _ = fs::remove_dir(path);
    Ok(Removed {
        path: Some(path.to_path_buf()),
        already_absent: true,
        commit: None,
        nothing_to_commit: false,
        branch_deleted: false,
    })
}

fn is_empty_dir(path: &Path) -> Result<bool> {
    let mut entries = fs::read_dir(path).with_context(|| format!("read {}", path.display()))?;
    Ok(entries.next().is_none())
}

/// Name the commit a partially completed `remove --commit` already created.
///
/// A `--json` failure emits no JSON, so this diagnostic is the only place the
/// fact can be said — and without it "removing the worktree failed" is
/// indistinguishable from a failure that committed nothing, which is exactly
/// the ambiguity that makes a script afraid to retry.
fn annotate_commit_kept(
    error: anyhow::Error,
    commit: Option<&str>,
    branch: Option<&str>,
) -> anyhow::Error {
    let Some(commit) = commit else {
        return error;
    };
    let short = commit.get(..12).unwrap_or(commit);
    let location = match branch {
        Some(reference) => format!(" on {}", short_branch(reference)),
        None => String::new(),
    };
    error.context(format!(
        "the worktree was not removed, but its changes are committed as {short}{location}; \
         that commit is kept, and repeating this remove will not create a second one"
    ))
}

/// Refuse to tear down a detached worktree whose HEAD commit no ref reaches.
/// The HEAD comes from the registry, never from the worktree's own gitfile: a
/// missing gitfile makes git walk up and measure the main checkout instead.
fn refuse_unreached_head(repo: &RepoContext, target: &Path) -> Result<()> {
    // Read this one registration's HEAD rather than listing every worktree:
    // gc runs this once per worktree it reaps.
    let admin = overlay::admin_dir(repo, target)
        .with_context(|| format!("{} is not a registered worktree", target.display()))?;
    let head = match admin_head(repo, &admin).with_context(|| {
        format!(
            "cannot tell whether {} holds unreached commits",
            target.display()
        )
    })? {
        AdminHead::Branch(_) => return Ok(()),
        AdminHead::Detached(head) => head,
    };
    let entry = WorktreeEntry {
        path: target.to_path_buf(),
        head: Some(head),
        branch: None,
        is_main: false,
    };
    refuse_unreached_entry(repo, &entry, Step::Remove)
}

/// `refuse_unreached_head` for a detached `entry` already read from the
/// registry, refused for `step`.
fn refuse_unreached_entry(repo: &RepoContext, entry: &WorktreeEntry, step: Step) -> Result<()> {
    let target = &entry.path;
    let head = entry.head.as_deref();
    let unreached = head_unreached(repo, head).with_context(|| {
        format!(
            "cannot tell whether {} holds unreached commits",
            target.display()
        )
    })?;
    if unreached {
        let refusal = Refusal::UnreachedCommits {
            path: target.clone(),
            head: head.map(str::to_owned),
            gitfile: matches!(target.join(".git").try_exists(), Ok(true)),
            main_checkout: repo.main_worktree.clone(),
        };
        return Err(Refused::new(repo, refusal).at(step).into());
    }
    Ok(())
}

/// True when the registered HEAD commit is reached by no ref and by no other
/// worktree's HEAD: removing the worktree would leave its commits dangling.
/// A missing HEAD or a git failure is an error, never an answer, so it cannot
/// lead to deletion.
pub(super) fn head_unreached(repo: &RepoContext, head: Option<&str>) -> Result<bool> {
    let head = head.context("the registry records no HEAD for the worktree")?;
    // --single-worktree limits --all to the main checkout's HEAD, so this
    // worktree's own detached HEAD does not count as a ref reaching itself.
    let output = git_output_common(
        repo,
        [
            "rev-list",
            "-n1",
            "--single-worktree",
            head,
            "--not",
            "--all",
        ],
    )?;
    if !output.status.success() {
        return Err(git_failure("git rev-list --not --all", &output));
    }
    Ok(!output.stdout.is_empty())
}

pub(super) fn remove_worktree_force(repo: &RepoContext, target: &Path) -> Result<()> {
    let mut command = git_common_command(repo);
    command.args(["worktree", "remove", "--force"]).arg(target);
    run_retrying_half_written_registration(&mut command, "git worktree remove --force")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::add::WorktreeKind;
    use crate::worktree::error::{refusal_of, refused_of, Refusal, Step};
    use crate::worktree::registry::list_worktrees;
    use crate::worktree::repo::{discover_repo, resolve_commit, run_git_at};
    use crate::worktree::test_support::git;
    use crate::worktree::test_support::{
        add_git_worktree, branch_exists, resolve_commit_at, Fixture,
    };
    use crate::worktree::{AddOptions, Checkout, NewBranch};
    use anyhow::Result;
    use std::fs;

    fn new_branch(repo: &Repo, at: PathBuf, name: &str) -> Result<PathBuf> {
        let mut options = AddOptions::new(Checkout::New(NewBranch::Named(name.to_owned())));
        options.path = Some(at.join(name));
        Ok(repo.add(&options)?.path)
    }

    // Each commit its own: identical ones made in one second share a hash.
    fn commit_in(worktree: &Path) -> Result<()> {
        fs::write(
            worktree.join("work.txt"),
            worktree.as_os_str().as_encoded_bytes(),
        )?;
        run_git_at(worktree, ["add", "."])?;
        run_git_at(worktree, ["commit", "-q", "-m", "work"])
    }

    fn deleting(deletion: BranchDeletion) -> RemoveOptions {
        RemoveOptions {
            delete_branch: Some(deletion),
            ..RemoveOptions::default()
        }
    }

    #[test]
    fn remove_deletes_the_branch_as_each_mode_allows() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = Repo::discover(&fixture.repo)?;
        let context = repo.context();
        let root = || fixture.root.clone();

        // Merged: an untouched branch goes with its worktree.
        let path = new_branch(&repo, root(), "merged")?;
        let removed = repo.remove(
            &Target::Path(path.clone()),
            &deleting(BranchDeletion::Merged),
        )?;
        assert_eq!(removed.path.as_deref(), Some(path.as_path()));
        assert!(removed.branch_deleted && !removed.already_absent);
        assert!(!path.exists());
        assert!(!branch_exists(context, "merged")?);

        // Merged refuses work Git does not count merged, once the worktree is gone.
        let path = new_branch(&repo, root(), "ahead")?;
        commit_in(&path)?;
        let error = repo
            .remove(
                &Target::Branch("ahead".into()),
                &deleting(BranchDeletion::Merged),
            )
            .unwrap_err();
        assert!(
            matches!(error.refusal(), Some(Refusal::Unmerged { branch }) if branch == "ahead"),
            "{error}"
        );
        assert!(!path.exists());
        assert!(branch_exists(context, "ahead")?);

        // NoCommitLost keeps a branch with work of its own, and that is no error,
        let path = new_branch(&repo, root(), "kept")?;
        commit_in(&path)?;
        let removed = repo.remove(
            &Target::Branch("kept".into()),
            &deleting(BranchDeletion::NoCommitLost),
        )?;
        assert!(!removed.branch_deleted);
        assert!(!path.exists());
        assert!(branch_exists(context, "kept")?);
        // but deletes one whose commits another ref holds.
        let path = new_branch(&repo, root(), "reached")?;
        commit_in(&path)?;
        git(&fixture.repo, ["branch", "holder", "reached"])?;
        let removed = repo.remove(&Target::Path(path), &deleting(BranchDeletion::NoCommitLost))?;
        assert!(removed.branch_deleted);
        assert!(!branch_exists(context, "reached")?);

        // Unmerged drops the work.
        let path = new_branch(&repo, root(), "dropped")?;
        commit_in(&path)?;
        let removed = repo.remove(&Target::Path(path), &deleting(BranchDeletion::Unmerged))?;
        assert!(removed.branch_deleted);
        assert!(!branch_exists(context, "dropped")?);
        Ok(())
    }

    #[test]
    fn remove_commits_first_and_names_the_commit_a_failed_teardown_keeps() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new()?;
        let repo = Repo::discover(&fixture.repo)?;
        let committing = RemoveOptions {
            commit: Some("keep the work".into()),
            ..RemoveOptions::default()
        };

        let clean = new_branch(&repo, fixture.root.clone(), "clean")?;
        let removed = repo.remove(&Target::Path(clean), &committing)?;
        assert!(removed.nothing_to_commit);
        assert_eq!(removed.commit, None);

        let parent = fixture.root.join("read-only");
        let path = new_branch(&repo, parent.clone(), "work")?;
        let base = resolve_commit(repo.context(), "refs/heads/work")?;
        fs::write(path.join("work.txt"), "result")?;
        // Git can empty the worktree but not unlink it from a read-only parent.
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o555))?;
        if fs::write(parent.join("probe"), "").is_ok() {
            eprintln!("skipped: root ignores directory permissions");
            return Ok(());
        }
        let result = repo.remove(&Target::Path(path), &committing);
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755))?;
        let error = result.unwrap_err();
        let tip = resolve_commit(repo.context(), "refs/heads/work")?;
        assert_ne!(tip, base);
        assert!(error.to_string().contains(&tip[..12]), "{error}");
        Ok(())
    }

    #[test]
    fn removing_what_is_already_gone_says_so() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = Repo::discover(&fixture.repo)?;
        let keep = RemoveOptions::default();

        let path = new_branch(&repo, fixture.root.clone(), "twice")?;
        assert!(
            !repo
                .remove(&Target::Path(path.clone()), &keep)?
                .already_absent
        );
        let again = repo.remove(&Target::Path(path), &keep)?;
        assert!(again.already_absent);
        assert_eq!(again.path, None);

        // A branch without a worktree is absent, and still deleted on request.
        let branch = repo.remove(
            &Target::Branch("twice".into()),
            &deleting(BranchDeletion::Merged),
        )?;
        assert!(branch.already_absent && branch.branch_deleted);
        assert_eq!(branch.path, None);

        // Deleted by hand: only the registration was left, and it goes.
        let gone = new_branch(&repo, fixture.root.clone(), "gone")?;
        fs::remove_dir_all(&gone)?;
        let removed = repo.remove(&Target::Path(gone.clone()), &keep)?;
        assert!(removed.already_absent);
        assert_eq!(removed.path, Some(gone.clone()));
        let entries = list_worktrees(repo.context())?;
        assert!(!entries.iter().any(|entry| entry.path == gone));

        let error = repo
            .remove(&Target::Path(PathBuf::from("relative")), &keep)
            .unwrap_err();
        assert!(error.to_string().contains("absolute"), "{error}");
        Ok(())
    }

    /// Teardown refuses uncommitted work as a typed refusal naming the branch,
    /// so a library caller can word its own way forward.
    #[test]
    fn teardown_refuses_uncommitted_work_as_a_typed_refusal() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let target = fixture.root.join("dirty");
        add_git_worktree(&repo, "dirty", &target, &base, WorktreeKind::NewBranch, &[])?;
        fs::write(target.join("work.txt"), "unsaved")?;
        let error = teardown_worktree(&repo, &target, false).unwrap_err();
        assert!(
            matches!(
                refusal_of(&error),
                Some(Refusal::Dirty { path, branch: Some(branch) })
                    if *path == target && branch == "refs/heads/dirty"
            ),
            "{error:?}"
        );
        let refused = refused_of(&error).expect("a refusal");
        assert_eq!(refused.main_checkout, repo.main_worktree);
        assert!(target.join("work.txt").is_file());
        Ok(())
    }

    /// Finishing an interrupted teardown is only safe because the residue is
    /// empty. A directory with files in it is somebody's data, whatever its name.
    #[test]
    fn stray_removal_clears_an_empty_shell_and_refuses_one_holding_files() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let args = RemoveOptions::default();

        let occupied = fixture.root.join("occupied");
        fs::create_dir_all(&occupied)?;
        fs::write(occupied.join("work.txt"), "unexplained")?;
        let refused = remove_stray(&repo, &occupied, &args).expect_err("files must not be deleted");
        assert!(
            matches!(
                refusal_of(&refused),
                Some(Refusal::NotAWorktree { path }) if *path == occupied
            ),
            "{refused:?}"
        );
        assert!(occupied.join("work.txt").is_file());

        let empty = fixture.root.join("empty");
        fs::create_dir_all(&empty)?;
        remove_stray(&repo, &empty, &args)?;
        assert!(!empty.exists());
        Ok(())
    }

    #[test]
    fn branch_deletion_refusals_are_typed() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let target = fixture.root.join("ahead");
        add_git_worktree(&repo, "ahead", &target, &base, WorktreeKind::NewBranch, &[])?;
        fs::write(target.join("agent.txt"), "result")?;
        run_git_at(&target, ["add", "."])?;
        run_git_at(&target, ["commit", "-q", "-m", "agent result"])?;
        teardown_worktree(&repo, &target, false)?;

        let error = delete_local_branch(&repo, "refs/heads/ahead", false).unwrap_err();
        assert!(
            matches!(
                refusal_of(&error),
                Some(Refusal::Unmerged { branch }) if branch == "ahead"
            ),
            "{error:?}"
        );
        assert!(branch_exists(&repo, "ahead")?);
        let error = delete_local_branch(&repo, "refs/heads/main", true).unwrap_err();
        assert!(
            matches!(
                refusal_of(&error),
                Some(Refusal::PrimaryBranch { branch }) if branch == "main"
            ),
            "{error:?}"
        );
        Ok(())
    }

    /// A commit that lands after the caller's own check must not slip through:
    /// teardown itself refuses a clean detached worktree whose HEAD no ref reaches.
    #[test]
    fn teardown_refuses_a_clean_detached_worktree_with_unreached_commits() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let detached = fixture.root.join("detached");
        add_git_worktree(&repo, "", &detached, &base, WorktreeKind::Detached, &[])?;
        teardown_worktree(&repo, &detached, false).expect("a fresh detached worktree is reached");

        add_git_worktree(&repo, "", &detached, &base, WorktreeKind::Detached, &[])?;
        fs::write(detached.join("agent.txt"), "result")?;
        run_git_at(&detached, ["add", "."])?;
        run_git_at(&detached, ["commit", "-q", "-m", "agent result"])?;
        let head = resolve_commit_at(&detached)?;

        for discard_dirty in [false, true] {
            let error = teardown_worktree(&repo, &detached, discard_dirty).unwrap_err();
            assert!(format!("{error:#}").contains("branch <name>"), "{error:#}");
            assert!(
                matches!(
                    refusal_of(&error),
                    Some(Refusal::UnreachedCommits { path, head: Some(at), gitfile: true, .. })
                        if *path == detached && *at == head
                ),
                "{error:?}"
            );
            assert_eq!(refused_of(&error).and_then(|r| r.step), Some(Step::Remove));
        }
        assert!(detached.is_dir());
        assert_eq!(resolve_commit_at(&detached)?, head);
        Ok(())
    }
}
