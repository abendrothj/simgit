use super::add::still_locked;
use super::error::{Claim, LockHolder, Problem, Refusal, Refused, Step};
#[cfg(feature = "cli")]
use super::registry::lookup_worktree_target;
use super::registry::{list_worktrees, lookup_target, worktree_admin_dir, TargetLookup};
use super::remove::remove_file_if_present;
use super::repo::state_dir;
use super::{overlay, Repo, RepoContext, Target};
use anyhow::{bail, Context, Result};
use std::fs;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub(super) fn worktree_lock_path(repo: &RepoContext, target: &Path) -> Result<PathBuf> {
    if let Some(admin) = overlay::admin_dir(repo, target) {
        return Ok(admin.join("locked"));
    }
    // Git cannot lock its main worktree, which it already refuses to remove.
    // Use a separate marker there only to serialize room launches.
    if target.join(".git").exists() && worktree_admin_dir(target)? == repo.common_git_dir {
        return Ok(repo.common_git_dir.join("simgit-run.lock"));
    }
    bail!("cannot find worktree registration for {}", target.display())
}

/// Refuse a locked worktree, and one whose lock cannot be found: an unknown
/// lock state is not permission to tear anything down. Returns the lock's
/// path, which for a linked worktree lies in its registration.
pub(crate) fn ensure_unlocked(repo: &RepoContext, target: &Path) -> Result<PathBuf> {
    let (path, holder) = lock_holder(repo, target)?;
    let Some(holder) = holder else {
        return Ok(path);
    };
    let locked = Refusal::Locked {
        path: target.to_path_buf(),
        holder,
        unfinished: unfinished(&path),
    };
    Err(Refused::new(repo, locked).into())
}

/// The path of `target`'s lock, and who holds it if anyone. A lock that
/// cannot be found or read is an error.
pub(crate) fn lock_holder(
    repo: &RepoContext,
    target: &Path,
) -> Result<(PathBuf, Option<LockHolder>)> {
    let path = worktree_lock_path(repo, target).map_err(|cause| {
        anyhow::anyhow!(
            "cannot tell whether {} is locked: {cause:#}",
            target.display()
        )
    })?;
    let holder = holder_at(repo, &path)?;
    Ok((path, holder))
}

/// Who holds the lock at `path`, `None` when there is none. A lock that is
/// there but cannot be read is an error.
pub(super) fn holder_at(repo: &RepoContext, path: &Path) -> Result<Option<LockHolder>> {
    if !lock_present(path) {
        return Ok(None);
    }
    let holder = match fs::read_to_string(path) {
        Ok(contents) if !is_own_lock(&contents) => LockHolder::Git {
            reason: Some(contents.trim().to_owned()).filter(|reason| !reason.is_empty()),
        },
        // A killed `run` or allocation leaves its lock naming a dead pid.
        Ok(contents) => {
            let pid = lock_owner_pid(&contents);
            LockHolder::Room {
                pid,
                alive: pid.is_some_and(process_alive),
            }
        }
        Err(error) => return Err(unreadable_lock(repo, path, &error)),
    };
    Ok(Some(holder))
}

/// Whether the linked worktree whose lock is `lock` was never populated. Every
/// populate path but a sparse one writes the registration's `index` last, so
/// without it an allocation was killed part-way, and every tracked file shows
/// as deleted. One stat. The main checkout's lock is not in a registration.
pub(super) fn unfinished(lock: &Path) -> bool {
    lock.file_name() == Some("locked".as_ref())
        && lock
            .parent()
            .is_some_and(|admin| matches!(admin.join("index").try_exists(), Ok(false)))
}

/// The refusal of an unfinished worktree, for `step`.
pub(super) fn unfinished_worktree(repo: &RepoContext, target: &Path, step: Step) -> anyhow::Error {
    let refusal = Refusal::Unfinished {
        path: target.to_path_buf(),
    };
    Refused::new(repo, refusal).at(step).into()
}

/// Refuse to reuse the worktree at `target`, whose lock is `lock`, when it
/// was never populated; see `unfinished`.
pub(crate) fn refuse_unfinished(repo: &RepoContext, lock: &Path, target: &Path) -> Result<()> {
    if unfinished(lock) {
        return Err(unfinished_worktree(repo, target, Step::Reuse));
    }
    Ok(())
}

/// Whether `target` is locked, `None` when its lock cannot be found: `list`
/// then shows nothing and `gc` skips it, where `ensure_unlocked` refuses.
pub(super) fn lock_state(repo: &RepoContext, target: &Path) -> Option<bool> {
    worktree_lock_path(repo, target)
        .ok()
        .map(|path| lock_present(&path))
}

/// A lock that is there but cannot be read, such as a symlink to nothing.
/// Git counts it as a lock, and its own `worktree unlock` dies reading it too.
fn unreadable_lock(repo: &RepoContext, path: &Path, error: &std::io::Error) -> anyhow::Error {
    let refusal = Refusal::LockUnreadable {
        lock: path.to_path_buf(),
        error: error.to_string(),
    };
    Refused::new(repo, refusal).into()
}

/// Whether a lock file is there. Like Git, this asks about the entry, not
/// what it links to: a dangling symlink is a lock. An entry that cannot be
/// checked counts as one.
pub(super) fn lock_present(path: &Path) -> bool {
    !matches!(fs::symlink_metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

/// A worktree's in-use lock, held until it is dropped or released: see
/// [`Repo::lock`].
#[derive(Debug)]
pub struct WorktreeLock {
    path: Option<PathBuf>,
}

/// The lock file's single line. It doubles as Git's lock reason — `git
/// worktree list` and `room list` echo it — so it stays one readable line,
/// and it names the launching process so a stranded lock can be told apart
/// from a live one.
fn lock_contents() -> String {
    format!("room: workspace in use (pid {})\n", std::process::id())
}

/// Git's lock reason for a worktree that is still being allocated. It names
/// the allocator in the shape `lock_owner_pid` reads, so `unlock` clears it
/// once a killed allocator is gone and refuses while it runs.
pub(super) fn allocation_lock_reason() -> String {
    format!("room: allocating (pid {})", std::process::id())
}

/// True for a lock room wrote: a `run` or allocation lock in exactly the
/// shape `lock_contents` and `allocation_lock_reason` write, or any lock
/// starting `simgit:` from before the rename. Anything else was set with
/// `git worktree lock` and guards something room cannot see, such as a
/// worktree on removable media, even one whose reason a person began `room:`.
/// simgit 0.5 reads room's locks as such a lock, so it refuses to clear one
/// instead of stealing it.
fn is_own_lock(contents: &str) -> bool {
    if contents.starts_with("simgit:") {
        return true;
    }
    let Some(rest) = ["room: workspace in use (pid ", "room: allocating (pid "]
        .into_iter()
        .find_map(|prefix| contents.strip_prefix(prefix))
    else {
        return false;
    };
    let rest = rest.strip_suffix('\n').unwrap_or(rest);
    rest.strip_suffix(')').is_some_and(|pid| {
        pid.bytes().all(|byte| byte.is_ascii_digit()) && pid.parse::<i32>().is_ok_and(|pid| pid > 0)
    })
}

/// The process id recorded in a lock file. Locks written before room
/// recorded one have an unknown owner, and clearing those cannot be refused.
pub(super) fn lock_owner_pid(contents: &str) -> Option<i32> {
    let rest = contents.split_once("(pid ")?.1;
    rest.split_once(')')?.0.trim().parse().ok()
}

/// True while `pid` still names a live process.
///
/// `kill(pid, 0)` runs the existence and permission checks without delivering
/// anything. Success means the process is there; `EPERM` means it is there but
/// owned by another user, which is still a reason not to steal its lock; only
/// `ESRCH` means it is gone.
pub(crate) fn process_alive(pid: i32) -> bool {
    use crate::kill;
    // SAFETY: `kill` takes two integers and dereferences nothing, and signal 0
    // delivers no signal, so the call only reports whether the pid is live.
    if unsafe { kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied
}

/// The process named by a `<pid><separator><uuid>` token exactly as room
/// writes one: a temporary file's with `.`, a fetch ref's with `-`. Anything
/// else names no process, so it is never taken for a dead one's.
pub(crate) fn temp_owner(token: &str, separator: char) -> Option<i32> {
    let (pid, uuid) = token.split_once(separator)?;
    let canonical = Uuid::parse_str(uuid)
        .is_ok_and(|parsed| parsed.hyphenated().to_string() == uuid.to_ascii_lowercase());
    let digits = !pid.starts_with('0') && pid.bytes().all(|byte| byte.is_ascii_digit());
    if !canonical || !digits {
        return None;
    }
    pid.parse().ok()
}

/// Remove the pending files of `WorktreeLock::acquire` calls killed before
/// they could: `<lock>.<pid>.<uuid>.pending` beside each lock. A live
/// process's are kept.
pub(super) fn remove_dead_pending(repo: &RepoContext) {
    let mut dirs = vec![(repo.common_git_dir.clone(), "simgit-run.lock.")];
    if let Ok(admins) = fs::read_dir(repo.common_git_dir.join("worktrees")) {
        dirs.extend(admins.flatten().map(|admin| (admin.path(), "locked.")));
    }
    for (dir, lock) in dirs {
        let Ok(files) = fs::read_dir(&dir) else {
            continue;
        };
        for file in files.flatten() {
            let name = file.file_name();
            let token = name
                .to_str()
                .and_then(|name| name.strip_prefix(lock))
                .and_then(|name| name.strip_suffix(".pending"));
            if token
                .and_then(|token| temp_owner(token, '.'))
                .is_some_and(|pid| !process_alive(pid))
            {
                let _ = fs::remove_file(file.path());
            }
        }
    }
}

/// Link the written lock into place, failing if one is already there.
fn publish_lock(pending: &Path, path: &Path) -> std::io::Result<()> {
    match fs::hard_link(pending, path) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
            // No hard links here (exFAT, some network mounts): an exclusive
            // create still excludes, but a reader can see it empty for an instant.
            use std::io::Write;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)?;
            file.write_all(lock_contents().as_bytes()).inspect_err(|_| {
                let _ = fs::remove_file(path);
            })
        }
        linked => linked,
    }
}

/// Where to write a lock before it is published at `path`: beside it, so the
/// link or rename stays on one filesystem, and named for `remove_dead_pending`.
fn pending_path(path: &Path) -> Result<PathBuf> {
    let name = path.file_name().context("lock path has no file name")?;
    Ok(path.with_file_name(format!(
        "{}.{}.{}.pending",
        name.to_string_lossy(),
        std::process::id(),
        Uuid::new_v4()
    )))
}

impl WorktreeLock {
    pub(crate) fn acquire(repo: &RepoContext, target: &Path) -> Result<Self> {
        let path = worktree_lock_path(repo, target)?;
        // Published complete: a lock created empty and then written reads, for
        // an instant, as Git's lock with no reason, which is refused as not
        // room's. The pending file sits beside the lock so the link is local.
        let pending = pending_path(&path)?;
        let linked =
            fs::write(&pending, lock_contents()).and_then(|()| publish_lock(&pending, &path));
        let _ = fs::remove_file(&pending);
        match linked {
            Ok(()) => Ok(Self { path: Some(path) }),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                // A lock released since the link failed is still refused, as
                // one held by a command whose pid is unknown.
                let holder = holder_at(repo, &path)?.unwrap_or(LockHolder::Room {
                    pid: None,
                    alive: false,
                });
                let refusal = Refusal::Locked {
                    path: target.to_path_buf(),
                    holder,
                    unfinished: unfinished(&path),
                };
                Err(Refused::new(repo, refusal).at(Step::Lock).into())
            }
            Err(error) => {
                Err(error).with_context(|| format!("lock workspace at {}", path.display()))
            }
        }
    }

    /// Turn the allocation lock this process holds on a worktree it has just
    /// created into its `run` lock, so gc never finds that worktree unlocked
    /// before the command starts. The rename replaces one complete lock with
    /// another, so no reader sees it missing or empty, and the owner pid stays.
    pub(crate) fn take_over_allocation(repo: &RepoContext, target: &Path) -> Result<Self> {
        let path = worktree_lock_path(repo, target)?;
        let ours = fs::read_to_string(&path)
            .is_ok_and(|contents| contents.trim_end() == allocation_lock_reason());
        if !ours {
            // Cleared by hand, or another lock since: never replace that one.
            return Self::acquire(repo, target);
        }
        let pending = pending_path(&path)?;
        let renamed =
            fs::write(&pending, lock_contents()).and_then(|()| fs::rename(&pending, &path));
        if let Err(error) = renamed {
            let _ = fs::remove_file(&pending);
            let context = format!("lock workspace at {}\n", path.display());
            return Err(still_locked(target, context, error.into()));
        }
        Ok(Self { path: Some(path) })
    }

    /// The lock file while it is held, in the worktree's registration.
    pub(crate) fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Release the lock, saying if it could not be removed. Dropping the
    /// guard releases it too, but cannot report that.
    pub fn release(mut self) -> crate::worktree::Result<()> {
        if let Some(path) = self.path.take() {
            remove_file_if_present(&path).map_err(crate::worktree::Error::new)?;
        }
        Ok(())
    }
}

impl Drop for WorktreeLock {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            // A lock left behind names this process, so `unlock` clears it
            // once the process is gone.
            let _ = remove_file_if_present(path);
        }
    }
}

/// Take `target`'s in-use lock, refusing a worktree that was never populated:
/// the check comes after the lock, so no allocation can finish in between.
pub(crate) fn lock_worktree(repo: &RepoContext, target: &Path) -> Result<WorktreeLock> {
    let lock = WorktreeLock::acquire(repo, target)?;
    if let Some(held) = lock.path() {
        refuse_unfinished(repo, held, target)?;
    }
    Ok(lock)
}

/// The claim file for `key` under `.git/simgit/claims/<kind>/`, created on
/// first use. It is never deleted: a claim is the OS lock on it, which the
/// kernel releases with its holder however that exits, so none goes stale.
fn open_claim_file(repo: &RepoContext, kind: &str, key: &[u8]) -> Result<fs::File> {
    let directory = state_dir(&repo.common_git_dir).join("claims").join(kind);
    fs::create_dir_all(&directory).with_context(|| format!("create {}", directory.display()))?;
    let path = directory.join(format!("{}.lock", key_digest(key)));
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))
}

/// How long a claim no live process holds is waited for. A child process
/// forked while the claim was held keeps a copy of it until it execs, which
/// takes milliseconds; a second is room for a loaded machine.
const LEFTOVER_WAIT: Duration = Duration::from_secs(1);

/// The OS lock on a claim file. While held, the file names its holder's pid,
/// so a copy of a released claim can be told from a live holder.
struct HeldClaim {
    file: fs::File,
}

impl HeldClaim {
    /// The pid is a hint, not the lock: on a full disk the claim still holds,
    /// and a waiter only waits out `LEFTOVER_WAIT` before refusing.
    fn new(file: fs::File) -> Self {
        let _ = file
            .set_len(0)
            .and_then(|()| file.write_all_at(std::process::id().to_string().as_bytes(), 0));
        Self { file }
    }

    /// Take `file`'s lock, waiting up to `LEFTOVER_WAIT` while no live process
    /// holds it. `None` when a live holder or a copy that outlives the wait
    /// keeps it.
    fn try_take(file: fs::File) -> io::Result<Option<Self>> {
        let deadline = Instant::now() + LEFTOVER_WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(Self::new(file))),
                Err(fs::TryLockError::WouldBlock) => {}
                Err(fs::TryLockError::Error(error)) => return Err(error),
            }
            if holder_alive(&file) || Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn take(file: fs::File) -> io::Result<Self> {
        file.lock()?;
        Ok(Self::new(file))
    }
}

impl Drop for HeldClaim {
    fn drop(&mut self) {
        // Cleared while still held, so a copy a forked child keeps afterwards
        // reads as nobody's.
        let _ = self.file.set_len(0);
    }
}

/// True while the claim file names a live process. Empty once released, and
/// empty too while simgit 0.5, which writes no pid, holds it. A file that
/// cannot be read names nobody, so it is waited out like a leftover copy.
fn holder_alive(file: &fs::File) -> bool {
    let mut buffer = [0; 16];
    let Ok(read) = file.read_at(&mut buffer, 0) else {
        return false;
    };
    let pid = std::str::from_utf8(&buffer[..read])
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok());
    pid.is_some_and(|pid| pid > 0 && process_alive(pid))
}

/// A stable file name for a key: claims live in flat directories, and a branch
/// or worktree path contains separators and may be long.
fn key_digest(key: &[u8]) -> String {
    let hash = key.iter().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    });
    format!("{hash:016x}")
}

/// An exclusive claim on one destination path for the length of an allocation.
///
/// Creating a worktree is several Git operations, and two `add --path <same>`
/// runs interleaving through them both used to finish: Git kept two
/// registrations for one directory, the winner's JSON named the loser's
/// branch, and afterwards neither allocation could be removed by its token.
/// The claim is an OS lock on a per-path file, like `BranchClaim`, so the
/// second allocator fails immediately and changes nothing, and a killed one
/// leaves no claim for two others to both take over.
pub(super) struct PathClaim {
    _held: HeldClaim,
}

impl PathClaim {
    pub(crate) fn acquire(repo: &RepoContext, target: &Path) -> Result<Self> {
        let file = open_claim_file(repo, "paths", target.as_os_str().as_encoded_bytes())?;
        match HeldClaim::try_take(file)
            .with_context(|| format!("claim the worktree path {}", target.display()))?
        {
            Some(held) => Ok(Self { _held: held }),
            None => {
                let what = Claim::Path(target.to_path_buf());
                Err(Refused::new(repo, Refusal::ClaimHeld { what }).into())
            }
        }
    }
}

/// An exclusive claim on one branch for the length of an allocation.
///
/// Checking that a branch is not checked out anywhere and then registering a
/// worktree on it are separate steps, and Git's own check between them is no
/// lock either: two allocations for one branch at different paths both used
/// to finish, leaving two worktrees on one branch. The claim is an OS lock on
/// a per-branch file that is never deleted, so a second allocator fails at
/// once, a killed one releases it with its process, and there is no stale
/// claim to take over.
pub(crate) struct BranchClaim {
    _held: HeldClaim,
}

impl BranchClaim {
    fn open(repo: &RepoContext, branch: &str) -> Result<fs::File> {
        open_claim_file(repo, "branches", branch.as_bytes())
    }

    pub(crate) fn acquire(repo: &RepoContext, branch: &str) -> Result<Self> {
        let file = Self::open(repo, branch)?;
        match HeldClaim::try_take(file).with_context(|| format!("claim the branch '{branch}'"))? {
            Some(held) => Ok(Self { _held: held }),
            None => {
                let what = Claim::Branch(branch.to_owned());
                Err(Refused::new(repo, Refusal::ClaimHeld { what }).into())
            }
        }
    }

    /// Like `acquire`, but waits for the holder instead of failing.
    pub(crate) fn acquire_blocking(repo: &RepoContext, branch: &str) -> Result<Self> {
        let file = Self::open(repo, branch)?;
        let held = HeldClaim::take(file).with_context(|| format!("claim the branch '{branch}'"))?;
        Ok(Self { _held: held })
    }
}

/// An exclusive claim on building one commit's baseline.
///
/// Allocations that find no baseline used to each check out the whole tree
/// and keep only the first to publish: ten agents on a new commit did the
/// work ten times, and on one disk the copies slowed each other down. The
/// claim makes later allocators wait for the first build and reuse it. It is
/// taken before the cache lock and never while holding it, and `prune` never
/// takes it, so a slow build still does not hold `prune` up.
pub(super) struct BaselineBuildClaim {
    _file: fs::File,
}

impl BaselineBuildClaim {
    /// `name` is the baseline's cache name; `commit` is what messages show.
    pub(crate) fn acquire(repo: &RepoContext, name: &str, commit: &str) -> Result<Self> {
        let file = open_claim_file(repo, "baselines", name.as_bytes())?;
        let context = || format!("claim building the baseline for {commit}");
        match file.try_lock() {
            Ok(()) => {}
            // The wait has no bound: it lasts as long as the other build.
            Err(fs::TryLockError::WouldBlock) => {
                if let Some(notice) = super::NOTICE.get() {
                    notice(&format!(
                        "waiting for another room process to build the baseline for {commit}"
                    ));
                }
                file.lock().with_context(context)?;
            }
            Err(fs::TryLockError::Error(error)) => return Err(error).with_context(context),
        }
        Ok(Self { _file: file })
    }
}

/// A repository-wide lock on Git's worktree registry, `.git/worktrees/`.
///
/// While `git worktree add` registers a worktree its admin directory is
/// half-written, and any Git command that reads every registration then dies
/// with "failed to read .../commondir". room holds this exclusively around
/// `git worktree add` and `prune`, and shared around the quick Git commands
/// that read all registrations (`list`, `branch -d`), each only for that one
/// command. `worktree remove` and `fetch` can take seconds, so they run
/// unlocked and retry that failure instead.
///
/// Lock order: `BranchClaim`, then `PathClaim`, then this. It is taken last
/// and never held while acquiring anything else, so it cannot deadlock.
pub(super) struct RegistryLock {
    _file: Option<fs::File>,
}

impl RegistryLock {
    pub(crate) fn path(repo: &RepoContext) -> PathBuf {
        state_dir(&repo.common_git_dir)
            .join("claims")
            .join("registry.lock")
    }

    fn create(path: &Path) -> std::io::Result<fs::File> {
        if let Some(directory) = path.parent() {
            fs::create_dir_all(directory)?;
        }
        fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
    }

    /// Held while a Git command creates or deletes a registration.
    pub(super) fn exclusive(repo: &RepoContext) -> Result<Self> {
        let path = Self::path(repo);
        let file = Self::create(&path).with_context(|| format!("open {}", path.display()))?;
        file.lock().context("lock the worktree registry")?;
        Ok(Self { _file: Some(file) })
    }

    /// Held while a Git command reads every registration. A process that
    /// cannot create the lock file cannot register a worktree either, so in a
    /// repository it may only read, it reads unlocked rather than failing.
    pub(super) fn shared(repo: &RepoContext) -> Result<Self> {
        let path = Self::path(repo);
        let file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match Self::create(&path) {
                    Ok(file) => file,
                    Err(_) => return Ok(Self { _file: None }),
                }
            }
            Err(error) => return Err(error).with_context(|| format!("open {}", path.display())),
        };
        file.lock_shared().context("lock the worktree registry")?;
        Ok(Self { _file: Some(file) })
    }
}

/// A lock file as `unlock` judged it: its text and which file held it.
#[derive(PartialEq)]
pub(super) struct ReadLock {
    pub(super) contents: String,
    identity: (u64, u64),
}

/// The lock at `path`, or `None` when there is none. Text and identity come
/// from one open, so they describe the same file.
pub(super) fn read_lock(repo: &RepoContext, path: &Path) -> Result<Option<ReadLock>> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !lock_present(path) => {
            return Ok(None)
        }
        // A dangling symlink is still a lock to Git.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(unreadable_lock(repo, path, &error))
        }
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let metadata = file
        .metadata()
        .with_context(|| format!("read {}", path.display()))?;
    let mut contents = String::new();
    file.read_to_string(&mut contents)
        .with_context(|| format!("read {}", path.display()))?;
    Ok(Some(ReadLock {
        contents,
        identity: (metadata.dev(), metadata.ino()),
    }))
}

/// Remove the lock `read` describes and no other: since it was read, another
/// `unlock` may have cleared it and a new `run` taken the workspace. The
/// contents check covers a reused inode; only the gap to the unlink remains.
pub(super) fn remove_read_lock(
    repo: &RepoContext,
    path: &Path,
    read: &ReadLock,
    target: &Path,
) -> Result<()> {
    match read_lock(repo, path)? {
        Some(current) if current == *read => remove_file_if_present(path),
        Some(_) => Err(Problem::Relocked {
            path: target.to_path_buf(),
        }
        .into()),
        None => Ok(()),
    }
}

/// What `Repo::unlock` did.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct Unlocked {
    /// The worktree, symlinks resolved; `None` when the target names no
    /// worktree and nothing is there. A registered worktree whose directory
    /// was deleted by hand is still named, and so is a directory that is no
    /// registered worktree, with `was_locked` false: it had no lock to clear.
    pub path: Option<PathBuf>,
    /// A lock was there, and is cleared.
    pub was_locked: bool,
    /// The process id the cleared lock recorded.
    pub owner_pid: Option<i32>,
}

impl Repo {
    /// Lock a worktree as in use, as `room run` does while its command
    /// runs. Until the guard is dropped, `gc` skips the worktree and `remove`
    /// refuses it. The lock names this process, so `unlock` refuses it while
    /// the process runs and clears it once the process has died. A worktree
    /// locked already, deleted by hand or never populated is refused.
    pub fn lock(&self, worktree: &Path) -> crate::worktree::Result<WorktreeLock> {
        (|| {
            let repo = self.context()?;
            if !worktree.is_absolute() {
                bail!("the worktree path must be absolute: {}", worktree.display());
            }
            let target = Target::Path(worktree.to_path_buf());
            match lookup_target(repo, &list_worktrees(repo)?, &target) {
                TargetLookup::Found(target) => lock_worktree(repo, &target),
                TargetLookup::Gone(target) => {
                    bail!("the worktree was deleted by hand: {}", target.display())
                }
                TargetLookup::Stray(_) | TargetLookup::Absent(_) => {
                    bail!("not a worktree of this repository: {}", worktree.display())
                }
            }
        })()
        .map_err(crate::worktree::Error::new)
    }

    /// Clear a lock a room process left behind when it died. A lock whose
    /// process still runs, and Git's own lock, are refused. A target that is
    /// not locked, or no longer exists, is no error: `Unlocked` says so.
    pub fn unlock(&self, target: &Target) -> crate::worktree::Result<Unlocked> {
        (|| {
            let repo = self.context()?;
            if let Target::Path(path) = target {
                if !path.is_absolute() {
                    bail!("the worktree path must be absolute: {}", path.display());
                }
            }
            let lookup = lookup_target(repo, &list_worktrees(repo)?, target);
            unlock_resolved(repo, lookup)
        })()
        .map_err(crate::worktree::Error::new)
    }
}

/// `unlock` for the CLI's reference: a path relative to where it runs, else a
/// branch, or (`None`) the worktree it runs in.
#[cfg(feature = "cli")]
pub(crate) fn unlock_reference(repo: &Repo, reference: Option<&str>) -> Result<Unlocked> {
    let repo = repo.context()?;
    unlock_resolved(repo, lookup_worktree_target(repo, reference)?)
}

/// The lock room itself left behind: the `run` lock of a killed launcher or
/// the allocation lock of a killed `add`. A lock Git holds for someone else
/// (`git worktree lock`) is refused, whatever it says, because it names no
/// room process to have died.
///
/// The lock names the process, so this refuses while that process is alive:
/// the fix then is to stop it, not to force the lock and let two commands
/// write the same checkout. A target not locked, or already gone, is the
/// state the caller asked for, which is what a recovery pass that crashed
/// after cleanup sees when it retries.
fn unlock_resolved(repo: &RepoContext, lookup: TargetLookup) -> Result<Unlocked> {
    let (target, lock_path) = match lookup {
        TargetLookup::Found(target) | TargetLookup::Gone(target) => {
            let path = worktree_lock_path(repo, &target)?;
            (Some(target), Some(path))
        }
        TargetLookup::Stray(path) => (Some(path), None),
        TargetLookup::Absent(_) => (None, None),
    };
    let read = match &lock_path {
        Some(path) => read_lock(repo, path)?,
        None => None,
    };
    let contents = read.as_ref().map(|lock| lock.contents.as_str());
    let refused = |holder| {
        let path = target.clone().unwrap_or_default();
        let unfinished = lock_path.as_deref().is_some_and(unfinished);
        let refusal = Refusal::Locked {
            path,
            holder,
            unfinished,
        };
        Err(Refused::new(repo, refusal).at(Step::Unlock).into())
    };
    if let Some(contents) = contents.filter(|contents| !is_own_lock(contents)) {
        let reason = Some(contents.trim().to_owned()).filter(|reason| !reason.is_empty());
        return refused(LockHolder::Git { reason });
    }
    let owner_pid = contents.and_then(lock_owner_pid);
    if let Some(pid) = owner_pid.filter(|pid| process_alive(*pid)) {
        let alive = true;
        return refused(LockHolder::Room {
            pid: Some(pid),
            alive,
        });
    }
    if let (Some(path), Some(read), Some(target)) = (&lock_path, &read, &target) {
        remove_read_lock(repo, path, read, target)?;
    }
    Ok(Unlocked {
        path: target,
        was_locked: read.is_some(),
        owner_pid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::add::{allocate_git_worktree, WorktreeKind};
    use crate::worktree::overlay;
    use crate::worktree::repo::{canonical_path, discover_repo, resolve_commit, state_dir};
    use crate::worktree::test_support::{add_git_worktree, file_identity, files_under, Fixture};
    use anyhow::{Context, Result};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    fn lock_owner_of(path: &Path) -> Option<i32> {
        fs::read_to_string(path)
            .ok()
            .as_deref()
            .and_then(lock_owner_pid)
    }

    #[test]
    fn unlock_clears_only_a_lock_a_dead_room_process_left() -> Result<()> {
        use crate::worktree::error::Refusal;
        use crate::worktree::{Repo, Target};
        let fixture = Fixture::new()?;
        let repo = Repo::discover(&fixture.repo)?;
        let context = repo.context()?;
        let base = resolve_commit(context, "HEAD")?;
        let target = fixture.root.join("held");
        add_git_worktree(
            context,
            "held",
            &target,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        let lock = worktree_lock_path(context, &target)?;
        let by_path = || Target::Path(target.clone());

        let mut child = Command::new("sh").args(["-c", "exit 0"]).spawn()?;
        let dead_pid = child.id() as i32;
        child.wait()?;
        fs::write(
            &lock,
            format!("simgit: workspace in use (pid {dead_pid})\n"),
        )?;
        let unlocked = repo.unlock(&by_path())?;
        assert!(unlocked.was_locked && !lock.exists());
        assert_eq!(unlocked.owner_pid, Some(dead_pid));
        assert_eq!(unlocked.path, Some(canonical_path(&target)));
        let again = repo.unlock(&Target::Branch("held".into()))?;
        assert!(!again.was_locked && again.owner_pid.is_none());
        assert_eq!(again.path, unlocked.path);

        let own = std::process::id() as i32;
        fs::write(&lock, format!("simgit: workspace in use (pid {own})\n"))?;
        let error = repo.unlock(&by_path()).unwrap_err();
        assert!(
            matches!(
                error.refusal(),
                Some(Refusal::Locked {
                    holder: LockHolder::Room { pid: Some(pid), alive: true },
                    ..
                }) if *pid == own
            ),
            "{error}"
        );
        assert!(lock.exists());

        fs::write(&lock, "reviewing\n")?;
        let error = repo.unlock(&by_path()).unwrap_err();
        assert!(
            matches!(
                error.refusal(),
                Some(Refusal::Locked { holder: LockHolder::Git { reason: Some(reason) }, .. })
                    if reason == "reviewing"
            ),
            "{error}"
        );
        assert!(lock.exists());

        // simgit 0.5 left a `room:` reason of a person's alone: only the
        // shapes room writes are its own.
        fs::write(&lock, "room: offline disk\n")?;
        let error = repo.unlock(&by_path()).unwrap_err();
        assert!(
            matches!(
                error.refusal(),
                Some(Refusal::Locked { holder: LockHolder::Git { reason: Some(reason) }, .. })
                    if reason == "room: offline disk"
            ),
            "{error}"
        );
        assert!(lock.exists());

        let absent = repo.unlock(&Target::Path(fixture.root.join("nowhere")))?;
        assert!(!absent.was_locked && absent.path.is_none());
        let relative = repo.unlock(&Target::Path(PathBuf::from("held")));
        assert!(relative.unwrap_err().to_string().contains("absolute"));
        Ok(())
    }

    // Claims are `flock`s held per open file, so a second claim from this
    // same process conflicts as one from another process would.
    #[test]
    fn claims_held_by_another_allocation_are_typed() -> Result<()> {
        use crate::worktree::error::{refusal_of, Claim, Refusal};
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let _branch = BranchClaim::acquire(&repo, "agent/x")?;
        let error = BranchClaim::acquire(&repo, "agent/x").err().unwrap();
        assert!(
            matches!(
                refusal_of(&error),
                Some(Refusal::ClaimHeld { what: Claim::Branch(branch) }) if branch == "agent/x"
            ),
            "{error:?}"
        );
        let target = fixture.root.join("wt");
        let _path = PathClaim::acquire(&repo, &target)?;
        let error = PathClaim::acquire(&repo, &target).err().unwrap();
        assert!(
            matches!(
                refusal_of(&error),
                Some(Refusal::ClaimHeld { what: Claim::Path(path) }) if *path == target
            ),
            "{error:?}"
        );
        Ok(())
    }

    /// A child process forked while a claim was held keeps a copy of it until
    /// it execs. A copy left once the claim is released is waited for; a
    /// claim a live holder still holds is refused at once.
    #[test]
    fn a_released_claim_still_held_by_a_copy_is_waited_for() -> Result<()> {
        use crate::worktree::error::{refusal_of, Refusal};
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;

        let held = BranchClaim::acquire(&repo, "copied")?;
        let started = std::time::Instant::now();
        let error = BranchClaim::acquire(&repo, "copied").err().unwrap();
        assert!(matches!(
            refusal_of(&error),
            Some(Refusal::ClaimHeld { .. })
        ));
        assert!(started.elapsed() < Duration::from_millis(500));

        // The copy shares the open file, as a forked child's does.
        let copy = held._held.file.try_clone()?;
        drop(held);
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(copy);
        });
        let _claim = BranchClaim::acquire(&repo, "copied")?;
        release.join().unwrap();
        Ok(())
    }

    /// A copy that outlives the wait, or a holder that names no pid, is
    /// refused like any other holder once the wait is over.
    #[test]
    fn a_copy_that_stays_is_refused_after_the_wait() -> Result<()> {
        use crate::worktree::error::{refusal_of, Refusal};
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let target = fixture.root.join("wt");
        let held = PathClaim::acquire(&repo, &target)?;
        let _copy = held._held.file.try_clone()?;
        drop(held);
        let started = std::time::Instant::now();
        let error = PathClaim::acquire(&repo, &target).err().unwrap();
        assert!(matches!(
            refusal_of(&error),
            Some(Refusal::ClaimHeld { .. })
        ));
        assert!(started.elapsed() >= LEFTOVER_WAIT);

        // simgit 0.5 holds a claim without naming itself: waited out, then refused.
        let old = open_claim_file(&repo, "branches", b"old")?;
        old.try_lock()?;
        let error = BranchClaim::acquire(&repo, "old").err().unwrap();
        assert!(matches!(
            refusal_of(&error),
            Some(Refusal::ClaimHeld { .. })
        ));
        Ok(())
    }

    #[test]
    fn a_blocking_claim_waits_for_the_holder() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = Arc::new(discover_repo(&fixture.repo)?);
        let held = BranchClaim::acquire(&repo, "b")?;
        let started = std::time::Instant::now();
        let waiter = {
            let repo = Arc::clone(&repo);
            std::thread::spawn(move || {
                let claim = BranchClaim::acquire_blocking(&repo, "b");
                (claim.is_ok(), started.elapsed())
            })
        };
        std::thread::sleep(Duration::from_millis(300));
        drop(held);
        let (acquired, elapsed) = waiter.join().expect("waiter thread");
        assert!(acquired);
        assert!(elapsed >= Duration::from_millis(250), "{elapsed:?}");
        Ok(())
    }

    /// A lock from before simgit recorded its pid names no process to check:
    /// `unlock` clears it, so it is not reported as held by a live one.
    #[test]
    fn a_lock_without_a_pid_has_no_live_owner() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let target = fixture.root.join("old");
        add_git_worktree(&repo, "old", &target, &base, WorktreeKind::NewBranch, &[])?;
        fs::write(worktree_lock_path(&repo, &target)?, "simgit: in use")?;
        let (_, holder) = lock_holder(&repo, &target)?;
        assert_eq!(
            holder,
            Some(LockHolder::Room {
                pid: None,
                alive: false
            })
        );
        Ok(())
    }

    /// Recovery from a stranded lock turns entirely on the lock naming its holder:
    /// without that, clearing one is a guess about whether a command is still
    /// writing the checkout.
    #[test]
    fn a_lock_names_its_owner_and_an_exited_owner_is_not_alive() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let target = fixture.root.join("locked");
        add_git_worktree(
            &repo,
            "locked",
            &target,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        let path = worktree_lock_path(&repo, &target)?;
        let self_pid = std::process::id() as i32;

        let lock = WorktreeLock::acquire(&repo, &target)?;
        assert_eq!(lock_owner_of(&path), Some(self_pid));
        assert!(process_alive(self_pid));
        assert!(ensure_unlocked(&repo, &target).is_err());

        let refused = match WorktreeLock::acquire(&repo, &target) {
            Ok(_) => panic!("a second launcher acquired a lock this process holds"),
            Err(error) => error,
        };
        assert!(
            matches!(
                crate::worktree::error::refusal_of(&refused),
                Some(Refusal::Locked {
                    holder: LockHolder::Room { pid: Some(pid), alive: true },
                    ..
                }) if *pid == self_pid
            ),
            "a second launcher is not told who holds the lock: {refused:?}"
        );
        lock.release()?;
        assert!(ensure_unlocked(&repo, &target).is_ok());

        // A process that has exited holds nothing, so its lock is clearable.
        let mut child = Command::new("sh").args(["-c", "exit 0"]).spawn()?;
        let dead_pid = child.id() as i32;
        child.wait()?;
        assert!(!process_alive(dead_pid));

        // Locks written before simgit recorded a pid have an unknown owner, which
        // must not be mistaken for a live one.
        assert_eq!(lock_owner_pid("simgit: workspace in use\n"), None);
        Ok(())
    }

    /// `unlock` judges a lock, then removes it. Removing whatever was at the path
    /// by then deleted the live lock of a `run` that started after another
    /// `unlock` cleared the stranded one, leaving that command unprotected.
    #[test]
    fn unlock_removes_only_the_lock_it_read() -> Result<()> {
        use super::{read_lock, remove_read_lock};
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let target = fixture.root.join("recovered");
        add_git_worktree(
            &repo,
            "recovered",
            &target,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        let path = worktree_lock_path(&repo, &target)?;
        let mut child = Command::new("sh").args(["-c", "exit 0"]).spawn()?;
        let dead_pid = child.id();
        child.wait()?;
        let strand = || {
            fs::write(
                &path,
                format!("simgit: workspace in use (pid {dead_pid})\n"),
            )
        };

        // No lock read means no lock to remove.
        assert!(read_lock(&repo, &path)?.is_none());

        // Cleared by another unlock, then taken by a run: that lock stays.
        strand()?;
        let judged = read_lock(&repo, &path)?.expect("a stranded lock");
        fs::remove_file(&path)?;
        let live = WorktreeLock::acquire(&repo, &target)?;
        assert!(remove_read_lock(&repo, &path, &judged, &target).is_err());
        assert_eq!(
            lock_owner_of(&path),
            Some(std::process::id() as i32),
            "unlock removed a live run's lock"
        );
        live.release()?;

        // Cleared by another unlock and not retaken: the workspace is unlocked.
        strand()?;
        let judged = read_lock(&repo, &path)?.expect("a stranded lock");
        fs::remove_file(&path)?;
        remove_read_lock(&repo, &path, &judged, &target)?;
        assert!(!path.exists());

        // Unchanged since it was read: removed.
        strand()?;
        let judged = read_lock(&repo, &path)?.expect("a stranded lock");
        remove_read_lock(&repo, &path, &judged, &target)?;
        assert!(!path.exists());
        Ok(())
    }

    /// A lock created empty and written afterwards reads, for an instant, as Git's
    /// lock with no reason, which `run` and `unlock` refuse as not room's.
    #[test]
    fn a_lock_is_never_observed_empty() -> Result<()> {
        use std::sync::atomic::{AtomicBool, Ordering};
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let target = fixture.root.join("watched");
        add_git_worktree(
            &repo,
            "watched",
            &target,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        let path = worktree_lock_path(&repo, &target)?;
        let self_pid = std::process::id() as i32;
        let done = AtomicBool::new(false);
        let (acquired, (reads, ownerless)) = std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let (mut reads, mut ownerless) = (0, 0);
                while !done.load(Ordering::Relaxed) {
                    if let Ok(contents) = fs::read_to_string(&path) {
                        reads += 1;
                        if lock_owner_pid(&contents) != Some(self_pid) {
                            ownerless += 1;
                        }
                    }
                }
                (reads, ownerless)
            });
            let acquired = (0..100).try_for_each(|_| -> Result<()> {
                Ok(WorktreeLock::acquire(&repo, &target)?.release()?)
            });
            done.store(true, Ordering::Relaxed);
            (acquired, reader.join().expect("reader thread"))
        });
        acquired?;
        assert!(reads > 0, "the reader never saw the lock");
        assert_eq!(
            ownerless, 0,
            "{ownerless} of {reads} reads saw a lock that did not name its owner"
        );

        // Neither a lock taken nor one refused leaves its pending file behind.
        let held = WorktreeLock::acquire(&repo, &target)?;
        assert!(WorktreeLock::acquire(&repo, &target).is_err());
        held.release()?;
        let leftovers: Vec<_> = files_under(path.parent().unwrap())?
            .into_iter()
            .filter(|file| file.to_string_lossy().ends_with(".pending"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        Ok(())
    }

    /// `run` takes over its new worktree's allocation lock: between the two, no
    /// reader may find the worktree unlocked, or a lock that is empty or does not
    /// name its owner, or gc could reap the worktree before the command starts.
    #[test]
    fn taking_over_an_allocation_lock_never_leaves_the_worktree_unlocked() -> Result<()> {
        use std::sync::atomic::{AtomicBool, Ordering};
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let target = fixture.root.join("handed");
        // Registered and still under its allocation lock, as `create_worktree` returns it.
        allocate_git_worktree(
            &repo,
            "handed",
            &target,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        let path = worktree_lock_path(&repo, &target)?;
        let allocation = fs::read_to_string(&path)?;
        assert!(allocation.starts_with("room: allocating"), "{allocation}");
        let self_pid = std::process::id() as i32;
        let done = AtomicBool::new(false);
        let (taken, (reads, unlocked)) = std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let (mut reads, mut unlocked) = (0, 0);
                while !done.load(Ordering::Relaxed) {
                    match fs::read_to_string(&path) {
                        Ok(contents) if lock_owner_pid(&contents) == Some(self_pid) => reads += 1,
                        _ => unlocked += 1,
                    }
                }
                (reads, unlocked)
            });
            let taken = (0..100).try_for_each(|_| -> Result<()> {
                let lock = WorktreeLock::take_over_allocation(&repo, &target)?;
                let contents = fs::read_to_string(&path)?;
                assert!(contents.starts_with("room: workspace in use"), "{contents}");
                // Keep the lock file, and put Git's allocation lock back in one step.
                std::mem::forget(lock);
                let staged = path.with_file_name("allocation.staged");
                fs::write(&staged, &allocation)?;
                fs::rename(&staged, &path)?;
                Ok(())
            });
            done.store(true, Ordering::Relaxed);
            (taken, reader.join().expect("reader thread"))
        });
        taken?;
        assert!(reads > 0, "the reader never saw the lock");
        assert_eq!(
            unlocked,
            0,
            "{unlocked} of {} reads found no lock naming its owner",
            reads + unlocked
        );
        let leftovers: Vec<_> = files_under(path.parent().unwrap())?
            .into_iter()
            .filter(|file| file.to_string_lossy().ends_with(".pending"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        Ok(())
    }

    /// Two allocators that find a path claim left by a killed one used to both
    /// conclude it was stale, both unlink it and both retake it, so both went on
    /// to allocate the one path.
    #[test]
    fn two_takeovers_of_a_stale_path_claim_never_both_succeed() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        // Claim files are named for the target alone, so a scratch repository
        // shows which file a claim on it uses without locking the real one.
        let scratch = Fixture::new()?;
        let scratch_repo = discover_repo(&scratch.repo)?;
        let scratch_claims = state_dir(&scratch_repo.common_git_dir).join("claims");
        let claims = state_dir(&repo.common_git_dir).join("claims");
        let mut child = Command::new("sh").args(["-c", "exit 0"]).spawn()?;
        let dead_pid = child.id();
        child.wait()?;

        // What a killed allocator leaves behind: its claim file, naming it.
        let leave_claim = |target: &Path, pid: u32| -> Result<PathBuf> {
            let before = files_under(&scratch_claims)?;
            let probe = PathClaim::acquire(&scratch_repo, target)?;
            let created: Vec<_> = files_under(&scratch_claims)?
                .difference(&before)
                .cloned()
                .collect();
            drop(probe);
            assert_eq!(created.len(), 1, "a claim made {created:?}");
            let claim = claims.join(created[0].strip_prefix(&scratch_claims)?);
            fs::create_dir_all(claim.parent().unwrap())?;
            fs::write(
                &claim,
                format!("simgit: allocating a worktree here (pid {pid})\n"),
            )?;
            Ok(claim)
        };

        for round in 0..50 {
            let target = fixture.root.join(format!("contested-{round}"));
            let stale = leave_claim(&target, dead_pid)?;
            let original = file_identity(&stale);

            let barrier = Barrier::new(2);
            let won = std::thread::scope(|scope| {
                let racers: Vec<_> = (0..2)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            let claim = PathClaim::acquire(&repo, &target);
                            // Hold it until both have tried: only claims held at
                            // the same time compete.
                            barrier.wait();
                            claim.is_ok()
                        })
                    })
                    .collect();
                racers
                    .into_iter()
                    .map(|racer| racer.join().expect("racer thread"))
                    .filter(|won| *won)
                    .count()
            });
            assert_eq!(
                won, 1,
                "round {round}: {won} allocators took one stale claim"
            );
            // The claim is the OS lock on one file that is never replaced: a lock
            // on a replacement would not exclude a holder of the original.
            assert_eq!(
                file_identity(&stale),
                original,
                "round {round}: taking over and releasing the claim replaced its file"
            );

            // A claim file naming a live process, but not locked, holds nothing.
            // It is a fresh target: a child a parallel test forks can hold a
            // lock this process released until it execs.
            let target = fixture.root.join(format!("unlocked-{round}"));
            let unlocked = leave_claim(&target, std::process::id())?;
            let original = file_identity(&unlocked);
            let claim = PathClaim::acquire(&repo, &target);
            assert!(
                claim.is_ok(),
                "round {round}: an unlocked claim file was refused"
            );
            assert_eq!(file_identity(&unlocked), original, "round {round}");
            drop(claim);
            assert_eq!(file_identity(&unlocked), original, "round {round}");
        }
        Ok(())
    }

    /// Git 2.48+ under `worktree.useRelativePaths` records a worktree relative to
    /// its admin dir. Written by hand here, so it runs on any Git: a deleted
    /// worktree's registration and lock must still be found by its path.
    #[test]
    fn a_relative_gitdir_still_finds_a_deleted_worktrees_lock() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let target = fixture.root.join("relative");
        add_git_worktree(
            &repo,
            "relative",
            &target,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        let admin = overlay::admin_dir(&repo, &target).context("no admin dir")?;
        fs::remove_dir_all(&target)?;
        fs::write(admin.join("gitdir"), "../../../../relative/.git\n")?;

        assert_eq!(overlay::admin_dir(&repo, &target), Some(admin.clone()));
        assert!(ensure_unlocked(&repo, &target).is_ok());
        fs::write(admin.join("locked"), "usb")?;
        let refused = ensure_unlocked(&repo, &target).unwrap_err().to_string();
        assert!(refused.contains("usb"), "{refused}");
        Ok(())
    }

    /// Each lock refusal is typed with its holder: a dead room process's lock
    /// says so, as does Git's own lock with its reason, and an unpopulated
    /// worktree offered for reuse is refused as unfinished.
    /// `Repo::lock` is `run`'s in-use lock: while it is held, gc skips the
    /// worktree, remove and a second lock refuse it naming this process, and
    /// dropping the guard releases it.
    #[test]
    fn a_held_lock_keeps_gc_and_remove_away_until_dropped() -> Result<()> {
        use crate::worktree::maintenance::{GcOptions, SkipReason};
        use crate::worktree::{AddOptions, Checkout, NewBranch, RemoveOptions};
        let fixture = Fixture::new()?;
        let repo = Repo::discover(&fixture.repo)?;
        let mut options = AddOptions::new(Checkout::New(NewBranch::Named("held".into())));
        options.path = Some(fixture.root.join("held"));
        options.ephemeral = true;
        let target = repo.add(&options)?.path;
        let gc = GcOptions::new(std::time::Duration::ZERO);
        let this = LockHolder::Room {
            pid: Some(std::process::id() as i32),
            alive: true,
        };

        let lock = repo.lock(&target)?;
        assert_eq!(
            repo.gc(&gc)?.skipped,
            vec![(target.clone(), SkipReason::Locked)]
        );
        let removed = repo.remove(&Target::Path(target.clone()), &RemoveOptions::default());
        let error = removed.err().context("removed a locked worktree")?;
        assert!(
            matches!(error.refusal(), Some(Refusal::Locked { holder, .. }) if holder == &this),
            "{error:?}"
        );
        let again = repo
            .lock(&target)
            .err()
            .context("locked a worktree twice")?;
        assert!(
            matches!(again.refusal(), Some(Refusal::Locked { holder, .. }) if holder == &this),
            "{again:?}"
        );
        let listed = repo.list()?;
        let held = listed.iter().find(|worktree| worktree.path == target);
        let holder = held.and_then(|worktree| worktree.lock.as_ref()?.holder.clone());
        assert_eq!(holder, Some(this));

        drop(lock);
        assert_eq!(repo.gc(&gc)?.reaped, vec![target]);
        Ok(())
    }

    /// A relative path, and one that is not a worktree, are refused.
    #[test]
    fn lock_refuses_what_is_not_a_worktree() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = Repo::discover(&fixture.repo)?;
        assert!(repo.lock(Path::new("relative")).is_err());
        assert!(repo.lock(&fixture.root.join("nowhere")).is_err());
        let stray = fixture.root.join("stray");
        fs::create_dir(&stray)?;
        assert!(repo.lock(&stray).is_err());
        Ok(())
    }

    /// Locks are written as room's and read as ours with either name, so a
    /// lock simgit left before the rename is still cleared and refused alike.
    #[test]
    fn locks_from_before_the_rename_are_still_ours() {
        assert!(lock_contents().starts_with("room: workspace in use (pid "));
        assert!(allocation_lock_reason().starts_with("room: allocating (pid "));
        assert!(is_own_lock(&lock_contents()));
        assert!(is_own_lock("simgit: workspace in use (pid 1)\n"));
        assert!(is_own_lock("simgit: allocating (pid 1)"));
        assert!(!is_own_lock("reviewing on the laptop"));
        assert!(!is_own_lock("room: offline disk"));
        assert!(!is_own_lock("room: allocating (pid 1) for review"));
        // Only a pid `lock_owner_pid` reads back, and never 0, the caller's group.
        assert!(!is_own_lock("room: allocating (pid 0)"));
        assert!(!is_own_lock("room: workspace in use (pid 99999999999)\n"));
        assert!(!is_own_lock("room: workspace in use (pid +1)\n"));
    }

    #[test]
    fn lock_refusals_are_typed_with_their_holder() -> Result<()> {
        use crate::worktree::error::{refusal_of, LockHolder, Refusal};
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let target = fixture.root.join("held");
        add_git_worktree(&repo, "held", &target, &base, WorktreeKind::NewBranch, &[])?;
        let lock = worktree_lock_path(&repo, &target)?;
        let mut child = Command::new("sh").args(["-c", "exit 0"]).spawn()?;
        let dead_pid = child.id() as i32;
        child.wait()?;

        fs::write(
            &lock,
            format!("simgit: workspace in use (pid {dead_pid})\n"),
        )?;
        let error = ensure_unlocked(&repo, &target).unwrap_err();
        assert!(
            matches!(
                refusal_of(&error),
                Some(Refusal::Locked {
                    holder: LockHolder::Room { pid: Some(pid), alive: false },
                    unfinished: false,
                    ..
                }) if *pid == dead_pid
            ),
            "{error:?}"
        );

        fs::write(&lock, "reviewing\n")?;
        let error = ensure_unlocked(&repo, &target).unwrap_err();
        assert!(
            matches!(
                refusal_of(&error),
                Some(Refusal::Locked { holder: LockHolder::Git { reason: Some(reason) }, .. })
                    if reason == "reviewing"
            ),
            "{error:?}"
        );
        fs::remove_file(&lock)?;

        let admin = overlay::admin_dir(&repo, &target).context("admin dir")?;
        fs::remove_file(admin.join("index"))?;
        let error = refuse_unfinished(&repo, &admin.join("locked"), &target).unwrap_err();
        assert!(
            matches!(
                refusal_of(&error),
                Some(Refusal::Unfinished { path }) if *path == target
            ),
            "{error:?}"
        );
        #[cfg(feature = "cli")]
        assert_eq!(
            crate::worktree::error::refused_of(&error).and_then(|r| r.step),
            Some(Step::Reuse)
        );
        Ok(())
    }

    /// A `locked` symlink to nothing is a lock to Git, which then cannot read its
    /// reason or unlock it either; the advice must be the one thing that works.
    #[test]
    fn a_dangling_lock_is_refused_with_advice_that_works() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let target = fixture.root.join("dangling");
        add_git_worktree(
            &repo,
            "dangling",
            &target,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        let lock = worktree_lock_path(&repo, &target)?;
        std::os::unix::fs::symlink(fixture.root.join("nowhere"), &lock)?;
        let advice = format!("rm {}", lock.display());

        let checked = ensure_unlocked(&repo, &target).unwrap_err().to_string();
        assert!(checked.contains(&advice), "{checked}");
        let acquired = match WorktreeLock::acquire(&repo, &target) {
            Ok(_) => panic!("acquired a workspace Git counts as locked"),
            Err(error) => error.to_string(),
        };
        assert!(acquired.contains(&advice), "{acquired}");
        assert!(fs::symlink_metadata(&lock).is_ok());
        Ok(())
    }

    /// An absolute `gitdir` spelled through a symlink names the same worktree as
    /// its real path, as Git's own path lookup treats it.
    #[test]
    fn a_gitdir_spelled_through_a_symlink_still_finds_the_lock() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = discover_repo(&fixture.repo)?;
        let base = resolve_commit(&repo, "HEAD")?;
        let target = fixture.root.join("aliased");
        add_git_worktree(
            &repo,
            "aliased",
            &target,
            &base,
            WorktreeKind::NewBranch,
            &[],
        )?;
        let admin = overlay::admin_dir(&repo, &target).context("no admin dir")?;
        fs::remove_dir_all(&target)?;
        let alias = fixture.root.join("alias");
        std::os::unix::fs::symlink(&fixture.root, &alias)?;
        fs::write(
            admin.join("gitdir"),
            format!("{}\n", alias.join("aliased/.git").display()),
        )?;

        assert_eq!(overlay::admin_dir(&repo, &target), Some(admin.clone()));
        assert_eq!(
            overlay::admin_dir(&repo, &alias.join("aliased")),
            Some(admin.clone())
        );
        assert!(ensure_unlocked(&repo, &target).is_ok());
        fs::write(admin.join("locked"), "usb")?;
        assert!(ensure_unlocked(&repo, &target).is_err());
        Ok(())
    }
}
