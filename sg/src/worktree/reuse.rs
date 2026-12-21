//! Finding, reusing or creating a branch's worktree to work in, as `run` does.

use super::add::{
    check_creation_args, create_worktree, refuse_occupied, refuse_sparse_overlay,
    select_populate_mode, CreatedWorktree,
};
use super::error::Problem;
use super::locks::{lock_worktree, BranchClaim, WorktreeLock};
use super::registry::{
    list_worktrees, mark_ephemeral, registration_gone, short_branch, worktree_admin_dir,
    WorktreeEntry,
};
use super::remove::{deleted_worktree_settings, drop_deleted_registration, remove_file_if_present};
use super::repo::{
    canonical_path, git_failure, git_output_common, nearest_existing_directory, working_tree_at,
};
use super::{overlay, AddOptions, Added, Checkout, Error, NewBranch, Repo, RepoContext, Step};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

/// How [`Repo::reuse_or_add`] finds or makes a branch's worktree. `base`,
/// `sparse` and `require_cow` apply only when it makes one; reusing one
/// refuses them.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct ReuseOptions {
    /// Where the worktree is, as an absolute path: a reused worktree must be
    /// there already. `None` creates one under the default root.
    pub path: Option<PathBuf>,
    /// The commit a new branch starts from; `None` is `HEAD`.
    pub base: Option<String>,
    /// Check out only these directories (Git cone-mode sparse checkout).
    pub sparse: Vec<String>,
    /// Refuse to create the worktree without copy-on-write.
    pub require_cow: bool,
    /// `Some(true)` marks the worktree ephemeral, for `gc` to reap, and
    /// `Some(false)` persistent, a reused one included. `None` keeps a reused
    /// worktree's lifetime; a new one is persistent.
    pub ephemeral: Option<bool>,
}

/// The worktree [`Repo::reuse_or_add`] hands out, locked as in use.
#[derive(Debug)]
#[non_exhaustive]
pub struct Workspace {
    pub path: PathBuf,
    /// What creating it made; `None` when an existing worktree was reused. A
    /// worktree deleted by hand and created again counts as created, on a
    /// branch it attached: `Added::origin` tells a new branch from that.
    pub created: Option<Added>,
    /// Held until it is dropped: see [`Repo::lock`].
    pub lock: WorktreeLock,
}

impl Repo {
    /// Hand out `branch`'s worktree to work in, locked as in use, as `simgit
    /// run` does before it starts its command: the worktree registered for
    /// `branch`; one deleted by hand, created again where it was when that
    /// loses nothing; or a new one, attached to `branch` if it exists and on a
    /// new branch if not. Another caller creating a worktree for `branch` at
    /// the same time is refused with `Refusal::ClaimHeld`, not waited for.
    pub fn reuse_or_add(
        &self,
        branch: &str,
        options: &ReuseOptions,
    ) -> crate::worktree::Result<Workspace> {
        (|| {
            let repo = self.context()?;
            if let Some(path) = options.path.as_deref().filter(|path| !path.is_absolute()) {
                bail!("the worktree path must be absolute: {}", path.display());
            }
            let claim = BranchClaim::acquire(repo, branch)?;
            let resolved = resolve_branch_worktree(repo, branch, options, claim)?;
            hold(repo, resolved, options.ephemeral)
        })()
        .map_err(Error::new)
    }
}

/// What `resolve_branch_worktree` found or made for a branch.
pub(crate) enum Resolved {
    Existing(PathBuf),
    Created(CreatedWorktree),
}

/// Lock the worktree `resolved` names as in use, check that it is the
/// worktree registered there, and set its lifetime (`ephemeral`). Git's lock
/// also keeps native `git worktree remove` and `prune` away.
pub(crate) fn hold(
    repo: &RepoContext,
    resolved: Resolved,
    ephemeral: Option<bool>,
) -> Result<Workspace> {
    let (path, lock, created) = match resolved {
        Resolved::Existing(path) => {
            refuse_lifetime_on_main(repo, ephemeral.is_some(), &path)?;
            let lock = lock_worktree(repo, &path)?;
            (path, lock, None)
        }
        Resolved::Created(created) => {
            let lock = WorktreeLock::take_over_allocation(repo, &created.target)?;
            (created.target.clone(), lock, Some(created))
        }
    };
    overlay::repair(repo, &path)?;
    let (top_level, common_git_dir) = working_tree_at(&path)?;
    if common_git_dir != repo.common_git_dir || top_level.canonicalize()? != path.canonicalize()? {
        bail!("registered worktree is unavailable: {}", path.display());
    }
    match ephemeral {
        Some(true) => mark_ephemeral(&path)?,
        Some(false) => {
            remove_file_if_present(&worktree_admin_dir(&path)?.join("simgit-ephemeral"))?
        }
        None => {}
    }
    let created = created.map(|created| Added {
        path: created.target,
        branch: created.branch,
        branch_created: created.branch_created,
        base: created.base,
        mode: created.mode,
        ephemeral: ephemeral.unwrap_or(created.ephemeral),
        warnings: created.warnings,
    });
    Ok(Workspace {
        path,
        created,
        lock,
    })
}

/// Reject creation-only options on a reused worktree, and a path that names
/// a different directory than the one registered for `branch`.
pub(crate) fn check_reuse(
    options: &ReuseOptions,
    branch: Option<&str>,
    target: &Path,
) -> Result<()> {
    if options.base.is_some() || options.require_cow || !options.sparse.is_empty() {
        return Err(Problem::CreationOnly.into());
    }
    if let Some(path) = &options.path {
        // The given path is often the mistake being reported, so it may
        // not exist at all: compare resolved forms where possible and fall
        // back to the literal ones rather than failing with a bare errno.
        let given = path.canonicalize().unwrap_or_else(|_| path.clone());
        let registered = target
            .canonicalize()
            .unwrap_or_else(|_| target.to_path_buf());
        if given != registered {
            return Err(Problem::PathMismatch {
                given: path.clone(),
                registered: target.to_path_buf(),
                branch: branch.map(str::to_owned),
            }
            .into());
        }
    }
    Ok(())
}

/// Reuse the worktree registered for `branch`, or create one, all under
/// `claim` so that a concurrent caller cannot create it in between. One
/// deleted by hand is created again, at its old path unless `options.path`
/// names another, once dropping its registration loses nothing.
pub(crate) fn resolve_branch_worktree(
    repo: &RepoContext,
    branch: &str,
    options: &ReuseOptions,
    claim: BranchClaim,
) -> Result<Resolved> {
    let wanted = format!("refs/heads/{branch}");
    let registered = list_worktrees(repo)?
        .into_iter()
        .find(|entry| entry.branch.as_deref() == Some(wanted.as_str()));
    resolve_registered(repo, branch, options, claim, registered)
}

/// `resolve_branch_worktree` once the caller has read, under `claim`, the
/// registered worktree that answers for `branch`, if any.
pub(crate) fn resolve_registered(
    repo: &RepoContext,
    branch: &str,
    options: &ReuseOptions,
    claim: BranchClaim,
    registered: Option<WorktreeEntry>,
) -> Result<Resolved> {
    if let Some(entry) = &registered {
        if !entry.is_main && registration_gone(repo, &entry.path) {
            return reattach(repo, entry, options, Some(claim)).map(Resolved::Created);
        }
    }
    let existing = registered
        .map(|entry| entry.path)
        .or_else(|| overlay::worktree_for_branch(repo, branch));
    if let Some(target) = existing {
        check_reuse(options, Some(branch), &target)?;
        return Ok(Resolved::Existing(target));
    }
    let reference = format!("refs/heads/{branch}");
    let exists = git_output_common(repo, ["show-ref", "--verify", "--quiet", &reference])?;
    let attach = match exists.status.code() {
        Some(0) => true,
        Some(1) => false,
        _ => return Err(git_failure("look up branch", &exists)),
    };
    let checkout = match attach {
        true => Checkout::Attach(branch.to_owned()),
        false => Checkout::New(NewBranch::Named(branch.to_owned())),
    };
    let options = creation_options(options, checkout)?;
    Ok(Resolved::Created(create_worktree(
        repo,
        &options,
        Some(claim),
    )?))
}

/// `options` as the options to create `checkout`.
fn creation_options(options: &ReuseOptions, checkout: Checkout) -> Result<AddOptions> {
    if matches!(checkout, Checkout::Attach(_)) && options.base.is_some() {
        return Err(Problem::BaseOnExistingBranch.into());
    }
    Ok(AddOptions {
        checkout,
        path: options.path.clone(),
        base: options.base.clone(),
        sparse: options.sparse.clone(),
        require_cow: options.require_cow,
        ephemeral: options.ephemeral == Some(true),
    })
}

/// Create again the worktree `entry` names, which was deleted by hand: on its
/// branch, or detached at its HEAD, at its old path unless `options.path`
/// names another.
pub(crate) fn reattach(
    repo: &RepoContext,
    entry: &WorktreeEntry,
    options: &ReuseOptions,
    claim: Option<BranchClaim>,
) -> Result<CreatedWorktree> {
    let refused = || {
        format!(
            "cannot reattach {}, which was deleted by hand",
            entry.path.display()
        )
    };
    // Its lifetime and cone go with the registration, so read them first;
    // `ephemeral: Some(false)` removes the marker again once the lock is taken.
    let (ephemeral, sparse) =
        deleted_worktree_settings(repo, entry, options.sparse.is_empty()).with_context(refused)?;
    let checkout = match &entry.branch {
        Some(reference) => Checkout::Attach(short_branch(reference).to_owned()),
        None => Checkout::Detached,
    };
    // Every error that can be known before the drop, so a refused command
    // changes nothing: arguments, the destination, and the populate mode.
    let mut args = creation_options(options, checkout)?;
    let target = canonical_path(options.path.as_deref().unwrap_or(&entry.path));
    args.path = Some(target.clone());
    if args.sparse.is_empty() {
        args.sparse = sparse;
    }
    if entry.branch.is_none() {
        args.base = entry.head.clone();
    }
    args.ephemeral |= ephemeral;
    check_creation_args(&args)?;
    if target != canonical_path(&entry.path) {
        refuse_occupied(repo, &target)?;
    }
    // The probe stands in for the parent `create_worktree` makes later.
    let probe =
        nearest_existing_directory(target.parent().context("worktree path has no parent")?)?;
    refuse_sparse_overlay(
        &args.sparse,
        select_populate_mode(repo, &probe, args.require_cow)?,
    )?;
    drop_deleted_registration(repo, entry, Step::Reattach).with_context(refused)?;
    // The marker and cone went with the registration and are not restored on a
    // failure here (restoring them would need the registration this just
    // dropped), so the error names them for the retry to ask for again.
    create_worktree(repo, &args, claim).map_err(|cause| {
        Problem::ReattachDropped {
            path: entry.path.clone(),
            ephemeral: args.ephemeral,
            sparse: args.sparse.clone(),
            cause,
        }
        .into()
    })
}

/// Refuse to mark the main checkout ephemeral or persistent (`marking`): it
/// has no registration of its own, so the marker would land on the repository.
pub(crate) fn refuse_lifetime_on_main(
    repo: &RepoContext,
    marking: bool,
    target: &Path,
) -> Result<()> {
    if marking && canonical_path(target) == canonical_path(&repo.main_worktree) {
        let path = target.to_path_buf();
        return Err(Problem::LifetimeOnMain { path }.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::add::create_worktree;
    use crate::worktree::locks::lock_state;
    use crate::worktree::locks::BranchClaim;
    use crate::worktree::registry::worktree_admin_dir;
    use crate::worktree::repo::discover_repo;
    use crate::worktree::repo::git_output_at;
    use crate::worktree::test_support::git;
    use crate::worktree::test_support::{Fixture, SpawnLoad};
    use crate::worktree::{BranchOrigin, Refusal, Repo};
    use anyhow::{Context, Result};
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn resolve_reuses_the_worktree_its_path_names() -> Result<()> {
        let _load = SpawnLoad::start();
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let existing = fixture.root.join("rel-worktree");
        let claim = BranchClaim::acquire(&repo, "rel/branch")?;
        let options = AddOptions {
            path: Some(existing.clone()),
            ..AddOptions::new(Checkout::New(NewBranch::Named("rel/branch".to_owned())))
        };
        let created = create_worktree(&repo, &options, Some(claim))?;

        // Blocking: a child forked by a parallel test holds the first claim's
        // lock until it execs, so a fail-fast acquire can lose that race.
        let claim = BranchClaim::acquire_blocking(&repo, "rel/branch")?;
        let resolved = resolve_branch_worktree(&repo, "rel/branch", &options_at(existing), claim)?;
        match resolved {
            Resolved::Existing(path) => assert_eq!(path, created.target),
            Resolved::Created(_) => panic!("expected the existing worktree"),
        }
        Ok(())
    }

    /// `reuse_or_add`, retried on `ClaimHeld`: a child another test forked
    /// holds the branch's claim until it execs, as the crate docs say.
    fn reuse(
        repo: &Repo,
        branch: &str,
        options: &ReuseOptions,
    ) -> crate::worktree::Result<Workspace> {
        let mut tries = 0;
        loop {
            match repo.reuse_or_add(branch, options) {
                Err(error)
                    if tries < 100
                        && matches!(error.refusal(), Some(Refusal::ClaimHeld { .. })) =>
                {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                result => return result,
            }
        }
    }

    fn options_at(path: PathBuf) -> ReuseOptions {
        ReuseOptions {
            path: Some(path),
            ..ReuseOptions::default()
        }
    }

    fn current_branch(worktree: &std::path::Path) -> Result<String> {
        let output = git_output_at(worktree, ["branch", "--show-current"])?;
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    /// A branch with no worktree gets one, created and held; once it is let
    /// go, the next call reuses it. A branch that exists is attached.
    #[test]
    fn reuse_or_add_creates_once_then_reuses() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = Repo::discover(&fixture.repo)?;
        let path = fixture.root.join("feat");

        let first = reuse(&repo, "feat", &options_at(path.clone()))?;
        assert_eq!(first.path, path.canonicalize()?);
        let created = first.created.as_ref().context("a new worktree")?;
        assert_eq!(created.branch.as_deref(), Some("feat"));
        assert_eq!(created.origin(), BranchOrigin::Created("feat".into()));
        assert_eq!(current_branch(&first.path)?, "feat");
        assert_eq!(lock_state(repo.context()?, &first.path), Some(true));
        assert!(repo.reuse_or_add("feat", &ReuseOptions::default()).is_err());
        drop(first);

        let reused = reuse(&repo, "feat", &ReuseOptions::default())?;
        assert!(reused.created.is_none());
        assert_eq!(reused.path, path.canonicalize()?);
        drop(reused);
        assert_eq!(lock_state(repo.context()?, &path), Some(false));

        git(&fixture.repo, ["branch", "topic"])?;
        let attached = reuse(&repo, "topic", &options_at(fixture.root.join("topic")))?;
        let created = attached.created.as_ref().context("a new worktree")?;
        assert_eq!(created.origin(), BranchOrigin::Existing);
        assert_eq!(current_branch(&attached.path)?, "topic");
        Ok(())
    }

    /// A worktree deleted by hand is created again at its path, on its branch.
    #[test]
    fn reuse_or_add_recreates_a_worktree_deleted_by_hand() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = Repo::discover(&fixture.repo)?;
        let path = reuse(&repo, "feat", &options_at(fixture.root.join("feat")))?.path;
        git(&path, ["commit", "-q", "--allow-empty", "-m", "work"])?;
        let head = git_output_at(&path, ["rev-parse", "HEAD"])?.stdout;
        fs::remove_dir_all(&path)?;

        let again = reuse(&repo, "feat", &ReuseOptions::default())?;
        let created = again.created.as_ref().context("created again")?;
        assert_eq!(created.origin(), BranchOrigin::Existing);
        assert!(again.created.is_some());
        assert_eq!(again.path, path);
        assert_eq!(git_output_at(&path, ["rev-parse", "HEAD"])?.stdout, head);
        Ok(())
    }

    /// Reuse refuses what applies only to creating a worktree, and a path that
    /// is not the reused one's, naming no flag; `ephemeral` marks a reused
    /// worktree either way, but never the main checkout.
    #[test]
    fn reuse_refuses_creation_options_and_sets_the_lifetime() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = Repo::discover(&fixture.repo)?;
        let path = reuse(&repo, "feat", &options_at(fixture.root.join("feat")))?.path;
        let refused = [
            ReuseOptions {
                base: Some("HEAD".into()),
                ..ReuseOptions::default()
            },
            ReuseOptions {
                sparse: vec!["src".into()],
                ..ReuseOptions::default()
            },
            ReuseOptions {
                require_cow: true,
                ..ReuseOptions::default()
            },
            options_at(fixture.root.join("elsewhere")),
            options_at(PathBuf::from("relative")),
        ];
        for options in &refused {
            let error = repo.reuse_or_add("feat", options).err().context("reused")?;
            assert!(!format!("{error:#}").contains("--"), "{error:#}");
        }

        let marker = worktree_admin_dir(&path)?.join("simgit-ephemeral");
        let lifetime = |ephemeral| ReuseOptions {
            ephemeral: Some(ephemeral),
            ..ReuseOptions::default()
        };
        drop(reuse(&repo, "feat", &lifetime(true))?);
        assert!(marker.exists());
        drop(reuse(&repo, "feat", &lifetime(false))?);
        assert!(!marker.exists());

        let main = current_branch(&fixture.repo)?;
        let error = repo
            .reuse_or_add(&main, &lifetime(true))
            .err()
            .context("marked main")?;
        assert!(!format!("{error:#}").contains("--"), "{error:#}");
        Ok(())
    }
}
