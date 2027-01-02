//! Building and refreshing the index.
//!
//! Split out of `lib.rs`, which had grown to 26,400 lines: the module still
//! reaches every private helper there through `use super::*`, and nothing about
//! the behaviour changes.

use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static INDEX_WARM_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn index_warm_run_id() -> String {
    let sequence = INDEX_WARM_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("index-warm-{nanos}-{}-{sequence}", std::process::id())
}

fn progress_stall_threshold_seconds(phase: Option<&str>) -> u64 {
    match phase {
        // Loading the embedded models includes mapping and validating large
        // assets. It is bounded by the inference path, but 120 seconds is too
        // short on a cold macOS host and produced a false stall diagnosis.
        Some("loading_model") => 600,
        // Base identity/model hashing and checkout validation can precede the
        // delegated graph worker. Keep this bounded, but allow cold disks.
        Some("preparing_base") => 300,
        _ => 120,
    }
}

/// Liveness and completed work are distinct during candidate validation.
/// Legacy counting records have no work timestamp: fresh heartbeats cannot
/// establish whether any candidate has completed.
fn index_job_progress_ages(job: &serde_json::Value, now: u64) -> (Option<u64>, Option<u64>) {
    let timestamp = |key| job.get(key).and_then(serde_json::Value::as_u64);
    let heartbeat = timestamp("updated_at_unix_secs");
    let work =
        if job.get("state").and_then(serde_json::Value::as_str) == Some("counting_embeddings") {
            timestamp("last_work_progress_at_unix_secs")
                .or_else(|| timestamp("validation_started_at_unix_secs"))
        } else {
            heartbeat
        };
    (
        heartbeat.map(|at| now.saturating_sub(at)),
        work.map(|at| now.saturating_sub(at)),
    )
}

pub(crate) fn dispatch_index_status(
    json: bool,
    diagnostics: bool,
    root: Option<&str>,
    embedding_args: EmbeddingCliArgs<'_>,
) -> Result<i32> {
    dispatch_index_health_with_detail("index-status", json, root, embedding_args, diagnostics)
}

#[derive(Debug)]
struct IndexRecoveryReport {
    command: &'static str,
    status: &'static str,
    root_path: String,
    active_store: String,
    candidate: Option<String>,
    owner_pid: Option<u32>,
    reason: Option<String>,
}

impl IndexRecoveryReport {
    fn published(&self) -> bool {
        self.status == "published"
    }

    fn rejected(&self) -> bool {
        self.status == "rejected"
    }

    fn as_json(&self) -> serde_json::Value {
        serde_json::json!({
            "command": self.command,
            "status": self.status,
            "root_path": self.root_path,
            "active_store": self.active_store,
            "candidate": self.candidate,
            "owner_pid": self.owner_pid,
            "reason": self.reason,
        })
    }
}

pub(crate) fn dispatch_index_recover(
    path: Option<&str>,
    json: bool,
    root: Option<&str>,
) -> Result<i32> {
    let target = match path {
        Some(path) => absolutize_path(std::path::Path::new(path)),
        None => std::env::current_dir()
            .map_err(|error| Error::io("read current_dir for `greppy index recover`", error))?,
    };
    let effective_root = match root {
        Some(root) => {
            let explicit = absolutize_path(std::path::Path::new(root));
            workspace_locator::resolve_workspace_root(&explicit)
        }
        None => find_repo_root(&target),
    };
    if workspace_locator::primary_checkout(&effective_root).is_some()
        && !target.join(".git").is_file()
    {
        return Err(Error::Invalid(format!(
            "index recover requires the repository root; use `greppy index recover {}`",
            effective_root.display()
        )));
    }
    let project = workspace_locator::project_identity(&effective_root);
    let store_path = ensured_workspace_store_path(&effective_root)?;
    let _lifecycle = greppy_core::cache::acquire_workspace_lifecycle(
        &effective_root,
        greppy_core::cache::LockMode::Shared,
        false,
    )
    .map_err(|error| Error::io("acquire index recovery lifecycle lease", error))?
    .ok_or_else(|| Error::Lock("blocking lifecycle lease returned no guard".into()))?;
    let _lock = match greppy_freshness::try_acquire(&store_path) {
        Ok(lock) => lock,
        Err(greppy_freshness::LockError::Held { .. }) => {
            return Err(Error::Lock(
                "an index writer is still active; recovery refuses to inspect its snapshot".into(),
            ));
        }
        Err(greppy_freshness::LockError::Io { context, source }) => {
            return Err(Error::io(context, source));
        }
    };
    let options = greppy_indexer::IndexOptions {
        discover_overrides: discover_overrides_from_env()?,
        only_paths: None,
    };
    let report = recover_completed_index_snapshot(
        &store_path,
        &target,
        &effective_root,
        &project,
        &options,
    )?;
    if report.published() {
        let _ = remove_file_if_exists(&background_job_path(&effective_root));
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report.as_json())
                .map_err(|error| Error::Invalid(format!("serialize recovery report: {error}")))?
        );
    } else if report.published() {
        println!(
            "recovered and published {}",
            report
                .candidate
                .as_deref()
                .unwrap_or("completed index snapshot")
        );
    } else if report.rejected() {
        eprintln!(
            "greppy: recovery candidate was not published: {}; run `greppy index {}` to rebuild safely",
            report.reason.as_deref().unwrap_or("validation failed"),
            effective_root.display()
        );
    } else {
        println!("no recoverable index snapshot found");
    }
    Ok(if report.rejected() { EXIT_IO as i32 } else { 0 })
}

fn recover_completed_index_snapshot(
    active_path: &std::path::Path,
    target: &std::path::Path,
    effective_root: &std::path::Path,
    project: &str,
    options: &greppy_indexer::IndexOptions,
) -> Result<IndexRecoveryReport> {
    let root_path = effective_root.to_string_lossy().into_owned();
    let active_store = active_path.to_string_lossy().into_owned();
    let Some(parent) = active_path.parent() else {
        return Err(Error::Invalid("index store has no parent directory".into()));
    };
    let file_name = active_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| Error::Invalid("index store name is not valid UTF-8".into()))?;
    let prefix = format!("{file_name}.next.");
    let mut candidates = std::fs::read_dir(parent)
        .map_err(|error| Error::io(format!("scan {}", parent.display()), error))?
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            if !name.starts_with(&prefix) || name.ends_with("-wal") || name.ends_with("-shm") {
                return None;
            }
            let metadata = std::fs::symlink_metadata(&path).ok()?;
            if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
                return None;
            }
            Some((metadata.modified().ok(), path))
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.0));
    if candidates.is_empty() {
        return Ok(IndexRecoveryReport {
            command: "index-recover",
            status: "no-candidate",
            root_path,
            active_store,
            candidate: None,
            owner_pid: None,
            reason: None,
        });
    }

    let candidates = candidates
        .into_iter()
        .map(|(_, candidate)| {
            let owner_pid = candidate
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix(&prefix))
                .and_then(|suffix| suffix.split('.').next())
                .and_then(|pid| pid.parse::<u32>().ok());
            (candidate, owner_pid)
        })
        .collect::<Vec<_>>();

    // A live owner means indexing may still be preparing a publication even
    // if its writer lock is momentarily unavailable or the PID was observed
    // through a surviving candidate. Never publish another snapshot around it.
    if let Some((candidate, owner_pid)) = candidates
        .iter()
        .find(|(_, owner_pid)| owner_pid.as_ref().is_some_and(|pid| process_is_alive(*pid)))
    {
        return Ok(IndexRecoveryReport {
            command: "index-recover",
            status: "rejected",
            root_path,
            active_store,
            candidate: Some(candidate.to_string_lossy().into_owned()),
            owner_pid: *owner_pid,
            reason: Some("candidate owner process is still alive".into()),
        });
    }

    let mut rejected = Vec::new();
    for (candidate, owner_pid) in candidates {
        match validate_index_recovery_candidate(&candidate, target, project, options) {
            Ok(()) => {
                cleanup_sqlite_sidecars(&candidate)?;
                sync_file(&candidate)?;
                sync_parent_dir(&candidate)?;
                publish_store_snapshot(&candidate, active_path)?;
                cleanup_stale_snapshot_artifacts(active_path, true)?;
                return Ok(IndexRecoveryReport {
                    command: "index-recover",
                    status: "published",
                    root_path,
                    active_store,
                    candidate: Some(candidate.to_string_lossy().into_owned()),
                    owner_pid,
                    reason: None,
                });
            }
            Err(error) => rejected.push((candidate, owner_pid, error.to_string())),
        }
    }

    let (candidate, owner_pid, reason) = rejected
        .into_iter()
        .next()
        .expect("non-empty candidate list must produce a rejection");
    Ok(IndexRecoveryReport {
        command: "index-recover",
        status: "rejected",
        root_path,
        active_store,
        candidate: Some(candidate.to_string_lossy().into_owned()),
        owner_pid,
        reason: Some(format!("no safe completed snapshot: {reason}")),
    })
}

#[cfg(test)]
mod rust_repair_recovery_tests {
    use super::*;

    #[test]
    fn standalone_embedding_reuse_accepts_fresh_graph_and_refuses_changed_source() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let source = root.join("src/lib.rs");
        std::fs::write(&source, "pub fn target() {}\n").unwrap();
        let active = scratch.path().join("active.db");
        let mut store = greppy_store::Store::open(&active).unwrap();
        greppy_indexer::index(&mut store, &root, "p").unwrap();
        let options = greppy_indexer::IndexOptions::default();
        validate_standalone_embedding_store(&store, &active, &root, "p", &options).unwrap();
        let generation = store
            .get_workspace_state(root.canonicalize().unwrap().to_str().unwrap())
            .unwrap()
            .unwrap()
            .graph_generation;
        // The same validator is used before embedding and just before publish.
        std::fs::write(&source, "pub fn changed_after_admission() {}\n").unwrap();
        assert!(
            validate_standalone_embedding_store(&store, &active, &root, "p", &options).is_err()
        );
        assert_eq!(
            store
                .get_workspace_state(root.canonicalize().unwrap().to_str().unwrap())
                .unwrap()
                .unwrap()
                .graph_generation,
            generation
        );
        assert!(active.exists());
    }

    #[test]
    fn standalone_embedding_reuse_refuses_unpublished_and_wrong_root_graphs() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn target() {}\n").unwrap();
        let active = scratch.path().join("active.db");
        let mut store = greppy_store::Store::open(&active).unwrap();
        let options = greppy_indexer::IndexOptions::default();
        assert!(
            validate_standalone_embedding_store(&store, &active, &root, "p", &options).is_err()
        );
        greppy_indexer::index(&mut store, &root, "p").unwrap();
        assert!(
            validate_standalone_embedding_store(&store, &active, &root, "missing", &options)
                .is_err()
        );
        let other = scratch.path().join("other");
        std::fs::create_dir(&other).unwrap();
        assert!(
            validate_standalone_embedding_store(&store, &active, &other, "p", &options).is_err()
        );
    }

    #[test]
    fn recovery_requires_actual_rust_repair_certification() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn target() {}\n").unwrap();
        let candidate = scratch.path().join("candidate.db");
        {
            let mut store = greppy_store::Store::open(&candidate).unwrap();
            greppy_indexer::index(&mut store, &root, "p").unwrap();
        }
        let options = greppy_indexer::IndexOptions::default();
        validate_index_recovery_candidate(&candidate, &root, "p", &options).unwrap();
        {
            let store = greppy_store::Store::open_with(
                &candidate,
                greppy_store::OpenOptions::query_writer(),
            )
            .unwrap();
            store
                .conn()
                .execute(
                    "DELETE FROM schema_meta WHERE key=?1",
                    [greppy_indexer::RUST_CALLER_EDGES_REPAIR_META_KEY],
                )
                .unwrap();
        }
        let error =
            validate_index_recovery_candidate(&candidate, &root, "p", &options).unwrap_err();
        assert!(
            error.to_string().contains("compatibility preparation"),
            "{error}"
        );
        assert!(
            candidate.exists(),
            "rejected candidate is not silently deleted"
        );
    }
}

fn validate_index_recovery_candidate(
    candidate: &std::path::Path,
    target: &std::path::Path,
    project: &str,
    options: &greppy_indexer::IndexOptions,
) -> Result<()> {
    checkpoint_store_path(candidate)?;
    let store = greppy_store::Store::open_with(candidate, greppy_store::OpenOptions::read_only())?;
    validate_index_snapshot(&store, candidate, target, project, options)
}

// Read-only validation shared by recovery and standalone semantic reuse. The
// writer lease serializes database publication, not external source edits.
fn validate_index_snapshot(
    store: &greppy_store::Store,
    candidate: &std::path::Path,
    target: &std::path::Path,
    project: &str,
    options: &greppy_indexer::IndexOptions,
) -> Result<()> {
    store.integrity_check().map_err(|error| {
        Error::Store(format!(
            "recovery candidate {} failed integrity_check: {error}",
            candidate.display()
        ))
    })?;
    let schema = store.schema_version()?;
    if schema != greppy_store::migrate::CURRENT_VERSION {
        return Err(Error::Store(format!(
            "recovery candidate schema {schema} does not match expected {}",
            greppy_store::migrate::CURRENT_VERSION
        )));
    }
    let project_row = store
        .get_project(project)?
        .ok_or_else(|| Error::Store(format!("recovery candidate lacks project `{project}`")))?;
    if !greppy_indexer::rust_caller_edges_repaired(store)? {
        return Err(Error::Store(
            "recovery candidate requires Rust graph compatibility preparation before publication"
                .into(),
        ));
    }
    let expected_target = absolutize_path(target);
    if absolutize_path(std::path::Path::new(&project_row.root_path)) != expected_target {
        return Err(Error::Store(format!(
            "recovery candidate project root {} does not match {}",
            project_row.root_path,
            expected_target.display()
        )));
    }
    let state = store
        .get_workspace_state(expected_target.to_string_lossy().as_ref())?
        .ok_or_else(|| Error::Store("recovery candidate lacks workspace fingerprint".into()))?;
    if state.schema_version != greppy_store::migrate::CURRENT_VERSION
        || state.indexer_version != greppy_core::INDEXER_VERSION_BASE
    {
        return Err(Error::Store(format!(
            "recovery candidate fingerprint version mismatch (schema={}, indexer={})",
            state.schema_version, state.indexer_version
        )));
    }
    let freshness = greppy_freshness::check_files_report_with_ttl(
        store,
        target,
        project,
        std::time::Duration::from_secs(300),
        &options.discover_overrides,
        std::time::Duration::ZERO,
    )?;
    if !matches!(
        freshness.state.outcome,
        greppy_freshness::FreshnessOutcome::Fresh
    ) {
        return Err(Error::Store(
            "repository HEAD, index signature or discovered files changed after snapshot creation"
                .into(),
        ));
    }
    Ok(())
}

pub(crate) fn dispatch_index_health(
    command: &str,
    json: bool,
    root: Option<&str>,
    embedding_args: EmbeddingCliArgs<'_>,
) -> Result<i32> {
    dispatch_index_health_with_detail(command, json, root, embedding_args, true)
}

fn js_ts_usage_repair_skip_diagnostic(store: &greppy_store::Store) -> serde_json::Value {
    match store.conn().query_row(
        "SELECT value FROM schema_meta WHERE key = ?1",
        [greppy_indexer::JS_TS_USAGE_REPAIR_SKIPS_KEY],
        |row| row.get::<_, String>(0),
    ) {
        Ok(raw) => serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null),
        Err(_) => serde_json::Value::Null,
    }
}

fn index_health_output(mut value: serde_json::Value, detailed: bool) -> serde_json::Value {
    if detailed {
        return value;
    }
    let Some(fields) = value.as_object_mut() else {
        return value;
    };
    // Health/ownership counts stay visible. The potentially unbounded provider,
    // stale-path and overlay records are available explicitly, not in every poll.
    for name in [
        "providers",
        "skip_counts_by_reason",
        "integrity_messages",
        "inference",
    ] {
        fields.remove(name);
    }
    for name in ["freshness", "dirty_overlay", "store_cow"] {
        if let Some(summary) = fields
            .get_mut(name)
            .and_then(serde_json::Value::as_object_mut)
        {
            summary.retain(|_, value| !value.is_array() && !value.is_object());
        }
    }
    let diagnostics = fields
        .get("root_path")
        .and_then(serde_json::Value::as_str)
        .map(|root| index_status_command_for_root(std::path::Path::new(root)))
        .unwrap_or_else(|| "greppy index status --json".into());
    fields.insert(
        "diagnostics_command".into(),
        format!("{diagnostics} --diagnostics").into(),
    );
    value
}

#[cfg(test)]
#[test]
fn compact_health_keeps_failed_inference_reason() {
    let detailed = serde_json::json!({
        "healthy": false,
        "fresh": true,
        "embedding_complete": true,
        "inference_healthy": false,
        "inference": {"registry": {"satisfied": false}},
        "providers": [{"name": "rust"}],
        "provider_failure_count": 0,
    });
    let compact = index_health_output(detailed.clone(), false);
    assert_eq!(compact["healthy"], false);
    assert_eq!(compact["inference_healthy"], false);
    assert!(compact.get("inference").is_none());
    assert_eq!(index_health_output(detailed.clone(), true), detailed);
}

fn published_coverage_warning(
    indexed_files: Option<u64>,
    graph_generation: Option<u64>,
    git_tracked: Option<GitTrackedFiles>,
) -> Option<String> {
    // An allocated store is not a published graph. In particular, admission
    // can leave an empty store without ever running discovery.
    let (Some(indexed_files), Some(_), Some(tracked)) =
        (indexed_files, graph_generation, git_tracked)
    else {
        return None;
    };
    let tracked = tracked.non_skip_worktree();
    (tracked >= 100 && indexed_files.saturating_mul(5) < tracked).then(|| {
        format!(
            "store indexed {indexed_files} files but git tracks {tracked} non-skip-worktree files — \
             discovery may be dropping files (nested-repo ignore rules?); \
             re-run `greppy index` with the current binary"
        )
    })
}

#[cfg(test)]
#[test]
fn coverage_warning_requires_publication_but_keeps_real_underindexing_visible() {
    let full = |total| {
        Some(GitTrackedFiles {
            total,
            skip_worktree: 0,
        })
    };
    assert!(published_coverage_warning(None, None, full(1063)).is_none());
    assert!(published_coverage_warning(Some(0), None, full(1063)).is_none());
    assert!(published_coverage_warning(None, Some(1), full(1063)).is_none());
    let warning = published_coverage_warning(Some(0), Some(1), full(1063)).unwrap();
    assert!(warning.contains("store indexed 0 files but git tracks 1063"));
    assert!(published_coverage_warning(Some(100), Some(1), full(101)).is_none());
    assert!(published_coverage_warning(Some(0), Some(1), full(99)).is_none());
}

#[cfg(test)]
#[test]
fn coverage_warning_respects_sparse_scope_without_hiding_real_gaps() {
    let sparse = Some(GitTrackedFiles {
        total: 1220,
        skip_worktree: 1100,
    });
    assert!(published_coverage_warning(Some(120), Some(1), sparse).is_none());
    assert!(published_coverage_warning(Some(0), Some(1), sparse).is_some());
    let full = Some(GitTrackedFiles {
        total: 1220,
        skip_worktree: 0,
    });
    assert!(published_coverage_warning(Some(120), Some(1), full).is_some());
}

fn background_health_state(
    job: Option<&serde_json::Value>,
    writer_active: bool,
    spawn_active: bool,
    recorded_process_alive: bool,
) -> Option<&'static str> {
    if writer_active {
        return Some("refreshing");
    }
    if spawn_active {
        return Some("starting");
    }
    let job = job?;
    match job.get("state").and_then(serde_json::Value::as_str) {
        Some("failed")
            if job
                .get("preparation_failure_kind")
                .and_then(serde_json::Value::as_str)
                == Some("admission_deferred") =>
        {
            Some("admission_deferred")
        }
        Some("failed") => Some("failed"),
        Some("cancelled") => Some("cancelled"),
        // PID observation may describe a gate wrapper or a reused PID. It
        // cannot prove admission, writer ownership, progress or snapshot safety.
        _ if recorded_process_alive => Some("process_alive"),
        _ => Some("abandoned"),
    }
}

#[cfg(test)]
#[test]
fn background_health_separates_liveness_ownership_and_terminal_outcomes() {
    let job = serde_json::json!({"state": "preparing_base"});
    assert_eq!(
        background_health_state(Some(&job), false, false, true),
        Some("process_alive")
    );
    assert_eq!(
        background_health_state(Some(&job), true, false, false),
        Some("refreshing")
    );
    assert_eq!(
        background_health_state(Some(&job), false, true, false),
        Some("starting")
    );
    assert_eq!(
        background_health_state(Some(&job), false, false, false),
        Some("abandoned")
    );
    assert_eq!(background_health_state(None, false, false, false), None);
    for (state, failure, expected) in [
        ("failed", "admission_deferred", "admission_deferred"),
        ("failed", "preparation_failed", "failed"),
        ("cancelled", "", "cancelled"),
    ] {
        let terminal = serde_json::json!({"state": state, "preparation_failure_kind": failure});
        assert_eq!(
            background_health_state(Some(&terminal), false, false, true),
            Some(expected)
        );
    }
}

fn background_health_observation(
    job: Option<&serde_json::Value>,
    state: Option<&str>,
    recorded_process_alive: bool,
    now: u64,
) -> Option<serde_json::Value> {
    let state = state?;
    let recovery = match state {
        "admission_deferred" => "Shared host admission deferred preparation; wait for capacity, then retry the original command. Do not start duplicate preparation.",
        "cancelled" => "Preparation was cancelled; retry the original work when it is requested again.",
        "failed" => "Inspect background_job.last_error and the original invocation before choosing recovery; do not rebuild merely because a prior job failed.",
        "refreshing" | "starting" => "Observe the existing job and its owner before starting another index; retry this status command. PID liveness alone does not prove it is making progress.",
        "process_alive" => "No writer or startup lease was observed. The recorded PID is alive, but its job identity is unconfirmed; retry the original command rather than waiting for that PID or starting duplicate preparation.",
        _ => "No writer or startup lease and no live recorded process were observed. Inspect the prior job and current store diagnostics before choosing recovery; a stale journal alone does not require rebuilding a healthy graph.",
    };
    let (heartbeat_age_seconds, progress_age_seconds) = job
        .map(|job| index_job_progress_ages(job, now))
        .unwrap_or((None, None));
    let phase = job
        .and_then(|job| job.get("state"))
        .and_then(serde_json::Value::as_str);
    Some(serde_json::json!({
        "recorded_process_alive": recorded_process_alive,
        "process_identity_confirmed": false,
        "recovery": recovery,
        "progress_age_seconds": progress_age_seconds,
        "work_progress_age_seconds": progress_age_seconds,
        "heartbeat_age_seconds": heartbeat_age_seconds,
        "progress_stale": progress_age_seconds.map(|age| age >= progress_stall_threshold_seconds(phase)),
        "note": "PID liveness does not establish admission, writer ownership or current progress; an old progress timestamp alone does not establish process exit",
    }))
}

#[cfg(test)]
#[test]
fn background_health_guidance_does_not_request_duplicate_or_unnecessary_preparation() {
    let none = background_health_observation(None, None, false, 200);
    assert!(none.is_none());
    assert!(serde_json::to_value(none).unwrap().is_null());
    for (state, expected) in [
        ("admission_deferred", "retry the original command"),
        ("cancelled", "when it is requested again"),
        ("failed", "background_job.last_error"),
        ("abandoned", "healthy graph"),
        ("process_alive", "retry the original command"),
    ] {
        let job = serde_json::json!({"updated_at_unix_secs": 1});
        let observation =
            background_health_observation(Some(&job), Some(state), true, 200).unwrap();
        let recovery = observation["recovery"].as_str().unwrap();
        assert!(recovery.contains(expected), "{state}: {recovery}");
        assert!(!recovery.contains("greppy index"), "{state}: {recovery}");
        assert_eq!(observation["progress_stale"], true);
        assert_eq!(observation["process_identity_confirmed"], false);
    }
    // A writer without a journal still supplies useful ownership context.
    assert!(background_health_observation(None, Some("refreshing"), false, 200).is_some());
}

const STATUS_WORKER_ENV: &str = "GREPPY_INTERNAL_STATUS_WORKER";
const STATUS_PHASE_PREFIX: &str = "greppy-status-phase:";

fn status_diagnostic_phase(phase: &str) {
    if std::env::var_os(STATUS_WORKER_ENV).is_some() {
        eprintln!("{STATUS_PHASE_PREFIX}{phase}");
    }
}

#[cfg(unix)]
fn incomplete_status(root: &str, phase: &str, budget_ms: u64) -> serde_json::Value {
    serde_json::json!({
        "command": "index-status", "status": "unknown", "healthy": null,
        "root_path": root, "store_exists": null, "store_format": null,
        "store_bytes": null, "store_bytes_complete": false,
        "writer_active": null, "startup_active": null,
        "background_job": null, "background_state": null,
        "background_observation": null, "fresh": null, "freshness": null,
        "schema_current": null, "integrity_ok": null, "embedding_complete": null,
        "dirty_overlay": null, "store_cow": null,
        "diagnostics_complete": false, "diagnostic_phase": phase,
        "diagnostic_budget_ms": budget_ms,
        "message": "status diagnostic budget exhausted; health and freshness are unknown; retry status when capacity is available; no rebuild is implied",
    })
}

// A cancellable process boundary is required: a recursive filesystem walk,
// SQLite operation or Git child cannot be safely interrupted inside a thread.
// Only this invocation's fresh process group is terminated, never an indexer.
#[cfg(unix)]
fn bounded_index_status(json: bool, root: Option<&str>) -> Result<i32> {
    use std::io::Write;
    const BUDGET_MS: u64 = 5_000;
    let mut command = std::process::Command::new(
        std::env::current_exe().map_err(|e| Error::io("status executable", e))?,
    );
    command
        .args(std::env::args_os().skip(1))
        .env(STATUS_WORKER_ENV, "1");
    let StatusInspection {
        terminal,
        bytes,
        errors,
        phase,
    } = run_status_inspection(command, std::time::Duration::from_millis(BUDGET_MS))?;
    if let Some(status) = terminal {
        std::io::stdout()
            .write_all(&bytes)
            .map_err(|e| Error::io("write status output", e))?;
        std::io::stderr()
            .write_all(&errors)
            .map_err(|e| Error::io("write status error", e))?;
        return Ok(status.code().unwrap_or(EXIT_TEMPFAIL as i32));
    }
    let status = incomplete_status(root.unwrap_or("."), &phase, BUDGET_MS);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&status).map_err(|e| Error::Invalid(e.to_string()))?
        );
    } else {
        println!(
            "status: unknown\ndiagnostic_phase: {phase}\nmessage: {}",
            status["message"].as_str().unwrap()
        );
    }
    Ok(EXIT_TEMPFAIL as i32)
}

#[cfg(unix)]
struct StatusInspection {
    terminal: Option<std::process::ExitStatus>,
    bytes: Vec<u8>,
    errors: Vec<u8>,
    phase: String,
}

#[cfg(unix)]
fn run_status_inspection(
    mut command: std::process::Command,
    budget: std::time::Duration,
) -> Result<StatusInspection> {
    use std::io::{ErrorKind, Read};
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command
        .spawn()
        .map_err(|e| Error::io("spawn bounded status inspection", e))?;
    struct OwnedInspection(Option<std::process::Child>);
    impl Drop for OwnedInspection {
        fn drop(&mut self) {
            if let Some(child) = self.0.as_mut() {
                // The leader has NOT been reaped, so its PID/PGID cannot have
                // been reused by a foreign group, even if it already exited.
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                let _ = child.wait();
            }
        }
    }
    let mut owned = OwnedInspection(Some(child));
    let child = owned.0.as_mut().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    for fd in [stdout.as_raw_fd(), stderr.as_raw_fd()] {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
        {
            return Err(Error::io(
                "nonblocking status pipe",
                std::io::Error::last_os_error(),
            ));
        }
    }
    fn drain(reader: &mut impl Read, bytes: &mut Vec<u8>) -> std::io::Result<bool> {
        let mut chunk = [0u8; 8192];
        // A continuously writing descendant must not starve the deadline.
        for _ in 0..4 {
            match reader.read(&mut chunk) {
                Ok(0) => return Ok(true),
                Ok(count) => bytes.extend_from_slice(&chunk[..count]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }
    let start = std::time::Instant::now();
    let mut bytes = Vec::new();
    let mut diagnostic_bytes = Vec::new();
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    let terminal = loop {
        if start.elapsed() >= budget {
            break None;
        }
        if !stdout_eof {
            stdout_eof =
                drain(&mut stdout, &mut bytes).map_err(|e| Error::io("read status output", e))?;
        }
        if !stderr_eof {
            stderr_eof = drain(&mut stderr, &mut diagnostic_bytes)
                .map_err(|e| Error::io("read status diagnostics", e))?;
        }
        // Do not reap the group leader until BOTH pipes close. A descendant
        // retaining either pipe stays within this same inspection deadline.
        if stdout_eof && stderr_eof {
            if let Some(status) = owned
                .0
                .as_mut()
                .unwrap()
                .try_wait()
                .map_err(|e| Error::io("wait for status inspection", e))?
            {
                owned.0.take();
                break Some(status);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    drop(owned);
    // Pipes are nonblocking; no reader thread or post-exit drain can hang.
    let mut phase = String::from("startup");
    let mut errors = Vec::new();
    for line in diagnostic_bytes.split_inclusive(|byte| *byte == b'\n') {
        let text = String::from_utf8_lossy(line);
        if let Some(stage) = text.strip_prefix(STATUS_PHASE_PREFIX) {
            phase = stage.trim_end_matches('\n').to_owned();
        } else {
            errors.extend_from_slice(line);
        }
    }
    Ok(StatusInspection {
        terminal,
        bytes,
        errors,
        phase,
    })
}

// Advisory only: a large cache must not consume the readiness watchdog.
fn status_cache_bytes(
    path: &std::path::Path,
    budget: std::time::Duration,
    entry_cap: usize,
) -> Option<u64> {
    let start = std::time::Instant::now();
    let mut remaining = entry_cap;
    fn walk(
        path: &std::path::Path,
        start: std::time::Instant,
        budget: std::time::Duration,
        remaining: &mut usize,
    ) -> Option<u64> {
        if start.elapsed() >= budget || *remaining == 0 {
            return None;
        }
        *remaining -= 1;
        let metadata = std::fs::symlink_metadata(path).ok()?;
        if metadata.file_type().is_symlink() {
            return Some(0);
        }
        if metadata.is_file() {
            return Some(metadata.len());
        }
        let mut bytes = 0u64;
        for entry in std::fs::read_dir(path).ok()? {
            bytes = bytes.checked_add(walk(&entry.ok()?.path(), start, budget, remaining)?)?;
        }
        Some(bytes)
    }
    walk(path, start, budget, &mut remaining).filter(|_| start.elapsed() < budget)
}

#[cfg(unix)]
#[test]
fn status_watchdog_includes_descendant_pipe_drain_after_worker_exit() {
    let mut command = std::process::Command::new("/bin/sh");
    command.args(["-c", "/bin/sleep 30 & printf 'worker finished\\n'; printf 'greppy-status-phase:pipe_drain\\n' >&2"]);
    let start = std::time::Instant::now();
    let StatusInspection {
        terminal,
        bytes: output,
        errors,
        phase,
    } = run_status_inspection(command, std::time::Duration::from_millis(500)).unwrap();
    assert!(
        terminal.is_none(),
        "a retained pipe must exhaust the inspection budget"
    );
    assert_eq!(output, b"worker finished\n");
    assert!(errors.is_empty());
    assert_eq!(phase, "pipe_drain");
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
}

#[test]
fn status_cache_size_is_advisory_on_entry_or_time_exhaustion() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("bytes");
    std::fs::write(&file, b"1234567").unwrap();
    assert_eq!(
        status_cache_bytes(&file, std::time::Duration::from_secs(1), 1),
        Some(7)
    );
    assert_eq!(
        status_cache_bytes(directory.path(), std::time::Duration::from_secs(1), 1),
        None
    );
    assert_eq!(
        status_cache_bytes(&file, std::time::Duration::ZERO, 1),
        None
    );
}

/// Largest graph store `index status` still verifies with a full
/// `integrity_check`; larger stores rely on the check at publication.
const STATUS_FULL_INTEGRITY_MAX_BYTES: u64 = 256 * 1024 * 1024;

fn dispatch_index_health_with_detail(
    command: &str,
    json: bool,
    root: Option<&str>,
    embedding_args: EmbeddingCliArgs<'_>,
    detailed: bool,
) -> Result<i32> {
    #[cfg(unix)]
    if command == "index-status" && std::env::var_os(STATUS_WORKER_ENV).is_none() {
        return bounded_index_status(json, root);
    }
    status_diagnostic_phase("resolve_workspace");
    let effective_root = resolve_root(root)?;
    let project = workspace_locator::project_identity(&effective_root);
    let store_path = workspace_locator::store_path(&effective_root);
    let store_format = store_path
        .parent()
        .and_then(|parent| greppy_core::cache::read_store_manifest(parent).ok())
        .map(|manifest| manifest.format_version);
    // Advisory size accounting must not precede writer/progress observation.
    let mut store_bytes = serde_json::Value::Null;
    let mut store_bytes_complete = false;
    let background_job = read_background_job(&background_job_path(&effective_root));
    let effective_root_string = effective_root.to_string_lossy().into_owned();
    let writer_active = workspace_writer_active(Some(&effective_root_string));
    let spawn_active = background_job_spawn_active(&effective_root);
    let recorded_process_alive = background_job
        .as_ref()
        .and_then(|job| job.get("pid"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 0)
        .is_some_and(process_is_alive);
    let background_state = background_health_state(
        background_job.as_ref(),
        writer_active,
        spawn_active,
        recorded_process_alive,
    );
    let background_observation = background_health_observation(
        background_job.as_ref(),
        background_state,
        recorded_process_alive,
        unix_now_secs_cli(),
    );

    // `status` must never queue behind the writer it is meant to observe.
    // Opening the previous graph and running integrity/freshness checks can be
    // expensive while an atomic replacement is underway. Return the writer's
    // lightweight progress record before touching SQLite or walking Git.
    if writer_active {
        let writer_lock = greppy_freshness::lock_path_for(&store_path);
        let (heartbeat_age_seconds, progress_age_seconds) = background_job
            .as_ref()
            .map(|job| index_job_progress_ages(job, unix_now_secs_cli()))
            .unwrap_or((None, None));
        let phase = background_job
            .as_ref()
            .and_then(|job| job.get("state"))
            .and_then(serde_json::Value::as_str);
        let stall_threshold_seconds = progress_stall_threshold_seconds(phase);
        let progress_stalled = if phase == Some("counting_embeddings") {
            progress_age_seconds.map(|age| age >= stall_threshold_seconds)
        } else {
            Some(progress_age_seconds.is_some_and(|age| age >= stall_threshold_seconds))
        };
        let message = if phase == Some("counting_embeddings") && progress_stalled != Some(false) {
            format!(
                "candidate validation has no recent completed-work evidence (work_age_seconds={}, heartbeat_age_seconds={}); inspect the owning invocation and its logs; liveness alone does not prove work progress or deadlock; do not signal background_job.pid without separate ownership proof",
                progress_age_seconds.map(|age| age.to_string()).unwrap_or_else(|| "unknown".into()),
                heartbeat_age_seconds.map(|age| age.to_string()).unwrap_or_else(|| "unknown".into()),
            )
        } else if progress_stalled == Some(true) {
            let phase = phase.unwrap_or("unknown");
            format!(
                "index build has published no progress update for {}s (phase={phase}); it may be stalled; inspect the index invocation that owns writer_lock and its logs; background_job.pid is diagnostic only and must not be signaled without separate ownership proof; the OS lock releases when its actual owner exits",
                progress_age_seconds.unwrap_or(0)
            )
        } else if background_job.is_some() {
            "index build in progress; inspect background_job for phase/progress, wait for completion, then retry".into()
        } else {
            "index writer owns the OS lock but has not published detailed progress yet; phase=starting, retry `greppy index status --json` shortly; the lock is crash-safe and releases when its owning process exits".into()
        };
        let status = serde_json::json!({
            "command": command,
            "status": "indexing",
            "healthy": false,
            "store_exists": store_path.exists(),
            "writer_active": true,
            "startup_active": spawn_active,
            "root_path": effective_root,
            "store_path": store_path,
            "writer_lock": writer_lock,
            "store_format": store_format,
            "store_bytes": store_bytes,
            "store_bytes_complete": store_bytes_complete,
            "background_job": background_job,
            "background_state": "refreshing",
            "background_observation": background_observation,

            "progress_age_seconds": progress_age_seconds,
            "work_progress_age_seconds": progress_age_seconds,
            "heartbeat_age_seconds": heartbeat_age_seconds,
            "progress_stall_threshold_seconds": stall_threshold_seconds,
            "progress_stalled": progress_stalled,
            "fresh": false,
            "dirty_overlay": null,
            "inference": null,
            "message": message,
        });
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&index_health_output(status.clone(), detailed))
                    .map_err(|error| Error::Invalid(format!(
                        "serialize {command} JSON: {error}"
                    )))?
            );
        } else {
            println!("status: indexing");
            println!("root: {}", effective_root.display());
            println!("store: {}", store_path.display());
            if let Some(job) = status.get("background_job").filter(|job| !job.is_null()) {
                println!(
                    "progress: phase={} completed={}/{} unit={} eta_seconds={} workers={}",
                    job.get("state")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("starting"),
                    job.get("validation_completed_candidates")
                        .filter(|value| !value.is_null())
                        .or_else(|| job.get("completed_spans"))
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0),
                    job.get("validation_total_candidates")
                        .filter(|value| !value.is_null())
                        .or_else(|| job.get("total_spans"))
                        .and_then(serde_json::Value::as_u64)
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "unknown".into()),
                    job.get("progress_unit")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("items"),
                    job.get("eta_seconds")
                        .and_then(serde_json::Value::as_u64)
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "unknown".into()),
                    job.get("worker_count")
                        .and_then(serde_json::Value::as_u64)
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "unknown".into()),
                );
            } else {
                println!("progress: phase=starting (detailed progress not published yet)");
            }
            println!("message: index build in progress; wait for completion, then retry");
        }
        return Ok(EXIT_TEMPFAIL as i32);
    }
    status_diagnostic_phase("cache_size");
    let size = if command == "index-status" {
        store_path
            .parent()
            .and_then(|path| status_cache_bytes(path, std::time::Duration::from_millis(100), 512))
    } else {
        Some(
            store_path
                .parent()
                .map(cache_path_bytes)
                .unwrap_or_default(),
        )
    };
    store_bytes_complete = size.is_some();
    store_bytes = serde_json::json!(size);
    status_diagnostic_phase("git_status");
    // Doctor must not refresh `.git/index`. Index-status keeps the historical
    // git-status behaviour.
    let dirty_overlay = dirty_overlay_locking(&effective_root, command != "doctor")?;
    let inference = (command == "doctor")
        .then(inference_registry_status)
        .transpose()?;
    let inference_daemons = (command == "doctor").then(|| inference_daemon_status(embedding_args));
    let inference_diagnostics = inference.as_ref().map(|registry| {
        serde_json::json!({
            "registry": registry,
            "daemons": inference_daemons,
            "models": inference_model_status(embedding_args),
        })
    });

    if !store_path.exists() {
        let store_cow = crate::store_cow::diagnostics_without_store(&effective_root, &store_path);
        let status_label = "no_index";
        let message = "no active index; run greppy index first";
        let status = serde_json::json!({
            "command": command,
            "status": status_label,
            "healthy": false,
            "store_exists": false,
            "writer_active": false,
            "startup_active": spawn_active,
            "root_path": effective_root,
            "store_path": store_path,
            "store_format": store_format,
            "store_bytes": store_bytes,
            "store_bytes_complete": store_bytes_complete,
            "background_job": background_job,
            "background_state": background_state,
            "background_observation": background_observation,

            "embedding_complete": false,
            "project": project,
            "fresh": false,
            "freshness": null,
            "schema_current": false,
            "integrity_ok": false,
            "project_present": false,
            "incomplete_provider_count": null,
            "skip_counts_by_reason": [],
            "dirty_overlay": dirty_overlay.to_json(),
            "inference": inference_diagnostics,
            "store_cow": store_cow,
            "message": message,
        });
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&index_health_output(status.clone(), detailed))
                    .map_err(|e| Error::Invalid(format!("serialize {command} JSON: {e}")))?
            );
        } else {
            println!("status: {status_label}");
            println!("root: {}", effective_root.display());
            println!("store: {}", store_path.display());
            println!(
                "store_mode: {}",
                store_cow["mode"].as_str().unwrap_or("single")
            );
            if let Some(identity) = store_cow["base_identity"].as_str() {
                println!("base_identity: {identity}");
            }
            if let Some(reason) = store_cow["fallback_reason"].as_str() {
                println!("store_fallback: {reason}");
            }
            println!("message: run `greppy index {}` first", root.unwrap_or("."));
            if let Some(inference) = &inference {
                print_inference_registry(inference);
            }
            if let Some(daemons) = &inference_daemons {
                print_inference_daemons(daemons);
            }
            if let Some(diagnostic) = dirty_overlay.diagnostic {
                println!("dirty_overlay: {diagnostic}");
            }
            if dirty_overlay.git_available && !dirty_overlay.clean {
                println!(
                    "dirty_overlay: total={} staged={} unstaged={} untracked={} deleted={} renamed={} ignored={}",
                    dirty_overlay.total,
                    dirty_overlay.staged_count,
                    dirty_overlay.unstaged_count,
                    dirty_overlay.untracked_count,
                    dirty_overlay.deleted_count,
                    dirty_overlay.renamed_count,
                    dirty_overlay.ignored_count
                );
            }
        }
        return Ok(1);
    }

    status_diagnostic_phase("overlay_binding");
    let overlay = match crate::store_cow::overlay_spec(&effective_root) {
        Ok(overlay) => overlay,
        Err(issue) => {
            let store_cow =
                crate::store_cow::diagnostics_without_store(&effective_root, &store_path);
            let message = issue.to_string();
            let status = serde_json::json!({
                "command": command,
                "status": "unhealthy",
                "healthy": false,
                "store_exists": true,
                "writer_active": false,
                "startup_active": spawn_active,
                "root_path": effective_root,
                "store_path": store_path,
                "store_format": store_format,
                "store_bytes": store_bytes,
            "store_bytes_complete": store_bytes_complete,
                "background_job": background_job,
                "background_state": background_state,
            "background_observation": background_observation,

                "embedding_complete": false,
                "project": project,
                "fresh": false,
                "freshness": null,
                "schema_current": null,
                "integrity_ok": null,
                "project_present": null,
                "incomplete_provider_count": null,
                "skip_counts_by_reason": [],
                "dirty_overlay": dirty_overlay.to_json(),
                "inference": inference_diagnostics,
                "store_cow": store_cow,
                "message": message,
            });
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&index_health_output(status.clone(), detailed))
                        .map_err(|error| {
                            Error::Invalid(format!("serialize {command} JSON: {error}"))
                        })?
                );
            } else {
                println!("status: unhealthy");
                println!("root: {}", effective_root.display());
                println!("store: {}", store_path.display());
                println!("message: {message}");
            }
            return Ok(EXIT_TEMPFAIL as i32);
        }
    };
    status_diagnostic_phase("open_store");
    let store = match overlay {
        Some(overlay) => greppy_store::Store::open_overlay_read_only(
            &overlay.base_path,
            &store_path,
            &overlay.visibility,
        )?,
        None => {
            greppy_store::Store::open_with(&store_path, greppy_store::OpenOptions::read_only())?
        }
    };
    status_diagnostic_phase("base_verification");
    let store_cow = crate::store_cow::diagnostics(&effective_root, &store, &store_path);
    status_diagnostic_phase("graph_integrity");
    // A full integrity check is O(store size): 6 s warm / 47 s cold on a
    // 2.1 GiB store (quarkus, 257k nodes), so status on large repos always ran
    // out of budget and answered "unknown". Every published snapshot passed
    // integrity_check before publication; status trusts that above the
    // threshold and doctor keeps the full check.
    let full_integrity = command == "doctor"
        || std::fs::metadata(&store_path)
            .map(|meta| meta.len() <= STATUS_FULL_INTEGRITY_MAX_BYTES)
            .unwrap_or(true);
    let diag = store.diagnostics_with_integrity(full_integrity)?;
    status_diagnostic_phase("source_freshness");
    let mut freshness = nav_freshness_json(&store, root, &project);
    if command == "doctor" {
        // Same metadata refresh the query path uses: a copied repo can carry an
        // index signature that drifted with zero stale files. That is fresh.
        if let Some(refreshed) =
            super::freshness::try_refresh_metadata_only_fingerprint(root, &freshness)
        {
            freshness = refreshed;
        }
    }
    status_diagnostic_phase("embedding_completion");
    let fresh = freshness
        .get("fresh")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let project_diag = diag.projects.iter().find(|p| p.project.name == project);
    let workspace = diag
        .workspace_states
        .iter()
        .find(|w| w.root_path == effective_root.to_string_lossy());
    let project_present = project_diag.is_some();
    let incomplete_provider_count = project_diag
        .map(|p| p.incomplete_provider_count)
        .unwrap_or(0);
    let provider_states = project_diag
        .map(|p| p.provider_states.clone())
        .unwrap_or_default();
    let provider_failure_count = provider_states
        .iter()
        .filter(|provider| provider.status != "unsupported")
        .map(|provider| provider.files_failed.max(0) as u64)
        .sum::<u64>();
    let skip_counts = project_diag
        .map(|p| {
            p.skip_counts_by_reason
                .iter()
                .map(|s| {
                    serde_json::json!({
                        "reason": s.reason,
                        "count": s.count,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let stats = project_diag.map(|p| {
        serde_json::json!({
            "files": p.stats.file_count,
            "nodes": p.stats.total_nodes,
            "edges": p.stats.total_edges,
        })
    });
    let graph_generation = workspace.map(|w| w.graph_generation);
    let current_embedding_rows = graph_generation
        .and_then(|generation| {
            store
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM vector_embeddings WHERE project = ?1 AND graph_generation = ?2",
                    (&project, generation as i64),
                    |row| row.get::<_, i64>(0),
                )
                .ok()
        })
        .unwrap_or(0);
    // Health polling only needs the configured identity. Resolving inference
    // assets here extracts and hashes the entire embedded model on first use.
    let configured_embedding_model = if test_inference_skipped() {
        None
    } else {
        embedding_config_for_daemon_probe(embedding_args)
            .ok()
            .flatten()
    };
    // An empty folder has nothing to embed. Its index is complete, not broken;
    // files the index should have seen are reported by the coverage check.
    let nothing_to_embed = project_diag.is_some_and(|p| p.stats.file_count == 0);
    let embedding_complete = graph_generation.is_some_and(|generation| {
        if nothing_to_embed {
            return true;
        }
        let Some(model) = configured_embedding_model.as_ref() else {
            return false;
        };
        let key = embedding_complete_key(&project);
        store
            .conn()
            .query_row(
                "SELECT value FROM schema_meta WHERE key = ?1",
                [&key],
                |row| row.get::<_, String>(0),
            )
            .ok()
            == Some(format!("{generation}|{}", model.model_id))
    });
    // Robustness (problem dossier, systemic lesson 1&2): silent
    // under-indexing must be VISIBLE. Two independent-oracle checks:
    //   * coverage: compare the store's indexed file count against
    //     `git ls-files` — a discovery bug (out-of-root gitignore leak,
    //     O9-class) shows up as a tiny fraction of the tracked files.
    //   * vectors: a configured embedding model with zero stored vectors
    //     means every semantic query silently degrades to lexical.
    let git_tracked = git_tracked_file_counts(&effective_root);
    let coverage_warning = published_coverage_warning(
        project_diag.map(|p| p.stats.file_count as u64),
        graph_generation,
        git_tracked,
    );
    let vectors_missing_with_model = !nothing_to_embed
        && configured_embedding_model.is_some()
        && store
            .vector_model_ids(&project)
            .map(|v| v.is_empty())
            .unwrap_or(false);
    // Debug/CI fixtures that explicitly bypass inference still validate the
    // graph, freshness and provider state without requiring physical GPUs.
    // Production builds make test_inference_skipped() unconditionally false.
    let inference_healthy = test_inference_skipped()
        || inference
            .as_ref()
            .is_none_or(greppy_embed_native::InferenceBackendRegistry::is_satisfied);
    let embedding_healthy = embedding_complete || test_inference_skipped();
    let healthy = diag.schema_current
        && diag.integrity_ok
        && project_present
        && fresh
        && freshness
            .get("metadata_refresh_pending")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
        && embedding_healthy
        && provider_failure_count == 0
        && coverage_warning.is_none()
        && inference_healthy
        && background_state != Some("refreshing");
    let status_label = if healthy { "ok" } else { "unhealthy" };
    let js_ts_usage_repair_skips = js_ts_usage_repair_skip_diagnostic(&store);

    if json {
        let git_tracked_total = git_tracked.map(|counts| counts.total);
        let mut value = serde_json::json!({
            "command": command,
            "status": status_label,
            "healthy": healthy,
            "store_exists": true,
            "writer_active": false,
            "startup_active": spawn_active,
            "root_path": effective_root,
            "store_path": store_path,
            "store_format": store_format,
            "store_bytes": store_bytes,
            "store_bytes_complete": store_bytes_complete,
            "background_job": background_job,
            "background_state": background_state,
            "background_observation": background_observation,

            "embedding_complete": embedding_complete,
            "current_embedding_rows": current_embedding_rows,
            "project": project,
            "fresh": fresh,
            "freshness": freshness,
            "schema_version": diag.schema_version,
            "expected_schema_version": diag.expected_schema_version,
            "schema_current": diag.schema_current,
            "integrity_ok": diag.integrity_ok,
            "integrity_check": if full_integrity { "full" } else { "verified_at_publication" },
            "integrity_messages": diag.integrity_messages,
            "project_present": project_present,
            "graph_generation": graph_generation,
            "stats": stats,
            "incomplete_provider_count": incomplete_provider_count,
            "provider_failure_count": provider_failure_count,
            "providers": provider_states,
            "skip_counts_by_reason": skip_counts,
            "git_tracked_files": git_tracked_total,
            "coverage_warning": coverage_warning,
            "vectors_missing_with_model": vectors_missing_with_model,
            "inference_healthy": inference_healthy,
            "dirty_overlay": dirty_overlay.to_json(),
            "store_cow": store_cow,
            "inference": inference_diagnostics,
            "js_ts_usage_repair_skips": js_ts_usage_repair_skips,
        });
        // Keep supplementary scope evidence outside the large json! expansion.
        value["git_skip_worktree_files"] =
            serde_json::json!(git_tracked.map(|counts| counts.skip_worktree));
        value["git_tracked_non_skip_worktree_files"] =
            serde_json::json!(git_tracked.map(GitTrackedFiles::non_skip_worktree));
        println!(
            "{}",
            serde_json::to_string_pretty(&index_health_output(value, detailed))
                .map_err(|e| Error::Invalid(format!("serialize {command} JSON: {e}")))?
        );
    } else {
        println!("status: {status_label}");
        if let Some(count) = js_ts_usage_repair_skips
            .get("count")
            .and_then(serde_json::Value::as_u64)
            .filter(|count| *count > 0)
        {
            println!("js_ts_usage_repair_skips: {count}");
        }
        if let Some(w) = &coverage_warning {
            println!("coverage_warning: {w}");
        }
        if vectors_missing_with_model {
            println!(
                "vectors: none stored though an embedding model is configured \
                 — `greppy search` will build them on first use, or run \
                 `greppy index` now"
            );
        }
        println!("root: {}", effective_root.display());
        println!("store: {}", store_path.display());
        println!("store_format: {}", store_format.unwrap_or(0));
        println!("store_bytes: {store_bytes}");
        println!(
            "store_mode: {}",
            store_cow["mode"].as_str().unwrap_or("single")
        );
        if let Some(identity) = store_cow["base_identity"].as_str() {
            println!("base_identity: {identity}");
        }
        if let Some(reason) = store_cow["fallback_reason"].as_str() {
            println!("store_fallback: {reason}");
        }
        println!("embedding_complete: {embedding_complete}");
        if let Some(inference) = &inference {
            print_inference_registry(inference);
        }
        if let Some(daemons) = &inference_daemons {
            print_inference_daemons(daemons);
        }
        if let Some(state) = background_state {
            println!("background_job: {state}");
        }
        println!("project: {project}");
        println!(
            "schema: {}/{} {}",
            diag.schema_version,
            diag.expected_schema_version,
            if diag.schema_current {
                "current"
            } else {
                "stale"
            }
        );
        println!(
            "integrity: {}",
            if diag.integrity_ok { "ok" } else { "failed" }
        );
        println!(
            "freshness: {}",
            if fresh {
                "fresh".to_string()
            } else {
                stale_freshness_reason(&freshness)
            }
        );
        if let Some(generation) = graph_generation {
            println!("generation: {generation}");
        }
        if let Some(project_diag) = project_diag {
            println!(
                "stats: files={} nodes={} edges={}",
                project_diag.stats.file_count,
                project_diag.stats.total_nodes,
                project_diag.stats.total_edges
            );
            println!("incomplete_providers: {incomplete_provider_count}");
            println!("provider_file_failures: {provider_failure_count}");
            for skip in &project_diag.skip_counts_by_reason {
                println!("skipped {} {}", skip.reason, skip.count);
            }
        } else {
            println!("project_present: false");
        }
        if let Some(diagnostic) = dirty_overlay.diagnostic {
            println!("dirty_overlay: {diagnostic}");
        }
        if dirty_overlay.git_available && !dirty_overlay.clean {
            println!(
                "dirty_overlay: total={} staged={} unstaged={} untracked={} deleted={} renamed={} ignored={}",
                dirty_overlay.total,
                dirty_overlay.staged_count,
                dirty_overlay.unstaged_count,
                dirty_overlay.untracked_count,
                dirty_overlay.deleted_count,
                dirty_overlay.renamed_count,
                dirty_overlay.ignored_count
            );
        }
    }

    Ok(if healthy { 0 } else { EXIT_IO as i32 })
}

/// Run the indexer against `path` (default: current directory).
/// Warm the worktree `greppy -p` will use, instead of this checkout.
///
/// The built-in agent uses an isolated workspace, accelerated by a healthy
/// provider when available. This command warms that same backend without
/// registering a native Git worktree; the shared immutable index Base remains
/// reusable by later runs while this temporary workspace is removed afterwards.
pub(crate) fn dispatch_index_agent_worktree(
    path: Option<&str>,
    root: Option<&str>,
    embedding_args: EmbeddingCliArgs<'_>,
) -> Result<i32> {
    let repo = resolve_root(root.or(path))?;
    let workspace = greppy_agent::workspace::AgentWorkspace::create(&repo, &index_warm_run_id())
        .map_err(|error| {
            Error::Invalid(format!("no agent worktree for {}: {error}", repo.display()))
        })?;
    let worktree_path = workspace.worktree_path().to_path_buf();
    let worktree = worktree_path.to_string_lossy().into_owned();
    if !cli_json_output() {
        println!("agent worktree: {worktree}");
    }
    let agent_data = workspace.agent_data_root();
    std::fs::create_dir_all(&agent_data).map_err(|error| {
        Error::Invalid(format!(
            "no agent data root at {}: {error}",
            agent_data.display()
        ))
    })?;
    let restore_project = std::env::var_os(greppy_core::PROJECT_IDENTITY_ENV);
    std::env::remove_var(greppy_core::PROJECT_IDENTITY_ENV);
    let logical_project = greppy_core::project_identity(&repo);
    std::env::set_var(greppy_core::PROJECT_IDENTITY_ENV, logical_project);
    let shared_data_root = greppy_core::cache::data_root();
    let cow_env = [
        crate::store_cow::ENV_MODE,
        crate::store_cow::ENV_BASE_PATH,
        crate::store_cow::ENV_BASE_COMMIT,
        crate::store_cow::ENV_BASE_REUSED,
        crate::store_cow::ENV_FALLBACK_REASON,
    ]
    .map(|name| (name, std::env::var_os(name)));
    let prepared_base = match crate::store_cow::prepare_base_store(
        &workspace,
        &shared_data_root,
        embedding_args,
        false,
        None,
        None,
    ) {
        Ok(prepared) => {
            if !cli_json_output() {
                println!(
                    "store mode: overlay (Base {}, {})",
                    &prepared.identity_hash[..12],
                    if prepared.reused {
                        "reused"
                    } else {
                        "published"
                    }
                );
            }
            Some(prepared)
        }
        Err(error) => {
            match restore_project {
                Some(previous) => std::env::set_var(greppy_core::PROJECT_IDENTITY_ENV, previous),
                None => std::env::remove_var(greppy_core::PROJECT_IDENTITY_ENV),
            }
            for (name, value) in cow_env {
                match value {
                    Some(previous) => std::env::set_var(name, previous),
                    None => std::env::remove_var(name),
                }
            }
            let cleanup = workspace.cleanup();
            let cleanup_detail = cleanup
                .err()
                .map(|cleanup_error| format!("; workspace cleanup also failed: {cleanup_error}"))
                .unwrap_or_default();
            return Err(Error::Invalid(format!(
                "agent Base prewarm failed closed: {error}{cleanup_detail}"
            )));
        }
    };
    // The agent does not read the operator's data root: `greppy -p` runs with
    // GREPPY_STORE_DIR pointed at an isolated tree beside the worktree, and the
    // sandbox grants only that tree. Warming under the operator's root writes a
    // store the measured run never opens — same workspace key, different data
    // root, so the index is formally warm and practically cold. Point at the
    // agent's root here, exactly as agent.rs does before it runs.
    let restore = [
        "GREPPY_STORE_DIR",
        greppy_core::cache::ENV_SHARED_INFERENCE_ROOT,
    ]
    .map(|name| (name, std::env::var_os(name)));
    std::env::set_var(
        greppy_core::cache::ENV_SHARED_INFERENCE_ROOT,
        greppy_core::cache::shared_inference_root(),
    );
    std::env::set_var("GREPPY_STORE_DIR", &agent_data);
    if let Some(prepared) = &prepared_base {
        crate::store_cow::configure_overlay_environment(prepared, workspace.base_commit());
    }
    // Walk AND key the store by the worktree, so the identity matches the one
    // the agent resolves; keying by the checkout would warm a third workspace.
    let outcome = dispatch_index(Some(&worktree), Some(&worktree), embedding_args);
    for (name, value) in restore {
        match value {
            Some(previous) => std::env::set_var(name, previous),
            None => std::env::remove_var(name),
        }
    }
    match restore_project {
        Some(previous) => std::env::set_var(greppy_core::PROJECT_IDENTITY_ENV, previous),
        None => std::env::remove_var(greppy_core::PROJECT_IDENTITY_ENV),
    }
    for (name, value) in cow_env {
        match value {
            Some(previous) => std::env::set_var(name, previous),
            None => std::env::remove_var(name),
        }
    }
    let cleanup = workspace.cleanup().map_err(|error| {
        Error::Invalid(format!(
            "failed to remove portable index-warm workspace: {error}"
        ))
    });
    match outcome {
        Err(error) => Err(error),
        Ok(code) => cleanup.map(|()| code),
    }
}

fn index_embeddings_settled(
    store: &greppy_store::Store,
    root: &std::path::Path,
    project: &str,
    embedding_config: Option<&EmbeddingModelConfig>,
) -> bool {
    // No embedding configuration means inference is skipped (CI) or this index
    // is structural-only. The published graph is the complete result.
    let Some(cfg) = embedding_config else {
        return true;
    };
    let Ok(states) = store.list_workspace_states() else {
        return false;
    };
    let Some(state) = states.into_iter().find(|state| {
        let stored = std::path::Path::new(&state.root_path);
        stored == root
            || stored.canonicalize().ok().as_deref() == root.canonicalize().ok().as_deref()
    }) else {
        return false;
    };
    state.graph_generation > 0
        && embedding_generation_complete(store, project, state.graph_generation, &cfg.model_id)
}

fn finish_index_already_current(background_job: &mut BackgroundJobGuard, files: usize) {
    background_job.complete();
    println!("index already current ({files} files)");
}

fn index_inventory_count(report: &greppy_freshness::FileFreshnessReport, fallback: usize) -> usize {
    report.total_inventory.unwrap_or(fallback)
}

/// After the index lock, skip the snapshot when the active store is already
/// fresh and its embeddings are complete. Metadata-only git fingerprint drift
/// is refreshed in place. A read-only open keeps `graph.db` mtime unchanged.
fn try_skip_current_plain_index(
    store_path: &std::path::Path,
    target: &std::path::Path,
    project: &str,
    index_options: &greppy_indexer::IndexOptions,
    embedding_config: Option<&EmbeddingModelConfig>,
    background_job: &mut BackgroundJobGuard,
) -> Result<Option<i32>> {
    if !store_path.is_file() {
        return Ok(None);
    }
    let store =
        match greppy_store::Store::open_with(store_path, greppy_store::OpenOptions::read_only()) {
            Ok(store) => store,
            Err(_) => return Ok(None),
        };
    let fallback = store
        .file_count(project)
        .ok()
        .and_then(|count| usize::try_from(count).ok())
        .unwrap_or(0);
    // Any doubt (unreadable or corrupt store, failed check) takes the normal
    // index path, which repairs what it finds.
    let Ok(report) = greppy_freshness::check_files_report_with_overrides(
        &store,
        target,
        project,
        std::time::Duration::from_secs(30),
        &index_options.discover_overrides,
    ) else {
        return Ok(None);
    };
    let files = index_inventory_count(&report, fallback);
    let settled = index_embeddings_settled(&store, target, project, embedding_config);
    if matches!(
        report.state.outcome,
        greppy_freshness::FreshnessOutcome::Fresh
    ) && settled
    {
        drop(store);
        finish_index_already_current(background_job, files);
        return Ok(Some(0));
    }
    Ok(None)
}

pub(crate) fn dispatch_index(
    path: Option<&str>,
    root: Option<&str>,
    embedding_args: EmbeddingCliArgs<'_>,
) -> Result<i32> {
    // A refresh started through the refresh lane holds one of the host's
    // refresh slots until it exits. With none free it has not started any
    // index work: the launching query reports the deferral.
    let _refresh_slot = if std::env::var_os(crate::index_admission::ENV_REFRESH_LANE).is_some() {
        match crate::index_admission::acquire_refresh_slot() {
            Ok(None) => {
                eprintln!(
                    "Capacity gate: all {} greppy refresh slots on this host are in use.",
                    crate::index_admission::refresh_slots()
                );
                return Ok(EXIT_TEMPFAIL as i32);
            }
            Ok(slot) => slot,
            // A host without a usable lock directory still refreshes.
            Err(_) => None,
        }
    } else {
        None
    };
    let mut background_job = BackgroundJobGuard::from_env();
    let result = dispatch_index_with_progress(path, root, embedding_args, &mut background_job);
    if let Err(error) = &result {
        if !background_job.complete {
            background_job.fail(error);
        }
    }
    result
}

/// The directory `greppy index [PATH] [--root ROOT]` walks and the
/// repository root its store is keyed under, both canonical and absolute.
pub(crate) fn index_target_and_root(
    path: Option<&str>,
    root: Option<&str>,
) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
    let target = match path {
        Some(p) => absolutize_path(std::path::Path::new(p)),
        None => std::env::current_dir()
            .map_err(|e| Error::io("read current_dir for `grep index` default", e))?,
    };
    // RV-006 / RV-011: the store path and project identity are keyed on
    // the *resolved* repo root, not on the (possibly sub-directory) index
    // target. When `--root` is given we honour it; otherwise we walk up
    // from `target` to the repo marker. This guarantees `greppy index
    // <subdir>` and a later `greppy search-code` from anywhere in the
    // same repo open the same store and use the same project name.
    let effective_root = match root {
        Some(r) => {
            let explicit = absolutize_path(std::path::Path::new(r));
            workspace_locator::resolve_workspace_root(&explicit)
        }
        None => find_repo_root(&target),
    };
    Ok((target, effective_root))
}

fn dispatch_index_with_progress(
    path: Option<&str>,
    root: Option<&str>,
    embedding_args: EmbeddingCliArgs<'_>,
    background_job: &mut BackgroundJobGuard,
) -> Result<i32> {
    // RV-006: `--root` overrides the indexed target. When both are
    // given we still walk `path` (the user's workspace) but key the
    // store under the canonical `root` so the indexer and the
    // query commands share one project identity (RV-011).
    // Defect D9: normalize BOTH paths to canonical absolute form up
    // front. `greppy index .` used to record whatever the walker
    // derived from the relative target (falling back to `.` in a
    // marker-less directory), while later queries looked the workspace
    // up under an absolute root — the index existed but every lookup
    // failed. Canonical-absolute at the boundary keeps one spelling
    // everywhere.
    let (target, effective_root) = index_target_and_root(path, root)?;
    // A linked worktree root is identified by its `.git` file, not by the
    // spelling of its absolute path. Windows can expose the same mounted
    // directory once as a verbatim long path and once through an 8.3 alias;
    // comparing those strings rejects the repository root as if it were a
    // partial subdirectory. A real subdirectory has no `.git` marker of its
    // own and is still rejected here.
    if workspace_locator::primary_checkout(&effective_root).is_some()
        && !target.join(".git").is_file()
    {
        return Err(Error::Invalid(format!(
            "linked-worktree CoW indexing requires the repository root; run `greppy index --root {}` instead of indexing only {}",
            effective_root.display(),
            target.display()
        )));
    }
    // Before the project name is read: a first index that starts from another
    // clone's index adopts that clone's project name.
    let sibling_seed = crate::sibling_seed::for_first_index(&effective_root);
    if std::env::var_os(crate::index_admission::ENV_REFRESH_LANE).is_some()
        && sibling_seed.is_none()
        && !crate::sibling_seed::has_published_graph(
            &workspace_locator::store_path(&effective_root),
            &effective_root,
        )
    {
        // The launcher saw a sibling index that is gone now. A first index
        // from the sources is a heavy job and belongs under the host gate.
        eprintln!(
            "Capacity gate: no index of another clone is left to start from; the first index of {} needs the host gate.",
            effective_root.display()
        );
        return Ok(EXIT_TEMPFAIL as i32);
    }
    let project = workspace_locator::project_identity(&effective_root);
    let index_options = greppy_indexer::IndexOptions {
        discover_overrides: discover_overrides_from_env()?,
        only_paths: None,
    };
    // Open the on-disk store under the workspace locator's path
    // never at `<root>/.greppy/graph.db` (which would
    // pollute `grep -R .`). The versioned platform data directory is used on
    // Linux/macOS and can be overridden via `GREPPY_STORE_DIR`.
    let store_path = ensured_workspace_store_path(&effective_root)?;
    let _lifecycle = greppy_core::cache::acquire_workspace_lifecycle(
        &effective_root,
        greppy_core::cache::LockMode::Shared,
        false,
    )
    .map_err(|error| Error::io("acquire index lifecycle lease", error))?
    .ok_or_else(|| Error::Lock("blocking lifecycle lease returned no guard".into()))?;
    // Acquire the crash-safe
    // advisory lock BEFORE opening/migrating the store. Opening first lets a
    // concurrent indexer hit a SQLite busy error inside Store::open and exit
    // EXIT_IO (73) silently, instead of the documented EX_TEMPFAIL (75) with a
    // diagnostic on contention. Concurrent indexers on the same path get
    // `LockError::Held`; a crashed prior holder is released by the OS. The
    // guard must outlive the complete snapshot build + publish operation.
    let _lock = match greppy_freshness::try_acquire(&store_path) {
        Ok(lock) => Some(lock),
        Err(greppy_freshness::LockError::Held { .. }) => {
            // Contention is a status, not a dead end: another process is
            // already building the very index this call wanted. Saying only
            // that it is "running" left the caller with nothing to do next --
            // and this fires exactly when a stale-index answer has just told
            // them to run `greppy index`, so the two messages together used to
            // form a loop with no exit.
            eprintln!(
                "grep: another indexer is already building the index for {} — \
                 wait for it to finish, then retry; `greppy index status --json` \
                 reports its progress",
                store_path.display()
            );
            // Nobody reads that line of a background job, only its record.
            background_job.fail(&Error::Lock(
                "another process is building this index; ask again when it is done".into(),
            ));
            return Ok(EXIT_TEMPFAIL as i32);
        }
        Err(greppy_freshness::LockError::Io { context, source }) => {
            return Err(Error::io(context, source));
        }
    };
    // Claim the portable workspace ownership lock before resolving or
    // materializing inference assets. Background launchers use this lock for
    // their startup handshake and attached-query liveness; doing slow model
    // setup first leaves a PID-only ownership gap.
    // A graph-only command must not wait for model resolution or inference on
    // a cold workspace. Publish the complete structural snapshot first; a
    // later semantic command uses the normal background embedding path for
    // this generation. Explicit `greppy index` keeps its existing policy.
    let embedding_config = if crate::index_builds_graph_only() {
        None
    } else {
        #[cfg(debug_assertions)]
        if std::env::var_os("GREPPY_TEST_FORBID_INDEX_INFERENCE").is_some() {
            return Err(Error::Invalid(
                "structural recovery attempted inference configuration".into(),
            ));
        }
        embedding_config_for_index(embedding_args)?
    };
    let embedding_job =
        std::env::var("GREPPY_BACKGROUND_KIND").ok().as_deref() == Some("embedding");
    let had_overlay_binding = embedding_job
        && crate::store_cow::overlay_environment_for_recovery(&effective_root)?.is_some();
    // Both scoped and unscoped semantic queries can reuse a freshly published
    // standalone graph. Validate in the child after admission; the caller's
    // earlier freshness result cannot protect against intervening source edits.
    let standalone_embedding_reuse = embedding_job
        && !had_overlay_binding
        && validate_standalone_embedding_path(&store_path, &target, &project, &index_options)
            .is_ok();
    let _embedding_overlay = if embedding_job && !standalone_embedding_reuse {
        match crate::store_cow::prepare_auto_linked_worktree_overlay(
            &effective_root,
            &greppy_core::cache::data_root(),
            embedding_args,
            background_job.progress_path(),
        ) {
            Ok(overlay) => overlay,
            Err(error) => {
                // Preparing a linked Base can own a delegated child. Demand
                // cancellation closes that child's owner pipe and records the
                // terminal reason before this error returns; route it through
                // the guard so cancellation is not overwritten by Drop's
                // generic unsuccessful-publication failure.
                background_job.fail(&error);
                return Err(error);
            }
        }
    } else {
        None
    };
    let embedding_overlay = if had_overlay_binding {
        crate::store_cow::overlay_spec_live(&effective_root)?
    } else {
        None
    };
    let embedding_only = embedding_job
        && store_path.is_file()
        && (workspace_locator::primary_checkout(&effective_root).is_none()
            || embedding_overlay.is_some()
            || standalone_embedding_reuse);
    if embedding_only {
        let cfg = embedding_config.as_ref().ok_or_else(|| {
            Error::Invalid("background embedding job has no embedding configuration".into())
        })?;
        background_job.attach_foreground(background_job_path(&effective_root));
        match complete_embeddings_from_published_graph(
            &store_path,
            &target,
            &effective_root,
            &project,
            cfg,
            embedding_overlay.as_ref(),
            if background_job.has_progress_sink() {
                Some(&mut *background_job)
            } else {
                None
            },
        ) {
            Ok(EmbeddingBuildOutcome::Complete(_)) => {
                background_job.complete();
                return Ok(0);
            }
            Ok(EmbeddingBuildOutcome::Degraded { reason, .. }) => {
                background_job.degraded(&reason);
                return Ok(0);
            }
            Err(error) => {
                background_job.fail(&error);
                return Err(error);
            }
        }
    }
    let recovery = background_job.publication_boundary(
        || {
            recover_completed_index_snapshot(
                &store_path,
                &target,
                &effective_root,
                &project,
                &index_options,
            )
        },
        |recovery| recovery.published(),
    )?;
    if recovery.published() {
        background_job.publication_finished();
        let _ = remove_file_if_exists(&background_job_path(&effective_root));
        background_job.complete();
        println!(
            "recovered and published completed index snapshot {}",
            recovery.candidate.as_deref().unwrap_or("unknown")
        );
        return Ok(0);
    }
    if recovery.rejected() {
        eprintln!(
            "greppy: stale recovery candidate was not published ({}); rebuilding a fresh snapshot",
            recovery.reason.as_deref().unwrap_or("validation failed")
        );
    }
    // Freshness before any snapshot work, and before the foreground job is
    // attached, so a current index does not announce a build it will not do.
    // Only an explicit foreground `greppy index` may answer "already current":
    // a background index was started by a query that needs a publication.
    // An overlay error (e.g. a missing Base) must reach the rebuilding path
    // below, never abort `greppy index` here.
    if !background_job.is_background()
        && matches!(
            crate::store_cow::overlay_environment(&effective_root),
            Ok(None)
        )
    {
        if let Some(code) = try_skip_current_plain_index(
            &store_path,
            &target,
            &project,
            &index_options,
            embedding_config.as_ref(),
            background_job,
        )? {
            return Ok(code);
        }
    }
    background_job.attach_foreground(background_job_path(&effective_root));
    background_job.write_state("preparing_base", None);
    let _auto_linked_worktree_overlay = match crate::store_cow::prepare_auto_linked_worktree_overlay(
        &effective_root,
        &greppy_core::cache::data_root(),
        embedding_args,
        background_job.progress_path(),
    ) {
        Ok(overlay) => overlay,
        Err(error) => {
            background_job.fail(&error);
            return Err(error);
        }
    };
    background_job.write_state("indexing", None);
    if let Some(overlay) = crate::store_cow::overlay_spec_live(&effective_root)? {
        if background_job.is_foreground_owner() && !cli_json_output() {
            eprintln!(
                "greppy: index started for {} (phase=preparing_base, pid={}); progress: `greppy index status --json`",
                effective_root.display(),
                std::process::id()
            );
        }
        let result = index_overlay_snapshot(
            &store_path,
            &target,
            &project,
            &overlay,
            embedding_config.as_ref(),
            &index_options,
            true,
            if background_job.has_progress_sink() {
                Some(&mut *background_job)
            } else {
                None
            },
        );
        record_overlay_job_outcome(background_job, &result);
        return result.map(|_| 0);
    }
    // Holding the writer lock, build a fresh snapshot in a temp DB, validate
    // it, then publish it with one filesystem rename. The indexer crate still
    // supports in-place incremental updates for library tests; the CLI path is
    // the production publication boundary, so it must never expose a half-built
    // graph.db to query commands.
    if background_job.is_foreground_owner() && !cli_json_output() {
        eprintln!(
            "greppy: index started for {} (phase=preparing_base, pid={}); progress: `greppy index status --json`",
            effective_root.display(),
            std::process::id()
        );
    }
    let snapshot = match index_atomic_snapshot_from(
        &store_path,
        &target,
        &project,
        embedding_config.as_ref(),
        &index_options,
        // Embeddings are configured only when asked for (`--with-embeddings`
        // or a semantic query's job): they are built now, not left to a job
        // that outlives the command.
        false,
        if background_job.has_progress_sink() {
            Some(&mut *background_job)
        } else {
            None
        },
        sibling_seed,
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            background_job.fail(&error);
            return Err(error);
        }
    };
    background_job.publication_finished();
    let report = &snapshot.index;

    println!(
        "indexed {} files ({} unsupported, {} unreadable, {} oversize, {} file-limit, {} time-budget); {} nodes extracted; generation {} (project: {project})",
        report.files_indexed,
        report.files_unsupported_language,
        report.files_unreadable,
        report.files_oversize,
        report.files_skipped_by_file_limit,
        report.files_skipped_by_time_budget,
        report.nodes_extracted,
        report.graph_generation
    );
    if !report.is_clean()
        || report.files_skipped_by_file_limit > 0
        || report.files_skipped_by_time_budget > 0
    {
        return Ok(EXIT_IO as i32);
    }
    if snapshot.changed_meanwhile {
        eprintln!("greppy index: files changed meanwhile; the next query refreshes them");
    }
    if let Some(embedding_report) = &snapshot.embeddings {
        println!(
            "embedded {} code spans ({} local-store reused, {} global-cache hits, {} inference misses, {} considered, {} non-definition skipped, {} missing-file, {} invalid-span, {} oversize, {} failed, {} stale pruned)",
            embedding_report.nodes_embedded,
            embedding_report.nodes_reused,
            embedding_report.global_cache_hits,
            embedding_report.global_cache_misses,
            embedding_report.nodes_considered,
            embedding_report.nodes_skipped_non_definition,
            embedding_report.nodes_skipped_missing_file,
            embedding_report.nodes_skipped_invalid_span,
            embedding_report.nodes_skipped_oversize,
            embedding_report.nodes_failed,
            embedding_report.stale_rows_pruned
        );
    }
    let discover_scope = index_options.discover_overrides.scope_key();
    if discover_scope != "default" {
        println!(
            "discover scope: {discover_scope} ({} / {})",
            ENV_DISCOVER_INCLUDE, ENV_DISCOVER_EXCLUDE
        );
    }
    retire_verified_legacy_store(&effective_root);
    match snapshot.embedding_degraded.as_deref() {
        // Degraded embeddings never cost the caller the published graph
        // snapshot: record the reason (background job record / stderr) and
        // let the background embed path finish the remaining vectors.
        Some(reason) => background_job.degraded(reason),
        None => background_job.complete(),
    }
    let embedding_deferred = snapshot.embedding_deferred;
    drop(_lock);
    drop(_lifecycle);
    if let Some(reason) = snapshot.embedding_degraded.as_deref() {
        // No immediate respawn: a broken backend would fail the same way
        // again. The next semantic query re-attempts through the existing
        // background-embed path and reuses every vector that DID embed.
        eprintln!(
            "greppy index: embedding generation degraded ({reason}); the graph index is published and complete; the next semantic query retries the remaining embeddings."
        );
    }
    if embedding_deferred {
        if let Some(cfg) = embedding_config.as_ref() {
            let effective_root_string = effective_root.to_string_lossy().into_owned();
            if spawn_background_embed(Some(&effective_root_string), cfg) {
                let progress =
                    embedding_progress_value(&effective_root, cfg, report.graph_generation);
                println!("{}", embedding_progress_text(&progress));
            } else {
                println!(
                    "search: semantic index is pending; the next `greppy search` will retry the background job."
                );
            }
        }
    }
    Ok(0)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OverlayIndexOutcome {
    Complete,
    Degraded(String),
}

pub(crate) fn record_overlay_job_outcome(
    background_job: &mut BackgroundJobGuard,
    result: &Result<OverlayIndexOutcome>,
) {
    if result.is_ok() {
        background_job.publication_finished();
    }
    match result {
        Ok(OverlayIndexOutcome::Complete) => background_job.complete(),
        Ok(OverlayIndexOutcome::Degraded(reason)) => background_job.degraded(reason),
        Err(error) => background_job.fail(error),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "atomic Base+Delta publication requires every identity, policy, and progress input explicitly"
)]
pub(crate) fn index_overlay_snapshot(
    active_path: &std::path::Path,
    target: &std::path::Path,
    project: &str,
    overlay: &crate::store_cow::OverlaySpec,
    embedding_config: Option<&EmbeddingModelConfig>,
    index_options: &greppy_indexer::IndexOptions,
    announce: bool,
    mut progress: Option<&mut BackgroundJobGuard>,
) -> Result<OverlayIndexOutcome> {
    cleanup_stale_snapshot_artifacts(active_path, false)?;
    let temp_path = unique_store_sibling(active_path, "delta-building");
    cleanup_sqlite_family(&temp_path)?;
    if overlay.visibility.changed_count() > 0 {
        seed_temp_store_from_active_if_usable(active_path, &temp_path)?;
    }
    {
        let mut delta = greppy_store::Store::open(&temp_path)?;
        if overlay.visibility.changed_count() == 0 && active_path.exists() {
            // A clean overlay starts with an empty private graph, but its
            // publication counter must continue from the active Delta. Without
            // this metadata, each repair/revert republishes generation one and
            // waiting queries cannot distinguish it from their old snapshot.
            let prior_states =
                greppy_store::Store::open_with(active_path, greppy_store::OpenOptions::read_only())
                    .and_then(|active| active.list_private_workspace_states())
                    .map_err(Error::from);
            match prior_states {
                Ok(states) => {
                    for state in states {
                        delta.upsert_workspace_state(&state)?;
                    }
                }
                Err(error) if active_snapshot_is_recoverable(&error) => {}
                Err(error) => return Err(error),
            }
        }
        // A Delta generation contains only paths that still differ from the
        // pinned Base. Exact reverts and removed untracked files therefore
        // discard their former private contributions before the next overlay
        // is constructed.
        for state in delta.list_file_states(project)? {
            if overlay.visibility.is_dirty_path(&state.rel_path) {
                continue;
            }
            delta.delete_nodes_for_file(project, &state.rel_path)?;
            delta.delete_raw_edges_for_file(project, &state.rel_path)?;
            delta.delete_file_content(project, &state.rel_path)?;
            delta.delete_vector_embeddings_for_file(project, &state.rel_path)?;
            delta.delete_index_skip(project, &state.rel_path)?;
            delta.delete_file_state(project, &state.rel_path)?;
        }
        // Resolved edge ids are layer-local and cheap to regenerate from the
        // source-owned raw edge union. Never carry a prior generation's
        // resolution across a changed logical namespace.
        delta
            .conn()
            .execute("DELETE FROM main.edges WHERE project = ?1", [project])
            .map_err(|error| Error::Store(format!("clear prior Delta edges: {error}")))?;
    }

    let mut store =
        greppy_store::Store::open_overlay(&overlay.base_path, &temp_path, &overlay.visibility)?;
    let mut overlay_options = index_options.clone();
    overlay_options.only_paths = Some(
        overlay
            .visibility
            .dirty_paths()
            .map(ToOwned::to_owned)
            .collect(),
    );
    let report = if let Some(job) = progress.as_deref_mut() {
        greppy_indexer::index_with_options_and_progress(
            &mut store,
            target,
            project,
            &overlay_options,
            &mut |update| job.indexing_progress(update),
        )
    } else {
        greppy_indexer::index_with_options(&mut store, target, project, &overlay_options)
    }?;
    greppy_indexer::rebuild_overlay_edges(&mut store, project)?;
    crate::store_cow::mark_rust_caller_edges_repaired(&store)?;
    if !greppy_indexer::rust_caller_edges_repaired(&store)?
        || !greppy_indexer::anyhow_factory_edges_repaired(&store)?
        || !greppy_indexer::direct_self_field_edges_repaired(&store)?
        || !greppy_indexer::js_ts_usages_repaired(&store)?
    {
        if let Some(job) = progress.as_deref_mut() {
            job.finalization_phase("repairing_graph");
            maybe_index_test_failpoint("before-rust-repair", &temp_path)?;
        }
        crate::store_cow::complete_visible_overlay_rust_repair(&mut store, target, project)?;
    }
    // The persisted Delta binding is authoritative when structural first use
    // deliberately skips Base preparation. In that path the command-scoped
    // environment has no pinned commit even though the existing overlay does.
    let base_commit = overlay.base_commit.as_str();
    crate::store_cow::persist_visibility(&store, &overlay.visibility, base_commit, project)?;
    crate::store_cow::persist_overlay_binding(&store, &overlay.base_path, base_commit, project)?;
    let embedding = if let Some(config) = embedding_config {
        Some(index_embeddings_into_temp_store(
            &mut store,
            target,
            project,
            config,
            report.graph_generation,
            active_path.parent().map(std::path::Path::to_path_buf),
            progress.as_deref_mut(),
        )?)
    } else {
        None
    };
    checkpoint_store(&store, &temp_path)?;
    drop(store);
    validate_overlay_snapshot_visibility(&temp_path, Some(overlay))?;
    maybe_index_test_failpoint("after-temp-before-publish", &temp_path)?;
    if let Some(job) = progress {
        job.publication_boundary(|| publish_store_snapshot(&temp_path, active_path), |_| true)?;
    } else {
        publish_store_snapshot(&temp_path, active_path)?;
    }
    cleanup_stale_snapshot_artifacts(active_path, false)?;
    crate::context_status::published(
        &workspace_locator::resolve_workspace_root(target),
        report.graph_generation,
        report.is_clean(),
        matches!(embedding.as_ref(), Some(EmbeddingBuildOutcome::Complete(_))),
    );

    if announce {
        println!(
            "indexed Delta generation {}: {} changed/deleted paths, {} private nodes (project: {project})",
            report.graph_generation,
            overlay.visibility.changed_count(),
            report.nodes_extracted,
        );
    }
    if let Some(EmbeddingBuildOutcome::Degraded { reason, .. }) = embedding {
        eprintln!("greppy: Delta embeddings degraded: {reason}");
        return Ok(OverlayIndexOutcome::Degraded(reason));
    }
    Ok(OverlayIndexOutcome::Complete)
}

pub(crate) fn index_atomic_snapshot(
    active_path: &std::path::Path,
    target: &std::path::Path,
    project: &str,
    embedding_config: Option<&EmbeddingModelConfig>,
    index_options: &greppy_indexer::IndexOptions,
    allow_deferred_embeddings: bool,
    background_job: Option<&mut BackgroundJobGuard>,
) -> Result<IndexSnapshotReport> {
    index_atomic_snapshot_from(
        active_path,
        target,
        project,
        embedding_config,
        index_options,
        allow_deferred_embeddings,
        background_job,
        None,
    )
}

/// [`index_atomic_snapshot`], with the index of another clone of the same
/// repository to start a first index from. `project` must already be that
/// clone's project name (`sibling_seed::for_first_index`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn index_atomic_snapshot_from(
    active_path: &std::path::Path,
    target: &std::path::Path,
    project: &str,
    embedding_config: Option<&EmbeddingModelConfig>,
    index_options: &greppy_indexer::IndexOptions,
    allow_deferred_embeddings: bool,
    mut background_job: Option<&mut BackgroundJobGuard>,
    sibling: Option<crate::sibling_seed::SiblingSeed>,
) -> Result<IndexSnapshotReport> {
    // A refresh is seeded from the active store without verifying it first:
    // the finished snapshot's own integrity check covers every seeded page.
    // Only when a seeded build fails is the active store verified, and a
    // corrupt one is then rebuilt from the sources (and quarantined when the
    // rebuilt snapshot is published).
    let mut seed = match sibling {
        Some(sibling) => SnapshotSeed::Sibling(sibling),
        None => SnapshotSeed::ActiveUnverified,
    };
    loop {
        match index_atomic_snapshot_attempt(
            active_path,
            target,
            project,
            embedding_config,
            index_options,
            allow_deferred_embeddings,
            background_job.as_deref_mut(),
            &seed,
        ) {
            Ok(report) => return Ok(report),
            Err(error)
                if seed == SnapshotSeed::ActiveUnverified
                    && active_snapshot_is_recoverable(&error)
                    && prepare_existing_active_store(active_path).is_err_and(|verification| {
                        active_snapshot_is_recoverable(&verification)
                    }) =>
            {
                seed = SnapshotSeed::None;
            }
            // A sibling's index that does not carry this checkout is no reason
            // to fail: build from the sources, unless this job was admitted
            // only as a refresh.
            Err(error)
                if matches!(seed, SnapshotSeed::Sibling(_))
                    && active_snapshot_is_recoverable(&error)
                    && std::env::var_os(crate::index_admission::ENV_REFRESH_LANE).is_none() =>
            {
                seed = SnapshotSeed::None;
            }
            Err(error) => return Err(error),
        }
    }
}

/// What an atomic snapshot build starts from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SnapshotSeed {
    /// A clone of the active store, taken without verifying it.
    ActiveUnverified,
    /// The published index of another clone of the same repository: this
    /// checkout has none yet.
    Sibling(crate::sibling_seed::SiblingSeed),
    /// Nothing: the store to start from failed verification.
    None,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn index_atomic_snapshot_attempt(
    active_path: &std::path::Path,
    target: &std::path::Path,
    project: &str,
    embedding_config: Option<&EmbeddingModelConfig>,
    index_options: &greppy_indexer::IndexOptions,
    allow_deferred_embeddings: bool,
    mut background_job: Option<&mut BackgroundJobGuard>,
    seed: &SnapshotSeed,
) -> Result<IndexSnapshotReport> {
    let step = std::time::Instant::now();
    cleanup_stale_snapshot_artifacts(active_path, true)?;
    let temp_path = unique_store_sibling(active_path, "next");
    cleanup_sqlite_family(&temp_path)?;
    greppy_core::profile::step("snapshot: clean stale artifacts", step);
    let step = std::time::Instant::now();
    // A store that cannot even be opened and checkpointed is no seed either.
    let seeded = match seed {
        SnapshotSeed::ActiveUnverified => {
            seed_temp_store_from_unverified_active(active_path, &temp_path)?
        }
        SnapshotSeed::Sibling(sibling) => {
            // The spelling the indexer will look its workspace row up by.
            let root = greppy_discover::detect_repo_root(target).map_err(|error| {
                Error::Invalid(format!("resolve {}: {error}", target.display()))
            })?;
            let seeded =
                crate::sibling_seed::seed_temp_store(sibling, &root, active_path, &temp_path)?;
            if !seeded && std::env::var_os(crate::index_admission::ENV_REFRESH_LANE).is_some() {
                return Err(Error::Store(format!(
                    "the index of {} could not be copied as a start; a first index from the sources needs the host gate, retry the command",
                    sibling.root.display()
                )));
            }
            // Without the sibling's index, start as any first index does;
            // that keeps what this checkout's store already holds.
            !seeded && seed_temp_store_from_unverified_active(active_path, &temp_path)?
        }
        SnapshotSeed::None => false,
    };
    greppy_core::profile::step("snapshot: seed the new store", step);
    let step = std::time::Instant::now();
    let replaced = if seeded {
        ReplacedStore::CoveredBySeededSnapshot
    } else {
        ReplacedStore::Verify
    };

    // No integrity check on open: the finished snapshot is checked below,
    // once, before it is published.
    let opened =
        greppy_store::Store::open_with(&temp_path, greppy_store::OpenOptions::query_writer());
    let mut temp_store = match opened {
        Ok(store) => store,
        Err(e) => {
            let _ = cleanup_sqlite_family(&temp_path);
            return Err(e.into());
        }
    };

    // The snapshot is checkpointed once when it is complete. SQLite's
    // default checkpoints (and fsyncs) every 1000 WAL pages, which a run of
    // many small transactions pays again and again.
    temp_store
        .conn()
        .execute_batch("PRAGMA wal_autocheckpoint = 65536;")
        .map_err(|error| Error::Store(format!("configure snapshot WAL: {error}")))?;
    temp_store.drop_redundant_indexes()?;
    greppy_core::profile::step("snapshot: open the seeded store", step);
    let step = std::time::Instant::now();
    let index_result = if let Some(job) = background_job.as_deref_mut() {
        greppy_indexer::index_with_options_and_progress(
            &mut temp_store,
            target,
            project,
            index_options,
            &mut |progress| job.indexing_progress(progress),
        )
    } else {
        greppy_indexer::index_with_options(&mut temp_store, target, project, index_options)
    };
    let report = match index_result {
        Ok(report) => report,
        Err(e) => {
            drop(temp_store);
            let _ = cleanup_sqlite_family(&temp_path);
            return Err(e);
        }
    };

    greppy_core::profile::step("snapshot: index", step);
    let step = std::time::Instant::now();
    if !report.is_clean()
        || report.files_skipped_by_file_limit > 0
        || report.files_skipped_by_time_budget > 0
    {
        drop(temp_store);
        cleanup_sqlite_family(&temp_path)?;
        return Ok(IndexSnapshotReport {
            index: report,
            embeddings: None,
            embedding_deferred: false,
            embedding_degraded: None,
            changed_meanwhile: false,
        });
    }

    let embedding_deferred = embedding_config.is_some_and(|cfg| {
        allow_deferred_embeddings
            && greppy_indexer::count_embedding_candidate_nodes(&temp_store, project)
                .is_ok_and(|count| should_defer_embedding(cfg, count))
    });
    let (embedding_report, embedding_degraded) =
        if let Some(cfg) = embedding_config.filter(|_| !embedding_deferred) {
            match index_embeddings_into_temp_store(
                &mut temp_store,
                target,
                project,
                cfg,
                report.graph_generation,
                active_path.parent().map(std::path::Path::to_path_buf),
                background_job.as_deref_mut(),
            ) {
                Ok(EmbeddingBuildOutcome::Complete(report)) => (Some(report), None),
                Ok(EmbeddingBuildOutcome::Degraded { report, reason }) => (report, Some(reason)),
                Err(e) => {
                    drop(temp_store);
                    let _ = cleanup_sqlite_family(&temp_path);
                    return Err(e);
                }
            }
        } else {
            (None, None)
        };

    if let Some(job) = background_job.as_deref_mut() {
        job.finalization_phase("checkpointing_wal");
    }
    drop(temp_store);
    checkpoint_store_path(&temp_path)?;
    greppy_core::profile::step("snapshot: embeddings and checkpoint", step);
    let step = std::time::Instant::now();

    if let Some(job) = background_job.as_deref_mut() {
        job.finalization_phase("checking_integrity");
    }
    let integrity_store =
        greppy_store::Store::open_with(&temp_path, greppy_store::OpenOptions::read_only())?;
    integrity_store.integrity_check().map_err(|e| {
        Error::Store(format!(
            "temp index integrity_check failed for {}: {e}",
            temp_path.display()
        ))
    })?;
    drop(integrity_store);
    greppy_core::profile::step("snapshot: integrity check", step);
    let step = std::time::Instant::now();

    if let Some(job) = background_job.as_deref_mut() {
        job.finalization_phase("syncing_snapshot");
    }
    cleanup_sqlite_sidecars(&temp_path)?;
    sync_file(&temp_path)?;
    sync_parent_dir(&temp_path)?;
    maybe_index_test_failpoint("after-temp-before-publish", &temp_path)?;
    greppy_core::profile::step("snapshot: sync", step);
    let step = std::time::Instant::now();

    if let Some(job) = background_job.as_deref_mut() {
        job.finalization_phase("verifying_freshness");
    }
    let verify_store =
        greppy_store::Store::open_with(&temp_path, greppy_store::OpenOptions::read_only())?;
    let verification = greppy_freshness::check_files_report_with_ttl(
        &verify_store,
        target,
        project,
        std::time::Duration::from_secs(300),
        &index_options.discover_overrides,
        std::time::Duration::ZERO,
    )?;
    drop(verify_store);
    // Files that changed while the snapshot was built do not make it wrong,
    // only behind: it records what it read of each file, so the next query
    // sees the difference and refreshes those files. Building again instead
    // never ends in a workspace that somebody is working in.
    let changed_meanwhile = match (&verification.state.outcome, &verification.changed_paths) {
        (greppy_freshness::FreshnessOutcome::Fresh, _) => false,
        (greppy_freshness::FreshnessOutcome::Stale { .. }, Some(_)) => true,
        (outcome, _) => {
            cleanup_sqlite_family(&temp_path)?;
            return Err(Error::Store(format!(
                "the finished index could not be compared with the files ({outcome:?}); it was not published"
            )));
        }
    };

    greppy_core::profile::step("snapshot: verify freshness", step);
    let step = std::time::Instant::now();
    if let Some(job) = background_job.as_deref_mut() {
        job.finalization_phase("publishing_snapshot");
    }
    if let Some(job) = background_job {
        job.publication_boundary(
            || publish_store_snapshot_replacing(&temp_path, active_path, replaced),
            |_| true,
        )?;
    } else {
        publish_store_snapshot_replacing(&temp_path, active_path, replaced)?;
    }
    greppy_core::profile::step("snapshot: publish", step);
    let step = std::time::Instant::now();
    cleanup_stale_snapshot_artifacts(active_path, true)?;
    greppy_core::profile::step("snapshot: clean artifacts after publish", step);
    crate::context_status::published(
        &workspace_locator::resolve_workspace_root(target),
        report.graph_generation,
        report.is_clean()
            && report.files_skipped_by_file_limit == 0
            && report.files_skipped_by_time_budget == 0,
        embedding_report.is_some() && embedding_degraded.is_none() && !embedding_deferred,
    );
    Ok(IndexSnapshotReport {
        index: report,
        embeddings: embedding_report,
        embedding_deferred,
        embedding_degraded,
        changed_meanwhile,
    })
}

fn validate_standalone_embedding_path(
    path: &std::path::Path,
    target: &std::path::Path,
    project: &str,
    options: &greppy_indexer::IndexOptions,
) -> Result<()> {
    let store = greppy_store::Store::open_with(path, greppy_store::OpenOptions::read_only())?;
    validate_standalone_embedding_store(&store, path, target, project, options)
}

fn validate_standalone_embedding_store(
    store: &greppy_store::Store,
    path: &std::path::Path,
    target: &std::path::Path,
    project: &str,
    options: &greppy_indexer::IndexOptions,
) -> Result<()> {
    validate_index_snapshot(store, path, target, project, options)?;
    // Preserve semantic search's coverage policy. Metadata mode keeps its
    // explicit partial-provider diagnostics; this shortcut does not certify
    // missing extraction as complete. Strict callers still refuse it.
    if provider_policy_blocks_query(&incomplete_provider_json(store, project)?)? {
        return Err(Error::Store(
            "standalone graph requires provider completion under strict coverage policy".into(),
        ));
    }
    Ok(())
}

fn complete_embeddings_from_published_graph(
    active_path: &std::path::Path,
    target: &std::path::Path,
    effective_root: &std::path::Path,
    project: &str,
    cfg: &EmbeddingModelConfig,
    overlay: Option<&crate::store_cow::OverlaySpec>,
    mut background_job: Option<&mut BackgroundJobGuard>,
) -> Result<EmbeddingBuildOutcome> {
    cleanup_stale_snapshot_artifacts(active_path, true)?;
    let temp_path = unique_store_sibling(active_path, "embedding-next");
    cleanup_sqlite_family(&temp_path)?;
    seed_temp_store_from_active_if_usable(active_path, &temp_path)?;
    let mut store = if let Some(overlay) = overlay {
        greppy_store::Store::open_overlay(&overlay.base_path, &temp_path, &overlay.visibility)?
    } else {
        greppy_store::Store::open(&temp_path)?
    };
    let standalone_options = greppy_indexer::IndexOptions {
        discover_overrides: discover_overrides_from_env()?,
        only_paths: None,
    };
    if overlay.is_none() {
        validate_standalone_embedding_store(
            &store,
            &temp_path,
            target,
            project,
            &standalone_options,
        )?;
    }
    let generation = store
        .get_workspace_state(effective_root.to_string_lossy().as_ref())?
        .ok_or_else(|| Error::Invalid("published graph has no workspace state".into()))?
        .graph_generation;
    let prefixes = background_embedding_path_prefixes()?;
    let outcome = index_embeddings_into_temp_store_scoped(
        &mut store,
        target,
        project,
        cfg,
        generation,
        background_job.as_deref_mut(),
        &prefixes,
    )?;
    let global_complete = embedding_generation_complete(&store, project, generation, &cfg.model_id);
    if let Some(job) = background_job.as_deref_mut() {
        job.finalization_phase("checkpointing_wal");
    }
    checkpoint_store(&store, &temp_path)?;
    drop(store);
    let integrity =
        greppy_store::Store::open_with(&temp_path, greppy_store::OpenOptions::read_only())?;
    if overlay.is_none() {
        // Recheck after inference: a writer lease cannot freeze source files.
        // A stale staged result must never replace the active graph.
        validate_standalone_embedding_store(
            &integrity,
            &temp_path,
            target,
            project,
            &standalone_options,
        )?;
    } else {
        integrity.integrity_check().map_err(|error| {
            Error::Store(format!(
                "embedding snapshot integrity_check failed for {}: {error}",
                temp_path.display()
            ))
        })?;
    }
    drop(integrity);
    validate_overlay_snapshot_visibility(&temp_path, overlay)?;
    cleanup_sqlite_sidecars(&temp_path)?;
    sync_file(&temp_path)?;
    sync_parent_dir(&temp_path)?;
    if let Some(job) = background_job.as_deref_mut() {
        job.finalization_phase("publishing_snapshot");
    }
    if let Some(job) = background_job {
        job.publication_boundary(|| publish_store_snapshot(&temp_path, active_path), |_| true)?;
    } else {
        publish_store_snapshot(&temp_path, active_path)?;
    }
    cleanup_stale_snapshot_artifacts(active_path, true)?;
    crate::context_status::semantic_published(
        effective_root,
        generation,
        // A completed scoped job publishes useful vectors, not global readiness.
        global_complete,
    );
    Ok(outcome)
}

fn validate_overlay_snapshot_visibility(
    snapshot: &std::path::Path,
    overlay: Option<&crate::store_cow::OverlaySpec>,
) -> Result<()> {
    if let Some(overlay) = overlay {
        let store = greppy_store::Store::open_overlay_read_only(
            &overlay.base_path,
            snapshot,
            &overlay.visibility,
        )?;
        let persisted =
            crate::store_cow::cached_visibility_from_connection(store.conn(), &overlay.base_commit)
                .ok_or_else(|| {
                    Error::Invalid(
                        "staged Store-CoW snapshot has no matching visibility manifest".into(),
                    )
                })??;
        if !persisted.dirty_paths().eq(overlay.visibility.dirty_paths())
            || !persisted
                .deleted_paths()
                .eq(overlay.visibility.deleted_paths())
        {
            return Err(Error::Invalid(
                "staged Store-CoW visibility differs from the intended publication".into(),
            ));
        }
        crate::store_cow::validate_overlay_delta_visibility(&store, &persisted)?;
    }
    Ok(())
}

pub(crate) fn index_embeddings_into_temp_store(
    store: &mut greppy_store::Store,
    target: &std::path::Path,
    project: &str,
    cfg: &EmbeddingModelConfig,
    graph_generation: u64,
    _tokenizer_cache_dir: Option<std::path::PathBuf>,
    background_job: Option<&mut BackgroundJobGuard>,
) -> Result<EmbeddingBuildOutcome> {
    index_embeddings_into_temp_store_scoped(
        store,
        target,
        project,
        cfg,
        graph_generation,
        background_job,
        &[],
    )
}

pub(crate) fn index_embeddings_into_temp_store_scoped(
    store: &mut greppy_store::Store,
    target: &std::path::Path,
    project: &str,
    cfg: &EmbeddingModelConfig,
    graph_generation: u64,
    background_job: Option<&mut BackgroundJobGuard>,
    prefixes: &[String],
) -> Result<EmbeddingBuildOutcome> {
    #[cfg(debug_assertions)]
    if std::env::var_os(ENV_TEST_EMBED_UNAVAILABLE).is_some() {
        return Ok(EmbeddingBuildOutcome::Degraded {
            report: None,
            reason: "test failpoint: embedding backend unavailable".into(),
        });
    }
    if test_embedding_completion_forced() {
        let key = if prefixes.is_empty() {
            embedding_complete_key(project)
        } else {
            embedding_scope_complete_key(project, prefixes)
        };
        store
            .conn()
            .execute(
                "INSERT INTO schema_meta(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                rusqlite::params![key, format!("{}|{}", graph_generation, cfg.model_id)],
            )
            .map_err(|error| {
                Error::Store(format!("record test embedding completeness: {error}"))
            })?;
        return Ok(EmbeddingBuildOutcome::Complete(
            greppy_indexer::EmbeddingIndexReport {
                nodes_considered: 0,
                nodes_embedded: 0,
                nodes_reused: 0,
                global_cache_hits: 0,
                global_cache_misses: 0,
                nodes_skipped_non_definition: 0,
                nodes_skipped_missing_file: 0,
                nodes_skipped_invalid_span: 0,
                nodes_skipped_oversize: 0,
                stale_rows_pruned: 0,
                nodes_failed: 0,
            },
        ));
    }
    let options = greppy_indexer::EmbeddingIndexOptions::for_generation(graph_generation);
    // A structural-only Base may have no meanings yet. A later global query
    // must catch up every visible node before writing a global stamp, while
    // a complete Base retains the inexpensive Delta-only path.
    let base_is_incomplete =
        store.is_overlay() && !base_embedding_generation_complete(store, project, &cfg.model_id);
    let include_incomplete_base = prefixes.is_empty() && base_is_incomplete;
    let visible_root_scope = [String::new()];
    let index_prefixes = if include_incomplete_base {
        &visible_root_scope[..]
    } else {
        prefixes
    };
    // The SQL candidate count is cheap. Zero candidates means there is no
    // document walk to wait on, so the completeness stamp can advance now.
    // A positive or unknown count must publish that fact before the walk,
    // which otherwise leaves status at `counting_embeddings` 0/0.
    // What is counted is what will be walked: with the Base while that one is
    // incomplete, also where only some paths of it are asked for. A folder of
    // data files has nothing in either, and loading the model for it took
    // 320 MB at the start of every such run.
    let candidate_nodes = if base_is_incomplete {
        greppy_indexer::count_visible_embedding_candidate_nodes(store, project).ok()
    } else {
        greppy_indexer::count_embedding_candidate_nodes(store, project).ok()
    };
    let mut embedding_report = if candidate_nodes == Some(0) {
        greppy_indexer::EmbeddingIndexReport::default()
    } else {
        let cfg = &crate::with_model_files(cfg)?;
        let mut provider = embed_daemon::DaemonCodeEmbeddingProvider::new(cfg);
        let report = if let Some(job) = background_job {
            let heartbeat_path = job.path.clone();
            // The SQL count covers private project definitions, not a scoped
            // composed Base/Delta walk. Do not present it as an exact scope total.
            job.begin_counting_embeddings(if index_prefixes.is_empty() {
                candidate_nodes
            } else {
                None
            });
            let _heartbeat = heartbeat_path.map(CountingEmbeddingsHeartbeat::start);
            let (backend, device) = provider.backend_plan();
            job.device = device;
            let job = std::cell::RefCell::new(job);
            let mut validation_progress =
                |value| job.borrow_mut().embedding_validation_progress(value);
            let mut started = false;
            let mut progress = |value: greppy_indexer::EmbeddingIndexProgress| {
                let mut job = job.borrow_mut();
                if !started {
                    job.embedding_started(
                        &backend,
                        value.total_documents,
                        value.reusable_documents,
                    );
                    started = true;
                }
                job.embedding_progress(value);
            };
            greppy_indexer::index_code_embeddings_for_scope_with_progress(
                store,
                target,
                project,
                &mut provider,
                options,
                greppy_indexer::EmbeddingIndexProgressContext {
                    total_documents: 0,
                    callback: &mut progress,
                    validation_callback: Some(&mut validation_progress),
                },
                index_prefixes,
            )?
        } else {
            greppy_indexer::index_code_embeddings_for_scope_with_progress(
                store,
                target,
                project,
                &mut provider,
                options,
                greppy_indexer::EmbeddingIndexProgressContext {
                    total_documents: 0,
                    callback: &mut |_| {},
                    validation_callback: None,
                },
                index_prefixes,
            )?
        };
        if !report.is_complete() {
            // The completeness stamp is deliberately withheld: the next
            // semantic query (or the spawned background job) re-runs the
            // embedding pass, reusing every vector that DID embed by content
            // hash and retrying only the failed documents.
            let mut reason = format!(
                "{} of {} embedding documents failed inference",
                report.nodes_failed,
                report.nodes_failed.saturating_add(report.nodes_embedded)
            );
            if let Some(cause) = provider.last_error() {
                reason.push_str(": ");
                reason.push_str(cause);
            }
            return Ok(EmbeddingBuildOutcome::Degraded {
                report: Some(report),
                reason,
            });
        }
        report
    };
    if include_incomplete_base {
        embedding_report.stale_rows_pruned =
            store.prune_vector_embeddings_before_generation(project, graph_generation)?;
    }
    let key = if prefixes.is_empty() {
        embedding_complete_key(project)
    } else {
        embedding_scope_complete_key(project, prefixes)
    };
    store
        .conn()
        .execute(
            "INSERT INTO schema_meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![key, format!("{}|{}", graph_generation, cfg.model_id)],
        )
        .map_err(|error| Error::Store(format!("record embedding completeness: {error}")))?;
    Ok(EmbeddingBuildOutcome::Complete(embedding_report))
}

#[cfg(test)]
mod progress_status_tests {
    use super::{index_warm_run_id, progress_stall_threshold_seconds};

    #[test]
    fn validation_progress_work_age_is_independent_of_liveness() {
        let mut job = serde_json::json!({
            "state": "counting_embeddings", "updated_at_unix_secs": 199,
            "last_work_progress_at_unix_secs": 10, "validation_started_at_unix_secs": 5,
        });
        assert_eq!(
            super::index_job_progress_ages(&job, 200),
            (Some(1), Some(190)),
            "fresh heartbeat must not hide old validation work"
        );
        let observation =
            super::background_health_observation(Some(&job), Some("refreshing"), true, 200)
                .unwrap();
        assert_eq!(observation["heartbeat_age_seconds"], 1);
        assert_eq!(observation["work_progress_age_seconds"], 190);
        assert_eq!(observation["progress_stale"], true);
        job["last_work_progress_at_unix_secs"] = serde_json::Value::Null;
        assert_eq!(
            super::index_job_progress_ages(&job, 200),
            (Some(1), Some(195))
        );
        job["validation_started_at_unix_secs"] = serde_json::Value::Null;
        assert_eq!(
            super::index_job_progress_ages(&job, 200),
            (Some(1), None),
            "legacy counting heartbeat is not completed-work evidence"
        );
    }

    #[test]
    fn index_warm_run_ids_are_unique_within_a_process() {
        assert_ne!(index_warm_run_id(), index_warm_run_id());
    }

    #[test]
    fn zero_embedding_candidates_skip_the_document_walk() {
        let forced = std::env::var_os("GREPPY_TEST_FORCE_EMBED_COMPLETION");
        std::env::remove_var("GREPPY_TEST_FORCE_EMBED_COMPLETION");
        let mut store = greppy_store::Store::open_memory().unwrap();
        store
            .upsert_project(&greppy_store::Project {
                name: "p".into(),
                indexed_at: "2026-10-08T00:00:00Z".into(),
                root_path: "/repos/p".into(),
            })
            .unwrap();
        let cfg = super::EmbeddingModelConfig {
            model_id: "test-model".into(),
            source: super::EmbeddingModelSource::Gguf {
                gguf: std::path::PathBuf::from("/missing/model.gguf"),
                tokenizer: std::path::PathBuf::from("/missing/tokenizer.json"),
            },
            max_length: None,
            device: greppy_embed_native::DevicePreference::Cpu,
        };
        let outcome = super::index_embeddings_into_temp_store(
            &mut store,
            std::path::Path::new("/missing-root"),
            "p",
            &cfg,
            1,
            None,
            None,
        );
        if let Some(forced) = forced {
            std::env::set_var("GREPPY_TEST_FORCE_EMBED_COMPLETION", forced);
        }
        let outcome = outcome.expect("zero candidates must not open the embedding provider");
        match outcome {
            super::EmbeddingBuildOutcome::Complete(report) => {
                assert!(report.is_complete());
                assert_eq!(report.nodes_failed, 0);
            }
            super::EmbeddingBuildOutcome::Degraded { reason, .. } => {
                panic!("empty graph degraded: {reason}")
            }
        }
    }

    #[test]
    fn cold_model_and_base_preparation_use_phase_specific_stall_thresholds() {
        assert_eq!(progress_stall_threshold_seconds(Some("loading_model")), 600);
        assert_eq!(
            progress_stall_threshold_seconds(Some("preparing_base")),
            300
        );
        assert_eq!(
            progress_stall_threshold_seconds(Some("extracting_files")),
            120
        );
        assert_eq!(progress_stall_threshold_seconds(None), 120);
    }
}
