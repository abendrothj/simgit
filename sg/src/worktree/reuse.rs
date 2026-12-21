//! Finding, reusing or creating a branch's worktree to work in, as `run` does.

use super::add::{
    check_creation_args, create_worktree, refuse_occupied, refuse_sparse_overlay,
    select_populate_mode, CreatedWorktree,
};
use super::locks::BranchClaim;
use super::registry::{list_worktrees, registration_gone, short_branch, WorktreeEntry};
use super::remove::{deleted_worktree_settings, drop_deleted_registration};
use super::repo::{canonical_path, git_failure, git_output_common, nearest_existing_directory};
use super::{overlay, AddOptions, Checkout, NewBranch, RepoContext, Step, WorktreeAdd};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

/// What `resolve_branch_worktree` found or made for a branch.
pub(crate) enum Resolved {
    Existing(PathBuf),
    Created(CreatedWorktree),
}

/// Reject creation-only options on a reused workspace, and a `--path` that
/// names a different directory than the one registered.
pub(crate) fn check_reuse(
    cwd: &Path,
    template: &WorktreeAdd,
    branch: Option<&str>,
    target: &Path,
) -> Result<()> {
    if template.base.is_some() || template.require_cow || !template.sparse.is_empty() {
        bail!("--base, --require-cow and --sparse apply only when creating a worktree");
    }
    if let Some(path) = &template.path {
        // The given path is often the mistake being reported, so it may
        // not exist at all: compare resolved forms where possible and fall
        // back to the literal ones rather than failing with a bare errno.
        let path = &cwd.join(path);
        let given = path.canonicalize().unwrap_or_else(|_| path.clone());
        let registered = target
            .canonicalize()
            .unwrap_or_else(|_| target.to_path_buf());
        if given != registered {
            let owner = match branch {
                Some(name) => format!("branch '{name}'"),
                None => "that workspace".to_owned(),
            };
            bail!(
                "--path {} does not match the workspace registered for {owner}: {}\n\
                 pass --path {} instead, or omit --path to reuse it",
                path.display(),
                target.display(),
                target.display()
            );
        }
    }
    Ok(())
}

/// Reuse the worktree registered for `template.branch`, or create one, all
/// under `claim` so that a concurrent caller cannot create it in between. One
/// deleted by hand is created again, at its old path unless `--path` names
/// another, once dropping its registration loses nothing.
pub(crate) fn resolve_branch_worktree(
    repo: &RepoContext,
    cwd: &Path,
    template: WorktreeAdd,
    claim: BranchClaim,
) -> Result<Resolved> {
    let branch = template
        .branch
        .as_deref()
        .context("branch is required to create a workspace")?;
    let wanted = format!("refs/heads/{branch}");
    let registered = list_worktrees(repo)?
        .into_iter()
        .find(|entry| entry.branch.as_deref() == Some(wanted.as_str()));
    resolve_registered(repo, cwd, template, claim, registered)
}

/// `resolve_branch_worktree` once the caller has read, under `claim`, the
/// registered worktree that answers for `template.branch`, if any. Refusals
/// name fixes in `caller`'s terms.
pub(crate) fn resolve_registered(
    repo: &RepoContext,
    cwd: &Path,
    template: WorktreeAdd,
    claim: BranchClaim,
    registered: Option<WorktreeEntry>,
) -> Result<Resolved> {
    let branch = template
        .branch
        .clone()
        .context("branch is required to create a workspace")?;
    if let Some(entry) = &registered {
        if !entry.is_main && registration_gone(repo, &entry.path) {
            return reattach(repo, cwd, entry, &template, Some(claim)).map(Resolved::Created);
        }
    }
    let existing = registered
        .map(|entry| entry.path)
        .or_else(|| overlay::worktree_for_branch(repo, &branch));
    if let Some(target) = existing {
        check_reuse(cwd, &template, Some(&branch), &target)?;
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
        true => Checkout::Attach(branch),
        false => Checkout::New(NewBranch::Named(branch)),
    };
    let options = creation_options(&template, checkout, cwd)?;
    Ok(Resolved::Created(create_worktree(
        repo,
        &options,
        Some(claim),
    )?))
}

/// `template`'s settings as the options to create `checkout`, its path
/// resolved against `cwd`.
fn creation_options(template: &WorktreeAdd, checkout: Checkout, cwd: &Path) -> Result<AddOptions> {
    if matches!(checkout, Checkout::Attach(_)) && template.base.is_some() {
        bail!("--base cannot be used with an existing branch");
    }
    Ok(AddOptions {
        checkout,
        path: template.path.as_ref().map(|path| cwd.join(path)),
        base: template.base.clone(),
        sparse: template.sparse.clone(),
        require_cow: template.require_cow,
        ephemeral: template.ephemeral,
    })
}

/// Create again the worktree `entry` names, which was deleted by hand: on its
/// branch, or detached at its HEAD, at its old path unless `template.path`
/// names another.
pub(crate) fn reattach(
    repo: &RepoContext,
    cwd: &Path,
    entry: &WorktreeEntry,
    template: &WorktreeAdd,
    claim: Option<BranchClaim>,
) -> Result<CreatedWorktree> {
    let refused = || {
        format!(
            "cannot reattach {}, which was deleted by hand",
            entry.path.display()
        )
    };
    // Its lifetime and cone go with the registration, so read them first;
    // `run --persistent` removes the marker again once the lock is taken.
    let (ephemeral, sparse) =
        deleted_worktree_settings(repo, entry, template.sparse.is_empty()).with_context(refused)?;
    let checkout = match &entry.branch {
        Some(reference) => Checkout::Attach(short_branch(reference).to_owned()),
        None => Checkout::Detached,
    };
    // Every error that can be known before the drop, so a refused command
    // changes nothing: arguments, the destination, and the populate mode.
    let mut args = creation_options(template, checkout, cwd)?;
    let target = canonical_path(&cwd.join(template.path.as_deref().unwrap_or(&entry.path)));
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
    // dropped), so the error names them for the retry to pass again.
    create_worktree(repo, &args, claim).with_context(|| {
        let mut lost = Vec::new();
        if args.ephemeral {
            lost.push("--ephemeral".to_owned());
        }
        lost.extend(args.sparse.iter().map(|dir| format!("--sparse {dir}")));
        let lost = if lost.is_empty() {
            String::new()
        } else {
            format!("; to keep its settings, pass {}", lost.join(" "))
        };
        format!(
            "the registration of {}, which was deleted by hand, was dropped before this failed{lost}",
            entry.path.display()
        )
    })
}

/// Refuse `--ephemeral` and `--persistent` (`marking`) on the main checkout:
/// it has no registration of its own, so the marker would land on the repository.
pub(crate) fn refuse_persistence_on_main(
    repo: &RepoContext,
    marking: bool,
    target: &Path,
) -> Result<()> {
    if marking && canonical_path(target) == canonical_path(&repo.main_worktree) {
        bail!(
            "--ephemeral and --persistent apply only to linked worktrees, and {} is the main checkout",
            target.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::add::create_worktree;
    use crate::worktree::locks::BranchClaim;
    use crate::worktree::repo::discover_repo;
    use crate::worktree::test_support::{Fixture, SpawnLoad};
    use crate::worktree::WorktreeAdd;
    use anyhow::Result;
    use std::path::PathBuf;

    #[test]
    fn resolve_reuses_a_worktree_named_by_a_path_relative_to_cwd() -> Result<()> {
        let _load = SpawnLoad::start();
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let template = |path: Option<PathBuf>| WorktreeAdd {
            branch: Some("rel/branch".to_owned()),
            path,
            sparse: Vec::new(),
            base: None,
            require_cow: false,
            ephemeral: false,
        };
        let existing = fixture.root.join("rel-worktree");
        let claim = BranchClaim::acquire(&repo, "rel/branch")?;
        let options = AddOptions {
            path: Some(existing.clone()),
            ..AddOptions::new(Checkout::New(NewBranch::Named("rel/branch".to_owned())))
        };
        let created = create_worktree(&repo, &options, Some(claim))?;

        // The process cwd is not fixture.root, so only `cwd` can resolve this.
        // Blocking: a child forked by a parallel test holds the first claim's
        // lock until it execs, so a fail-fast acquire can lose that race.
        let claim = BranchClaim::acquire_blocking(&repo, "rel/branch")?;
        let resolved = resolve_branch_worktree(
            &repo,
            &fixture.root,
            template(Some(PathBuf::from("rel-worktree"))),
            claim,
        )?;
        match resolved {
            Resolved::Existing(path) => assert_eq!(path, created.target),
            Resolved::Created(_) => panic!("expected the existing worktree"),
        }
        Ok(())
    }
}
