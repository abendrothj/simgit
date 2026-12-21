//! Error output: the library's refusals state facts, and this layer words the
//! way forward for whoever reads it — a flag for the CLI's user, a whole
//! command for the user of a hook, whose worktrees lie outside the repository.

use crate::worktree::error::{AlsoFailed, Problem, Refused};
use crate::worktree::{shell_quote, Error, LockHolder, Refusal, Step, Warning};
use std::path::Path;

/// Whose user reads the error.
#[derive(Clone, Copy)]
pub(crate) enum Wording {
    Cli,
    Hook,
}

/// Each link of `error`'s chain as text, a refusal worded for `wording`. A
/// library `Error` the chain passed through is opened up, so its refusal is
/// worded too.
pub(crate) fn links(error: &anyhow::Error, wording: Wording) -> Vec<String> {
    error
        .chain()
        .flat_map(|cause| {
            if let Some(error) = cause.downcast_ref::<Error>() {
                return links(error.inner(), wording);
            }
            if let Some(also) = cause.downcast_ref::<AlsoFailed>() {
                let failure = links(&also.failure, wording).join(": ");
                return vec![format!("{}{failure}", also.context)];
            }
            if let Some(problem) = cause.downcast_ref::<Problem>() {
                return vec![problem_worded(problem)];
            }
            vec![match cause.downcast_ref::<Refused>() {
                Some(refused) => worded(refused, wording),
                None => cause.to_string(),
            }]
        })
        .collect()
}

/// `problem` with the flag or simgit command that helps, as the CLI and the
/// hook printed it before the library named neither.
fn problem_worded(problem: &Problem) -> String {
    match problem {
        Problem::SparseOverlay => "--sparse is not supported by the fuse-overlayfs backend: the \
                                   lower layer is the whole baseline, so nothing is saved by \
                                   narrowing the view. Use SIMGIT_POPULATE=reflink or =checkout."
            .to_owned(),
        Problem::CheckoutWithoutCow => {
            "SIMGIT_POPULATE=checkout conflicts with --require-cow".to_owned()
        }
        Problem::SparseNotADirectory { directory } => {
            format!("--sparse {directory} is not a directory in this commit")
        }
        Problem::SparseEmpty => "--sparse needs a directory inside the repository".to_owned(),
        Problem::SparseOutside { entry } => {
            format!("--sparse {entry} must be a path inside the repository")
        }
        Problem::BaselineIncomplete { path } => format!(
            "cached baseline {} is incomplete; run `simgit prune --all`",
            path.display()
        ),
        Problem::NoWorktreeRoot { home } => format!(
            "{} has no parent directory for worktrees; pass --path or set SIMGIT_WORKTREE_ROOT",
            home.display()
        ),
        Problem::BranchKept { branch, .. } => format!(
            "the worktree is removed, but branch {branch} was not deleted; \
             retry with `simgit remove {branch} --delete-branch`"
        ),
        Problem::StillLocked { path, context, .. } => format!(
            "{context}the worktree is still locked; release it with: simgit unlock {}",
            shell_quote(path)
        ),
        Problem::Relocked { path } => format!(
            "workspace was locked again while it was being unlocked: {}\n\
             run simgit unlock again to see what holds it",
            path.display()
        ),
        Problem::CreationOnly => {
            "--base, --require-cow and --sparse apply only when creating a worktree".to_owned()
        }
        Problem::PathMismatch {
            given,
            registered,
            branch,
        } => format!(
            "--path {} does not match the workspace registered for {}: {}\n\
             pass --path {} instead, or omit --path to reuse it",
            given.display(),
            branch
                .as_deref()
                .map_or("that workspace".to_owned(), |name| format!("branch '{name}'")),
            registered.display(),
            registered.display()
        ),
        Problem::BaseOnExistingBranch => "--base cannot be used with an existing branch".to_owned(),
        Problem::LifetimeOnMain { path } => format!(
            "--ephemeral and --persistent apply only to linked worktrees, and {} is the main checkout",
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
                lost.push("--ephemeral".to_owned());
            }
            lost.extend(sparse.iter().map(|dir| format!("--sparse {dir}")));
            let lost = if lost.is_empty() {
                String::new()
            } else {
                format!("; to keep its settings, pass {}", lost.join(" "))
            };
            format!(
                "the registration of {}, which was deleted by hand, was dropped before this failed{lost}",
                path.display()
            )
        }
    }
}

/// `warning` as printed, with the way to avoid it.
pub(crate) fn warning(warning: &Warning) -> String {
    match warning {
        Warning::InsideRepository { .. } => format!(
            "warning: {warning}; pass --path outside the repository, or set SIMGIT_WORKTREE_ROOT"
        ),
    }
}

/// `simgit <arguments>` as a command that works from any directory: simgit
/// finds its repository from the one it runs in, and the hook's worktrees lie
/// outside it.
pub(crate) fn simgit_anywhere(main_checkout: &Path, arguments: &str) -> String {
    format!("cd {} && simgit {arguments}", shell_quote(main_checkout))
}

/// Adding `flag` to the removal of `target`, in `wording`'s terms.
fn flag(wording: Wording, main_checkout: &Path, target: &Path, flag: &str) -> String {
    match wording {
        Wording::Cli => flag.to_owned(),
        Wording::Hook => format!(
            "`{}`",
            simgit_anywhere(
                main_checkout,
                &format!("remove {} {flag}", shell_quote(target))
            )
        ),
    }
}

/// How to keep a detached worktree's changes: `--commit` alone would make a
/// commit no ref reaches, which removal then refuses to drop.
fn keep_detached_changes(wording: Wording, main_checkout: &Path, target: &Path) -> String {
    let commit = match wording {
        Wording::Cli => "`--commit`".to_owned(),
        Wording::Hook => flag(wording, main_checkout, target, "--commit"),
    };
    format!(
        "keep the work by creating a branch with `git -C {} switch -c <name>`, \
         then removing the worktree with {commit}",
        shell_quote(target)
    )
}

/// The removal that clears an unfinished worktree, from any directory.
fn discard_unfinished(main_checkout: &Path, target: &Path) -> String {
    simgit_anywhere(
        main_checkout,
        &format!("remove {} --discard-dirty", shell_quote(target)),
    )
}

/// `refused` with the way forward in `wording`'s terms.
pub(crate) fn worded(refused: &Refused, wording: Wording) -> String {
    let Refused {
        refusal,
        main_checkout,
        step,
    } = refused;
    match refusal {
        Refusal::Dirty { path, branch } => {
            let keep = match branch {
                Some(_) => format!(
                    "keep the work with {}",
                    flag(wording, main_checkout, path, "--commit")
                ),
                None => keep_detached_changes(wording, main_checkout, path),
            };
            format!(
                "{refusal}\n{keep}, or discard it with {}",
                flag(wording, main_checkout, path, "--discard-dirty")
            )
        }
        Refusal::Unfinished { path } => {
            let discard = match (step, wording) {
                (Some(Step::Remove), Wording::Cli) => "--discard-dirty".to_owned(),
                _ => format!("`{}`", discard_unfinished(main_checkout, path)),
            };
            format!("{refusal}; remove it with {discard}")
        }
        // `run` taking its in-use lock.
        Refusal::Locked {
            path,
            holder: LockHolder::Git { reason },
            ..
        } if *step == Some(Step::Lock) => format!(
            "workspace is locked by Git{}: {}\nrelease it with: git worktree unlock {}",
            reason
                .as_deref()
                .map(|reason| format!(" (reason: {reason})"))
                .unwrap_or_default(),
            path.display(),
            shell_quote(path)
        ),
        Refusal::Locked {
            path,
            holder:
                LockHolder::Simgit {
                    pid: Some(pid),
                    alive: false,
                },
            ..
        } if *step == Some(Step::Lock) => format!(
            "workspace is locked by a simgit process that is no longer running (pid {pid}): {}\n\
             release the lock with: simgit unlock {}",
            path.display(),
            shell_quote(path)
        ),
        Refusal::Locked {
            path,
            holder: LockHolder::Simgit { pid, .. },
            ..
        } if *step == Some(Step::Lock) => format!(
            "workspace is already in use by a running command{}: {}\n\
             if nothing is running there, release it with: simgit unlock {}",
            pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default(),
            path.display(),
            shell_quote(path)
        ),
        // `unlock` clears only a lock a dead simgit process left.
        Refusal::Locked {
            path,
            holder: LockHolder::Git { reason },
            ..
        } if *step == Some(Step::Unlock) => format!(
            "workspace is locked by Git{}, not by simgit: {}\n\
             simgit unlock only clears its own locks; release this one with: \
             git worktree unlock {}",
            reason
                .as_deref()
                .map(|reason| format!(" (reason: {reason})"))
                .unwrap_or_default(),
            path.display(),
            shell_quote(path)
        ),
        Refusal::Locked {
            path,
            holder: LockHolder::Simgit { pid: Some(pid), .. },
            ..
        } if *step == Some(Step::Unlock) => format!(
            "workspace is in use by a running command (pid {pid}): {}\n\
             stop that process, then run simgit unlock again",
            path.display()
        ),
        Refusal::Locked {
            path,
            holder:
                LockHolder::Simgit {
                    pid: Some(_),
                    alive: false,
                },
            unfinished,
        } => {
            let unlock = simgit_anywhere(main_checkout, &format!("unlock {}", shell_quote(path)));
            // Killed before it was populated: unlocking alone hands out a
            // worktree that reuse then refuses.
            let then = match unfinished {
                true => format!(
                    ", then remove the unfinished worktree with `{}`",
                    discard_unfinished(main_checkout, path)
                ),
                false => String::new(),
            };
            format!("{refusal}\nrelease the lock with `{unlock}`{then}")
        }
        Refusal::RegistrationHoldsWork { path } => format!(
            "{refusal}; keep them, or discard them with {}",
            flag(wording, main_checkout, path, "--discard-dirty")
        ),
        Refusal::DeletedRegistrationHoldsWork { path, branch, .. } => {
            let discard = match (wording, step) {
                (Wording::Cli, Some(Step::Remove)) => "--discard-dirty".to_owned(),
                (Wording::Cli, _) => {
                    let spec = match branch {
                        Some(branch) => branch.clone(),
                        None => shell_quote(path),
                    };
                    format!("`simgit remove {spec} --discard-dirty`")
                }
                (Wording::Hook, _) => flag(wording, main_checkout, path, "--discard-dirty"),
            };
            format!("{refusal}; or discard all of it with {discard}")
        }
        Refusal::UnreachedCommits { path, .. } => {
            let then = match (step, wording) {
                (Some(Step::Remove), Wording::Cli) => "then remove it".to_owned(),
                (Some(Step::Remove), Wording::Hook) => format!(
                    "then remove it with `{}`",
                    simgit_anywhere(main_checkout, &format!("remove {}", shell_quote(path)))
                ),
                _ => "then run again".to_owned(),
            };
            format!("{refusal}, {then}")
        }
        Refusal::DetachedCommit { path } => format!(
            "{} is detached, so --commit would make a commit no branch reaches\n{}",
            path.display(),
            keep_detached_changes(Wording::Cli, Path::new(""), path)
        ),
        Refusal::SparseUnreadable { path, .. } => {
            let recovery = match wording {
                Wording::Cli => "pass --sparse with the directories to check out".to_owned(),
                Wording::Hook => format!(
                    "drop its registration with `{}`, then create the worktree again",
                    simgit_anywhere(main_checkout, &format!("remove {}", shell_quote(path)))
                ),
            };
            match refusal {
                Refusal::SparseUnreadable { quoted: false, .. } => {
                    format!("{refusal}, so --sparse cannot recreate it; {recovery}")
                }
                _ => format!("{refusal}; {recovery}"),
            }
        }
        Refusal::BranchExists { branch } => format!(
            "{refusal}\ncheck it out with: simgit add --attach {branch}, \
             or run a command in it with: simgit run {branch} -- <command>"
        ),
        Refusal::BranchMissing { branch } => {
            format!("{refusal}\ncreate it with: simgit add {branch}")
        }
        Refusal::BranchCheckedOut { branch, .. } => {
            format!("{refusal}\nrun a command in it with: simgit run {branch} -- <command>")
        }
        Refusal::Unmerged { .. } => {
            format!("{refusal}, or delete it with the work by adding --delete-unmerged")
        }
        Refusal::Detached { path } => {
            format!(
                "--delete-branch needs a branch: {} is detached",
                path.display()
            )
        }
        Refusal::CowUnavailable => format!(
            "{refusal}. Omit --require-cow to use a normal Git checkout, \
             or install fuse-overlayfs."
        ),
        // States its fact and the `git` or shell command that helps, which
        // reads the same for everyone.
        _ => refusal.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::Claim;
    use std::path::PathBuf;

    // Each text is the one simgit printed before refusals were typed: the
    // wording is part of the CLI's contract.
    fn both(refusal: Refusal) -> (String, String) {
        at(refusal, None)
    }

    fn at(refusal: Refusal, step: Option<Step>) -> (String, String) {
        let refused = Refused {
            refusal,
            main_checkout: main_checkout(),
            step,
        };
        (
            worded(&refused, Wording::Cli),
            worded(&refused, Wording::Hook),
        )
    }

    fn wt() -> PathBuf {
        PathBuf::from("/wt/a")
    }

    fn main_checkout() -> PathBuf {
        PathBuf::from("/repo main")
    }

    const ANYWHERE: &str = "cd '/repo main' && simgit";

    #[test]
    fn dirty_names_commit_and_discard() {
        let (cli, hook) = both(Refusal::Dirty {
            path: wt(),
            branch: Some("refs/heads/agent/x".into()),
        });
        let fact = "worktree has uncommitted changes: /wt/a\n";
        assert_eq!(
            cli,
            format!("{fact}keep the work with --commit, or discard it with --discard-dirty")
        );
        assert_eq!(
            hook,
            format!(
                "{fact}keep the work with `{ANYWHERE} remove /wt/a --commit`, \
                 or discard it with `{ANYWHERE} remove /wt/a --discard-dirty`"
            )
        );

        let (cli, hook) = both(Refusal::Dirty {
            path: wt(),
            branch: None,
        });
        let branch = "keep the work by creating a branch with `git -C /wt/a switch -c <name>`, \
                      then removing the worktree with";
        assert_eq!(
            cli,
            format!("{fact}{branch} `--commit`, or discard it with --discard-dirty")
        );
        assert_eq!(
            hook,
            format!(
                "{fact}{branch} `{ANYWHERE} remove /wt/a --commit`, \
                 or discard it with `{ANYWHERE} remove /wt/a --discard-dirty`"
            )
        );
    }

    #[test]
    fn unfinished_names_the_removal_for_its_step() {
        let unfinished = || Refusal::Unfinished { path: wt() };
        let fact = "/wt/a was never populated: Git has no index for it, as after an allocation \
                    killed part-way; remove it with";
        let command = format!("{fact} `{ANYWHERE} remove /wt/a --discard-dirty`");
        let (cli, hook) = at(unfinished(), Some(Step::Remove));
        assert_eq!(cli, format!("{fact} --discard-dirty"));
        assert_eq!(hook, command);
        let (cli, hook) = at(unfinished(), Some(Step::Reuse));
        assert_eq!(cli, command);
        assert_eq!(hook, command);
    }

    #[test]
    fn locks_name_who_releases_them() {
        let locked = |holder, unfinished| Refusal::Locked {
            path: wt(),
            holder,
            unfinished,
        };
        let dead = LockHolder::Simgit {
            pid: Some(42),
            alive: false,
        };
        let fact = "worktree is locked by a simgit process that is no longer running (pid 42): \
                    /wt/a\nrelease the lock with `cd '/repo main' && simgit unlock /wt/a`";
        let (cli, hook) = both(locked(dead.clone(), false));
        assert_eq!(cli, fact);
        assert_eq!(hook, fact);
        let (cli, hook) = both(locked(dead, true));
        let then = format!(
            "{fact}, then remove the unfinished worktree with \
             `{ANYWHERE} remove /wt/a --discard-dirty`"
        );
        assert_eq!(cli, then);
        assert_eq!(hook, then);

        let git = LockHolder::Git {
            reason: Some("reviewing".into()),
        };
        let (cli, hook) = both(locked(git, false));
        let fact = "worktree is locked by Git (reason: reviewing): /wt/a\n\
                    release it with: git worktree unlock /wt/a";
        assert_eq!(cli, fact);
        assert_eq!(hook, fact);
        let (cli, _) = both(locked(LockHolder::Git { reason: None }, false));
        assert_eq!(
            cli,
            "worktree is locked by Git: /wt/a\nrelease it with: git worktree unlock /wt/a"
        );

        let live = LockHolder::Simgit {
            pid: Some(42),
            alive: true,
        };
        let (cli, hook) = both(locked(live, false));
        let fact = "worktree is locked (a command may be running): /wt/a";
        assert_eq!(cli, fact);
        assert_eq!(hook, fact);

        let (cli, hook) = both(Refusal::LockUnreadable {
            lock: PathBuf::from("/repo main/.git/worktrees/a/locked"),
            error: "Permission denied".into(),
        });
        let fact = "worktree is locked, but its lock /repo main/.git/worktrees/a/locked cannot \
                    be read: Permission denied\nGit cannot read or clear it either; if nothing \
                    holds it, remove it with: rm /repo main/.git/worktrees/a/locked";
        assert_eq!(cli, fact);
        assert_eq!(hook, fact);
    }

    #[test]
    fn lock_refusals_keep_run_s_wording() {
        let locked = |holder| Refusal::Locked {
            path: PathBuf::from("/wt/a b"),
            holder,
            unfinished: true,
        };
        let worded = |holder| {
            let (cli, hook) = at(locked(holder), Some(Step::Lock));
            assert_eq!(cli, hook);
            cli
        };
        let git = LockHolder::Git {
            reason: Some("reviewing".into()),
        };
        assert_eq!(
            worded(git),
            "workspace is locked by Git (reason: reviewing): /wt/a b\n\
             release it with: git worktree unlock '/wt/a b'"
        );
        assert!(
            worded(LockHolder::Git { reason: None }).starts_with("workspace is locked by Git: ")
        );
        let dead = LockHolder::Simgit {
            pid: Some(42),
            alive: false,
        };
        assert_eq!(
            worded(dead),
            "workspace is locked by a simgit process that is no longer running (pid 42): /wt/a b\n\
             release the lock with: simgit unlock '/wt/a b'"
        );
        let live = LockHolder::Simgit {
            pid: Some(42),
            alive: true,
        };
        assert_eq!(
            worded(live),
            "workspace is already in use by a running command (pid 42): /wt/a b\n\
             if nothing is running there, release it with: simgit unlock '/wt/a b'"
        );
        let unknown = LockHolder::Simgit {
            pid: None,
            alive: true,
        };
        assert!(worded(unknown).starts_with("workspace is already in use by a running command: "));
    }

    #[test]
    fn unlock_refusals_say_who_holds_the_lock() {
        let locked = |holder| Refusal::Locked {
            path: PathBuf::from("/wt/a b"),
            holder,
            unfinished: false,
        };
        let git = LockHolder::Git {
            reason: Some("reviewing".into()),
        };
        let (cli, _) = at(locked(git), Some(Step::Unlock));
        assert_eq!(
            cli,
            "workspace is locked by Git (reason: reviewing), not by simgit: /wt/a b\n\
             simgit unlock only clears its own locks; release this one with: \
             git worktree unlock '/wt/a b'"
        );
        let (cli, _) = at(locked(LockHolder::Git { reason: None }), Some(Step::Unlock));
        assert!(
            cli.starts_with("workspace is locked by Git, not by simgit"),
            "{cli}"
        );
        let live = LockHolder::Simgit {
            pid: Some(42),
            alive: true,
        };
        let (cli, _) = at(locked(live), Some(Step::Unlock));
        assert_eq!(
            cli,
            "workspace is in use by a running command (pid 42): /wt/a b\n\
             stop that process, then run simgit unlock again"
        );
        let error = anyhow::Error::from(Problem::Relocked {
            path: PathBuf::from("/wt/a"),
        });
        assert_eq!(
            links(&error, Wording::Cli),
            [
                "workspace was locked again while it was being unlocked: /wt/a\n\
              run simgit unlock again to see what holds it"
            ]
        );
    }

    #[test]
    fn registrations_holding_work_name_the_discard() {
        let (cli, hook) = both(Refusal::RegistrationHoldsWork { path: wt() });
        let fact = "the registration of /wt/a holds submodule repositories or refs of its own; \
                    keep them, or discard them with";
        assert_eq!(cli, format!("{fact} --discard-dirty"));
        assert_eq!(
            hook,
            format!("{fact} `{ANYWHERE} remove /wt/a --discard-dirty`")
        );

        let deleted = |branch: Option<&str>| Refusal::DeletedRegistrationHoldsWork {
            path: wt(),
            admin: PathBuf::from("/repo main/.git/worktrees/a"),
            branch: branch.map(str::to_owned),
        };
        let fact = "/wt/a was deleted, but its registration /repo main/.git/worktrees/a still \
                    holds staged changes, a merge, rebase, cherry-pick or revert in progress, \
                    submodule repositories (`modules/`) or refs of its own (`refs/worktree`, \
                    `refs/bisect`, `refs/rewritten`)\ninspect what is staged with \
                    `git --git-dir='/repo main/.git/worktrees/a' diff --cached --stat`, its refs \
                    with `git --git-dir='/repo main/.git/worktrees/a' for-each-ref \
                    refs/worktree/ refs/bisect/ refs/rewritten/`, and its submodule \
                    repositories under /repo main/.git/worktrees/a/modules; or discard all of \
                    it with";
        let hook_discard = format!("{fact} `{ANYWHERE} remove /wt/a --discard-dirty`");
        let (cli, hook) = at(deleted(Some("agent/x")), Some(Step::Remove));
        assert_eq!(cli, format!("{fact} --discard-dirty"));
        assert_eq!(hook, hook_discard);
        let (cli, hook) = at(deleted(Some("agent/x")), Some(Step::Reattach));
        assert_eq!(
            cli,
            format!("{fact} `simgit remove agent/x --discard-dirty`")
        );
        assert_eq!(hook, hook_discard);
        let (cli, _) = at(deleted(None), Some(Step::Reattach));
        assert_eq!(cli, format!("{fact} `simgit remove /wt/a --discard-dirty`"));
    }

    #[test]
    fn unreached_heads_name_the_branch_to_keep_and_the_next_step() {
        let unreached = |gitfile| Refusal::UnreachedCommits {
            path: wt(),
            head: Some("abc123".into()),
            gitfile,
            main_checkout: main_checkout(),
        };
        let fact = "/wt/a is detached at a commit no branch or tag reaches; removing it would \
                    lose that work. Keep it with";
        let (cli, hook) = at(unreached(true), Some(Step::Remove));
        assert_eq!(
            cli,
            format!("{fact} `git -C /wt/a branch <name>`, then remove it")
        );
        assert_eq!(
            hook,
            format!(
                "{fact} `git -C /wt/a branch <name>`, then remove it with \
                 `{ANYWHERE} remove /wt/a`"
            )
        );
        let (cli, hook) = at(unreached(false), Some(Step::Reattach));
        let then = format!("{fact} `git -C '/repo main' branch <name> abc123`, then run again");
        assert_eq!(cli, then);
        assert_eq!(hook, then);
    }

    #[test]
    fn detached_commit_names_the_branch_first() {
        let (cli, _) = both(Refusal::DetachedCommit { path: wt() });
        assert_eq!(
            cli,
            "/wt/a is detached, so --commit would make a commit no branch reaches\n\
             keep the work by creating a branch with `git -C /wt/a switch -c <name>`, \
             then removing the worktree with `--commit`"
        );
    }

    #[test]
    fn unreadable_sparse_checkouts_name_the_recovery() {
        let sparse = |quoted| Refusal::SparseUnreadable { path: wt(), quoted };
        let fact = "cannot read the sparse checkout of /wt/a";
        let cli_recovery = "pass --sparse with the directories to check out";
        let hook_recovery = format!(
            "drop its registration with `{ANYWHERE} remove /wt/a`, then create the worktree again"
        );
        let (cli, hook) = both(sparse(false));
        let cone = format!(
            "{fact}: its sparse checkout is not in cone mode, so --sparse cannot recreate it;"
        );
        assert_eq!(cli, format!("{cone} {cli_recovery}"));
        assert_eq!(hook, format!("{cone} {hook_recovery}"));
        let (cli, hook) = both(sparse(true));
        assert_eq!(
            cli,
            format!("{fact}: a directory name is quoted; {cli_recovery}")
        );
        assert_eq!(
            hook,
            format!("{fact}: a directory name is quoted; {hook_recovery}")
        );
    }

    #[test]
    fn branch_refusals_name_the_simgit_command_for_the_branch() {
        let branch = || "agent/x".to_owned();
        let pinned = [
            (
                Refusal::BranchExists { branch: branch() },
                "branch 'agent/x' already exists\n\
                 check it out with: simgit add --attach agent/x, \
                 or run a command in it with: simgit run agent/x -- <command>",
            ),
            (
                Refusal::BranchMissing { branch: branch() },
                "branch 'agent/x' does not exist\ncreate it with: simgit add agent/x",
            ),
            (
                Refusal::BranchCheckedOut {
                    branch: branch(),
                    at: wt(),
                },
                "branch 'agent/x' is already checked out at /wt/a\n\
                 run a command in it with: simgit run agent/x -- <command>",
            ),
            (
                Refusal::Unmerged { branch: branch() },
                "branch 'agent/x' is not fully merged: deleting it would drop commits\n\
                 merge it first, or delete it with the work by adding --delete-unmerged",
            ),
            (
                Refusal::PrimaryBranch {
                    branch: "main".to_owned(),
                },
                "refusing to delete primary branch 'main'",
            ),
        ];
        for (refusal, text) in pinned {
            assert_eq!(both(refusal), (text.to_owned(), text.to_owned()));
        }
    }

    #[test]
    fn target_refusals_keep_their_text() {
        let pinned = [
            (
                Refusal::Occupied { path: wt() },
                "worktree path already exists: /wt/a",
            ),
            (
                Refusal::MainCheckout { path: wt() },
                "/wt/a is the main checkout, not a worktree",
            ),
            (
                Refusal::Detached { path: wt() },
                "--delete-branch needs a branch: /wt/a is detached",
            ),
            (
                Refusal::NotAWorktree { path: wt() },
                "/wt/a is not a worktree of this repository, and it is not empty\n\
                 simgit does not delete directories it does not manage; inspect it and \
                 remove it yourself",
            ),
            (
                Refusal::ClaimHeld {
                    what: Claim::Path(wt()),
                },
                "another simgit is already creating a worktree at /wt/a\n\
                 wait for it to finish, or allocate a different path",
            ),
            (
                Refusal::ClaimHeld {
                    what: Claim::Branch("agent/x".to_owned()),
                },
                "another simgit is already creating a worktree for branch 'agent/x'\n\
                 wait for it to finish, then work in that worktree",
            ),
            (
                Refusal::CowUnavailable,
                "no CoW method available: reflink cloning is unsupported here and \
                 fuse-overlayfs is not installed. Omit --require-cow to use a normal \
                 Git checkout, or install fuse-overlayfs.",
            ),
        ];
        for (refusal, text) in pinned {
            assert_eq!(both(refusal), (text.to_owned(), text.to_owned()));
        }
    }

    #[test]
    fn problems_name_the_flag_or_command_that_helps() {
        use crate::worktree::error::Problem;
        let pinned = [
            (
                Problem::SparseOverlay,
                "--sparse is not supported by the fuse-overlayfs backend: the lower \
                 layer is the whole baseline, so nothing is saved by narrowing the \
                 view. Use SIMGIT_POPULATE=reflink or =checkout.",
            ),
            (
                Problem::CheckoutWithoutCow,
                "SIMGIT_POPULATE=checkout conflicts with --require-cow",
            ),
            (
                Problem::SparseNotADirectory {
                    directory: "docs".to_owned(),
                },
                "--sparse docs is not a directory in this commit",
            ),
            (
                Problem::SparseEmpty,
                "--sparse needs a directory inside the repository",
            ),
            (
                Problem::SparseOutside {
                    entry: "../up".to_owned(),
                },
                "--sparse ../up must be a path inside the repository",
            ),
            (
                Problem::BaselineIncomplete {
                    path: PathBuf::from("/repo/.git/simgit/baselines/x"),
                },
                "cached baseline /repo/.git/simgit/baselines/x is incomplete; \
                 run `simgit prune --all`",
            ),
            (
                Problem::NoWorktreeRoot {
                    home: PathBuf::from("/"),
                },
                "/ has no parent directory for worktrees; pass --path or set SIMGIT_WORKTREE_ROOT",
            ),
        ];
        for (problem, text) in pinned {
            let error = anyhow::Error::from(problem);
            assert_eq!(links(&error, Wording::Cli), [text]);
            assert_eq!(links(&error, Wording::Hook), [text]);
        }
        let error = anyhow::Error::from(Problem::BranchKept {
            branch: "agent/x".to_owned(),
            cause: anyhow::anyhow!("branch 'agent/x' is not fully merged"),
        });
        assert_eq!(
            links(&error, Wording::Cli),
            [
                "the worktree is removed, but branch agent/x was not deleted; \
                 retry with `simgit remove agent/x --delete-branch`",
                "branch 'agent/x' is not fully merged",
            ]
        );

        // The cause stays in the chain, a refusal in it worded too.
        let cause = anyhow::Error::from(Refused {
            refusal: Refusal::Occupied { path: wt() },
            main_checkout: main_checkout(),
            step: None,
        });
        let error = anyhow::Error::from(Problem::StillLocked {
            path: wt(),
            context: "detach failed overlay: busy; workspace retained for recovery; ".to_owned(),
            cause,
        });
        assert_eq!(
            links(&error, Wording::Cli),
            [
                "detach failed overlay: busy; workspace retained for recovery; \
                 the worktree is still locked; release it with: simgit unlock /wt/a",
                "worktree path already exists: /wt/a",
            ]
        );
        assert!(crate::worktree::error::refusal_of(&error).is_some());
    }

    #[test]
    fn a_failure_that_followed_another_is_worded_in_place() {
        use crate::worktree::error::{also_failed, Problem};
        let unlock = anyhow::Error::from(Problem::StillLocked {
            path: wt(),
            context: String::new(),
            cause: anyhow::anyhow!("remove the lock: Permission denied"),
        });
        let error = also_failed(anyhow::anyhow!("hook failed"), "", unlock);
        assert_eq!(
            links(&error, Wording::Cli),
            [
                "the worktree is still locked; release it with: simgit unlock /wt/a: \
                 remove the lock: Permission denied",
                "hook failed",
            ]
        );
    }
}
