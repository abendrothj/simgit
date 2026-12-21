use super::error::{Refusal, Refused};
use super::fetch::remove_dead_fetch_refs;
use super::locks::remove_dead_pending;
use super::locks::{lock_present, lock_state, RegistryLock};
use super::registry::{
    admin_dirs, admin_head, admin_is_ephemeral, list_worktrees, registration_gone, worktree_dirty,
    worktree_idle, worktree_path_for_branch, AdminHead,
};
use super::remove::{
    admin_holds_uncommitted, head_unreached, registration_holds_uncommitted, teardown_worktree,
};
use super::repo::{
    canonical_path, git_common_command, git_failure, git_output_common,
    output_retrying_half_written_registration,
};
use super::{cow, overlay, BranchDeletion, Error, Repo, RepoContext};
use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// What [`Repo::prune`] drops besides stale registrations.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct PruneOptions {
    /// Also delete every cached baseline, including recently used and
    /// still-reachable ones. Fails, to be retried, while an allocation is
    /// using the cache.
    pub all: bool,
}

/// Which worktrees [`Repo::gc`] reaps. By default only ephemeral worktrees
/// that are clean, unlocked and idle for `older_than`, keeping their branches.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct GcOptions {
    /// Also reap persistent worktrees.
    pub include_persistent: bool,
    /// Only worktrees whose branch starts with this.
    pub prefix: Option<String>,
    /// Only worktrees idle at least this long. Zero makes every worktree due,
    /// including a clean one another process is about to start work in.
    pub older_than: Duration,
    /// Reap worktrees with uncommitted changes too, discarding them.
    /// Destructive.
    pub discard_dirty: bool,
    /// Delete each reaped worktree's branch: `Merged` keeps a branch that is
    /// not merged, `Unmerged` deletes it too (destructive). `NoCommitLost` is
    /// refused.
    pub delete_branches: Option<BranchDeletion>,
    /// Report what would be reaped, removing nothing.
    pub dry_run: bool,
}

impl GcOptions {
    /// Reap ephemeral worktrees idle at least `older_than`; the rest default
    /// to off.
    pub fn new(older_than: Duration) -> Self {
        Self {
            include_persistent: false,
            prefix: None,
            older_than,
            discard_dirty: false,
            delete_branches: None,
            dry_run: false,
        }
    }
}

/// Why `gc` left a worktree, or `prune` a stale registration, in place.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[non_exhaustive]
pub enum SkipReason {
    /// Not ephemeral, and persistent worktrees were not included.
    Persistent,
    /// Locked, by a simgit process or by Git.
    Locked,
    /// Used more recently than `older_than`.
    RecentlyActive,
    /// Detached at a commit no ref reaches, which removing it would lose.
    UnreachedCommits,
    /// Holds uncommitted work.
    Dirty,
    /// Its state could not be read, so nothing about it could be judged.
    StatusFailed,
    /// Removing it failed.
    RemoveFailed,
}

/// What [`Repo::gc`] did, or under `dry_run` would do.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct GcReport {
    pub reaped: Vec<PathBuf>,
    pub skipped: Vec<(PathBuf, SkipReason)>,
    /// Branches of reaped worktrees kept because they are not merged. Both
    /// branch lists stay empty under `dry_run`, which does not work out which
    /// branches deleting would take.
    pub retained_branches: Vec<String>,
    pub deleted_branches: Vec<String>,
}

/// What [`Repo::prune`] did.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct PruneReport {
    /// Registrations of worktrees deleted by hand, dropped. A corrupt one is
    /// named by its registration directory.
    pub pruned_registrations: Vec<PathBuf>,
    /// Stale registrations kept because they may hold work: `Dirty`,
    /// `UnreachedCommits`, or `StatusFailed` when that cannot be told.
    pub kept_registrations: Vec<(PathBuf, SkipReason)>,
    /// Cached baselines deleted, and those kept, by name.
    pub pruned_baselines: Vec<String>,
    pub retained_baselines: Vec<String>,
    pub retained_bytes: u64,
    /// An allocation was using the cache, so no baseline was deleted; prune
    /// again once it finishes.
    pub cache_busy: bool,
}

/// What [`Repo::repair`] found among overlay worktrees.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct RepairReport {
    /// Remounted.
    pub repaired: Vec<PathBuf>,
    /// Mounted already.
    pub healthy: Vec<PathBuf>,
    /// Could not be remounted, with why.
    pub failed: Vec<(PathBuf, String)>,
}

impl Repo {
    /// Reap idle worktrees; see [`GcOptions`]. Every worktree it leaves is in
    /// the report with the reason: a failed removal skips that worktree, and
    /// a branch it cannot delete is retained.
    pub fn gc(&self, options: &GcOptions) -> crate::worktree::Result<GcReport> {
        self.context()
            .and_then(|repo| run_gc(repo, options))
            .map_err(Error::new)
    }

    /// Drop the registrations of worktrees deleted by hand, when that loses
    /// nothing, and cached baselines unused for seven days or whose commit
    /// nothing reaches any more (with `all`, every one). A baseline an
    /// allocation is using is never deleted, and is not waited for.
    pub fn prune(&self, options: &PruneOptions) -> crate::worktree::Result<PruneReport> {
        (|| {
            let repo = self.context()?;
            let registrations = prune_git_worktrees(repo)?;
            remove_dead_pending(repo);
            cow::remove_dead_probes(&repo.common_git_dir);
            remove_dead_fetch_refs(repo);
            let baselines = prune_baseline_cache(repo, options.all, &|| overlay_lowers(repo))?;
            Ok(PruneReport {
                pruned_registrations: registrations.pruned,
                kept_registrations: registrations.kept,
                pruned_baselines: baselines.removed,
                retained_baselines: baselines.retained,
                retained_bytes: baselines.retained_bytes,
                cache_busy: baselines.cache_busy,
            })
        })()
        .map_err(Error::new)
    }

    /// Remount overlay worktrees whose mount is gone, as after a reboot. One
    /// that cannot be remounted is in the report, not an error.
    pub fn repair(&self) -> crate::worktree::Result<RepairReport> {
        let repo = self.context().map_err(Error::new)?;
        let mut report = RepairReport::default();
        for (worktree, _) in overlay::registrations(repo) {
            match overlay::repair(repo, &worktree) {
                Ok(true) => report.repaired.push(worktree),
                Ok(false) => report.healthy.push(worktree),
                Err(error) => report.failed.push((worktree, error.to_string())),
            }
        }
        Ok(report)
    }
}

/// What a registration prune did: the registrations it dropped, and the stale
/// ones it kept because they may hold work, each with gc's reason for it:
/// `Dirty`, `UnreachedCommits`, or `StatusFailed` when it cannot tell.
pub(super) struct RegistrationPrune {
    pub(super) pruned: Vec<PathBuf>,
    pub(super) kept: Vec<(PathBuf, SkipReason)>,
}

/// Drop stale registrations in one pass over Git's admin dirs, all under the
/// exclusive registry lock, so another simgit cannot change an answer in
/// between. Stale is decided from each entry's own files, as Git's prune does,
/// which also finds the corrupt ones `git worktree list` omits. Kept: a
/// directory still on disk or one that cannot be checked, a remountable
/// overlay, a locked entry, a detached HEAD no ref reaches, and staged work or
/// an operation in progress. A worktree is reported by its path, an entry
/// whose `gitdir` is corrupt by its admin dir.
pub(super) fn prune_git_worktrees(repo: &RepoContext) -> Result<RegistrationPrune> {
    let _registry = RegistryLock::exclusive(repo)?;
    let mut outcome = RegistrationPrune {
        pruned: Vec::new(),
        kept: Vec::new(),
    };
    let admins = match fs::read_dir(repo.common_git_dir.join("worktrees")) {
        Ok(admins) => admins,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(outcome),
        Err(error) => return Err(error).context("read the worktree registry"),
    };
    for admin in admins {
        let admin = admin.context("read the worktree registry")?.path();
        if !admin.is_dir() {
            continue;
        }
        let worktree = match registered_worktree(&admin) {
            Ok(Some(worktree)) => Some(worktree),
            // Missing or empty: the entry names no worktree at all.
            Ok(None) => None,
            Err(()) => {
                outcome.kept.push((admin, SkipReason::StatusFailed));
                continue;
            }
        };
        if let Some(worktree) = &worktree {
            match (worktree.join(".git").try_exists(), worktree.try_exists()) {
                // Live, or a directory whose gitfile alone is gone: its index
                // and Git state live in the registration.
                (Ok(true), _) | (_, Ok(true)) => continue,
                (Ok(false), Ok(false)) => {}
                _ => {
                    outcome
                        .kept
                        .push((worktree.clone(), SkipReason::StatusFailed));
                    continue;
                }
            }
        }
        let label = worktree.clone().unwrap_or_else(|| admin.clone());
        let locked = |admin: &Path| lock_present(&admin.join("locked"));
        if locked(&admin)
            || overlay::read_state(&admin).is_some_and(|state| state.overlay_dir.is_dir())
        {
            continue;
        }
        match head_safe_to_drop(repo, &admin) {
            Some(true) => {}
            Some(false) => {
                outcome.kept.push((label, SkipReason::UnreachedCommits));
                continue;
            }
            None => {
                outcome.kept.push((label, SkipReason::StatusFailed));
                continue;
            }
        }
        match admin_holds_uncommitted(repo, &admin) {
            Ok(false) => {}
            Ok(true) => {
                outcome.kept.push((label, SkipReason::Dirty));
                continue;
            }
            Err(_) => {
                outcome.kept.push((label, SkipReason::StatusFailed));
                continue;
            }
        }
        // Checked again last: a lock taken, or a directory back, meanwhile.
        let back = worktree
            .as_deref()
            .is_some_and(|worktree| !matches!(worktree.try_exists(), Ok(false)));
        if locked(&admin) || back {
            continue;
        }
        fs::remove_dir_all(&admin)
            .with_context(|| format!("remove the registration {}", admin.display()))?;
        outcome.pruned.push(label);
    }
    Ok(outcome)
}

/// The worktree an admin dir's `gitdir` file names: `Ok(None)` when the file
/// is missing or empty, `Err` when it cannot be read or names no directory to
/// check (`/`).
pub(super) fn registered_worktree(admin: &Path) -> std::result::Result<Option<PathBuf>, ()> {
    let gitdir = match fs::read_to_string(admin.join("gitdir")) {
        Ok(gitdir) => gitdir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    if gitdir.trim().is_empty() {
        return Ok(None);
    }
    match overlay::resolve_gitdir(admin, &gitdir).parent() {
        Some(worktree) => Ok(Some(worktree.to_path_buf())),
        None => Err(()),
    }
}

/// Whether the HEAD in `admin` loses no commit when its registration goes: a
/// branch keeps its commits, and a detached HEAD must be reached by some ref.
/// `None` when the HEAD cannot be judged.
fn head_safe_to_drop(repo: &RepoContext, admin: &Path) -> Option<bool> {
    match admin_head(repo, admin).ok()? {
        AdminHead::Branch(_) => Some(true),
        AdminHead::Detached(head) => head_unreached(repo, Some(&head))
            .ok()
            .map(|unreached| !unreached),
    }
}

/// The baselines mounted overlays use as their lower layer.
fn overlay_lowers(repo: &RepoContext) -> HashSet<PathBuf> {
    overlay::registrations(repo)
        .into_iter()
        .filter_map(|(_, state)| state.lower)
        .collect()
}

/// Prune the baseline cache, treating a baseline as live while a ref or a
/// worktree still reaches its commit. `protected` is read under the cache
/// lock; see `cow::prune_baselines`.
pub(super) fn prune_baseline_cache(
    repo: &RepoContext,
    all: bool,
    protected: &dyn Fn() -> HashSet<PathBuf>,
) -> Result<cow::PruneOutcome> {
    let reachable = |commit: &str| commit_reachable(repo, commit);
    cow::prune_baselines(&repo.common_git_dir, all, protected, &reachable)
}

/// Whether a ref or a detached worktree HEAD still reaches `commit`. One that
/// nothing reaches, or that Git has already collected, can only be reused by
/// naming its object id.
fn commit_reachable(repo: &RepoContext, commit: &str) -> Result<bool> {
    let spec = format!("{commit}^{{commit}}");
    let exists = git_output_common(repo, ["rev-parse", "--verify", "--quiet", &spec])?;
    match exists.status.code() {
        Some(0) => {}
        Some(1) => return Ok(false),
        _ => return Err(git_failure("git rev-parse --verify", &exists)),
    }
    // `--all` counts every ref and every worktree's HEAD, so one call answers
    // what a `merge-base` per detached worktree used to: `commit` is reached
    // exactly when nothing is left once those are subtracted. Reading every
    // HEAD meets the ones concurrent allocations are writing, so it retries.
    let mut command = git_common_command(repo);
    command.args(["rev-list", "-n1", commit, "--not", "--all"]);
    let unreached = output_retrying_half_written_registration(&mut command)?;
    if !unreached.status.success() {
        return Err(git_failure("git rev-list --not --all", &unreached));
    }
    Ok(unreached.stdout.is_empty())
}

/// Core reaping logic, separated from output for testability. Returns the
/// worktrees reaped (or that would be, under `--dry-run`) and those skipped.
pub(super) fn run_gc(repo: &RepoContext, args: &GcOptions) -> Result<GcReport> {
    // Refused before reaping anything.
    let force = match args.delete_branches {
        Some(BranchDeletion::NoCommitLost) => {
            bail!("gc deletes reaped branches when merged, or always; not by NoCommitLost")
        }
        deletion => deletion == Some(BranchDeletion::Unmerged),
    };
    let older_than = args.older_than;
    let mut reaped: Vec<PathBuf> = Vec::new();
    let mut skipped: Vec<(PathBuf, SkipReason)> = Vec::new();
    let mut retained_branches = Vec::new();
    let mut deleted_branches = Vec::new();
    let mut reaped_branches = Vec::new();

    // Each check below reads a file in the worktree's admin dir; find them all
    // in one pass rather than asking git once per worktree per check.
    let admins = admin_dirs(repo);
    for entry in list_worktrees(repo)? {
        if entry.is_main {
            continue;
        }
        let admin = admins
            .get(&canonical_path(&entry.path))
            .cloned()
            .or_else(|| overlay::admin_dir(repo, &entry.path));
        let branch = entry.branch.as_deref().unwrap_or("");
        let short = branch.strip_prefix("refs/heads/").unwrap_or(branch);
        if let Some(prefix) = &args.prefix {
            if !short.starts_with(prefix) {
                continue;
            }
        }
        if !args.include_persistent && !admin_is_ephemeral(admin.as_deref()) {
            skipped.push((entry.path.clone(), SkipReason::Persistent));
            continue;
        }
        let locked = match &admin {
            Some(admin) => Some(lock_present(&admin.join("locked"))),
            None => lock_state(repo, &entry.path),
        };
        match locked {
            Some(false) => {}
            Some(true) => {
                skipped.push((entry.path.clone(), SkipReason::Locked));
                continue;
            }
            // No lock found to rule out: nothing about it can be judged.
            None => {
                skipped.push((entry.path.clone(), SkipReason::StatusFailed));
                continue;
            }
        }
        if worktree_idle(admin.as_deref(), &entry.path) < older_than {
            // Say so: a user who just created and merged a workspace and then
            // followed the documented `gc --older-than 1h` otherwise sees no
            // mention of it at all.
            skipped.push((entry.path.clone(), SkipReason::RecentlyActive));
            continue;
        }
        // Commits only this worktree's HEAD holds would dangle; no flag allows it.
        if entry.branch.is_none() {
            match head_unreached(repo, entry.head.as_deref()) {
                Ok(true) => {
                    skipped.push((entry.path.clone(), SkipReason::UnreachedCommits));
                    continue;
                }
                Err(_) => {
                    skipped.push((entry.path.clone(), SkipReason::StatusFailed));
                    continue;
                }
                Ok(false) => {}
            }
        }
        if !args.discard_dirty {
            // A worktree deleted by hand keeps its uncommitted work in its
            // registration.
            let dirty = if registration_gone(repo, &entry.path) {
                registration_holds_uncommitted(repo, &entry.path)
            } else {
                worktree_dirty(&entry.path)
            };
            match dirty {
                Ok(true) => {
                    skipped.push((entry.path.clone(), SkipReason::Dirty));
                    continue;
                }
                Err(_) => {
                    skipped.push((entry.path.clone(), SkipReason::StatusFailed));
                    continue;
                }
                Ok(false) => {}
            }
        }
        if args.dry_run {
            reaped.push(entry.path);
            continue;
        }
        match teardown_worktree(repo, &entry.path, args.discard_dirty) {
            Ok(()) => {
                if args.delete_branches.is_some() && entry.branch.is_some() {
                    reaped_branches.push(short.to_owned());
                }
                reaped.push(entry.path)
            }
            Err(_) => skipped.push((entry.path, SkipReason::RemoveFailed)),
        }
    }
    if !reaped_branches.is_empty() {
        (deleted_branches, retained_branches) =
            delete_branches_together(repo, reaped_branches, force);
    }

    // No closing prune: gc drops only what it reaps, and everything it skipped
    // or never selected keeps its registration.
    Ok(GcReport {
        reaped,
        skipped,
        retained_branches,
        deleted_branches,
    })
}

/// Delete `branches` with as few `git branch` calls as possible, each of
/// which reads every registration, and sort them into deleted and kept,
/// never by parsing Git's messages. `main` and `master` are always kept;
/// without `force`, so is any branch Git refuses as not fully merged.
///
/// It never fails: gc calls it after the worktrees are gone, and its report is
/// the only record of them. A branch it cannot confirm deleted counts as kept.
fn delete_branches_together(
    repo: &RepoContext,
    branches: Vec<String>,
    force: bool,
) -> (Vec<String>, Vec<String>) {
    let (mut retained, deletable): (Vec<String>, Vec<String>) = branches
        .into_iter()
        .partition(|branch| branch == "main" || branch == "master");
    let mut deleted = Vec::new();
    // Branches of a `git branch` call that refused some: only the refs left
    // afterwards say which.
    let mut unsure = Vec::new();
    // Chunks keep each argument list well under ARG_MAX.
    for chunk in deletable.chunks(500) {
        let mut command = git_common_command(repo);
        command
            .args(["branch", if force { "-D" } else { "-d" }])
            .args(chunk);
        let output = RegistryLock::shared(repo)
            .and_then(|_registry| command.output().context("delete worktree branches"));
        match output {
            // Git exits 0 only when it deleted every branch it was given.
            Ok(output) if output.status.success() => deleted.extend_from_slice(chunk),
            Ok(_) => unsure.extend_from_slice(chunk),
            // Git never ran, so every branch is still there.
            Err(_) => retained.extend_from_slice(chunk),
        }
    }
    if unsure.is_empty() {
        return (deleted, retained);
    }
    let left = git_output_common(repo, ["for-each-ref", "--format=%(refname)", "refs/heads/"])
        .ok()
        .filter(|output| output.status.success());
    let Some(left) = left else {
        retained.extend(unsure);
        return (deleted, retained);
    };
    let left: HashSet<String> = String::from_utf8_lossy(&left.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    // Full names: a tag or remote of the same name makes `refname:short`
    // write a branch as `heads/<name>`.
    for branch in unsure {
        if left.contains(&format!("refs/heads/{branch}")) {
            retained.push(branch);
        } else {
            deleted.push(branch);
        }
    }
    (deleted, retained)
}

pub(super) fn delete_local_branch(repo: &RepoContext, branch_ref: &str, force: bool) -> Result<()> {
    let branch = branch_ref.strip_prefix("refs/heads/").unwrap_or(branch_ref);
    if branch == "main" || branch == "master" {
        let branch = branch.to_owned();
        return Err(Refused::new(repo, Refusal::PrimaryBranch { branch }).into());
    }
    delete_branch_unguarded(repo, branch, force)
}

/// Delete a branch without the primary-branch guard. Only for a branch the
/// caller created itself, which cannot hold anyone's work yet.
pub(super) fn delete_branch_unguarded(repo: &RepoContext, branch: &str, force: bool) -> Result<()> {
    let mut command = git_common_command(repo);
    command.args(["branch", if force { "-D" } else { "-d" }, branch]);
    // Git refuses to delete a checked-out branch, so this reads every registration.
    let output = {
        let _registry = RegistryLock::shared(repo)?;
        command.output().context("delete worktree branch")?
    };
    if output.status.success() {
        return Ok(());
    }
    // Git's own refusal names `git branch -D`, which routes the user straight
    // around simgit's safety flag, and never mentions the flag that exists for
    // exactly this. Answer in simgit's terms instead.
    if !force && String::from_utf8_lossy(&output.stderr).contains("not fully merged") {
        let branch = branch.to_owned();
        return Err(Refused::new(repo, Refusal::Unmerged { branch }).into());
    }
    Err(git_failure("delete worktree branch", &output))
}

/// Whether `branch` holds a commit that no other ref reaches: whether no ref
/// but the branch contains its tip. A symbolic ref to the branch (or to such a
/// ref) is the branch again and reaches nothing more. Worktrees' `HEAD`s are
/// not refs, so a detached `HEAD` alone never counts as reaching it.
pub(crate) fn holds_unreached_commits(repo: &RepoContext, branch: &str) -> Result<bool> {
    let branch_ref = format!("refs/heads/{branch}");
    let output = git_output_common(
        repo,
        [
            "for-each-ref",
            "--format=%(refname)%00%(symref)",
            "--contains",
            &branch_ref,
        ],
    )?;
    if !output.status.success() {
        return Err(git_failure("look for unreached commits", &output));
    }
    let listing = String::from_utf8_lossy(&output.stdout);
    let refs: Vec<(&str, &str)> = listing
        .lines()
        .filter_map(|line| line.split_once('\0'))
        .collect();
    // The branch and the symbolic refs that lead to it, however indirectly.
    let mut same = vec![branch_ref.as_str()];
    while let Some(&(name, _)) = refs
        .iter()
        .find(|(name, target)| !same.contains(name) && same.contains(target))
    {
        same.push(name);
    }
    Ok(refs.iter().all(|(name, _)| same.contains(name)))
}

/// The commit `branch` points at, or `None` when there is no such branch.
pub(crate) fn branch_tip(repo: &RepoContext, branch: &str) -> Result<Option<String>> {
    let reference = format!("refs/heads/{branch}");
    let output = git_output_common(repo, ["rev-parse", "--verify", "--quiet", &reference])?;
    match output.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        )),
        Some(1) => Ok(None),
        _ => Err(git_failure("look up branch", &output)),
    }
}

/// Delete `branch` when deleting it loses no commit; returns whether it did.
/// The delete names the tip read before the check, so a commit that lands in
/// between makes Git refuse it and the branch stays.
pub(crate) fn drop_branch_if_reached(repo: &RepoContext, branch: &str) -> Result<bool> {
    if branch == "main" || branch == "master" {
        let branch = branch.to_owned();
        return Err(Refused::new(repo, Refusal::PrimaryBranch { branch }).into());
    }
    let Some(tip) = branch_tip(repo, branch)? else {
        return Ok(false);
    };
    // `update-ref` does not check worktrees as `branch -d` does, so look here.
    if holds_unreached_commits(repo, branch)? || worktree_path_for_branch(repo, branch)?.is_some() {
        return Ok(false);
    }
    let reference = format!("refs/heads/{branch}");
    // Without --no-deref a symbolic branch would take the branch it names.
    let deleted = git_output_common(repo, ["update-ref", "--no-deref", "-d", &reference, &tip])?;
    if deleted.status.success() {
        return Ok(true);
    }
    if branch_tip(repo, branch)?.as_deref() != Some(tip.as_str()) {
        return Ok(false);
    }
    Err(git_failure("delete worktree branch", &deleted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::add::WorktreeKind;
    use crate::worktree::registry::{list_worktrees, mark_ephemeral, worktree_admin_dir};
    use crate::worktree::repo::{
        discover_repo, git_failure, git_output_at, git_output_common, resolve_commit, run_git_at,
        state_dir,
    };
    use crate::worktree::test_support::{
        add_git_worktree, branch_exists, git, resolve_commit_at, Fixture,
    };
    use crate::worktree::{cow, overlay};
    use anyhow::{Context, Result};
    use std::collections::HashSet;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    /// `Repo::gc` says why it left each worktree it did not reap.
    #[test]
    fn gc_reports_each_skip_reason_through_the_library() -> Result<()> {
        use crate::worktree::{AddOptions, Checkout, NewBranch, Repo};
        let fixture = Fixture::new()?;
        let repo = Repo::discover(&fixture.repo)?;
        let add = |name: &str, checkout, ephemeral| {
            let mut options = AddOptions::new(checkout);
            options.path = Some(fixture.root.join(name));
            options.ephemeral = ephemeral;
            repo.add(&options).map(|added| added.path)
        };
        let named = |name: &str| Checkout::New(NewBranch::Named(name.into()));
        let persistent = add("persistent", named("persistent"), false)?;
        let locked = add("locked", named("locked"), true)?;
        let dirty = add("dirty", named("dirty"), true)?;
        let detached = add("detached", Checkout::Detached, true)?;
        let clean = add("clean", named("clean"), true)?;
        let _held = repo.lock(&locked)?;
        fs::write(dirty.join("new"), "work")?;
        git(
            &detached,
            ["commit", "-q", "--allow-empty", "-m", "only here"],
        )?;
        let sorted = |mut skipped: Vec<(PathBuf, SkipReason)>| {
            skipped.sort();
            skipped
        };

        let recent = repo.gc(&GcOptions::new(Duration::from_secs(3600)))?;
        assert!(recent.reaped.is_empty());
        assert_eq!(
            sorted(recent.skipped),
            sorted(vec![
                (persistent.clone(), SkipReason::Persistent),
                (locked.clone(), SkipReason::Locked),
                (dirty.clone(), SkipReason::RecentlyActive),
                (detached.clone(), SkipReason::RecentlyActive),
                (clean.clone(), SkipReason::RecentlyActive),
            ])
        );

        let due = repo.gc(&GcOptions {
            dry_run: true,
            ..GcOptions::new(Duration::ZERO)
        })?;
        assert_eq!(due.reaped, vec![clean.clone()]);
        assert_eq!(
            sorted(due.skipped),
            sorted(vec![
                (persistent, SkipReason::Persistent),
                (locked, SkipReason::Locked),
                (dirty, SkipReason::Dirty),
                (detached, SkipReason::UnreachedCommits),
            ])
        );
        assert!(clean.is_dir(), "a dry run removes nothing");
        assert_eq!(
            repo.gc(&GcOptions::new(Duration::ZERO))?.reaped,
            vec![clean.clone()]
        );
        assert!(!clean.exists());
        Ok(())
    }

    /// `Repo::prune` drops the registration a worktree deleted by hand left,
    /// unless it holds the only reference to a commit, and reports both.
    #[test]
    fn prune_reports_registrations_through_the_library() -> Result<()> {
        use crate::worktree::{AddOptions, Checkout, NewBranch, Repo};
        let fixture = Fixture::new()?;
        let repo = Repo::discover(&fixture.repo)?;
        let add = |name: &str, checkout| {
            let mut options = AddOptions::new(checkout);
            options.path = Some(fixture.root.join(name));
            repo.add(&options).map(|added| added.path)
        };
        let gone = add("gone", Checkout::New(NewBranch::Named("gone".into())))?;
        let detached = add("detached", Checkout::Detached)?;
        git(
            &detached,
            ["commit", "-q", "--allow-empty", "-m", "only here"],
        )?;
        fs::remove_dir_all(&gone)?;
        fs::remove_dir_all(&detached)?;

        let report = repo.prune(&PruneOptions::default())?;
        assert_eq!(report.pruned_registrations, vec![gone]);
        assert_eq!(
            report.kept_registrations,
            vec![(detached, SkipReason::UnreachedCommits)]
        );
        assert!(!report.cache_busy);
        assert!(repo.repair()?.failed.is_empty());
        Ok(())
    }

    #[test]
    fn gc_reaps_ephemeral_and_by_prefix_but_spares_others() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;

        let eph = fixture.root.join("eph");
        add_git_worktree(&repo, "exp/eph", &eph, &base, WorktreeKind::NewBranch, &[])?;
        mark_ephemeral(&eph)?;
        let keep = fixture.root.join("keep");
        add_git_worktree(
            &repo,
            "exp/keep",
            &keep,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        let other = fixture.root.join("other");
        add_git_worktree(
            &repo,
            "feat/other",
            &other,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        mark_ephemeral(&other)?;

        // Ephemeral-only is the default selection; nothing has to ask for it.
        let args = GcOptions {
            prefix: Some("exp".to_owned()),
            ..GcOptions::new(Duration::ZERO)
        };
        let outcome = run_gc(&repo, &args)?;
        assert_eq!(outcome.reaped, vec![eph]);
        assert_eq!(
            outcome.skipped,
            vec![(keep.clone(), SkipReason::Persistent)]
        );

        let branches: Vec<_> = list_worktrees(&repo)?
            .iter()
            .filter_map(|worktree| worktree.branch.clone())
            .collect();
        assert!(branches
            .iter()
            .any(|branch| branch == "refs/heads/exp/keep"));
        assert!(branches
            .iter()
            .any(|branch| branch == "refs/heads/feat/other"));
        assert!(!branches.iter().any(|branch| branch == "refs/heads/exp/eph"));
        Ok(())
    }

    #[test]
    fn gc_skips_dirty_worktrees_without_discard_dirty() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let mut dirty = Vec::new();
        for name in ["untracked", "modified", "staged"] {
            let path = fixture.root.join(name);
            add_git_worktree(&repo, name, &path, &base, WorktreeKind::NewBranch, &[])?;
            dirty.push(path);
        }
        let [untracked, modified, staged] = &dirty[..] else {
            unreachable!()
        };
        fs::write(untracked.join("scratch.txt"), "uncommitted")?;
        fs::write(modified.join("file.txt"), "edited\n")?;
        fs::write(staged.join("staged.txt"), "staged\n")?;
        git(staged, ["add", "staged.txt"])?;

        let gc = |discard_dirty| {
            run_gc(
                &repo,
                &GcOptions {
                    include_persistent: true,
                    discard_dirty,
                    ..GcOptions::new(Duration::ZERO)
                },
            )
        };
        let outcome = gc(false)?;
        assert!(outcome.reaped.is_empty());
        let mut skipped = outcome.skipped;
        skipped.sort();
        let mut expected: Vec<_> = dirty
            .iter()
            .cloned()
            .map(|path| (path, SkipReason::Dirty))
            .collect();
        expected.sort();
        assert_eq!(skipped, expected);
        // The skipped worktrees still hold every kind of uncommitted work.
        assert_eq!(
            fs::read_to_string(untracked.join("scratch.txt"))?,
            "uncommitted"
        );
        assert_eq!(fs::read_to_string(modified.join("file.txt"))?, "edited\n");
        assert_eq!(fs::read_to_string(staged.join("staged.txt"))?, "staged\n");
        assert!(git_output_at(staged, ["diff", "--cached", "--name-only"])?
            .stdout
            .starts_with(b"staged.txt"));

        let mut reaped = gc(true)?.reaped;
        reaped.sort();
        assert_eq!(
            reaped,
            expected
                .into_iter()
                .map(|(path, _)| path)
                .collect::<Vec<_>>()
        );
        Ok(())
    }

    /// A detached worktree's commits live only in its HEAD; reaping it would
    /// leave them dangling, and no flag permits that.
    #[test]
    fn gc_skips_a_detached_worktree_whose_commits_no_ref_reaches() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let detached = fixture.root.join("detached");
        add_git_worktree(&repo, "", &detached, &base, WorktreeKind::Detached, &[])?;
        mark_ephemeral(&detached)?;
        fs::write(detached.join("agent.txt"), "result")?;
        run_git_at(&detached, ["add", "."])?;
        run_git_at(&detached, ["commit", "-q", "-m", "agent result"])?;
        let head = resolve_commit_at(&detached)?;

        for discard_dirty in [false, true] {
            let outcome = run_gc(
                &repo,
                &GcOptions {
                    discard_dirty,
                    ..GcOptions::new(Duration::ZERO)
                },
            )?;
            assert!(outcome.reaped.is_empty());
            assert_eq!(
                outcome.skipped,
                vec![(detached.clone(), SkipReason::UnreachedCommits)]
            );
        }
        assert!(detached.is_dir());
        assert_eq!(resolve_commit_at(&detached)?, head);
        Ok(())
    }

    #[test]
    fn gc_reaps_a_detached_worktree_at_a_reached_commit() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let detached = fixture.root.join("detached");
        add_git_worktree(&repo, "", &detached, &base, WorktreeKind::Detached, &[])?;
        mark_ephemeral(&detached)?;

        let outcome = run_gc(
            &repo,
            &GcOptions {
                ..GcOptions::new(Duration::ZERO)
            },
        )?;
        assert_eq!(outcome.reaped, vec![detached]);
        assert!(outcome.skipped.is_empty());
        Ok(())
    }

    /// A workspace created moments ago is the one a user is most likely to ask
    /// about, and the documented recipe (`gc --older-than 1h`) always spares it.
    /// Silence there reads as a bug in gc; the age filter has to say so.
    #[test]
    fn gc_reports_worktrees_it_spared_as_recently_active() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let fresh = fixture.root.join("fresh");
        add_git_worktree(
            &repo,
            "agent/fresh",
            &fresh,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        mark_ephemeral(&fresh)?;

        let outcome = run_gc(
            &repo,
            &GcOptions {
                ..GcOptions::new(Duration::from_secs(3600))
            },
        )?;
        assert!(outcome.reaped.is_empty());
        assert_eq!(
            outcome.skipped,
            vec![(fresh.clone(), SkipReason::RecentlyActive)]
        );
        assert!(fresh.is_dir());
        Ok(())
    }

    #[test]
    fn gc_deletes_merged_branches_when_requested() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let target = fixture.root.join("merged");
        add_git_worktree(
            &repo,
            "agent/merged",
            &target,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;

        let outcome = run_gc(
            &repo,
            &GcOptions {
                include_persistent: true,
                delete_branches: Some(BranchDeletion::Merged),
                ..GcOptions::new(Duration::ZERO)
            },
        )?;
        assert_eq!(outcome.reaped, vec![target]);
        assert!(outcome.retained_branches.is_empty());
        assert_eq!(outcome.deleted_branches, vec!["agent/merged"]);
        assert!(!branch_exists(&repo, "agent/merged")?);
        Ok(())
    }

    #[test]
    fn gc_retains_unmerged_branches_without_delete_unmerged() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let target = fixture.root.join("unmerged");
        add_git_worktree(
            &repo,
            "agent/unmerged",
            &target,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        fs::write(target.join("agent.txt"), "result")?;
        run_git_at(&target, ["add", "."])?;
        run_git_at(&target, ["commit", "-q", "-m", "agent result"])?;

        let outcome = run_gc(
            &repo,
            &GcOptions {
                include_persistent: true,
                delete_branches: Some(BranchDeletion::Merged),
                ..GcOptions::new(Duration::ZERO)
            },
        )?;
        assert_eq!(outcome.reaped, vec![target]);
        assert_eq!(outcome.retained_branches, vec!["agent/unmerged"]);
        assert!(branch_exists(&repo, "agent/unmerged")?);
        Ok(())
    }

    #[test]
    fn gc_deletes_unmerged_branches_when_permitted() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let target = fixture.root.join("unmerged");
        add_git_worktree(
            &repo,
            "agent/unmerged",
            &target,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        fs::write(target.join("agent.txt"), "result")?;
        run_git_at(&target, ["add", "."])?;
        run_git_at(&target, ["commit", "-q", "-m", "agent result"])?;

        let outcome = run_gc(
            &repo,
            &GcOptions {
                include_persistent: true,
                delete_branches: Some(BranchDeletion::Unmerged),
                ..GcOptions::new(Duration::ZERO)
            },
        )?;
        assert_eq!(outcome.reaped, vec![target]);
        assert!(outcome.retained_branches.is_empty());
        assert_eq!(outcome.deleted_branches, vec!["agent/unmerged"]);
        assert!(!branch_exists(&repo, "agent/unmerged")?);
        Ok(())
    }

    #[test]
    fn prune_leaves_a_baseline_an_allocation_holds() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let output = git_output_common(
            &repo,
            ["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "orphan"],
        )?;
        if !output.status.success() {
            return Err(git_failure("git commit-tree", &output));
        }
        let orphan = String::from_utf8(output.stdout)?.trim().to_owned();

        // An allocation using a baseline holds the cache lock shared, so even one
        // nothing reaches is kept, plain prune says why, and --all refuses.
        let in_use = cow::ensure_baseline(&repo, &orphan)?;
        let tree = in_use.tree.clone();
        let busy = prune_baseline_cache(&repo, false, &HashSet::new)?;
        assert!(busy.cache_busy);
        assert!(busy.removed.is_empty(), "{:?}", busy.removed);
        assert!(prune_baseline_cache(&repo, true, &HashSet::new).is_err());
        assert!(tree.join("file.txt").is_file());

        drop(in_use);
        let freed = prune_baseline_cache(&repo, false, &HashSet::new)?;
        assert!(!freed.cache_busy);
        assert_eq!(freed.removed, vec![orphan]);
        assert!(!tree.exists());
        Ok(())
    }

    #[test]
    fn prune_finishes_deleting_what_a_killed_prune_moved_aside() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        // A fresh `ready` must not make it look like a build in progress.
        let moved = state_dir(&repo.common_git_dir)
            .join("baselines")
            .join(format!(".doomed-{}-1", "a".repeat(40)));
        fs::create_dir_all(moved.join("tree"))?;
        fs::write(moved.join("ready"), "a")?;
        let outcome = prune_baseline_cache(&repo, false, &HashSet::new)?;
        assert!(!moved.exists());
        assert!(outcome.retained.is_empty(), "{:?}", outcome.retained);
        Ok(())
    }

    #[test]
    fn pruning_preserves_baselines_used_by_active_overlays() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let commit = resolve_commit(&repo, "HEAD")?;
        let baseline = cow::ensure_baseline(&repo, &commit)?.tree;
        // Other tests in this process fork children (`pre_exec`), and one forked
        // while this test held the cache lock holds a copy of it until it execs.
        // `prune --all` rightly refuses a busy cache instead of waiting, so wait
        // out that moment here; no simgit process forks while it holds a lock.
        let prune_all = |protected: &dyn Fn() -> HashSet<PathBuf>| {
            for _ in 0..100 {
                match prune_baseline_cache(&repo, true, protected) {
                    Err(error) if format!("{error:#}").contains("in use by an allocation") => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    outcome => return outcome,
                }
            }
            prune_baseline_cache(&repo, true, protected)
        };
        let protected = || HashSet::from([baseline.clone()]);
        let protected_run = prune_all(&protected)?;
        assert!(protected_run.removed.is_empty());
        assert_eq!(protected_run.retained.len(), 1);
        assert!(
            protected_run.retained_bytes > 0,
            "a retained baseline must report its disk cost"
        );
        assert!(baseline.is_dir());
        let full_run = prune_all(&HashSet::new)?;
        assert_eq!(full_run.removed.len(), 1);
        assert_eq!(full_run.retained_bytes, 0);
        assert!(!baseline.exists());
        Ok(())
    }

    #[test]
    fn pruning_drops_baselines_nothing_reaches_any_more() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let new_commit = |message: &str| -> Result<String> {
            let output = git_output_common(
                &repo,
                ["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", message],
            )?;
            if !output.status.success() {
                return Err(git_failure("git commit-tree", &output));
            }
            Ok(String::from_utf8(output.stdout)?.trim().to_owned())
        };
        let on_branch = resolve_commit(&repo, "HEAD")?;
        // What a force-push leaves behind: a commit no ref points at any more.
        let rewritten = new_commit("rewritten")?;
        let detached = new_commit("detached")?;
        let detached_path = fixture.root.join("detached");
        add_git_worktree(
            &repo,
            "",
            &detached_path,
            &detached,
            WorktreeKind::Detached,
            &[],
        )?;
        for commit in [&on_branch, &rewritten, &detached] {
            cow::ensure_baseline(&repo, commit)?;
        }
        // A baseline whose commit Git has since collected.
        let collected = "1".repeat(on_branch.len());
        let collected_dir = state_dir(&repo.common_git_dir)
            .join("baselines")
            .join(&collected);
        fs::create_dir_all(collected_dir.join("tree"))?;
        fs::write(collected_dir.join("ready"), &collected)?;
        // The branch moves on: its old tip is still reachable, as an ancestor.
        git(
            &fixture.repo,
            ["commit", "-q", "--allow-empty", "-m", "advance"],
        )?;

        let sorted = |mut names: Vec<String>| {
            names.sort();
            names
        };
        let first = prune_baseline_cache(&repo, false, &HashSet::new)?;
        assert_eq!(
            sorted(first.removed),
            sorted(vec![rewritten.clone(), collected])
        );
        assert_eq!(
            sorted(first.retained),
            sorted(vec![on_branch.clone(), detached.clone()])
        );

        // Once the detached worktree is gone, nothing reaches its commit.
        git(
            &fixture.repo,
            [
                "worktree",
                "remove",
                detached_path.to_str().context("utf-8 path")?,
            ],
        )?;
        let second = prune_baseline_cache(&repo, false, &HashSet::new)?;
        assert_eq!(second.removed, vec![detached]);
        assert_eq!(second.retained, vec![on_branch]);
        Ok(())
    }

    #[test]
    fn prune_retains_old_unmounted_overlay_registration() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let worktree = fixture.root.join("recoverable");
        add_git_worktree(
            &repo,
            "recoverable",
            &worktree,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        let admin = worktree_admin_dir(&worktree)?;
        let overlay_dir = overlay::root(&repo.common_git_dir).join("saved");
        fs::create_dir_all(overlay_dir.join("upper"))?;
        overlay::write_marker(
            &admin,
            &overlay::State {
                overlay_dir,
                lower: None,
            },
        )?;
        fs::remove_file(worktree.join(".git"))?;
        fs::File::open(admin.join("gitdir"))?
            .set_times(fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))?;
        prune_git_worktrees(&repo)?;
        assert!(admin.is_dir());
        assert!(!admin.join("locked").exists());
        assert_eq!(
            overlay::worktree_for_branch(&repo, "recoverable"),
            Some(worktree)
        );
        Ok(())
    }
}
