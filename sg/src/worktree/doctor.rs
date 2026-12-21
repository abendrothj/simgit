use super::add::select_populate_mode;
use super::registry::{git_worktree_list, stale_worktree_registrations};
use super::repo::{
    absolute_path, check_format, default_worktree_path, discover_repo, enclosing_working_tree,
    filesystem_name, git_output_common, lexical_normalize, nearest_existing_directory,
    resolved_path, state_dir, state_format,
};
use super::{cow, Mode, RepoContext};
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// What `doctor` finds: simgit's version, what a directory's filesystem can
/// do, and, inside a Git working tree, whether its repository is ready.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Doctor {
    pub version: &'static str,
    /// The filesystem probed, such as `apfs`, or `unknown`.
    pub filesystem: String,
    /// Whether it clones files; `None` when no probe could be written there.
    pub cow_supported: Option<bool>,
    /// `None` outside a Git working tree.
    pub repository: Option<RepositoryReport>,
}

/// The repository part of `Doctor`.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RepositoryReport {
    /// The working tree the directory is in.
    pub top_level: PathBuf,
    pub common_git_dir: PathBuf,
    /// The main checkout, which owns the common git dir.
    pub main_worktree: PathBuf,
    pub is_main_worktree: bool,
    /// The mode a new worktree would get; `None` when there is none to use.
    pub populate_mode: Option<Mode>,
    /// Why there is none, such as a `SIMGIT_POPULATE` this machine cannot honour.
    pub populate_error: Option<String>,
    pub default_worktree_root: PathBuf,
    pub default_worktree_root_inside_repository: bool,
    pub git_worktree_supported: bool,
    pub stale_registrations: Vec<StaleRegistration>,
    pub baseline_cache: BaselineCache,
    /// The format of simgit's state here; one above this simgit's is refused
    /// by every operation. `None` when `.git/simgit/format` cannot be read as
    /// one.
    pub format: Option<u32>,
}

/// A registration whose worktree Git would prune.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct StaleRegistration {
    pub path: PathBuf,
    /// Git's reason, in its words.
    pub reason: String,
}

/// The cached baselines, one full tree per base commit.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct BaselineCache {
    pub root: PathBuf,
    /// Each cached baseline's name, sorted.
    pub retained: Vec<String>,
    pub retained_bytes: u64,
}

/// Report repository and platform capabilities for `dir`, changing nothing.
///
/// Being outside a repository is an answer, not a failure: this is what an
/// agent asks to find out whether a directory is usable at all, so the
/// repository part is `None` and the checks that only need the filesystem
/// still run.
pub fn doctor(dir: &Path) -> crate::worktree::Result<Doctor> {
    let report = match discover_repo(dir) {
        Ok(repo) => doctor_in_repository(&repo),
        Err(_) => doctor_without_repository(dir),
    };
    report.map_err(crate::worktree::Error::new)
}

fn doctor_in_repository(repo: &RepoContext) -> Result<Doctor> {
    let root = absolute_path(
        default_worktree_path(repo, "doctor-probe")?
            .parent()
            .context("default worktree has no root")?
            .to_path_buf(),
    )?;
    let root = lexical_normalize(&root);
    let probe = nearest_existing_directory(&root)?;
    let filesystem = filesystem_name(&probe);
    // State in a format this simgit does not know may be laid out otherwise:
    // report the format without probing in it or reading it.
    let format = state_format(repo).ok();
    let refused = check_format(repo).err();
    let cow_supported = match refused {
        None => cow::clone_supported(&repo.common_git_dir, &probe).ok(),
        Some(_) => cow_supported_without_repository(&probe),
    };
    // A forced `SIMGIT_POPULATE` this machine cannot honour is a finding to
    // report, not a reason for `doctor` to fail.
    let (populate_mode, populate_error) = match &refused {
        Some(error) => (None, Some(format!("{error:#}"))),
        None => match select_populate_mode(repo, &probe, false) {
            Ok(mode) => (Some(mode), None),
            Err(error) => (None, Some(format!("{error:#}"))),
        },
    };
    // The registry lock lives in the state too: a newer format's list is read
    // without it.
    let git_worktree = match refused {
        None => git_worktree_list(repo)?,
        Some(_) => git_output_common(repo, ["worktree", "list", "--porcelain", "-z"])?,
    };
    let git_worktree_supported = git_worktree.status.success();
    let stale_registrations = if git_worktree_supported {
        stale_worktree_registrations(&git_worktree.stdout)
    } else {
        Vec::new()
    };
    let baselines = match refused {
        None => cow::baseline_inventory(&repo.common_git_dir)?,
        Some(_) => cow::BaselineInventory {
            root: state_dir(&repo.common_git_dir).join("baselines"),
            retained: Vec::new(),
            retained_bytes: 0,
        },
    };
    let resolved_root = resolved_path(&root)?;
    let default_worktree_root_inside_repository = resolved_root
        .starts_with(resolved_path(&repo.top_level)?)
        || resolved_root.starts_with(resolved_path(enclosing_working_tree(repo))?);
    let is_main_worktree = resolved_path(&repo.top_level)? == resolved_path(&repo.main_worktree)?;
    Ok(Doctor {
        version: env!("CARGO_PKG_VERSION"),
        filesystem,
        cow_supported,
        repository: Some(RepositoryReport {
            top_level: repo.top_level.clone(),
            common_git_dir: repo.common_git_dir.clone(),
            main_worktree: repo.main_worktree.clone(),
            is_main_worktree,
            populate_mode,
            populate_error,
            default_worktree_root: root,
            default_worktree_root_inside_repository,
            git_worktree_supported,
            stale_registrations,
            baseline_cache: BaselineCache {
                root: baselines.root,
                retained: baselines.retained,
                retained_bytes: baselines.retained_bytes,
            },
            format,
        }),
    })
}

/// What can be known without a repository: simgit's version, and what the
/// directory's filesystem can do.
fn doctor_without_repository(dir: &Path) -> Result<Doctor> {
    let probe = nearest_existing_directory(dir)?;
    Ok(Doctor {
        version: env!("CARGO_PKG_VERSION"),
        filesystem: filesystem_name(&probe),
        cow_supported: cow_supported_without_repository(&probe),
        repository: None,
    })
}

/// Probe filesystem cloning where there is no repository state directory to
/// hold the probe's source file.
///
/// Both probe files go in a scratch directory inside the directory being
/// probed — they have to share its filesystem for the answer to mean anything
/// — and the scratch directory takes them with it when it is removed.
fn cow_supported_without_repository(dir: &Path) -> Option<bool> {
    let scratch = dir.join(format!(".simgit-doctor-probe-{}", Uuid::new_v4()));
    if fs::create_dir(&scratch).is_err() {
        // Nothing was measured: an unwritable directory says something about
        // this process's permissions, not about what the filesystem can do.
        return None;
    }
    let supported = cow::clone_supported(&scratch, &scratch).ok();
    let _ = fs::remove_dir_all(&scratch);
    supported
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::test_support::Fixture;
    use crate::worktree::{AddOptions, Checkout, NewBranch, Repo};
    use anyhow::Result;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn doctor_reports_the_repository_it_is_in() -> Result<()> {
        let fixture = Fixture::new()?;
        let repo = Repo::discover(&fixture.repo)?;
        let mut options = AddOptions::new(Checkout::New(NewBranch::Named("gone".into())));
        options.path = Some(fixture.root.join("gone"));
        let gone = repo.add(&options)?.path;
        fs::remove_dir_all(&gone)?;

        let report = doctor(&fixture.repo)?;
        assert_eq!(report.version, env!("CARGO_PKG_VERSION"));
        let repository = report.repository.expect("inside a repository");
        assert!(repository.is_main_worktree && repository.git_worktree_supported);
        assert_eq!(repository.common_git_dir, repo.context()?.common_git_dir);
        assert!(repository.populate_mode.is_some() && repository.populate_error.is_none());
        let stale: Vec<_> = repository
            .stale_registrations
            .iter()
            .map(|s| &s.path)
            .collect();
        assert_eq!(stale, [&gone]);
        // Only copy-on-write keeps a baseline; a plain checkout has none.
        let baselines = usize::from(repository.populate_mode != Some(Mode::GitCheckout));
        assert_eq!(repository.baseline_cache.retained.len(), baselines);
        Ok(())
    }

    /// A newer simgit may lay its state out differently: `doctor` reports the
    /// format without reading or writing the layout it does not know.
    #[test]
    fn doctor_reports_a_newer_format_without_touching_its_state() -> Result<()> {
        let fixture = Fixture::new()?;
        let state = fixture.repo.join(".git/simgit");
        fs::create_dir_all(&state)?;
        fs::write(state.join("format"), "2\n")?;
        fs::write(state.join("baselines"), "not a directory in format 2")?;
        let report = doctor(&fixture.repo)?;
        let repository = report.repository.expect("inside a repository");
        assert_eq!(repository.format, Some(2));
        assert!(repository.baseline_cache.retained.is_empty());
        assert!(!state.join("clone-probes").exists());
        assert!(!state.join("claims").exists());
        Ok(())
    }

    #[test]
    fn doctor_outside_a_repository_reports_only_the_filesystem() -> Result<()> {
        let fixture = Fixture::new()?;
        let outside = fixture.root.join("outside");
        fs::create_dir(&outside)?;
        let report = doctor(&outside)?;
        assert!(report.repository.is_none());
        assert!(report.cow_supported.is_some());

        // Nothing measured is no verdict: an unwritable directory says
        // something about permissions, not about the filesystem.
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o555))?;
        let writable = fs::write(outside.join("probe"), "").is_ok();
        let report = doctor(&outside);
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o755))?;
        if writable {
            eprintln!("skipped: root ignores directory permissions");
            return Ok(());
        }
        assert_eq!(report?.cow_supported, None);
        Ok(())
    }
}
