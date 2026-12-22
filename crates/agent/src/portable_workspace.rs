//! Portable workspace lifecycle with an optional provider-mounted CoW fast path.
//!
//! A healthy mounted provider supplies CoW namespaces. When no healthy provider
//! is available, the same pinned snapshots are materialized into ordinary,
//! private directories under Greppy's data root.

use greppy_workspace_core::{
    capture_overlay_directory, capture_repository, capture_repository_incremental,
    capture_repository_with_observer, path_hardlink_identity, BaselineEntry, BaselineSnapshot,
    ChunkStore, EntryKind, HardlinkIdentity, OptionalProvider, ProposalRecord,
    ProviderInstallation, RepositoryTrackerState, WorkspaceCore, WorkspaceHandle,
    WorkspacePairLease,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const REPOSITORY_TRACKER_TIMEOUT: Duration = Duration::from_secs(10);
/// Hard cap when the tracker owner is alive and its heartbeat row has advanced.
/// A dead owner, or a row that never moves, still expires at the base timeout.
const REPOSITORY_TRACKER_PROGRESS_TIMEOUT: Duration = Duration::from_secs(30);
const REPOSITORY_TRACKER_FENCE_ATTEMPT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackerLivenessDecision {
    KeepWaiting,
    Expired,
}

/// Decides whether `capture_tracked_repository` may keep waiting to see a live
/// tracker. The base budget is [`REPOSITORY_TRACKER_TIMEOUT`]. One observed
/// heartbeat increase while the owner process is alive extends that budget up
/// to [`REPOSITORY_TRACKER_PROGRESS_TIMEOUT`]. The extension is not a blind
/// 30s sleep: it ends immediately if the owner dies or the row is replaced
/// without a newer heartbeat.
#[derive(Debug, Default)]
struct TrackerLivenessWatch {
    baseline_heartbeat_unix_ms: Option<u64>,
    progressed: bool,
}

impl TrackerLivenessWatch {
    fn decide(
        &mut self,
        elapsed: Duration,
        owner_alive: bool,
        heartbeat_unix_ms: Option<u64>,
    ) -> TrackerLivenessDecision {
        if let Some(heartbeat) = heartbeat_unix_ms {
            match self.baseline_heartbeat_unix_ms {
                None => self.baseline_heartbeat_unix_ms = Some(heartbeat),
                Some(baseline) if heartbeat < baseline => {
                    // The row was replaced (request resets heartbeat to 0).
                    // Progress is measured from the new row, not the old one.
                    self.baseline_heartbeat_unix_ms = Some(heartbeat);
                    self.progressed = false;
                }
                Some(baseline) if heartbeat > baseline => {
                    self.progressed = true;
                }
                Some(_) => {}
            }
        }
        if elapsed < REPOSITORY_TRACKER_TIMEOUT {
            return TrackerLivenessDecision::KeepWaiting;
        }
        if elapsed >= REPOSITORY_TRACKER_PROGRESS_TIMEOUT || !owner_alive || !self.progressed {
            return TrackerLivenessDecision::Expired;
        }
        TrackerLivenessDecision::KeepWaiting
    }
}

#[cfg(unix)]
fn tracker_owner_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    let rc = unsafe { kill(pid, 0) };
    // EPERM means the pid exists but is not signalable by us.
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(1)
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut core::ffi::c_void;
    fn GetExitCodeProcess(process: *mut core::ffi::c_void, exit_code: *mut u32) -> i32;
    fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
}

#[cfg(windows)]
fn tracker_owner_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return false;
        }
        let mut exit_code = 0u32;
        let queried = GetExitCodeProcess(process, &mut exit_code) != 0;
        CloseHandle(process);
        queried && exit_code == STILL_ACTIVE
    }
}

#[cfg(not(any(unix, windows)))]
fn tracker_owner_is_alive(_pid: u32) -> bool {
    false
}

pub struct AgentWorkspace {
    repo_root: PathBuf,
    worktree: PathBuf,
    private_git_dir: PathBuf,
    private_index: PathBuf,
    git_handle: WorkspaceHandle,
    run_id: String,
    base_commit: String,
    baseline_hash: String,
    baseline_tree: String,
    baseline_view_commit: String,
    backend: WorkspaceBackend,
    data_root: PathBuf,
    core: WorkspaceCore,
    handle: WorkspaceHandle,
    pair_lease: WorkspacePairLease,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum WorkspaceBackend {
    Provider {
        instance: String,
        configured_data_root: PathBuf,
    },
    Ordinary {
        root: PathBuf,
        identity: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct OrdinaryCleanupJournal {
    schema: u32,
    run_id: String,
    git_id: String,
    identity: String,
    core_removed: bool,
}

impl fmt::Debug for AgentWorkspace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentWorkspace")
            .field("repo_root", &self.repo_root)
            .field("worktree", &self.worktree)
            .field("private_git_dir", &self.private_git_dir)
            .field("private_index", &self.private_index)
            .field("run_id", &self.run_id)
            .field("base_commit", &self.base_commit)
            .field("baseline_hash", &self.baseline_hash)
            .field("backend", &self.backend)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Clean,
    Proposal {
        commit: String,
        ref_name: String,
        patch: String,
        stat: String,
    },
}

#[derive(Debug)]
pub enum WorkspaceError {
    NotGitRepo {
        path: PathBuf,
        detail: String,
    },
    GitFailed {
        command: String,
        stderr: String,
        status: Option<i32>,
    },
    DirtyTarget {
        ref_name: String,
        detail: String,
    },
    Conflict {
        ref_name: String,
        detail: String,
    },
    Tampered {
        path: PathBuf,
        detail: String,
    },
    Unsupported(String),
    AdapterUnavailable(String),
    Io(io::Error),
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotGitRepo { path, detail } => {
                write!(f, "not a Git repository ({}): {detail}", path.display())
            }
            Self::GitFailed {
                command,
                stderr,
                status,
            } => {
                write!(f, "Git command failed: {command}")?;
                if let Some(status) = status {
                    write!(f, " (exit {status})")?;
                }
                if !stderr.trim().is_empty() {
                    write!(f, ": {}", stderr.trim())?;
                }
                Ok(())
            }
            Self::DirtyTarget { ref_name, detail } => write!(
                f,
                "target no longer matches the proposal baseline; {ref_name} was not applied: {detail}"
            ),
            Self::Conflict { ref_name, detail } => {
                write!(f, "proposal {ref_name} could not be applied: {detail}")
            }
            Self::Tampered { path, detail } => write!(
                f,
                "portable workspace identity is invalid ({}): {detail}",
                path.display()
            ),
            Self::Unsupported(reason) => {
                write!(f, "repository is not supported by greppy -p: {reason}")
            }
            Self::AdapterUnavailable(reason) => {
                write!(f, "portable workspace adapter is unavailable: {reason}")
            }
            Self::Io(error) => write!(f, "workspace I/O error: {error}"),
        }
    }
}

impl std::error::Error for WorkspaceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for WorkspaceError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<greppy_workspace_core::Error> for WorkspaceError {
    fn from(error: greppy_workspace_core::Error) -> Self {
        match error {
            greppy_workspace_core::Error::NotGitRepository { path, detail } => {
                Self::NotGitRepo { path, detail }
            }
            greppy_workspace_core::Error::UnsupportedRepository(reason) => {
                Self::Unsupported(reason)
            }
            greppy_workspace_core::Error::AdapterUnavailable(reason)
            | greppy_workspace_core::Error::AdapterUnhealthy(reason) => {
                Self::AdapterUnavailable(reason)
            }
            other => Self::Io(io::Error::other(other.to_string())),
        }
    }
}

const KEPT_WORKSPACE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Serialize, Deserialize)]
struct KeptWorkspace {
    run_id: String,
    expires_at: u64,
    repo_root: PathBuf,
    worktree: PathBuf,
    private_git_dir: PathBuf,
    private_index: PathBuf,
    base_commit: String,
    baseline_hash: String,
    baseline_tree: String,
    baseline_view_commit: String,
    backend: WorkspaceBackend,
}

fn kept_workspace_path(data_root: &Path, run_id: &str) -> PathBuf {
    data_root
        .join("agent-retention")
        .join(format!("{run_id}.json"))
}

fn reap_expired_agent_workspaces(data_root: &Path) -> Result<(), WorkspaceError> {
    let directory = data_root.join("agent-retention");
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file()
            || entry
                .path()
                .extension()
                .is_none_or(|extension| extension != "json")
        {
            continue;
        }
        let record: KeptWorkspace = serde_json::from_slice(&fs::read(entry.path())?)
            .map_err(|error| io::Error::other(error.to_string()))?;
        validate_run_id(&record.run_id)?;
        if entry.path() != kept_workspace_path(data_root, &record.run_id) {
            return Err(WorkspaceError::Unsupported(
                "agent retention filename/owner mismatch".into(),
            ));
        }
        if record.expires_at > now {
            continue;
        }
        let core = WorkspaceCore::open(data_root.join("core"))?;
        let Some(pair_lease) = core.try_workspace_pair_lease(&record.run_id)? else {
            continue;
        };
        if core.workspace_pair_records_absent(&record.run_id, &git_workspace_id(&record.run_id))? {
            fs::remove_file(entry.path())?;
            continue;
        }
        let handle = core.open_workspace(&record.run_id)?;
        let git_handle = core.open_workspace(&git_workspace_id(&record.run_id))?;
        let workspace = AgentWorkspace {
            repo_root: record.repo_root,
            worktree: record.worktree,
            private_git_dir: record.private_git_dir,
            private_index: record.private_index,
            run_id: record.run_id,
            base_commit: record.base_commit,
            baseline_hash: record.baseline_hash,
            baseline_tree: record.baseline_tree,
            baseline_view_commit: record.baseline_view_commit,
            backend: record.backend,
            data_root: data_root.to_path_buf(),
            core,
            handle,
            git_handle,
            pair_lease,
        };
        workspace.cleanup()?;
    }
    Ok(())
}

impl AgentWorkspace {
    pub fn create(repo_root: &Path, run_id: &str) -> Result<Self, WorkspaceError> {
        validate_run_id(run_id)?;
        let started = Instant::now();
        trace_workspace_phase(run_id, "start", started);
        let configured_data_root = workspace_data_root()?;
        let provider = match ProviderInstallation::optional(&configured_data_root)? {
            OptionalProvider::Ready(provider) => {
                if provider.doctor_io(&format!("startup-{run_id}")).is_ok() {
                    Some(provider)
                } else {
                    None
                }
            }
            OptionalProvider::Inactive => None,
        };
        let data_root = if let Some(provider) = provider.as_ref() {
            trace_workspace_phase(run_id, "provider-healthy", started);
            canonicalize_trusted_provider_path("data root", provider.data_root())?
        } else {
            prepare_ordinary_data_root(&configured_data_root)?
        };
        #[cfg(target_os = "macos")]
        if provider.is_some() {
            greppy_workspace_core::spawn_repository_tracker_for(
                data_root.clone(),
                repo_root.to_path_buf(),
            )?;
            trace_workspace_phase(run_id, "repository-tracker-started", started);
        }
        let core = WorkspaceCore::open(data_root.join("core"))?;
        trace_workspace_phase(run_id, "core-open", started);
        recover_ordinary_cleanup_journals(&data_root, &core)?;
        recover_proposal_publish_journals(&core)?;
        recover_apply_journals(&core)?;
        // An old workspace that cannot be removed is no reason to refuse a new
        // one; it stays listed and is tried again on the next start.
        if let Err(error) = reap_expired_agent_workspaces(&data_root) {
            eprintln!("greppy: an expired agent workspace was not removed: {error}");
        }
        trace_workspace_phase(run_id, "recovery-complete", started);
        let git_run_id = git_workspace_id(run_id);
        let initial_git_link = prepare_provider_git_link(provider.as_ref(), &git_run_id)?;
        let (baseline, captured_snapshot_owns_chunks) = if provider.is_some() {
            capture_tracked_repository(repo_root, &core, run_id, started)?
        } else {
            (
                capture_repository_with_observer(repo_root, core.chunks(), |phase| {
                    trace_workspace_phase(run_id, phase, started)
                })?,
                true,
            )
        };
        trace_workspace_phase(run_id, "snapshot-captured", started);
        let repo_root = baseline.repository.clone();
        let base_commit = baseline.base_commit.clone();
        let baseline_hash = baseline.baseline_hash.clone();
        let baseline_for_git = baseline.clone();
        let pair_lease = core.begin_workspace_pair(run_id, &git_run_id)?;
        trace_workspace_phase(run_id, "pair-started", started);
        let git_link_seeded = initial_git_link.is_some();
        let handle = match (captured_snapshot_owns_chunks, initial_git_link.as_deref()) {
            (true, Some(content)) => {
                core.create_workspace_with_initial_root_file(run_id, baseline, ".git", content)
            }
            (false, Some(content)) => core
                .create_workspace_from_shared_baseline_with_initial_root_file(
                    run_id, &baseline, ".git", content,
                ),
            (true, None) => core.create_workspace(run_id, baseline),
            (false, None) => core.create_workspace_from_shared_baseline(run_id, &baseline),
        };
        let handle = match handle {
            Ok(handle) => handle,
            Err(error) => {
                let _ = core.abort_workspace_pair(run_id, &git_run_id);
                return Err(error.into());
            }
        };
        trace_workspace_phase(run_id, "content-namespace-created", started);
        let worktree = match materialize_content_workspace(
            provider.as_ref(),
            &data_root,
            run_id,
            &repo_root,
            &baseline_for_git,
            core.chunks(),
        ) {
            Ok(path) => path,
            Err(error) => {
                let _ = core.abort_workspace_pair(run_id, &git_run_id);
                return Err(error);
            }
        };
        let ordinary_content_owned = provider.is_none();
        trace_workspace_phase(run_id, "content-visible", started);
        let (git_baseline, git_baseline_owns_chunks, baseline_tree, baseline_view_commit) =
            match prepare_git_control_baseline(
                &repo_root,
                &worktree,
                &data_root,
                &baseline_for_git,
                core.chunks(),
            ) {
                Ok(prepared) => prepared,
                Err(error) => {
                    let _ = core.abort_workspace_pair(run_id, &git_run_id);
                    cleanup_failed_ordinary_paths(
                        &data_root,
                        run_id,
                        ordinary_content_owned,
                        &git_run_id,
                        false,
                    );
                    return Err(error);
                }
            };
        trace_workspace_phase(run_id, "git-baseline-prepared", started);
        let git_handle = if git_baseline_owns_chunks {
            core.create_overlay_workspace(&git_run_id, git_baseline.clone())
        } else {
            core.create_overlay_workspace_from_shared_baseline(&git_run_id, &git_baseline)
        };
        let git_handle = match git_handle {
            Ok(handle) => handle,
            Err(error) => {
                let _ = core.abort_workspace_pair(run_id, &git_run_id);
                cleanup_failed_ordinary_paths(
                    &data_root,
                    run_id,
                    ordinary_content_owned,
                    &git_run_id,
                    false,
                );
                return Err(error.into());
            }
        };
        trace_workspace_phase(run_id, "git-namespace-created", started);
        let private_git_dir = match materialize_overlay_workspace(
            provider.as_ref(),
            &data_root,
            &git_run_id,
            &git_baseline,
            core.chunks(),
        ) {
            Ok(path) => path,
            Err(error) => {
                let _ = core.abort_workspace_pair(run_id, &git_run_id);
                cleanup_failed_ordinary_paths(
                    &data_root,
                    run_id,
                    ordinary_content_owned,
                    &git_run_id,
                    false,
                );
                return Err(error);
            }
        };
        let ordinary_git_owned = provider.is_none();
        trace_workspace_phase(run_id, "git-namespace-visible", started);
        let initialized = initialize_private_git(
            &worktree,
            &private_git_dir,
            &baseline_tree,
            &baseline_view_commit,
            git_link_seeded,
        );
        let (baseline_tree, baseline_view_commit, private_index) = match initialized {
            Ok(result) => result,
            Err(error) => {
                let _ = core.abort_workspace_pair(run_id, &git_run_id);
                cleanup_failed_ordinary_paths(
                    &data_root,
                    run_id,
                    ordinary_content_owned,
                    &git_run_id,
                    ordinary_git_owned,
                );
                return Err(error);
            }
        };
        trace_workspace_phase(run_id, "git-initialized", started);
        if let Err(error) = publish_task_branch(&private_git_dir, run_id, &baseline_view_commit) {
            let _ = core.abort_workspace_pair(run_id, &git_run_id);
            cleanup_failed_ordinary_paths(
                &data_root,
                run_id,
                ordinary_content_owned,
                &git_run_id,
                ordinary_git_owned,
            );
            return Err(error);
        }
        let ordinary_identity = if provider.is_none() {
            let root = ordinary_workspace_root(&data_root);
            let identity = ordinary_workspace_identity(run_id, &baseline_hash);
            if let Err(error) = write_ordinary_identity(&root, run_id, &git_run_id, &identity) {
                let _ = core.abort_workspace_pair(run_id, &git_run_id);
                cleanup_failed_ordinary_paths(
                    &data_root,
                    run_id,
                    ordinary_content_owned,
                    &git_run_id,
                    ordinary_git_owned,
                );
                return Err(error);
            }
            Some(identity)
        } else {
            None
        };
        if let Err(error) = core.complete_workspace_pair(&handle, &git_handle) {
            let _ = core.abort_workspace_pair(run_id, &git_run_id);
            cleanup_failed_ordinary_paths(
                &data_root,
                run_id,
                ordinary_content_owned,
                &git_run_id,
                ordinary_git_owned,
            );
            if provider.is_none() {
                let _ = remove_ordinary_identity(&ordinary_workspace_root(&data_root), run_id);
            }
            return Err(error.into());
        }
        trace_workspace_phase(run_id, "pair-committed", started);
        let backend = match provider {
            Some(provider) => WorkspaceBackend::Provider {
                instance: provider.manifest().instance_id.clone(),
                configured_data_root,
            },
            None => {
                let root = ordinary_workspace_root(&data_root);
                let identity = ordinary_identity
                    .expect("ordinary workspace identity is prepared before pair commit");
                WorkspaceBackend::Ordinary { root, identity }
            }
        };
        Ok(Self {
            repo_root,
            worktree,
            private_git_dir,
            private_index,
            git_handle,
            run_id: run_id.into(),
            base_commit,
            baseline_hash,
            baseline_tree,
            baseline_view_commit,
            backend,
            data_root,
            core,
            handle,
            pair_lease,
        })
    }

    pub fn worktree_path(&self) -> &Path {
        &self.worktree
    }

    /// Branch that belongs only to this task, inside its private Git directory.
    pub fn task_branch(&self) -> String {
        task_branch_name(&self.run_id)
    }

    /// Original repository captured into this immutable workspace view.
    pub fn repository_path(&self) -> &Path {
        &self.repo_root
    }

    pub fn linked_git_dir(&self) -> &Path {
        &self.private_git_dir
    }

    pub fn git_index_path(&self) -> &Path {
        &self.private_index
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    /// Private Greppy Store for this workspace. This must live under the
    /// provider's writable data root, never beside a mounted workspace: the
    /// mount namespace intentionally exposes only WorkspaceCore-managed IDs.
    pub fn agent_data_root(&self) -> PathBuf {
        self.data_root.join("agent-data").join(&self.run_id)
    }

    /// Per-run tool scratch is provider-private for the same reason as the
    /// Greppy Store: arbitrary siblings are not part of the mounted namespace.
    pub fn agent_scratch_root(&self) -> PathBuf {
        self.data_root.join("agent-scratch").join(&self.run_id)
    }

    pub fn base_commit(&self) -> &str {
        &self.base_commit
    }

    /// A shared Base is keyed by clean HEAD and must never contain operator dirt.
    pub fn baseline_is_clean(&self) -> Result<bool, WorkspaceError> {
        let tree = git_ok(
            &self.repo_root,
            &["rev-parse", &format!("{}^{{tree}}", self.base_commit)],
        )?;
        Ok(tree == self.baseline_tree)
    }

    /// Restore the prior proposal only when its captured operator baseline still matches.
    pub fn restore_proposal(&self, ref_name: &str) -> Result<(), WorkspaceError> {
        self.verify_identity()?;
        let proposal = self.core.proposal(ref_name)?;
        validate_proposal_git_binding(&self.repo_root, &proposal)?;
        // A run that changed nothing leaves nothing to restore, whatever has
        // happened to the source since.
        if proposal.repository == self.repo_root && proposal.final_tree == proposal.baseline_tree {
            return Ok(());
        }
        if proposal.repository != self.repo_root
            || proposal.baseline_hash != self.baseline_hash
            || proposal.baseline_tree != self.baseline_tree
        {
            return Err(WorkspaceError::DirtyTarget {
                ref_name: ref_name.into(),
                detail: "session baseline changed; refusing to resume on unrelated source".into(),
            });
        }
        // Exact bytes: a trimmed or lossily decoded diff loses its final
        // newline and any binary hunk, and git apply rejects it as corrupt.
        let patch = git_bytes(
            &self.repo_root,
            &[
                "diff",
                "--binary",
                &proposal.baseline_tree,
                &proposal.final_tree,
            ],
        )?;
        let mut child = greppy_git::command()
            .arg("-C")
            .arg(&self.worktree)
            .args(["apply", "--binary", "--whitespace=nowarn", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("missing patch stdin"))?
            .write_all(&patch)?;
        output_text("git apply resumed proposal", child.wait_with_output()?)?;
        for group in &proposal.hardlink_groups {
            if let Some(first) = group.first() {
                ensure_safe_path_ancestors(&self.worktree, first, ref_name)?;
                let source = self.worktree.join(first);
                if !fs::symlink_metadata(&source)?.file_type().is_file() {
                    return Err(WorkspaceError::Unsupported(
                        "resume hardlink source is not a regular file".into(),
                    ));
                }
                for relative in group.iter().skip(1) {
                    ensure_safe_path_ancestors(&self.worktree, relative, ref_name)?;
                    let target = self.worktree.join(relative);
                    fs::remove_file(&target)?;
                    fs::hard_link(&source, target)?;
                }
            }
        }
        Ok(())
    }

    pub fn is_stable(&self) -> bool {
        false
    }

    pub fn ref_name(&self) -> String {
        format!("refs/greppy/agent/{}", self.run_id)
    }

    pub fn keep(&self) -> Result<(), WorkspaceError> {
        self.verify_identity()?;
        let expires_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_add(KEPT_WORKSPACE_TTL.as_secs());
        let record = KeptWorkspace {
            run_id: self.run_id.clone(),
            expires_at,
            repo_root: self.repo_root.clone(),
            worktree: self.worktree.clone(),
            private_git_dir: self.private_git_dir.clone(),
            private_index: self.private_index.clone(),
            base_commit: self.base_commit.clone(),
            baseline_hash: self.baseline_hash.clone(),
            baseline_tree: self.baseline_tree.clone(),
            baseline_view_commit: self.baseline_view_commit.clone(),
            backend: self.backend.clone(),
        };
        let path = kept_workspace_path(&self.data_root, &self.run_id);
        fs::create_dir_all(path.parent().expect("retention parent"))?;
        let bytes =
            serde_json::to_vec(&record).map_err(|error| io::Error::other(error.to_string()))?;
        let temporary = path.with_extension(format!("pending-{}", std::process::id()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, &path)?;
        sync_directory(path.parent().expect("retention parent"))?;
        self.core
            .keep_workspace_pair(&self.handle, &self.git_handle)?;
        Ok(())
    }

    pub fn finish(&self, message: &str) -> Result<RunOutcome, WorkspaceError> {
        self.finish_with_ref(message, self.ref_name(), false)
    }

    /// Like [`Self::finish`], but a run that changed no file leaves a commit
    /// too: its message is the answer.
    pub fn deliver(&self, message: &str) -> Result<RunOutcome, WorkspaceError> {
        self.finish_with_ref(message, self.ref_name(), true)
    }

    /// The commit a delivery is based on: the start commit, plus the changes
    /// that were not committed when the run began.
    pub fn baseline_view_commit(&self) -> &str {
        &self.baseline_view_commit
    }

    /// Paths that differ from the baseline now, as `(status letter, path)`.
    /// The index the Agent's own `git status` reads is left as it was.
    pub fn pending_changes(&self) -> Result<Vec<(char, String)>, WorkspaceError> {
        self.verify_identity()?;
        let index = fs::read(&self.private_index)?;
        let changes = self
            .staged_tree()
            .and_then(|(tree, _)| changed_files(&self.worktree, &self.baseline_tree, &tree));
        fs::write(&self.private_index, index)?;
        changes
    }

    /// Publish an immutable per-prompt checkpoint while a hosted session remains open.
    pub fn finish_checkpoint(
        &self,
        message: &str,
        sequence: u64,
    ) -> Result<RunOutcome, WorkspaceError> {
        self.finish_with_ref(
            message,
            format!("{}-turn-{sequence}", self.ref_name()),
            false,
        )
    }

    /// Stage raw backend paths through one shared ignore/index/hardlink policy.
    fn stage_proposal_paths(
        &self,
        backend_changed_paths: Vec<String>,
    ) -> Result<Vec<Vec<String>>, WorkspaceError> {
        let changed_paths = filter_agent_owned_ephemeral_paths(
            &self.worktree,
            &self.baseline_tree,
            backend_changed_paths.clone(),
        )?;
        let excluded_paths: Vec<_> = backend_changed_paths
            .iter()
            .filter(|path| !changed_paths.contains(path) && is_web_ephemeral_path(path))
            .cloned()
            .collect();
        // Git already excludes ignored metadata. An explicit negative pathspec
        // below an ignored directory makes `git add` reject that directory.
        let excluded_paths: Vec<_> =
            filter_ignored_paths(&self.worktree, &self.private_index, excluded_paths)?
                .into_iter()
                .map(|path| format!(":(literal,exclude){path}"))
                .collect();
        let changed_paths =
            filter_ignored_paths(&self.worktree, &self.private_index, changed_paths)?;
        let hardlink_groups = match &self.backend {
            WorkspaceBackend::Provider { .. } => {
                self.core.hardlink_groups(&self.handle, &changed_paths)?
            }
            WorkspaceBackend::Ordinary { .. } => ordinary_changed_hardlink_groups(
                &self.worktree,
                &self.private_index,
                &changed_paths,
            )?,
        };
        if !changed_paths.is_empty() {
            let mut query = vec!["ls-files", "-z", "--"];
            query.extend(changed_paths.iter().map(String::as_str));
            let tracked = git_with_index(&self.worktree, &self.private_index, &query)?;
            let tracked: std::collections::HashSet<_> = tracked
                .split('\0')
                .filter(|path| !path.is_empty())
                .collect();
            let (tracked_paths, new_paths): (Vec<_>, Vec<_>) = changed_paths
                .iter()
                .map(String::as_str)
                .partition(|path| tracked.contains(path));
            if !tracked_paths.is_empty() {
                // Even an already tracked file under an ignored directory can
                // make add -A return an ignored-path error after staging it.
                // Update known entries without asking Git to add ignored paths.
                let mut arguments = vec!["add", "-u", "--"];
                arguments.extend(tracked_paths);
                git_with_index(&self.worktree, &self.private_index, &arguments)?;
            }
            if !new_paths.is_empty() {
                let mut arguments = vec!["add", "-A", "--"];
                arguments.extend(new_paths);
                arguments.extend(excluded_paths.iter().map(String::as_str));
                git_with_index(&self.worktree, &self.private_index, &arguments)?;
            }
        }
        stage_hardlink_groups(
            &self.core,
            &self.handle,
            &self.worktree,
            &self.private_index,
            &hardlink_groups,
            matches!(&self.backend, WorkspaceBackend::Provider { .. }),
        )?;
        Ok(hardlink_groups)
    }

    /// The tree of everything the run changed, and its hard links.
    fn staged_tree(&self) -> Result<(String, Vec<Vec<String>>), WorkspaceError> {
        let backend_changed_paths = match &self.backend {
            WorkspaceBackend::Provider { .. } => self.core.changed_paths(&self.handle)?,
            WorkspaceBackend::Ordinary { .. } => {
                ordinary_changed_paths(&self.worktree, &self.private_index, &self.baseline_tree)?
            }
        };
        let hardlink_groups = self.stage_proposal_paths(backend_changed_paths)?;
        let tree = git_with_index(&self.worktree, &self.private_index, &["write-tree"])?;
        Ok((tree, hardlink_groups))
    }

    fn finish_with_ref(
        &self,
        message: &str,
        ref_name: String,
        always: bool,
    ) -> Result<RunOutcome, WorkspaceError> {
        self.verify_identity()?;
        let (final_tree, hardlink_groups) = self.staged_tree()?;
        if final_tree == self.baseline_tree && !always {
            return Ok(RunOutcome::Clean);
        }
        let commit_message = proposal_commit_message(message, &hardlink_groups);
        let commit = commit_tree(
            &self.worktree,
            &final_tree,
            &self.baseline_view_commit,
            &commit_message,
        )?;
        let export_ref = "refs/greppy/export/proposal";
        git_ok(&self.worktree, &["update-ref", export_ref, &commit])?;
        let baseline_export_ref = "refs/greppy/export/baseline";
        git_ok(
            &self.worktree,
            &[
                "update-ref",
                baseline_export_ref,
                &self.baseline_view_commit,
            ],
        )?;
        let private_git_source = git_compatible_path(&self.private_git_dir)?;
        git_ok(
            &self.repo_root,
            &[
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                path_text(&private_git_source)?,
                export_ref,
                baseline_export_ref,
            ],
        )?;

        let baseline_ref = format!("refs/greppy/baselines/{}", self.run_id);
        publish_proposal_transaction(
            &self.core,
            &self.handle,
            &self.repo_root,
            &ref_name,
            &baseline_ref,
            &self.baseline_view_commit,
            &self.baseline_tree,
            &final_tree,
            &commit,
            &hardlink_groups,
        )?;
        let patch = git_ok(
            &self.repo_root,
            &["diff", "--binary", &self.baseline_tree, &final_tree],
        )?;
        let stat = git_ok(
            &self.repo_root,
            &["diff", "--stat", &self.baseline_tree, &final_tree],
        )?;
        Ok(RunOutcome::Proposal {
            commit,
            ref_name,
            patch,
            stat,
        })
    }

    /// Apply only the Agent delta to the exact dirty baseline. `git apply`
    /// operates on the working tree without `--index`; an explicit index hash
    /// assertion proves that staged user state was left byte-identical.
    pub fn apply_to(&self, target_checkout: &Path, commit: &str) -> Result<(), WorkspaceError> {
        self.verify_identity()?;
        let ref_name = self.ref_name();
        apply_from_core(&self.core, target_checkout, &ref_name, Some(commit))
    }

    pub fn cleanup(self) -> Result<(), WorkspaceError> {
        self.verify_identity()?;
        if let WorkspaceBackend::Ordinary { root, identity } = &self.backend {
            let mut journal = OrdinaryCleanupJournal {
                schema: 1,
                run_id: self.run_id.clone(),
                git_id: self.git_handle.id().into(),
                identity: identity.clone(),
                core_removed: false,
            };
            let journal_path = persist_ordinary_cleanup_journal(root, &journal)?;
            let paths = [
                ("agent-data", self.agent_data_root()),
                ("agent-scratch", self.agent_scratch_root()),
                ("content", self.worktree.clone()),
                ("private-git", self.private_git_dir.clone()),
            ];
            let mut first_error = None;
            for (kind, path) in paths {
                if let Err(error) = remove_ordinary_cleanup_path(kind, &path) {
                    first_error.get_or_insert(error);
                }
            }
            if let Some(error) = first_error {
                return Err(error);
            }
            self.core
                .remove_workspace_pair(self.handle, self.git_handle)?;
            journal.core_removed = true;
            replace_ordinary_cleanup_journal(&journal_path, &journal)?;
            remove_ordinary_identity(root, &self.run_id)?;
            sync_directory(root)?;
            remove_ordinary_cleanup_journal(&journal_path)?;
            sync_directory(root)?;
        } else {
            for private_root in [self.agent_data_root(), self.agent_scratch_root()] {
                remove_ordinary_cleanup_path("provider-private", &private_root)?;
            }
            self.core
                .remove_workspace_pair(self.handle, self.git_handle)?;
        }
        let retention = kept_workspace_path(&self.data_root, &self.run_id);
        match fs::remove_file(retention) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        drop(self.pair_lease);
        Ok(())
    }

    fn verify_identity(&self) -> Result<(), WorkspaceError> {
        let (expected_worktree, expected_private_git) = match &self.backend {
            WorkspaceBackend::Provider {
                instance,
                configured_data_root,
            } => {
                let provider = ProviderInstallation::require_healthy(configured_data_root)?;
                if provider.manifest().instance_id != *instance {
                    return Err(WorkspaceError::Tampered {
                        path: self.worktree.clone(),
                        detail: "provider instance changed during the agent run".into(),
                    });
                }
                (
                    canonicalize_trusted_provider_path(
                        "workspace",
                        &provider.workspace_path(&self.run_id)?,
                    )?,
                    canonicalize_trusted_provider_path(
                        "private Git workspace",
                        &provider.workspace_path(self.git_handle.id())?,
                    )?,
                )
            }
            WorkspaceBackend::Ordinary { root, identity } => {
                verify_ordinary_identity(root, &self.run_id, self.git_handle.id(), identity)?;
                (
                    canonicalize_owned_ordinary_workspace(root, &self.run_id)?,
                    canonicalize_owned_ordinary_workspace(root, self.git_handle.id())?,
                )
            }
        };
        if expected_worktree != self.worktree
            || expected_private_git != self.private_git_dir
            || !self.private_git_dir.is_dir()
        {
            return Err(WorkspaceError::Tampered {
                path: self.worktree.clone(),
                detail: "mounted workspace or private Git directory disappeared".into(),
            });
        }
        let status = self.core.status(&self.handle)?;
        if status.base_commit != self.base_commit || status.baseline_hash != self.baseline_hash {
            return Err(WorkspaceError::Tampered {
                path: self.worktree.clone(),
                detail: "workspace baseline metadata changed".into(),
            });
        }
        let git_status = self.core.status(&self.git_handle)?;
        if !git_status.base_commit.starts_with("virtual-empty:") {
            return Err(WorkspaceError::Tampered {
                path: self.private_git_dir.clone(),
                detail: "private Git namespace lost its virtual empty-base binding".into(),
            });
        }
        Ok(())
    }
}

fn trace_workspace_phase(run_id: &str, phase: &str, started: Instant) {
    let Some(root) = std::env::var_os("GREPPY_WORKSPACE_PHASE_TRACE_DIR") else {
        return;
    };
    let root = PathBuf::from(root);
    if !root.is_absolute() || fs::create_dir_all(&root).is_err() {
        return;
    }
    let event = serde_json::json!({
        "run_id": run_id,
        "phase": phase,
        "elapsed_ms": started.elapsed().as_secs_f64() * 1_000.0,
    });
    let Ok(mut encoded) = serde_json::to_vec(&event) else {
        return;
    };
    encoded.push(b'\n');
    if let Ok(mut output) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join(format!("{run_id}.jsonl")))
    {
        let _ = output.write_all(&encoded);
    }
}

fn capture_tracked_repository(
    repository: &Path,
    core: &WorkspaceCore,
    run_id: &str,
    started: Instant,
) -> Result<(BaselineSnapshot, bool), WorkspaceError> {
    let repository = fs::canonicalize(repository)?;
    let before_request = core.repository_tracker_status(&repository)?;
    let minimum_epoch = before_request
        .as_ref()
        .filter(|status| !status.is_live_at(now_unix_ms()))
        .map_or(0, |status| status.epoch.saturating_add(1));
    core.request_repository_tracker(&repository)?;
    trace_workspace_phase(run_id, "tracker-requested", started);
    let wait_started = std::time::Instant::now();
    let mut liveness = TrackerLivenessWatch::default();
    let active = loop {
        let elapsed = wait_started.elapsed();
        if let Some(status) = core.repository_tracker_status(&repository)? {
            if status.state == RepositoryTrackerState::Active
                && status.epoch >= minimum_epoch
                && status.is_live_at(now_unix_ms())
            {
                trace_workspace_phase(run_id, "tracker-active", started);
                break status;
            }
            if status.state == RepositoryTrackerState::Gap {
                return Err(WorkspaceError::AdapterUnavailable(format!(
                    "repository tracker has an event gap: {}",
                    status
                        .detail
                        .unwrap_or_else(|| "unknown watcher failure".into())
                )));
            }
            let owner_alive = tracker_owner_is_alive(status.owner_pid);
            let heartbeat = status.heartbeat_unix_ms;
            if liveness.decide(elapsed, owner_alive, Some(heartbeat))
                == TrackerLivenessDecision::Expired
            {
                let detail = format!(
                    "state={:?}, epoch={}, owner_pid={}, heartbeat_age_ms={}",
                    status.state,
                    status.epoch,
                    status.owner_pid,
                    now_unix_ms().saturating_sub(status.heartbeat_unix_ms)
                );
                return Err(WorkspaceError::AdapterUnavailable(format!(
                    "repository tracker did not become live within {} seconds ({detail})",
                    elapsed.as_secs(),
                )));
            }
        } else if liveness.decide(elapsed, false, None) == TrackerLivenessDecision::Expired {
            return Err(WorkspaceError::AdapterUnavailable(format!(
                "repository tracker did not become live within {} seconds (tracker row missing)",
                elapsed.as_secs(),
            )));
        }
        thread::sleep(Duration::from_millis(20));
    };

    trace_workspace_phase(run_id, "tracker-fence-start", started);
    repository_tracker_fence(&repository, core, active.epoch)?;
    trace_workspace_phase(run_id, "tracker-fence-complete", started);
    if let Some(mut cached) = core.cached_repository_snapshot(&repository, active.epoch)? {
        trace_workspace_phase(run_id, "cached-snapshot-found", started);
        let cached_generation = cached.tracker_generation.ok_or_else(|| {
            WorkspaceError::AdapterUnavailable("cached baseline has no tracker generation".into())
        })?;
        let changes =
            core.repository_changes_since(&repository, active.epoch, cached_generation)?;
        let changed_paths = changes
            .paths
            .iter()
            .filter(|path| !is_repository_tracker_fence(path))
            .cloned()
            .collect::<Vec<_>>();
        if changed_paths.is_empty() {
            cached.tracker_generation = Some(changes.generation);
            return Ok((cached, false));
        }
        match capture_repository_incremental(
            &repository,
            core.chunks(),
            &cached,
            &changed_paths,
            active.epoch,
            changes.generation,
        ) {
            Ok(Some(mut incremental)) => {
                repository_tracker_fence(&repository, core, active.epoch)?;
                let trailing =
                    core.repository_changes_since(&repository, active.epoch, changes.generation)?;
                if repository_changes_preserve_snapshot(
                    &repository,
                    core.chunks(),
                    &incremental,
                    &trailing.paths,
                    active.epoch,
                    trailing.generation,
                )? {
                    incremental.tracker_generation = Some(trailing.generation);
                    return Ok((incremental, true));
                }
                release_snapshot(core.chunks(), incremental);
            }
            Ok(None) | Err(greppy_workspace_core::Error::ConcurrentRepositoryMutation) => {}
            Err(error) => return Err(error.into()),
        }
    }

    for attempt in 0..2 {
        let before = core
            .repository_tracker_status(&repository)?
            .ok_or_else(|| {
                WorkspaceError::AdapterUnavailable("repository tracker disappeared".into())
            })?;
        if before.state != RepositoryTrackerState::Active || before.epoch != active.epoch {
            return Err(WorkspaceError::AdapterUnavailable(
                format!(
                    "repository tracker invalid before snapshot capture: state={:?}, epoch={}, generation={}, expected_epoch={}, detail={}",
                    before.state,
                    before.epoch,
                    before.generation,
                    active.epoch,
                    before.detail.as_deref().unwrap_or("none")
                ),
            ));
        }
        let mut baseline = capture_repository_with_observer(&repository, core.chunks(), |phase| {
            trace_workspace_phase(run_id, phase, started)
        })?;
        trace_workspace_phase(run_id, "full-snapshot-captured", started);
        repository_tracker_fence(&repository, core, active.epoch)?;
        let after = core
            .repository_tracker_status(&repository)?
            .ok_or_else(|| {
                WorkspaceError::AdapterUnavailable("repository tracker disappeared".into())
            })?;
        if after.state != RepositoryTrackerState::Active || after.epoch != before.epoch {
            trace_workspace_phase(run_id, "tracker-invalidated-after-full-snapshot", started);
            release_snapshot(core.chunks(), baseline);
            return Err(WorkspaceError::AdapterUnavailable(format!(
                "repository tracker invalidated during snapshot capture: state={:?}, epoch={}, generation={}, expected_epoch={}, expected_generation={}, detail={}",
                after.state,
                after.epoch,
                after.generation,
                before.epoch,
                before.generation,
                after.detail.as_deref().unwrap_or("none")
            )));
        }
        let changes =
            core.repository_changes_since(&repository, before.epoch, before.generation)?;
        if repository_changes_preserve_snapshot(
            &repository,
            core.chunks(),
            &baseline,
            &changes.paths,
            before.epoch,
            changes.generation,
        )? {
            baseline.tracker_epoch = Some(after.epoch);
            baseline.tracker_generation = Some(changes.generation);
            return Ok((baseline, true));
        }
        trace_workspace_phase(
            run_id,
            "tracker-generation-changed-after-full-snapshot",
            started,
        );
        release_snapshot(core.chunks(), baseline);
        if attempt == 1 {
            return Err(WorkspaceError::Unsupported(
                "repository changed during both snapshot attempts".into(),
            ));
        }
    }
    unreachable!("two bounded snapshot attempts")
}

/// Distinguishes watcher noise caused by the snapshot's own reads from a real
/// repository mutation without trusting the backend's event classification.
///
/// macOS FSEvents reports atime-only reads as `Modify(Metadata(Any))`, the same
/// coarse bucket that may also contain a chmod. Re-capturing only the journaled
/// paths lets the repository hash decide: access-time noise preserves the
/// snapshot, while content, index and executable-bit changes remain mutations.
fn repository_changes_preserve_snapshot(
    repository: &Path,
    chunks: &ChunkStore,
    snapshot: &BaselineSnapshot,
    journal_paths: &[String],
    tracker_epoch: u64,
    tracker_generation: u64,
) -> Result<bool, WorkspaceError> {
    let changed_paths = journal_paths
        .iter()
        .filter(|path| !is_repository_tracker_fence(path))
        .cloned()
        .collect::<Vec<_>>();
    if changed_paths.is_empty() {
        return Ok(true);
    }

    match capture_repository_incremental(
        repository,
        chunks,
        snapshot,
        &changed_paths,
        tracker_epoch,
        tracker_generation,
    ) {
        Ok(Some(candidate)) => {
            let unchanged = candidate.baseline_hash == snapshot.baseline_hash;
            release_snapshot(chunks, candidate);
            Ok(unchanged)
        }
        Ok(None) | Err(greppy_workspace_core::Error::ConcurrentRepositoryMutation) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn is_repository_tracker_fence(path: &str) -> bool {
    path.starts_with(".git/greppy-tracker-fence-")
}

fn repository_tracker_fence(
    repository: &Path,
    core: &WorkspaceCore,
    epoch: u64,
) -> Result<u64, WorkspaceError> {
    let git_dir = PathBuf::from(
        git_ok(
            repository,
            &["rev-parse", "--path-format=absolute", "--absolute-git-dir"],
        )
        .map_err(|error| {
            WorkspaceError::Io(io::Error::other(format!(
                "cannot resolve repository Git directory before tracker fence: {error}"
            )))
        })?,
    );
    let deadline = std::time::Instant::now() + REPOSITORY_TRACKER_TIMEOUT;
    let mut attempt = 0u32;
    loop {
        let before = core
            .repository_tracker_status(repository)
            .map_err(|error| {
                WorkspaceError::Io(io::Error::other(format!(
                    "cannot read repository tracker status before fence: {error}"
                )))
            })?
            .ok_or_else(|| {
                WorkspaceError::AdapterUnavailable("repository tracker disappeared".into())
            })?;
        if before.state != RepositoryTrackerState::Active || before.epoch != epoch {
            return Err(WorkspaceError::AdapterUnavailable(format!(
                "repository tracker changed before fence: state={:?}, epoch={}, expected_epoch={}, generation={}, owner_pid={}, heartbeat_age_ms={}, detail={}",
                before.state,
                before.epoch,
                epoch,
                before.generation,
                before.owner_pid,
                now_unix_ms().saturating_sub(before.heartbeat_unix_ms),
                before.detail.as_deref().unwrap_or("none"),
            )));
        }
        // Parallel workspace creations in one process share the pid and can
        // read the same clock value; a per-process sequence keeps every fence
        // file distinct so one creator never removes another's fence.
        static FENCE_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let name = format!(
            "greppy-tracker-fence-{}-{}-{}-{attempt}",
            std::process::id(),
            now_unix_ns(),
            FENCE_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let path = git_dir.join(&name);
        let virtual_path = format!(".git/{name}");
        fs::write(&path, b"greppy.repository-tracker-fence.v1\n").map_err(|error| {
            WorkspaceError::Io(io::Error::new(
                error.kind(),
                format!(
                    "cannot write repository tracker fence {}: {error}",
                    path.display()
                ),
            ))
        })?;
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let wait = remaining.min(REPOSITORY_TRACKER_FENCE_ATTEMPT);
        let observed = wait_for_tracker_path(repository, core, epoch, &virtual_path, wait);
        let remove = fs::remove_file(&path);
        match observed {
            Ok(Some(generation)) => {
                remove.map_err(|error| {
                    WorkspaceError::Io(io::Error::new(
                        error.kind(),
                        format!(
                            "cannot remove observed repository tracker fence {}: {error}",
                            path.display()
                        ),
                    ))
                })?;
                // The observed create event is the ordering barrier: every
                // repository event before this fence has reached the journal.
                return Ok(generation);
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                remove.map_err(|error| {
                    WorkspaceError::Io(io::Error::new(
                        error.kind(),
                        format!(
                            "cannot remove unobserved repository tracker fence {}: {error}",
                            path.display()
                        ),
                    ))
                })?;
                attempt += 1;
            }
            Ok(None) => {
                remove?;
                return Err(WorkspaceError::AdapterUnavailable(format!(
                    "repository tracker fence timed out after {} seconds and {} attempts; set GREPPY_TRACKER_TRACE=1 for event-path diagnostics",
                    REPOSITORY_TRACKER_TIMEOUT.as_secs(),
                    attempt + 1
                )));
            }
            Err(error) => {
                let _ = remove;
                return Err(error);
            }
        }
    }
}

fn wait_for_tracker_path(
    repository: &Path,
    core: &WorkspaceCore,
    epoch: u64,
    expected_path: &str,
    timeout: Duration,
) -> Result<Option<u64>, WorkspaceError> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let status = core
            .repository_tracker_status(repository)
            .map_err(|error| {
                WorkspaceError::Io(io::Error::other(format!(
                    "cannot read repository tracker status while waiting for fence: {error}"
                )))
            })?
            .ok_or_else(|| {
                WorkspaceError::AdapterUnavailable("repository tracker disappeared".into())
            })?;
        if status.state != RepositoryTrackerState::Active || status.epoch != epoch {
            return Err(WorkspaceError::AdapterUnavailable(format!(
                "repository tracker lost continuity during fence: {}",
                status
                    .detail
                    .unwrap_or_else(|| "epoch/state changed".into())
            )));
        }
        if let Some(generation) = core
            .consume_repository_fence(repository, epoch, expected_path)
            .map_err(|error| {
                WorkspaceError::Io(io::Error::other(format!(
                    "cannot consume repository tracker fence event: {error}"
                )))
            })?
        {
            return Ok(Some(generation));
        }
        if std::time::Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Files that differ between two trees or commits, as `(status letter, path)`.
pub fn changed_files(
    repository: &Path,
    from: &str,
    to: &str,
) -> Result<Vec<(char, String)>, WorkspaceError> {
    let listing = git_bytes(
        repository,
        &[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-status",
            from,
            to,
        ],
    )?;
    let mut fields = listing
        .split(|byte| *byte == 0)
        .map(|field| String::from_utf8_lossy(field).into_owned());
    let mut files = Vec::new();
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        files.push((status.chars().next().unwrap_or('M'), path));
    }
    Ok(files)
}

/// Remove a delivery: its record and its refs. The commit stays in the object
/// store until Git collects it.
pub fn discard_proposal(repository: &Path, ref_name: &str) -> Result<(), WorkspaceError> {
    let data_root = workspace_data_root()?;
    let core = WorkspaceCore::open(data_root.join("core"))?;
    recover_proposal_publish_journals(&core)?;
    let _operation_lease = acquire_repository_operation_lease(&core, repository, ref_name)?;
    core.remove_proposal(ref_name)?;
    git_ok(repository, &["update-ref", "-d", ref_name])?;
    if let Some(name) = ref_name.strip_prefix(AGENT_REFS) {
        let run = checkpoint_of(name).unwrap_or(name);
        if !other_deliveries(repository, run, ref_name)? {
            git_ok(
                repository,
                &["update-ref", "-d", &format!("refs/greppy/baselines/{run}")],
            )?;
        }
    }
    Ok(())
}

const AGENT_REFS: &str = "refs/greppy/agent/";

/// The run whose numbered checkpoint `name` is: `<run>-turn-<number>`.
fn checkpoint_of(name: &str) -> Option<&str> {
    let (run, number) = name.rsplit_once("-turn-")?;
    (!run.is_empty() && !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(run)
}

/// Whether `run` has a delivery besides `ref_name`. All deliveries of a run
/// share one baseline ref, so it may only go with the last of them.
fn other_deliveries(repository: &Path, run: &str, ref_name: &str) -> Result<bool, WorkspaceError> {
    let repository = git_compatible_path(repository)?;
    let refs = git_ok(
        &repository,
        &["for-each-ref", "--format=%(refname)", AGENT_REFS],
    )?;
    Ok(refs
        .lines()
        .map(str::trim)
        .filter(|other| *other != ref_name)
        .filter_map(|other| other.strip_prefix(AGENT_REFS))
        .any(|name| name == run || checkpoint_of(name) == Some(run)))
}

/// Apply a persisted proposal after its agent workspace has been cleaned up.
pub fn apply_proposal(target_checkout: &Path, ref_name: &str) -> Result<(), WorkspaceError> {
    let data_root = workspace_data_root()?;
    let core = WorkspaceCore::open(data_root.join("core"))?;
    recover_proposal_publish_journals(&core)?;
    recover_apply_journals(&core)?;
    let _operation_lease = acquire_repository_operation_lease(&core, target_checkout, ref_name)?;
    apply_from_core(&core, target_checkout, ref_name, None)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProposalPublishJournal {
    schema: u32,
    workspace_id: String,
    ref_name: String,
    baseline_ref: String,
    repository: PathBuf,
    baseline_hash: String,
    baseline_view_commit: String,
    baseline_tree: String,
    final_tree: String,
    proposal_commit: String,
    #[serde(default)]
    hardlink_groups: Vec<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ApplyJournal {
    schema: u32,
    ref_name: String,
    repository: PathBuf,
    baseline_hash: String,
    baseline_tree: String,
    affected_paths: Vec<String>,
    modified_times: Vec<(String, i64)>,
    #[serde(default)]
    path_states: Vec<ApplyPathExpectation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ApplyPathExpectation {
    path: String,
    baseline: ApplyPathState,
    final_state: ApplyPathState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum ApplyPathState {
    Missing,
    File { content_hash: String, mode: u32 },
    Symlink { target_hash: String },
    Directory,
}

#[cfg(test)]
fn test_crash_point(point: &str) {
    if std::env::var_os("GREPPY_AGENT_TEST_CRASH_POINT").as_deref()
        == Some(std::ffi::OsStr::new(point))
    {
        std::process::abort();
    }
}

#[cfg(test)]
type ApplyTestHook = Box<dyn FnMut(&str, Option<&str>) + Send>;

#[cfg(test)]
static APPLY_TEST_HOOK: std::sync::Mutex<Option<ApplyTestHook>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn test_apply_hook(point: &str, path: Option<&str>) {
    if let Some(hook) = APPLY_TEST_HOOK.lock().unwrap().as_mut() {
        hook(point, path);
    }
}

#[cfg(not(test))]
fn test_apply_hook(_point: &str, _path: Option<&str>) {}

#[allow(clippy::too_many_arguments)]
fn publish_proposal_transaction(
    core: &WorkspaceCore,
    workspace: &WorkspaceHandle,
    repository: &Path,
    ref_name: &str,
    baseline_ref: &str,
    baseline_view_commit: &str,
    baseline_tree: &str,
    final_tree: &str,
    proposal_commit: &str,
    hardlink_groups: &[Vec<String>],
) -> Result<(), WorkspaceError> {
    let _operation_lease = acquire_repository_operation_lease(core, repository, ref_name)?;
    let baseline = core.workspace_baseline(workspace)?;
    let journal = ProposalPublishJournal {
        schema: 1,
        workspace_id: workspace.id().into(),
        ref_name: ref_name.into(),
        baseline_ref: baseline_ref.into(),
        repository: repository.canonicalize()?,
        baseline_hash: baseline.baseline_hash,
        baseline_view_commit: baseline_view_commit.into(),
        baseline_tree: baseline_tree.into(),
        final_tree: final_tree.into(),
        proposal_commit: proposal_commit.into(),
        hardlink_groups: hardlink_groups.to_vec(),
    };
    validate_proposal_publish_journal(core, &journal, Path::new("proposal publication"))?;
    let journal_path = publish_proposal_journal(core, &journal)?;
    let result = (|| -> Result<(), WorkspaceError> {
        git_ok(
            &journal.repository,
            &[
                "update-ref",
                &journal.baseline_ref,
                &journal.baseline_view_commit,
            ],
        )?;
        core.preserve_proposal(
            workspace,
            &journal.ref_name,
            &journal.baseline_tree,
            &journal.final_tree,
            &journal.proposal_commit,
            &journal.hardlink_groups,
        )?;
        #[cfg(test)]
        test_crash_point("proposal-after-core-record");
        git_ok(
            &journal.repository,
            &["update-ref", &journal.ref_name, &journal.proposal_commit],
        )?;
        Ok(())
    })();
    match result {
        Ok(()) => remove_proposal_publish_journal(&journal_path),
        Err(error) => {
            if recover_proposal_publish_journal_locked(core, &journal_path, &journal)? {
                Ok(())
            } else {
                Err(error)
            }
        }
    }
}

fn proposal_publish_journal_root(core: &WorkspaceCore) -> PathBuf {
    core.root().join("proposal-publish-journals")
}

fn publish_proposal_journal(
    core: &WorkspaceCore,
    journal: &ProposalPublishJournal,
) -> Result<PathBuf, WorkspaceError> {
    let root = proposal_publish_journal_root(core);
    fs::create_dir_all(&root)?;
    let mut hasher = Sha256::new();
    hasher.update(journal.repository.as_os_str().to_string_lossy().as_bytes());
    hasher.update([0]);
    hasher.update(journal.ref_name.as_bytes());
    let id = format!("{:x}", hasher.finalize());
    let path = root.join(format!("{id}.json"));
    let temporary = root.join(format!(".{id}.{}.tmp", std::process::id()));
    let bytes = serde_json::to_vec(journal)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temporary)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, &path)?;
    sync_directory(&root)?;
    Ok(path)
}

fn recover_proposal_publish_journals(core: &WorkspaceCore) -> Result<(), WorkspaceError> {
    let root = proposal_publish_journal_root(core);
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut paths = entries
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
        .collect::<Vec<_>>();
    paths.sort();
    for path in paths {
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            return Err(WorkspaceError::Tampered {
                path,
                detail: "proposal publication journal is not a regular file".into(),
            });
        }
        let bytes = fs::read(&path)?;
        let journal: ProposalPublishJournal =
            serde_json::from_slice(&bytes).map_err(|error| WorkspaceError::Tampered {
                path: path.clone(),
                detail: format!("proposal publication journal is invalid: {error}"),
            })?;
        recover_proposal_publish_journal(core, &path, &journal)?;
    }
    Ok(())
}

fn recover_proposal_publish_journal(
    core: &WorkspaceCore,
    journal_path: &Path,
    journal: &ProposalPublishJournal,
) -> Result<bool, WorkspaceError> {
    let _operation_lease =
        acquire_repository_operation_lease(core, &journal.repository, &journal.ref_name)?;
    recover_proposal_publish_journal_locked(core, journal_path, journal)
}

fn recover_proposal_publish_journal_locked(
    core: &WorkspaceCore,
    journal_path: &Path,
    journal: &ProposalPublishJournal,
) -> Result<bool, WorkspaceError> {
    let _workspace = validate_proposal_publish_journal(core, journal, journal_path)?;
    let proposal = if core.has_proposal(&journal.ref_name)? {
        Some(core.proposal(&journal.ref_name)?)
    } else {
        None
    };
    if let Some(proposal) = proposal.as_ref() {
        if proposal.repository != journal.repository
            || proposal.baseline_hash != journal.baseline_hash
            || proposal.baseline_tree != journal.baseline_tree
            || proposal.final_tree != journal.final_tree
            || proposal.proposal_commit != journal.proposal_commit
            || proposal.hardlink_groups != journal.hardlink_groups
        {
            return Err(WorkspaceError::Tampered {
                path: journal_path.to_path_buf(),
                detail: "proposal publication journal does not match the pinned proposal".into(),
            });
        }
    }
    let proposal_ref = read_optional_commit_ref(&journal.repository, &journal.ref_name)?;
    let baseline_ref = read_optional_commit_ref(&journal.repository, &journal.baseline_ref)?;
    let complete = proposal.is_some()
        && proposal_ref.as_deref() == Some(journal.proposal_commit.as_str())
        && baseline_ref.as_deref() == Some(journal.baseline_view_commit.as_str());
    if complete {
        remove_proposal_publish_journal(journal_path)?;
        return Ok(true);
    }
    delete_ref_if_expected(
        &journal.repository,
        &journal.ref_name,
        proposal_ref,
        &journal.proposal_commit,
        journal_path,
    )?;
    if !other_deliveries(
        &journal.repository,
        &journal.workspace_id,
        &journal.ref_name,
    )? {
        delete_ref_if_expected(
            &journal.repository,
            &journal.baseline_ref,
            baseline_ref,
            &journal.baseline_view_commit,
            journal_path,
        )?;
    }
    if proposal.is_some() {
        core.remove_proposal(&journal.ref_name)?;
    }
    remove_proposal_publish_journal(journal_path)?;
    Ok(false)
}

fn validate_proposal_publish_journal(
    core: &WorkspaceCore,
    journal: &ProposalPublishJournal,
    journal_path: &Path,
) -> Result<WorkspaceHandle, WorkspaceError> {
    let invalid = |detail: &str| WorkspaceError::Tampered {
        path: journal_path.to_path_buf(),
        detail: detail.into(),
    };
    if journal.schema != 1 {
        return Err(invalid("unsupported proposal publication journal schema"));
    }
    validate_run_id(&journal.workspace_id)?;
    let name = journal.ref_name.strip_prefix(AGENT_REFS);
    if !name.is_some_and(|name| {
        name == journal.workspace_id || checkpoint_of(name) == Some(journal.workspace_id.as_str())
    }) || journal.baseline_ref != format!("refs/greppy/baselines/{}", journal.workspace_id)
    {
        return Err(invalid(
            "proposal publication refs do not match the workspace id",
        ));
    }
    for (name, value) in [
        (
            "baseline view commit",
            journal.baseline_view_commit.as_str(),
        ),
        ("baseline tree", journal.baseline_tree.as_str()),
        ("final tree", journal.final_tree.as_str()),
        ("proposal commit", journal.proposal_commit.as_str()),
    ] {
        if !matches!(value.len(), 40 | 64) || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(invalid(&format!("invalid {name}")));
        }
    }
    let mut seen_paths = BTreeSet::new();
    let mut prior_group = None::<&Vec<String>>;
    for group in &journal.hardlink_groups {
        if group.len() < 2 {
            return Err(invalid(
                "proposal hardlink group must contain at least two paths",
            ));
        }
        if prior_group.is_some_and(|prior| prior >= group) {
            return Err(invalid("proposal hardlink groups are not canonical"));
        }
        let mut prior_path = None::<&String>;
        for path in group {
            validate_apply_path(path)?;
            if prior_path.is_some_and(|prior| prior >= path) || !seen_paths.insert(path) {
                return Err(invalid(
                    "proposal hardlink paths are not canonical and disjoint",
                ));
            }
            prior_path = Some(path);
        }
        prior_group = Some(group);
    }
    let repository = journal.repository.canonicalize()?;
    if repository != journal.repository {
        return Err(invalid("proposal publication repository is not canonical"));
    }
    let workspace = core.open_workspace(&journal.workspace_id)?;
    let baseline = core.workspace_baseline(&workspace)?;
    if baseline.repository != repository || baseline.baseline_hash != journal.baseline_hash {
        return Err(invalid(
            "proposal publication journal does not match the workspace baseline",
        ));
    }
    validate_commit_hardlink_binding(
        &repository,
        &journal.proposal_commit,
        &journal.hardlink_groups,
    )?;
    Ok(workspace)
}

fn read_optional_commit_ref(
    repository: &Path,
    ref_name: &str,
) -> Result<Option<String>, WorkspaceError> {
    let expression = format!("{ref_name}^{{commit}}");
    let git_repository = git_compatible_path(repository)?;
    let output = greppy_git::command()
        .args(["rev-parse", "--verify", "--quiet", &expression])
        .current_dir(git_repository)
        .output()?;
    if output.status.success() {
        return Ok(Some(String::from_utf8_lossy(&output.stdout).trim().into()));
    }
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    Err(git_failed("git read proposal publication ref", &output))
}

fn delete_ref_if_expected(
    repository: &Path,
    ref_name: &str,
    observed: Option<String>,
    expected: &str,
    journal_path: &Path,
) -> Result<(), WorkspaceError> {
    let Some(observed) = observed else {
        return Ok(());
    };
    if observed != expected {
        return Err(WorkspaceError::Tampered {
            path: journal_path.to_path_buf(),
            detail: format!("{ref_name} moved during proposal publication recovery"),
        });
    }
    git_ok(repository, &["update-ref", "-d", ref_name, expected])?;
    Ok(())
}

fn remove_proposal_publish_journal(path: &Path) -> Result<(), WorkspaceError> {
    fs::remove_file(path)?;
    if let Some(parent) = path.parent() {
        sync_directory(parent)?;
    }
    Ok(())
}

fn acquire_repository_operation_lease(
    core: &WorkspaceCore,
    repository: &Path,
    ref_name: &str,
) -> Result<greppy_workspace_core::WorkspaceOperationLease, WorkspaceError> {
    core.try_repository_operation_lease(repository)?
        .ok_or_else(|| WorkspaceError::Conflict {
            ref_name: ref_name.into(),
            detail: "another proposal/apply operation is active for this repository".into(),
        })
}

fn apply_from_core(
    core: &WorkspaceCore,
    target_checkout: &Path,
    ref_name: &str,
    expected_commit: Option<&str>,
) -> Result<(), WorkspaceError> {
    let proposal = core.proposal(ref_name)?;
    if expected_commit.is_some_and(|commit| proposal.proposal_commit != commit) {
        return Err(WorkspaceError::Tampered {
            path: target_checkout.to_path_buf(),
            detail: "requested commit does not match pinned proposal metadata".into(),
        });
    }
    let canonical_target = target_checkout.canonicalize()?;
    if canonical_target != proposal.repository {
        return Err(WorkspaceError::DirtyTarget {
            ref_name: ref_name.into(),
            detail: "proposal belongs to a different repository".into(),
        });
    }
    validate_proposal_git_binding(&canonical_target, &proposal)?;
    let observed = capture_repository(&canonical_target, core.chunks())?;
    let observed_hash = observed.baseline_hash.clone();
    release_snapshot(core.chunks(), observed);
    if observed_hash != proposal.baseline_hash {
        return Err(WorkspaceError::DirtyTarget {
            ref_name: ref_name.into(),
            detail: format!(
                "baseline hash is {observed_hash}, expected {}",
                proposal.baseline_hash
            ),
        });
    }
    test_apply_hook("apply-after-baseline-validation", None);

    let index_path = git_path(&canonical_target, "index")?;
    let index_before = hash_optional_file(&index_path)?;
    let affected_paths = apply_affected_paths(&canonical_target, &proposal)?;
    let path_states = apply_path_expectations(&canonical_target, &proposal, &affected_paths)?;
    let journal = ApplyJournal {
        schema: 2,
        ref_name: ref_name.into(),
        repository: canonical_target.clone(),
        baseline_hash: proposal.baseline_hash.clone(),
        baseline_tree: proposal.baseline_tree.clone(),
        affected_paths,
        modified_times: proposal
            .baseline
            .entries
            .iter()
            .filter(|entry| entry.kind != greppy_workspace_core::EntryKind::Tombstone)
            .map(|entry| (entry.path.clone(), entry.modified_unix_ns))
            .collect(),
        path_states,
    };
    let journal_path = publish_apply_journal(core, &journal)?;
    test_apply_hook("apply-before-preflight", None);
    ensure_paths_match_baseline(&canonical_target, ref_name, &journal.path_states)?;
    let baseline_classes = journal
        .path_states
        .iter()
        .map(|expected| (expected.path.clone(), RecoveryPathClass::Baseline))
        .collect::<Vec<_>>();
    ensure_baseline_hardlink_integrity(
        &canonical_target,
        &proposal.baseline.hardlink_groups,
        &baseline_classes,
        ref_name,
    )?;
    for expected in &journal.path_states {
        let path = &expected.path;
        // This narrows, but cannot eliminate, the race with an uncooperative
        // writer between observation and replacement. Recovery remains
        // conservative and never treats an unknown state as ours.
        ensure_safe_path_ancestors(&canonical_target, path, ref_name)?;
        if visible_path_state(&canonical_target.join(path))? != expected.baseline {
            return Err(WorkspaceError::Conflict {
                ref_name: ref_name.into(),
                detail: format!("working-tree path changed before apply: {path}"),
            });
        }
        if let Err(error) =
            materialize_git_tree_entry(&canonical_target, &proposal.final_tree, path)
        {
            restore_apply_journal(core, &journal_path, &journal)?;
            return Err(error);
        }
        if visible_path_state(&canonical_target.join(path))? != expected.final_state {
            restore_apply_journal(core, &journal_path, &journal)?;
            return Err(WorkspaceError::Conflict {
                ref_name: ref_name.into(),
                detail: format!("working-tree path changed while applying: {path}"),
            });
        }
        test_apply_hook("apply-after-path", Some(path));
        #[cfg(test)]
        if journal.path_states.first() == Some(expected) {
            test_crash_point("apply-after-first-path");
        }
    }
    if let Err(error) = materialize_hardlink_groups_checked(
        &canonical_target,
        &proposal.hardlink_groups,
        &journal.path_states,
        ref_name,
        |expected| &expected.final_state,
    ) {
        restore_apply_journal(core, &journal_path, &journal)?;
        return Err(error);
    }
    for group in &proposal.hardlink_groups {
        if !hardlink_group_matches(&canonical_target, group)? {
            restore_apply_journal(core, &journal_path, &journal)?;
            return Err(WorkspaceError::Conflict {
                ref_name: ref_name.into(),
                detail: format!(
                    "proposal hardlink group changed during apply: {}",
                    group.join(", ")
                ),
            });
        }
    }
    let index_after = hash_optional_file(&index_path)?;
    if index_before != index_after {
        restore_apply_journal(core, &journal_path, &journal)?;
        return Err(WorkspaceError::Tampered {
            path: index_path,
            detail: "Git index changed during a worktree-only apply".into(),
        });
    }
    let final_index = journal_path.with_extension("final-index");
    let git_target = git_compatible_path(&canonical_target)?;
    let git_final_index = git_compatible_path(&final_index)?;
    let read_final = greppy_git::command()
        .args([
            "-C",
            path_text(&git_target)?,
            "read-tree",
            &proposal.final_tree,
        ])
        .env("GIT_INDEX_FILE", &git_final_index)
        .output()?;
    if !read_final.status.success() {
        restore_apply_journal(core, &journal_path, &journal)?;
        return Err(git_failed(
            "git read-tree for final apply check",
            &read_final,
        ));
    }
    let _ = greppy_git::command()
        .args(["-C", path_text(&git_target)?, "update-index", "--refresh"])
        .env("GIT_INDEX_FILE", &git_final_index)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    let final_check = greppy_git::command()
        .args([
            "-C",
            path_text(&git_target)?,
            "diff-files",
            "--name-status",
            "--",
        ])
        .env("GIT_INDEX_FILE", &git_final_index)
        .output()?;
    let _ = fs::remove_file(final_index);
    if !final_check.status.success() || !final_check.stdout.is_empty() {
        restore_apply_journal(core, &journal_path, &journal)?;
        return Err(WorkspaceError::Tampered {
            path: canonical_target,
            detail: format!(
                "working tree does not exactly match the proposal final tree after apply: {}",
                String::from_utf8_lossy(&final_check.stdout).trim()
            ),
        });
    }
    remove_apply_journal(&journal_path)?;
    Ok(())
}

fn validate_proposal_git_binding(
    repository: &Path,
    proposal: &ProposalRecord,
) -> Result<(), WorkspaceError> {
    let git_repository = git_compatible_path(repository)?;
    let read_git = |args: &[&str], subject: &str| -> Result<String, WorkspaceError> {
        let output = greppy_git::command()
            .args(args)
            .current_dir(&git_repository)
            .output()?;
        if !output.status.success() {
            return Err(WorkspaceError::Tampered {
                path: repository.to_path_buf(),
                detail: format!(
                    "proposal {subject} is not present in the repository object graph: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().into())
    };

    let ref_expression = format!("{}^{{commit}}", proposal.ref_name);
    let ref_commit = read_git(&["rev-parse", "--verify", &ref_expression], "ref")?;
    if ref_commit != proposal.proposal_commit {
        return Err(WorkspaceError::Tampered {
            path: repository.to_path_buf(),
            detail: "proposal ref does not resolve to its pinned commit".into(),
        });
    }

    let parents = read_git(
        &[
            "rev-list",
            "--parents",
            "-n",
            "1",
            &proposal.proposal_commit,
        ],
        "commit",
    )?;
    let parents = parents.split_ascii_whitespace().collect::<Vec<_>>();
    if parents.len() != 2 {
        return Err(WorkspaceError::Tampered {
            path: repository.to_path_buf(),
            detail: "proposal must have exactly one parent".into(),
        });
    }
    // Legacy proposals used clean HEAD directly. New proposals use the pinned
    // visible baseline commit so git show/cherry-pick contain only agent changes.
    if parents[1] != proposal.base_commit {
        let parent_tree = read_git(
            &["rev-parse", &format!("{}^{{tree}}", parents[1])],
            "parent tree",
        )?;
        let ancestry = read_git(
            &["rev-list", "--parents", "-n", "1", parents[1]],
            "baseline parent",
        )?;
        if parent_tree != proposal.baseline_tree
            || ancestry.split_ascii_whitespace().collect::<Vec<_>>()
                != [parents[1], proposal.base_commit.as_str()]
        {
            return Err(WorkspaceError::Tampered {
                path: repository.to_path_buf(),
                detail: "proposal parent does not bind the pinned visible baseline and clean HEAD"
                    .into(),
            });
        }
    }

    let tree_expression = format!("{}^{{tree}}", proposal.proposal_commit);
    let final_tree = read_git(&["rev-parse", "--verify", &tree_expression], "final tree")?;
    if final_tree != proposal.final_tree {
        return Err(WorkspaceError::Tampered {
            path: repository.to_path_buf(),
            detail: "proposal commit tree does not match the pinned final tree".into(),
        });
    }
    let baseline_expression = format!("{}^{{tree}}", proposal.baseline_tree);
    let baseline_tree = read_git(
        &["rev-parse", "--verify", &baseline_expression],
        "baseline tree",
    )?;
    if baseline_tree != proposal.baseline_tree {
        return Err(WorkspaceError::Tampered {
            path: repository.to_path_buf(),
            detail: "proposal baseline tree is not a canonical Git tree".into(),
        });
    }
    validate_commit_hardlink_binding(
        repository,
        &proposal.proposal_commit,
        &proposal.hardlink_groups,
    )?;
    Ok(())
}

const HARDLINK_BINDING_TRAILER: &str = "Greppy-Hardlinks-SHA256: ";

fn proposal_hardlink_digest(groups: &[Vec<String>]) -> String {
    let mut digest = Sha256::new();
    digest.update(b"greppy-proposal-hardlinks-v1\0");
    digest.update((groups.len() as u64).to_le_bytes());
    for group in groups {
        digest.update((group.len() as u64).to_le_bytes());
        for path in group {
            digest.update((path.len() as u64).to_le_bytes());
            digest.update(path.as_bytes());
        }
    }
    format!("{:x}", digest.finalize())
}

fn proposal_commit_message(message: &str, hardlink_groups: &[Vec<String>]) -> String {
    format!(
        "{}\n\n{}{}",
        message.trim_end(),
        HARDLINK_BINDING_TRAILER,
        proposal_hardlink_digest(hardlink_groups)
    )
}

fn validate_commit_hardlink_binding(
    repository: &Path,
    proposal_commit: &str,
    hardlink_groups: &[Vec<String>],
) -> Result<(), WorkspaceError> {
    let git_repository = git_compatible_path(repository)?;
    let output = greppy_git::command()
        .args(["show", "-s", "--format=%B", proposal_commit])
        .current_dir(git_repository)
        .output()?;
    if !output.status.success() {
        return Err(git_failed("git show proposal hardlink binding", &output));
    }
    let message = String::from_utf8_lossy(&output.stdout);
    let bindings = message
        .lines()
        .filter_map(|line| line.strip_prefix(HARDLINK_BINDING_TRAILER))
        .collect::<Vec<_>>();
    let expected = proposal_hardlink_digest(hardlink_groups);
    if bindings.as_slice() != [expected.as_str()] {
        return Err(WorkspaceError::Tampered {
            path: repository.to_path_buf(),
            detail: "proposal commit does not bind the pinned hardlink topology".into(),
        });
    }
    Ok(())
}

fn changed_paths(
    repository: &Path,
    baseline: &str,
    final_tree: &str,
) -> Result<Vec<String>, WorkspaceError> {
    let bytes = git_bytes(
        repository,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            baseline,
            final_tree,
        ],
    )?;
    let mut paths = Vec::new();
    for value in bytes
        .split(|byte| *byte == 0)
        .filter(|value| !value.is_empty())
    {
        let path = String::from_utf8(value.to_vec()).map_err(|_| {
            WorkspaceError::Unsupported("proposal contains a non-UTF-8 path".into())
        })?;
        validate_apply_path(&path)?;
        paths.push(path);
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn stage_hardlink_groups(
    core: &WorkspaceCore,
    workspace: &WorkspaceHandle,
    worktree: &Path,
    index: &Path,
    hardlink_groups: &[Vec<String>],
    use_core_metadata: bool,
) -> Result<(), WorkspaceError> {
    for group in hardlink_groups {
        let Some(canonical) = group.first() else {
            return Err(WorkspaceError::Tampered {
                path: worktree.to_path_buf(),
                detail: "proposal contains an empty hardlink group".into(),
            });
        };
        let mode = if use_core_metadata {
            core.metadata(workspace, canonical)?
                .ok_or_else(|| WorkspaceError::Tampered {
                    path: worktree.join(canonical),
                    detail: "hardlink group canonical path disappeared before staging".into(),
                })?
                .mode
        } else {
            ordinary_file_mode(&worktree.join(canonical))?
        };
        let mode = if mode & 0o111 != 0 {
            "100755"
        } else {
            "100644"
        };
        let object = git_ok(
            worktree,
            &["hash-object", "-w", "--no-filters", "--", canonical],
        )?;
        for path in group {
            validate_apply_path(path)?;
            let cache_info = format!("{mode},{object},{path}");
            git_with_index(
                worktree,
                index,
                &["update-index", "--add", "--cacheinfo", &cache_info],
            )?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn ordinary_file_mode(path: &Path) -> Result<u32, WorkspaceError> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(WorkspaceError::Tampered {
            path: path.into(),
            detail: "hardlink group canonical path is not a regular file".into(),
        });
    }
    Ok(metadata.permissions().mode())
}

#[cfg(windows)]
fn ordinary_file_mode(path: &Path) -> Result<u32, WorkspaceError> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(WorkspaceError::Tampered {
            path: path.into(),
            detail: "hardlink group canonical path is not a regular file".into(),
        });
    }
    Ok(0o644)
}

fn apply_affected_paths(
    repository: &Path,
    proposal: &ProposalRecord,
) -> Result<Vec<String>, WorkspaceError> {
    let mut affected_paths =
        changed_paths(repository, &proposal.baseline_tree, &proposal.final_tree)?
            .into_iter()
            .collect::<BTreeSet<_>>();
    for path in proposal.hardlink_groups.iter().flatten() {
        validate_apply_path(path)?;
        affected_paths.insert(path.clone());
    }
    for group in &proposal.baseline.hardlink_groups {
        if group.iter().any(|path| affected_paths.contains(path)) {
            for path in group {
                validate_apply_path(path)?;
                affected_paths.insert(path.clone());
            }
        }
    }
    Ok(affected_paths.into_iter().collect())
}

fn apply_path_expectations(
    repository: &Path,
    proposal: &ProposalRecord,
    affected_paths: &[String],
) -> Result<Vec<ApplyPathExpectation>, WorkspaceError> {
    affected_paths
        .iter()
        .map(|path| {
            Ok(ApplyPathExpectation {
                path: path.clone(),
                baseline: pinned_baseline_path_state(repository, proposal, path)?,
                final_state: git_tree_path_state(repository, &proposal.final_tree, path)?,
            })
        })
        .collect()
}

fn journal_path_expectations(
    repository: &Path,
    proposal: &ProposalRecord,
    journal: &ApplyJournal,
    journal_path: &Path,
) -> Result<Vec<ApplyPathExpectation>, WorkspaceError> {
    if journal.path_states.is_empty() {
        // Schema-1 journals predate per-path states. Reconstruct them from the
        // pinned proposal rather than trusting the current working tree.
        return journal
            .affected_paths
            .iter()
            .map(|path| {
                Ok(ApplyPathExpectation {
                    path: path.clone(),
                    baseline: pinned_baseline_path_state(repository, proposal, path)?,
                    final_state: git_tree_path_state(repository, &proposal.final_tree, path)?,
                })
            })
            .collect();
    }
    if journal.path_states.len() != journal.affected_paths.len() {
        return Err(WorkspaceError::Tampered {
            path: journal_path.to_path_buf(),
            detail: "apply journal path-state count does not match affected paths".into(),
        });
    }
    for (path, expected) in journal.affected_paths.iter().zip(&journal.path_states) {
        if expected.path != *path
            || expected.baseline != pinned_baseline_path_state(repository, proposal, path)?
            || expected.final_state != git_tree_path_state(repository, &proposal.final_tree, path)?
        {
            return Err(WorkspaceError::Tampered {
                path: journal_path.to_path_buf(),
                detail: "apply journal path states do not match its pinned proposal".into(),
            });
        }
    }
    Ok(journal.path_states.clone())
}

fn pinned_baseline_path_state(
    repository: &Path,
    proposal: &ProposalRecord,
    path: &str,
) -> Result<ApplyPathState, WorkspaceError> {
    validate_apply_path(path)?;
    if let Some(entry) = proposal
        .baseline
        .entries
        .iter()
        .find(|entry| entry.path == path)
    {
        return Ok(match entry.kind {
            EntryKind::Tombstone => ApplyPathState::Missing,
            EntryKind::File => ApplyPathState::File {
                content_hash: entry.content_hash.clone(),
                mode: expected_file_mode(entry.mode),
            },
            EntryKind::Symlink => ApplyPathState::Symlink {
                target_hash: entry.content_hash.clone(),
            },
        });
    }
    if proposal
        .baseline
        .directories
        .iter()
        .any(|directory| directory.path == path)
    {
        return Ok(ApplyPathState::Directory);
    }
    git_tree_path_state(repository, &proposal.baseline_tree, path)
}

fn git_tree_path_state(
    repository: &Path,
    tree: &str,
    relative: &str,
) -> Result<ApplyPathState, WorkspaceError> {
    validate_apply_path(relative)?;
    let listing = git_bytes(repository, &["ls-tree", "-z", tree, "--", relative])?;
    if listing.is_empty() {
        return Ok(ApplyPathState::Missing);
    }
    let record = listing
        .strip_suffix(&[0])
        .ok_or_else(|| WorkspaceError::Tampered {
            path: repository.join(relative),
            detail: "Git tree entry is not NUL terminated".into(),
        })?;
    let tab = record
        .iter()
        .position(|byte| *byte == b'\t')
        .ok_or_else(|| WorkspaceError::Tampered {
            path: repository.join(relative),
            detail: "Git tree entry has no path separator".into(),
        })?;
    let header = std::str::from_utf8(&record[..tab]).map_err(|_| WorkspaceError::Tampered {
        path: repository.join(relative),
        detail: "Git tree entry header is not UTF-8".into(),
    })?;
    let listed_path =
        std::str::from_utf8(&record[tab + 1..]).map_err(|_| WorkspaceError::Tampered {
            path: repository.join(relative),
            detail: "Git tree entry path is not UTF-8".into(),
        })?;
    if listed_path != relative {
        return Err(WorkspaceError::Tampered {
            path: repository.join(relative),
            detail: "Git tree returned a different path than requested".into(),
        });
    }
    let mut fields = header.split_ascii_whitespace();
    let mode = fields.next().unwrap_or_default();
    let kind = fields.next().unwrap_or_default();
    let oid = fields.next().unwrap_or_default();
    if fields.next().is_some() || kind != "blob" || oid.len() != 40 && oid.len() != 64 {
        return Err(WorkspaceError::Tampered {
            path: repository.join(relative),
            detail: format!("unsupported Git tree entry {header:?}"),
        });
    }
    let bytes = git_bytes(repository, &["cat-file", "blob", oid])?;
    let hash = blake3::hash(&bytes).to_hex().to_string();
    match mode {
        "100644" => Ok(ApplyPathState::File {
            content_hash: hash,
            mode: expected_file_mode(0o644),
        }),
        "100755" => Ok(ApplyPathState::File {
            content_hash: hash,
            mode: expected_file_mode(0o755),
        }),
        "120000" => Ok(ApplyPathState::Symlink { target_hash: hash }),
        _ => Err(WorkspaceError::Tampered {
            path: repository.join(relative),
            detail: format!("unsupported Git tree mode {mode}"),
        }),
    }
}

fn visible_path_state(path: &Path) -> Result<ApplyPathState, WorkspaceError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(ApplyPathState::Missing);
        }
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() {
        let target = fs::read_link(path)?;
        let hash = hash_symlink_target(&target);
        return Ok(ApplyPathState::Symlink { target_hash: hash });
    }
    if metadata.is_dir() {
        return Ok(ApplyPathState::Directory);
    }
    if metadata.is_file() {
        return Ok(ApplyPathState::File {
            content_hash: blake3::hash(&fs::read(path)?).to_hex().to_string(),
            mode: visible_file_mode(&metadata),
        });
    }
    Err(WorkspaceError::Tampered {
        path: path.to_path_buf(),
        detail: "apply path is an unsupported filesystem object".into(),
    })
}

#[cfg(unix)]
fn hash_symlink_target(target: &Path) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    blake3::hash(target.as_os_str().as_bytes())
        .to_hex()
        .to_string()
}

#[cfg(windows)]
fn hash_symlink_target(target: &Path) -> String {
    blake3::hash(target.as_os_str().to_string_lossy().as_bytes())
        .to_hex()
        .to_string()
}

#[cfg(unix)]
fn visible_file_mode(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    if metadata.permissions().mode() & 0o111 != 0 {
        0o755
    } else {
        0o644
    }
}

#[cfg(windows)]
fn visible_file_mode(_metadata: &fs::Metadata) -> u32 {
    0o644
}

#[cfg(unix)]
fn expected_file_mode(mode: u32) -> u32 {
    mode & 0o777
}

#[cfg(windows)]
fn expected_file_mode(_mode: u32) -> u32 {
    0o644
}

fn ensure_paths_match_baseline(
    repository: &Path,
    ref_name: &str,
    expectations: &[ApplyPathExpectation],
) -> Result<(), WorkspaceError> {
    let mut conflicts = Vec::new();
    for expected in expectations {
        ensure_safe_path_ancestors(repository, &expected.path, ref_name)?;
        if visible_path_state(&repository.join(&expected.path))? != expected.baseline {
            conflicts.push(expected.path.clone());
        }
    }
    if conflicts.is_empty() {
        Ok(())
    } else {
        Err(WorkspaceError::Conflict {
            ref_name: ref_name.into(),
            detail: format!(
                "working-tree paths changed after baseline validation: {}",
                conflicts.join(", ")
            ),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecoveryPathClass {
    Baseline,
    Final,
}

fn classify_recovery_paths(
    repository: &Path,
    ref_name: &str,
    expectations: &[ApplyPathExpectation],
) -> Result<Vec<(String, RecoveryPathClass)>, WorkspaceError> {
    let mut classified = Vec::with_capacity(expectations.len());
    let mut conflicts = Vec::new();
    for expected in expectations {
        ensure_safe_path_ancestors(repository, &expected.path, ref_name)?;
        let observed = visible_path_state(&repository.join(&expected.path))?;
        if observed == expected.baseline {
            classified.push((expected.path.clone(), RecoveryPathClass::Baseline));
        } else if observed == expected.final_state {
            classified.push((expected.path.clone(), RecoveryPathClass::Final));
        } else {
            conflicts.push(expected.path.clone());
        }
    }
    if conflicts.is_empty() {
        Ok(classified)
    } else {
        Err(WorkspaceError::Conflict {
            ref_name: ref_name.into(),
            detail: format!(
                "apply recovery preserved externally changed paths: {}",
                conflicts.join(", ")
            ),
        })
    }
}

fn ensure_baseline_hardlink_integrity(
    repository: &Path,
    groups: &[Vec<String>],
    classified: &[(String, RecoveryPathClass)],
    ref_name: &str,
) -> Result<(), WorkspaceError> {
    for group in groups {
        let all_baseline = group.iter().all(|path| {
            classified.iter().any(|(candidate, class)| {
                candidate == path && *class == RecoveryPathClass::Baseline
            })
        });
        if all_baseline && !hardlink_group_matches(repository, group)? {
            return Err(WorkspaceError::Conflict {
                ref_name: ref_name.into(),
                detail: format!(
                    "apply recovery preserved an externally changed hardlink group whose members no longer share one filesystem identity: {}",
                    group.join(", ")
                ),
            });
        }
    }
    Ok(())
}

#[cfg(unix)]
fn hardlink_group_matches(repository: &Path, group: &[String]) -> Result<bool, WorkspaceError> {
    use std::os::unix::fs::MetadataExt as _;
    let Some(first) = group.first() else {
        return Ok(false);
    };
    let metadata = fs::metadata(repository.join(first))?;
    let identity = (metadata.dev(), metadata.ino());
    for path in &group[1..] {
        let metadata = fs::metadata(repository.join(path))?;
        if (metadata.dev(), metadata.ino()) != identity {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(windows)]
fn hardlink_group_matches(repository: &Path, group: &[String]) -> Result<bool, WorkspaceError> {
    use std::mem::MaybeUninit;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    fn identity(path: &Path) -> Result<(u32, u64), WorkspaceError> {
        let file = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(path)?;
        let mut information = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::zeroed();
        let success = unsafe {
            GetFileInformationByHandle(file.as_raw_handle() as _, information.as_mut_ptr())
        };
        if success == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let information = unsafe { information.assume_init() };
        Ok((
            information.dwVolumeSerialNumber,
            ((information.nFileIndexHigh as u64) << 32) | information.nFileIndexLow as u64,
        ))
    }

    let Some(first) = group.first() else {
        return Ok(false);
    };
    let expected = identity(&repository.join(first))?;
    for path in &group[1..] {
        if identity(&repository.join(path))? != expected {
            return Ok(false);
        }
    }
    Ok(true)
}

fn validate_apply_path(path: &str) -> Result<(), WorkspaceError> {
    let value = Path::new(path);
    if path.is_empty()
        || value.is_absolute()
        || value.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir | std::path::Component::RootDir
            )
        })
    {
        return Err(WorkspaceError::Tampered {
            path: value.into(),
            detail: "proposal contains an unsafe apply path".into(),
        });
    }
    Ok(())
}

fn ensure_safe_path_ancestors(
    repository: &Path,
    relative: &str,
    ref_name: &str,
) -> Result<(), WorkspaceError> {
    validate_apply_path(relative)?;
    let mut ancestor = repository.to_path_buf();
    let Some(parent) = Path::new(relative).parent() else {
        return Ok(());
    };
    for component in parent.components() {
        let std::path::Component::Normal(component) = component else {
            continue;
        };
        ancestor.push(component);
        match fs::symlink_metadata(&ancestor) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(_) => {
                return Err(WorkspaceError::Conflict {
                    ref_name: ref_name.into(),
                    detail: format!(
                        "apply preserved a substituted non-directory ancestor of {relative}"
                    ),
                });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn apply_journal_root(core: &WorkspaceCore) -> PathBuf {
    core.root().join("apply-journals")
}

fn publish_apply_journal(
    core: &WorkspaceCore,
    journal: &ApplyJournal,
) -> Result<PathBuf, WorkspaceError> {
    let root = apply_journal_root(core);
    fs::create_dir_all(&root)?;
    let mut hasher = Sha256::new();
    hasher.update(journal.repository.as_os_str().to_string_lossy().as_bytes());
    hasher.update([0]);
    hasher.update(journal.ref_name.as_bytes());
    let id = format!("{:x}", hasher.finalize());
    let path = root.join(format!("{id}.json"));
    let temporary = root.join(format!(".{id}.{}.tmp", std::process::id()));
    let bytes = serde_json::to_vec(journal)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temporary)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, &path)?;
    sync_directory(&root)?;
    Ok(path)
}

fn recover_apply_journals(core: &WorkspaceCore) -> Result<(), WorkspaceError> {
    let root = apply_journal_root(core);
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut paths = entries
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
        .collect::<Vec<_>>();
    paths.sort();
    for path in paths {
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            return Err(WorkspaceError::Tampered {
                path,
                detail: "apply recovery journal is not a regular file".into(),
            });
        }
        let bytes = fs::read(&path)?;
        let journal: ApplyJournal =
            serde_json::from_slice(&bytes).map_err(|error| WorkspaceError::Tampered {
                path: path.clone(),
                detail: format!("apply recovery journal is invalid: {error}"),
            })?;
        let _operation_lease =
            acquire_repository_operation_lease(core, &journal.repository, &journal.ref_name)?;
        if !matches!(journal.schema, 1 | 2) {
            return Err(WorkspaceError::Tampered {
                path,
                detail: format!("unsupported apply recovery schema {}", journal.schema),
            });
        }
        restore_apply_journal(core, &path, &journal)?;
    }
    Ok(())
}

fn restore_apply_journal(
    core: &WorkspaceCore,
    journal_path: &Path,
    journal: &ApplyJournal,
) -> Result<(), WorkspaceError> {
    let repository = journal.repository.canonicalize()?;
    let proposal = core.proposal(&journal.ref_name)?;
    if proposal.repository != repository
        || proposal.baseline_hash != journal.baseline_hash
        || proposal.baseline_tree != journal.baseline_tree
    {
        return Err(WorkspaceError::Tampered {
            path: journal_path.to_path_buf(),
            detail: "apply recovery journal does not match its pinned proposal metadata".into(),
        });
    }
    for path in &journal.affected_paths {
        validate_apply_path(path)?;
    }
    let expectations = journal_path_expectations(&repository, &proposal, journal, journal_path)?;
    let classified = classify_recovery_paths(&repository, &journal.ref_name, &expectations)?;
    let mut restore_paths = classified
        .iter()
        .filter(|(_, class)| *class == RecoveryPathClass::Final)
        .map(|(path, _)| path.clone())
        .collect::<BTreeSet<_>>();
    ensure_baseline_hardlink_integrity(
        &repository,
        &proposal.baseline.hardlink_groups,
        &classified,
        &journal.ref_name,
    )?;
    for group in &proposal.baseline.hardlink_groups {
        if group.iter().any(|path| restore_paths.contains(path)) {
            restore_paths.extend(group.iter().cloned());
        }
    }
    for path in &restore_paths {
        let expectation = expectations
            .iter()
            .find(|expected| expected.path == *path)
            .ok_or_else(|| WorkspaceError::Tampered {
                path: journal_path.to_path_buf(),
                detail: format!("apply journal has no state for {path}"),
            })?;
        ensure_safe_path_ancestors(&repository, path, &journal.ref_name)?;
        let observed = visible_path_state(&repository.join(path))?;
        if observed != expectation.baseline && observed != expectation.final_state {
            return Err(WorkspaceError::Conflict {
                ref_name: journal.ref_name.clone(),
                detail: format!("apply recovery preserved a late external change to {path}"),
            });
        }
    }
    for path in &restore_paths {
        let expectation = expectations
            .iter()
            .find(|expected| expected.path == *path)
            .expect("restore paths were derived from expectations");
        ensure_safe_path_ancestors(&repository, path, &journal.ref_name)?;
        let observed = visible_path_state(&repository.join(path))?;
        if observed != expectation.baseline && observed != expectation.final_state {
            return Err(WorkspaceError::Conflict {
                ref_name: journal.ref_name.clone(),
                detail: format!("apply recovery preserved a late external change to {path}"),
            });
        }
        // Dirty, untracked, and deleted paths have an exact raw baseline in
        // the proposal CAS. Restore those directly below, once, instead of
        // first writing a Git-normalized approximation with checkout-index.
        if proposal
            .baseline
            .entries
            .iter()
            .any(|entry| entry.path == *path)
        {
            continue;
        }
        // Preflight classified clean tracked paths against the raw pinned
        // baseline-tree bytes. Restore that same representation atomically;
        // checkout-index may apply filters or line-ending conversion and no
        // longer match the baseline that apply actually accepted.
        materialize_git_tree_entry(&repository, &journal.baseline_tree, path)?;
    }
    // Dirty, untracked, and deleted paths use their exact pinned CAS bytes.
    for entry in &proposal.baseline.entries {
        if restore_paths.contains(&entry.path) {
            test_apply_hook("recovery-before-pinned-entry", Some(&entry.path));
            let expectation = expectations
                .iter()
                .find(|expected| expected.path == entry.path)
                .expect("restore paths were derived from expectations");
            ensure_safe_path_ancestors(&repository, &entry.path, &journal.ref_name)?;
            let observed = visible_path_state(&repository.join(&entry.path))?;
            if observed != expectation.baseline && observed != expectation.final_state {
                return Err(WorkspaceError::Conflict {
                    ref_name: journal.ref_name.clone(),
                    detail: format!(
                        "apply recovery preserved a late external change to {}",
                        entry.path
                    ),
                });
            }
            restore_pinned_baseline_entry(core, &repository, entry)?;
        }
    }
    let baseline_hardlinks = proposal
        .baseline
        .hardlink_groups
        .iter()
        .filter(|group| group.iter().any(|path| restore_paths.contains(path)))
        .cloned()
        .collect::<Vec<_>>();
    for group in &baseline_hardlinks {
        if !group
            .iter()
            .all(|path| journal.affected_paths.contains(path))
        {
            return Err(WorkspaceError::Tampered {
                path: journal_path.to_path_buf(),
                detail: "apply journal contains only part of a baseline hardlink group".into(),
            });
        }
    }
    test_apply_hook("recovery-before-hardlinks", None);
    materialize_hardlink_groups_checked(
        &repository,
        &baseline_hardlinks,
        &expectations,
        &journal.ref_name,
        |expected| &expected.baseline,
    )?;
    for (path, modified_unix_ns) in &journal.modified_times {
        validate_apply_path(path)?;
        let Some(expectation) = expectations.iter().find(|expected| expected.path == *path) else {
            continue;
        };
        test_apply_hook("recovery-before-mtime", Some(path));
        ensure_safe_path_ancestors(&repository, path, &journal.ref_name)?;
        let target = repository.join(path);
        if visible_path_state(&target)? != expectation.baseline {
            return Err(WorkspaceError::Conflict {
                ref_name: journal.ref_name.clone(),
                detail: format!(
                    "apply recovery preserved a late external metadata change to {path}"
                ),
            });
        }
        if fs::symlink_metadata(&target).is_err() {
            continue;
        }
        let seconds = modified_unix_ns.div_euclid(1_000_000_000);
        let nanos = modified_unix_ns.rem_euclid(1_000_000_000) as u32;
        let time = filetime::FileTime::from_unix_time(seconds, nanos);
        if fs::symlink_metadata(&target)?.file_type().is_symlink() {
            filetime::set_symlink_file_times(&target, time, time)?;
        } else {
            filetime::set_file_times(&target, time, time)?;
        }
    }
    let observed = capture_repository(&repository, core.chunks())?;
    let observed_hash = observed.baseline_hash.clone();
    if observed_hash != journal.baseline_hash {
        let mismatch_detail = baseline_mismatch_detail(&proposal.baseline, &observed);
        release_snapshot(core.chunks(), observed);
        return Err(WorkspaceError::Tampered {
            path: repository,
            detail: format!(
                "apply rollback could not restore baseline {}; observed {observed_hash}; {mismatch_detail}",
                journal.baseline_hash,
            ),
        });
    }
    release_snapshot(core.chunks(), observed);
    remove_apply_journal(journal_path)
}

fn baseline_mismatch_detail(expected: &BaselineSnapshot, observed: &BaselineSnapshot) -> String {
    if expected.base_commit != observed.base_commit {
        return format!(
            "base commit differs: expected {}, observed {}",
            expected.base_commit, observed.base_commit
        );
    }
    if expected.index_hash != observed.index_hash {
        return format!(
            "index hash differs: expected {}, observed {}",
            expected.index_hash, observed.index_hash
        );
    }
    if expected.hardlink_groups != observed.hardlink_groups {
        let first_difference = (0..expected
            .hardlink_groups
            .len()
            .max(observed.hardlink_groups.len()))
            .find(|index| {
                expected.hardlink_groups.get(*index) != observed.hardlink_groups.get(*index)
            })
            .unwrap_or(0);
        let summarize = |group: Option<&Vec<String>>| match group {
            Some(group) => {
                let paths = group.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
                if group.len() > 4 {
                    format!("[{paths}, …] ({} paths)", group.len())
                } else {
                    format!("[{paths}]")
                }
            }
            None => "<missing>".into(),
        };
        return format!(
            "hardlink groups differ: expected {} groups, observed {} groups; first difference at {first_difference}: expected {}, observed {}",
            expected.hardlink_groups.len(),
            observed.hardlink_groups.len(),
            summarize(expected.hardlink_groups.get(first_difference)),
            summarize(observed.hardlink_groups.get(first_difference)),
        );
    }
    let expected_entries = expected
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect::<BTreeMap<_, _>>();
    let observed_entries = observed
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect::<BTreeMap<_, _>>();
    for expected_entry in &expected.entries {
        let Some(observed_entry) = observed_entries.get(expected_entry.path.as_str()) else {
            return format!(
                "baseline path is missing from observation: {}",
                expected_entry.path
            );
        };
        let observed_entry = *observed_entry;
        if expected_entry != observed_entry {
            return format!(
                "baseline path differs: {}; expected kind={:?} mode={:o} size={} mtime={} hash={}; observed kind={:?} mode={:o} size={} mtime={} hash={}",
                expected_entry.path,
                expected_entry.kind,
                expected_entry.mode,
                expected_entry.size,
                expected_entry.modified_unix_ns,
                expected_entry.content_hash,
                observed_entry.kind,
                observed_entry.mode,
                observed_entry.size,
                observed_entry.modified_unix_ns,
                observed_entry.content_hash,
            );
        }
    }
    if let Some(extra) = observed
        .entries
        .iter()
        .find(|entry| !expected_entries.contains_key(entry.path.as_str()))
    {
        return format!(
            "unexpected observed baseline path: {}; kind={:?} mode={:o} size={} mtime={} hash={}",
            extra.path,
            extra.kind,
            extra.mode,
            extra.size,
            extra.modified_unix_ns,
            extra.content_hash,
        );
    }
    "baseline serialization differs despite matching visible fields".into()
}

fn restore_pinned_baseline_entry(
    core: &WorkspaceCore,
    repository: &Path,
    entry: &BaselineEntry,
) -> Result<(), WorkspaceError> {
    validate_apply_path(&entry.path)?;
    let target = repository.join(&entry.path);
    if entry.kind == EntryKind::Tombstone {
        remove_visible_path(&target)?;
        return Ok(());
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut bytes = Vec::with_capacity(entry.size.try_into().unwrap_or(0));
    for id in &entry.chunks {
        bytes.extend_from_slice(&core.chunks().read(*id)?);
    }
    bytes.truncate(
        entry
            .size
            .try_into()
            .map_err(|_| WorkspaceError::Tampered {
                path: target.clone(),
                detail: "captured baseline entry is too large for this platform".into(),
            })?,
    );
    if blake3::hash(&bytes).to_hex().as_str() != entry.content_hash {
        return Err(WorkspaceError::Tampered {
            path: target,
            detail: "captured baseline chunks do not match their content hash".into(),
        });
    }
    let temporary = temporary_apply_path(&target);
    match entry.kind {
        EntryKind::File => {
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            set_restored_mode(&temporary, entry.mode)?;
        }
        EntryKind::Symlink => create_restored_symlink(&bytes, &temporary)?,
        EntryKind::Tombstone => unreachable!(),
    }
    if let Err(error) = replace_visible_path(&temporary, &target) {
        let _ = remove_visible_path(&temporary);
        return Err(error.into());
    }
    if let Some(parent) = target.parent() {
        sync_directory(parent)?;
    }
    Ok(())
}

fn materialize_git_tree_entry(
    repository: &Path,
    tree: &str,
    relative: &str,
) -> Result<(), WorkspaceError> {
    validate_apply_path(relative)?;
    let target = repository.join(relative);
    let listing = git_bytes(repository, &["ls-tree", "-z", tree, "--", relative])?;
    if listing.is_empty() {
        remove_visible_path(&target)?;
        return Ok(());
    }
    let record = listing
        .strip_suffix(&[0])
        .ok_or_else(|| WorkspaceError::Tampered {
            path: target.clone(),
            detail: "Git tree entry is not NUL terminated".into(),
        })?;
    let tab = record
        .iter()
        .position(|byte| *byte == b'\t')
        .ok_or_else(|| WorkspaceError::Tampered {
            path: target.clone(),
            detail: "Git tree entry has no path separator".into(),
        })?;
    let header = std::str::from_utf8(&record[..tab]).map_err(|_| WorkspaceError::Tampered {
        path: target.clone(),
        detail: "Git tree entry header is not UTF-8".into(),
    })?;
    let listed_path =
        std::str::from_utf8(&record[tab + 1..]).map_err(|_| WorkspaceError::Tampered {
            path: target.clone(),
            detail: "Git tree entry path is not UTF-8".into(),
        })?;
    if listed_path != relative {
        return Err(WorkspaceError::Tampered {
            path: target,
            detail: "Git tree returned a different path than requested".into(),
        });
    }
    let mut fields = header.split_ascii_whitespace();
    let mode = fields.next().unwrap_or_default();
    let kind = fields.next().unwrap_or_default();
    let oid = fields.next().unwrap_or_default();
    if fields.next().is_some() || kind != "blob" || oid.len() != 40 && oid.len() != 64 {
        return Err(WorkspaceError::Tampered {
            path: target,
            detail: format!("unsupported Git tree entry {header:?}"),
        });
    }
    let bytes = git_bytes(repository, &["cat-file", "blob", oid])?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = temporary_apply_path(&target);
    match mode {
        "100644" | "100755" => {
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            let restored_mode = if mode == "100755" { 0o755 } else { 0o644 };
            set_restored_mode(&temporary, restored_mode)?;
        }
        "120000" => create_restored_symlink(&bytes, &temporary)?,
        _ => {
            return Err(WorkspaceError::Tampered {
                path: target,
                detail: format!("unsupported Git tree mode {mode}"),
            });
        }
    }
    if let Err(error) = replace_visible_path(&temporary, &target) {
        let _ = remove_visible_path(&temporary);
        return Err(error.into());
    }
    if let Some(parent) = target.parent() {
        sync_directory(parent)?;
    }
    Ok(())
}

fn temporary_apply_path(target: &Path) -> PathBuf {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("path");
    target.with_file_name(format!(".{name}.greppy-apply-{}-{id}", std::process::id()))
}

#[cfg(unix)]
fn replace_visible_path(temporary: &Path, target: &Path) -> io::Result<()> {
    fs::rename(temporary, target)
}

#[cfg(windows)]
fn replace_visible_path(temporary: &Path, target: &Path) -> io::Result<()> {
    // std has no replace-existing primitive on Windows. The surrounding state
    // checks and conservative recovery protect observable conflicts, while
    // this remove/rename pair retains the pre-existing platform behavior.
    remove_visible_path(target).map_err(|error| match error {
        WorkspaceError::Io(error) => error,
        other => io::Error::other(other.to_string()),
    })?;
    fs::rename(temporary, target)
}

fn materialize_hardlink_groups_checked<'a>(
    repository: &Path,
    groups: &[Vec<String>],
    expectations: &'a [ApplyPathExpectation],
    ref_name: &str,
    expected_state: impl Fn(&'a ApplyPathExpectation) -> &'a ApplyPathState,
) -> Result<(), WorkspaceError> {
    let mut seen = BTreeSet::new();
    for group in groups {
        if group.len() < 2 {
            return Err(WorkspaceError::Tampered {
                path: repository.to_path_buf(),
                detail: "proposal hardlink group contains fewer than two paths".into(),
            });
        }
        for relative in group {
            ensure_safe_path_ancestors(repository, relative, ref_name)?;
            if !seen.insert(relative) {
                return Err(WorkspaceError::Tampered {
                    path: repository.join(relative),
                    detail: "proposal path belongs to more than one hardlink group".into(),
                });
            }
            let expected = expectations
                .iter()
                .find(|expected| expected.path == *relative)
                .ok_or_else(|| WorkspaceError::Tampered {
                    path: repository.join(relative),
                    detail: "proposal hardlink path has no apply expectation".into(),
                })?;
            if !matches!(expected_state(expected), ApplyPathState::File { .. }) {
                return Err(WorkspaceError::Tampered {
                    path: repository.join(relative),
                    detail: "proposal hardlink member is not expected to be a regular file".into(),
                });
            }
            if visible_path_state(&repository.join(relative))? != *expected_state(expected) {
                return Err(WorkspaceError::Conflict {
                    ref_name: ref_name.into(),
                    detail: format!("proposal hardlink path changed before relinking: {relative}"),
                });
            }
        }
        let source_relative = group.first().ok_or_else(|| WorkspaceError::Tampered {
            path: repository.to_path_buf(),
            detail: "proposal hardlink group is empty".into(),
        })?;
        let source = repository.join(source_relative);
        if !fs::symlink_metadata(&source)?.file_type().is_file() {
            return Err(WorkspaceError::Tampered {
                path: source,
                detail: "proposal hardlink source is not a regular file".into(),
            });
        }
        for relative in &group[1..] {
            ensure_safe_path_ancestors(repository, source_relative, ref_name)?;
            ensure_safe_path_ancestors(repository, relative, ref_name)?;
            let target = repository.join(relative);
            if !fs::symlink_metadata(&target)?.file_type().is_file() {
                return Err(WorkspaceError::Tampered {
                    path: target,
                    detail: "proposal hardlink target is not a regular file".into(),
                });
            }
            let source_expected = expectations
                .iter()
                .find(|expected| expected.path == *source_relative)
                .expect("group expectations were validated above");
            let target_expected = expectations
                .iter()
                .find(|expected| expected.path == **relative)
                .expect("group expectations were validated above");
            if visible_path_state(&source)? != *expected_state(source_expected)
                || visible_path_state(&target)? != *expected_state(target_expected)
            {
                return Err(WorkspaceError::Conflict {
                    ref_name: ref_name.into(),
                    detail: format!("proposal hardlink group changed before relinking {relative}"),
                });
            }
            let temporary = temporary_apply_path(&target);
            fs::hard_link(&source, &temporary)?;
            if let Err(error) = ensure_safe_path_ancestors(repository, source_relative, ref_name)
                .and_then(|_| ensure_safe_path_ancestors(repository, relative, ref_name))
            {
                let _ = fs::remove_file(&temporary);
                return Err(error);
            }
            let still_regular = (|| -> Result<bool, WorkspaceError> {
                Ok(fs::symlink_metadata(&source)?.file_type().is_file()
                    && fs::symlink_metadata(&target)?.file_type().is_file())
            })();
            let still_regular = match still_regular {
                Ok(still_regular) => still_regular,
                Err(error) => {
                    let _ = fs::remove_file(&temporary);
                    return Err(error);
                }
            };
            if !still_regular {
                let _ = fs::remove_file(&temporary);
                return Err(WorkspaceError::Conflict {
                    ref_name: ref_name.into(),
                    detail: format!(
                        "proposal hardlink group changed object type while relinking {relative}"
                    ),
                });
            }
            if visible_path_state(&source)? != *expected_state(source_expected)
                || visible_path_state(&target)? != *expected_state(target_expected)
            {
                let _ = fs::remove_file(&temporary);
                return Err(WorkspaceError::Conflict {
                    ref_name: ref_name.into(),
                    detail: format!("proposal hardlink group changed while relinking {relative}"),
                });
            }
            if let Err(error) = replace_visible_path(&temporary, &target) {
                let _ = fs::remove_file(&temporary);
                return Err(error.into());
            }
            if let Some(parent) = target.parent() {
                sync_directory(parent)?;
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn set_restored_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777))
}

#[cfg(windows)]
fn set_restored_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn create_restored_symlink(target: &[u8], path: &Path) -> io::Result<()> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    std::os::unix::fs::symlink(OsStr::from_bytes(target), path)
}

#[cfg(windows)]
fn create_restored_symlink(target: &[u8], path: &Path) -> io::Result<()> {
    let target = String::from_utf8(target.to_vec())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 symlink target"))?;
    std::os::windows::fs::symlink_file(target, path)
}

fn remove_visible_path(path: &Path) -> Result<(), WorkspaceError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            fs::remove_dir_all(path)?
        }
        Ok(_) => fs::remove_file(path)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn remove_apply_journal(path: &Path) -> Result<(), WorkspaceError> {
    fs::remove_file(path)?;
    if let Some(parent) = path.parent() {
        sync_directory(parent)?;
    }
    Ok(())
}

fn sync_directory(path: &Path) -> Result<(), WorkspaceError> {
    #[cfg(unix)]
    fs::File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Where the FSKit extension mounts agent workspaces, below the home directory.
#[cfg(target_os = "macos")]
pub const MACOS_WORKSPACE_MOUNT: &str = "Library/Application Support/greppy/workspace-mount";

/// Data root shared with the sandboxed FSKit extension.
#[cfg(target_os = "macos")]
pub fn macos_provider_data_root(home: &Path) -> PathBuf {
    home.join("Library/Group Containers/group.ai.metricspace.greppy/workspace")
}

#[cfg(target_os = "macos")]
fn is_mount_point(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let device = |path: &Path| fs::metadata(path).ok().map(|metadata| metadata.dev());
    let own = device(path);
    own.is_some() && own != path.parent().and_then(device)
}

/// Directory used when `greppy -p` is started outside a Git repository.
///
/// A real repository is returned unchanged. Otherwise a scratch repository is
/// created once under the workspace store (`scratch-repo`) and reused.
pub fn ensure_agent_repository(cwd: &Path) -> Result<(PathBuf, bool), WorkspaceError> {
    if git_is_work_tree(cwd) {
        return Ok((
            fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf()),
            false,
        ));
    }
    let root = workspace_data_root()?;
    fs::create_dir_all(&root)?;
    let scratch = root.join("scratch-repo");
    if !is_scratch_repository(&scratch) {
        // Several runs may start at once on a new machine: each builds its own
        // copy, the first rename wins, and nobody sees a half-made repository.
        let staging = tempfile::Builder::new()
            .prefix("scratch-repo.")
            .tempdir_in(&root)?;
        let ready = staging.path().join("repo");
        fs::create_dir(&ready)?;
        make_scratch_repository(&ready)?;
        if fs::rename(&ready, &scratch).is_err() && !is_scratch_repository(&scratch) {
            // Left unfinished by an interrupted run.
            make_scratch_repository(&scratch)?;
        }
    }
    Ok((fs::canonicalize(&scratch)?, true))
}

fn is_scratch_repository(path: &Path) -> bool {
    path.join(".git").exists() && git_succeeds(path, &["rev-parse", "--verify", "HEAD"])
}

fn make_scratch_repository(path: &Path) -> Result<(), WorkspaceError> {
    if !git_is_work_tree(path) {
        git_run(path, &["init"])?;
    }
    ensure_scratch_commit(path)
}

fn git_is_work_tree(path: &Path) -> bool {
    greppy_git::command()
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(path)
        .output()
        .map(|output| output.status.success() && output.stdout.starts_with(b"true"))
        .unwrap_or(false)
}

fn git_run(path: &Path, args: &[&str]) -> Result<(), WorkspaceError> {
    let output = greppy_git::command()
        .args(args)
        .current_dir(path)
        .output()
        .map_err(WorkspaceError::from)?;
    if output.status.success() {
        return Ok(());
    }
    Err(WorkspaceError::GitFailed {
        command: format!("git {}", args.join(" ")),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        status: output.status.code(),
    })
}

fn git_succeeds(path: &Path, args: &[&str]) -> bool {
    greppy_git::command()
        .args(args)
        .current_dir(path)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn ensure_scratch_commit(root: &Path) -> Result<(), WorkspaceError> {
    if git_succeeds(root, &["rev-parse", "--verify", "HEAD"]) {
        return Ok(());
    }
    let marker = root.join(".greppy-scratch");
    if !marker.exists() {
        fs::write(
            &marker,
            "scratch workspace for greppy -p outside a Git repository\n",
        )?;
    }
    git_run(root, &["add", "--", ".greppy-scratch"])?;
    if git_succeeds(root, &["rev-parse", "--verify", "HEAD"]) {
        return Ok(());
    }
    let output = greppy_git::command()
        .args([
            "-c",
            "user.email=greppy@localhost",
            "-c",
            "user.name=greppy",
            "commit",
            "-m",
            "scratch workspace",
        ])
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "greppy")
        .env("GIT_AUTHOR_EMAIL", "greppy@localhost")
        .env("GIT_COMMITTER_NAME", "greppy")
        .env("GIT_COMMITTER_EMAIL", "greppy@localhost")
        .output()
        .map_err(WorkspaceError::from)?;
    if output.status.success() || git_succeeds(root, &["rev-parse", "--verify", "HEAD"]) {
        return Ok(());
    }
    Err(WorkspaceError::GitFailed {
        command: "git commit".into(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        status: output.status.code(),
    })
}

pub fn workspace_data_root() -> Result<PathBuf, WorkspaceError> {
    if let Some(path) = std::env::var_os("GREPPY_WORKSPACE_DIR") {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err(WorkspaceError::AdapterUnavailable(
                "GREPPY_WORKSPACE_DIR must be absolute".into(),
            ));
        }
        return Ok(path);
    }
    #[cfg(target_os = "macos")]
    {
        let home = home_dir()?;
        // The application-group container belongs to the FSKit extension. macOS
        // asks the user before any other program may read it, and asks again on
        // every start. Enter it only while the extension serves the mount.
        Ok(if is_mount_point(&home.join(MACOS_WORKSPACE_MOUNT)) {
            macos_provider_data_root(&home)
        } else {
            home.join("Library/Application Support/greppy/workspace")
        })
    }
    #[cfg(target_os = "windows")]
    {
        let root = std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| WorkspaceError::AdapterUnavailable("LOCALAPPDATA is not set".into()))?;
        Ok(PathBuf::from(root).join("greppy/workspace"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(root) = std::env::var_os("XDG_DATA_HOME") {
            return Ok(PathBuf::from(root).join("greppy/workspace"));
        }
        Ok(home_dir()?.join(".local/share/greppy/workspace"))
    }
}

/// Resolve a path owned and authenticated by the workspace provider before it
/// becomes a writable sandbox root.
///
/// This is deliberately separate from sandbox root preparation: callers must
/// first verify the provider manifest, mounted identity, and live I/O. The
/// sandbox can therefore retain its stronger rule that every root it receives
/// is already free of symlink components.
fn canonicalize_trusted_provider_path(kind: &str, path: &Path) -> Result<PathBuf, WorkspaceError> {
    fs::canonicalize(path).map_err(|error| {
        WorkspaceError::AdapterUnavailable(format!(
            "cannot resolve provider {kind} {}: {error}",
            path.display()
        ))
    })
}

fn prepare_ordinary_data_root(configured: &Path) -> Result<PathBuf, WorkspaceError> {
    fs::create_dir_all(configured)?;
    let root = fs::canonicalize(configured)?;
    let workspaces = ordinary_workspace_root(&root);
    ensure_owned_ordinary_root(&root, &workspaces)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&workspaces, fs::Permissions::from_mode(0o700))?;
    }
    Ok(root)
}

/// Prove that the ordinary agent-workspace backend can create and authenticate
/// its private root without requiring a mounted provider.
pub fn ensure_ordinary_workspace_available(configured: &Path) -> Result<(), WorkspaceError> {
    prepare_ordinary_data_root(configured).map(|_| ())
}

fn ordinary_workspace_root(data_root: &Path) -> PathBuf {
    data_root.join("ordinary-workspaces-v1")
}

fn ensure_owned_ordinary_root(data_root: &Path, root: &Path) -> Result<(), WorkspaceError> {
    match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => {
            return Err(WorkspaceError::Tampered {
                path: root.into(),
                detail: "ordinary workspace root is not an owned physical directory".into(),
            });
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Two tasks can create the shared store root together. The loser
            // sees the directory the winner just created.
            match fs::create_dir(root) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let metadata = fs::symlink_metadata(root)?;
                    if !metadata.is_dir() || metadata.file_type().is_symlink() {
                        return Err(WorkspaceError::Tampered {
                            path: root.into(),
                            detail: "ordinary workspace root is not an owned physical directory"
                                .into(),
                        });
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(error) => return Err(error.into()),
    }
    let canonical_data = fs::canonicalize(data_root)?;
    let canonical_root = fs::canonicalize(root)?;
    if canonical_root.parent() != Some(canonical_data.as_path()) {
        return Err(WorkspaceError::Tampered {
            path: root.into(),
            detail: "ordinary workspace root escaped the Greppy data root".into(),
        });
    }
    Ok(())
}

fn materialize_content_workspace(
    provider: Option<&ProviderInstallation>,
    data_root: &Path,
    id: &str,
    repository: &Path,
    baseline: &BaselineSnapshot,
    chunks: &ChunkStore,
) -> Result<PathBuf, WorkspaceError> {
    if let Some(provider) = provider {
        let path = provider.workspace_path(id)?;
        wait_for_workspace_snapshot(&path, &baseline.entries)?;
        return canonicalize_trusted_provider_path("workspace", &path);
    }
    let root = ordinary_workspace_root(data_root);
    publish_ordinary_directory(&root, id, |staging| {
        materialize_repository_baseline(repository, staging, baseline, chunks)
    })
}

fn materialize_overlay_workspace(
    provider: Option<&ProviderInstallation>,
    data_root: &Path,
    id: &str,
    baseline: &BaselineSnapshot,
    chunks: &ChunkStore,
) -> Result<PathBuf, WorkspaceError> {
    if let Some(provider) = provider {
        let path = provider.workspace_path(id)?;
        wait_for_workspace(&path)?;
        return canonicalize_trusted_provider_path("private Git workspace", &path);
    }
    let root = ordinary_workspace_root(data_root);
    publish_ordinary_directory(&root, id, |staging| {
        materialize_overlay_baseline(staging, baseline, chunks)
    })
}

fn publish_ordinary_directory(
    root: &Path,
    id: &str,
    build: impl FnOnce(&Path) -> Result<(), WorkspaceError>,
) -> Result<PathBuf, WorkspaceError> {
    let data_root = root
        .parent()
        .ok_or_else(|| io::Error::other("ordinary workspace root has no parent"))?;
    ensure_owned_ordinary_root(data_root, root)?;
    let destination = root.join(id);
    if fs::symlink_metadata(&destination).is_ok() {
        return Err(WorkspaceError::Tampered {
            path: destination,
            detail: "ordinary workspace destination already exists".into(),
        });
    }
    let staging = root.join(format!(
        ".{id}.publishing-{:x}-{:x}",
        std::process::id(),
        now_unix_ns()
    ));
    fs::create_dir(&staging)?;
    let result = build(&staging).and_then(|()| {
        fs::rename(&staging, &destination)?;
        fs::canonicalize(&destination).map_err(WorkspaceError::from)
    });
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

fn materialize_repository_baseline(
    repository: &Path,
    destination: &Path,
    baseline: &BaselineSnapshot,
    chunks: &ChunkStore,
) -> Result<(), WorkspaceError> {
    let git_dir = PathBuf::from(git_ok(
        repository,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
    )?);
    let index = destination
        .parent()
        .ok_or_else(|| io::Error::other("ordinary workspace has no parent"))?
        .join(format!(".{}.index", now_unix_ns()));
    let checkout = (|| -> Result<(), WorkspaceError> {
        git_private(
            &git_dir,
            destination,
            Some(&index),
            &["read-tree", &baseline.base_commit],
        )?;
        git_private(
            &git_dir,
            destination,
            Some(&index),
            &["checkout-index", "--all", "--force"],
        )?;
        materialize_snapshot_entries(destination, baseline, chunks)
    })();
    let _ = fs::remove_file(index);
    checkout
}

fn materialize_overlay_baseline(
    destination: &Path,
    baseline: &BaselineSnapshot,
    chunks: &ChunkStore,
) -> Result<(), WorkspaceError> {
    for directory in &baseline.directories {
        ensure_materialization_ancestors(destination, &directory.path)?;
        let path = destination.join(&directory.path);
        fs::create_dir_all(&path)?;
        set_restored_mode(&path, directory.mode)?;
    }
    materialize_snapshot_entries(destination, baseline, chunks)
}

fn materialize_snapshot_entries(
    destination: &Path,
    baseline: &BaselineSnapshot,
    chunks: &ChunkStore,
) -> Result<(), WorkspaceError> {
    for entry in &baseline.entries {
        ensure_materialization_ancestors(destination, &entry.path)?;
        let path = destination.join(&entry.path);
        match entry.kind {
            EntryKind::Tombstone => remove_visible_path(&path)?,
            EntryKind::File => {
                remove_visible_path(&path)?;
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&path, baseline_bytes(chunks, entry)?)?;
                set_restored_mode(&path, entry.mode)?;
            }
            EntryKind::Symlink => {
                remove_visible_path(&path)?;
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                create_restored_symlink(&baseline_bytes(chunks, entry)?, &path)?;
            }
        }
    }
    for group in &baseline.hardlink_groups {
        let Some(source) = group.first() else {
            continue;
        };
        let source = destination.join(source);
        for relative in group.iter().skip(1) {
            ensure_materialization_ancestors(destination, relative)?;
            let target = destination.join(relative);
            remove_visible_path(&target)?;
            fs::hard_link(&source, &target)?;
        }
    }
    Ok(())
}

fn ensure_materialization_ancestors(root: &Path, relative: &str) -> Result<(), WorkspaceError> {
    validate_apply_path(relative)?;
    let mut ancestor = root.to_path_buf();
    let Some(parent) = Path::new(relative).parent() else {
        return Ok(());
    };
    for component in parent.components() {
        let std::path::Component::Normal(component) = component else {
            continue;
        };
        ancestor.push(component);
        match fs::symlink_metadata(&ancestor) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(_) => {
                return Err(WorkspaceError::Tampered {
                    path: ancestor,
                    detail: format!(
                        "ordinary workspace has a non-directory ancestor for {relative}"
                    ),
                });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn ordinary_workspace_identity(run_id: &str, baseline_hash: &str) -> String {
    let mut digest = blake3::Hasher::new();
    digest.update(b"greppy-ordinary-workspace-v1\0");
    digest.update(run_id.as_bytes());
    digest.update(baseline_hash.as_bytes());
    digest.update(&std::process::id().to_le_bytes());
    digest.update(&now_unix_ns().to_le_bytes());
    digest.finalize().to_hex().to_string()
}

fn ordinary_identity_path(root: &Path, run_id: &str) -> PathBuf {
    root.join(format!(".{run_id}.identity"))
}

fn write_ordinary_identity(
    root: &Path,
    run_id: &str,
    git_id: &str,
    identity: &str,
) -> Result<(), WorkspaceError> {
    let data_root = root
        .parent()
        .ok_or_else(|| io::Error::other("ordinary workspace root has no parent"))?;
    ensure_owned_ordinary_root(data_root, root)?;
    let payload = serde_json::to_vec(&("greppy.ordinary-workspace.v1", run_id, git_id, identity))
        .map_err(|error| io::Error::other(error.to_string()))?;
    let path = ordinary_identity_path(root, run_id);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(&payload)?;
    file.sync_all()?;
    Ok(())
}

fn verify_ordinary_identity(
    root: &Path,
    run_id: &str,
    git_id: &str,
    identity: &str,
) -> Result<(), WorkspaceError> {
    let data_root = root
        .parent()
        .ok_or_else(|| io::Error::other("ordinary workspace root has no parent"))?;
    ensure_owned_ordinary_root(data_root, root)?;
    let path = ordinary_identity_path(root, run_id);
    let expected = serde_json::to_vec(&("greppy.ordinary-workspace.v1", run_id, git_id, identity))
        .map_err(|error| io::Error::other(error.to_string()))?;
    let is_regular = fs::symlink_metadata(&path)
        .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink());
    if !is_regular || fs::read(&path).ok().as_deref() != Some(expected.as_slice()) {
        return Err(WorkspaceError::Tampered {
            path,
            detail: "ordinary workspace identity changed during the agent run".into(),
        });
    }
    Ok(())
}

fn canonicalize_owned_ordinary_workspace(root: &Path, id: &str) -> Result<PathBuf, WorkspaceError> {
    let canonical_root = fs::canonicalize(root)?;
    let path = fs::canonicalize(root.join(id))?;
    if path.parent() != Some(canonical_root.as_path()) || !path.is_dir() {
        return Err(WorkspaceError::Tampered {
            path,
            detail: "ordinary workspace escaped its owned root".into(),
        });
    }
    Ok(path)
}

fn cleanup_failed_ordinary_paths(
    data_root: &Path,
    content_id: &str,
    content_owned: bool,
    git_id: &str,
    git_owned: bool,
) {
    let root = ordinary_workspace_root(data_root);
    for (id, owned) in [(content_id, content_owned), (git_id, git_owned)] {
        if !owned {
            continue;
        }
        let path = root.join(id);
        if fs::symlink_metadata(&path)
            .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
        {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn remove_ordinary_identity(root: &Path, run_id: &str) -> Result<(), WorkspaceError> {
    match fs::remove_file(ordinary_identity_path(root, run_id)) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn remove_ordinary_cleanup_journal(path: &Path) -> Result<(), WorkspaceError> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn ordinary_cleanup_journal_path(root: &Path, run_id: &str) -> PathBuf {
    root.join(format!(".cleanup-{run_id}.json"))
}

fn persist_ordinary_cleanup_journal(
    root: &Path,
    journal: &OrdinaryCleanupJournal,
) -> Result<PathBuf, WorkspaceError> {
    let path = ordinary_cleanup_journal_path(root, &journal.run_id);
    let bytes = serde_json::to_vec(journal).map_err(|error| io::Error::other(error.to_string()))?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(&path) {
        Ok(mut file) => {
            file.write_all(&bytes)?;
            file.sync_all()?;
            sync_directory(root)?;
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let existing: OrdinaryCleanupJournal = serde_json::from_slice(&fs::read(&path)?)
                .map_err(|error| WorkspaceError::Tampered {
                    path: path.clone(),
                    detail: format!("ordinary cleanup journal is invalid: {error}"),
                })?;
            if existing.schema != journal.schema
                || existing.run_id != journal.run_id
                || existing.git_id != journal.git_id
                || existing.identity != journal.identity
            {
                return Err(WorkspaceError::Tampered {
                    path,
                    detail: "ordinary cleanup journal does not match the workspace".into(),
                });
            }
        }
        Err(error) => return Err(error.into()),
    }
    Ok(path)
}

fn replace_ordinary_cleanup_journal(
    path: &Path,
    journal: &OrdinaryCleanupJournal,
) -> Result<(), WorkspaceError> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("cleanup journal has no parent"))?;
    let temporary = parent.join(format!(
        ".cleanup-update-{:x}-{:x}",
        std::process::id(),
        now_unix_ns()
    ));
    let bytes = serde_json::to_vec(journal).map_err(|error| io::Error::other(error.to_string()))?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)?;
    sync_directory(parent)?;
    Ok(())
}

fn remove_ordinary_cleanup_path(kind: &str, path: &Path) -> Result<(), WorkspaceError> {
    cleanup_test_hook(kind, path)?;
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
type CleanupTestHook = Box<dyn FnMut(&str, &Path) -> io::Result<()> + Send>;

#[cfg(test)]
static CLEANUP_TEST_HOOK: std::sync::Mutex<Option<CleanupTestHook>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn cleanup_test_hook(kind: &str, path: &Path) -> io::Result<()> {
    if let Some(hook) = CLEANUP_TEST_HOOK.lock().unwrap().as_mut() {
        hook(kind, path)?;
    }
    Ok(())
}

#[cfg(not(test))]
fn cleanup_test_hook(_kind: &str, _path: &Path) -> io::Result<()> {
    Ok(())
}

fn recover_ordinary_cleanup_journals(
    data_root: &Path,
    core: &WorkspaceCore,
) -> Result<(), WorkspaceError> {
    let root = ordinary_workspace_root(data_root);
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut journals = entries
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".cleanup-") && name.ends_with(".json"))
        })
        .collect::<Vec<_>>();
    journals.sort();
    for path in journals {
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(WorkspaceError::Tampered {
                path,
                detail: "ordinary cleanup journal is not a regular file".into(),
            });
        }
        let mut journal: OrdinaryCleanupJournal = serde_json::from_slice(&fs::read(&path)?)
            .map_err(|error| WorkspaceError::Tampered {
                path: path.clone(),
                detail: format!("ordinary cleanup journal is invalid: {error}"),
            })?;
        validate_run_id(&journal.run_id)?;
        validate_run_id(&journal.git_id)?;
        if journal.schema != 1
            || git_workspace_id(&journal.run_id) != journal.git_id
            || ordinary_cleanup_journal_path(&root, &journal.run_id) != path
        {
            return Err(WorkspaceError::Tampered {
                path,
                detail: "ordinary cleanup journal identity is invalid".into(),
            });
        }
        let Some(_recovery_lease) = core.try_workspace_pair_lease(&journal.run_id)? else {
            continue;
        };
        let paths = [
            (
                "agent-data",
                data_root.join("agent-data").join(&journal.run_id),
            ),
            (
                "agent-scratch",
                data_root.join("agent-scratch").join(&journal.run_id),
            ),
            ("content", root.join(&journal.run_id)),
            ("private-git", root.join(&journal.git_id)),
        ];
        if !journal.core_removed {
            verify_ordinary_identity(&root, &journal.run_id, &journal.git_id, &journal.identity)?;
            let mut first_error = None;
            for (kind, owned_path) in &paths {
                if let Err(error) = remove_ordinary_cleanup_path(kind, owned_path) {
                    first_error.get_or_insert(error);
                }
            }
            if let Some(error) = first_error {
                return Err(error);
            }
            match core.abort_workspace_pair(&journal.run_id, &journal.git_id) {
                Ok(()) | Err(greppy_workspace_core::Error::NotFound(_)) => {}
                Err(error) => return Err(error.into()),
            }
            journal.core_removed = true;
            replace_ordinary_cleanup_journal(&path, &journal)?;
        } else {
            if !core.workspace_pair_records_absent(&journal.run_id, &journal.git_id)? {
                return Err(WorkspaceError::Tampered {
                    path,
                    detail: "terminal ordinary cleanup journal still has core workspace records"
                        .into(),
                });
            }
            for (_, owned_path) in &paths {
                match fs::symlink_metadata(owned_path) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Ok(_) => {
                        return Err(WorkspaceError::Tampered {
                            path,
                            detail: format!(
                                "terminal ordinary cleanup journal still has owned path {}",
                                owned_path.display()
                            ),
                        });
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            match fs::symlink_metadata(ordinary_identity_path(&root, &journal.run_id)) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Ok(_) => verify_ordinary_identity(
                    &root,
                    &journal.run_id,
                    &journal.git_id,
                    &journal.identity,
                )?,
                Err(error) => return Err(error.into()),
            }
        }
        remove_ordinary_identity(&root, &journal.run_id)?;
        sync_directory(&root)?;
        remove_ordinary_cleanup_journal(&path)?;
        sync_directory(&root)?;
    }
    Ok(())
}

#[cfg(unix)]
fn home_dir() -> Result<PathBuf, WorkspaceError> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| WorkspaceError::AdapterUnavailable("home directory is unavailable".into()))
}

fn prepare_git_control_baseline(
    repo_root: &Path,
    worktree: &Path,
    data_root: &Path,
    baseline: &BaselineSnapshot,
    chunks: &ChunkStore,
) -> Result<(BaselineSnapshot, bool, String, String), WorkspaceError> {
    let object_format = git_ok(repo_root, &["rev-parse", "--show-object-format"])?;
    let common = git_ok(
        repo_root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let objects = PathBuf::from(common).join("objects");
    let layer = ensure_shared_git_layer(
        data_root,
        worktree,
        baseline,
        chunks,
        &object_format,
        &objects,
    )?;

    let (control, owns_chunks, baseline_view_commit) = ensure_git_control_template(
        data_root,
        baseline,
        chunks,
        &layer,
        &objects,
        &object_format,
    )?;
    Ok((
        control,
        owns_chunks,
        layer.baseline_tree,
        baseline_view_commit,
    ))
}

fn ensure_git_control_template(
    data_root: &Path,
    repository_baseline: &BaselineSnapshot,
    chunks: &ChunkStore,
    layer: &SharedGitLayer,
    source_objects: &Path,
    object_format: &str,
) -> Result<(BaselineSnapshot, bool, String), WorkspaceError> {
    let templates = data_root.join("g").join("ct3");
    fs::create_dir_all(&templates)?;
    let final_root = templates.join(private_git_storage_key(&repository_baseline.baseline_hash)?);
    if final_root.exists() {
        let (snapshot, identity) = load_git_control_template(
            &final_root,
            repository_baseline,
            &layer.baseline_tree,
            object_format,
        )?;
        return Ok((snapshot, false, identity.baseline_view_commit));
    }

    let temporary = private_git_temporary_path(&templates);
    let payload = temporary.join("payload");
    fs::create_dir(&temporary)?;
    let build = (|| -> Result<(BaselineSnapshot, GitControlTemplateIdentity), WorkspaceError> {
        init_bare(&payload, object_format)?;
        let alternates = payload.join("objects/info/alternates");
        fs::create_dir_all(
            alternates
                .parent()
                .ok_or_else(|| io::Error::other("invalid template alternates path"))?,
        )?;
        write_git_alternates(&alternates, &[&layer.objects, source_objects])?;
        fs::copy(&layer.index, payload.join("index"))?;
        if let Some(shared_index) = &layer.shared_index {
            let shared_name = shared_index
                .file_name()
                .ok_or_else(|| io::Error::other("shared Git index has no file name"))?;
            fs::copy(shared_index, payload.join(shared_name))?;
        }
        configure_git_control_template(&payload)?;
        let baseline_view_commit = commit_tree_in_git_dir(
            &payload,
            &layer.baseline_tree,
            &repository_baseline.base_commit,
            "greppy private baseline view",
        )?;
        fs::create_dir_all(payload.join("refs/heads"))?;
        fs::write(
            payload.join("refs/heads/greppy-baseline"),
            format!("{baseline_view_commit}\n"),
        )?;
        fs::write(payload.join("HEAD"), b"ref: refs/heads/greppy-baseline\n")?;
        let snapshot = capture_overlay_directory(final_root.join("namespace"), &payload, chunks)?;
        Ok((
            snapshot,
            GitControlTemplateIdentity {
                schema: 2,
                baseline_hash: repository_baseline.baseline_hash.clone(),
                base_commit: repository_baseline.base_commit.clone(),
                baseline_tree: layer.baseline_tree.clone(),
                baseline_view_commit,
                object_format: object_format.into(),
            },
        ))
    })();
    let (snapshot, identity) = match build {
        Ok(result) => result,
        Err(error) => {
            let _ = fs::remove_dir_all(&temporary);
            return Err(error);
        }
    };
    fs::write(
        temporary.join("baseline.json"),
        serde_json::to_vec(&snapshot).map_err(|error| io::Error::other(error.to_string()))?,
    )?;
    fs::write(
        temporary.join("identity.json"),
        serde_json::to_vec(&identity).map_err(|error| io::Error::other(error.to_string()))?,
    )?;
    fs::write(
        temporary.join("COMPLETE"),
        b"greppy.git-control-template.v2\n",
    )?;
    match fs::rename(&temporary, &final_root) {
        Ok(()) => Ok((snapshot, true, identity.baseline_view_commit)),
        Err(_error) if final_root.exists() => {
            let _ = fs::remove_dir_all(&temporary);
            release_snapshot(chunks, snapshot);
            let (snapshot, identity) = load_git_control_template(
                &final_root,
                repository_baseline,
                &layer.baseline_tree,
                object_format,
            )?;
            Ok((snapshot, false, identity.baseline_view_commit))
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&temporary);
            release_snapshot(chunks, snapshot);
            Err(error.into())
        }
    }
}

fn load_git_control_template(
    root: &Path,
    repository_baseline: &BaselineSnapshot,
    baseline_tree: &str,
    object_format: &str,
) -> Result<(BaselineSnapshot, GitControlTemplateIdentity), WorkspaceError> {
    if fs::read(root.join("COMPLETE")).ok().as_deref() != Some(b"greppy.git-control-template.v2\n")
        || !root.join("payload").is_dir()
    {
        return Err(WorkspaceError::Tampered {
            path: root.into(),
            detail: "Git control template is incomplete".into(),
        });
    }
    let baseline: BaselineSnapshot = serde_json::from_slice(&fs::read(root.join("baseline.json"))?)
        .map_err(|error| WorkspaceError::Tampered {
            path: root.join("baseline.json"),
            detail: error.to_string(),
        })?;
    let identity: GitControlTemplateIdentity =
        serde_json::from_slice(&fs::read(root.join("identity.json"))?).map_err(|error| {
            WorkspaceError::Tampered {
                path: root.join("identity.json"),
                detail: error.to_string(),
            }
        })?;
    if baseline.repository != root.join("namespace")
        || !baseline.base_commit.starts_with("virtual-empty:")
        || identity.schema != 2
        || identity.baseline_hash != repository_baseline.baseline_hash
        || identity.base_commit != repository_baseline.base_commit
        || identity.baseline_tree != baseline_tree
        || identity.object_format != object_format
        || !valid_object_id(&identity.baseline_view_commit, object_format)
    {
        return Err(WorkspaceError::Tampered {
            path: root.into(),
            detail: "Git control template identity is invalid".into(),
        });
    }
    Ok((baseline, identity))
}

fn git_workspace_id(run_id: &str) -> String {
    let digest = blake3::hash(run_id.as_bytes()).to_hex().to_string();
    format!("git-{}", &digest[..32])
}

fn private_git_storage_key(baseline_hash: &str) -> Result<&str, WorkspaceError> {
    const KEY_HEX_LEN: usize = 32;
    if baseline_hash.len() != 64 || !baseline_hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(WorkspaceError::Unsupported(
            "private Git cache requires a canonical 256-bit hexadecimal baseline hash".into(),
        ));
    }
    Ok(&baseline_hash[..KEY_HEX_LEN])
}

fn private_git_temporary_path(parent: &Path) -> PathBuf {
    parent.join(format!(".t.{:x}.{:x}", std::process::id(), now_unix_ns()))
}

fn prepare_provider_git_link(
    provider: Option<&ProviderInstallation>,
    git_workspace_id: &str,
) -> Result<Option<Vec<u8>>, WorkspaceError> {
    if !cfg!(target_os = "linux") {
        return Ok(None);
    }
    let Some(provider) = provider else {
        return Ok(None);
    };
    let private_path = provider.workspace_path(git_workspace_id)?;
    let parent = private_path
        .parent()
        .ok_or_else(|| io::Error::other("private Git namespace has no parent"))?;
    let parent = canonicalize_trusted_provider_path("workspace container", parent)?;
    let git_dir = git_compatible_path(&parent.join(git_workspace_id))?;
    // The core commits this entry in the namespace creation transaction. Even
    // an early external directory reader cannot cache a missing initial link.
    Ok(Some(
        format!("gitdir: {}\n", git_dir.display()).into_bytes(),
    ))
}

/// `greppy/task-<run_id>` — one branch per task, never shared with another run.
pub fn task_branch_name(run_id: &str) -> String {
    let safe: String = run_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    format!("greppy/task-{safe}")
}

fn publish_task_branch(
    private_git_dir: &Path,
    run_id: &str,
    commit: &str,
) -> Result<(), WorkspaceError> {
    let path = private_git_dir
        .join("refs/heads")
        .join(task_branch_name(run_id));
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, format!("{commit}\n")).map_err(|error| {
        WorkspaceError::Io(io::Error::new(
            error.kind(),
            format!("cannot publish task branch {}: {error}", path.display()),
        ))
    })?;
    let head = private_git_dir.join("HEAD");
    fs::write(
        &head,
        format!("ref: refs/heads/{}\n", task_branch_name(run_id)),
    )
    .map_err(|error| {
        WorkspaceError::Io(io::Error::new(
            error.kind(),
            format!("cannot check out task branch {}: {error}", head.display()),
        ))
    })
}

fn initialize_private_git(
    worktree: &Path,
    private_git_dir: &Path,
    baseline_tree: &str,
    expected_baseline_view_commit: &str,
    git_link_seeded: bool,
) -> Result<(String, String, PathBuf), WorkspaceError> {
    if !private_git_dir.is_dir() {
        return Err(WorkspaceError::Tampered {
            path: private_git_dir.into(),
            detail: "provider did not expose the private Git CoW namespace".into(),
        });
    }
    let private_index = private_git_dir.join("index");
    if !private_index.is_file() {
        return Err(WorkspaceError::Tampered {
            path: private_index,
            detail: "private Git CoW namespace has no split index".into(),
        });
    }

    let baseline_ref = private_git_dir.join("refs/heads/greppy-baseline");
    let baseline_view_commit = fs::read_to_string(&baseline_ref).map_err(|error| {
        WorkspaceError::Io(io::Error::new(
            error.kind(),
            format!(
                "cannot read private Git baseline ref {}: {error}",
                baseline_ref.display()
            ),
        ))
    })?;
    let baseline_view_commit = baseline_view_commit.trim();
    let head_path = private_git_dir.join("HEAD");
    let head = fs::read(&head_path).map_err(|error| {
        WorkspaceError::Io(io::Error::new(
            error.kind(),
            format!(
                "cannot read private Git HEAD {}: {error}",
                head_path.display()
            ),
        ))
    })?;
    if baseline_view_commit != expected_baseline_view_commit
        || head != b"ref: refs/heads/greppy-baseline\n"
    {
        return Err(WorkspaceError::Tampered {
            path: private_git_dir.into(),
            detail: "private Git namespace does not match its immutable template".into(),
        });
    }
    let worktree_git = worktree.join(".git");
    let linked_git_dir = git_compatible_path(private_git_dir)?;
    let content = format!("gitdir: {}\n", linked_git_dir.display());
    if git_link_seeded {
        let actual = fs::read(&worktree_git).map_err(|error| {
            WorkspaceError::Io(io::Error::new(
                error.kind(),
                format!(
                    "cannot read prepared private Git link {}: {error}",
                    worktree_git.display()
                ),
            ))
        })?;
        if actual != content.as_bytes() {
            return Err(WorkspaceError::Tampered {
                path: worktree_git,
                detail: "prepared private Git link does not match its namespace".into(),
            });
        }
    } else {
        fs::write(&worktree_git, content).map_err(|error| {
            WorkspaceError::Io(io::Error::new(
                error.kind(),
                format!(
                    "cannot write private Git link {}: {error}",
                    worktree_git.display()
                ),
            ))
        })?;
    }
    Ok((
        baseline_tree.into(),
        baseline_view_commit.into(),
        private_index,
    ))
}

#[derive(Debug, Serialize, Deserialize)]
struct GitControlTemplateIdentity {
    schema: u32,
    baseline_hash: String,
    base_commit: String,
    baseline_tree: String,
    baseline_view_commit: String,
    object_format: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct SharedGitLayerManifest {
    schema: u32,
    baseline_hash: String,
    base_commit: String,
    baseline_tree: String,
    object_format: String,
    /// The built-in Git keeps the whole index in one file.
    #[serde(default = "split_index_by_default")]
    split_index: bool,
}

fn split_index_by_default() -> bool {
    true
}

struct SharedGitLayer {
    objects: PathBuf,
    index: PathBuf,
    shared_index: Option<PathBuf>,
    baseline_tree: String,
}

fn ensure_shared_git_layer(
    data_root: &Path,
    worktree: &Path,
    baseline: &BaselineSnapshot,
    chunks: &ChunkStore,
    object_format: &str,
    source_objects: &Path,
) -> Result<SharedGitLayer, WorkspaceError> {
    let layers = data_root.join("g").join("sl1");
    fs::create_dir_all(&layers)?;
    let final_root = layers.join(private_git_storage_key(&baseline.baseline_hash)?);
    if final_root.exists() {
        return open_shared_git_layer(&final_root, baseline, object_format);
    }

    let temporary = private_git_temporary_path(&layers);
    fs::create_dir(&temporary)?;
    let build = (|| -> Result<SharedGitLayerManifest, WorkspaceError> {
        let repository = temporary.join("repo");
        init_bare(&repository, object_format)?;
        let alternates = repository.join("objects/info/alternates");
        fs::create_dir_all(
            alternates
                .parent()
                .ok_or_else(|| io::Error::other("invalid shared alternates path"))?,
        )?;
        write_git_alternates(&alternates, &[source_objects])?;
        let indexes = temporary.join("indexes");
        fs::create_dir(&indexes)?;
        let seed_index = indexes.join("seed.index");
        git_private(
            &repository,
            worktree,
            Some(&seed_index),
            &["read-tree", &baseline.base_commit],
        )?;
        for entry in &baseline.entries {
            match entry.kind {
                EntryKind::Tombstone => {
                    git_private(
                        &repository,
                        worktree,
                        Some(&seed_index),
                        &["update-index", "--force-remove", "--", &entry.path],
                    )?;
                }
                EntryKind::File | EntryKind::Symlink => {
                    let bytes = baseline_bytes(chunks, entry)?;
                    let oid = hash_blob(&repository, worktree, &bytes)?;
                    let cache_info = format!("{:o},{oid},{}", entry.mode, entry.path);
                    git_private(
                        &repository,
                        worktree,
                        Some(&seed_index),
                        &["update-index", "--add", "--cacheinfo", &cache_info],
                    )?;
                }
            }
        }
        let baseline_tree = git_private(&repository, worktree, Some(&seed_index), &["write-tree"])?;
        git_private(
            &repository,
            worktree,
            Some(&seed_index),
            &["update-index", "--split-index"],
        )?;
        let mut split_index = false;
        for entry in fs::read_dir(&repository)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("sharedindex.") {
                fs::rename(entry.path(), indexes.join(name))?;
                split_index = true;
            }
        }
        let seed_bytes = fs::metadata(&seed_index)?.len();
        if split_index && seed_bytes > 512 * 1024 {
            return Err(WorkspaceError::Unsupported(format!(
                "private split-index seed is {seed_bytes} bytes; 0.3.4 requires at most 512 KiB"
            )));
        }
        Ok(SharedGitLayerManifest {
            schema: 1,
            baseline_hash: baseline.baseline_hash.clone(),
            base_commit: baseline.base_commit.clone(),
            baseline_tree,
            object_format: object_format.into(),
            split_index,
        })
    })();
    let manifest = match build {
        Ok(manifest) => manifest,
        Err(error) => {
            let _ = fs::remove_dir_all(&temporary);
            return Err(error);
        }
    };
    fs::write(
        temporary.join("layer.json"),
        serde_json::to_vec(&manifest).map_err(|error| io::Error::other(error.to_string()))?,
    )?;
    fs::write(temporary.join("COMPLETE"), b"greppy.shared-git-layer.v1\n")?;
    match fs::rename(&temporary, &final_root) {
        Ok(()) => {}
        Err(_error) if final_root.exists() => {
            let _ = fs::remove_dir_all(&temporary);
            open_shared_git_layer(&final_root, baseline, object_format)?;
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&temporary);
            return Err(error.into());
        }
    }
    open_shared_git_layer(&final_root, baseline, object_format)
}

fn open_shared_git_layer(
    root: &Path,
    baseline: &BaselineSnapshot,
    object_format: &str,
) -> Result<SharedGitLayer, WorkspaceError> {
    if !root.join("COMPLETE").is_file() {
        return Err(WorkspaceError::Tampered {
            path: root.into(),
            detail: "shared Git layer is incomplete".into(),
        });
    }
    let manifest: SharedGitLayerManifest =
        serde_json::from_slice(&fs::read(root.join("layer.json"))?).map_err(|error| {
            WorkspaceError::Tampered {
                path: root.join("layer.json"),
                detail: error.to_string(),
            }
        })?;
    if !shared_git_layer_identity_matches(
        &manifest,
        &baseline.baseline_hash,
        &baseline.base_commit,
        object_format,
    ) {
        return Err(WorkspaceError::Tampered {
            path: root.into(),
            detail: "shared Git layer identity does not match the captured baseline".into(),
        });
    }
    let index = root.join("indexes/seed.index");
    let objects = root.join("repo/objects");
    if !index.is_file() || !objects.is_dir() {
        return Err(WorkspaceError::Tampered {
            path: root.into(),
            detail: "shared Git layer is missing index or objects".into(),
        });
    }
    let mut shared_indexes = fs::read_dir(root.join("indexes"))?
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("sharedindex."))
        })
        .collect::<Vec<_>>();
    shared_indexes.sort();
    if shared_indexes.len() != usize::from(manifest.split_index)
        || !shared_indexes.iter().all(|path| path.is_file())
    {
        return Err(WorkspaceError::Tampered {
            path: root.into(),
            detail: "shared Git layer must contain exactly the shared index it was built with"
                .into(),
        });
    }
    Ok(SharedGitLayer {
        objects,
        index,
        shared_index: shared_indexes.pop(),
        baseline_tree: manifest.baseline_tree,
    })
}

fn shared_git_layer_identity_matches(
    manifest: &SharedGitLayerManifest,
    baseline_hash: &str,
    base_commit: &str,
    object_format: &str,
) -> bool {
    manifest.schema == 1
        && manifest.baseline_hash == baseline_hash
        && manifest.base_commit == base_commit
        && manifest.object_format == object_format
}

fn init_bare(path: &Path, object_format: &str) -> Result<(), WorkspaceError> {
    let path = git_compatible_path(path)?;
    let output = private_git_command()
        .args([
            "init",
            "--bare",
            "--quiet",
            "--template=",
            &format!("--object-format={object_format}"),
            path_text(&path)?,
        ])
        .output()?;
    output_text("git init --bare private workspace repository", output)?;
    Ok(())
}

fn write_git_alternates(path: &Path, object_directories: &[&Path]) -> Result<(), WorkspaceError> {
    let mut contents = String::new();
    for object_directory in object_directories {
        let object_directory = git_compatible_path(object_directory)?;
        contents.push_str(path_text(&object_directory)?);
        contents.push('\n');
    }
    fs::write(path, contents)?;
    Ok(())
}

fn configure_git_control_template(git_dir: &Path) -> Result<(), WorkspaceError> {
    let git_dir = git_compatible_path(git_dir)?;
    for (key, value) in [
        ("core.bare", "false"),
        ("core.autocrlf", "false"),
        ("core.symlinks", "true"),
    ] {
        let output = private_git_command()
            .args(["--git-dir", path_text(&git_dir)?, "config", key, value])
            .output()?;
        output_text(&format!("git config {key}"), output)?;
    }
    Ok(())
}

fn commit_tree_in_git_dir(
    git_dir: &Path,
    tree: &str,
    parent: &str,
    message: &str,
) -> Result<String, WorkspaceError> {
    let git_dir = git_compatible_path(git_dir)?;
    let output = private_git_command()
        .args([
            "--git-dir",
            path_text(&git_dir)?,
            "commit-tree",
            tree,
            "-p",
            parent,
            "-m",
            message,
        ])
        .env("GIT_AUTHOR_NAME", "greppy agent")
        .env("GIT_AUTHOR_EMAIL", "agent@greppy.local")
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
        .env("GIT_COMMITTER_NAME", "greppy agent")
        .env("GIT_COMMITTER_EMAIL", "agent@greppy.local")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
        .output()?;
    output_text("git commit-tree private baseline template", output)
}

fn valid_object_id(value: &str, object_format: &str) -> bool {
    let expected = match object_format {
        "sha1" => 40,
        "sha256" => 64,
        _ => return false,
    };
    value.len() == expected
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn now_unix_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn baseline_bytes(chunks: &ChunkStore, entry: &BaselineEntry) -> Result<Vec<u8>, WorkspaceError> {
    let mut bytes = Vec::with_capacity(entry.size as usize);
    for chunk in &entry.chunks {
        bytes.extend_from_slice(&chunks.read(*chunk)?);
    }
    bytes.truncate(entry.size as usize);
    Ok(bytes)
}

fn hash_blob(
    private_git_dir: &Path,
    worktree: &Path,
    bytes: &[u8],
) -> Result<String, WorkspaceError> {
    let private_git_dir = git_compatible_path(private_git_dir)?;
    let worktree = git_compatible_path(worktree)?;
    let mut child = private_git_command()
        .args([
            "--git-dir",
            path_text(&private_git_dir)?,
            "--work-tree",
            path_text(&worktree)?,
            "hash-object",
            "-w",
            "--stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("git hash-object stdin unavailable"))?
        .write_all(bytes)?;
    output_text("git hash-object -w --stdin", child.wait_with_output()?)
}

fn git_private(
    private_git_dir: &Path,
    worktree: &Path,
    index: Option<&Path>,
    args: &[&str],
) -> Result<String, WorkspaceError> {
    let private_git_dir = git_compatible_path(private_git_dir)?;
    let worktree = git_compatible_path(worktree)?;
    let index = index.map(git_compatible_path).transpose()?;
    let mut command = private_git_command();
    command
        .args(["--git-dir", path_text(&private_git_dir)?])
        .args(["--work-tree", path_text(&worktree)?]);
    if let Some(index) = index.as_ref() {
        command.env("GIT_INDEX_FILE", index);
    }
    let output = command.args(args).output()?;
    output_text(
        &format!(
            "git --git-dir {} {}",
            private_git_dir.display(),
            args.join(" ")
        ),
        output,
    )
}

fn private_git_command() -> Command {
    #[cfg(windows)]
    {
        let mut command = greppy_git::command();
        command.args(["-c", "core.longpaths=true"]);
        command
    }
    #[cfg(not(windows))]
    {
        greppy_git::command()
    }
}

fn git_compatible_path(path: &Path) -> Result<PathBuf, WorkspaceError> {
    #[cfg(windows)]
    {
        let text = path_text(path)?;
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return Ok(PathBuf::from(format!(r"\\{rest}")));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            let bytes = rest.as_bytes();
            if bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/')
            {
                return Ok(PathBuf::from(rest));
            }
            return Err(WorkspaceError::Unsupported(format!(
                "unsupported Windows verbatim path for Git: {}",
                path.display()
            )));
        }
    }
    Ok(path.to_path_buf())
}

fn commit_tree(
    worktree: &Path,
    tree: &str,
    parent: &str,
    message: &str,
) -> Result<String, WorkspaceError> {
    let worktree = git_compatible_path(worktree)?;
    let output = greppy_git::command()
        .args([
            "-C",
            path_text(&worktree)?,
            "commit-tree",
            tree,
            "-p",
            parent,
            "-m",
            message,
        ])
        .env("GIT_AUTHOR_NAME", "greppy agent")
        .env("GIT_AUTHOR_EMAIL", "agent@greppy.local")
        .env("GIT_COMMITTER_NAME", "greppy agent")
        .env("GIT_COMMITTER_EMAIL", "agent@greppy.local")
        .output()?;
    output_text("git commit-tree", output)
}

fn git_ok(cwd: &Path, args: &[&str]) -> Result<String, WorkspaceError> {
    let git_cwd = git_compatible_path(cwd)?;
    let output = greppy_git::command()
        .args(["-C", path_text(&git_cwd)?])
        .args(args)
        .output()?;
    output_text(
        &format!("git -C {} {}", cwd.display(), args.join(" ")),
        output,
    )
}

fn git_with_index(cwd: &Path, index: &Path, args: &[&str]) -> Result<String, WorkspaceError> {
    let git_cwd = git_compatible_path(cwd)?;
    let git_index = git_compatible_path(index)?;
    let output = greppy_git::command()
        .args(["-C", path_text(&git_cwd)?])
        .args(args)
        .env("GIT_INDEX_FILE", git_index)
        .output()?;
    output_text(
        &format!(
            "GIT_INDEX_FILE={} git -C {} {}",
            index.display(),
            cwd.display(),
            args.join(" ")
        ),
        output,
    )
}

fn ordinary_changed_paths(
    worktree: &Path,
    index: &Path,
    baseline_tree: &str,
) -> Result<Vec<String>, WorkspaceError> {
    let mut paths = git_nul_paths(
        worktree,
        index,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            baseline_tree,
            "--",
        ],
        "ordinary baseline diff",
    )?;
    paths.extend(git_nul_paths(
        worktree,
        index,
        &["ls-files", "--others", "--exclude-standard", "-z", "--"],
        "ordinary untracked inventory",
    )?);
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn ordinary_changed_hardlink_groups(
    worktree: &Path,
    index: &Path,
    changed_paths: &[String],
) -> Result<Vec<Vec<String>>, WorkspaceError> {
    if changed_paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut target_identities = BTreeSet::<HardlinkIdentity>::new();
    for path in changed_paths {
        if let Some(identity) = path_hardlink_identity(&worktree.join(path))? {
            target_identities.insert(identity);
        }
    }
    if target_identities.is_empty() {
        return Ok(Vec::new());
    }
    let mut groups = BTreeMap::<HardlinkIdentity, BTreeSet<String>>::new();
    run_git_nul_stream(
        worktree,
        index,
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
        ],
        "ordinary hardlink inventory",
        |path| {
            if let Some(identity) = path_hardlink_identity(&worktree.join(path))? {
                if target_identities.contains(&identity) {
                    groups.entry(identity).or_default().insert(path.into());
                }
            }
            Ok(())
        },
    )?;
    Ok(groups
        .into_values()
        .filter(|group| group.len() > 1)
        .map(|group| group.into_iter().collect())
        .collect())
}

fn git_nul_paths(
    worktree: &Path,
    index: &Path,
    args: &[&str],
    subject: &str,
) -> Result<Vec<String>, WorkspaceError> {
    let mut paths = Vec::new();
    run_git_nul_stream(worktree, index, args, subject, |path| {
        paths.push(path.into());
        Ok(())
    })?;
    Ok(paths)
}

fn run_git_nul_stream(
    worktree: &Path,
    index: &Path,
    args: &[&str],
    subject: &str,
    mut visit: impl FnMut(&str) -> Result<(), WorkspaceError>,
) -> Result<(), WorkspaceError> {
    let worktree = git_compatible_path(worktree)?;
    let index = git_compatible_path(index)?;
    let mut child = greppy_git::command()
        .args(["-C", path_text(&worktree)?])
        .args(args)
        .env("GIT_INDEX_FILE", index)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("Git inventory stdout is unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("Git inventory stderr is unavailable"))?;
    const STDERR_LIMIT: u64 = 1024 * 1024;
    let stderr_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr
            .take(STDERR_LIMIT + 1)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let streamed = stream_nul_paths(BufReader::new(stdout), &mut visit);
    if streamed.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let stderr = stderr_reader
        .join()
        .map_err(|_| io::Error::other("Git inventory stderr reader panicked"))??;
    streamed?;
    if !status.success() {
        let stderr = if stderr.len() > STDERR_LIMIT as usize {
            b"Git stderr exceeded 1 MiB and was truncated\n".to_vec()
        } else {
            stderr
        };
        return Err(git_failed(
            subject,
            &Output {
                status,
                stdout: Vec::new(),
                stderr,
            },
        ));
    }
    Ok(())
}

fn stream_nul_paths(
    mut reader: impl BufRead,
    mut visit: impl FnMut(&str) -> Result<(), WorkspaceError>,
) -> Result<(), WorkspaceError> {
    let mut record = Vec::new();
    loop {
        record.clear();
        let count = reader.read_until(0, &mut record)?;
        if count == 0 {
            return Ok(());
        }
        if record.last() == Some(&0) {
            record.pop();
        }
        if record.is_empty() {
            continue;
        }
        let path = std::str::from_utf8(&record).map_err(|_| {
            WorkspaceError::Unsupported("ordinary workspace contains a non-UTF-8 path".into())
        })?;
        validate_apply_path(path)?;
        visit(path)?;
    }
}

fn filter_ignored_paths(
    worktree: &Path,
    index: &Path,
    paths: Vec<String>,
) -> Result<Vec<String>, WorkspaceError> {
    let paths = paths
        .into_iter()
        .filter(|path| path != ".git" && !path.starts_with(".git/"))
        .collect::<Vec<_>>();
    if paths.is_empty() {
        return Ok(paths);
    }
    let git_worktree = git_compatible_path(worktree)?;
    let git_index = git_compatible_path(index)?;
    let mut child = greppy_git::command()
        .args([
            "-C",
            path_text(&git_worktree)?,
            "check-ignore",
            "-z",
            "--stdin",
        ])
        .env("GIT_INDEX_FILE", git_index)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("git check-ignore stdin unavailable"))?;
    let mut request = Vec::new();
    for path in &paths {
        request.extend_from_slice(path.as_bytes());
        request.push(0);
    }
    // Feed stdin from its own thread: git answers while it reads, and once its
    // answer outgrows the pipe buffer (a fresh .venv or node_modules is enough)
    // a writer that only reads afterwards deadlocks against it.
    let writer = std::thread::spawn(move || input.write_all(&request));
    let output = child.wait_with_output()?;
    let written = writer
        .join()
        .map_err(|_| io::Error::other("git check-ignore stdin writer panicked"))?;
    if !output.status.success() && output.status.code() != Some(1) {
        return Err(git_failed("git check-ignore -z --stdin", &output));
    }
    written?;
    let ignored = output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect::<std::collections::HashSet<_>>();
    Ok(paths
        .into_iter()
        .filter(|path| !ignored.contains(path))
        .collect())
}

const WEB_CURRENT_SCOPE_PATH: &str = ".greppy/web/current.json";
const WEB_ROUTE_DIRECTORIES: [&str; 2] =
    [".greppy/web/runtime-routes", ".greppy/web/session-routes"];

fn is_web_ephemeral_path(path: &str) -> bool {
    if path == WEB_CURRENT_SCOPE_PATH {
        return true;
    }
    WEB_ROUTE_DIRECTORIES.iter().any(|directory| {
        path.strip_prefix(directory)
            .and_then(|suffix| suffix.strip_prefix('/'))
            .and_then(|name| name.strip_suffix(".json"))
            .is_some_and(|digest| {
                digest.len() == 64
                    && digest
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
    })
}

fn filter_agent_owned_ephemeral_paths(
    worktree: &Path,
    baseline_tree: &str,
    mut paths: Vec<String>,
) -> Result<Vec<String>, WorkspaceError> {
    let candidates: Vec<_> = paths
        .iter()
        .filter(|path| is_web_ephemeral_path(path))
        .cloned()
        .collect();
    if candidates.is_empty() {
        return Ok(paths);
    }

    // Runtime metadata created during this run is ephemeral. Baseline entries
    // remain user-owned, including route-shaped files. Match only the runtime's
    // exact digest filenames; unrelated files under .greppy stay proposal paths.
    let mut args = vec!["ls-tree", "-r", "--name-only", baseline_tree, "--"];
    args.extend(candidates.iter().map(String::as_str));
    let baseline_entries = git_ok(worktree, &args)?;
    let baseline_paths: std::collections::HashSet<_> = baseline_entries.lines().collect();
    let excluded: Vec<_> = candidates
        .into_iter()
        .filter(|path| !baseline_paths.contains(path.as_str()))
        .collect();
    paths.retain(|path| !excluded.contains(path));
    Ok(paths)
}

fn git_bytes(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, WorkspaceError> {
    let git_cwd = git_compatible_path(cwd)?;
    let output = greppy_git::command()
        .args(["-C", path_text(&git_cwd)?])
        .args(args)
        .output()?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(git_failed(
            &format!("git -C {} {}", cwd.display(), args.join(" ")),
            &output,
        ))
    }
}

fn output_text(command: &str, output: Output) -> Result<String, WorkspaceError> {
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim_end().into())
    } else {
        Err(git_failed(command, &output))
    }
}

fn git_failed(command: &str, output: &Output) -> WorkspaceError {
    WorkspaceError::GitFailed {
        command: command.into(),
        stderr: String::from_utf8_lossy(&output.stderr).into(),
        status: output.status.code(),
    }
}

fn git_path(repo: &Path, name: &str) -> Result<PathBuf, WorkspaceError> {
    let path = PathBuf::from(git_ok(repo, &["rev-parse", "--git-path", name])?);
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(repo.join(path))
    }
}

fn hash_optional_file(path: &Path) -> Result<Option<[u8; 32]>, WorkspaceError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(Sha256::digest(bytes).into())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn release_snapshot(store: &greppy_workspace_core::ChunkStore, snapshot: BaselineSnapshot) {
    for chunk in snapshot
        .entries
        .into_iter()
        .flat_map(|entry| entry.chunks)
        .chain(snapshot.index_chunks)
    {
        let _ = store.unpin(chunk);
    }
}

fn wait_for_workspace(path: &Path) -> Result<(), WorkspaceError> {
    for _ in 0..100 {
        if path.is_dir() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(WorkspaceError::AdapterUnavailable(format!(
        "provider did not expose {} within two seconds",
        path.display()
    )))
}

fn wait_for_workspace_snapshot(
    path: &Path,
    entries: &[BaselineEntry],
) -> Result<(), WorkspaceError> {
    let witness = entries
        .iter()
        .find(|entry| !matches!(entry.kind, EntryKind::Tombstone));
    for _ in 0..100 {
        if workspace_snapshot_visible(path, entries) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
    let witness = witness.map_or_else(
        || "workspace root".to_string(),
        |entry| format!("baseline witness {}", entry.path),
    );
    Err(WorkspaceError::AdapterUnavailable(format!(
        "provider did not expose {witness} under {} within two seconds",
        path.display()
    )))
}

fn workspace_snapshot_visible(path: &Path, entries: &[BaselineEntry]) -> bool {
    if !path.is_dir() {
        return false;
    }
    entries
        .iter()
        .find(|entry| !matches!(entry.kind, EntryKind::Tombstone))
        .is_none_or(|entry| {
            let Ok(metadata) = fs::symlink_metadata(path.join(&entry.path)) else {
                return false;
            };
            match entry.kind {
                EntryKind::File => metadata.is_file() && metadata.len() == entry.size,
                EntryKind::Symlink => metadata.file_type().is_symlink(),
                EntryKind::Tombstone => true,
            }
        })
}

fn validate_run_id(value: &str) -> Result<(), WorkspaceError> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(WorkspaceError::Unsupported(format!(
            "invalid agent run id {value:?}"
        )));
    }
    Ok(())
}

fn path_text(path: &Path) -> Result<&str, WorkspaceError> {
    path.to_str().ok_or_else(|| {
        WorkspaceError::Unsupported(format!("path is not UTF-8: {}", path.display()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use greppy_workspace_core::{
        AdapterKind, ProviderCapabilities, ProviderManifest, ProviderState,
        PROVIDER_PROTOCOL_VERSION,
    };
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

    static ENV_LOCK: Mutex<()> = Mutex::new(());
    const APPLY_CRASH_CHILD_TEST: &str = "workspace::tests::crash_child_applies_proposal";
    const PROPOSAL_CRASH_CHILD_TEST: &str = "workspace::tests::crash_child_publishes_proposal";

    #[test]
    fn outside_a_git_repo_uses_a_scratch_repository_in_the_store() {
        let _lock = ENV_LOCK.lock().unwrap();
        let tmp = std::env::temp_dir().join(format!(
            "greppy-scratch-repo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("not-a-repo")).unwrap();
        let store = tmp.join("store");
        let previous = std::env::var_os("GREPPY_WORKSPACE_DIR");
        std::env::set_var("GREPPY_WORKSPACE_DIR", &store);
        let cwd = tmp.join("not-a-repo");
        let (first, scratch) = ensure_agent_repository(&cwd).unwrap();
        assert!(scratch);
        assert!(
            first.starts_with(fs::canonicalize(&store).unwrap()),
            "{first:?}"
        );
        assert!(git_succeeds(&first, &["rev-parse", "--verify", "HEAD"]));
        let (second, again) = ensure_agent_repository(&cwd).unwrap();
        assert!(again);
        assert_eq!(first, second);
        // Several runs starting at once on a new machine all get it.
        fs::remove_dir_all(&store).unwrap();
        std::thread::scope(|scope| {
            let runs: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| ensure_agent_repository(&cwd)))
                .collect();
            for run in runs {
                assert_eq!(run.join().unwrap().unwrap().0, first);
            }
        });
        assert_eq!(fs::read_dir(&store).unwrap().count(), 1);
        let repo = tmp.join("real");
        fs::create_dir_all(&repo).unwrap();
        git_run(&repo, &["init"]).unwrap();
        let (kept, scratch) = ensure_agent_repository(&repo).unwrap();
        assert!(!scratch);
        assert_eq!(
            fs::canonicalize(&repo).unwrap(),
            fs::canonicalize(&kept).unwrap()
        );
        match previous {
            Some(value) => std::env::set_var("GREPPY_WORKSPACE_DIR", value),
            None => std::env::remove_var("GREPPY_WORKSPACE_DIR"),
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn two_tasks_edit_the_same_file_without_colliding() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let previous = std::env::var_os("GREPPY_WORKSPACE_DIR");
        let root = std::env::temp_dir().join(format!(
            "greppy-parallel-tasks-{}-{}",
            std::process::id(),
            now_unix_ns()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        std::env::set_var("GREPPY_WORKSPACE_DIR", &root);

        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init"]);
        fs::write(repo.join("shared.txt"), "base\n").unwrap();
        git(&repo, &["add", "shared.txt"]);
        git(
            &repo,
            &[
                "-c",
                "user.email=greppy@localhost",
                "-c",
                "user.name=greppy",
                "commit",
                "-m",
                "base",
            ],
        );

        fn edit(repo: &Path, run_id: &str, body: &str) -> (String, String, PathBuf) {
            let workspace = AgentWorkspace::create(repo, run_id).expect(run_id);
            let file = workspace.worktree_path().join("shared.txt");
            fs::write(&file, body).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(150));
            let seen = fs::read_to_string(&file).unwrap();
            let branch = workspace.task_branch();
            let branch_file = workspace.private_git_dir.join("refs/heads").join(&branch);
            assert_eq!(fs::read_to_string(&branch_file).unwrap().trim().len(), 40);
            let head = fs::read_to_string(workspace.private_git_dir.join("HEAD")).unwrap();
            assert!(head.contains(&branch), "{head}");
            let path = workspace.worktree_path().to_path_buf();
            workspace.cleanup().unwrap();
            (seen, branch, path)
        }

        let left_repo = repo.clone();
        let right_repo = repo.clone();
        let left = std::thread::spawn(move || edit(&left_repo, "task-left", "left\n"));
        let right = std::thread::spawn(move || edit(&right_repo, "task-right", "right\n"));
        let left = left.join().expect("left task");
        let right = right.join().expect("right task");
        assert_eq!(left.0, "left\n");
        assert_eq!(right.0, "right\n");
        assert_ne!(left.1, right.1);
        assert!(left.1.contains("task-left"));
        assert!(right.1.contains("task-right"));
        assert_ne!(left.2, right.2);
        assert!(!left.2.exists());
        assert!(!right.2.exists());
        assert_eq!(
            fs::read_to_string(repo.join("shared.txt")).unwrap(),
            "base\n"
        );

        let outside = root.join("not-a-repo");
        fs::create_dir_all(&outside).unwrap();
        let (scratch, created) = ensure_agent_repository(&outside).unwrap();
        assert!(created);
        let scratch_left = scratch.clone();
        let scratch_right = scratch.clone();
        let left = std::thread::spawn(move || edit(&scratch_left, "scratch-left", "s-left\n"));
        let right = std::thread::spawn(move || edit(&scratch_right, "scratch-right", "s-right\n"));
        let left = left.join().expect("scratch left");
        let right = right.join().expect("scratch right");
        assert_eq!(left.0, "s-left\n");
        assert_eq!(right.0, "s-right\n");
        assert_ne!(left.2, right.2);
        assert!(!left.2.exists());
        assert!(!right.2.exists());

        match previous {
            Some(value) => std::env::set_var("GREPPY_WORKSPACE_DIR", value),
            None => std::env::remove_var("GREPPY_WORKSPACE_DIR"),
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn portable_workspace_tracker_liveness_window_extends_only_while_the_owner_is_alive_and_the_heartbeat_advances(
    ) {
        use TrackerLivenessDecision::{Expired, KeepWaiting};

        let mut cold = TrackerLivenessWatch::default();
        assert_eq!(
            cold.decide(Duration::from_secs(9), false, None),
            KeepWaiting,
            "the base window always waits, even before a tracker row exists"
        );
        assert_eq!(
            cold.decide(Duration::from_secs(10), true, Some(1_000)),
            Expired,
            "the first heartbeat sample is a baseline, not progress"
        );

        let mut alive = TrackerLivenessWatch::default();
        assert_eq!(
            alive.decide(Duration::from_millis(1), true, Some(1_000)),
            KeepWaiting
        );
        assert_eq!(
            alive.decide(Duration::from_secs(10), false, Some(2_000)),
            Expired,
            "a heartbeat increase must not extend the wait after the owner dies"
        );

        let mut progressing = TrackerLivenessWatch::default();
        assert_eq!(
            progressing.decide(Duration::from_secs(1), true, Some(1_000)),
            KeepWaiting
        );
        assert_eq!(
            progressing.decide(Duration::from_secs(2), true, Some(1_000)),
            KeepWaiting
        );
        let mut flat = TrackerLivenessWatch::default();
        assert_eq!(
            flat.decide(Duration::from_secs(1), true, Some(1_000)),
            KeepWaiting
        );
        assert_eq!(
            flat.decide(Duration::from_secs(10), true, Some(1_000)),
            Expired,
            "an unchanged heartbeat does not extend the base window"
        );
        assert_eq!(
            progressing.decide(Duration::from_secs(10), true, Some(2_500)),
            KeepWaiting,
            "an advancing heartbeat on a live owner extends the base window"
        );
        assert_eq!(
            progressing.decide(Duration::from_secs(29), true, Some(2_500)),
            KeepWaiting,
            "flat samples still count once progress was observed and the owner is alive"
        );
        assert_eq!(
            progressing.decide(Duration::from_secs(30), true, Some(9_000)),
            Expired,
            "progress cannot extend the wait past 30 seconds"
        );

        let mut replaced = TrackerLivenessWatch::default();
        assert_eq!(
            replaced.decide(Duration::from_secs(1), true, Some(5_000)),
            KeepWaiting
        );
        assert_eq!(
            replaced.decide(Duration::from_secs(2), true, Some(6_000)),
            KeepWaiting
        );
        assert_eq!(
            replaced.decide(Duration::from_secs(11), true, Some(0)),
            Expired,
            "a replaced row clears progress and the base window applies again"
        );
        assert_eq!(
            replaced.decide(Duration::from_secs(12), true, Some(100)),
            KeepWaiting,
            "a newer heartbeat on the replaced row may extend the wait again"
        );

        let mut missing = TrackerLivenessWatch::default();
        assert_eq!(
            missing.decide(Duration::from_secs(10), false, None),
            Expired
        );
    }

    #[cfg(unix)]
    #[test]
    fn provider_namespaces_are_physical_before_sandbox_use() {
        let root = tempfile::tempdir().unwrap();
        let physical_mount = root.path().join("physical-mount");
        let configured_mount = root.path().join("configured-mount");
        let physical_worktree = physical_mount.join("workspaces/run");
        let physical_git = physical_mount.join("workspaces/run-git");
        fs::create_dir_all(&physical_worktree).unwrap();
        fs::create_dir_all(&physical_git).unwrap();
        std::os::unix::fs::symlink(&physical_mount, &configured_mount).unwrap();

        let worktree = canonicalize_trusted_provider_path(
            "workspace",
            &configured_mount.join("workspaces/run"),
        )
        .unwrap();
        let private_git = canonicalize_trusted_provider_path(
            "private Git workspace",
            &configured_mount.join("workspaces/run-git"),
        )
        .unwrap();
        let prepared =
            crate::sandbox::prepare_writable_roots(&[worktree.clone(), private_git.clone()])
                .unwrap();

        assert_eq!(
            prepared,
            vec![
                physical_worktree.canonicalize().unwrap(),
                physical_git.canonicalize().unwrap(),
            ]
        );

        let untrusted = root.path().join("untrusted-root");
        std::os::unix::fs::symlink(root.path().join("outside"), &untrusted).unwrap();
        let error = crate::sandbox::prepare_writable_roots(&[untrusted]).unwrap_err();
        assert!(error.to_string().contains("symlink component (refusing)"));
    }

    #[test]
    fn filtering_many_ignored_paths_does_not_deadlock_on_git_output() {
        let root = std::env::temp_dir().join(format!(
            "greppy-check-ignore-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let venv = root.join(".venv");
        fs::create_dir_all(&venv).unwrap();
        let status = greppy_git::command()
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .unwrap();
        assert!(status.success());
        fs::write(venv.join(".gitignore"), "*\n").unwrap();
        let mut paths = vec!["kept.txt".to_string()];
        paths.extend((0..5000).map(|i| {
            format!(".venv/lib/python3.13/site-packages/package_{i:05}/module_with_a_long_name.py")
        }));
        let index = root.join(".git/index");
        let (tx, rx) = mpsc::channel();
        let worker_root = root.clone();
        std::thread::spawn(move || {
            tx.send(filter_ignored_paths(&worker_root, &index, paths).map_err(|e| e.to_string()))
                .unwrap();
        });
        let kept = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("filter_ignored_paths deadlocked on git check-ignore output")
            .unwrap();
        assert_eq!(kept, ["kept.txt"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn proposal_filter_excludes_new_web_scope_but_preserves_baseline_file() {
        let root = tempfile::tempdir().unwrap();
        git(root.path(), &["init", "-q"]);
        git(root.path(), &["config", "user.email", "test@example.test"]);
        git(root.path(), &["config", "user.name", "Test"]);
        git(
            root.path(),
            &["commit", "--allow-empty", "-q", "-m", "empty"],
        );
        let empty_tree = git(root.path(), &["rev-parse", "HEAD^{tree}"]);
        let changed = vec![
            ".greppy".to_string(),
            ".greppy/web".to_string(),
            WEB_CURRENT_SCOPE_PATH.to_string(),
            "WEB_REPORT.md".to_string(),
        ];
        assert_eq!(
            filter_agent_owned_ephemeral_paths(root.path(), &empty_tree, changed.clone()).unwrap(),
            [".greppy", ".greppy/web", "WEB_REPORT.md"]
        );

        fs::create_dir_all(root.path().join(".greppy/web")).unwrap();
        fs::write(
            root.path().join(WEB_CURRENT_SCOPE_PATH),
            b"{\"session\":\"user-baseline\"}\n",
        )
        .unwrap();
        git(root.path(), &["add", "--", WEB_CURRENT_SCOPE_PATH]);
        git(root.path(), &["commit", "-q", "-m", "user web state"]);
        let user_tree = git(root.path(), &["rev-parse", "HEAD^{tree}"]);
        assert_eq!(
            filter_agent_owned_ephemeral_paths(root.path(), &user_tree, changed).unwrap(),
            [
                ".greppy",
                ".greppy/web",
                WEB_CURRENT_SCOPE_PATH,
                "WEB_REPORT.md"
            ]
        );
    }

    #[test]
    fn proposal_filter_excludes_new_routes_without_current_scope() {
        let root = tempfile::tempdir().unwrap();
        git(root.path(), &["init", "-q"]);
        git(root.path(), &["config", "user.email", "test@example.test"]);
        git(root.path(), &["config", "user.name", "Test"]);
        let runtime = format!(".greppy/web/runtime-routes/{}.json", "a".repeat(64));
        let session = format!(".greppy/web/session-routes/{}.json", "1".repeat(64));
        fs::create_dir_all(root.path().join(".greppy/web/runtime-routes")).unwrap();
        fs::write(root.path().join(&runtime), b"user baseline").unwrap();
        git(root.path(), &["add", "--", &runtime]);
        git(root.path(), &["commit", "-q", "-m", "baseline route"]);
        let tree = git(root.path(), &["rev-parse", "HEAD^{tree}"]);
        let new_runtime = format!(".greppy/web/runtime-routes/{}.json", "b".repeat(64));
        let custom = ".greppy/web/session-routes/notes.json".to_string();
        let report = "AGENT_RESPONSE.json".to_string();
        let paths = vec![
            runtime.clone(),
            new_runtime,
            session.clone(),
            custom.clone(),
            report.clone(),
        ];
        assert_eq!(
            filter_agent_owned_ephemeral_paths(root.path(), &tree, paths).unwrap(),
            vec![runtime, custom, report]
        );
        assert!(is_web_ephemeral_path(&session));
        assert!(!is_web_ephemeral_path(&format!("{session}/child")));
        assert!(!is_web_ephemeral_path(&format!(
            ".greppy/web/session-routes/{}.json",
            "a".repeat(63)
        )));
        assert!(!is_web_ephemeral_path(&format!(
            ".greppy/web/runtime-routes/{}.json",
            "G".repeat(64)
        )));
    }

    #[test]
    fn crash_child_applies_proposal() {
        if std::env::var_os("GREPPY_AGENT_TEST_CRASH_POINT").is_none() {
            return;
        }
        let data = std::env::var_os("GREPPY_AGENT_TEST_CRASH_DATA").unwrap();
        let repository = std::env::var_os("GREPPY_AGENT_TEST_CRASH_REPOSITORY").unwrap();
        let ref_name = std::env::var("GREPPY_AGENT_TEST_CRASH_REF").unwrap();
        std::env::set_var("GREPPY_WORKSPACE_DIR", data);
        apply_proposal(Path::new(&repository), &ref_name).unwrap();
        panic!("apply crash point did not abort the child process");
    }

    fn abort_apply_child(data: &Path, repository: &Path, ref_name: &str) {
        let status = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(APPLY_CRASH_CHILD_TEST)
            .arg("--nocapture")
            .env("GREPPY_AGENT_TEST_CRASH_POINT", "apply-after-first-path")
            .env("GREPPY_AGENT_TEST_CRASH_DATA", data)
            .env("GREPPY_AGENT_TEST_CRASH_REPOSITORY", repository)
            .env("GREPPY_AGENT_TEST_CRASH_REF", ref_name)
            .status()
            .unwrap();
        assert!(!status.success(), "apply crash child exited cleanly");
    }

    #[test]
    fn crash_child_publishes_proposal() {
        if std::env::var_os("GREPPY_AGENT_TEST_CRASH_POINT").is_none() {
            return;
        }
        let core_root = std::env::var_os("GREPPY_AGENT_TEST_CRASH_CORE").unwrap();
        let journal: ProposalPublishJournal =
            serde_json::from_str(&std::env::var("GREPPY_AGENT_TEST_CRASH_JOURNAL").unwrap())
                .unwrap();
        let core = WorkspaceCore::open(core_root).unwrap();
        let workspace = core.open_workspace(&journal.workspace_id).unwrap();
        publish_proposal_transaction(
            &core,
            &workspace,
            &journal.repository,
            &journal.ref_name,
            &journal.baseline_ref,
            &journal.baseline_view_commit,
            &journal.baseline_tree,
            &journal.final_tree,
            &journal.proposal_commit,
            &journal.hardlink_groups,
        )
        .unwrap();
        panic!("proposal publication crash point did not abort the child process");
    }

    fn abort_proposal_publish_child(core_root: &Path, journal: &ProposalPublishJournal) {
        let status = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(PROPOSAL_CRASH_CHILD_TEST)
            .arg("--nocapture")
            .env(
                "GREPPY_AGENT_TEST_CRASH_POINT",
                "proposal-after-core-record",
            )
            .env("GREPPY_AGENT_TEST_CRASH_CORE", core_root)
            .env(
                "GREPPY_AGENT_TEST_CRASH_JOURNAL",
                serde_json::to_string(journal).unwrap(),
            )
            .status()
            .unwrap();
        assert!(
            !status.success(),
            "proposal publication crash child exited cleanly"
        );
    }

    fn json_journal_count(root: &Path) -> usize {
        fs::read_dir(root)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry.path().extension().and_then(|value| value.to_str()) == Some("json")
            })
            .count()
    }

    #[test]
    fn proposal_publication_process_crash_rolls_back_then_commits_atomically() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let repository = temp.path().join("repository");
        fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "-q"]);
        git(&repository, &["config", "user.email", "test@example.test"]);
        git(&repository, &["config", "user.name", "Test"]);
        fs::write(repository.join("tracked.txt"), b"base\n").unwrap();
        git(&repository, &["add", "tracked.txt"]);
        git(&repository, &["commit", "-qm", "base"]);
        let base_commit = git(&repository, &["rev-parse", "HEAD"]);
        let baseline_tree = git(&repository, &["rev-parse", "HEAD^{tree}"]);

        let core_root = temp.path().join("core");
        let core = WorkspaceCore::open(&core_root).unwrap();
        let baseline = capture_repository(&repository, core.chunks()).unwrap();
        let baseline_hash = baseline.baseline_hash.clone();
        let workspace = core.create_workspace("proposal-crash", baseline).unwrap();
        fs::write(repository.join("tracked.txt"), b"proposal\n").unwrap();
        git(&repository, &["add", "tracked.txt"]);
        let final_tree = git(&repository, &["write-tree"]);
        let proposal_commit = commit_tree(
            &repository,
            &final_tree,
            &base_commit,
            &proposal_commit_message("crash-safe proposal", &[]),
        )
        .unwrap();
        git(&repository, &["reset", "--hard", "-q", &base_commit]);

        let journal = ProposalPublishJournal {
            schema: 1,
            workspace_id: workspace.id().into(),
            ref_name: "refs/greppy/agent/proposal-crash".into(),
            baseline_ref: "refs/greppy/baselines/proposal-crash".into(),
            repository: repository.canonicalize().unwrap(),
            baseline_hash,
            baseline_view_commit: base_commit,
            baseline_tree,
            final_tree,
            proposal_commit,
            hardlink_groups: vec![],
        };
        drop(core);

        abort_proposal_publish_child(&core_root, &journal);
        let core = WorkspaceCore::open(&core_root).unwrap();
        assert!(core.has_proposal(&journal.ref_name).unwrap());
        assert_eq!(
            read_optional_commit_ref(&journal.repository, &journal.baseline_ref)
                .unwrap()
                .as_deref(),
            Some(journal.baseline_view_commit.as_str())
        );
        assert!(
            read_optional_commit_ref(&journal.repository, &journal.ref_name)
                .unwrap()
                .is_none()
        );
        assert_eq!(json_journal_count(&proposal_publish_journal_root(&core)), 1);

        let active_publish = core
            .try_repository_operation_lease(&journal.repository)
            .unwrap()
            .unwrap();
        assert!(matches!(
            recover_proposal_publish_journals(&core),
            Err(WorkspaceError::Conflict { .. })
        ));
        assert!(core.has_proposal(&journal.ref_name).unwrap());
        assert_eq!(json_journal_count(&proposal_publish_journal_root(&core)), 1);
        drop(active_publish);
        recover_proposal_publish_journals(&core).unwrap();
        assert!(!core.has_proposal(&journal.ref_name).unwrap());
        assert!(
            read_optional_commit_ref(&journal.repository, &journal.baseline_ref)
                .unwrap()
                .is_none()
        );
        assert_eq!(json_journal_count(&proposal_publish_journal_root(&core)), 0);

        let workspace = core.open_workspace(&journal.workspace_id).unwrap();
        publish_proposal_transaction(
            &core,
            &workspace,
            &journal.repository,
            &journal.ref_name,
            &journal.baseline_ref,
            &journal.baseline_view_commit,
            &journal.baseline_tree,
            &journal.final_tree,
            &journal.proposal_commit,
            &journal.hardlink_groups,
        )
        .unwrap();
        assert!(core.has_proposal(&journal.ref_name).unwrap());
        assert_eq!(
            read_optional_commit_ref(&journal.repository, &journal.ref_name)
                .unwrap()
                .as_deref(),
            Some(journal.proposal_commit.as_str())
        );
        assert_eq!(json_journal_count(&proposal_publish_journal_root(&core)), 0);
    }

    #[test]
    fn tracker_fences_are_internal_but_other_git_paths_are_mutations() {
        assert!(is_repository_tracker_fence(
            ".git/greppy-tracker-fence-123-456"
        ));
        assert!(!is_repository_tracker_fence(".git/index"));
        assert!(!is_repository_tracker_fence("src/lib.rs"));
    }

    #[test]
    fn snapshot_read_metadata_noise_is_equivalent_but_real_changes_are_not() {
        let root = tempfile::tempdir().unwrap();
        let repository = root.path().join("repo");
        fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "-q"]);
        git(&repository, &["config", "user.name", "Greppy Test"]);
        git(
            &repository,
            &["config", "user.email", "greppy@example.invalid"],
        );
        fs::write(repository.join("tracked.txt"), b"baseline\n").unwrap();
        git(&repository, &["add", "tracked.txt"]);
        git(&repository, &["commit", "-qm", "baseline"]);

        let chunks_root = tempfile::tempdir().unwrap();
        let chunks = ChunkStore::open(chunks_root.path()).unwrap();
        let snapshot = capture_repository(&repository, &chunks).unwrap();
        let head = git(&repository, &["rev-parse", "HEAD"]);
        let object_path = format!(".git/objects/{}/{}", &head[..2], &head[2..]);
        let journal_paths = vec![object_path, ".git/index".into(), "tracked.txt".into()];

        // Reading these paths can update atime and arrive from macOS FSEvents
        // as Metadata(Any), but it does not change the Git-visible snapshot.
        let _ = fs::read(repository.join("tracked.txt")).unwrap();
        let _ = fs::read(repository.join(".git/index")).unwrap();
        assert!(repository_changes_preserve_snapshot(
            &repository,
            &chunks,
            &snapshot,
            &journal_paths,
            1,
            1,
        )
        .unwrap());

        fs::write(repository.join("tracked.txt"), b"changed\n").unwrap();
        assert!(!repository_changes_preserve_snapshot(
            &repository,
            &chunks,
            &snapshot,
            &["tracked.txt".into()],
            1,
            2,
        )
        .unwrap());
        release_snapshot(&chunks, snapshot);
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_metadata_reconciliation_preserves_executable_bit_changes() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let repository = root.path().join("repo");
        fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "-q"]);
        git(&repository, &["config", "user.name", "Greppy Test"]);
        git(
            &repository,
            &["config", "user.email", "greppy@example.invalid"],
        );
        let script = repository.join("script.sh");
        fs::write(&script, b"#!/bin/sh\nexit 0\n").unwrap();
        git(&repository, &["add", "script.sh"]);
        git(&repository, &["commit", "-qm", "baseline"]);

        let chunks_root = tempfile::tempdir().unwrap();
        let chunks = ChunkStore::open(chunks_root.path()).unwrap();
        let snapshot = capture_repository(&repository, &chunks).unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions).unwrap();

        assert!(!repository_changes_preserve_snapshot(
            &repository,
            &chunks,
            &snapshot,
            &["script.sh".into()],
            1,
            1,
        )
        .unwrap());
        release_snapshot(&chunks, snapshot);
    }

    #[test]
    fn workspace_snapshot_visibility_requires_a_real_baseline_entry() {
        let root = tempfile::tempdir().unwrap();
        let entries = vec![BaselineEntry {
            path: "src/lib.rs".into(),
            kind: EntryKind::File,
            mode: 0o644,
            size: 4,
            modified_unix_ns: 0,
            content_hash: String::new(),
            chunks: Vec::new(),
        }];
        assert!(!workspace_snapshot_visible(root.path(), &entries));
        fs::create_dir_all(root.path().join("src")).unwrap();
        fs::write(root.path().join("src/lib.rs"), b"rust").unwrap();
        assert!(workspace_snapshot_visible(root.path(), &entries));
    }

    fn git(path: &Path, args: &[&str]) -> String {
        let path = git_compatible_path(path).unwrap();
        let output = greppy_git::command()
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args(["-C", path.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim_end().into()
    }

    fn publish_provider(data: &Path, mount: &Path) {
        fs::create_dir_all(data).unwrap();
        fs::create_dir_all(mount).unwrap();
        let manifest = ProviderManifest {
            protocol_version: PROVIDER_PROTOCOL_VERSION,
            adapter_version: "0.3.4-test".into(),
            adapter_kind: AdapterKind::FsKit,
            state: ProviderState::Ready,
            instance_id: "test-provider".into(),
            data_root: data.into(),
            mount_root: mount.into(),
            heartbeat_unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64,
            capabilities: ProviderCapabilities {
                hard_links: true,
                symbolic_links: true,
                byte_range_locks: true,
                memory_maps: true,
                atomic_rename: true,
                case_preserving: true,
            },
        };
        let bytes = serde_json::to_vec(&manifest).unwrap();
        fs::write(data.join("provider.json"), &bytes).unwrap();
        fs::write(mount.join(".greppy-provider.json"), bytes).unwrap();
    }

    struct TestProviderHeartbeat {
        stop: Option<mpsc::Sender<()>>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for TestProviderHeartbeat {
        fn drop(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            if let Some(worker) = self.worker.take() {
                worker.join().unwrap();
            }
        }
    }

    fn heartbeat_provider(data: &Path, mount: &Path) -> TestProviderHeartbeat {
        publish_provider(data, mount);
        let data = data.to_owned();
        let mount = mount.to_owned();
        let (stop, receiver) = mpsc::channel();
        let worker = std::thread::spawn(move || loop {
            match receiver.recv_timeout(Duration::from_secs(1)) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => publish_provider(&data, &mount),
            }
        });
        TestProviderHeartbeat {
            stop: Some(stop),
            worker: Some(worker),
        }
    }

    fn copy_test_tree(source: &Path, destination: &Path) {
        fs::create_dir_all(destination).unwrap();
        for entry in fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            let source_path = entry.path();
            let destination_path = destination.join(entry.file_name());
            let metadata = fs::symlink_metadata(&source_path).unwrap();
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                copy_test_tree(&source_path, &destination_path);
            } else if metadata.file_type().is_symlink() {
                #[cfg(unix)]
                std::os::unix::fs::symlink(fs::read_link(source_path).unwrap(), destination_path)
                    .unwrap();
                #[cfg(windows)]
                panic!("test Git control template unexpectedly contains a symbolic link");
            } else {
                fs::copy(source_path, destination_path).unwrap();
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn private_git_layer_supports_windows_long_paths() {
        let temp = tempfile::tempdir().unwrap();
        const TARGET_DATA_ROOT_LEN: usize = 130;
        let padding = TARGET_DATA_ROOT_LEN
            .checked_sub(temp.path().as_os_str().len() + 1)
            .expect("temporary path leaves no room for the Windows path-budget fixture");
        let long_root = temp.path().join("x".repeat(padding));
        assert_eq!(long_root.as_os_str().len(), TARGET_DATA_ROOT_LEN);
        let baseline_hash = "a".repeat(64);
        let layers = long_root.join("g/sl1");
        let temporary = private_git_temporary_path(&layers);
        let repository = temporary.join("repo");
        let worktree = long_root.join("workspace");
        let index = temporary.join("indexes/seed.index");
        let legacy_temporary = long_root.join("git-layers").join(format!(
            ".{}.tmp.{}.{}",
            baseline_hash,
            std::process::id(),
            now_unix_ns()
        ));
        let legacy_repository = legacy_temporary.join("repo");
        assert!(legacy_repository.as_os_str().len() >= 230);
        assert!(repository.as_os_str().len() < 180);
        fs::create_dir_all(repository.parent().unwrap()).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        fs::create_dir_all(index.parent().unwrap()).unwrap();
        let repository = fs::canonicalize(repository.parent().unwrap())
            .unwrap()
            .join("repo");
        let worktree = fs::canonicalize(&worktree).unwrap();
        let index = fs::canonicalize(index.parent().unwrap())
            .unwrap()
            .join("seed.index");
        assert!(path_text(&repository).unwrap().starts_with(r"\\?\"));
        assert!(path_text(&worktree).unwrap().starts_with(r"\\?\"));
        assert!(path_text(&index).unwrap().starts_with(r"\\?\"));

        init_bare(&repository, "sha1").unwrap();
        configure_git_control_template(&repository).unwrap();
        git_private(
            &repository,
            &worktree,
            Some(&index),
            &["read-tree", "--empty"],
        )
        .unwrap();
        git_private(
            &repository,
            &worktree,
            Some(&index),
            &["update-index", "--split-index"],
        )
        .unwrap();
        assert!(index.is_file());
    }

    #[cfg(windows)]
    #[test]
    fn private_git_paths_remove_only_windows_verbatim_prefixes() {
        assert_eq!(
            git_compatible_path(Path::new(r"\\?\C:\provider-data\g\sl1\repo")).unwrap(),
            PathBuf::from(r"C:\provider-data\g\sl1\repo")
        );
        assert_eq!(
            git_compatible_path(Path::new(r"\\?\UNC\server\share\repo")).unwrap(),
            PathBuf::from(r"\\server\share\repo")
        );
        assert_eq!(
            git_compatible_path(Path::new(r"C:\provider-data\g\sl1\repo")).unwrap(),
            PathBuf::from(r"C:\provider-data\g\sl1\repo")
        );
        let unsupported = git_compatible_path(Path::new(
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\repo",
        ))
        .unwrap_err();
        assert!(unsupported
            .to_string()
            .contains("unsupported Windows verbatim path for Git"));
    }

    #[cfg(windows)]
    #[test]
    fn git_alternates_remove_supported_windows_verbatim_prefixes() {
        let temp = tempfile::tempdir().unwrap();
        let alternates = temp.path().join("alternates");

        write_git_alternates(
            &alternates,
            &[
                Path::new(r"\\?\C:\provider-data\objects"),
                Path::new(r"\\?\UNC\server\share\objects"),
            ],
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(alternates).unwrap(),
            "C:\\provider-data\\objects\n\\\\server\\share\\objects\n"
        );
    }

    #[cfg(windows)]
    #[test]
    fn private_git_link_uses_git_compatible_windows_path() {
        let temp = tempfile::tempdir().unwrap();
        let worktree = temp.path().join("workspace");
        let private_git = temp.path().join("private-git");
        fs::create_dir_all(&worktree).unwrap();
        fs::create_dir_all(private_git.join("refs/heads")).unwrap();
        fs::write(private_git.join("index"), b"index").unwrap();
        fs::write(
            private_git.join("refs/heads/greppy-baseline"),
            b"baseline-commit\n",
        )
        .unwrap();
        fs::write(
            private_git.join("HEAD"),
            b"ref: refs/heads/greppy-baseline\n",
        )
        .unwrap();
        let worktree = fs::canonicalize(worktree).unwrap();
        let private_git = fs::canonicalize(private_git).unwrap();
        assert!(path_text(&worktree).unwrap().starts_with(r"\\?\"));
        assert!(path_text(&private_git).unwrap().starts_with(r"\\?\"));

        initialize_private_git(
            &worktree,
            &private_git,
            "baseline-tree",
            "baseline-commit",
            false,
        )
        .unwrap();
        let expected = format!(
            "gitdir: {}\n",
            git_compatible_path(&private_git).unwrap().display()
        );
        assert_eq!(fs::read_to_string(worktree.join(".git")).unwrap(), expected);
    }

    #[test]
    fn a_changed_prepared_git_link_is_refused_without_rewriting_it() {
        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("worktree");
        let private_git = root.path().join("private-git");
        fs::create_dir_all(&worktree).unwrap();
        fs::create_dir_all(private_git.join("refs/heads")).unwrap();
        fs::write(private_git.join("index"), b"index").unwrap();
        fs::write(
            private_git.join("HEAD"),
            b"ref: refs/heads/greppy-baseline\n",
        )
        .unwrap();
        fs::write(
            private_git.join("refs/heads/greppy-baseline"),
            b"baseline-commit\n",
        )
        .unwrap();
        let unexpected = b"gitdir: /unexpected-namespace\n";
        fs::write(worktree.join(".git"), unexpected).unwrap();
        let result = initialize_private_git(
            &worktree,
            &private_git,
            "baseline-tree",
            "baseline-commit",
            true,
        );
        assert!(matches!(result, Err(WorkspaceError::Tampered { .. })));
        assert_eq!(fs::read(worktree.join(".git")).unwrap(), unexpected);
    }

    #[test]
    fn private_git_storage_keys_are_compact_but_full_identity_remains_authoritative() {
        let prefix = "0123456789abcdef0123456789abcdef";
        let first = format!("{prefix}{}", "0".repeat(32));
        let second = format!("{prefix}{}", "f".repeat(32));
        assert_eq!(private_git_storage_key(&first).unwrap(), prefix);
        assert_eq!(private_git_storage_key(&second).unwrap(), prefix);
        assert_ne!(first, second);
        assert!(private_git_storage_key("not-a-baseline-hash").is_err());

        let expected = SharedGitLayerManifest {
            schema: 1,
            baseline_hash: first.clone(),
            base_commit: "1".repeat(40),
            baseline_tree: "2".repeat(40),
            object_format: "sha1".into(),
            split_index: true,
        };
        let colliding = SharedGitLayerManifest {
            baseline_hash: second,
            ..expected
        };
        assert!(!shared_git_layer_identity_matches(
            &colliding,
            &first,
            &"1".repeat(40),
            "sha1"
        ));
    }

    #[test]
    fn dirty_baseline_proposal_excludes_web_runtime_state_and_preserves_index() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "test@example.test"]);
        git(&repo, &["config", "user.name", "Test"]);
        fs::write(repo.join("tracked.txt"), "base\n").unwrap();
        fs::create_dir(repo.join("nested")).unwrap();
        fs::write(repo.join("nested/tracked.txt"), "nested base\n").unwrap();
        fs::write(repo.join(".gitignore"), "cache/\n").unwrap();
        git(
            &repo,
            &["add", "tracked.txt", "nested/tracked.txt", ".gitignore"],
        );
        git(&repo, &["commit", "-qm", "base"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            // Baseline entries record Git modes, so ordinary group/other
            // write bits must not look like an external change during apply
            // or retained-journal recovery.
            let tracked = repo.join("tracked.txt");
            let mut permissions = fs::metadata(&tracked).unwrap().permissions();
            permissions.set_mode(0o664);
            fs::set_permissions(tracked, permissions).unwrap();
        }
        // Exercise the Windows/Git-for-Windows checkout conversion explicitly
        // on every host. Recovery must restore the captured dirty bytes, not
        // bytes rewritten by checkout-index through core.autocrlf.
        git(&repo, &["config", "core.autocrlf", "true"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        fs::write(repo.join("tracked.txt"), "staged\n").unwrap();
        git(&repo, &["add", "tracked.txt"]);
        fs::write(repo.join("tracked.txt"), "dirty\n").unwrap();
        fs::write(repo.join("untracked.txt"), "user\n").unwrap();
        fs::write(repo.join("baseline-linked-a.txt"), "baseline-linked\n").unwrap();
        fs::hard_link(
            repo.join("baseline-linked-a.txt"),
            repo.join("baseline-linked-b.txt"),
        )
        .unwrap();

        let data = temp.path().join("provider-data");
        let mount = temp.path().join("provider-mount");
        let _provider_heartbeat = heartbeat_provider(&data, &mount);
        let canonical_data = fs::canonicalize(&data).unwrap();
        let canonical_mount = fs::canonicalize(&mount).unwrap();
        let tracker_core = Arc::new(WorkspaceCore::open(data.join("core")).unwrap());
        let tracked_repo = fs::canonicalize(&repo).unwrap();
        tracker_core
            .request_repository_tracker(&tracked_repo)
            .unwrap();
        tracker_core
            .activate_repository_tracker(&tracked_repo, now_unix_ms())
            .unwrap();
        let tracker_for_fence = tracker_core.clone();
        let repo_for_fence = tracked_repo.clone();
        let fence_emulator = std::thread::spawn(move || {
            let git_dir = repo_for_fence.join(".git");
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut observed = None::<String>;
            let mut completed = 0;
            loop {
                let current = fs::read_dir(&git_dir)
                    .unwrap()
                    .filter_map(|entry| entry.ok())
                    .filter_map(|entry| entry.file_name().into_string().ok())
                    .find(|name| name.starts_with("greppy-tracker-fence-"));
                if observed.is_none() {
                    if let Some(name) = current {
                        let path = format!(".git/{name}");
                        tracker_for_fence
                            .record_repository_fences(
                                &repo_for_fence,
                                std::slice::from_ref(&path),
                                2,
                            )
                            .unwrap();
                        observed = Some(path);
                    }
                } else if let Some(observed_path) = observed.as_ref().filter(|_| current.is_none())
                {
                    tracker_for_fence
                        .record_repository_fences(
                            &repo_for_fence,
                            std::slice::from_ref(observed_path),
                            3,
                        )
                        .unwrap();
                    completed += 1;
                    if completed == 2 {
                        break;
                    }
                    observed = None;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "fence emulator timed out"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let worktree = mount.join("workspaces/test-run");
        fs::create_dir_all(&worktree).unwrap();
        fs::write(worktree.join(".gitignore"), "cache/\n").unwrap();
        fs::write(worktree.join("tracked.txt"), "dirty\n").unwrap();
        fs::create_dir(worktree.join("nested")).unwrap();
        fs::write(worktree.join("nested/tracked.txt"), "nested base\n").unwrap();
        fs::write(worktree.join("untracked.txt"), "user\n").unwrap();
        fs::write(worktree.join("baseline-linked-a.txt"), "baseline-linked\n").unwrap();
        fs::hard_link(
            worktree.join("baseline-linked-a.txt"),
            worktree.join("baseline-linked-b.txt"),
        )
        .unwrap();

        // The unit test uses an ordinary directory instead of a mounted
        // provider. Mirror the immutable Git-control template exactly once so
        // AgentWorkspace still exercises the paired namespace contract.
        let data_for_git = data.clone();
        let mount_for_git = mount.clone();
        let git_mount_emulator = std::thread::spawn(move || {
            let templates = data_for_git.join("g/ct3");
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                if let Ok(entries) = fs::read_dir(&templates) {
                    if let Some(template) = entries
                        .filter_map(|entry| entry.ok())
                        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
                        .map(|entry| entry.path())
                        .find(|path| path.join("COMPLETE").is_file())
                    {
                        let workspaces = mount_for_git.join("workspaces");
                        let git_id = git_workspace_id("test-run");
                        let staging = workspaces.join(format!(".{git_id}.publishing"));
                        let destination = workspaces.join(git_id);
                        copy_test_tree(&template.join("payload"), &staging);
                        // A real FUSE mount also exposes files created directly
                        // in the core before the first directory lookup. Mirror
                        // those actual link bytes before publishing Git control.
                        if cfg!(target_os = "linux") {
                            let core = WorkspaceCore::open(data_for_git.join("core")).unwrap();
                            let content = core.open_workspace("test-run").unwrap();
                            let size = core.metadata(&content, ".git").unwrap().unwrap().size;
                            let link = core
                                .read(&content, ".git", 0, usize::try_from(size).unwrap())
                                .unwrap();
                            fs::write(workspaces.join("test-run/.git"), link).unwrap();
                        }
                        fs::rename(staging, destination).unwrap();
                        break;
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "Git control namespace emulator timed out"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        });

        let previous = std::env::var_os("GREPPY_WORKSPACE_DIR");
        std::env::set_var("GREPPY_WORKSPACE_DIR", &data);
        let workspace = AgentWorkspace::create(&repo, "test-run").unwrap();
        fence_emulator.join().unwrap();
        git_mount_emulator.join().unwrap();
        assert_eq!(
            workspace.git_index_path(),
            workspace.linked_git_dir().join("index")
        );
        assert!(workspace.linked_git_dir().join("index").is_file());
        assert!(fs::metadata(workspace.git_index_path()).unwrap().len() <= 512 * 1024);
        let shared_index = fs::read_dir(workspace.linked_git_dir())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("sharedindex.")
            });
        // The built-in Git keeps the index in one file.
        let version = greppy_git::command().arg("--version").output().unwrap();
        let builtin = String::from_utf8_lossy(&version.stdout).contains("greppy");
        assert_eq!(shared_index, !builtin);
        assert!(git(workspace.worktree_path(), &["status", "--porcelain"]).is_empty());
        assert_eq!(
            filter_ignored_paths(
                workspace.worktree_path(),
                workspace.git_index_path(),
                vec![".git".into(), ".git/config".into(), "tracked.txt".into()],
            )
            .unwrap(),
            ["tracked.txt"]
        );
        assert_eq!(
            fs::canonicalize(git(workspace.worktree_path(), &["rev-parse", "--git-dir"])).unwrap(),
            fs::canonicalize(workspace.linked_git_dir()).unwrap()
        );
        fs::write(workspace.worktree_path().join("tracked.txt"), "tool-edit\n").unwrap();
        assert_eq!(
            git(workspace.worktree_path(), &["status", "--porcelain"]),
            " M tracked.txt"
        );
        assert!(
            git(workspace.worktree_path(), &["diff", "--", "tracked.txt"]).contains("+tool-edit")
        );
        git(workspace.worktree_path(), &["add", "--", "tracked.txt"]);
        assert!(git(
            workspace.worktree_path(),
            &["diff", "--cached", "--", "tracked.txt"]
        )
        .contains("+tool-edit"));
        git(
            workspace.worktree_path(),
            &["reset", "--quiet", "HEAD", "--", "tracked.txt"],
        );
        fs::write(workspace.worktree_path().join("tracked.txt"), "dirty\n").unwrap();
        assert!(git(workspace.worktree_path(), &["status", "--porcelain"]).is_empty());
        git(
            workspace.worktree_path(),
            &["branch", "workspace-private-branch"],
        );
        assert!(!git(
            workspace.worktree_path(),
            &[
                "show-ref",
                "--verify",
                "refs/heads/workspace-private-branch"
            ]
        )
        .is_empty());
        git(
            workspace.worktree_path(),
            &["branch", "-D", "workspace-private-branch"],
        );
        git(
            workspace.worktree_path(),
            &["config", "user.email", "workspace@example.test"],
        );
        git(
            workspace.worktree_path(),
            &["config", "user.name", "Workspace Test"],
        );
        fs::write(
            workspace.worktree_path().join("commit.txt"),
            "private commit\n",
        )
        .unwrap();
        git(workspace.worktree_path(), &["add", "--", "commit.txt"]);
        git(
            workspace.worktree_path(),
            &["commit", "--quiet", "-m", "private workspace commit"],
        );
        assert_eq!(
            git(workspace.worktree_path(), &["rev-parse", "HEAD^1"]),
            workspace.baseline_view_commit
        );
        git(
            workspace.worktree_path(),
            &[
                "reset",
                "--hard",
                "--quiet",
                &workspace.baseline_view_commit,
            ],
        );
        assert!(!workspace.worktree_path().join("commit.txt").exists());
        assert!(git(workspace.worktree_path(), &["status", "--porcelain"]).is_empty());
        let agent_data = workspace.agent_data_root();
        assert!(agent_data.starts_with(&canonical_data));
        assert!(!agent_data.starts_with(&canonical_mount));
        let agent_scratch = workspace.agent_scratch_root();
        assert!(agent_scratch.starts_with(&canonical_data));
        assert!(!agent_scratch.starts_with(&canonical_mount));
        fs::create_dir_all(&agent_data).unwrap();
        fs::write(agent_data.join("graph.db"), b"private store").unwrap();
        fs::create_dir_all(&agent_scratch).unwrap();
        fs::write(agent_scratch.join("tool.tmp"), b"scratch").unwrap();
        assert!(git_with_index(
            workspace.worktree_path(),
            workspace.git_index_path(),
            &["status", "--porcelain"]
        )
        .unwrap()
        .is_empty());
        let baseline_link_a = workspace
            .core
            .metadata(&workspace.handle, "baseline-linked-a.txt")
            .unwrap()
            .unwrap();
        let baseline_link_b = workspace
            .core
            .metadata(&workspace.handle, "baseline-linked-b.txt")
            .unwrap()
            .unwrap();
        assert_eq!(baseline_link_a.inode, baseline_link_b.inode);
        assert_eq!(baseline_link_a.nlink, 2);
        fs::write(
            workspace.worktree_path().join("baseline-linked-a.txt"),
            "baseline-change\n",
        )
        .unwrap();
        workspace
            .core
            .write(
                &workspace.handle,
                "baseline-linked-a.txt",
                0,
                b"baseline-change\n",
            )
            .unwrap();
        assert_eq!(
            workspace
                .core
                .read(&workspace.handle, "baseline-linked-b.txt", 0, 64)
                .unwrap(),
            b"baseline-change\n"
        );
        let promoted_link_a = workspace
            .core
            .metadata(&workspace.handle, "baseline-linked-a.txt")
            .unwrap()
            .unwrap();
        let promoted_link_b = workspace
            .core
            .metadata(&workspace.handle, "baseline-linked-b.txt")
            .unwrap()
            .unwrap();
        assert_eq!(promoted_link_a.inode, promoted_link_b.inode);
        assert_eq!(promoted_link_a.nlink, 2);
        assert_eq!(promoted_link_b.nlink, 2);
        fs::write(workspace.worktree_path().join("tracked.txt"), "agent\n").unwrap();
        workspace
            .core
            .write(&workspace.handle, "tracked.txt", 0, b"agent\n")
            .unwrap();
        fs::write(
            workspace.worktree_path().join("nested/tracked.txt"),
            "nested agent\n",
        )
        .unwrap();
        workspace
            .core
            .write(
                &workspace.handle,
                "nested/tracked.txt",
                0,
                b"nested agent\n",
            )
            .unwrap();
        fs::write(workspace.worktree_path().join("linked-a.txt"), b"linked\n").unwrap();
        fs::hard_link(
            workspace.worktree_path().join("linked-a.txt"),
            workspace.worktree_path().join("linked-b.txt"),
        )
        .unwrap();
        workspace
            .core
            .create_file(&workspace.handle, "linked-a.txt", 0o100644)
            .unwrap();
        workspace
            .core
            .write(&workspace.handle, "linked-a.txt", 0, b"linked\n")
            .unwrap();
        workspace
            .core
            .hard_link(&workspace.handle, "linked-a.txt", "linked-b.txt")
            .unwrap();
        fs::create_dir(workspace.worktree_path().join("cache")).unwrap();
        fs::write(
            workspace.worktree_path().join("cache/output.bin"),
            b"ignored",
        )
        .unwrap();
        workspace
            .core
            .mkdir(&workspace.handle, "cache", 0o755)
            .unwrap();
        workspace
            .core
            .create_file(&workspace.handle, "cache/output.bin", 0o100644)
            .unwrap();
        workspace
            .core
            .write(&workspace.handle, "cache/output.bin", 0, b"ignored")
            .unwrap();
        fs::create_dir_all(workspace.worktree_path().join(".greppy/web")).unwrap();
        fs::write(
            workspace.worktree_path().join(WEB_CURRENT_SCOPE_PATH),
            b"{\"session\":\"runtime-only\"}\n",
        )
        .unwrap();
        workspace
            .core
            .mkdir(&workspace.handle, ".greppy", 0o755)
            .unwrap();
        workspace
            .core
            .mkdir(&workspace.handle, ".greppy/web", 0o755)
            .unwrap();
        workspace
            .core
            .create_file(&workspace.handle, WEB_CURRENT_SCOPE_PATH, 0o100644)
            .unwrap();
        workspace
            .core
            .write(
                &workspace.handle,
                WEB_CURRENT_SCOPE_PATH,
                0,
                b"{\"session\":\"runtime-only\"}\n",
            )
            .unwrap();
        let runtime_route = format!(".greppy/web/runtime-routes/{}.json", "a".repeat(64));
        fs::create_dir_all(workspace.worktree_path().join(".greppy/web/runtime-routes")).unwrap();
        workspace
            .core
            .mkdir(&workspace.handle, ".greppy/web/runtime-routes", 0o755)
            .unwrap();
        for (path, contents) in [
            (runtime_route.as_str(), b"runtime state".as_slice()),
            (".greppy/web/user-notes.txt", b"user notes".as_slice()),
        ] {
            fs::write(workspace.worktree_path().join(path), contents).unwrap();
            workspace
                .core
                .create_file(&workspace.handle, path, 0o100644)
                .unwrap();
            workspace
                .core
                .write(&workspace.handle, path, 0, contents)
                .unwrap();
        }
        let outcome = workspace.finish("agent result").unwrap();
        let (commit, ref_name, patch) = match outcome {
            RunOutcome::Proposal {
                commit,
                ref_name,
                patch,
                ..
            } => (commit, ref_name, patch),
            RunOutcome::Clean => panic!("expected proposal"),
        };
        // Owner order 2026-10-06 (C.11): the proposal's parent is the private
        // baseline view, i.e. the user's dirty snapshot on top of HEAD, so the
        // proposal carries only the agent's change.
        assert_eq!(git(&repo, &["rev-parse", &format!("{commit}^1^1")]), base);
        assert_eq!(
            git(&repo, &["show", &format!("{commit}^1:tracked.txt")]),
            "dirty"
        );
        assert!(patch.contains("-dirty"));
        assert!(patch.contains("+agent"));
        assert!(!patch.lines().any(|line| line == "-base"));
        assert!(git(&repo, &["ls-tree", "-r", &commit, "--", "cache"]).is_empty());
        assert!(git(
            &repo,
            &["ls-tree", "-r", &commit, "--", WEB_CURRENT_SCOPE_PATH]
        )
        .is_empty());
        assert!(!patch.contains(WEB_CURRENT_SCOPE_PATH));
        assert!(git(&repo, &["ls-tree", "-r", &commit, "--", &runtime_route]).is_empty());
        assert_eq!(
            git(
                &repo,
                &["show", &format!("{commit}:.greppy/web/user-notes.txt")]
            ),
            "user notes"
        );

        let index = git_path(&repo, "index").unwrap();
        let index_before = fs::read(&index).unwrap();
        let recovery_core = WorkspaceCore::open(data.join("core")).unwrap();
        workspace.cleanup().unwrap();
        assert!(!agent_data.exists());
        assert!(!agent_scratch.exists());

        let proposal = recovery_core.proposal(&ref_name).unwrap();
        assert_eq!(
            git(
                &repo,
                &["rev-parse", &format!("{commit}:baseline-linked-a.txt")]
            ),
            git(
                &repo,
                &["rev-parse", &format!("{commit}:baseline-linked-b.txt")]
            )
        );
        assert_eq!(
            proposal.hardlink_groups,
            vec![
                vec![
                    String::from("baseline-linked-a.txt"),
                    String::from("baseline-linked-b.txt"),
                ],
                vec![String::from("linked-a.txt"), String::from("linked-b.txt"),],
            ]
        );
        let mut tampered_hardlinks = proposal.clone();
        tampered_hardlinks.hardlink_groups = vec![vec![
            String::from("linked-a.txt"),
            String::from("untracked.txt"),
        ]];
        assert!(matches!(
            validate_proposal_git_binding(&repo, &tampered_hardlinks),
            Err(WorkspaceError::Tampered { .. })
        ));
        let journal = ApplyJournal {
            schema: 1,
            ref_name: ref_name.clone(),
            repository: repo.canonicalize().unwrap(),
            baseline_hash: proposal.baseline_hash.clone(),
            baseline_tree: proposal.baseline_tree.clone(),
            affected_paths: apply_affected_paths(&repo, &proposal).unwrap(),
            modified_times: proposal
                .baseline
                .entries
                .iter()
                .filter(|entry| entry.kind != greppy_workspace_core::EntryKind::Tombstone)
                .map(|entry| (entry.path.clone(), entry.modified_unix_ns))
                .collect(),
            path_states: Vec::new(),
        };
        let apply_journals = apply_journal_root(&recovery_core);
        fs::create_dir_all(&apply_journals).unwrap();
        let foreign_type = apply_journals.join("foreign.json");
        fs::create_dir(&foreign_type).unwrap();
        assert!(matches!(
            recover_apply_journals(&recovery_core),
            Err(WorkspaceError::Tampered { .. })
        ));
        fs::remove_dir(&foreign_type).unwrap();

        #[cfg(unix)]
        {
            let outside = temp.path().join("outside-apply-journal.json");
            fs::write(&outside, serde_json::to_vec(&journal).unwrap()).unwrap();
            let escaped = apply_journals.join("escaped.json");
            std::os::unix::fs::symlink(&outside, &escaped).unwrap();
            assert!(matches!(
                recover_apply_journals(&recovery_core),
                Err(WorkspaceError::Tampered { .. })
            ));
            assert_eq!(
                fs::read(&outside).unwrap(),
                serde_json::to_vec(&journal).unwrap()
            );
            fs::remove_file(&escaped).unwrap();
        }

        let unrelated = temp.path().join("unrelated");
        fs::create_dir(&unrelated).unwrap();
        let mut tampered_journal = journal.clone();
        tampered_journal.repository = unrelated.canonicalize().unwrap();
        let tampered_path = publish_apply_journal(&recovery_core, &tampered_journal).unwrap();
        assert!(matches!(
            recover_apply_journals(&recovery_core),
            Err(WorkspaceError::Tampered { .. })
        ));
        assert_eq!(fs::read(repo.join("tracked.txt")).unwrap(), b"dirty\n");
        assert_eq!(fs::read(&index).unwrap(), index_before);
        remove_apply_journal(&tampered_path).unwrap();

        let journal_path = publish_apply_journal(&recovery_core, &journal).unwrap();
        fs::write(repo.join("tracked.txt"), "partially applied\n").unwrap();
        let active_apply = recovery_core
            .try_repository_operation_lease(&repo)
            .unwrap()
            .unwrap();
        assert!(matches!(
            recover_apply_journals(&recovery_core),
            Err(WorkspaceError::Conflict { .. })
        ));
        assert!(journal_path.exists());
        assert_eq!(
            fs::read(repo.join("tracked.txt")).unwrap(),
            b"partially applied\n"
        );
        drop(active_apply);
        assert!(matches!(
            recover_apply_journals(&recovery_core),
            Err(WorkspaceError::Conflict { .. })
        ));
        assert_eq!(
            fs::read(repo.join("tracked.txt")).unwrap(),
            b"partially applied\n"
        );
        fs::remove_file(repo.join("tracked.txt")).unwrap();
        fs::create_dir(repo.join("tracked.txt")).unwrap();
        fs::write(
            repo.join("tracked.txt/external.txt"),
            b"preserve directory\n",
        )
        .unwrap();
        assert!(matches!(
            recover_apply_journals(&recovery_core),
            Err(WorkspaceError::Conflict { .. })
        ));
        assert_eq!(
            fs::read(repo.join("tracked.txt/external.txt")).unwrap(),
            b"preserve directory\n"
        );
        fs::remove_dir_all(repo.join("tracked.txt")).unwrap();
        fs::write(repo.join("tracked.txt"), b"dirty\n").unwrap();

        fs::remove_file(repo.join("baseline-linked-b.txt")).unwrap();
        fs::write(repo.join("baseline-linked-b.txt"), b"baseline-linked\n").unwrap();
        // A same-content topology break is indistinguishable from an external
        // relink or our own interrupted replacement. Fail closed and retain
        // the journal rather than claiming every such crash is recoverable.
        assert!(matches!(
            recover_apply_journals(&recovery_core),
            Err(WorkspaceError::Conflict { .. })
        ));
        assert!(journal_path.exists());
        assert_eq!(
            fs::read(repo.join("baseline-linked-b.txt")).unwrap(),
            b"baseline-linked\n"
        );
        fs::remove_file(repo.join("baseline-linked-b.txt")).unwrap();
        fs::hard_link(
            repo.join("baseline-linked-a.txt"),
            repo.join("baseline-linked-b.txt"),
        )
        .unwrap();
        materialize_git_tree_entry(&repo, &proposal.final_tree, "tracked.txt").unwrap();
        let hook_repo = repo.clone();
        *APPLY_TEST_HOOK.lock().unwrap() = Some(Box::new(move |point, path| {
            if point == "recovery-before-pinned-entry" && path == Some("tracked.txt") {
                fs::write(hook_repo.join("tracked.txt"), b"external during recovery\n").unwrap();
            }
        }));
        assert!(matches!(
            recover_apply_journals(&recovery_core),
            Err(WorkspaceError::Conflict { .. })
        ));
        *APPLY_TEST_HOOK.lock().unwrap() = None;
        assert!(journal_path.exists());
        assert_eq!(
            fs::read(repo.join("tracked.txt")).unwrap(),
            b"external during recovery\n"
        );
        materialize_git_tree_entry(&repo, &proposal.final_tree, "tracked.txt").unwrap();
        materialize_git_tree_entry(&repo, &proposal.final_tree, "baseline-linked-a.txt").unwrap();
        materialize_git_tree_entry(&repo, &proposal.final_tree, "baseline-linked-b.txt").unwrap();
        let hook_repo = repo.clone();
        *APPLY_TEST_HOOK.lock().unwrap() = Some(Box::new(move |point, _| {
            if point == "recovery-before-hardlinks" {
                fs::write(
                    hook_repo.join("baseline-linked-b.txt"),
                    b"external before recovery relink\n",
                )
                .unwrap();
            }
        }));
        assert!(matches!(
            recover_apply_journals(&recovery_core),
            Err(WorkspaceError::Conflict { .. })
        ));
        *APPLY_TEST_HOOK.lock().unwrap() = None;
        assert!(journal_path.exists());
        assert_eq!(
            fs::read(repo.join("baseline-linked-b.txt")).unwrap(),
            b"external before recovery relink\n"
        );
        fs::remove_file(repo.join("baseline-linked-b.txt")).unwrap();
        fs::hard_link(
            repo.join("baseline-linked-a.txt"),
            repo.join("baseline-linked-b.txt"),
        )
        .unwrap();
        let hook_repo = repo.clone();
        *APPLY_TEST_HOOK.lock().unwrap() = Some(Box::new(move |point, path| {
            if point == "recovery-before-mtime" && path == Some("tracked.txt") {
                fs::write(
                    hook_repo.join("tracked.txt"),
                    b"external before metadata restore\n",
                )
                .unwrap();
            }
        }));
        assert!(matches!(
            recover_apply_journals(&recovery_core),
            Err(WorkspaceError::Conflict { .. })
        ));
        *APPLY_TEST_HOOK.lock().unwrap() = None;
        assert!(journal_path.exists());
        assert_eq!(
            fs::read(repo.join("tracked.txt")).unwrap(),
            b"external before metadata restore\n"
        );
        fs::write(repo.join("tracked.txt"), b"dirty\n").unwrap();
        recover_apply_journals(&recovery_core).unwrap();
        assert!(!journal_path.exists());
        assert_eq!(fs::read(repo.join("tracked.txt")).unwrap(), b"dirty\n");
        assert_eq!(fs::read(&index).unwrap(), index_before);

        git(&repo, &["update-ref", &ref_name, &base]);
        assert!(matches!(
            apply_proposal(&repo, &ref_name),
            Err(WorkspaceError::Tampered { .. })
        ));
        assert_eq!(fs::read(repo.join("tracked.txt")).unwrap(), b"dirty\n");
        assert_eq!(fs::read(&index).unwrap(), index_before);
        git(&repo, &["update-ref", &ref_name, &commit]);

        let competing = recovery_core
            .try_repository_operation_lease(&repo)
            .unwrap()
            .unwrap();
        assert!(matches!(
            apply_proposal(&repo, &ref_name),
            Err(WorkspaceError::Conflict { .. })
        ));
        assert_eq!(fs::read(repo.join("tracked.txt")).unwrap(), b"dirty\n");
        assert_eq!(fs::read(&index).unwrap(), index_before);
        drop(competing);

        let hook_repo = repo.clone();
        *APPLY_TEST_HOOK.lock().unwrap() = Some(Box::new(move |point, _| {
            if point == "apply-after-baseline-validation" {
                fs::write(hook_repo.join("tracked.txt"), b"external prewrite\n").unwrap();
            }
        }));
        assert!(matches!(
            apply_proposal(&repo, &ref_name),
            Err(WorkspaceError::Conflict { .. })
        ));
        *APPLY_TEST_HOOK.lock().unwrap() = None;
        assert_eq!(
            fs::read(repo.join("tracked.txt")).unwrap(),
            b"external prewrite\n"
        );
        let prewrite_journal_path = fs::read_dir(recovery_core.root().join("apply-journals"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .find(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
            .unwrap();
        let prewrite_journal_bytes = fs::read(&prewrite_journal_path).unwrap();
        let mut tampered_states: ApplyJournal =
            serde_json::from_slice(&prewrite_journal_bytes).unwrap();
        tampered_states.path_states[0].baseline = ApplyPathState::Directory;
        fs::write(
            &prewrite_journal_path,
            serde_json::to_vec(&tampered_states).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            recover_apply_journals(&recovery_core),
            Err(WorkspaceError::Tampered { .. })
        ));
        fs::write(&prewrite_journal_path, prewrite_journal_bytes).unwrap();
        fs::write(repo.join("tracked.txt"), b"dirty\n").unwrap();
        recover_apply_journals(&recovery_core).unwrap();

        #[cfg(unix)]
        {
            let outside = temp.path().join("outside-nested");
            fs::create_dir(&outside).unwrap();
            fs::write(outside.join("tracked.txt"), b"outside sentinel\n").unwrap();
            let hook_repo = repo.clone();
            let hook_outside = outside.clone();
            *APPLY_TEST_HOOK.lock().unwrap() = Some(Box::new(move |point, _| {
                if point == "apply-before-preflight" {
                    fs::remove_dir_all(hook_repo.join("nested")).unwrap();
                    std::os::unix::fs::symlink(&hook_outside, hook_repo.join("nested")).unwrap();
                }
            }));
            assert!(matches!(
                apply_proposal(&repo, &ref_name),
                Err(WorkspaceError::Conflict { .. })
            ));
            *APPLY_TEST_HOOK.lock().unwrap() = None;
            assert_eq!(
                fs::read(outside.join("tracked.txt")).unwrap(),
                b"outside sentinel\n"
            );
            fs::remove_file(repo.join("nested")).unwrap();
            fs::create_dir(repo.join("nested")).unwrap();
            fs::write(repo.join("nested/tracked.txt"), b"nested base\n").unwrap();
            recover_apply_journals(&recovery_core).unwrap();
        }

        let hook_repo = repo.clone();
        *APPLY_TEST_HOOK.lock().unwrap() = Some(Box::new(move |point, path| {
            if point == "apply-after-path" && path == Some("tracked.txt") {
                fs::write(hook_repo.join("tracked.txt"), b"external rollback\n").unwrap();
            }
        }));
        assert!(matches!(
            apply_proposal(&repo, &ref_name),
            Err(WorkspaceError::Conflict { .. })
        ));
        *APPLY_TEST_HOOK.lock().unwrap() = None;
        assert_eq!(
            fs::read(repo.join("tracked.txt")).unwrap(),
            b"external rollback\n"
        );
        materialize_git_tree_entry(&repo, &proposal.final_tree, "tracked.txt").unwrap();
        recover_apply_journals(&recovery_core).unwrap();
        assert_eq!(fs::read(repo.join("tracked.txt")).unwrap(), b"dirty\n");
        assert_eq!(
            fs::read(repo.join("nested/tracked.txt")).unwrap(),
            b"nested base\n"
        );

        let hook_repo = repo.clone();
        *APPLY_TEST_HOOK.lock().unwrap() = Some(Box::new(move |point, path| {
            if point == "apply-after-path" && path == Some("linked-b.txt") {
                fs::write(hook_repo.join("linked-b.txt"), b"external hardlink\n").unwrap();
            }
        }));
        assert!(matches!(
            apply_proposal(&repo, &ref_name),
            Err(WorkspaceError::Conflict { .. })
        ));
        *APPLY_TEST_HOOK.lock().unwrap() = None;
        assert_eq!(
            fs::read(repo.join("linked-b.txt")).unwrap(),
            b"external hardlink\n"
        );
        materialize_git_tree_entry(&repo, &proposal.final_tree, "linked-b.txt").unwrap();
        recover_apply_journals(&recovery_core).unwrap();
        assert!(!repo.join("linked-b.txt").exists());

        abort_apply_child(&data, &repo, &ref_name);
        assert_eq!(fs::read(&index).unwrap(), index_before);
        assert_eq!(
            fs::read_dir(recovery_core.root().join("apply-journals"))
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(
                    |entry| entry.path().extension().and_then(|value| value.to_str())
                        == Some("json")
                )
                .count(),
            1
        );
        let crash_journal_path = fs::read_dir(recovery_core.root().join("apply-journals"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .find(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
            .unwrap();
        let crash_journal: ApplyJournal =
            serde_json::from_slice(&fs::read(&crash_journal_path).unwrap()).unwrap();
        let crashed_path = crash_journal.path_states.first().unwrap().path.clone();
        fs::write(repo.join(&crashed_path), b"external after crash\n").unwrap();
        assert!(matches!(
            apply_proposal(&repo, &ref_name),
            Err(WorkspaceError::Conflict { .. })
        ));
        assert_eq!(
            fs::read(repo.join(&crashed_path)).unwrap(),
            b"external after crash\n"
        );
        assert!(crash_journal_path.exists());
        materialize_git_tree_entry(&repo, &proposal.final_tree, &crashed_path).unwrap();
        apply_proposal(&repo, &ref_name).unwrap();
        assert_eq!(fs::read(repo.join("tracked.txt")).unwrap(), b"agent\n");
        fs::write(repo.join("baseline-linked-b.txt"), b"baseline-same-inode\n").unwrap();
        assert_eq!(
            fs::read(repo.join("baseline-linked-a.txt")).unwrap(),
            b"baseline-same-inode\n"
        );
        fs::write(repo.join("linked-b.txt"), b"same-inode\n").unwrap();
        assert_eq!(
            fs::read(repo.join("linked-a.txt")).unwrap(),
            b"same-inode\n"
        );
        assert_eq!(fs::read(&index).unwrap(), index_before);
        match previous {
            Some(value) => std::env::set_var("GREPPY_WORKSPACE_DIR", value),
            None => std::env::remove_var("GREPPY_WORKSPACE_DIR"),
        }
    }

    #[test]
    fn missing_provider_uses_isolated_dirty_baseline_and_preserves_source_index() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let data = temp.path().join("data");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(repo.join("tracked.txt"), b"base\n").unwrap();
        git(&repo, &["add", "tracked.txt"]);
        git(&repo, &["commit", "-qm", "base"]);
        fs::write(repo.join("tracked.txt"), b"staged\n").unwrap();
        git(&repo, &["add", "tracked.txt"]);
        fs::write(repo.join("tracked.txt"), b"unstaged\n").unwrap();
        fs::write(repo.join("untracked.txt"), b"untracked\n").unwrap();
        let index = repo.join(".git/index");
        let index_before = fs::read(&index).unwrap();
        let previous = std::env::var_os("GREPPY_WORKSPACE_DIR");
        std::env::set_var("GREPPY_WORKSPACE_DIR", &data);
        let workspace = AgentWorkspace::create(&repo, "missing-provider").unwrap();
        assert_eq!(
            fs::read(workspace.worktree_path().join("tracked.txt")).unwrap(),
            b"unstaged\n"
        );
        assert_eq!(
            fs::read(workspace.worktree_path().join("untracked.txt")).unwrap(),
            b"untracked\n"
        );
        assert!(git(workspace.worktree_path(), &["status", "--porcelain"]).is_empty());
        fs::write(workspace.worktree_path().join("tracked.txt"), b"agent\n").unwrap();
        let (commit, ref_name) = match workspace.finish("ordinary proposal").unwrap() {
            RunOutcome::Proposal {
                commit, ref_name, ..
            } => (commit, ref_name),
            RunOutcome::Clean => panic!("expected proposal"),
        };
        assert_eq!(workspace.ref_name(), ref_name);
        let proposal_paths = git(
            &repo,
            &["diff-tree", "--no-commit-id", "--name-only", "-r", &commit],
        );
        assert_eq!(
            proposal_paths.trim(),
            "tracked.txt",
            "user untracked baseline must not enter proposal diff"
        );
        assert!(!workspace.baseline_is_clean().unwrap());
        let resumed = AgentWorkspace::create(&repo, "resume-dirty-proposal").unwrap();
        resumed.restore_proposal(&ref_name).unwrap();
        assert_eq!(
            fs::read(resumed.worktree_path().join("tracked.txt")).unwrap(),
            b"agent\n"
        );
        assert_eq!(
            fs::read(resumed.worktree_path().join("untracked.txt")).unwrap(),
            b"untracked\n"
        );
        resumed.cleanup().unwrap();
        let baseline_mtime = fs::metadata(repo.join("tracked.txt"))
            .unwrap()
            .modified()
            .unwrap();
        fs::write(repo.join("tracked.txt"), b"changed operator baseline\n").unwrap();
        let changed = AgentWorkspace::create(&repo, "resume-reject-changed").unwrap();
        assert!(matches!(
            changed.restore_proposal(&ref_name),
            Err(WorkspaceError::DirtyTarget { .. })
        ));
        changed.cleanup().unwrap();
        // The baseline hash covers each dirty path's mtime, so restoring the
        // operator state means restoring the bytes and the modification time.
        fs::write(repo.join("tracked.txt"), b"unstaged\n").unwrap();
        fs::File::options()
            .write(true)
            .open(repo.join("tracked.txt"))
            .unwrap()
            .set_modified(baseline_mtime)
            .unwrap();
        workspace.apply_to(&repo, &commit).unwrap();
        assert_eq!(fs::read(repo.join("tracked.txt")).unwrap(), b"agent\n");
        assert_eq!(
            fs::read(repo.join("untracked.txt")).unwrap(),
            b"untracked\n"
        );
        assert_eq!(fs::read(&index).unwrap(), index_before);
        let worktree = workspace.worktree_path().to_path_buf();
        let private_git = workspace.linked_git_dir().to_path_buf();
        workspace.cleanup().unwrap();
        assert!(!worktree.exists());
        assert!(!private_git.exists());
        match previous {
            Some(value) => std::env::set_var("GREPPY_WORKSPACE_DIR", value),
            None => std::env::remove_var("GREPPY_WORKSPACE_DIR"),
        }
    }

    #[test]
    fn a_hosted_session_delivers_one_checkpoint_per_prompt() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let data = temp.path().join("data");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(repo.join("tracked.txt"), b"base\n").unwrap();
        git(&repo, &["add", "tracked.txt"]);
        git(&repo, &["commit", "-qm", "base"]);
        let previous = std::env::var_os("GREPPY_WORKSPACE_DIR");
        std::env::set_var("GREPPY_WORKSPACE_DIR", &data);
        let workspace = AgentWorkspace::create(&repo, "hosted").unwrap();
        for turn in 1..=2u64 {
            let text = format!("prompt {turn}\n");
            fs::write(workspace.worktree_path().join("tracked.txt"), &text).unwrap();
            let outcome = workspace.finish_checkpoint("one prompt", turn).unwrap();
            let RunOutcome::Proposal { ref_name, .. } = outcome else {
                panic!("expected a checkpoint");
            };
            assert_eq!(ref_name, format!("refs/greppy/agent/hosted-turn-{turn}"));
            let shown = git(&repo, &["show", &format!("{ref_name}:tracked.txt")]);
            assert_eq!(shown.trim(), text.trim());
        }
        // The checkpoints share a baseline; it goes with the last of them.
        let baselines = || git(&repo, &["for-each-ref", "refs/greppy/baselines/"]);
        discard_proposal(&repo, "refs/greppy/agent/hosted-turn-1").unwrap();
        assert!(!baselines().trim().is_empty());
        discard_proposal(&repo, "refs/greppy/agent/hosted-turn-2").unwrap();
        assert!(baselines().trim().is_empty());
        workspace.cleanup().unwrap();
        match previous {
            Some(value) => std::env::set_var("GREPPY_WORKSPACE_DIR", value),
            None => std::env::remove_var("GREPPY_WORKSPACE_DIR"),
        }
        assert_eq!(checkpoint_of("a-turn-12"), Some("a"));
        for other in ["a", "a-turn-", "-turn-1", "a-turn-1x"] {
            assert_eq!(checkpoint_of(other), None, "{other}");
        }
    }

    #[test]
    fn ordinary_workspace_rejects_concurrent_identity_and_keep_retains_paths() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let data = temp.path().join("data");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(repo.join("tracked.txt"), b"base\n").unwrap();
        git(&repo, &["add", "tracked.txt"]);
        git(&repo, &["commit", "-qm", "base"]);
        let previous = std::env::var_os("GREPPY_WORKSPACE_DIR");
        std::env::set_var("GREPPY_WORKSPACE_DIR", &data);
        let workspace = AgentWorkspace::create(&repo, "ordinary-keep").unwrap();
        assert!(AgentWorkspace::create(&repo, "ordinary-keep").is_err());
        let worktree = workspace.worktree_path().to_path_buf();
        let private_git = workspace.linked_git_dir().to_path_buf();
        workspace.keep().unwrap();
        let retention_path = kept_workspace_path(&data, workspace.run_id());
        let mut retention: KeptWorkspace =
            serde_json::from_slice(&fs::read(&retention_path).unwrap()).unwrap();
        retention.expires_at = 0;
        fs::write(&retention_path, serde_json::to_vec(&retention).unwrap()).unwrap();
        reap_expired_agent_workspaces(&data).unwrap();
        assert!(
            workspace.worktree_path().exists(),
            "live owner must fence expiry cleanup"
        );
        assert!(worktree.is_dir());
        assert!(private_git.is_dir());
        assert_eq!(
            workspace.core.status(&workspace.handle).unwrap().state,
            "kept"
        );
        drop(workspace);
        reap_expired_agent_workspaces(&data).unwrap();
        assert!(!worktree.exists());
        assert!(!private_git.exists());
        assert!(!retention_path.exists());
        match previous {
            Some(value) => std::env::set_var("GREPPY_WORKSPACE_DIR", value),
            None => std::env::remove_var("GREPPY_WORKSPACE_DIR"),
        }
    }

    #[test]
    fn present_invalid_provider_does_not_silently_fall_back() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        fs::create_dir(&data).unwrap();
        fs::write(data.join("provider.json"), b"not a provider manifest").unwrap();
        let previous = std::env::var_os("GREPPY_WORKSPACE_DIR");
        std::env::set_var("GREPPY_WORKSPACE_DIR", &data);
        assert!(AgentWorkspace::create(temp.path(), "invalid-provider").is_err());
        assert!(!ordinary_workspace_root(&data).exists());
        match previous {
            Some(value) => std::env::set_var("GREPPY_WORKSPACE_DIR", value),
            None => std::env::remove_var("GREPPY_WORKSPACE_DIR"),
        }
    }

    #[test]
    fn installed_but_unmounted_provider_uses_ordinary_workspace() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let data = temp.path().join("data");
        let mount = temp.path().join("inactive-mount");
        fs::create_dir(&repo).unwrap();
        fs::create_dir(&data).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(repo.join("tracked.txt"), b"base\n").unwrap();
        git(&repo, &["add", "tracked.txt"]);
        git(&repo, &["commit", "-qm", "base"]);
        let manifest = ProviderManifest {
            protocol_version: PROVIDER_PROTOCOL_VERSION,
            adapter_version: "0.4.1-installed".into(),
            adapter_kind: AdapterKind::FsKit,
            state: ProviderState::Ready,
            instance_id: "installed-not-mounted".into(),
            data_root: data.clone(),
            mount_root: mount,
            heartbeat_unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64,
            capabilities: ProviderCapabilities {
                hard_links: true,
                symbolic_links: true,
                byte_range_locks: true,
                memory_maps: true,
                atomic_rename: true,
                case_preserving: true,
            },
        };
        fs::write(
            data.join("provider.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let previous = std::env::var_os("GREPPY_WORKSPACE_DIR");
        std::env::set_var("GREPPY_WORKSPACE_DIR", &data);
        let workspace = AgentWorkspace::create(&repo, "installed-inactive").unwrap();
        assert!(matches!(
            workspace.backend,
            WorkspaceBackend::Ordinary { .. }
        ));
        workspace.cleanup().unwrap();
        match previous {
            Some(value) => std::env::set_var("GREPPY_WORKSPACE_DIR", value),
            None => std::env::remove_var("GREPPY_WORKSPACE_DIR"),
        }
    }

    #[test]
    fn ordinary_git_collision_survives_failed_creation() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let data = temp.path().join("data");
        fs::create_dir(&repo).unwrap();
        fs::create_dir(&data).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(repo.join("tracked.txt"), b"base\n").unwrap();
        git(&repo, &["add", "tracked.txt"]);
        git(&repo, &["commit", "-qm", "base"]);
        let root = ordinary_workspace_root(&data);
        fs::create_dir(&root).unwrap();
        let collision = root.join(git_workspace_id("collision"));
        fs::create_dir(&collision).unwrap();
        fs::write(collision.join("foreign.txt"), b"preserve\n").unwrap();
        let previous = std::env::var_os("GREPPY_WORKSPACE_DIR");
        std::env::set_var("GREPPY_WORKSPACE_DIR", &data);
        assert!(AgentWorkspace::create(&repo, "collision").is_err());
        assert_eq!(
            fs::read(collision.join("foreign.txt")).unwrap(),
            b"preserve\n"
        );
        assert!(!root.join("collision").exists());
        match previous {
            Some(value) => std::env::set_var("GREPPY_WORKSPACE_DIR", value),
            None => std::env::remove_var("GREPPY_WORKSPACE_DIR"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_materialization_refuses_symlink_ancestors_and_roots() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let outside = temp.path().join("outside");
        fs::create_dir(&data).unwrap();
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, ordinary_workspace_root(&data)).unwrap();
        assert!(prepare_ordinary_data_root(&data).is_err());

        fs::remove_file(ordinary_workspace_root(&data)).unwrap();
        let destination = temp.path().join("destination");
        fs::create_dir(&destination).unwrap();
        std::os::unix::fs::symlink(&outside, destination.join("link")).unwrap();
        let chunks_root = tempfile::tempdir().unwrap();
        let chunks = ChunkStore::open(chunks_root.path()).unwrap();
        let bytes = b"escape";
        let chunk = chunks.put(bytes).unwrap();
        let snapshot = BaselineSnapshot {
            repository: destination.clone(),
            base_commit: "virtual-empty:test".into(),
            baseline_hash: "test".into(),
            index_hash: String::new(),
            index_chunks: Vec::new(),
            directories: Vec::new(),
            entries: vec![BaselineEntry {
                path: "link/escape.txt".into(),
                kind: EntryKind::File,
                mode: 0o644,
                size: bytes.len() as u64,
                modified_unix_ns: 0,
                content_hash: blake3::hash(bytes).to_hex().to_string(),
                chunks: vec![chunk],
            }],
            hardlink_groups: Vec::new(),
            tracker_epoch: None,
            tracker_generation: None,
        };
        assert!(materialize_snapshot_entries(&destination, &snapshot, &chunks).is_err());
        assert!(!outside.join("escape.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_identity_refuses_symlink_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let root = ordinary_workspace_root(&data);
        fs::create_dir_all(&root).unwrap();
        write_ordinary_identity(&root, "run", "git-run", "nonce").unwrap();
        let path = ordinary_identity_path(&root, "run");
        let replacement = temp.path().join("replacement");
        fs::write(&replacement, fs::read(&path).unwrap()).unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&replacement, &path).unwrap();
        assert!(verify_ordinary_identity(&root, "run", "git-run", "nonce").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_finish_ignored_runtime_metadata_does_not_block_proposal() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let data = temp.path().join("data");
        fs::create_dir_all(repo.join(".greppy/web/runtime-routes")).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        let baseline_route = format!(".greppy/web/runtime-routes/{}.json", "b".repeat(64));
        fs::write(repo.join(&baseline_route), b"user baseline").unwrap();
        git(&repo, &["add", ".greppy"]);
        git(&repo, &["commit", "-qm", "tracked user route"]);
        fs::write(repo.join(".gitignore"), b".greppy/\n").unwrap();
        fs::write(repo.join("source.txt"), b"before\n").unwrap();
        git(&repo, &["add", ".gitignore", "source.txt"]);
        git(
            &repo,
            &["commit", "-qm", "ignore newly generated runtime files"],
        );
        let index_before = fs::read(repo.join(".git/index")).unwrap();
        let previous = std::env::var_os("GREPPY_WORKSPACE_DIR");
        std::env::set_var("GREPPY_WORKSPACE_DIR", &data);
        let workspace = AgentWorkspace::create(&repo, "ignored-web-runtime").unwrap();
        let route = format!(".greppy/web/runtime-routes/{}.json", "a".repeat(64));
        fs::write(workspace.worktree_path().join(&route), b"runtime only").unwrap();
        fs::write(
            workspace.worktree_path().join(&baseline_route),
            b"user change",
        )
        .unwrap();
        fs::write(workspace.worktree_path().join("source.txt"), b"after\n").unwrap();
        fs::write(workspace.worktree_path().join("added.txt"), b"new source\n").unwrap();
        // A provider journal reports ignored writes, unlike ordinary Git
        // discovery. Exercise the actual shared staging boundary with that raw
        // path, then publish through the normal ordinary finish as well.
        let mut raw_paths = ordinary_changed_paths(
            workspace.worktree_path(),
            &workspace.private_index,
            &workspace.baseline_tree,
        )
        .unwrap();
        assert!(!raw_paths.contains(&route));
        raw_paths.push(route.clone());
        let _ = workspace
            .stage_proposal_paths(raw_paths)
            .expect("ignored runtime exclusion must not block a source proposal");
        let outcome = workspace
            .finish("preserve source despite ignored web runtime")
            .expect("ignored runtime exclusion must not block a source proposal");
        let (commit, ref_name) = match outcome {
            RunOutcome::Proposal {
                commit, ref_name, ..
            } => (commit, ref_name),
            RunOutcome::Clean => panic!("source change must produce a proposal"),
        };
        assert_eq!(git(&repo, &["rev-parse", &ref_name]), commit);
        assert_eq!(
            git(&repo, &["show", &format!("{commit}:source.txt")]),
            "after"
        );
        assert_eq!(
            git(&repo, &["show", &format!("{commit}:added.txt")]),
            "new source"
        );
        assert_eq!(
            git(&repo, &["show", &format!("{commit}:{baseline_route}")]),
            "user change"
        );
        assert!(git(&repo, &["ls-tree", "-r", &commit, "--", &route]).is_empty());
        assert_eq!(fs::read(repo.join(".git/index")).unwrap(), index_before);
        assert!(workspace.worktree_path().join(&route).exists());
        workspace.cleanup().unwrap();
        match previous {
            Some(value) => std::env::set_var("GREPPY_WORKSPACE_DIR", value),
            None => std::env::remove_var("GREPPY_WORKSPACE_DIR"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_finish_preserves_user_web_ancestry_and_excludes_new_routes() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let data = temp.path().join("data");
        fs::create_dir_all(repo.join(".greppy/web/runtime-routes")).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(
            repo.join(".greppy/web/runtime-routes/user.sh"),
            b"user baseline",
        )
        .unwrap();
        git(&repo, &["add", ".greppy"]);
        git(&repo, &["commit", "-qm", "base"]);
        let previous = std::env::var_os("GREPPY_WORKSPACE_DIR");
        std::env::set_var("GREPPY_WORKSPACE_DIR", &data);
        let workspace = AgentWorkspace::create(&repo, "ordinary-web-routes").unwrap();
        let route = format!(".greppy/web/runtime-routes/{}.json", "a".repeat(64));
        fs::write(workspace.worktree_path().join(&route), b"runtime state").unwrap();
        let user = ".greppy/web/runtime-routes/user.sh";
        fs::write(workspace.worktree_path().join(user), b"user update").unwrap();
        fs::set_permissions(
            workspace.worktree_path().join(user),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::write(
            workspace.worktree_path().join(".greppy/web/notes.txt"),
            b"user notes",
        )
        .unwrap();
        let commit = match workspace.finish("web result").unwrap() {
            RunOutcome::Proposal { commit, .. } => commit,
            RunOutcome::Clean => panic!("user files must produce a proposal"),
        };
        assert!(git(&repo, &["ls-tree", "-r", &commit, "--", &route]).is_empty());
        assert_eq!(
            git(&repo, &["show", &format!("{commit}:{user}")]),
            "user update"
        );
        assert!(git(&repo, &["ls-tree", &commit, "--", user]).starts_with("100755"));
        assert_eq!(
            git(&repo, &["show", &format!("{commit}:.greppy/web/notes.txt")]),
            "user notes"
        );
        assert!(workspace.worktree_path().join(route).exists());
        workspace.cleanup().unwrap();
        match previous {
            Some(value) => std::env::set_var("GREPPY_WORKSPACE_DIR", value),
            None => std::env::remove_var("GREPPY_WORKSPACE_DIR"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_finish_preserves_new_link_to_unchanged_source_after_agent_commit() {
        use std::os::unix::fs::MetadataExt;

        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let data = temp.path().join("data");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(repo.join("tracked.txt"), b"unchanged\n").unwrap();
        git(&repo, &["add", "tracked.txt"]);
        git(&repo, &["commit", "-qm", "base"]);
        let index = repo.join(".git/index");
        let index_before = fs::read(&index).unwrap();
        let previous = std::env::var_os("GREPPY_WORKSPACE_DIR");
        std::env::set_var("GREPPY_WORKSPACE_DIR", &data);

        let workspace = AgentWorkspace::create(&repo, "ordinary-hardlink-commit").unwrap();
        fs::hard_link(
            workspace.worktree_path().join("tracked.txt"),
            workspace.worktree_path().join("new.txt"),
        )
        .unwrap();
        git(workspace.worktree_path(), &["config", "user.name", "Agent"]);
        git(
            workspace.worktree_path(),
            &["config", "user.email", "agent@example.com"],
        );
        git(workspace.worktree_path(), &["add", "new.txt"]);
        git(
            workspace.worktree_path(),
            &["commit", "-qm", "add linked file"],
        );
        assert!(git(workspace.worktree_path(), &["status", "--porcelain"]).is_empty());

        let (commit, ref_name) = match workspace.finish("hardlink proposal").unwrap() {
            RunOutcome::Proposal {
                commit, ref_name, ..
            } => (commit, ref_name),
            RunOutcome::Clean => panic!("committed workspace delta must remain a proposal"),
        };
        let proposal = workspace.core.proposal(&ref_name).unwrap();
        assert_eq!(
            proposal.hardlink_groups,
            vec![vec!["new.txt".to_string(), "tracked.txt".to_string()]]
        );
        workspace.apply_to(&repo, &commit).unwrap();
        let source = fs::metadata(repo.join("tracked.txt")).unwrap();
        let linked = fs::metadata(repo.join("new.txt")).unwrap();
        assert_eq!(source.ino(), linked.ino());
        assert_eq!(source.nlink(), 2);
        assert_eq!(fs::read(&index).unwrap(), index_before);
        workspace.cleanup().unwrap();

        match previous {
            Some(value) => std::env::set_var("GREPPY_WORKSPACE_DIR", value),
            None => std::env::remove_var("GREPPY_WORKSPACE_DIR"),
        }
    }

    #[test]
    fn ordinary_nul_stream_accepts_more_than_two_hundred_thousand_records() {
        let mut input = Vec::with_capacity(400_002);
        for _ in 0..200_001 {
            input.extend_from_slice(b"p\0");
        }
        let mut count = 0usize;
        stream_nul_paths(std::io::Cursor::new(input), |_| {
            count += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(count, 200_001);
    }

    #[test]
    fn ordinary_cleanup_failure_is_recovered_without_touching_foreign_collision() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let data = temp.path().join("data");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(repo.join("tracked.txt"), b"base\n").unwrap();
        git(&repo, &["add", "tracked.txt"]);
        git(&repo, &["commit", "-qm", "base"]);
        let previous = std::env::var_os("GREPPY_WORKSPACE_DIR");
        std::env::set_var("GREPPY_WORKSPACE_DIR", &data);
        let workspace = AgentWorkspace::create(&repo, "cleanup-recovery").unwrap();
        let root = ordinary_workspace_root(&data);
        let worktree = workspace.worktree_path().to_path_buf();
        let private_git = workspace.linked_git_dir().to_path_buf();
        let identity = ordinary_identity_path(&root, workspace.run_id());
        let journal = ordinary_cleanup_journal_path(&root, workspace.run_id());
        let agent_data = workspace.agent_data_root();
        let scratch = workspace.agent_scratch_root();
        fs::create_dir_all(&agent_data).unwrap();
        fs::create_dir_all(&scratch).unwrap();
        fs::write(agent_data.join("graph.db"), b"data").unwrap();
        fs::write(scratch.join("tool.tmp"), b"scratch").unwrap();
        let foreign = root.join("foreign-collision");
        fs::create_dir(&foreign).unwrap();
        fs::write(foreign.join("keep.txt"), b"foreign\n").unwrap();
        // Open the recovery observer while the Agent still holds its pair
        // lease. Startup recovery must preserve this live pair, allowing the
        // test to distinguish a forged terminal journal from ordinary core
        // startup rollback after the lease is released.
        let core = WorkspaceCore::open(data.join("core")).unwrap();
        assert_eq!(core.list_workspaces().unwrap().len(), 2);

        let mut failed = false;
        *CLEANUP_TEST_HOOK.lock().unwrap() = Some(Box::new(move |kind, _| {
            if kind == "private-git" && !failed {
                failed = true;
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "injected transient deletion failure",
                ));
            }
            Ok(())
        }));
        assert!(workspace.cleanup().is_err());
        *CLEANUP_TEST_HOOK.lock().unwrap() = None;
        assert!(!worktree.exists());
        assert!(private_git.exists());
        assert!(identity.exists());
        assert!(journal.exists());

        assert_eq!(core.list_workspaces().unwrap().len(), 2);
        let mut forged_phase: OrdinaryCleanupJournal =
            serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        forged_phase.core_removed = true;
        replace_ordinary_cleanup_journal(&journal, &forged_phase).unwrap();
        assert!(matches!(
            recover_ordinary_cleanup_journals(&data, &core),
            Err(WorkspaceError::Tampered { .. })
        ));
        assert!(private_git.exists());
        assert!(identity.exists());
        assert!(journal.exists());
        assert_eq!(core.list_workspaces().unwrap().len(), 2);
        forged_phase.core_removed = false;
        replace_ordinary_cleanup_journal(&journal, &forged_phase).unwrap();
        recover_ordinary_cleanup_journals(&data, &core).unwrap();
        assert!(core.list_workspaces().unwrap().is_empty());
        assert!(!worktree.exists());
        assert!(!private_git.exists());
        assert!(!identity.exists());
        assert!(!journal.exists());
        assert!(!agent_data.exists());
        assert!(!scratch.exists());
        assert_eq!(fs::read(foreign.join("keep.txt")).unwrap(), b"foreign\n");

        match previous {
            Some(value) => std::env::set_var("GREPPY_WORKSPACE_DIR", value),
            None => std::env::remove_var("GREPPY_WORKSPACE_DIR"),
        }
    }

    #[test]
    fn ordinary_cleanup_restart_recovers_journal_after_core_rolls_back_pair() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let data = temp.path().join("data");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(repo.join("tracked.txt"), b"base\n").unwrap();
        git(&repo, &["add", "tracked.txt"]);
        git(&repo, &["commit", "-qm", "base"]);
        let previous = std::env::var_os("GREPPY_WORKSPACE_DIR");
        std::env::set_var("GREPPY_WORKSPACE_DIR", &data);

        let workspace = AgentWorkspace::create(&repo, "cleanup-before-restart").unwrap();
        let root = ordinary_workspace_root(&data);
        let worktree = workspace.worktree_path().to_path_buf();
        let private_git = workspace.linked_git_dir().to_path_buf();
        let identity = ordinary_identity_path(&root, workspace.run_id());
        let journal = ordinary_cleanup_journal_path(&root, workspace.run_id());
        let agent_data = workspace.agent_data_root();
        let scratch = workspace.agent_scratch_root();
        fs::create_dir_all(&agent_data).unwrap();
        fs::create_dir_all(&scratch).unwrap();
        fs::write(agent_data.join("graph.db"), b"data").unwrap();
        fs::write(scratch.join("tool.tmp"), b"scratch").unwrap();
        let foreign = root.join("restart-foreign-collision");
        fs::create_dir(&foreign).unwrap();
        fs::write(foreign.join("keep.txt"), b"foreign\n").unwrap();

        *CLEANUP_TEST_HOOK.lock().unwrap() = Some(Box::new(|_, _| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected persistent deletion failure",
            ))
        }));
        assert!(workspace.cleanup().is_err());
        *CLEANUP_TEST_HOOK.lock().unwrap() = None;
        for abandoned in [
            &worktree,
            &private_git,
            &identity,
            &journal,
            &agent_data,
            &scratch,
        ] {
            assert!(abandoned.exists());
        }

        let restarted_core = WorkspaceCore::open(data.join("core")).unwrap();
        assert!(restarted_core.list_workspaces().unwrap().is_empty());
        drop(restarted_core);
        let next = AgentWorkspace::create(&repo, "cleanup-after-restart").unwrap();
        for recovered in [
            &worktree,
            &private_git,
            &identity,
            &journal,
            &agent_data,
            &scratch,
        ] {
            assert!(!recovered.exists());
        }
        assert_eq!(fs::read(foreign.join("keep.txt")).unwrap(), b"foreign\n");
        next.cleanup().unwrap();

        match previous {
            Some(value) => std::env::set_var("GREPPY_WORKSPACE_DIR", value),
            None => std::env::remove_var("GREPPY_WORKSPACE_DIR"),
        }
    }

    #[test]
    fn ordinary_cleanup_recovery_skips_live_owner_and_rejects_renamed_journal() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let data = temp.path().join("data");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(repo.join("tracked.txt"), b"base\n").unwrap();
        git(&repo, &["add", "tracked.txt"]);
        git(&repo, &["commit", "-qm", "base"]);
        let previous = std::env::var_os("GREPPY_WORKSPACE_DIR");
        std::env::set_var("GREPPY_WORKSPACE_DIR", &data);

        let workspace = AgentWorkspace::create(&repo, "cleanup-live-owner").unwrap();
        let root = ordinary_workspace_root(&data);
        let run_id = workspace.run_id().to_string();
        let git_id = workspace.git_handle.id().to_string();
        let identity = match &workspace.backend {
            WorkspaceBackend::Ordinary { identity, .. } => identity.clone(),
            WorkspaceBackend::Provider { .. } => panic!("expected ordinary workspace"),
        };
        let worktree = workspace.worktree_path().to_path_buf();
        let private_git = workspace.linked_git_dir().to_path_buf();
        let identity_path = ordinary_identity_path(&root, &run_id);
        let journal_path = persist_ordinary_cleanup_journal(
            &root,
            &OrdinaryCleanupJournal {
                schema: 1,
                run_id: run_id.clone(),
                git_id,
                identity,
                core_removed: false,
            },
        )
        .unwrap();

        recover_ordinary_cleanup_journals(&data, &workspace.core).unwrap();
        assert!(worktree.exists());
        assert!(private_git.exists());
        assert!(identity_path.exists());
        assert!(journal_path.exists());
        assert_eq!(workspace.core.list_workspaces().unwrap().len(), 2);

        let renamed_journal = root.join(".cleanup-wrong.json");
        fs::rename(&journal_path, &renamed_journal).unwrap();
        assert!(matches!(
            recover_ordinary_cleanup_journals(&data, &workspace.core),
            Err(WorkspaceError::Tampered { .. })
        ));
        assert!(worktree.exists());
        assert!(private_git.exists());
        assert!(identity_path.exists());
        fs::rename(&renamed_journal, &journal_path).unwrap();
        workspace.cleanup().unwrap();

        match previous {
            Some(value) => std::env::set_var("GREPPY_WORKSPACE_DIR", value),
            None => std::env::remove_var("GREPPY_WORKSPACE_DIR"),
        }
    }

    #[test]
    fn ordinary_cleanup_recovers_terminal_journal_after_identity_unlink() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let data = temp.path().join("data");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(repo.join("tracked.txt"), b"base\n").unwrap();
        git(&repo, &["add", "tracked.txt"]);
        git(&repo, &["commit", "-qm", "base"]);
        let previous = std::env::var_os("GREPPY_WORKSPACE_DIR");
        std::env::set_var("GREPPY_WORKSPACE_DIR", &data);

        let workspace = AgentWorkspace::create(&repo, "cleanup-terminal-crash").unwrap();
        let root = ordinary_workspace_root(&data);
        let run_id = workspace.run_id().to_string();
        let git_id = workspace.git_handle.id().to_string();
        let identity = match &workspace.backend {
            WorkspaceBackend::Ordinary { identity, .. } => identity.clone(),
            WorkspaceBackend::Provider { .. } => panic!("expected ordinary workspace"),
        };
        let identity_path = ordinary_identity_path(&root, &run_id);
        let mut cleanup = OrdinaryCleanupJournal {
            schema: 1,
            run_id: run_id.clone(),
            git_id: git_id.clone(),
            identity,
            core_removed: false,
        };
        let journal_path = persist_ordinary_cleanup_journal(&root, &cleanup).unwrap();
        for owned_path in [
            workspace.agent_data_root(),
            workspace.agent_scratch_root(),
            workspace.worktree_path().to_path_buf(),
            workspace.linked_git_dir().to_path_buf(),
        ] {
            remove_ordinary_cleanup_path("terminal-test", &owned_path).unwrap();
        }
        workspace
            .core
            .abort_workspace_pair(&run_id, &git_id)
            .unwrap();
        cleanup.core_removed = true;
        replace_ordinary_cleanup_journal(&journal_path, &cleanup).unwrap();
        remove_ordinary_identity(&root, &run_id).unwrap();
        sync_directory(&root).unwrap();
        drop(workspace);

        let core = WorkspaceCore::open(data.join("core")).unwrap();
        recover_ordinary_cleanup_journals(&data, &core).unwrap();
        assert!(!identity_path.exists());
        assert!(!journal_path.exists());
        assert!(core.list_workspaces().unwrap().is_empty());
        recover_ordinary_cleanup_journals(&data, &core).unwrap();
        remove_ordinary_identity(&root, &run_id).unwrap();
        remove_ordinary_cleanup_journal(&journal_path).unwrap();

        match previous {
            Some(value) => std::env::set_var("GREPPY_WORKSPACE_DIR", value),
            None => std::env::remove_var("GREPPY_WORKSPACE_DIR"),
        }
    }
}
