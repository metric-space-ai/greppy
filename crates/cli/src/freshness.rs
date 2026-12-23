//! Index freshness: the gates that refuse to answer from a stale graph.
//!
//! Split out of `lib.rs`; `use super::*` keeps every private helper there
//! reachable, and no behaviour changes.

use super::*;

pub(crate) fn provider_policy_from_env() -> Result<ProviderPolicy> {
    let raw = match std::env::var(ENV_PROVIDER_POLICY) {
        Ok(raw) => raw,
        Err(std::env::VarError::NotPresent) => return Ok(ProviderPolicy::Metadata),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(Error::Config(format!(
                "{ENV_PROVIDER_POLICY} must be valid UTF-8"
            )));
        }
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "metadata" | "warn" | "permissive" => Ok(ProviderPolicy::Metadata),
        "require_complete" | "require-complete" | "strict" | "1" | "true" => {
            Ok(ProviderPolicy::RequireComplete)
        }
        _ => Err(Error::Config(format!(
            "{ENV_PROVIDER_POLICY} must be one of metadata or require_complete"
        ))),
    }
}

pub(crate) fn provider_policy_blocks_query(
    incomplete_providers: &[serde_json::Value],
) -> Result<bool> {
    Ok(
        provider_policy_from_env()? == ProviderPolicy::RequireComplete
            && !incomplete_providers.is_empty(),
    )
}

pub(crate) fn graph_stale_skip_json(
    store: &greppy_store::Store,
    _root: Option<&str>,
    project: &str,
    command: &str,
    freshness: serde_json::Value,
    extra: serde_json::Value,
    empty_collection_field: &str,
) -> Result<()> {
    let incomplete_providers = query_incomplete_provider_json(store, project, command)?;
    graph_stale_skip_json_with_incomplete(
        project,
        command,
        freshness,
        extra,
        empty_collection_field,
        incomplete_providers,
    )
}

fn graph_stale_skip_json_with_incomplete(
    project: &str,
    command: &str,
    freshness: serde_json::Value,
    extra: serde_json::Value,
    empty_collection_field: &str,
    incomplete_providers: Vec<serde_json::Value>,
) -> Result<()> {
    let mut obj = serde_json::Map::new();
    obj.insert("command".into(), serde_json::json!(command));
    obj.insert("status".into(), serde_json::json!("skipped_stale_index"));
    obj.insert("project".into(), serde_json::json!(project));
    obj.insert("fresh".into(), serde_json::json!(false));
    obj.insert("freshness".into(), freshness);
    obj.insert(
        "provider_complete".into(),
        serde_json::json!(incomplete_providers.is_empty()),
    );
    obj.insert(
        "incomplete_provider_count".into(),
        serde_json::json!(incomplete_providers.len()),
    );
    obj.insert(
        "incomplete_providers".into(),
        serde_json::json!(incomplete_providers),
    );
    obj.insert("total_exact".into(), serde_json::json!(0));
    obj.insert("shown".into(), serde_json::json!(0));
    obj.insert("omitted".into(), serde_json::json!(0));
    obj.insert("truncated".into(), serde_json::json!(false));
    if let serde_json::Value::Object(extra) = extra {
        for (key, value) in extra {
            obj.insert(key, value);
        }
    }
    obj.insert(empty_collection_field.into(), serde_json::json!([]));
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::Value::Object(obj)).map_err(|e| {
            Error::Invalid(format!("serialize stale graph JSON for {command}: {e}"))
        })?
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn graph_stale_gate_for_edges(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
    command: &str,
    edge_types: &[&str],
    json: bool,
    extra: serde_json::Value,
    empty_collection_field: &str,
) -> Result<Option<i32>> {
    match freshness_serve_decision(store, root, project) {
        FreshnessServe::Fresh(_) => {
            if let Ok(effective_root) = resolve_root(root) {
                crate::context_status::acknowledge(
                    &effective_root,
                    crate::context_status::Capability::Graph,
                );
            }
            Ok(None)
        }
        FreshnessServe::Refuse(freshness) => {
            if let (Ok(effective_root), Ok(generation)) =
                (resolve_root(root), current_graph_generation(store, root))
            {
                crate::context_status::invalidate(&effective_root);
                crate::context_status::restricted(
                    &effective_root,
                    generation.saturating_add(1),
                    crate::context_status::Capability::Graph,
                );
            }
            if json {
                let incomplete_providers =
                    graph_edge_incomplete_provider_json(store, project, edge_types)?;
                graph_stale_skip_json_with_incomplete(
                    project,
                    command,
                    freshness.clone(),
                    extra,
                    empty_collection_field,
                    incomplete_providers,
                )?;
            } else {
                println!("{}", indexed_stale_skip_message(command, &freshness));
            }
            Ok(Some(freshness_refusal_exit(&freshness)))
        }
    }
}

/// Fresh-or-fallback gate for graph navigation. Indexed graph data is only
/// visible when freshness was proven; drift/unknown states trigger refresh
/// and return EX_TEMPFAIL instead of exposing stale rows.
pub(crate) fn graph_stale_gate(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
    command: &str,
    json: bool,
    extra: serde_json::Value,
    empty_collection_field: &str,
) -> Result<Option<i32>> {
    match freshness_serve_decision(store, root, project) {
        FreshnessServe::Fresh(_) => {
            if let Ok(effective_root) = resolve_root(root) {
                crate::context_status::acknowledge(
                    &effective_root,
                    crate::context_status::Capability::Graph,
                );
            }
            Ok(None)
        }
        FreshnessServe::Refuse(freshness) => {
            if let (Ok(effective_root), Ok(generation)) =
                (resolve_root(root), current_graph_generation(store, root))
            {
                crate::context_status::invalidate(&effective_root);
                crate::context_status::restricted(
                    &effective_root,
                    generation.saturating_add(1),
                    crate::context_status::Capability::Graph,
                );
            }
            if json {
                graph_stale_skip_json(
                    store,
                    root,
                    project,
                    command,
                    freshness.clone(),
                    extra,
                    empty_collection_field,
                )?;
            } else {
                println!("{}", indexed_stale_skip_message(command, &freshness));
            }
            Ok(Some(freshness_refusal_exit(&freshness)))
        }
    }
}

pub(crate) fn provider_policy_graph_gate(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
    command: &str,
    json: bool,
    extra: serde_json::Value,
    empty_collection_field: &str,
) -> Result<Option<i32>> {
    let incomplete_providers = query_incomplete_provider_json(store, project, command)?;
    provider_policy_graph_gate_with_incomplete(
        store,
        root,
        project,
        command,
        json,
        extra,
        empty_collection_field,
        incomplete_providers,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn provider_policy_graph_gate_for_edges(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
    command: &str,
    edge_types: &[&str],
    json: bool,
    extra: serde_json::Value,
    empty_collection_field: &str,
) -> Result<Option<i32>> {
    let incomplete_providers = graph_edge_incomplete_provider_json(store, project, edge_types)?;
    provider_policy_graph_gate_with_incomplete(
        store,
        root,
        project,
        command,
        json,
        extra,
        empty_collection_field,
        incomplete_providers,
    )
}

#[allow(clippy::too_many_arguments)]
fn provider_policy_graph_gate_with_incomplete(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
    command: &str,
    json: bool,
    extra: serde_json::Value,
    empty_collection_field: &str,
    incomplete_providers: Vec<serde_json::Value>,
) -> Result<Option<i32>> {
    if !provider_policy_blocks_query(&incomplete_providers)? {
        return Ok(None);
    }
    if json {
        provider_incomplete_skip_json(
            store,
            root,
            project,
            command,
            &incomplete_providers,
            extra,
            empty_collection_field,
        )?;
    } else {
        println!(
            "{}",
            provider_incomplete_skip_message(command, incomplete_providers.len())
        );
    }
    Ok(Some(1))
}

pub(crate) fn freshness_state_can_trigger_reindex(state: &str) -> bool {
    !matches!(
        state,
        "cold" | "config_error" | "failed" | "unknown" | "refreshing"
    )
}

pub(crate) fn freshness_serve_decision(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
) -> FreshnessServe {
    freshness_serve_decision_with_policy(store, root, project, true, true, true)
}

/// Heal a reindexable-stale store in-band: rebuild the graph AND (when the
/// store carried them) the embeddings + summaries at a fresh generation, then
/// re-open so the caller serves the current codebase. The edit loop mutates
/// files constantly — through greppy's own edits AND external means (git apply,
/// bash, another tool) — and every query command must reflect those changes or
/// the agent gets stale/empty answers and abandons greppy (forensics
/// 2026-07-18). Genuinely un-reindexable states (cold/failed) are left for the
/// stale gate to refuse. Best-effort: a failed reindex leaves the old store,
/// and the gate then decides.
pub(crate) fn maybe_reindex_stale(
    store: &mut greppy_store::Store,
    root: Option<&str>,
) -> Result<()> {
    maybe_reindex_stale_with_capability(store, root, true, true)
}

pub(crate) fn maybe_reindex_stale_semantic(
    store: &mut greppy_store::Store,
    root: Option<&str>,
    can_rebuild_vectors: bool,
) -> Result<()> {
    maybe_reindex_stale_with_capability(store, root, false, can_rebuild_vectors)
}

fn maybe_reindex_stale_with_capability(
    store: &mut greppy_store::Store,
    root: Option<&str>,
    structural_only: bool,
    allow_auto_reindex: bool,
) -> Result<()> {
    // An explicit auto-reindex opt-out must fall through to the fail-closed
    // stale gate. In particular, do not wait on an active writer that the
    // caller has said must not be joined for automatic healing.
    if !auto_reindex_enabled() || !allow_auto_reindex {
        return Ok(());
    }
    let effective_root = resolve_root(root)?;
    // A refresh this command already left running, deferred or to
    // `greppy index` is not waited for a second time.
    if unrefreshed(&effective_root).is_some() {
        return Ok(());
    }
    let project = project_for(root)?;
    let freshness = nav_freshness_json(store, root, &project);
    if freshness_is_reindexable_stale(&freshness) {
        if refresh_is_left_to_the_index_command(store, root, &project, &freshness) {
            return Ok(());
        }
        if structural_only {
            if refresh_deferred(wait_for_index_publication(
                root,
                &effective_root,
                "structural-workspace-drift",
            ))? {
                return Ok(());
            }
            if let Ok(fresh) = open_default_store_query_writer(root) {
                *store = fresh;
            }
            return Ok(());
        }
        let rebuilt =
            freshness_within_inline_drift_cap(root, &freshness) && try_auto_reindex_inline(root);
        if !rebuilt
            && refresh_deferred(wait_for_index_publication(
                root,
                &effective_root,
                "workspace-drift",
            ))?
        {
            return Ok(());
        }
        if let Ok(fresh) = open_default_store_query_writer(root) {
            *store = fresh;
        }
    }
    Ok(())
}

/// Why a query answers from a published index that predates changed files.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unrefreshed {
    /// Host admission deferred the refresh this process asked for.
    Deferred,
    /// The refresh is still running after the query's wait.
    Running,
    /// A read does not refresh an index of this size: `greppy index` does.
    LeftToIndexCommand,
}

impl Unrefreshed {
    fn said(self) -> &'static str {
        match self {
            Self::Deferred => "the refresh was deferred",
            Self::Running => "its refresh is still running",
            Self::LeftToIndexCommand => "refresh it with `greppy index .`",
        }
    }

    fn json_key(self) -> &'static str {
        match self {
            Self::Deferred => "refresh_deferred",
            Self::Running => "refresh_running",
            Self::LeftToIndexCommand => "refresh_needed",
        }
    }
}

struct UnrefreshedIndex {
    root: std::path::PathBuf,
    why: Unrefreshed,
    detail: String,
}

static UNREFRESHED: std::sync::Mutex<Vec<UnrefreshedIndex>> = std::sync::Mutex::new(Vec::new());

fn unrefreshed(root: &std::path::Path) -> Option<(Unrefreshed, String)> {
    UNREFRESHED
        .lock()
        .ok()?
        .iter()
        .find(|index| index.root == root)
        .map(|index| (index.why, index.detail.clone()))
}

fn note_unrefreshed(root: std::path::PathBuf, why: Unrefreshed, detail: String) {
    if let Ok(mut indexes) = UNREFRESHED.lock() {
        indexes.retain(|index| index.root != root);
        indexes.push(UnrefreshedIndex { root, why, detail });
    }
}

/// `Ok(true)` when the refresh was deferred by admission or goes on without
/// this query (recorded, not an error); other failures stay errors.
fn refresh_deferred(outcome: Result<()>) -> Result<bool> {
    match outcome {
        Ok(()) => return Ok(false),
        Err(Error::AdmissionDeferred { root, detail }) => {
            note_unrefreshed(root, Unrefreshed::Deferred, detail);
        }
        Err(Error::IndexBuilding { root, detail }) => {
            note_unrefreshed(root, Unrefreshed::Running, detail);
        }
        Err(error) => return Err(error),
    }
    Ok(true)
}

/// A read refreshes only a small index by itself (`may_index_by_itself`).
/// For a larger one it records that the refresh is left to `greppy index`
/// and returns `true`: the query then answers from what is published.
fn refresh_is_left_to_the_index_command(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
    freshness: &serde_json::Value,
) -> bool {
    if !auto_reindex_enabled() {
        return false;
    }
    // The checkout as the freshness check just walked it; a linked
    // worktree's own store holds only its changed files.
    let files = freshness
        .get("total_inventory")
        .and_then(serde_json::Value::as_u64)
        .map_or_else(
            || {
                store
                    .file_count(project)
                    .map_or(0, |files| files.max(0) as usize)
            },
            |files| files as usize,
        );
    if crate::may_index_by_itself(|| files) {
        return false;
    }
    let detail = format!("a read command does not refresh an index of {files} files");
    announce_stale_answer(freshness, Unrefreshed::LeftToIndexCommand, &detail);
    if let Ok(root) = resolve_root(root) {
        note_unrefreshed(root, Unrefreshed::LeftToIndexCommand, detail);
    }
    true
}

static STALE_ANSWER_NOTE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Say once per command that its answer comes from an index that is not
/// current; the JSON answer carries the same note (`stale_answer_note`).
pub(crate) fn announce_stale_note(note: String) {
    let Ok(mut said) = STALE_ANSWER_NOTE.lock() else {
        return;
    };
    if said.is_none() {
        eprintln!("greppy: {note}");
        *said = Some(note);
    }
}

fn announce_stale_answer(freshness: &serde_json::Value, why: Unrefreshed, detail: &str) {
    let files = freshness
        .get("stale_file_count")
        .and_then(serde_json::Value::as_u64)
        .map_or_else(
            || "changed files".to_string(),
            |n| format!("{n} changed files"),
        );
    announce_stale_note(format!(
        "answering from the existing index, which predates {files}; {}: {detail}",
        why.said()
    ));
}

/// What this command said on stderr when it answered from an index that
/// predates changed files; `None` when its answer is current.
pub(crate) fn stale_answer_note() -> Option<String> {
    STALE_ANSWER_NOTE.lock().ok()?.clone()
}

/// Serve the published index after a deferred refresh of this workspace: it
/// exists and only drifted in a way a reindex heals. A cold, broken or
/// unknown store, and a version drift that changes scope, are still refused.
/// Read-only queries use this; symbol edits do not (see `edit.rs`), because a
/// rename planned on a stale graph misses references.
fn serve_after_deferred_refresh(
    root: Option<&str>,
    freshness: &serde_json::Value,
    writer_active: bool,
) -> Option<serde_json::Value> {
    let effective_root = resolve_root(root).ok()?;
    let (why, detail) = unrefreshed(&effective_root)?;
    // A query answers beside a writer only when it knows what that writer
    // is: the refresh it left running, or someone's own `greppy index`.
    if writer_active && why == Unrefreshed::Deferred {
        return None;
    }
    let deferred_failure = freshness.get("state").and_then(serde_json::Value::as_str)
        == Some("failed")
        && freshness
            .get("preparation_failure_kind")
            .and_then(serde_json::Value::as_str)
            == Some("admission_deferred");
    if !(freshness_is_reindexable_stale(freshness) || deferred_failure) {
        return None;
    }
    if published_graph_generation(&effective_root).unwrap_or(0) == 0 {
        return None;
    }
    announce_stale_answer(freshness, why, &detail);
    let mut served = freshness.clone();
    if let Some(map) = served.as_object_mut() {
        map.insert("served_stale".into(), serde_json::json!(true));
        map.insert(why.json_key().into(), serde_json::json!(detail));
    }
    Some(served)
}

/// The index is stale AND the drift is one an automatic reindex can heal
/// (workspace/content drift or a scope-stable version bump), not a cold or
/// broken store. Structural queries own publication even for large drift;
/// semantic callers retain the bounded inline/background refresh policy.
pub(crate) fn freshness_is_reindexable_stale(freshness: &serde_json::Value) -> bool {
    if freshness_json_is_fresh(freshness) {
        return false;
    }
    let state = freshness
        .get("state")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    if !freshness_state_can_trigger_reindex(state) {
        return false;
    }
    let scope_or_version_drift = freshness
        .get("reasons")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|reasons| {
            reasons
                .iter()
                .filter_map(serde_json::Value::as_str)
                .any(|reason| reason.contains("indexer version/scope"))
        });
    if scope_or_version_drift {
        return version_drift_is_scope_stable(freshness);
    }
    if metadata_only_fingerprint_drift(freshness) {
        return false;
    }
    freshness
        .get("stale_file_count")
        .and_then(serde_json::Value::as_u64)
        .is_some()
}

fn freshness_within_inline_drift_cap(root: Option<&str>, freshness: &serde_json::Value) -> bool {
    freshness
        .get("stale_file_count")
        .and_then(serde_json::Value::as_u64)
        .is_some_and(|count| {
            count as usize <= AUTO_REINDEX_MAX_FILES
                && freshness_changed_bytes(root, freshness)
                    .is_some_and(|bytes| bytes <= 8 * 1024 * 1024)
        })
}

pub(crate) fn try_refresh_metadata_only_fingerprint(
    root: Option<&str>,
    freshness: &serde_json::Value,
) -> Option<serde_json::Value> {
    if !metadata_only_fingerprint_drift(freshness) {
        return None;
    }
    let effective_root = resolve_root(root).ok()?;
    let overrides = discover_overrides_from_env().ok()?;
    let store_path = ensured_workspace_store_path(&effective_root).ok()?;
    let _writer = greppy_freshness::try_acquire(&store_path).ok()?;
    let mut store =
        greppy_store::Store::open_with(&store_path, greppy_store::OpenOptions::query_writer())
            .ok()?;
    let fingerprint = greppy_core::GitFingerprint::capture(&effective_root);
    if !greppy_freshness::refresh_fingerprint_metadata(
        &mut store,
        &fingerprint,
        NAV_FRESHNESS_BUDGET,
        &overrides,
    )
    .ok()?
    {
        return None;
    }

    let mut refreshed = freshness.clone();
    let object = refreshed.as_object_mut()?;
    object.insert("fresh".into(), serde_json::Value::Bool(true));
    object.insert("state".into(), serde_json::Value::String("fresh".into()));
    object.insert("reasons".into(), serde_json::Value::Array(Vec::new()));
    Some(refreshed)
}

pub(crate) fn freshness_serve_decision_with_policy(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
    allow_auto_reindex: bool,
    _warn_on_stale: bool,
    structural_only: bool,
) -> FreshnessServe {
    let refresh_cause = if structural_only {
        "structural-workspace-drift"
    } else {
        "workspace-drift"
    };
    let writer_active = workspace_writer_active(root);
    // A writer may be publishing metadata-only drift while the indexed file
    // contents remain exactly valid. Bypass the freshness stamp so serving
    // under contention requires a current inventory proof; changed or
    // unverifiable contents remain fail-closed below.
    let freshness = if writer_active {
        nav_freshness_json_uncached(store, root, project)
    } else {
        nav_freshness_json(store, root, project)
    };
    let freshness = preparation_refusal_diagnostics(freshness, root);
    if freshness_json_is_fresh(&freshness) {
        return FreshnessServe::Fresh(freshness);
    }
    if allow_auto_reindex && freshness_is_reindexable_stale(&freshness) {
        refresh_is_left_to_the_index_command(store, root, project, &freshness);
    }
    if let Some(served) = serve_after_deferred_refresh(root, &freshness, writer_active) {
        return FreshnessServe::Fresh(served);
    }
    if writer_active {
        return FreshnessServe::Refuse(refresh_state_for_query(root, freshness, true));
    }
    let state = freshness
        .get("state")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    // Unknown is not evidence of drift. In particular, a budget-exhausted
    // inventory walk must not launch a full reindex that can replace the DB
    // containing expand packs created by the preceding query.
    if !freshness_state_can_trigger_reindex(state) {
        return FreshnessServe::Refuse(freshness);
    }
    let scope_or_version_drift = freshness
        .get("reasons")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|rs| {
            rs.iter()
                .filter_map(serde_json::Value::as_str)
                .any(|r| r.contains("indexer version/scope"))
        });
    if scope_or_version_drift {
        if allow_auto_reindex && auto_reindex_enabled() && version_drift_is_scope_stable(&freshness)
        {
            let started = spawn_background_index(root, refresh_cause);
            return FreshnessServe::Refuse(refresh_state_for_query(
                root,
                freshness,
                started || workspace_writer_active(root),
            ));
        }
        return FreshnessServe::Refuse(freshness);
    }

    // A commit can change only HEAD after the exact source contents were
    // already indexed. The inventory diff above proves there are zero stale
    // files, so refresh just the fingerprint instead of rebuilding the graph
    // and every embedding at a new generation.
    if allow_auto_reindex && auto_reindex_enabled() {
        if let Some(refreshed) = try_refresh_metadata_only_fingerprint(root, &freshness) {
            return FreshnessServe::Fresh(refreshed);
        }
    }

    let stale_file_count = freshness
        .get("stale_file_count")
        .and_then(serde_json::Value::as_u64)
        .map(|n| n as usize);
    let small_enough = stale_file_count.is_some_and(|count| {
        count <= AUTO_REINDEX_MAX_FILES
            && freshness_changed_bytes(root, &freshness)
                .is_some_and(|bytes| bytes <= 8 * 1024 * 1024)
    });
    if allow_auto_reindex && auto_reindex_enabled() && small_enough {
        let rebuilt = !structural_only && try_auto_reindex_inline(root);
        let writer_active = workspace_writer_active(root);
        let started = if rebuilt || writer_active {
            false
        } else {
            spawn_background_index(root, refresh_cause)
        };
        return FreshnessServe::Refuse(refresh_state_for_query(
            root,
            freshness,
            rebuilt || started || writer_active || workspace_writer_active(root),
        ));
    }
    if allow_auto_reindex && auto_reindex_enabled() {
        let started = spawn_background_index(root, refresh_cause);
        return FreshnessServe::Refuse(refresh_state_for_query(
            root,
            freshness,
            started || workspace_writer_active(root),
        ));
    }
    FreshnessServe::Refuse(freshness)
}

pub(crate) fn freshness_changed_bytes(
    root: Option<&str>,
    freshness: &serde_json::Value,
) -> Option<u64> {
    let root = resolve_root(root).ok()?;
    let paths = freshness.get("changed_paths")?.as_array()?;
    let mut bytes = 0u64;
    for path in paths {
        let path = path.as_str()?;
        match std::fs::metadata(root.join(path)) {
            Ok(metadata) => bytes = bytes.saturating_add(metadata.len()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(bytes)
}

pub(crate) fn freshness_refusal_exit(freshness: &serde_json::Value) -> i32 {
    match freshness
        .get("state")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown")
    {
        "refreshing" | "drift" | "unknown" => EXIT_TEMPFAIL as i32,
        "failed"
            if freshness
                .get("preparation_failure_kind")
                .and_then(serde_json::Value::as_str)
                == Some("admission_deferred") =>
        {
            EXIT_TEMPFAIL as i32
        }
        "failed" => EXIT_IO as i32,
        _ => 1,
    }
}

pub(crate) fn workspace_writer_active(root: Option<&str>) -> bool {
    let Ok(root) = resolve_root(root) else {
        return false;
    };
    background_job_writer_active(&root)
}

pub(crate) fn auto_reindex_inline_allowed(
    had_vectors: bool,
    indexed_files: i64,
    _overlay: bool,
) -> bool {
    !had_vectors && (0..=AUTO_REINDEX_INLINE_MAX_INDEXED_FILES).contains(&indexed_files)
}

/// Build a genuinely bounded small-drift refresh through the same
/// temp-snapshot publication boundary as an explicit `index`. Vector-backed
/// or large full stores return false so the caller starts one observable
/// background refresh instead of hiding model loading or a full repository
/// rebuild inside a navigation command.
pub(crate) fn try_auto_reindex_inline(root: Option<&str>) -> bool {
    if !crate::index_admission::inline_refresh_is_admitted() {
        return false;
    }
    let Ok(effective_root) = resolve_root(root) else {
        return false;
    };
    let Ok(project) = project_for(root) else {
        return false;
    };
    let Ok(overrides) = discover_overrides_from_env() else {
        return false;
    };
    let Ok(store_path) = ensured_workspace_store_path(&effective_root) else {
        return false;
    };
    let Ok(Some(_lifecycle)) = greppy_core::cache::acquire_workspace_lifecycle(
        &effective_root,
        greppy_core::cache::LockMode::Shared,
        false,
    ) else {
        return false;
    };
    let _lock = match greppy_freshness::try_acquire(&store_path) {
        Ok(lock) => lock,
        _ => return false, // another writer is active: refuse this snapshot
    };
    let overlay = crate::store_cow::overlay_spec_live(&effective_root)
        .ok()
        .flatten();
    let store = match overlay.as_ref() {
        Some(overlay) => greppy_store::Store::open_overlay_read_only(
            &overlay.base_path,
            &store_path,
            &overlay.visibility,
        ),
        None => greppy_store::Store::open_with(&store_path, greppy_store::OpenOptions::read_only()),
    };
    let Ok(store) = store else {
        return false;
    };
    // Remember whether this store served code-span vectors BEFORE the
    // reindex bumps the generation: an inline graph-only reindex would
    // otherwise strand every existing vector row on the old generation and
    // silently degrade `context`/`semantic-search` until a manual
    // `grep index` run (the owner's "gains" path dying quietly).
    let had_vectors = !store
        .vector_model_ids(&project)
        .unwrap_or_default()
        .is_empty();
    let indexed_files = store.file_count(&project).unwrap_or(i64::MAX);
    if !auto_reindex_inline_allowed(had_vectors, indexed_files, overlay.is_some()) {
        return false;
    }
    drop(store);
    let options = greppy_indexer::IndexOptions {
        discover_overrides: overrides,
        only_paths: None,
    };
    if let Some(overlay) = overlay.as_ref() {
        crate::indexing::index_overlay_snapshot(
            &store_path,
            &effective_root,
            &project,
            overlay,
            None,
            &options,
            false,
            None,
        )
        .map(|_| true)
        .unwrap_or(false)
    } else {
        index_atomic_snapshot(
            &store_path,
            &effective_root,
            &project,
            None,
            &options,
            false,
            None,
        )
        .map(|snapshot| snapshot.index.is_clean() && !snapshot.changed_meanwhile)
        .unwrap_or(false)
    }
}

pub(crate) fn freshness_json_is_fresh(freshness: &serde_json::Value) -> bool {
    freshness
        .get("fresh")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

fn recover_missing_query_base(root: Option<&str>, effective_root: &std::path::Path) -> Result<()> {
    if !auto_reindex_enabled() {
        return Ok(());
    }
    if let Some((base_path, _)) =
        crate::store_cow::overlay_environment_for_recovery(effective_root)?
    {
        if !base_path.is_file() {
            // Join the ordinary coordinated structural publication before any
            // reader attaches the overlay. Never serve the incomplete Delta or
            // require the caller to run a separate index command.
            wait_for_first_use_index(root, effective_root)?;
        }
    }
    Ok(())
}

pub(crate) fn open_default_store(root: Option<&str>) -> Result<greppy_store::Store> {
    // The graph DB lives under the platform locator, never at
    // `<cwd>/.greppy/graph.db`. When no
    // `--root` is given we detect the repo root by walking up for a
    // marker, so a query from a subdirectory targets the same store the
    // indexer wrote from the repo root (instead of opening an empty
    // store under the subdir's hash and exiting 73).
    let effective_root = resolve_root(root)?;
    let path = ensured_workspace_store_path(&effective_root)?;
    // RV-007: tighten the store dir + DB file permissions on every open.
    // This is a no-op when the store doesn't exist yet (read paths before
    // any `greppy index` would have failed to open the store anyway).
    if let Some(parent) = path.parent() {
        let _ = workspace_locator::ensure_store_dir(parent);
    }
    recover_missing_query_base(root, &effective_root)?;
    if let Some((base_path, base_commit)) = crate::store_cow::overlay_environment(&effective_root)?
    {
        if !path.exists() {
            drop(greppy_store::Store::open(&path)?);
        }
        let delta = greppy_store::Store::open_with(&path, greppy_store::OpenOptions::read_only())?;
        let visibility = crate::store_cow::visibility_for_open_connection(
            &effective_root,
            &base_commit,
            delta.conn(),
        )?;
        let project = project_for(root)?;
        let delta = if crate::store_cow::persisted_v7_delta_needs_repair(&delta, &effective_root)? {
            drop(delta);
            crate::store_cow::ensure_persisted_v7_delta_repaired(
                &path,
                &base_path,
                &visibility,
                &effective_root,
                &project,
            )?;
            greppy_store::Store::open_with(&path, greppy_store::OpenOptions::read_only())?
        } else {
            delta
        };
        let store = delta.attach_overlay(&base_path, &visibility)?;
        let _ = workspace_locator::ensure_db_mode(&path);
        if let Some(store_dir) = path.parent() {
            workspace_locator::touch_lastused(store_dir);
        }
        return Ok(store);
    }
    // Forensics F4: a query against a repo that was never indexed used to
    // open a non-existent DB, fail deep in SQLite, and exit 73 (EXIT_IO)
    // with NOTHING on stdout/stderr — the agent just saw an empty result and
    // a bare non-zero code, with no hint that the fix is `greppy index`.
    //
    // Auto-index on first use, but never hide an unbounded repository walk
    // inside a navigation command. Start the ordinary detached indexer and
    // join it for at most the same two-second window used by stale queries.
    // Small repositories still feel immediate; large repositories return a
    // retryable result with a stable status surface instead of appearing hung.
    // Gated behind GREPPY_AUTO_REINDEX so explicit opt-out keeps the old error.
    // (Query commands only — the grep passthrough path never reaches here,
    // so the byte-exact passthrough contract is untouched.)
    if !path.exists() {
        wait_for_first_use_index(root, &effective_root)?;
        // First publication can establish a linked-worktree Base binding.
        // Re-enter the normal open path so that binding is attached before
        // freshness is checked; a bare Delta otherwise looks stale and
        // starts a second index for the same unchanged workspace.
        return open_default_store(root);
    }
    // Query commands are READ-ONLY: open read-only so they skip both
    // `migrate()` and the O(db-size) `integrity_check` that a read-write open
    // runs. Those belong on the writer (`greppy index`); paying them on every
    // query open made who-calls/search take seconds on a real repo
    // (the token-efficiency benchmark's latency culprit). Readers tolerate
    // whatever schema the DB has.
    let store = greppy_store::Store::open_with(&path, greppy_store::OpenOptions::read_only())?;
    // Command-output packs can create a database before any graph is published.
    // Its existence alone is not a completed first index. Bootstrap the graph
    // exactly as for a missing database instead of serving false empty results.
    if store
        .get_workspace_state(effective_root.to_string_lossy().as_ref())?
        .is_none()
    {
        drop(store);
        wait_for_first_use_index(root, &effective_root)?;
        return open_default_store(root);
    }
    let store = if crate::store_cow::persisted_v7_delta_needs_repair(&store, &effective_root)? {
        drop(store);
        crate::store_cow::ensure_persisted_single_store_repaired(
            &path,
            &effective_root,
            &project_for(root)?,
        )?;
        greppy_store::Store::open_with(&path, greppy_store::OpenOptions::read_only())?
    } else {
        store
    };
    let _ = workspace_locator::ensure_db_mode(&path);
    // Feature B: record that this store was just used to serve a query.
    // A read-only open never bumps graph.db's mtime, so a dedicated
    // `.lastused` marker is what keeps a frequently-queried store from
    // being evicted by `cleanup_stale_stores`. Best-effort — a failed
    // touch never fails the query.
    if let Some(store_dir) = path.parent() {
        workspace_locator::touch_lastused(store_dir);
    }
    // O5 session prewarm: the first graph command of an agent session nudges
    // the embed daemon (with an async model load) so a following `context`
    // query hits a warm model instead of paying the cold start. Guarded to
    // fire only when semantic search is actually in play — env model
    // configured AND this store holds vectors — because prewarming a model
    // nobody will query would hold GPU memory for a TTL for nothing.
    #[cfg(any(unix, windows))]
    {
        let has_vectors = project_for(root)
            .ok()
            .and_then(|p| store.vector_model_ids(&p).ok())
            .is_some_and(|models| !models.is_empty());
        if has_vectors {
            let no_args = EmbeddingCliArgs {
                device: None,
                no_gpu: false,
            };
            if let Ok(Some(cfg)) = embedding_config_optional(no_args) {
                let key = embedding_query_cache_key(&cfg);
                embed_daemon::prewarm_from_env(&cfg, &key);
            }
        }
    }
    Ok(store)
}

#[derive(Debug, PartialEq, Eq)]
enum FirstUseIndexObservation {
    Pending,
    Published,
    Failed(String),
}

fn observe_first_use_index(
    job: Option<&serde_json::Value>,
    snapshot_ready: bool,
    owner_active: bool,
) -> FirstUseIndexObservation {
    // The portable OS writer lock is the ownership authority. A foreground
    // writer may have inherited an old background record and has not yet
    // replaced or removed it, so historical state cannot overrule a verified
    // current owner.
    if owner_active {
        return FirstUseIndexObservation::Pending;
    }
    // Publication is authoritative after the owner releases its lock. A
    // foreground writer is allowed to publish without owning the historical
    // background record, which may therefore remain stale.
    if snapshot_ready {
        return FirstUseIndexObservation::Published;
    }
    if let Some(job) = job {
        let state = job
            .get("state")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown");
        if state == "failed" {
            return FirstUseIndexObservation::Failed(
                job.get("last_error")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("no error was recorded")
                    .to_owned(),
            );
        }
        return FirstUseIndexObservation::Failed(format!(
            "job owner exited before publishing a snapshot (last state: {state})"
        ));
    }
    FirstUseIndexObservation::Failed(
        "job ended before publishing a snapshot or recording an error".into(),
    )
}

pub(crate) fn published_graph_generation(effective_root: &std::path::Path) -> Option<u64> {
    greppy_store::Store::open_with(
        &workspace_locator::store_path(effective_root),
        greppy_store::OpenOptions::read_only(),
    )
    .ok()
    .and_then(|store| {
        store
            .get_workspace_state(effective_root.to_string_lossy().as_ref())
            .ok()
            .flatten()
    })
    .map(|state| state.graph_generation)
}

fn publication_advanced(baseline: Option<u64>, published: Option<u64>) -> bool {
    published.is_some() && published != baseline
}

/// How long a command waits for index work before it answers without it.
const ENV_INDEX_WAIT_SECS: &str = "GREPPY_QUERY_WAIT_SECS";
const DEFAULT_INDEX_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

static WAITS_FOR_THE_WHOLE_INDEX: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// A symbol edit takes its reference sites from the graph: it waits until the
/// index it needs is published, however long that takes.
pub(crate) fn wait_for_the_whole_index() {
    WAITS_FOR_THE_WHOLE_INDEX.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn waits_for_the_whole_index() -> bool {
    WAITS_FOR_THE_WHOLE_INDEX.load(std::sync::atomic::Ordering::Relaxed)
}

fn index_wait_limit() -> Option<std::time::Duration> {
    if waits_for_the_whole_index() {
        return None;
    }
    let configured = std::env::var(ENV_INDEX_WAIT_SECS)
        .ok()
        .and_then(|secs| secs.trim().parse::<u64>().ok())
        .map(std::time::Duration::from_secs);
    Some(configured.unwrap_or(DEFAULT_INDEX_WAIT))
}

/// Keep the index work running without this waiter and say what it is doing.
/// A job this process started has to record its pid first: until then only
/// this waiter keeps it alive, so there is nothing to leave yet. A writer
/// without a job record is another command's own index run.
fn leave_index_work_running(
    launch: &BackgroundJobLaunch,
    job: Option<&serde_json::Value>,
    waited: std::time::Duration,
) -> Option<String> {
    let pid = job
        .and_then(|job| job.get("pid"))
        .and_then(serde_json::Value::as_u64);
    let work = match (pid, launch) {
        (Some(pid), _) => {
            if !crate::retain_background_job(launch.path(), pid) {
                return None;
            }
            let state = job
                .and_then(|job| job.get("state"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("running");
            format!("{state}, pid {pid}")
        }
        (None, BackgroundJobLaunch::Owned { .. }) => return None,
        (None, BackgroundJobLaunch::Attached { .. }) => "another greppy index run".to_string(),
    };
    Some(format!(
        "not finished after {} s ({work}); the work goes on in the background",
        waited.as_secs()
    ))
}

/// A query waits for the graph publication it starts or joins for a limited
/// time (`GREPPY_QUERY_WAIT_SECS`), then leaves the work running and returns
/// `IndexBuilding`. A failed or dead owner ends the wait at once with the
/// recorded cause. A symbol edit waits to the end.
fn wait_for_first_use_index(root: Option<&str>, effective_root: &std::path::Path) -> Result<()> {
    if !crate::may_index_by_itself(|| crate::checkout_file_count(effective_root)) {
        return Err(no_index(effective_root));
    }
    wait_for_index_publication(root, effective_root, "first-use")
}

/// The answer of a command that does not build the missing index itself:
/// an index run of someone else is named, otherwise the command to run.
fn no_index(effective_root: &std::path::Path) -> Error {
    let root = effective_root.to_path_buf();
    if background_job_writer_active(effective_root) {
        return Error::IndexBuilding {
            root,
            detail: "another greppy index run is building it".into(),
        };
    }
    let reason = if auto_reindex_enabled() {
        "a read command does not build the index of a repository this large"
    } else {
        "automatic indexing is turned off"
    };
    Error::NoIndex {
        root,
        detail: format!("run `greppy index .` in this checkout ({reason})"),
    }
}

fn index_publication_failure(effective_root: &std::path::Path, detail: String) -> Error {
    // This field is recorded from the admission runner's exit status, not
    // guessed from arbitrary error text. Match the detail too: a historical
    // denial record must not classify a different current observation.
    let deferred = read_background_job(&background_job_path(effective_root)).is_some_and(|job| {
        job.get("state").and_then(serde_json::Value::as_str) == Some("failed")
            && job
                .get("preparation_failure_kind")
                .and_then(serde_json::Value::as_str)
                == Some("admission_deferred")
            && job.get("last_error").and_then(serde_json::Value::as_str) == Some(detail.as_str())
    });
    if deferred {
        Error::AdmissionDeferred {
            root: effective_root.to_path_buf(),
            detail,
        }
    } else {
        Error::Index(format!(
            "structural index failed for {}: {detail}",
            effective_root.display()
        ))
    }
}

pub(crate) fn wait_for_index_publication(
    root: Option<&str>,
    effective_root: &std::path::Path,
    cause: &str,
) -> Result<()> {
    let baseline_generation = published_graph_generation(effective_root);
    // A rejected launch is also a real capability restriction. Successful
    // launch repeats this after the initial store directory exists.
    crate::context_status::restricted(
        effective_root,
        baseline_generation.unwrap_or(0).saturating_add(1),
        crate::context_status::Capability::Graph,
    );
    let mut launch = spawn_background_job_handle(root, cause, "index", None).ok_or_else(|| {
        let detail = read_background_job(&background_job_path(effective_root))
            .and_then(|job| {
                job.get("last_error")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "the index process could not be started".into());
        index_publication_failure(effective_root, detail)
    })?;
    crate::context_status::restricted(
        effective_root,
        baseline_generation.unwrap_or(0).saturating_add(1),
        crate::context_status::Capability::Graph,
    );
    #[cfg(any(
        debug_assertions,
        feature = "ci-test-assets",
        feature = "store-cow-release-perf"
    ))]
    let mut test_wait_ready = std::env::var_os("GREPPY_TEST_QUERY_PUBLICATION_WAIT_READY");
    let wait_limit = index_wait_limit();
    let wait_started = std::time::Instant::now();
    loop {
        let owner_active = launch.owner_is_active().map_err(|error| {
            Error::io(
                format!(
                    "observe structural index owner for {}",
                    effective_root.display()
                ),
                error,
            )
        })?;
        let job = read_background_job(launch.path());
        // Embedding work does not change the already published graph. Structural
        // causes may return now; the freshness gate still refuses real drift.
        if baseline_generation.is_some()
            && matches!(
                cause,
                "structural-workspace-drift" | "first-use" | "rust-graph-repair"
            )
            && !graph_read_follows_background_job(job.as_ref())
        {
            detach_publication_wait(launch);
            return Ok(());
        }
        // Never reopen SQLite while its verified writer is active. Once the
        // lock is released, publication outranks a historical job record,
        // including a stale failed/nonterminal record left by another owner.
        let snapshot_ready = !owner_active
            && publication_advanced(
                baseline_generation,
                published_graph_generation(effective_root),
            );
        match observe_first_use_index(job.as_ref(), snapshot_ready, owner_active) {
            FirstUseIndexObservation::Pending => {
                // Tests synchronize on actual contention, independently of
                // token-saving progress output. No hook exists in production.
                #[cfg(any(
                    debug_assertions,
                    feature = "ci-test-assets",
                    feature = "store-cow-release-perf"
                ))]
                if owner_active {
                    if let Some(ready) = test_wait_ready.take() {
                        std::fs::write(ready, "waiting for publication").map_err(|error| {
                            Error::io("write test publication-wait marker", error)
                        })?;
                    }
                }
                let waited = wait_started.elapsed();
                if wait_limit.is_some_and(|limit| waited >= limit) {
                    if let Some(detail) = leave_index_work_running(&launch, job.as_ref(), waited) {
                        detach_publication_wait(launch);
                        return Err(Error::IndexBuilding {
                            root: effective_root.to_path_buf(),
                            detail,
                        });
                    }
                    // Our job has not started any index work: it is still
                    // waiting for admission. Nothing is lost by ending it.
                    if let BackgroundJobLaunch::Owned { child, .. } = &mut launch {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(Error::AdmissionDeferred {
                            root: effective_root.to_path_buf(),
                            detail: format!(
                                "the index job waited {} s for host admission without starting; no index work started",
                                waited.as_secs()
                            ),
                        });
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            FirstUseIndexObservation::Published => {
                crate::context_status::acknowledge(
                    effective_root,
                    crate::context_status::Capability::Graph,
                );
                if let BackgroundJobLaunch::Owned { child, .. } = &mut launch {
                    let _ = child.wait();
                }
                return Ok(());
            }
            FirstUseIndexObservation::Failed(detail) => {
                return Err(index_publication_failure(effective_root, detail));
            }
        }
    }
}

fn detach_publication_wait(launch: BackgroundJobLaunch) {
    if let BackgroundJobLaunch::Owned {
        mut child, demand, ..
    } = launch
    {
        let _ = std::thread::Builder::new()
            .name("greppy-index-reaper".into())
            .spawn(move || {
                let _demand = demand;
                let _ = child.wait();
            });
    }
}

pub(crate) fn open_default_store_query_writer(root: Option<&str>) -> Result<greppy_store::Store> {
    open_default_store_writer(root, true)
}

/// Open the small writable evidence/continuation surface without forcing a
/// graph build. Exact filesystem reads must remain available before the first
/// index; their pagination records are not graph-query evidence.
pub(crate) fn open_default_store_pack_writer(root: Option<&str>) -> Result<greppy_store::Store> {
    let effective_root = resolve_root(root)?;
    let path = ensured_workspace_store_path(&effective_root)?;
    if let Some(parent) = path.parent() {
        workspace_locator::ensure_store_dir(parent)
            .map_err(|error| Error::io("create continuation pack store", error))?;
    }
    let store = greppy_store::Store::open_with(&path, greppy_store::OpenOptions::query_writer())?;
    let _ = workspace_locator::ensure_db_mode(&path);
    if let Some(store_dir) = path.parent() {
        workspace_locator::touch_lastused(store_dir);
    }
    Ok(store)
}

fn open_default_store_writer(
    root: Option<&str>,
    require_existing_index: bool,
) -> Result<greppy_store::Store> {
    let effective_root = resolve_root(root)?;
    let path = ensured_workspace_store_path(&effective_root)?;
    if require_existing_index {
        recover_missing_query_base(root, &effective_root)?;
    }
    if let Some(overlay) = crate::store_cow::overlay_spec(&effective_root)? {
        if !path.exists() {
            drop(greppy_store::Store::open(&path)?);
        }
        let project = project_for(root)?;
        crate::store_cow::ensure_persisted_v7_delta_repaired(
            &path,
            &overlay.base_path,
            &overlay.visibility,
            &effective_root,
            &project,
        )?;
        return greppy_store::Store::open_overlay(&overlay.base_path, &path, &overlay.visibility)
            .map_err(Into::into);
    }
    let needs_first_publication = require_existing_index
        && (!path.exists()
            || greppy_store::Store::open_with(&path, greppy_store::OpenOptions::read_only())?
                .get_workspace_state(effective_root.to_string_lossy().as_ref())?
                .is_none());
    if needs_first_publication {
        // Reuse the normal query open to trigger the existing first-use
        // auto-index/error path, then reopen writable for the evidence write.
        // A file handle or continuation pack can already have created the DB
        // without publishing a graph. It must not suppress first-use indexing.
        drop(open_default_store(root)?);
        // Publication can establish a linked-worktree Base binding. Re-evaluate
        // the overlay before reopening writable, just as the reader does.
        return open_default_store_writer(root, require_existing_index);
    }
    if let Some(parent) = path.parent() {
        let _ = workspace_locator::ensure_store_dir(parent);
    }
    if require_existing_index && path.exists() {
        crate::store_cow::ensure_persisted_single_store_repaired(
            &path,
            &effective_root,
            &project_for(root)?,
        )?;
    }
    let store = greppy_store::Store::open_with(&path, greppy_store::OpenOptions::query_writer())?;
    let _ = workspace_locator::ensure_db_mode(&path);
    if let Some(store_dir) = path.parent() {
        workspace_locator::touch_lastused(store_dir);
    }
    Ok(store)
}

pub(crate) fn cleanup_expired_legacy_entries(
    current: Option<&std::path::Path>,
    ttl: std::time::Duration,
) {
    if ttl.is_zero() {
        return;
    }
    let now = unix_now_secs_cli();
    for entry in verified_legacy_cache_entries() {
        if current == Some(entry.root.as_path()) || entry.locked {
            continue;
        }
        if now.saturating_sub(entry.last_used_unix_secs) > ttl.as_secs() {
            let _ = remove_verified_legacy_entry(&entry);
        }
    }
}

/// Resume only legacy trash entries whose name, SQLite header, schema and
/// workspace hash all prove that Greppy created them. Unknown trash is left
/// untouched and remains visible as unmanaged cache data.
pub(crate) fn cleanup_verified_legacy_trash() {
    let Ok(entries) = std::fs::read_dir(greppy_core::cache::trash_root()) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(rest) = name.strip_prefix("legacy-") else {
            continue;
        };
        let Some(hash) = rest.get(..16) else {
            continue;
        };
        if !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            || rest.as_bytes().get(16) != Some(&b'-')
        {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            continue;
        }
        let graph = path.join("graph.db");
        if !sqlite_header_is_valid(&graph) {
            continue;
        }
        let Ok(connection) = rusqlite::Connection::open_with_flags(
            &graph,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) else {
            continue;
        };
        let schema_valid = connection
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'schema_version'",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .is_some();
        let workspace_valid = connection
            .query_row(
                "SELECT root_path FROM workspace_state ORDER BY updated_at DESC LIMIT 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .is_some_and(|root| {
                greppy_core::workspace::workspace_hash(std::path::Path::new(&root))
                    .eq_ignore_ascii_case(hash)
            });
        drop(connection);
        if schema_valid && workspace_valid {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

pub(crate) fn cleanup_stale_snapshot_artifacts(
    active_path: &std::path::Path,
    include_quarantine: bool,
) -> Result<usize> {
    let Some(parent) = active_path.parent() else {
        return Ok(0);
    };
    let Some(file_name) = active_path.file_name().and_then(|s| s.to_str()) else {
        return Ok(0);
    };
    let next_prefix = format!("{file_name}.next.");
    let corrupt_prefix = format!("{file_name}.corrupt.");
    let previous = format!("{file_name}.prev");
    let previous_sidecar_prefix = format!("{previous}-");
    let mut removed = 0usize;
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(Error::io(format!("scan {}", parent.display()), e)),
    };
    for entry in entries {
        let entry = entry.map_err(|e| Error::io(format!("scan {}", parent.display()), e))?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let managed = name.starts_with(&next_prefix)
            || name == previous
            || name.starts_with(&previous_sidecar_prefix)
            || (name.starts_with(".index.job.") && name.ends_with(".tmp"))
            || (include_quarantine && name.starts_with(&corrupt_prefix));
        if !managed {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(Error::io(
                    format!("remove stale temp {}", path.display()),
                    e,
                ))
            }
        }
    }
    if removed > 0 {
        sync_parent_dir(active_path)?;
    }
    Ok(removed)
}

pub(crate) fn cleanup_sqlite_family(path: &std::path::Path) -> Result<()> {
    remove_file_if_exists(path)?;
    cleanup_sqlite_sidecars(path)
}

pub(crate) fn cleanup_sqlite_sidecars(path: &std::path::Path) -> Result<()> {
    remove_file_if_exists(&sqlite_sidecar(path, "-wal"))?;
    remove_file_if_exists(&sqlite_sidecar(path, "-shm"))
}

#[cfg(test)]
mod refresh_wait_tests {
    use super::{observe_first_use_index, publication_advanced, FirstUseIndexObservation};

    #[test]
    fn stale_snapshot_is_not_a_new_structural_publication() {
        assert!(publication_advanced(None, Some(1)));
        assert!(publication_advanced(Some(7), Some(8)));
        assert!(!publication_advanced(Some(7), Some(7)));
        assert!(!publication_advanced(Some(7), None));
    }

    #[test]
    fn failed_refresh_does_not_hide_behind_the_old_snapshot() {
        let failed = serde_json::json!({
            "state": "failed",
            "last_error": "fixture structural extraction failed",
        });
        assert_eq!(
            observe_first_use_index(Some(&failed), publication_advanced(Some(7), Some(7)), false,),
            FirstUseIndexObservation::Failed("fixture structural extraction failed".into())
        );
        assert_eq!(
            observe_first_use_index(Some(&failed), publication_advanced(Some(7), Some(8)), false,),
            FirstUseIndexObservation::Published,
            "a newer atomic publication remains authoritative over a stale job record"
        );
    }

    #[test]
    fn healthy_slow_first_use_remains_pending_until_publication() {
        let job = serde_json::json!({
            "state": "loading_model",
            "pid": null,
            "completed_spans": 0,
            "total_spans": 2
        });
        assert_eq!(
            observe_first_use_index(Some(&job), false, true),
            FirstUseIndexObservation::Pending
        );
        assert_eq!(
            observe_first_use_index(None, true, false),
            FirstUseIndexObservation::Published
        );
    }

    #[test]
    fn failed_and_dead_first_use_jobs_keep_their_failure_contract() {
        let failed = serde_json::json!({
            "state": "failed",
            "pid": null,
            "last_error": "fixture model load failed"
        });
        assert_eq!(
            observe_first_use_index(Some(&failed), false, false),
            FirstUseIndexObservation::Failed("fixture model load failed".into())
        );
        let dead = serde_json::json!({"state": "indexing", "pid": u32::MAX});
        assert!(matches!(
            observe_first_use_index(Some(&dead), false, false),
            FirstUseIndexObservation::Failed(detail)
                if detail.contains("owner exited") && detail.contains("indexing")
        ));
        let abandoned_launch = serde_json::json!({"state": "launching", "pid": null});
        assert!(matches!(
            observe_first_use_index(Some(&abandoned_launch), false, false),
            FirstUseIndexObservation::Failed(detail)
                if detail.contains("owner exited") && detail.contains("launching")
        ));
    }

    #[test]
    fn foreground_writer_and_publication_override_stale_job_state() {
        for stale in [
            serde_json::json!({
                "state": "failed",
                "pid": 7,
                "last_error": "historical failure"
            }),
            serde_json::json!({"state": "indexing", "pid": 7}),
        ] {
            assert_eq!(
                observe_first_use_index(Some(&stale), false, true),
                FirstUseIndexObservation::Pending,
                "verified foreground writer owns progress despite stale record"
            );
            assert_eq!(
                observe_first_use_index(Some(&stale), true, false),
                FirstUseIndexObservation::Published,
                "published snapshot wins after foreground writer releases"
            );
        }
    }

    #[test]
    fn second_caller_waits_only_for_a_verified_owner() {
        let job = serde_json::json!({
            "state": "loading_model",
            "pid": std::process::id()
        });
        assert_eq!(
            observe_first_use_index(Some(&job), false, true),
            FirstUseIndexObservation::Pending
        );
        assert!(matches!(
            observe_first_use_index(Some(&job), false, false),
            FirstUseIndexObservation::Failed(detail)
                if detail.contains("owner exited")
        ));
    }
}
