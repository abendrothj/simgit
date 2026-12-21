//! Fetching a pull request's head into a temporary ref, and removing the refs a
//! killed fetch left behind.

use super::locks::{process_alive, temp_owner};
use super::repo::{
    git_common_command, git_failure, git_output_common, output_retrying_half_written_registration,
};
use super::{Error, Repo, RepoContext};
use anyhow::{bail, Result};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::Stdio;

/// Where a fetch lands: `<pid>-<uuid>` under this prefix, so that `prune`
/// can tell a killed create's ref from a running one's.
const FETCH_REFS: &str = "refs/simgit/fetch/";

impl Repo {
    /// Fetch pull request `number`'s head from the `origin` remote and return
    /// its commit, for a worktree to start from: GitHub's `pull/<n>/head`, else
    /// GitLab's `merge-requests/<n>/head`. No ref is left behind, and no
    /// credential prompt is shown: one that would be needed fails the fetch.
    pub fn fetch_pull_request(&self, number: u64) -> crate::worktree::Result<String> {
        self.context()
            .and_then(|repo| fetch_change(repo, &number.to_string()))
            .map_err(Error::new)
    }
}

/// Fetch a change's head from origin as Claude Code does natively, trying the
/// GitHub ref and then the GitLab one, and return its commit.
///
/// Each fetch lands in its own temporary ref: the shared `FETCH_HEAD` would let
/// two parallel creates for different changes read each other's commit.
pub(crate) fn fetch_change(repo: &RepoContext, number: &str) -> Result<String> {
    for remote_ref in [
        format!("pull/{number}/head"),
        format!("merge-requests/{number}/head"),
    ] {
        let temporary = format!(
            "{FETCH_REFS}{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        );
        let fetched = fetch_ref(repo, &format!("+{remote_ref}:{temporary}"))?;
        if !fetched.status.success() {
            let complaint = String::from_utf8_lossy(&fetched.stderr);
            // Only a ref the remote lacks means "try the other forge's ref".
            if complaint.contains("couldn't find remote ref") {
                continue;
            }
            bail!(
                "pull request {number}: fetching {remote_ref} from origin failed: {}",
                fetch_complaint(&complaint)
            );
        }
        let commit = git_output_common(
            repo,
            ["rev-parse", "--verify", &format!("{temporary}^{{commit}}")],
        )?;
        let deleted = git_output_common(repo, ["update-ref", "-d", &temporary])?;
        if !commit.status.success() {
            return Err(git_failure("read the fetched commit", &commit));
        }
        if !deleted.status.success() {
            return Err(git_failure("delete the temporary fetch ref", &deleted));
        }
        return Ok(String::from_utf8_lossy(&commit.stdout).trim().to_owned());
    }
    bail!(
        "pull request {number}: neither pull/{number}/head nor merge-requests/{number}/head could be fetched from origin"
    )
}

/// Delete the fetch refs that creates killed before deleting them left, once
/// the process each names is gone; a running one's, and one that names no
/// process, are kept. Best effort, like `remove_dead_pending`.
pub(crate) fn remove_dead_fetch_refs(repo: &RepoContext) {
    let Ok(listed) = git_output_common(repo, ["for-each-ref", "--format=%(refname)", FETCH_REFS])
    else {
        return;
    };
    let dead: String = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter(|reference| {
            reference
                .strip_prefix(FETCH_REFS)
                .and_then(|name| temp_owner(name, '-'))
                .is_some_and(|pid| !process_alive(pid))
        })
        .map(|reference| format!("delete {reference}\n"))
        .collect();
    if !listed.status.success() || dead.is_empty() {
        return;
    }
    // One transaction for them all rather than a `git` per ref.
    let mut command = git_common_command(repo);
    command
        .args(["update-ref", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Ok(mut child) = command.spawn() {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(dead.as_bytes());
        }
        let _ = child.wait();
    }
}

/// `git fetch origin <refspec>`, retried when its connectivity check died on a
/// worktree registration another allocation was half-way through writing.
fn fetch_ref(repo: &RepoContext, refspec: &str) -> Result<std::process::Output> {
    // No terminal prompt: a credential request must fail, not hang the hook.
    // Git's own prompts obey the variable; ssh's need the terminal gone.
    let mut command = git_common_command(repo);
    // SAFETY: between fork and exec the closure only calls `setsid`, which is
    // async-signal-safe, and reads `errno`.
    unsafe {
        command.pre_exec(|| match crate::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    command.env("GIT_TERMINAL_PROMPT", "0").args([
        "fetch",
        "--quiet",
        "--no-write-fetch-head",
        "origin",
        refspec,
    ]);
    output_retrying_half_written_registration(&mut command)
}

/// The line of a failed fetch's stderr that says what went wrong: Git's first
/// `fatal:` line, since the last is often advice such as "and the repository
/// exists.".
fn fetch_complaint(stderr: &str) -> &str {
    let mut lines = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    lines
        .clone()
        .find(|line| line.starts_with("fatal:"))
        .or_else(|| lines.next_back())
        .unwrap_or("no error output")
}

#[cfg(test)]
mod tests {
    use crate::worktree::repo::git_output_at;
    use crate::worktree::test_support::{git, Fixture};
    use crate::worktree::Repo;
    use anyhow::Result;

    /// A pull request's head is fetched from origin and its temporary ref
    /// deleted; one origin lacks is an error.
    #[test]
    fn fetch_pull_request_returns_the_head_commit() -> Result<()> {
        let fixture = Fixture::new()?;
        let origin = fixture.root.join("origin.git");
        let origin_arg = origin.to_str().expect("utf-8 path");
        git(&fixture.repo, ["clone", "-q", "--bare", ".", origin_arg])?;
        git(&fixture.repo, ["remote", "add", "origin", origin_arg])?;
        git(
            &fixture.repo,
            ["commit", "-q", "--allow-empty", "-m", "change"],
        )?;
        git(
            &fixture.repo,
            ["push", "-q", "origin", "HEAD:refs/pull/7/head"],
        )?;
        let head = git_output_at(&fixture.repo, ["rev-parse", "HEAD"])?.stdout;
        git(&fixture.repo, ["reset", "-q", "--hard", "HEAD~"])?;
        let repo = Repo::discover(&fixture.repo)?;

        assert_eq!(repo.fetch_pull_request(7)?, String::from_utf8(head)?.trim());
        assert!(repo.fetch_pull_request(9).is_err());
        let left = git_output_at(&fixture.repo, ["for-each-ref", "refs/simgit/"])?.stdout;
        assert!(left.is_empty(), "{}", String::from_utf8_lossy(&left));
        Ok(())
    }
}
