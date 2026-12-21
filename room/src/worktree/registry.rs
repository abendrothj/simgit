//! Reading Git's worktree registry: `list`, target lookup, markers.

use super::doctor::StaleRegistration;
use super::error::LockHolder;
use super::locks::{holder_at, lock_present, worktree_lock_path, RegistryLock};
use super::maintenance::registered_worktree;
#[cfg(feature = "cli")]
use super::repo::absolute_path;
use super::repo::{canonical_path, git_failure, git_output_at, git_output_common};
use super::{overlay, Mode, Repo, RepoContext, Target};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

/// Run git on the registration `admin`, from the main checkout.
pub(super) fn git_at_admin(repo: &RepoContext, admin: &Path, args: &[&str]) -> Result<Output> {
    Command::new("git")
        .current_dir(&repo.main_worktree)
        .arg(format!("--git-dir={}", admin.display()))
        .args(args)
        .output()
        .context("run git")
}

/// A registration's HEAD: the branch ref it names, or the commit it holds.
pub(super) enum AdminHead {
    Branch(String),
    Detached(String),
}

/// Read the HEAD of the registration `admin` through Git, never from its
/// `HEAD` file: under reftable that file is a stub naming
/// `refs/heads/.invalid`, detached or not. A HEAD Git cannot read is an error.
pub(super) fn admin_head(repo: &RepoContext, admin: &Path) -> Result<AdminHead> {
    let symbolic = git_at_admin(repo, admin, &["symbolic-ref", "-q", "HEAD"])?;
    match symbolic.status.code() {
        Some(0) => Ok(AdminHead::Branch(
            String::from_utf8(symbolic.stdout)?.trim().to_owned(),
        )),
        Some(1) => {
            let commit = git_at_admin(
                repo,
                admin,
                &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
            )?;
            if !commit.status.success() {
                return Err(git_failure("git rev-parse HEAD", &commit));
            }
            Ok(AdminHead::Detached(
                String::from_utf8(commit.stdout)?.trim().to_owned(),
            ))
        }
        _ => Err(git_failure("git symbolic-ref HEAD", &symbolic)),
    }
}

pub(crate) fn short_branch(reference: &str) -> &str {
    reference.strip_prefix("refs/heads/").unwrap_or(reference)
}

/// Whether a removal target names a filesystem location rather than a branch.
/// Branch names may contain slashes, so only the spellings Git rejects as ref
/// names — absolute and explicitly relative paths — are decided here.
#[cfg(feature = "cli")]
pub(super) fn spec_is_path(spec: &str) -> bool {
    Path::new(spec).is_absolute()
        || spec == "."
        || spec == ".."
        || spec.starts_with("./")
        || spec.starts_with("../")
        || spec.starts_with('~')
}

/// What a user-supplied worktree reference resolved to.
pub(super) enum TargetLookup {
    /// A live worktree: an existing registered path, or the worktree checked
    /// out on a branch.
    Found(PathBuf),
    /// A directory that exists where a worktree used to be, but that Git no
    /// longer registers — the residue of an interrupted teardown.
    Stray(PathBuf),
    /// A registered worktree whose directory was deleted by hand; see
    /// `registration_gone`.
    Gone(PathBuf),
    /// The reference names no worktree: an already-removed path, or a branch
    /// that has no worktree.
    Absent(String),
}

/// Resolve a user-supplied worktree reference — an explicit path, a branch
/// name, or (when omitted) the worktree containing the current directory — to
/// an absolute worktree path.
#[cfg(feature = "cli")]
pub(super) fn lookup_worktree_target(
    repo: &RepoContext,
    target: Option<&str>,
) -> Result<TargetLookup> {
    // No target is the worktree the caller stands in: no listing, which a
    // broken registration elsewhere could make fail.
    if target.is_none() {
        return Ok(TargetLookup::Found(repo.top_level.clone()));
    }
    lookup_worktree_target_in(repo, &list_worktrees(repo)?, target)
}

/// `lookup_worktree_target` against a listing of the registry already made,
/// so a caller that needs the entry too lists it once. The reference is tried
/// as a path first, then as a branch.
#[cfg(feature = "cli")]
pub(super) fn lookup_worktree_target_in(
    repo: &RepoContext,
    entries: &[WorktreeEntry],
    target: Option<&str>,
) -> Result<TargetLookup> {
    let Some(spec) = target else {
        return Ok(TargetLookup::Found(repo.top_level.clone()));
    };
    let by_path = lookup_path(repo, entries, &absolute_path(PathBuf::from(spec))?);
    if matches!(by_path, TargetLookup::Found(_) | TargetLookup::Gone(_)) {
        return Ok(by_path);
    }
    // An unregistered directory must not shadow a branch of the same name.
    Ok(match (lookup_branch(repo, entries, spec), by_path) {
        (TargetLookup::Absent(_), TargetLookup::Stray(path)) => TargetLookup::Stray(path),
        (TargetLookup::Absent(_), _) => TargetLookup::Absent(spec.to_owned()),
        (by_branch, _) => by_branch,
    })
}

/// What `target` names, against a listing of the registry already made.
pub(super) fn lookup_target(
    repo: &RepoContext,
    entries: &[WorktreeEntry],
    target: &Target,
) -> TargetLookup {
    match target {
        Target::Path(path) => lookup_path(repo, entries, path),
        Target::Branch(branch) => lookup_branch(repo, entries, branch),
    }
}

/// What the absolute `path` is: a registered worktree, live or deleted by
/// hand, a directory Git no longer registers, or nothing.
fn lookup_path(repo: &RepoContext, entries: &[WorktreeEntry], path: &Path) -> TargetLookup {
    let canonical = canonical_path(path);
    if path.exists() {
        match is_registered_worktree(repo, entries, &canonical) {
            true => TargetLookup::Found(canonical),
            false => TargetLookup::Stray(canonical),
        }
    } else if registration_gone(repo, &canonical)
        && is_registered_worktree(repo, entries, &canonical)
    {
        TargetLookup::Gone(canonical)
    } else {
        TargetLookup::Absent(path.display().to_string())
    }
}

/// The worktree `branch` is checked out in, live or deleted by hand.
fn lookup_branch(repo: &RepoContext, entries: &[WorktreeEntry], branch: &str) -> TargetLookup {
    if let Some(path) = path_for_branch(entries, branch) {
        return match registration_gone(repo, &path) {
            true => TargetLookup::Gone(path),
            false => TargetLookup::Found(path),
        };
    }
    match overlay::worktree_for_branch(repo, branch) {
        Some(path) => TargetLookup::Found(path),
        None => TargetLookup::Absent(branch.to_owned()),
    }
}

/// Whether `path` is still a registered worktree of this repository.
///
/// Existence is not the test. A `git worktree remove` that deleted the
/// registration but could not unlink the directory leaves a shell behind, and
/// treating that as a live worktree makes every later command interrogate a
/// checkout Git has already forgotten.
fn is_registered_worktree(repo: &RepoContext, entries: &[WorktreeEntry], path: &Path) -> bool {
    entries
        .iter()
        .any(|entry| canonical_path(&entry.path).as_path() == path)
        || overlay::state(repo, path).is_some()
}

/// Whether a worktree's directory is gone while its registration stays: what
/// `rm -rf` leaves. An unreadable path is not gone, and neither is an overlay,
/// which `simgit repair` remounts from the state it keeps elsewhere.
pub(crate) fn registration_gone(repo: &RepoContext, path: &Path) -> bool {
    matches!(path.try_exists(), Ok(false)) && overlay::state(repo, path).is_none()
}

/// Find the worktree checked out on `branch`, if any, via Git's registry.
pub(crate) fn worktree_path_for_branch(
    repo: &RepoContext,
    branch: &str,
) -> Result<Option<PathBuf>> {
    Ok(path_for_branch(&list_worktrees(repo)?, branch))
}

/// `worktree_path_for_branch` against a listing already made.
fn path_for_branch(entries: &[WorktreeEntry], branch: &str) -> Option<PathBuf> {
    let wanted = format!("refs/heads/{branch}");
    entries
        .iter()
        .find(|entry| entry.branch.as_deref() == Some(wanted.as_str()))
        .map(|entry| entry.path.clone())
}

/// A worktree of the repository, as `Repo::list` reports it.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Worktree {
    /// As Git records it; the main checkout's is its working tree.
    pub path: PathBuf,
    /// The branch checked out; `None` when detached, and for a bare repository.
    pub branch: Option<String>,
    /// The commit checked out; `None` for a bare repository.
    pub head: Option<String>,
    /// The main checkout, always listed first.
    pub main: bool,
    pub bare: bool,
    pub ephemeral: bool,
    /// How simgit populated it; `None` for the main checkout and for
    /// worktrees simgit did not create.
    pub mode: Option<Mode>,
    /// Time since it was last touched: its index's modification time, else
    /// its directory's; `Duration::MAX` when neither can be read.
    pub idle: Duration,
    pub lock: Option<Lock>,
    /// Git's reason to prune its registration, in Git's words (empty when it
    /// gives none): `git worktree prune` would drop it.
    pub prunable: Option<String>,
    /// Its directory was deleted by hand; the registration remains.
    pub gone: bool,
}

/// A worktree's lock.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct Lock {
    /// Who holds it; `None` when its file cannot be read.
    pub holder: Option<LockHolder>,
    /// Its reason as Git reports it; `None` when it has none, or Git does not
    /// see the lock (the main checkout's, or one it cannot read).
    pub reason: Option<String>,
}

impl Repo {
    /// Every worktree of the repository, the main checkout first.
    pub fn list(&self) -> crate::worktree::Result<Vec<Worktree>> {
        self.context()
            .and_then(list_in)
            .map_err(crate::worktree::Error::new)
    }
}

/// `Repo::list`, for callers inside the crate.
pub(crate) fn list_in(repo: &RepoContext) -> Result<Vec<Worktree>> {
    let records = list_records(repo)?;
    // Every registration's admin dir in one read, so listing spawns no `git`
    // per worktree.
    let admins = admin_dirs(repo);
    Ok(records
        .into_iter()
        .map(|record| worktree_of(repo, &admins, record))
        .collect())
}

fn worktree_of(repo: &RepoContext, admins: &HashMap<PathBuf, PathBuf>, record: Record) -> Worktree {
    let Record {
        entry,
        bare,
        locked,
        prunable,
    } = record;
    let path = entry.path;
    let admin = admins
        .get(&canonical_path(&path))
        .cloned()
        .or_else(|| overlay::admin_dir(repo, &path));
    // The main worktree has no admin dir; only `run`'s lock can be there.
    let lock_file = match &admin {
        Some(admin) => Some(admin.join("locked")),
        None => worktree_lock_path(repo, &path).ok(),
    };
    let lock = lock_file
        .filter(|file| lock_present(file))
        .map(|file| Lock {
            holder: holder_at(repo, &file).ok().flatten(),
            reason: locked.filter(|reason| !reason.is_empty()),
        });
    let overlay = admin.as_deref().and_then(overlay::read_state);
    let mode = match (&admin, &overlay) {
        (Some(_), Some(_)) => Some(Mode::Overlay),
        (Some(admin), None) => fs::read_to_string(admin.join("simgit-mode"))
            .ok()
            .and_then(|recorded| Mode::from_label(recorded.trim())),
        (None, _) => None,
    };
    Worktree {
        branch: entry.branch.map(|branch| short_branch(&branch).to_owned()),
        head: entry.head,
        main: entry.is_main,
        bare,
        ephemeral: admin_is_ephemeral(admin.as_deref()),
        mode,
        idle: worktree_idle(admin.as_deref(), &path),
        lock,
        prunable,
        // `registration_gone`, without searching the registrations again.
        gone: matches!(path.try_exists(), Ok(false)) && overlay.is_none(),
        path,
    }
}

/// A linked worktree as reported by `git worktree list --porcelain`.
pub(crate) struct WorktreeEntry {
    pub(crate) path: PathBuf,
    pub(crate) head: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) is_main: bool,
}

/// `git worktree list --porcelain -z`, which reads every registration.
pub(super) fn git_worktree_list(repo: &RepoContext) -> Result<Output> {
    let _registry = RegistryLock::shared(repo)?;
    git_output_common(repo, ["worktree", "list", "--porcelain", "-z"])
}

pub(crate) fn list_worktrees(repo: &RepoContext) -> Result<Vec<WorktreeEntry>> {
    Ok(list_records(repo)?
        .into_iter()
        .map(|record| record.entry)
        .collect())
}

/// One record of `git worktree list --porcelain -z`: the entry, and the
/// fields only `list` reports.
struct Record {
    entry: WorktreeEntry,
    bare: bool,
    /// Git's lock reason, empty when it gives none.
    locked: Option<String>,
    /// Git's reason to prune, empty when it gives none.
    prunable: Option<String>,
}

fn list_records(repo: &RepoContext) -> Result<Vec<Record>> {
    let output = git_worktree_list(repo)?;
    if !output.status.success() {
        return Err(git_failure("git worktree list --porcelain", &output));
    }
    let mut records = parse_worktree_list(&output.stdout);
    // Git names a submodule's git dir here; the main-checkout guards need its checkout.
    if let Some(main) = records.first_mut() {
        main.entry.path = repo.main_worktree.clone();
    }
    Ok(records)
}

/// Parse `git worktree list --porcelain -z`; the first record is the main one.
fn parse_worktree_list(stdout: &[u8]) -> Vec<Record> {
    use std::os::unix::ffi::OsStrExt;
    let mut records = Vec::new();
    let mut current: Option<Record> = None;
    for line in stdout.split(|&byte| byte == 0) {
        let (key, raw) = match line.iter().position(|&byte| byte == b' ') {
            Some(space) => (&line[..space], &line[space + 1..]),
            None => (line, &b""[..]),
        };
        let key = String::from_utf8_lossy(key);
        // Paths stay as Git wrote them: a lossy decode could make two one.
        let value = String::from_utf8_lossy(raw);
        if key.is_empty() || key == "worktree" {
            records.extend(current.take());
        }
        if key == "worktree" {
            let entry = WorktreeEntry {
                path: PathBuf::from(std::ffi::OsStr::from_bytes(raw)),
                head: None,
                branch: None,
                is_main: records.is_empty(),
            };
            current = Some(Record {
                entry,
                bare: false,
                locked: None,
                prunable: None,
            });
            continue;
        }
        let Some(record) = current.as_mut() else {
            continue;
        };
        match key.as_ref() {
            "HEAD" => record.entry.head = Some(value.into_owned()),
            "branch" => record.entry.branch = Some(value.into_owned()),
            "bare" => record.bare = true,
            "locked" => record.locked = Some(value.into_owned()),
            "prunable" => record.prunable = Some(value.into_owned()),
            _ => {}
        }
    }
    records.extend(current);
    records
}

pub(crate) fn worktree_admin_dir(worktree: &Path) -> Result<PathBuf> {
    overlay::live_git_dir(worktree)
        .with_context(|| format!("{} names no git dir", worktree.display()))
}

pub(crate) fn mark_ephemeral(worktree: &Path) -> Result<()> {
    let admin = worktree_admin_dir(worktree)?;
    fs::write(admin.join("simgit-ephemeral"), b"").context("write ephemeral marker")?;
    Ok(())
}

/// Record how a worktree was populated, so `list` can answer the question the
/// whole tool exists for — is this checkout actually sharing disk? — long
/// after the creating command printed it.
pub(super) fn mark_mode(worktree: &Path, mode: Mode) -> Result<()> {
    let admin = worktree_admin_dir(worktree)?;
    fs::write(admin.join("simgit-mode"), mode.label()).context("write mode marker")?;
    Ok(())
}

/// Every registration's admin dir, keyed by the worktree its `gitdir` names.
/// Read once, so listing spawns no `git` per worktree; an entry that cannot be
/// read is left out, and `listed` finds that worktree's admin dir as before.
pub(crate) fn admin_dirs(repo: &RepoContext) -> HashMap<PathBuf, PathBuf> {
    let mut admins = HashMap::new();
    let Ok(entries) = fs::read_dir(repo.common_git_dir.join("worktrees")) else {
        return admins;
    };
    for admin in entries.flatten().map(|entry| entry.path()) {
        if let Ok(Some(worktree)) = registered_worktree(&admin) {
            admins.entry(worktree).or_insert(admin);
        }
    }
    admins
}

/// Whether the worktree whose admin dir is `admin` is marked ephemeral; one
/// with no admin dir is not.
pub(super) fn admin_is_ephemeral(admin: Option<&Path>) -> bool {
    admin.is_some_and(|admin| admin.join("simgit-ephemeral").is_file())
}

/// Time since the worktree was last touched, approximated by the mtime of its
/// index (updated on add/commit/checkout), falling back to the directory mtime.
/// The index is found through the registry, so a deleted worktree ages too.
/// With neither to read nothing records activity, so it counts as idle; gc's
/// lock and uncommitted-work checks still decide whether it can go.
/// `admin` is the worktree's admin dir, `None` when it has none.
pub(super) fn worktree_idle(admin: Option<&Path>, worktree: &Path) -> Duration {
    let index = admin.map(|a| a.join("index"));
    let probe = match index {
        Some(index) if index.is_file() => index,
        _ => worktree.to_path_buf(),
    };

    match fs::metadata(&probe).and_then(|meta| meta.modified()) {
        // A modification time in the future is a write just now on a skewed clock.
        Ok(modified) => SystemTime::now()
            .duration_since(modified)
            .unwrap_or(Duration::ZERO),
        Err(_) => Duration::MAX,
    }
}

pub(super) fn stale_worktree_registrations(output: &[u8]) -> Vec<StaleRegistration> {
    parse_worktree_list(output)
        .into_iter()
        .filter_map(|record| {
            let reason = record.prunable?;
            Some(StaleRegistration {
                path: record.entry.path,
                reason,
            })
        })
        .collect()
}

pub(crate) fn worktree_dirty(worktree: &Path) -> Result<bool> {
    // Untracked files count whatever `status.showUntrackedFiles` says: an
    // overlay's teardown deletes them itself.
    let output = git_output_at(
        worktree,
        ["status", "--porcelain", "--untracked-files=normal"],
    )?;
    if !output.status.success() {
        return Err(git_failure("git status --porcelain", &output));
    }
    Ok(!output.stdout.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::add::WorktreeKind;
    use crate::worktree::repo::{canonical_path, discover_repo, resolve_commit};
    use crate::worktree::test_support::{add_git_worktree, Fixture};
    use anyhow::Result;
    use std::fs;

    /// Git run in a directory whose `.git` is no repository looks further up;
    /// an enclosing repository must not answer for the worktree.
    #[test]
    fn worktree_dirty_never_asks_an_enclosing_repository() -> Result<()> {
        let fixture = Fixture::new()?;
        let inside = fixture.repo.join("mountpoint");
        fs::create_dir_all(inside.join(".git"))?;
        fs::write(fixture.repo.join(".git/info/exclude"), "mountpoint/\n")?;
        assert!(worktree_dirty(&inside).is_err());
        // Reached through a symlink from elsewhere, Git still stops above it.
        let link = fixture.root.join("link");
        std::os::unix::fs::symlink(&inside, &link)?;
        assert!(worktree_dirty(&link).is_err());
        Ok(())
    }

    #[test]
    fn list_reports_each_worktree_as_it_is() -> Result<()> {
        use crate::worktree::test_support::git;
        use crate::worktree::{AddOptions, Checkout, NewBranch, Repo};
        let fixture = Fixture::new()?;
        let repo = Repo::discover(&fixture.repo)?;
        let add = |checkout, name: &str, ephemeral| -> Result<PathBuf> {
            let mut options = AddOptions::new(checkout);
            options.path = Some(fixture.root.join(name));
            options.ephemeral = ephemeral;
            Ok(repo.add(&options)?.path)
        };
        let named = |name: &str| Checkout::New(NewBranch::Named(name.into()));
        let ephemeral = add(named("eph"), "eph", true)?;
        let detached = add(Checkout::Detached, "detached", false)?;
        let why = add(named("why"), "why", false)?;
        let quoted = why.to_str().expect("UTF-8 path");
        git(
            &fixture.repo,
            ["worktree", "lock", "--reason", "busy here", quoted],
        )?;
        let stranded = add(named("stranded"), "stranded", false)?;
        let mut child = Command::new("sh").args(["-c", "exit 0"]).spawn()?;
        let dead_pid = child.id() as i32;
        child.wait()?;
        let text = format!("simgit: workspace in use (pid {dead_pid})");
        let admin = fixture.repo.join(".git/worktrees/stranded");
        fs::write(admin.join("locked"), format!("{text}\n"))?;
        let gone = add(named("gone"), "gone", false)?;
        fs::remove_dir_all(&gone)?;

        let listed = repo.list()?;
        let find = |path: &Path| {
            let path = canonical_path(path);
            listed
                .iter()
                .find(|worktree| canonical_path(&worktree.path) == path)
                .expect("listed")
        };
        let main = &listed[0];
        assert!(main.main && !main.bare && !main.ephemeral && !main.gone);
        assert_eq!((main.mode, &main.lock), (None, &None));
        assert_eq!(listed.iter().filter(|worktree| worktree.main).count(), 1);

        let worktree = find(&ephemeral);
        assert!(worktree.ephemeral && worktree.mode.is_some());
        assert_eq!(worktree.branch.as_deref(), Some("eph"));
        assert!(worktree.idle < Duration::from_secs(600));
        assert_eq!((&worktree.lock, &worktree.prunable), (&None, &None));

        let worktree = find(&detached);
        assert_eq!(worktree.branch, None);
        assert!(worktree.head.is_some() && !worktree.ephemeral);

        let lock = find(&why).lock.clone().expect("locked");
        assert_eq!(lock.reason.as_deref(), Some("busy here"));
        let reason = Some("busy here".to_owned());
        assert_eq!(lock.holder, Some(LockHolder::Git { reason }));

        let lock = find(&stranded).lock.clone().expect("locked");
        assert_eq!(lock.reason.as_deref(), Some(text.as_str()));
        let pid = Some(dead_pid);
        let alive = false;
        assert_eq!(lock.holder, Some(LockHolder::Simgit { pid, alive }));

        let worktree = find(&gone);
        assert!(worktree.gone && worktree.prunable.is_some());
        Ok(())
    }

    /// Git registers paths as bytes: a lossy decode turns byte 0xff into the
    /// replacement character, so two worktrees would come back as one path.
    #[test]
    fn worktree_paths_keep_bytes_that_are_not_utf8() {
        let listing = b"worktree /main\0HEAD 1\0\0worktree /a\xff\0HEAD 2\0\0\
                        worktree /a\xef\xbf\xbd\0HEAD 3\0\0";
        let paths: Vec<_> = parse_worktree_list(listing)
            .into_iter()
            .map(|record| record.entry.path)
            .collect();
        assert_eq!(paths.len(), 3);
        assert_ne!(paths[1], paths[2]);
    }

    #[test]
    fn registry_identifies_main_when_invoked_from_linked_worktree() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let target = fixture.root.join("linked");
        add_git_worktree(
            &repo,
            "linked",
            &target,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        let entries = list_worktrees(&discover_repo(&target)?)?;
        assert!(entries[0].is_main);
        assert!(
            !entries
                .iter()
                .find(|entry| entry.path == target)
                .unwrap()
                .is_main
        );
        Ok(())
    }

    /// Git can delete a worktree's contents and its registration and still fail to
    /// unlink the directory itself — a read-only parent is enough. The empty shell
    /// that survives is not a worktree, and resolving it as one is what strands a
    /// retried cleanup on `fatal: not a git repository`.
    #[test]
    #[cfg(feature = "cli")]
    fn an_unregistered_leftover_directory_does_not_resolve_as_a_worktree() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let target = fixture.root.join("leftover");
        add_git_worktree(
            &repo,
            "leftover",
            &target,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        let spec = target.display().to_string();

        match lookup_worktree_target(&repo, Some(&spec))? {
            TargetLookup::Found(path) => assert_eq!(path, canonical_path(&target)),
            _ => panic!("a registered worktree must resolve as found"),
        }

        crate::worktree::remove::teardown_worktree(&repo, &target, false)?;
        fs::create_dir_all(&target)?;

        match lookup_worktree_target(&repo, Some(&spec))? {
            TargetLookup::Stray(path) => assert_eq!(path, canonical_path(&target)),
            _ => panic!("an unregistered directory must not resolve as a live worktree"),
        }
        Ok(())
    }
}
