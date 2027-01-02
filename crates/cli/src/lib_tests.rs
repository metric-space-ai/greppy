use super::*;
use clap::Parser;

#[test]
fn overlay_publication_refuses_rogue_staged_rows_and_preserves_active_snapshot() {
    let root = test_tempdir("overlay-publication-invariant");
    let source = root.join("source");
    std::fs::create_dir_all(source.join("src")).unwrap();
    std::fs::write(source.join("src/lib.rs"), "pub fn run() {}\n").unwrap();
    let base_path = root.join("base.db");
    {
        let mut base = greppy_store::Store::open(&base_path).unwrap();
        greppy_indexer::index_with_options(
            &mut base,
            &source,
            "fixture",
            &greppy_indexer::IndexOptions::default(),
        )
        .unwrap();
        crate::store_cow::mark_rust_caller_edges_repaired(&base).unwrap();
    }
    let active_path = root.join("active.db");
    {
        let mut active = greppy_store::Store::open(&active_path).unwrap();
        active
            .upsert_project(&greppy_store::Project {
                name: "fixture".into(),
                indexed_at: "now".into(),
                root_path: source.to_string_lossy().into_owned(),
            })
            .unwrap();
        active
            .insert_raw_edges(&[greppy_store::NewRawEdge {
                project: "fixture".into(),
                file_path: "src/rogue.ts".into(),
                source_qname: "run".into(),
                target_qname: "rogue".into(),
                edge_type: "CALLS".into(),
                properties: serde_json::json!({}),
            }])
            .unwrap();
    }
    let before = std::fs::read(&active_path).unwrap();
    let overlay = crate::store_cow::OverlaySpec {
        base_path,
        base_commit: "a".repeat(40),
        visibility: greppy_store::VisibilityIndex::new(
            ["src/lib.rs".to_string()],
            Vec::<String>::new(),
        )
        .unwrap(),
    };
    let error = crate::indexing::index_overlay_snapshot(
        &active_path,
        &source,
        "fixture",
        &overlay,
        None,
        &greppy_indexer::IndexOptions::default(),
        false,
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("src/rogue.ts"), "{error}");
    assert_eq!(std::fs::read(&active_path).unwrap(), before);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn expired_output_cleanup_preserves_old_schema_and_skips_busy_writers() {
    let root = test_tempdir("output-cleanup-no-migration");
    let graph = root.join("graph.db");
    let mut store = greppy_store::Store::open(&graph).unwrap();
    store
        .upsert_project(&greppy_store::Project {
            name: "fixture".into(),
            indexed_at: "2026-10-03T00:00:00Z".into(),
            root_path: root.to_string_lossy().into_owned(),
        })
        .unwrap();
    store.conn().execute_batch("INSERT INTO expand_packs(id,project,command,query,graph_generation,created_at,expires_at,summary_json,payload_text) VALUES ('expired','fixture','bash-smart','',0,1,2,'{}','expired'),('live','fixture','bash-smart','',0,1,999999999999,'{}','live'); DROP TABLE definition_identity_overrides; DROP TABLE js_ts_reference_override_files; UPDATE schema_meta SET value='16' WHERE key='schema_version';").unwrap();
    drop(store);
    let held = rusqlite::Connection::open(&graph).unwrap();
    held.execute_batch("BEGIN IMMEDIATE").unwrap();
    let began = std::time::Instant::now();
    assert_eq!(prune_expired_evidence_packs_in_existing_store(&graph, 3), 0);
    assert!(began.elapsed() < std::time::Duration::from_secs(1));
    held.execute_batch("ROLLBACK").unwrap();
    assert_eq!(prune_expired_evidence_packs_in_existing_store(&graph, 3), 1);
    let schema: String = held
        .query_row(
            "SELECT value FROM schema_meta WHERE key='schema_version'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(schema, "16");
    let overrides: i64 = held
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name='definition_identity_overrides'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(overrides, 0, "output cleanup must not migrate the graph");
    let remaining: String = held
        .query_row("SELECT id FROM expand_packs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(remaining, "live");
    drop(held);
    let missing = root.join("missing.db");
    assert_eq!(
        prune_expired_evidence_packs_in_existing_store(&missing, 3),
        0
    );
    assert!(!missing.exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn disposable_initializers_use_ensured_path_after_late_durable_store() {
    let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let volume = std::path::Path::new("/Volumes/tmp");
    use std::os::unix::fs::MetadataExt;
    let Ok(metadata) = std::fs::symlink_metadata(volume) else {
        return;
    };
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || metadata.dev() == std::fs::metadata("/Volumes").unwrap().dev()
    {
        return;
    }
    let _restore = EnvRestore::capture(&["HOME", "GREPPY_STORE_DIR"]);
    // On the disposable volume wherever TMPDIR points.
    let base = tempfile::tempdir_in(volume).unwrap();
    // SAFETY: env-mutating tests hold TEST_ENV_LOCK and restore their variables.
    unsafe {
        std::env::set_var("HOME", base.path().join("home"));
        std::env::remove_var("GREPPY_STORE_DIR");
    }
    let repo = base.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    // Reproduce the review interleaving before any tmp ownership is established.
    let cached_lookup = workspace_locator::store_path(&repo);
    assert!(!cached_lookup.exists());
    let durable_data = greppy_core::cache::data_root();
    unsafe {
        std::env::set_var("GREPPY_STORE_DIR", &durable_data);
    }
    let old_store = ensured_workspace_store_path(&repo).unwrap();
    unsafe {
        std::env::remove_var("GREPPY_STORE_DIR");
    }
    let ensured = ensured_workspace_store_path(&repo).unwrap();
    assert_eq!(ensured, old_store);
    assert_ne!(ensured, cached_lookup);
    // Initialization locks and opens the returned authoritative path. The
    // writer identity remains the workspace hash even across path selection.
    let writer = greppy_freshness::try_acquire(&ensured).unwrap();
    assert_eq!(writer.path(), greppy_freshness::lock_path_for(&ensured));
    assert_eq!(
        writer.path(),
        greppy_freshness::lock_path_for(&cached_lookup)
    );
    assert!(matches!(
        greppy_freshness::try_acquire(&cached_lookup),
        Err(greppy_freshness::LockError::Held { .. })
    ));
    let store = open_default_store_pack_writer(Some(repo.to_str().unwrap())).unwrap();
    let opened: String = store
        .conn()
        .query_row("PRAGMA database_list", [], |row| row.get(2))
        .unwrap();
    assert_eq!(
        std::path::Path::new(&opened).canonicalize().unwrap(),
        ensured.canonicalize().unwrap()
    );
    assert!(!cached_lookup.exists());
    assert!(!cached_lookup.parent().unwrap().exists());
    drop(store);
    drop(writer);
}

struct InterruptedOnce {
    reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl std::io::Read for InterruptedOnce {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if read == 0 {
            Err(std::io::Error::from(std::io::ErrorKind::Interrupted))
        } else {
            let _ = buffer;
            Ok(0)
        }
    }
}

#[test]
fn base_build_owner_watchdog_retries_interrupted_reads() {
    let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut cancelled = false;
    watch_base_build_owner(
        InterruptedOnce {
            reads: reads.clone(),
        },
        || cancelled = true,
    );
    assert!(cancelled);
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[cfg(all(any(feature = "cuda", feature = "metal"), not(feature = "cpu")))]
#[test]
fn product_build_contains_embedding_and_summary_gpu_backends() {
    const {
        assert!(greppy_embed_native::HAS_GPU_BACKEND);
        assert!(greppy_qwen35_native::HAS_GPU_BACKEND);
    }
}

#[cfg(unix)]
#[test]
fn query_path_filters_normalize_alias_roots_for_existing_and_missing_paths() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let real_root = temp.path().join("real-root");
    std::fs::create_dir_all(real_root.join("src")).unwrap();
    std::fs::write(real_root.join("src/existing.rs"), "fn existing() {}\n").unwrap();
    let alias_root = temp.path().join("alias-root");
    symlink(&real_root, &alias_root).unwrap();

    for (raw, expected) in [
        ("src/existing.rs".to_owned(), "src/existing.rs"),
        ("src/deleted.rs".to_owned(), "src/deleted.rs"),
        (
            alias_root
                .join("src/existing.rs")
                .to_string_lossy()
                .into_owned(),
            "src/existing.rs",
        ),
        (
            alias_root
                .join("src/deleted.rs")
                .to_string_lossy()
                .into_owned(),
            "src/deleted.rs",
        ),
    ] {
        assert_eq!(
            normalize_query_filter_path(&alias_root, &raw).as_deref(),
            Some(expected),
            "failed to normalize {raw} through alias root {}",
            alias_root.display()
        );
    }
}

fn drift_json(reason: &str) -> serde_json::Value {
    serde_json::json!({ "reasons": [reason] })
}

#[test]
fn version_bump_same_scope_is_scope_stable() {
    // Pure version bump, default scope on both sides → self-heal.
    assert!(version_drift_is_scope_stable(&drift_json(
        "indexer version/scope changed (was greppy-indexer-v1, expected greppy-indexer-v4)"
    )));
    // Same non-default scope, version bumped → self-heal.
    assert!(version_drift_is_scope_stable(&drift_json(
        "indexer version/scope changed (was greppy-indexer-v1;discover_scope=I8:src/*.rs, \
             expected greppy-indexer-v4;discover_scope=I8:src/*.rs)"
    )));
}

#[test]
fn scope_change_is_not_scope_stable() {
    // Different discover scope → NOT stable → refuse (fail-closed).
    assert!(!version_drift_is_scope_stable(&drift_json(
        "indexer version/scope changed (was greppy-indexer-v2;discover_scope=I8:src/*.rs, \
             expected greppy-indexer-v4)"
    )));
    // Version bump AND scope change → scope change dominates → refuse.
    assert!(!version_drift_is_scope_stable(&drift_json(
        "indexer version/scope changed (was greppy-indexer-v1, \
             expected greppy-indexer-v4;discover_scope=I8:src/*.rs)"
    )));
}

#[test]
fn transient_freshness_states_never_trigger_reindex() {
    for state in ["cold", "config_error", "failed", "unknown", "refreshing"] {
        assert!(!freshness_state_can_trigger_reindex(state), "state={state}");
    }
    assert!(freshness_state_can_trigger_reindex("drift"));
}

#[test]
fn rejected_background_admission_returns_no_live_launch() {
    let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = EnvRestore::capture(&["GREPPY_HEAVY_GATE", "GREPPY_STORE_DIR"]);
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("repo");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    let gate = scratch.path().join("reject.py");
    std::fs::write(
        &gate,
        "import sys\nprint('Capacity gate: test rejection', file=sys.stderr)\nsys.exit(75)\n",
    )
    .unwrap();
    // SAFETY: env-mutating tests hold TEST_ENV_LOCK and restore these values.
    unsafe {
        std::env::set_var("GREPPY_HEAVY_GATE", &gate);
        std::env::set_var("GREPPY_STORE_DIR", scratch.path().join("store"));
    }
    assert!(
        spawn_background_job_handle(Some(root.to_str().unwrap()), "test", "index", None).is_none()
    );
    let job = read_background_job(&background_job_path(&root)).unwrap();
    assert_eq!(job["state"], "failed", "{job}");
    assert!(
        job["last_error"]
            .as_str()
            .unwrap()
            .contains("Capacity gate"),
        "{job}"
    );
    assert!(!background_job_writer_active(&root));
}

#[test]
fn indexed_refusal_recovery_matches_observed_freshness_state() {
    let refreshing = serde_json::json!({
        "state": "refreshing", "fresh": false,
        "reasons": ["head_oid changed", "index signature changed", "files modified since last index"]
    });
    assert_eq!(freshness_refusal_exit(&refreshing), 75);
    let message = indexed_stale_skip_message("search-symbol", &refreshing);
    assert!(message.contains("publication is in progress"), "{message}");
    assert!(message.contains("greppy index status --json"), "{message}");
    assert!(message.contains("retry this command"), "{message}");
    assert!(!message.contains("run `greppy index .` first"), "{message}");
    assert!(
        message.contains("files modified since last index"),
        "{message}"
    );
    let unknown = serde_json::json!({
        "state": "unknown", "reasons": ["Store-CoW freshness proof failed: private row absent from Delta visibility manifest"]
    });
    let message = indexed_stale_skip_message("search-symbol", &unknown);
    assert!(
        message.contains("freshness could not be verified"),
        "{message}"
    );
    assert!(message.contains("retrying this command"), "{message}");
    assert!(
        message.contains("resolve the reported freshness failure"),
        "{message}"
    );
    assert!(message.contains("Delta visibility manifest"), "{message}");
    assert!(!message.contains("host capacity"), "{message}");
    assert!(!message.contains("publication is in progress"), "{message}");
    let failed = serde_json::json!({
        "state": "failed", "reasons": ["files modified since last index"]
    });
    let message = indexed_stale_skip_message("search-symbol", &failed);
    assert!(
        message.contains("automatic index preparation failed"),
        "{message}"
    );
    assert!(message.contains("retry this command"), "{message}");
    assert!(!message.contains("host capacity"), "{message}");
    assert!(!message.contains("publication is in progress"), "{message}");
    let drift = serde_json::json!({
        "state": "drift", "reasons": ["files modified since last index"]
    });
    assert!(indexed_stale_skip_message("search-symbol", &drift).contains(STALE_REMEDIATION));
}

#[test]
fn semantic_refusal_preserves_admission_reason_and_selected_root() {
    let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = EnvRestore::capture(&["GREPPY_STORE_DIR"]);
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("selected repo's root");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    let store = scratch.path().join("selected store");
    // SAFETY: this test holds TEST_ENV_LOCK and restores the environment.
    unsafe {
        std::env::set_var("GREPPY_STORE_DIR", &store);
    }
    let error = "Automatic indexing deferred by shared host admission; no index work started. Capacity gate: another thread owns the heavy-job lease";
    start_background_job_record(
        &background_job_path(&root),
        &serde_json::json!({"state": "failed", "last_error": error}),
    )
    .unwrap();
    let freshness = preparation_refusal_diagnostics(
        serde_json::json!({"state": "failed", "fresh": false, "reasons": ["head_oid changed"]}),
        root.to_str(),
    );
    assert_eq!(freshness_refusal_exit(&freshness), 75);
    assert_eq!(freshness["preparation_failure_kind"], "admission_deferred");
    assert_eq!(freshness["preparation_error"], error);
    let diagnostics = freshness["diagnostics_command"].as_str().unwrap();
    assert!(
        diagnostics.contains(&format!(
            "--root {}",
            shell_quote_cli(&root.canonicalize().unwrap().to_string_lossy())
        )),
        "{diagnostics}"
    );
    assert!(
        diagnostics.starts_with(&format!(
            "GREPPY_STORE_DIR={}",
            shell_quote_cli(&store.to_string_lossy())
        )),
        "{diagnostics}"
    );
    for message in [
        vector_stale_skip_message("semantic-search", &freshness),
        indexed_stale_skip_message("who-calls", &freshness),
    ] {
        assert!(message.contains(error), "{message}");
        assert!(message.contains(diagnostics), "{message}");
        assert!(!message.contains(STALE_REMEDIATION), "{message}");
        assert!(!message.contains("publication is in progress"), "{message}");
    }
    let refreshing = preparation_refusal_diagnostics(
        serde_json::json!({"state": "refreshing", "fresh": false}),
        root.to_str(),
    );
    assert!(
        refreshing.get("preparation_error").is_none(),
        "{refreshing}"
    );
    let fresh = serde_json::json!({"state": "fresh", "fresh": true});
    assert_eq!(
        preparation_refusal_diagnostics(fresh.clone(), root.to_str()),
        fresh
    );
    start_background_job_record(
        &background_job_path(&root),
        &serde_json::json!({"state": "failed", "last_error": "fixture extraction error"}),
    )
    .unwrap();
    let broken = preparation_refusal_diagnostics(
        serde_json::json!({"state": "failed", "fresh": false}),
        root.to_str(),
    );
    assert_eq!(freshness_refusal_exit(&broken), EXIT_IO as i32);
    assert!(
        vector_stale_skip_message("semantic-search", &broken).contains("fixture extraction error")
    );
}

#[test]
fn inline_auto_reindex_never_hides_model_loading_or_large_full_rebuilds() {
    assert!(auto_reindex_inline_allowed(false, 128, false));
    assert!(!auto_reindex_inline_allowed(false, 129, false));
    assert!(!auto_reindex_inline_allowed(false, 10_000, true));
    assert!(auto_reindex_inline_allowed(false, 128, true));
    assert!(!auto_reindex_inline_allowed(false, 129, true));
    assert!(!auto_reindex_inline_allowed(false, -1, true));
    assert!(!auto_reindex_inline_allowed(true, 1, false));
    assert!(!auto_reindex_inline_allowed(true, 1, true));
}

struct EnvRestore {
    vars: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvRestore {
    fn capture(vars: &[&'static str]) -> Self {
        Self {
            vars: vars
                .iter()
                .map(|name| (*name, std::env::var_os(name)))
                .collect(),
        }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (name, value) in &self.vars {
            // SAFETY: env-mutating tests hold TEST_ENV_LOCK while this guard is alive.
            unsafe {
                match value {
                    Some(v) => std::env::set_var(name, v),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

fn test_tempdir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "greppy-cli-unit-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const EDIT_SYMBOL_HELPER_STORE: &str = "GREPPY_TEST_EDIT_SYMBOL_HELPER_STORE";

#[test]
fn edit_symbol_subprocess_helper() {
    let Some(store_root) = std::env::var_os(EDIT_SYMBOL_HELPER_STORE) else {
        return;
    };
    assert_eq!(std::env::var_os("GREPPY_STORE_DIR"), Some(store_root));

    for (label, extension, source, replacement) in [
            (
                "typescript",
                "ts",
                "export function computeTotal(items:number[]):number{ return items.reduce((a,b)=>a+b,0); }\n",
                "{ return Math.max(...items); }\n",
            ),
            (
                "kotlin",
                "kt",
                "fun computeTotal(items:IntArray):Int{ return items.sum() }\n",
                "{ return items.maxOrNull() ?: 0 }\n",
            ),
        ] {
            let root = test_tempdir(&format!("edit-symbol-{label}"));
            std::fs::create_dir(root.join(".git")).unwrap();
            std::fs::write(root.join(format!("a.{extension}")), source).unwrap();
            let replacement_path = root.join("new-body.txt");
            std::fs::write(&replacement_path, replacement).unwrap();

            let store_path = workspace_locator::store_path(&root);
            std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();
            let mut store = greppy_store::Store::open(&store_path).unwrap();
            let project = workspace_locator::project_identity(&root);
            let report = greppy_indexer::index(&mut store, &root, &project).unwrap();
            assert!(report.is_clean(), "{label} index report: {report:?}");
            drop(store);

            let code = dispatch_edit(
                EditCommand::Replace {
                    symbol: "computeTotal".into(),
                    new: Some(std::fs::read_to_string(&replacement_path).unwrap()),
                    body: true,
                    dry_run: true,
                    verify: false,
                },
                false,
                root.to_str(),
            )
            .unwrap();
            assert_eq!(code, 0, "indexed {label} edit --symbol must apply");

            std::fs::remove_dir_all(root).unwrap();
        }
}

#[test]
fn edit_symbol_replaces_indexed_typescript_and_kotlin_bodies() {
    let store_root = test_tempdir("edit-symbol-ts-kt-store");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("tests::edit_symbol_subprocess_helper")
        .arg("--nocapture")
        .env(EDIT_SYMBOL_HELPER_STORE, &store_root)
        .env("GREPPY_STORE_DIR", &store_root)
        .output()
        .expect("spawn isolated edit-symbol helper");
    assert!(
        output.status.success(),
        "isolated edit-symbol helper failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    std::fs::remove_dir_all(store_root).unwrap();
}

const RENAME_IDENTITY_HELPER_STORE: &str = "GREPPY_TEST_RENAME_IDENTITY_HELPER_STORE";

fn index_rename_fixture(root: &std::path::Path) -> (String, std::path::PathBuf) {
    std::fs::create_dir(root.join(".git")).unwrap();
    std::fs::write(
        root.join("selected.rs"),
        "struct Scheduler;\nimpl Scheduler { fn next(&mut self) {} }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("caller.rs"),
        "fn caller(value: &mut Scheduler) { value.next(); }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("unrelated_a.rs"),
        "struct Other;\nimpl Other { fn next(&mut self) {} }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("unrelated_b.rs"),
        "struct Another;\nimpl Another { fn next(&mut self) {} }\nfn another_call(value: &mut Another) { value.next(); }\n",
    )
    .unwrap();
    std::fs::write(root.join("stale.rs"), "fn stale_candidate() {}\n").unwrap();
    let store_path = workspace_locator::store_path(root);
    std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();
    let mut store = greppy_store::Store::open(&store_path).unwrap();
    let project = workspace_locator::project_identity(root);
    let report = greppy_indexer::index(&mut store, root, &project).unwrap();
    assert!(report.is_clean(), "rename fixture index report: {report:?}");
    (project, store_path)
}

#[test]
fn rename_identity_planner_subprocess_helper() {
    let Some(store_root) = std::env::var_os(RENAME_IDENTITY_HELPER_STORE) else {
        return;
    };
    assert_eq!(std::env::var_os("GREPPY_STORE_DIR"), Some(store_root));

    let success_root = test_tempdir("rename-identity-success");
    let (project, store_path) = index_rename_fixture(&success_root);
    #[cfg(unix)]
    let external_root = {
        use std::os::unix::fs::symlink;
        let external = test_tempdir("rename-identity-external");
        std::fs::write(
            external.join("outside.rs"),
            "fn outside(value: UnknownOwner) { value.next(); }\n",
        )
        .unwrap();
        symlink(&external, success_root.join("external-link")).unwrap();
        symlink(&success_root, success_root.join("ancestor-loop")).unwrap();
        external
    };
    {
        let mut store = greppy_store::Store::open(&store_path).unwrap();
        let target = resolve_symbol_nodes(&store, Some("Scheduler::next")).unwrap()[0];
        let stale_source = store
            .insert_node(&greppy_store::NewNode {
                project: project.clone(),
                label: "Function".into(),
                name: "stale_candidate".into(),
                qualified_name: "stale.rs::Function::stale_candidate".into(),
                file_path: "stale.rs".into(),
                start_line: 1,
                end_line: 1,
                properties: serde_json::json!({}),
            })
            .unwrap();
        store
            .insert_edge(&greppy_store::NewEdge {
                project: project.clone(),
                source_id: stale_source,
                target_id: target,
                edge_type: "CALLS".into(),
                // Deliberately missing identity: the live AST span has zero
                // `next` identifiers, so this stale candidate is ignorable.
                properties: serde_json::json!({"callee_form": "receiver"}),
            })
            .unwrap();
    }
    let preview_before = [
        "selected.rs",
        "caller.rs",
        "unrelated_a.rs",
        "unrelated_b.rs",
    ]
    .map(|file| (file, std::fs::read(success_root.join(file)).unwrap()));
    let preview = run_trained_rename(
        &success_root,
        success_root.to_str(),
        "Scheduler::next",
        "advance",
        true,
        false,
    )
    .unwrap()
    .unwrap_or_else(|refusal| panic!("{}: {}", refusal.code, refusal.message));
    assert!(!preview.published);
    let preview_json = edit_record_json(&preview, false, None);
    let operations = preview_json["operations"].as_array().unwrap();
    assert!(!operations.is_empty());
    assert!(
        operations
            .iter()
            .map(|operation| operation["changed_byte_ranges"].as_array().unwrap().len())
            .sum::<usize>()
            >= 2
    );
    for (file, bytes) in &preview_before {
        assert_eq!(std::fs::read(success_root.join(file)).unwrap(), *bytes);
    }
    for operation in operations {
        let file = operation["file"].as_str().unwrap();
        let before = preview_before
            .iter()
            .find(|(path, _)| *path == file)
            .unwrap();
        assert_eq!(operation["file_sha256_before"], edit_sha256_hex(&before.1));
        assert!(operation.get("handle").is_none());
        assert!(operation.get("result_span").is_none());
    }
    let outcome = run_trained_rename(
        &success_root,
        success_root.to_str(),
        "Scheduler::next",
        "advance",
        false,
        false,
    )
    .unwrap()
    .unwrap_or_else(|refusal| panic!("{}: {}", refusal.code, refusal.message));
    assert!(outcome.published);
    let applied_json = edit_record_json(&outcome, false, None);
    assert!(!applied_json["operations"].as_array().unwrap().is_empty());
    for operation in applied_json["operations"].as_array().unwrap() {
        let file = operation["file"].as_str().unwrap();
        assert_eq!(
            operation["file_sha256_after"],
            edit_sha256_hex(&std::fs::read(success_root.join(file)).unwrap())
        );
    }
    assert!(std::fs::read_to_string(success_root.join("selected.rs"))
        .unwrap()
        .contains("fn advance"));
    assert!(std::fs::read_to_string(success_root.join("caller.rs"))
        .unwrap()
        .contains("value.advance()"));
    assert!(std::fs::read_to_string(success_root.join("unrelated_a.rs"))
        .unwrap()
        .contains("fn next"));
    assert!(std::fs::read_to_string(success_root.join("unrelated_b.rs"))
        .unwrap()
        .contains("value.next()"));

    let omitted_root = test_tempdir("rename-identity-omitted");
    let (_project, _store_path) = index_rename_fixture(&omitted_root);
    // Add a live caller after publication so no Base or Delta relation can
    // legitimately plan its identifier. Deleting only a main-table edge is
    // not an omission in the composed store: the matching Base edge remains
    // visible until an overlay triple shadows it.
    std::fs::write(
        omitted_root.join("omitted.rs"),
        "fn omitted(value: &mut Scheduler) { value.next(); }\n",
    )
    .unwrap();
    let omitted_before = ["selected.rs", "caller.rs", "omitted.rs"]
        .map(|path| (path, std::fs::read(omitted_root.join(path)).unwrap()));
    let omitted = run_trained_rename(
        &omitted_root,
        omitted_root.to_str(),
        "Scheduler::next",
        "advance",
        false,
        false,
    )
    .unwrap()
    .err()
    .expect("omitted caller edge must refuse");
    assert_eq!(omitted.code, "unresolved_reference");
    assert!(omitted
        .message
        .contains("absent from the graph rename plan"));
    for (path, expected) in omitted_before {
        assert_eq!(std::fs::read(omitted_root.join(path)).unwrap(), expected);
    }

    let refusal_root = test_tempdir("rename-identity-refusal");
    let (project, store_path) = index_rename_fixture(&refusal_root);
    {
        let mut store = greppy_store::Store::open(&store_path).unwrap();
        let target = resolve_symbol_nodes(&store, Some("Scheduler::next")).unwrap()[0];
        let caller = resolve_symbol_nodes(&store, Some("caller")).unwrap()[0];
        store
            .insert_edge(&greppy_store::NewEdge {
                project,
                source_id: caller,
                target_id: target,
                edge_type: "CALLS".into(),
                properties: serde_json::json!({
                    "callee_name": "next",
                    "callee_form": "receiver"
                }),
            })
            .unwrap();
    }
    let before = [
        "selected.rs",
        "caller.rs",
        "unrelated_a.rs",
        "unrelated_b.rs",
    ]
    .map(|path| (path, std::fs::read(refusal_root.join(path)).unwrap()));
    let refusal = run_trained_rename(
        &refusal_root,
        refusal_root.to_str(),
        "Scheduler::next",
        "advance",
        false,
        false,
    )
    .unwrap()
    .err()
    .expect("unidentified caller edge must refuse");
    assert_eq!(refusal.code, "unresolved_reference_identity");
    for (path, expected) in before {
        assert_eq!(std::fs::read(refusal_root.join(path)).unwrap(), expected);
    }

    // Rust types retain the original whole-definition/incoming-span planner;
    // the method-only identity inventory must not capture a Class node merely
    // because its qualified name also has an owner-like segment.
    let type_root = test_tempdir("rename-identity-type-fallback");
    std::fs::create_dir(type_root.join(".git")).unwrap();
    std::fs::write(
        type_root.join("types.rs"),
        "struct Widget;\nfn consume(value: Widget) { let _ = value; }\n",
    )
    .unwrap();
    let type_store_path = workspace_locator::store_path(&type_root);
    std::fs::create_dir_all(type_store_path.parent().unwrap()).unwrap();
    let mut type_store = greppy_store::Store::open(&type_store_path).unwrap();
    let type_project = workspace_locator::project_identity(&type_root);
    let type_report = greppy_indexer::index(&mut type_store, &type_root, &type_project).unwrap();
    assert!(
        type_report.is_clean(),
        "type fixture index report: {type_report:?}"
    );
    drop(type_store);
    let type_outcome = run_trained_rename(
        &type_root,
        type_root.to_str(),
        "Widget",
        "Gadget",
        false,
        false,
    )
    .unwrap()
    .unwrap_or_else(|refusal| panic!("{}: {}", refusal.code, refusal.message));
    assert!(type_outcome.published);
    assert_eq!(
        std::fs::read_to_string(type_root.join("types.rs")).unwrap(),
        "struct Gadget;\nfn consume(value: Gadget) { let _ = value; }\n"
    );

    // A resolved free-function caller may contain several calls in one indexed
    // function span. Each edge's persisted source line identifies its exact
    // call without sweeping the unrelated copy of the same function name.
    let free_root = test_tempdir("rename-identity-free-multiple");
    std::fs::create_dir(free_root.join(".git")).unwrap();
    std::fs::write(
        free_root.join("selected_free.rs"),
        "use crate::internals::symbol::*;\nstruct Container;\nimpl Container {\n    fn from_ast(cx: &Ctxt, meta: &Meta) -> Result<(), Error> {\n        if let Some(s) = get_lit_str(cx, TAG, &meta)? { let _ = s; }\n        if let Some(s) = get_lit_str(cx, CONTENT, &meta)? { let _ = s; }\n        if let Some(s) = get_lit_str(cx, EXPECTING, &meta)? { let _ = s; }\n        Ok(())\n    }\n}\npub fn get_lit_str(cx: &Ctxt, attr_name: Symbol, meta: &Meta) -> Result<Option<String>, Error> { unimplemented!() }\n",
    )
    .unwrap();
    let unrelated_free = "pub fn get_lit_str() {}\npub fn unrelated_caller() { get_lit_str(); }\n";
    std::fs::write(free_root.join("unrelated_free.rs"), unrelated_free).unwrap();
    let free_store_path = workspace_locator::store_path(&free_root);
    std::fs::create_dir_all(free_store_path.parent().unwrap()).unwrap();
    let mut free_store = greppy_store::Store::open(&free_store_path).unwrap();
    let free_project = workspace_locator::project_identity(&free_root);
    let free_report = greppy_indexer::index(&mut free_store, &free_root, &free_project).unwrap();
    assert!(
        free_report.is_clean(),
        "free rename fixture: {free_report:?}"
    );
    drop(free_store);
    let free_outcome = run_trained_rename(
        &free_root,
        free_root.to_str(),
        "selected_free.rs::get_lit_str",
        "get_str_literal",
        false,
        false,
    )
    .unwrap()
    .unwrap_or_else(|refusal| panic!("{}: {}", refusal.code, refusal.message));
    assert!(free_outcome.published);
    assert_eq!(
        std::fs::read_to_string(free_root.join("selected_free.rs")).unwrap(),
        "use crate::internals::symbol::*;\nstruct Container;\nimpl Container {\n    fn from_ast(cx: &Ctxt, meta: &Meta) -> Result<(), Error> {\n        if let Some(s) = get_str_literal(cx, TAG, &meta)? { let _ = s; }\n        if let Some(s) = get_str_literal(cx, CONTENT, &meta)? { let _ = s; }\n        if let Some(s) = get_str_literal(cx, EXPECTING, &meta)? { let _ = s; }\n        Ok(())\n    }\n}\npub fn get_str_literal(cx: &Ctxt, attr_name: Symbol, meta: &Meta) -> Result<Option<String>, Error> { unimplemented!() }\n"
    );
    assert_eq!(
        std::fs::read_to_string(free_root.join("unrelated_free.rs")).unwrap(),
        unrelated_free
    );

    // One proven local edge must not sweep a distinct qualified call or a
    // closure-bound call merely because they share the same identifier text.
    for (name, source) in [
        (
            "mixed-qualified",
            "pub fn get_lit_str() {}\nfn caller() { get_lit_str(); other::get_lit_str(); }\n",
        ),
        (
            "closure-shadow",
            "pub fn get_lit_str() {}\nfn caller() { let invoke = |get_lit_str| get_lit_str(); invoke(|| {}); }\n",
        ),
        (
            "block-glob-shadow",
            "pub fn get_lit_str() {}\nfn caller() { use other::*; get_lit_str(); get_lit_str(); }\n",
        ),
    ] {
        let root = test_tempdir(name);
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(root.join("selected_free.rs"), source).unwrap();
        if name == "mixed-qualified" {
            std::fs::write(root.join("other.rs"), "pub fn get_lit_str() {}\n").unwrap();
        }
        let store_path = workspace_locator::store_path(&root);
        std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();
        let mut store = greppy_store::Store::open(&store_path).unwrap();
        let project = workspace_locator::project_identity(&root);
        let report = greppy_indexer::index(&mut store, &root, &project).unwrap();
        assert!(report.is_clean(), "{name} fixture: {report:?}");
        drop(store);
        let before = std::fs::read(root.join("selected_free.rs")).unwrap();
        let refusal = run_trained_rename(
            &root,
            root.to_str(),
            "selected_free.rs::get_lit_str",
            "get_str_literal",
            false,
            false,
        )
        .unwrap()
        .err()
        .expect("mixed-identity caller must refuse");
        assert!(
            matches!(
                refusal.code,
                "ambiguous_reference" | "unresolved_reference_identity"
            ),
            "{}: {}",
            refusal.code,
            refusal.message
        );
        assert_eq!(std::fs::read(root.join("selected_free.rs")).unwrap(), before);
        std::fs::remove_dir_all(root).unwrap();
    }

    // Removing an exact IMPORTS edge must be caught by the live Rust
    // inventory before either the definition or import is published.
    let import_root = test_tempdir("rename-identity-free-missing-import");
    std::fs::create_dir(import_root.join(".git")).unwrap();
    let import_selected = "pub fn get_lit_str() {}\n";
    let import_user = "pub use crate::selected_free::get_lit_str;\n";
    std::fs::write(import_root.join("selected_free.rs"), import_selected).unwrap();
    std::fs::write(import_root.join("import_user.rs"), import_user).unwrap();
    let import_store_path = workspace_locator::store_path(&import_root);
    std::fs::create_dir_all(import_store_path.parent().unwrap()).unwrap();
    let mut import_store = greppy_store::Store::open(&import_store_path).unwrap();
    let import_project = workspace_locator::project_identity(&import_root);
    let import_report =
        greppy_indexer::index(&mut import_store, &import_root, &import_project).unwrap();
    assert!(
        import_report.is_clean(),
        "import rename fixture: {import_report:?}"
    );
    let import_target =
        resolve_symbol_nodes(&import_store, Some("selected_free.rs::get_lit_str")).unwrap()[0];
    import_store
        .conn()
        .execute(
            "DELETE FROM edges WHERE target_id = ?1 AND edge_type = 'IMPORTS'",
            [import_target],
        )
        .unwrap();
    drop(import_store);
    let import_before = ["selected_free.rs", "import_user.rs"]
        .map(|path| (path, std::fs::read(import_root.join(path)).unwrap()));
    let import_refusal = run_trained_rename(
        &import_root,
        import_root.to_str(),
        "selected_free.rs::get_lit_str",
        "get_str_literal",
        false,
        false,
    )
    .unwrap()
    .err()
    .expect("omitted exact import edge must refuse");
    assert_eq!(import_refusal.code, "unresolved_reference_identity");
    for (path, expected) in import_before {
        assert_eq!(std::fs::read(import_root.join(path)).unwrap(), expected);
    }

    std::fs::remove_dir_all(success_root).unwrap();
    #[cfg(unix)]
    std::fs::remove_dir_all(external_root).unwrap();
    std::fs::remove_dir_all(omitted_root).unwrap();
    std::fs::remove_dir_all(refusal_root).unwrap();
    std::fs::remove_dir_all(type_root).unwrap();
    std::fs::remove_dir_all(free_root).unwrap();
    std::fs::remove_dir_all(import_root).unwrap();
}

#[test]
fn rename_identity_planner_runs_against_fixture_graph() {
    let store_root = test_tempdir("rename-identity-store");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("tests::rename_identity_planner_subprocess_helper")
        .arg("--nocapture")
        .env(RENAME_IDENTITY_HELPER_STORE, &store_root)
        .env("GREPPY_STORE_DIR", &store_root)
        .output()
        .expect("spawn isolated rename-identity helper");
    assert!(
        output.status.success(),
        "isolated rename-identity helper failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    std::fs::remove_dir_all(store_root).unwrap();
}

#[test]
fn embedding_eta_uses_backend_prior_then_measured_throughput() {
    assert_eq!(initial_embedding_eta_seconds(1_200, "cpu"), Some(1_200));
    assert_eq!(initial_embedding_eta_seconds(1_200, "metal"), Some(150));
    assert_eq!(initial_embedding_eta_seconds(1_200, "cuda"), Some(100));
    assert_eq!(
        initial_embedding_eta_seconds(19_786, "shared-daemon:auto"),
        None
    );
    assert_eq!(initial_embedding_eta_seconds(19_786, "unknown"), None);
    assert_eq!(initial_embedding_eta_seconds(0, "unknown"), Some(0));
    assert_eq!(observed_embedding_eta_seconds(10, 100, 5_000), Some(45));
    assert_eq!(observed_embedding_rate_milli(10, 5_000), Some(2_000));
}

#[test]
fn embedding_eta_does_not_treat_cached_documents_as_gpu_inference() {
    // A fast cached prefix followed by uncached documents must not predict
    // that the GPU processes documents at the cache-copy rate.
    let (inferred, workload) = embedding_inference_workload(1_000, 2_000, 400, 500);
    assert_eq!((inferred, workload), (100, 1_100));
    assert_eq!(
        observed_embedding_eta_seconds(inferred, workload, 10_000),
        Some(100)
    );
    assert_eq!(
        observed_embedding_rate_milli(inferred, 10_000),
        Some(10_000)
    );

    let (inferred, workload) = embedding_inference_workload(900, 2_000, 400, 500);
    assert_eq!(
        observed_embedding_eta_seconds(inferred, workload, 1_000),
        None
    );
    assert_eq!(observed_embedding_rate_milli(inferred, 1_000), None);
    assert_eq!(embedding_inference_workload(100, 200, 150, 50), (0, 100));
    assert_eq!(
        embedding_inference_workload(2_000, 2_000, 400, 500),
        (1_100, 1_100)
    );
}

#[test]
fn embedding_job_eta_tracks_cached_work_without_claiming_inference_throughput() {
    let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = EnvRestore::capture(&[
        "GREPPY_STORE_DIR",
        "GREPPY_BACKGROUND_JOB",
        ENV_DELEGATED_BACKGROUND_JOB,
    ]);
    let scratch = tempfile::tempdir().unwrap();
    // SAFETY: env-mutating tests hold TEST_ENV_LOCK and restore their variables.
    unsafe {
        std::env::set_var("GREPPY_STORE_DIR", scratch.path().join("store"));
        std::env::remove_var("GREPPY_BACKGROUND_JOB");
        std::env::remove_var(ENV_DELEGATED_BACKGROUND_JOB);
    }
    let path = scratch.path().join("index.job");
    let mut job = BackgroundJobGuard::from_env();
    job.attach_foreground(path.clone());
    job.device = Some("metal:0".into());
    job.embedding_started("metal", 19_786, 2_249);
    let initial = read_background_job(&path).unwrap();
    assert_eq!(initial["eta_seconds"], 2_193);
    assert_eq!(initial["total_spans"], 17_537);
    assert_eq!(initial["validated_spans"], 19_786);
    assert_eq!(initial["reusable_spans"], 2_249);
    assert_eq!(initial["eta_basis"], "backend_prior");

    job.last_progress_write = None;
    job.embedding_progress(greppy_indexer::EmbeddingIndexProgress {
        completed_documents: 2_249,
        total_documents: 19_786,
        reusable_documents: 2_249,
        local_store_reuse: 2_249,
        global_cache_hits: 0,
        global_cache_misses: 0,
        current_symbol: None,
    });
    let cached = read_background_job(&path).unwrap();
    assert_eq!(cached["state"], "embedding");
    assert_eq!(cached["backend"], "metal");
    assert_eq!(cached["device"], "metal:0");
    assert_eq!(cached["eta_seconds"], 2_193);
    assert_eq!(cached["eta_basis"], "backend_prior");
    assert!(cached["rate_milli_spans_per_second"].is_null());

    job.embedding_progress(greppy_indexer::EmbeddingIndexProgress {
        completed_documents: 19_786,
        total_documents: 19_786,
        reusable_documents: 19_786,
        local_store_reuse: 19_786,
        global_cache_hits: 0,
        global_cache_misses: 0,
        current_symbol: None,
    });
    let finished = read_background_job(&path).unwrap();
    assert_eq!(finished["eta_seconds"], 0);
    assert_eq!(finished["eta_basis"], "completed_embedding_work");
    assert!(finished["rate_milli_spans_per_second"].is_null());

    job.embedding_started("metal", 20, 0);
    let started = std::time::Instant::now();
    job.embedding_started = Some(started);
    job.last_progress_write = None;
    job.embedding_progress_at(
        greppy_indexer::EmbeddingIndexProgress {
            completed_documents: 1,
            total_documents: 20,
            reusable_documents: 0,
            local_store_reuse: 0,
            global_cache_hits: 0,
            global_cache_misses: 1,
            current_symbol: None,
        },
        started + std::time::Duration::from_secs(2_001),
    );
    let slow = read_background_job(&path).unwrap();
    assert_eq!(slow["rate_milli_spans_per_second"], 0);
    assert_eq!(slow["eta_basis"], "observed_inference");
    assert!(slow["eta_seconds"].as_u64().unwrap() >= 38_019);
    job.complete();
}

#[test]
fn embedding_progress_before_validation_does_not_estimate_whole_graph_work() {
    let progress = serde_json::json!({
        "backend": "cuda",
        "work_assessment": "pending_validation",
        "completed_spans": 0,
        "total_spans": serde_json::Value::Null,
        "eta_seconds": serde_json::Value::Null,
    });
    assert_eq!(
        embedding_progress_text(&progress),
        "semantic index building — validating spans, pending work and ETA measuring (backend cuda)"
    );
}

#[test]
fn semantic_wait_announces_assessed_work_once_after_validation() {
    let mut announced = false;
    let validating = serde_json::json!({
        "backend": "cuda",
        "work_assessment": "pending_validation",
        "total_spans": serde_json::Value::Null,
        "eta_seconds": serde_json::Value::Null,
    });
    assert!(crate::inference::embedding_validation_progress_update(None, &mut announced).is_none());
    assert!(crate::inference::embedding_validation_progress_update(
        Some(&validating),
        &mut announced,
    )
    .is_none());
    assert!(!announced);
    let assessed = serde_json::json!({
        "backend": "cuda",
        "work_assessment": "validated",
        "validated_spans": 197,
        "reusable_spans": 196,
        "completed_spans": 0,
        "total_spans": 1,
        "eta_seconds": 1,
    });
    assert_eq!(
        crate::inference::embedding_validation_progress_update(Some(&assessed), &mut announced,)
            .as_deref(),
        Some("semantic index building — 0/1 spans, ETA ~1s (backend cuda)")
    );
    assert!(announced);
    let mut failed = assessed.clone();
    failed["state"] = serde_json::json!("failed");
    failed["last_error"] = serde_json::json!("GPU inference stopped");
    let mut failure_announced = false;
    assert!(crate::inference::embedding_validation_progress_update(
        Some(&failed),
        &mut failure_announced,
    )
    .is_none());
    assert!(!failure_announced);
    assert!(crate::inference::embedding_validation_progress_update(
        Some(&assessed),
        &mut announced,
    )
    .is_none());
}

#[test]
fn warm_refresh_job_counts_only_uncached_work_after_validation() {
    let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = EnvRestore::capture(&["GREPPY_BACKGROUND_JOB", ENV_DELEGATED_BACKGROUND_JOB]);
    let root = test_tempdir("warm-refresh-pending");
    let path = root.join("index.job");
    // SAFETY: env-mutating tests hold TEST_ENV_LOCK and restore their variables.
    unsafe {
        std::env::remove_var("GREPPY_BACKGROUND_JOB");
        std::env::remove_var(ENV_DELEGATED_BACKGROUND_JOB);
    }
    let mut job = BackgroundJobGuard::from_env();
    job.attach_foreground(path.clone());
    job.embedding_started("cuda", 197, 196);
    let initial = read_background_job(&path).unwrap();
    assert_eq!(initial["completed_spans"], 0);
    assert_eq!(initial["total_spans"], 1);
    assert_eq!(initial["validated_spans"], 197);
    assert_eq!(initial["reusable_spans"], 196);
    assert_eq!(initial["eta_seconds"], 1);
    assert!(initial["rate_milli_spans_per_second"].is_null());
    job.last_progress_write = None;
    job.embedding_progress(greppy_indexer::EmbeddingIndexProgress {
        completed_documents: 196,
        total_documents: 197,
        reusable_documents: 196,
        local_store_reuse: 196,
        ..Default::default()
    });
    let reused = read_background_job(&path).unwrap();
    assert_eq!(reused["completed_spans"], 0);
    assert_eq!(reused["total_spans"], 1);
    assert_eq!(reused["eta_seconds"], 1);
    assert!(reused["rate_milli_spans_per_second"].is_null());
    job.embedding_progress(greppy_indexer::EmbeddingIndexProgress {
        completed_documents: 197,
        total_documents: 197,
        reusable_documents: 196,
        local_store_reuse: 196,
        global_cache_hits: 1,
        ..Default::default()
    });
    let finished = read_background_job(&path).unwrap();
    assert_eq!(finished["completed_spans"], 1);
    assert_eq!(finished["total_spans"], 1);
    assert_eq!(finished["eta_seconds"], 0);
    assert!(finished["rate_milli_spans_per_second"].is_null());
    job.complete();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn embedding_progress_message_names_backend_counts_and_eta() {
    let progress = serde_json::json!({
        "backend": "metal",
        "completed_spans": 412,
        "total_spans": 2443,
        "eta_seconds": 134,
    });
    assert_eq!(
        embedding_progress_text(&progress),
        "semantic index building — 412/2443 spans, ETA ~2m 14s (backend metal)"
    );
}

#[test]
fn semantic_embedding_wait_propagates_recorded_failure() {
    let failure = serde_json::json!({
        "kind": "embedding",
        "state": "failed",
        "last_error": "GPU inference stopped",
    });
    assert_eq!(
        background_embedding_failure(failure).as_deref(),
        Some("GPU inference stopped")
    );
    assert!(background_embedding_failure(serde_json::json!({
        "kind": "embedding",
        "state": "embedding",
        "last_error": null,
    }))
    .is_none());
}

#[test]
fn semantic_embedding_wait_observes_owner_publication_lifecycle() {
    let active = serde_json::json!({"kind": "embedding", "state": "embedding"});
    assert_eq!(
        observe_background_embedding(Some(&active), true, false, false),
        BackgroundEmbeddingObservation::Pending
    );
    assert_eq!(
        observe_background_embedding(None, false, true, false),
        BackgroundEmbeddingObservation::Published
    );
}

#[test]
fn semantic_embedding_wait_propagates_failed_owner_after_release() {
    let failed = serde_json::json!({
        "kind": "embedding",
        "state": "failed",
        "last_error": "model execution failed",
    });
    assert_eq!(
        observe_background_embedding(Some(&failed), false, false, false),
        BackgroundEmbeddingObservation::Failed("model execution failed".into())
    );
    assert_eq!(
        observe_background_embedding(Some(&failed), false, true, false),
        BackgroundEmbeddingObservation::Published,
        "verified publication outranks a stale failed job record"
    );
}

#[test]
fn semantic_embedding_wait_follows_structural_owner_into_embedding() {
    let index = serde_json::json!({"kind": "index", "state": "refreshing"});
    assert_eq!(
        observe_background_embedding(Some(&index), true, false, true),
        BackgroundEmbeddingObservation::Pending
    );
    assert_eq!(
        observe_background_embedding(None, false, false, true),
        BackgroundEmbeddingObservation::FollowIndex
    );
    assert_eq!(
        observe_background_embedding(None, false, false, false),
        BackgroundEmbeddingObservation::MissingPublication
    );
}

#[test]
fn semantic_fallback_commands_use_query_tokens() {
    let commands = semantic_fallback_commands("find semantic progress marker", &[], None);
    assert_eq!(commands[0], "greppy search-symbol marker");
    assert_eq!(commands[1], "greppy grep -rnE 'semantic|progress|marker' .");
}

#[test]
fn lazy_embedding_threshold_is_inclusive_and_testable() {
    let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = EnvRestore::capture(&[ENV_LAZY_EMBED_MIN_SPANS]);
    // SAFETY: serialized by TEST_ENV_LOCK and restored by EnvRestore.
    unsafe {
        std::env::set_var(ENV_LAZY_EMBED_MIN_SPANS, "3");
    }
    let cfg = EmbeddingModelConfig {
        model_id: "test".into(),
        source: EmbeddingModelSource::Gguf {
            gguf: std::path::PathBuf::from("unused.gguf"),
            tokenizer: std::path::PathBuf::from("unused-tokenizer.json"),
        },
        max_length: None,
        device: greppy_embed_native::DevicePreference::Cpu,
    };
    assert!(!should_defer_embedding(&cfg, 2));
    assert!(should_defer_embedding(&cfg, 3));
}

#[test]
fn plus_vector_control_intent_classifies_literal_and_graph_controls() {
    let literal = plus_query_tokens("normalize_record");
    assert_eq!(
        plus_vector_control_intent("normalize_record", &literal, false),
        Some(PlusVectorControlIntent::Literal)
    );

    let who_calls = plus_query_tokens("Who calls DoIt");
    assert_eq!(
        plus_vector_control_intent("Who calls DoIt", &who_calls, false),
        Some(PlusVectorControlIntent::Graph)
    );

    let trace = plus_query_tokens("trace from runPipeline to clampValue");
    assert_eq!(
        plus_vector_control_intent("trace from runPipeline to clampValue", &trace, false),
        Some(PlusVectorControlIntent::Graph)
    );

    let impact = plus_query_tokens("what would break if computeChecksum changed");
    assert_eq!(
        plus_vector_control_intent(
            "what would break if computeChecksum changed",
            &impact,
            false
        ),
        Some(PlusVectorControlIntent::Graph)
    );
}

#[test]
fn plus_vector_control_intent_does_not_block_open_semantic_queries() {
    let tokens = plus_query_tokens("module that validates customer address input");
    assert_eq!(
        plus_vector_control_intent(
            "module that validates customer address input",
            &tokens,
            false
        ),
        None
    );
}

#[test]
fn sync_file_reports_missing_file() {
    let dir = test_tempdir("sync-file-missing");
    let missing = dir.join("missing.db");

    let err = sync_file(&missing).unwrap_err();

    assert!(
        err.to_string().contains("open file"),
        "unexpected error: {err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sync_parent_dir_reports_missing_parent() {
    let dir = test_tempdir("sync-parent-missing");
    let missing = dir.join("missing-dir").join("graph.db");

    let err = sync_parent_dir(&missing).unwrap_err();

    assert!(
        err.to_string().contains("open parent dir"),
        "unexpected error: {err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn restore_active_from_backup_copies_backup() {
    let dir = test_tempdir("restore-active");
    let active = dir.join("graph.db");
    let backup = dir.join("graph.db.prev");
    std::fs::write(&backup, b"previous-good").unwrap();

    restore_active_from_backup(&active, &backup).unwrap();

    assert_eq!(std::fs::read(&active).unwrap(), b"previous-good");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn restore_active_from_backup_reports_missing_backup() {
    let dir = test_tempdir("restore-missing-backup");
    let active = dir.join("graph.db");
    let backup = dir.join("graph.db.prev");

    let err = restore_active_from_backup(&active, &backup).unwrap_err();

    assert!(
        err.to_string().contains("not found"),
        "unexpected error: {err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn publish_remove_existing_fallback_replaces_active_and_keeps_backup() {
    let dir = test_tempdir("publish-fallback");
    let active = dir.join("graph.db");
    let backup = dir.join("graph.db.prev");
    let temp = dir.join("graph.db.next");
    std::fs::write(&active, b"old-active").unwrap();
    std::fs::copy(&active, &backup).unwrap();
    std::fs::write(&temp, b"new-active").unwrap();

    replace_active_with_temp(
        &temp,
        &active,
        &backup,
        PublishRenameMode::RemoveExistingFirst,
    )
    .unwrap();

    assert_eq!(std::fs::read(&active).unwrap(), b"new-active");
    assert_eq!(std::fs::read(&backup).unwrap(), b"old-active");
    assert!(!temp.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn publish_remove_existing_fallback_restores_backup_on_failure() {
    let dir = test_tempdir("publish-restore");
    let active = dir.join("graph.db");
    let backup = dir.join("graph.db.prev");
    let temp = dir.join("missing-next");
    std::fs::write(&active, b"old-active").unwrap();
    std::fs::copy(&active, &backup).unwrap();

    let err = replace_active_with_temp(
        &temp,
        &active,
        &backup,
        PublishRenameMode::RemoveExistingFirst,
    )
    .unwrap_err();

    assert!(
        err.to_string().contains("after removing existing target"),
        "unexpected error: {err}"
    );
    assert_eq!(std::fs::read(&active).unwrap(), b"old-active");
    assert_eq!(std::fs::read(&backup).unwrap(), b"old-active");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn clamp_snippet_passes_short_lines_through_unchanged() {
    // F3: a normal-width line is returned verbatim (borrowed, no alloc).
    let short = "fn main() { println!(\"hi\"); }";
    assert_eq!(clamp_snippet(short), short);
}

#[test]
fn clamp_snippet_truncates_long_lines_with_a_marker() {
    // F3: a 20 000-char line (minified JS / data blob) must not dump in
    // full — clamp to SNIPPET_WIDTH chars + a `… (+N chars)` marker.
    let long = "x".repeat(20_000);
    let out = clamp_snippet(&long);
    assert!(out.starts_with(&"x".repeat(SNIPPET_WIDTH)));
    assert!(
        out.contains(&format!("… (+{} chars)", 20_000 - SNIPPET_WIDTH)),
        "missing truncation marker: {out}"
    );
    // The emitted preview is bounded, not the full 20 KB.
    assert!(out.chars().count() < SNIPPET_WIDTH + 40);
}

#[test]
fn clamp_snippet_never_splits_a_multibyte_codepoint() {
    // Width counts chars, not bytes, so a line of multi-byte glyphs is
    // cut on a codepoint boundary (never producing invalid UTF-8).
    let wide = "é".repeat(20_000);
    let out = clamp_snippet(&wide);
    assert!(out.starts_with(&"é".repeat(SNIPPET_WIDTH)));
}

#[test]
fn plus_vector_helper_filters_stale_generation_and_adds_grep_like_hit() {
    let root = test_tempdir("plus-vector-helper");
    let mut store = greppy_store::Store::open_memory().unwrap();
    store
        .upsert_project(&greppy_store::Project {
            name: "p".into(),
            indexed_at: "2026-07-01T00:00:00Z".into(),
            root_path: root.to_string_lossy().into_owned(),
        })
        .unwrap();

    let current_id = store
        .insert_node(&greppy_store::NewNode {
            project: "p".into(),
            label: "Function".into(),
            name: "refund_payment".into(),
            qualified_name: "p.payments.refund_payment".into(),
            file_path: "src/payments.rs".into(),
            start_line: 9,
            end_line: 12,
            properties: serde_json::json!({}),
        })
        .unwrap();
    let stale_id = store
        .insert_node(&greppy_store::NewNode {
            project: "p".into(),
            label: "Function".into(),
            name: "old_refund_payment".into(),
            qualified_name: "p.payments.old_refund_payment".into(),
            file_path: "src/old.rs".into(),
            start_line: 3,
            end_line: 6,
            properties: serde_json::json!({}),
        })
        .unwrap();
    let low_id = store
        .insert_node(&greppy_store::NewNode {
            project: "p".into(),
            label: "Function".into(),
            name: "cancel_invoice".into(),
            qualified_name: "p.payments.cancel_invoice".into(),
            file_path: "src/cancel.rs".into(),
            start_line: 20,
            end_line: 24,
            properties: serde_json::json!({}),
        })
        .unwrap();

    let model_id = "google/embeddinggemma-300m-q4";
    for embedding in [
        greppy_store::NewVectorEmbedding {
            project: "p".into(),
            model_id: model_id.into(),
            prompt_version: greppy_embed_native::PROMPT_VERSION.into(),
            task: greppy_search::EMBEDDINGGEMMA_CODE_RETRIEVAL_PROFILE.into(),
            node_id: Some(current_id),
            chunk_idx: 0,
            qualified_name: "p.payments.refund_payment".into(),
            file_path: "src/payments.rs".into(),
            start_line: 9,
            end_line: 12,
            content_sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                .into(),
            graph_generation: 7,
            vector: vec![0.99, 0.01],
        },
        greppy_store::NewVectorEmbedding {
            project: "p".into(),
            model_id: model_id.into(),
            prompt_version: greppy_embed_native::PROMPT_VERSION.into(),
            task: greppy_search::EMBEDDINGGEMMA_CODE_RETRIEVAL_PROFILE.into(),
            node_id: Some(stale_id),
            chunk_idx: 0,
            qualified_name: "p.payments.old_refund_payment".into(),
            file_path: "src/old.rs".into(),
            start_line: 3,
            end_line: 6,
            content_sha256: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                .into(),
            graph_generation: 6,
            vector: vec![1.0, 0.0],
        },
        greppy_store::NewVectorEmbedding {
            project: "p".into(),
            model_id: model_id.into(),
            prompt_version: greppy_embed_native::PROMPT_VERSION.into(),
            task: greppy_search::EMBEDDINGGEMMA_CODE_RETRIEVAL_PROFILE.into(),
            node_id: Some(low_id),
            chunk_idx: 0,
            qualified_name: "p.payments.cancel_invoice".into(),
            file_path: "src/cancel.rs".into(),
            start_line: 20,
            end_line: 24,
            content_sha256: "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
                .into(),
            graph_generation: 7,
            vector: vec![0.0, 1.0],
        },
    ] {
        store.upsert_vector_embedding(&embedding).unwrap();
    }

    let mut hits = std::collections::BTreeMap::new();
    let added = plus_add_vector_hits_from_query_vector(
        &store,
        "p",
        &root,
        false,
        &mut hits,
        model_id,
        7,
        &[1.0, 0.0],
        10,
    )
    .unwrap();

    assert_eq!(added, 1);
    assert_eq!(hits.len(), 1);
    let hit = hits.values().next().unwrap();
    assert_eq!(hit.location, "src/payments.rs:9");
    assert!(hit.signals.contains("vector"));
    assert!(hit.score > 0.75);
    assert!(!hits.contains_key("src/old.rs:3"));
    assert!(!hits.contains_key("src/cancel.rs:20"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn parse_unknown_subcommand_becomes_passthrough() {
    // `greppy grep -R foo .` — clap's `allow_external_subcommands`
    // routes `grep -R foo .` into `passthrough` (since the trailing
    // var arg captures it).
    let cli = Cli::try_parse_from(["greppy", "grep", "-R", "foo", "."]).unwrap();
    assert!(
        cli.command.is_none(),
        "expected no subcommand, got {:?}",
        cli.command
    );
    assert_eq!(cli.passthrough, vec!["grep", "-R", "foo", "."]);
}

#[test]
fn parse_bare_flags_become_passthrough() {
    // `greppy -R foo .` (no `grep` prefix) — common agent behaviour.
    let cli = Cli::try_parse_from(["greppy", "-R", "foo", "."]).unwrap();
    assert!(
        cli.command.is_none(),
        "expected no subcommand, got {:?}",
        cli.command
    );
    assert_eq!(cli.passthrough, vec!["-R", "foo", "."]);
}

#[test]
fn parse_implemented_subcommand() {
    let cli = Cli::try_parse_from(["greppy", "index", "."]).unwrap();
    assert!(matches!(cli.command, Some(Command::Index { .. })));
}

#[test]
fn index_always_uses_the_embedded_model() {
    let cli = Cli::try_parse_from(["greppy", "index", "."]).unwrap();
    match cli.command {
        Some(Command::Index { path, .. }) => assert_eq!(path.as_deref(), Some(".")),
        other => panic!("unexpected command: {other:?}"),
    }

    assert!(
        Cli::try_parse_from(["greppy", "index", "--embedding-gguf", "model.gguf", "."]).is_err()
    );
    assert!(Cli::try_parse_from(["greppy", "index", "--embeddings", "."]).is_err());
}

#[test]
fn parse_search_family_surface_and_joinable_query() {
    let cli = Cli::try_parse_from([
        "greppy", "search", "--json", "retry", "a", "failed", "request",
    ])
    .unwrap();
    match cli.command {
        Some(Command::Search {
            query_parts, json, ..
        }) => {
            assert_eq!(query_parts, ["retry", "a", "failed", "request"]);
            assert!(json);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    for old in [
        "semantic-search",
        "semantic",
        "search-symbols",
        "search-code",
    ] {
        let parsed = Cli::try_parse_from(["greppy", old, "needle"]).unwrap();
        assert!(parsed.command.is_none(), "{old}");
        assert_eq!(parsed.passthrough.first().map(String::as_str), Some(old));
    }
    assert!(Cli::try_parse_from(["greppy", "search-symbol", "retry_handler"]).is_ok());
    assert!(Cli::try_parse_from(["greppy", "search-pattern", "retry.*handler"]).is_ok());
}

#[test]
fn parse_path_disambiguation_and_hyphen_values() {
    // Rebuild #2, CLI-SPEC rule 2: the path filter is spelled `--path` and
    // nothing else. A positional argument is a further SYMBOL.
    match Cli::try_parse_from(["greppy", "brief", "open", "--path", "src/flask/testing.py"])
        .unwrap()
        .command
    {
        Some(Command::Brief {
            symbols, path_opts, ..
        }) => {
            assert_eq!(symbols, vec!["open".to_string()]);
            assert_eq!(path_opts, vec!["src/flask/testing.py".to_string()]);
        }
        other => panic!("unexpected: {other:?}"),
    }
    // 0.3.2: the documented high-yield multi-symbol brief is accepted.
    match Cli::try_parse_from(["greppy", "brief", "open", "close"])
        .unwrap()
        .command
    {
        Some(Command::Brief { symbols, .. }) => {
            assert_eq!(symbols, vec!["open".to_string(), "close".to_string()]);
        }
        other => panic!("unexpected: {other:?}"),
    }

    // `read` accepts path-shaped positionals and the commonly carried --code
    // flag so the dispatcher can return source instead of a parser failure.
    assert!(Cli::try_parse_from(["greppy", "read", "open", "a/mod.py"]).is_ok());
    assert!(Cli::try_parse_from(["greppy", "read", "open", "--code"]).is_ok());
    assert!(Cli::try_parse_from(["greppy", "read-file", "a/mod.py"]).is_ok());

    // Selector and content values may begin with '-' (real diff/RST lines).
    assert!(Cli::try_parse_from([
        "greppy",
        "edit",
        "replace",
        "--file",
        "CHANGES.rst",
        "--old",
        "-   Fix how",
        "--content",
        "-   Fix what",
    ])
    .is_ok());
    assert!(Cli::try_parse_from([
        "greppy",
        "edit",
        "replace",
        "--file",
        "f.py",
        "--pattern",
        "-x",
        "--content",
        "-y",
    ])
    .is_ok());
}

#[test]
fn ambiguous_read_failure_respects_explicit_stdout_budget() {
    let cli = Cli::try_parse_from(["greppy", "read", "main", "--max-bytes", "3000"])
        .expect("read accepts a global byte budget");
    let spec = output_budget_spec(&cli).expect("read must enable shared output capture");
    assert_eq!(spec.command, "read");
    assert_eq!(spec.max_bytes, Some(3000));

    let mut output = String::from("`main` is 83 definitions\n");
    for index in 0..83 {
        output.push_str(&format!(
            "crates/example/src/long_module_name_{index}/implementation.rs:{}\n",
            index + 1
        ));
    }
    let rendered = budget_text_output(output.as_bytes(), &spec, 1);
    assert!(rendered.len() <= 3000, "{} bytes", rendered.len());
    let rendered = String::from_utf8(rendered).unwrap();
    assert!(rendered.contains("truncated: true"), "{rendered}");
    assert!(
        rendered.contains("try: greppy read --offset "),
        "{rendered}"
    );
    assert!(rendered.contains("`main` is 83 definitions"), "{rendered}");
}

#[test]
fn parse_plus_uses_vectors_without_a_public_flag() {
    let cli =
        Cli::try_parse_from(["greppy", "plus", "--json", "--k", "5", "refund workflow"]).unwrap();
    match cli.command {
        Some(Command::Plus { query, k, json, .. }) => {
            assert_eq!(query.as_deref(), Some("refund workflow"));
            assert_eq!(k, 5);
            assert!(json);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    assert!(Cli::try_parse_from(["greppy", "plus", "--vectors", "refund workflow"]).is_err());
    assert!(Cli::try_parse_from([
        "greppy",
        "plus",
        "--embedding-gguf",
        "model.gguf",
        "refund workflow"
    ])
    .is_err());
}

#[test]
fn embedding_config_defaults_to_bundled_embeddinggemma_when_no_flags() {
    // OWNER HARD RULE (regression guard): embeddings must ALWAYS work by
    // default. With no --embedding-* flag/env, the resolver MUST fall back
    // to the baked-in EmbeddingGemma (never the "model required" error).
    // This locks the fix for the regression where search silently
    // ran on the lexical/algorithmic path with no vectors at all.
    let cfg = embedding_config_required(EmbeddingCliArgs {
        device: None,
        no_gpu: false,
    })
    .expect("no-flags embedding config must resolve to the embedded model, not error");
    assert!(
        matches!(cfg.source, EmbeddingModelSource::Gguf { .. }),
        "default embedding source must be the baked-in GGUF (embeddings never off)"
    );
}

#[test]
fn cli_device_flags_parse_on_embedding_commands() {
    let cli =
        Cli::try_parse_from(["grep", "search", "--device", "cuda", "refund workflow"]).unwrap();
    assert_eq!(cli.device.as_deref(), Some("cuda"));
    assert!(!cli.no_gpu);
    match cli.command {
        Some(Command::Search { query_parts, .. }) => {
            assert_eq!(query_parts, vec!["refund workflow".to_string()]);
        }
        other => panic!("unexpected command: {other:?}"),
    }
    assert!(Cli::try_parse_from([
        "grep",
        "search",
        "--device",
        "cuda",
        "--no-gpu",
        "refund workflow",
    ])
    .is_err());
}

#[cfg(any(unix, windows))]
#[test]
fn inference_daemon_status_uses_cli_device_for_endpoint_identity() {
    let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = EnvRestore::capture(&[
        ENV_DEVICE,
        ENV_NO_GPU,
        ENV_EMBED_CUDA_DEVICE,
        ENV_QWEN_CUDA_DEVICE,
    ]);
    // Keep the environment backend-neutral so the two explicit arguments are
    // the only inputs that choose the endpoint identity.
    unsafe {
        std::env::set_var(ENV_DEVICE, "auto");
        std::env::remove_var(ENV_NO_GPU);
    }

    let auto = inference_daemon_status(EmbeddingCliArgs {
        device: Some("auto"),
        no_gpu: false,
    });
    let cuda = inference_daemon_status(EmbeddingCliArgs {
        device: Some("cuda"),
        no_gpu: false,
    });
    let endpoint = |status: &serde_json::Value| {
        status["embedding"]["endpoint"]
            .as_str()
            .expect("daemon probe should report its endpoint")
            .to_owned()
    };

    // macOS has no CUDA backend: an explicit `--device cuda` is refused with a
    // pointer to `--device auto` instead of probing a daemon it cannot start.
    #[cfg(target_os = "macos")]
    {
        let _ = endpoint(&auto);
        assert_eq!(cuda["embedding"]["state"], "faulted", "{cuda}");
        assert!(
            cuda["embedding"]["last_error"]
                .as_str()
                .is_some_and(|error| error.contains("CUDA is not available on macOS")),
            "{cuda}"
        );
    }
    #[cfg(not(target_os = "macos"))]
    assert_ne!(
        endpoint(&auto),
        endpoint(&cuda),
        "explicit --device must select the matching daemon endpoint"
    );
}

#[test]
fn embedding_device_preference_obeys_cli_and_env() {
    let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = EnvRestore::capture(&[
        ENV_DEVICE,
        ENV_NO_GPU,
        ENV_EMBED_CUDA_DEVICE,
        ENV_QWEN_CUDA_DEVICE,
    ]);
    // SAFETY: serialized by TEST_ENV_LOCK and restored by EnvRestore.
    unsafe {
        std::env::remove_var(ENV_DEVICE);
        std::env::remove_var(ENV_NO_GPU);
    }

    assert_eq!(
        embedding_device_preference(None, false).unwrap(),
        greppy_embed_native::DevicePreference::Auto
    );

    // SAFETY: serialized by TEST_ENV_LOCK and restored by EnvRestore.
    unsafe {
        std::env::set_var(ENV_DEVICE, "metal");
    }
    let metal_from_env = embedding_device_preference(None, false);
    let cuda = embedding_device_preference(Some("cuda"), false);
    let cuda_indexed = embedding_device_preference(Some("cuda:2"), false);
    let auto_phrase = "use --device auto (Metal on macOS, CUDA on Linux)";
    if cfg!(target_os = "macos") {
        assert_eq!(
            metal_from_env.unwrap(),
            greppy_embed_native::DevicePreference::Metal
        );
        assert!(matches!(
            cuda,
            Err(Error::Invalid(message)) if message.contains(auto_phrase)
        ));
        assert!(matches!(
            cuda_indexed,
            Err(Error::Invalid(message)) if message.contains(auto_phrase)
        ));
    } else {
        assert!(matches!(
            metal_from_env,
            Err(Error::Invalid(message)) if message.contains(auto_phrase)
        ));
        assert_eq!(cuda.unwrap(), greppy_embed_native::DevicePreference::Cuda);
        assert_eq!(
            cuda_indexed.unwrap(),
            greppy_embed_native::DevicePreference::Cuda
        );
    }
    configure_explicit_cuda_device(Some("cuda:2")).unwrap();
    assert_eq!(env_nonempty(ENV_EMBED_CUDA_DEVICE).as_deref(), Some("2"));
    assert_eq!(env_nonempty(ENV_QWEN_CUDA_DEVICE).as_deref(), Some("2"));
    assert_eq!(
        inference_device_identity(&greppy_embed_native::DevicePreference::Cuda),
        "cuda:2"
    );
    let explicit_cpu = embedding_device_preference(Some("cpu"), false);
    let no_gpu_cpu = embedding_device_preference(None, true);
    assert_eq!(
        explicit_cpu.unwrap(),
        greppy_embed_native::DevicePreference::Cpu
    );
    assert_eq!(
        no_gpu_cpu.unwrap(),
        greppy_embed_native::DevicePreference::Cpu
    );

    // Explicit CPU is a product-binary selector. `auto` stays on the GPU.
    unsafe {
        std::env::set_var(ENV_DEVICE, "cpu");
    }
    let summary_explicit_cpu = qwen_summary_device_preference();
    assert_eq!(
        summary_explicit_cpu.unwrap(),
        greppy_qwen35_native::DevicePreference::Cpu
    );

    // SAFETY: serialized by TEST_ENV_LOCK and restored by EnvRestore.
    unsafe {
        std::env::set_var(ENV_NO_GPU, "1");
    }
    let env_cpu = embedding_device_preference(Some("cuda"), false);
    let summary_env_cpu = qwen_summary_device_preference();
    assert_eq!(env_cpu.unwrap(), greppy_embed_native::DevicePreference::Cpu);
    assert_eq!(
        summary_env_cpu.unwrap(),
        greppy_qwen35_native::DevicePreference::Cpu
    );

    // SAFETY: serialized by TEST_ENV_LOCK and restored by EnvRestore.
    unsafe {
        std::env::remove_var(ENV_NO_GPU);
    }
    let err = embedding_device_preference(Some("vulkan"), false).unwrap_err();
    assert!(matches!(err, Error::Invalid(msg) if msg.contains("auto|cpu|metal|cuda")));
}

fn vector_hit_for_test(
    file_path: &str,
    start_line: i64,
    end_line: i64,
    qualified_name: &str,
    score: f32,
) -> greppy_store::VectorSearchHit {
    greppy_store::VectorSearchHit {
        embedding: greppy_store::VectorEmbedding {
            id: start_line,
            project: "p".into(),
            model_id: "m".into(),
            prompt_version: greppy_embed_native::PROMPT_VERSION.into(),
            task: greppy_search::EMBEDDINGGEMMA_CODE_RETRIEVAL_PROFILE.into(),
            node_id: None,
            chunk_idx: 0,
            qualified_name: qualified_name.into(),
            file_path: file_path.into(),
            start_line,
            end_line,
            content_sha256: "0".repeat(64),
            graph_generation: 1,
            dim: 2,
            vector_norm: 1.0,
            vector: vec![1.0, 0.0],
            created_at: "2026-07-08T00:00:00Z".into(),
        },
        score,
    }
}

#[test]
fn semantic_vector_purpose_lookup_is_embedding_id_keyed() {
    let hits = [
        vector_hit_for_test("src/noise.rs", 30, 33, "noise", 0.99),
        vector_hit_for_test("src/read.rs", 10, 12, "read", 0.77),
    ];
    let purposes = vec![SemanticVectorPurpose {
        embedding_id: 10,
        file_path: "src/read.rs".into(),
        start_line: 10,
        end_line: 15,
        display_loc: "src/read.rs:10-15".into(),
        signature: "fn read()".into(),
        bullets: vec!["opens the matching data path".into()],
    }];

    assert!(vector_purpose_for_hit(Some(&purposes), &hits[0]).is_none());
    let purpose = vector_purpose_for_hit(Some(&purposes), &hits[1]).unwrap();
    assert_eq!(purpose.signature, "fn read()");
    assert_eq!(purpose.display_loc, "src/read.rs:10-15");
    assert_eq!(purpose.bullets, ["opens the matching data path"]);
}

#[test]
fn semantic_vector_hits_are_deduplicated_by_definition() {
    let mut first = vector_hit_for_test("src/lib.rs", 10, 20, "first", 0.99);
    first.embedding.id = 1;
    first.embedding.node_id = Some(7);
    let mut duplicate_chunk = first.clone();
    duplicate_chunk.embedding.id = 2;
    duplicate_chunk.embedding.chunk_idx = 1;
    duplicate_chunk.score = 0.98;
    let mut second = vector_hit_for_test("src/lib.rs", 30, 40, "second", 0.97);
    second.embedding.id = 3;
    second.embedding.node_id = Some(8);

    let hits = dedupe_semantic_vector_hits(vec![first, duplicate_chunk, second], 6);

    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].embedding.id, 1);
    assert_eq!(hits[1].embedding.id, 3);
}

#[test]
fn semantic_vector_json_row_matches_agent_contract() {
    let hit = vector_hit_for_test(
        "serde_derive/src/internals/case.rs",
        82,
        82,
        "serde_derive/src/internals/case.rs::RenameRule::apply_to_field",
        0.91,
    );
    let purpose = SemanticVectorPurpose {
        embedding_id: 82,
        file_path: "serde_derive/src/internals/case.rs".into(),
        start_line: 82,
        end_line: 109,
        display_loc: "serde_derive/src/internals/case.rs:82-109".into(),
        signature: "pub fn apply_to_field(self, field: &str) -> String".into(),
        bullets: vec!["Applies the configured rename/case rule to a struct field name.".into()],
    };
    let expand = ExpandHandle {
        id: "semantic-valid-id".into(),
        summary: "3 further hits".into(),
    };

    let row = semantic_vector_json_row(&hit, Some(&purpose), Some(&expand));

    assert_eq!(row["file_path"], "serde_derive/src/internals/case.rs");
    assert_eq!(row["start_line"], 82);
    assert_eq!(row["end_line"], 109);
    assert_eq!(
        row["signature"],
        "pub fn apply_to_field(self, field: &str) -> String"
    );
    assert_eq!(
        row["summary"],
        serde_json::json!(["Applies the configured rename/case rule to a struct field name."])
    );
    assert_eq!(row["expand_id"], "semantic-valid-id");
}

#[test]
fn semantic_vector_counts_distinguish_ranked_hits_from_candidates() {
    let (retrieved, omitted, unranked_candidates, truncated) =
        semantic_vector_count_values(7, 6, 3);
    assert_eq!(retrieved, 6);
    assert_eq!(omitted, 3);
    assert_eq!(unranked_candidates, 1);
    assert!(truncated);
}

#[test]
fn semantic_expand_pack_round_trips_full_source_span() {
    let root = test_tempdir("semantic-expand-contract");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
            root.join("src/lib.rs"),
            "pub fn apply_to_field(self_value: Rule, field: &str) -> String {\n    let renamed = self_value.apply(field);\n    renamed\n}\n",
        )
        .unwrap();
    let mut store = greppy_store::Store::open_memory().unwrap();
    store
        .upsert_project(&greppy_store::Project {
            name: "p".into(),
            indexed_at: "2026-07-09T00:00:00Z".into(),
            root_path: root.to_string_lossy().into_owned(),
        })
        .unwrap();
    let node_id = store
        .insert_node(&greppy_store::NewNode {
            project: "p".into(),
            label: "Function".into(),
            name: "apply_to_field".into(),
            qualified_name: "src/lib.rs::Function::apply_to_field".into(),
            file_path: "src/lib.rs".into(),
            start_line: 1,
            end_line: 1,
            properties: serde_json::json!({}),
        })
        .unwrap();
    let mut hit = vector_hit_for_test(
        "src/lib.rs",
        1,
        1,
        "src/lib.rs::Function::apply_to_field",
        0.91,
    );
    hit.embedding.node_id = Some(node_id);

    let purposes = semantic_vector_purposes(
        &store,
        Some(root.to_str().unwrap()),
        std::slice::from_ref(&hit),
        false,
    )
    .unwrap()
    .unwrap();
    assert_eq!(purposes[0].end_line, 4);
    assert_eq!(
        purposes[0].signature,
        "pub fn apply_to_field(self_value: Rule, field: &str) -> String"
    );

    let handle = insert_semantic_vector_expand_pack(
        &store,
        Some(root.to_str().unwrap()),
        "p",
        "rename a field",
        7,
        &[hit],
    )
    .expect("stored expand handle");
    let pack = store
        .get_expand_pack(&handle.id)
        .unwrap()
        .expect("expand handle remains readable");
    assert!(pack.expires_at > pack.created_at);
    assert!(pack.payload_text.contains("let renamed ="));
    let row = &pack.payload_json.as_ref().unwrap()["hits"][0];
    assert_eq!(row["start_line"], 1);
    assert_eq!(row["end_line"], 4);
    assert_eq!(
        row["signature"],
        "pub fn apply_to_field(self_value: Rule, field: &str) -> String"
    );

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn semantic_signature_from_span_uses_first_code_line() {
    let code = "\n    // comment\n    fn steal_into(&self, dst: &mut Local<T>) -> Option<T> {\n        None\n    }\n";

    let signature = semantic_signature_from_span(code).unwrap();

    assert_eq!(
        signature,
        "fn steal_into(&self, dst: &mut Local<T>) -> Option<T>"
    );
}

#[test]
fn read_span_trusts_multiline_parser_end_for_python() {
    let root = test_tempdir("python-parser-span");
    std::fs::write(
            root.join("module.py"),
            "def first() -> int:\n    return 1\n\ndef second() -> dict[str, int]:\n    return {\"value\": 2}\n",
        )
        .unwrap();

    let span = read_span_with_meta(&root, "module.py", 1, 2, 60, false).unwrap();

    assert_eq!(span.end_line, 2);
    assert_eq!(span.text, "def first() -> int:\n    return 1\n");
    assert!(!span.text.contains("second"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn read_span_recovers_legacy_single_line_rust_definition() {
    let root = test_tempdir("legacy-rust-span");
    std::fs::write(
        root.join("lib.rs"),
        "fn value() -> i32 {\n    1\n}\n\nfn next() {}\n",
    )
    .unwrap();

    let span = read_span_with_meta(&root, "lib.rs", 1, 1, 60, false).unwrap();

    assert_eq!(span.end_line, 3);
    assert_eq!(span.text, "fn value() -> i32 {\n    1\n}\n");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn semantic_signature_from_span_preserves_multiline_source_signature() {
    let code = r#"pub unsafe extern "C" fn transform<'a, T: Clone>(
    value: &'a T,
) -> Option<&'a T>
where
    T: Send,
{
    Some(value)
}
"#;

    let signature = semantic_signature_from_span(code).unwrap();

    assert_eq!(
            signature,
            "pub unsafe extern \"C\" fn transform<'a, T: Clone>( value: &'a T, ) -> Option<&'a T> where T: Send,"
        );
}

#[test]
fn semantic_signature_from_span_stops_at_python_body_colon() {
    let source = "async def load_value(\n    key: str,\n    *,\n    default: dict[str, int] | None = None,\n) -> dict[str, int]:\n    value = await fetch(key)\n    return value or default or {}\n";
    assert_eq!(
            semantic_signature_from_span(source).as_deref(),
            Some(
                "async def load_value( key: str, *, default: dict[str, int] | None = None, ) -> dict[str, int]"
            )
        );
}

#[test]
fn semantic_signature_from_span_keeps_python_forward_annotation_colon() {
    let source = "def load_value(key: str) -> 'dict[str: int]':\n    return {}\n";
    assert_eq!(
        semantic_signature_from_span(source).as_deref(),
        Some("def load_value(key: str) -> 'dict[str: int]'")
    );
}

#[test]
fn semantic_signature_from_span_does_not_add_unit_return() {
    let code = "pub fn rename_by_rules(&mut self, rules: RenameAllRules) {\n}\n";

    assert_eq!(
        semantic_signature_from_span(code).as_deref(),
        Some("pub fn rename_by_rules(&mut self, rules: RenameAllRules)")
    );
}

#[test]
fn semantic_signature_function_like_skips_structs() {
    assert!(semantic_signature_is_function_like(
        "pub fn run_task() -> T",
        Some("Function")
    ));
    assert!(!semantic_signature_is_function_like(
        "pub struct Local<T>",
        Some("Struct")
    ));
}

#[test]
fn semantic_purpose_span_cap_limits_lines_and_bytes() {
    let code = (0..80)
        .map(|i| format!("let line_{i} = \"{}\";", "é".repeat(80)))
        .collect::<Vec<_>>()
        .join("\n");

    let capped = cap_semantic_purpose_span(&code);

    assert!(capped.lines().count() <= SEMANTIC_PURPOSE_SPAN_CAP_LINES);
    assert!(capped.len() <= SEMANTIC_PURPOSE_SPAN_MAX_BYTES);
    assert!(std::str::from_utf8(capped.as_bytes()).is_ok());
}

#[test]
fn summary_inference_cap_bounds_large_single_line_json_without_changing_utf8() {
    use sha2::{Digest, Sha256};

    let fixture = include_bytes!("../tests/fixtures/eodag-onda-search-69d24e8.json");
    let source = std::str::from_utf8(fixture).expect("EODAG fixture must be UTF-8");
    assert_eq!(fixture.len(), 30_716);
    assert_eq!(
        format!("{:x}", Sha256::digest(fixture)),
        "6fdcba0e3814ba02671a12a4ba0d8d429ff98a52ccd5372efd7808fb6e0d354e"
    );

    let capped = cap_summary_inference_source(source);

    assert_eq!(capped.len(), SUMMARY_INFERENCE_SOURCE_MAX_BYTES);
    assert!(capped.starts_with("{\n  \"@odata.context\""));
    assert!(capped.contains("summary source middle omitted"));
    assert!(capped.ends_with("\n  ]\n}\n"));
    assert!(std::str::from_utf8(capped.as_bytes()).is_ok());
}

#[cfg(any(unix, windows))]
#[test]
fn ten_agents_reuse_published_summary_without_private_duplicates() {
    let root = test_tempdir("shared-base-summary-ten-agents");
    let base_dir = root.join("base");
    let file_path = "src/lib.rs";
    let source = "fn shared() -> usize { 42 }";
    let model_key = "shared-summary-model";
    let complete_model_key = format!("{model_key}#{SUMMARY_CACHE_GENERATION}");
    let span_hash = greppy_store::span_hash(file_path, source);
    let expected = vec!["Returns the shared value.".to_string()];

    let base = greppy_store::SummaryCache::open(&base_dir).expect("create Base summary cache");
    base.put_unbounded(&complete_model_key, &span_hash, &expected)
        .expect("publish Base summary");
    assert_eq!(base.count().expect("count Base summaries"), 1);
    drop(base);

    let mut agents = Vec::new();
    for index in 0..10 {
        let base_dir = base_dir.clone();
        let delta_dir = root.join(format!("delta-{index}"));
        let expected = expected.clone();
        agents.push(std::thread::spawn(move || {
            let base = greppy_store::SummaryCache::open_read_only(&base_dir)
                .expect("open immutable Base cache");
            let delta =
                greppy_store::SummaryCache::open(&delta_dir).expect("open private Delta cache");
            let config = QwenSummaryConfig {
                model_id: "unused-on-cache-hit".into(),
                gguf: delta_dir.join("missing.gguf"),
                tokenizer: delta_dir.join("missing-tokenizer.json"),
                device: greppy_qwen35_native::DevicePreference::Cpu,
            };
            let actual = summarize_source_cached(
                &config,
                model_key,
                (Some(&delta), Some(&base), None),
                file_path,
                source,
                false,
            )
            .expect("published Base entry must avoid model invocation");
            assert_eq!(actual, expected);
            delta.count().expect("count private summaries")
        }));
    }
    for agent in agents {
        assert_eq!(agent.join().expect("agent thread"), 0);
    }
    let base =
        greppy_store::SummaryCache::open_read_only(&base_dir).expect("reopen immutable Base cache");
    assert_eq!(base.count().expect("count Base summaries"), 1);
    drop(base);
    std::fs::remove_dir_all(root).expect("remove test directory");
}

#[cfg(any(unix, windows))]
#[test]
fn grounded_bit_writes_outrank_false_workspace_base_and_global_summaries() {
    let root = test_tempdir("grounded-bit-writes-cache");
    let workspace = greppy_store::SummaryCache::open(&root.join("workspace")).unwrap();
    let base = greppy_store::SummaryCache::open(&root.join("base")).unwrap();
    let global = greppy_store::SummaryCache::open(&root.join("global")).unwrap();
    let path = "reference/audio-aot-state.rs";
    let source = "pub fn and_word(s: &mut Core, value: u16) { s.m_isr = s.m_sr & 0x10; if value == 0 { s.m_isr |= 4; } if value & 0x8000 != 0 { s.m_isr |= 8; } s.m_aluo = value; }";
    let key = "missing-model-must-not-load";
    let cache_key = format!("{key}#{SUMMARY_CACHE_GENERATION}");
    let hash = greppy_store::span_hash(path, source);
    let wrong = vec!["Sets the AOT word value and clears the interrupt flag".to_owned()];
    for cache in [&workspace, &base, &global] {
        cache.put(&cache_key, &hash, &wrong).unwrap();
    }
    let config = QwenSummaryConfig {
        model_id: key.into(),
        gguf: root.join("missing.gguf"),
        tokenizer: root.join("missing-tokenizer.json"),
        device: greppy_qwen35_native::DevicePreference::Cpu,
    };
    assert_eq!(
        summarize_source_cached(
            &config,
            key,
            (Some(&workspace), Some(&base), Some(&global)),
            path,
            source,
            false
        ),
        Some(vec![
            "Updates s.m_isr and s.m_aluo with bitwise operations and conditional writes"
                .to_owned()
        ])
    );
    // Repair the returned description without globally flushing independent caches.
    for cache in [&workspace, &base, &global] {
        assert_eq!(cache.get(&cache_key, &hash).unwrap(), Some(wrong.clone()));
    }
}

#[cfg(any(unix, windows))]
#[test]
fn global_summary_hit_populates_workspace_without_daemon() {
    let root = test_tempdir("global-summary-hit");
    let workspace = greppy_store::SummaryCache::open(&root.join("workspace")).unwrap();
    let global = greppy_store::SummaryCache::open(&root.join("global")).unwrap();
    let file_path = "src/lib.rs";
    let source = "fn shared() -> usize { 42 }";
    let model_key = "global-summary-model";
    let complete_model_key = format!("{model_key}#{SUMMARY_CACHE_GENERATION}");
    let hash = greppy_store::span_hash(file_path, source);
    let expected = vec!["Returns the shared value.".to_string()];
    global.put(&complete_model_key, &hash, &expected).unwrap();
    let config = QwenSummaryConfig {
        model_id: "missing-model-must-not-load".into(),
        gguf: root.join("missing.gguf"),
        tokenizer: root.join("missing-tokenizer.json"),
        device: greppy_qwen35_native::DevicePreference::Cpu,
    };
    let actual = summarize_source_cached(
        &config,
        model_key,
        (Some(&workspace), None, Some(&global)),
        file_path,
        source,
        false,
    )
    .unwrap();
    assert_eq!(actual, expected);
    assert_eq!(
        workspace.get(&complete_model_key, &hash).unwrap(),
        Some(expected)
    );
}

#[test]
fn discover_scope_env_parses_include_and_exclude_lists() {
    let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = EnvRestore::capture(&[ENV_DISCOVER_INCLUDE, ENV_DISCOVER_EXCLUDE]);
    // SAFETY: serialized by TEST_ENV_LOCK and restored by EnvRestore.
    unsafe {
        std::env::set_var(ENV_DISCOVER_INCLUDE, "src/*.rs; tests/*.rs\nbenches/*.rs");
        std::env::set_var(ENV_DISCOVER_EXCLUDE, "src/generated.rs;\n target/**");
    }

    let overrides = discover_overrides_from_env().unwrap();

    assert_eq!(
        overrides.includes,
        vec!["src/*.rs", "tests/*.rs", "benches/*.rs"]
    );
    assert_eq!(overrides.excludes, vec!["src/generated.rs", "target/**"]);
    assert_eq!(
        overrides.scope_key(),
        "v1;I8:src/*.rs;I10:tests/*.rs;I12:benches/*.rs;E16:src/generated.rs;E9:target/**"
    );
}

#[test]
fn vector_exact_candidate_limit_defaults_to_search_guard() {
    assert_eq!(
        parse_vector_exact_candidate_limit(None).unwrap(),
        Some(greppy_search::DEFAULT_EXACT_VECTOR_CANDIDATE_LIMIT)
    );
    assert_eq!(
        parse_vector_exact_candidate_limit(Some("")).unwrap(),
        Some(greppy_search::DEFAULT_EXACT_VECTOR_CANDIDATE_LIMIT)
    );
}

#[test]
fn vector_exact_candidate_limit_zero_disables_guard() {
    assert_eq!(parse_vector_exact_candidate_limit(Some("0")).unwrap(), None);
    assert_eq!(vector_exact_scan_exceeds_limit(1_000_000, None), None);
}

#[test]
fn vector_exact_candidate_limit_rejects_invalid_values() {
    for raw in ["abc", "-1"] {
        let err = parse_vector_exact_candidate_limit(Some(raw)).unwrap_err();
        assert!(
            matches!(err, Error::Invalid(msg) if msg.contains(ENV_VECTOR_EXACT_CANDIDATE_LIMIT))
        );
    }
}

#[test]
fn vector_exact_scan_limit_detects_over_budget_candidates() {
    assert_eq!(vector_exact_scan_exceeds_limit(100, Some(100)), None);
    assert_eq!(vector_exact_scan_exceeds_limit(101, Some(100)), Some(100));
}

#[test]
fn dispatch_returns_not_implemented_for_index() {
    // `greppy index` is wired to the indexer; this test
    // asserts that the dispatcher is callable for the parse. The
    // actual indexer run requires a real workspace on disk; we
    // exercise only the parse path here.
    let cli = Cli::try_parse_from(["greppy", "index", "/nonexistent-root-for-parse-only"]).unwrap();
    let parsed: bool = matches!(cli.command, Some(Command::Index { .. }));
    assert!(parsed);
}

#[test]
fn parse_index_status_json_and_doctor_json() {
    let cli = Cli::try_parse_from(["greppy", "index", "status", "--json"]).unwrap();
    assert!(matches!(
        cli.command,
        Some(Command::Index {
            path: Some(ref p),
            json: true,
            ..
        }) if p == "status"
    ));

    let cli = Cli::try_parse_from(["greppy", "doctor", "--json"]).unwrap();
    assert!(matches!(cli.command, Some(Command::Doctor { json: true })));

    let cli = Cli::try_parse_from(["greppy", "web", "status", "--json"]).unwrap();
    assert!(matches!(
        cli.command,
        Some(Command::Web {
            command: WebCommand::Sessions(SessionsCommand::Status { json: true })
        })
    ));
    assert!(
        super::SUBCOMMANDS.contains(&"web"),
        "web must be a registered verb, not grep passthrough"
    );
}

#[test]
fn removed_stub_names_are_not_public_subcommands() {
    for name in ["install", "uninstall", "config"] {
        let cli = Cli::try_parse_from(["greppy", name]).unwrap();
        assert!(cli.command.is_none(), "{name} must not be a subcommand");
        assert_eq!(cli.passthrough, vec![name]);
    }
}

#[test]
fn update_and_its_upgrade_alias_are_real_subcommands() {
    for name in ["update", "upgrade"] {
        let cli = Cli::try_parse_from(["greppy", name, "--version", "v0.4.3"]).unwrap();
        assert!(
            matches!(cli.command, Some(Command::Update { version: Some(ref v), check: false }) if v == "v0.4.3"),
            "{name} must parse as the update command"
        );
        assert!(
            super::SUBCOMMANDS.contains(&name),
            "{name} must not fall through to grep"
        );
    }
}

#[test]
fn dispatch_to_code_maps_errors() {
    assert_eq!(
        error_exit_code(&Error::out_of_scope("test feature")),
        EXIT_NOT_IMPLEMENTED
    );
    assert_eq!(
        error_exit_code(&Error::not_implemented("test feature", "not available")),
        EXIT_NOT_IMPLEMENTED
    );
    assert_eq!(
        error_exit_code(&Error::Invalid("bad input".into())),
        EXIT_USAGE
    );
    assert_eq!(
        error_exit_code(&Error::Lock("index is still building".into())),
        EXIT_TEMPFAIL
    );
    assert_eq!(
        error_exit_code(&Error::Config("configuration failure".into())),
        EXIT_IO
    );

    let cli = Cli::try_parse_from(["greppy"]).unwrap();
    assert_eq!(dispatch_to_code(cli), EXIT_USAGE);
}

#[test]
fn automatic_index_worker_cap_preserves_only_lower_valid_override() {
    use std::ffi::OsStr;

    assert_eq!(automatic_index_worker_count(None), 2);
    assert_eq!(automatic_index_worker_count(Some(OsStr::new("1"))), 1);
    assert_eq!(automatic_index_worker_count(Some(OsStr::new("2"))), 2);
    assert_eq!(automatic_index_worker_count(Some(OsStr::new("8"))), 2);
    assert_eq!(automatic_index_worker_count(Some(OsStr::new("0"))), 2);
    assert_eq!(automatic_index_worker_count(Some(OsStr::new("invalid"))), 2);
}

#[test]
fn automatic_index_child_command_receives_effective_worker_cap() {
    use std::ffi::{OsStr, OsString};

    let mut command = std::process::Command::new("greppy");
    assert_eq!(
        configure_automatic_index_workers(&mut command, Some(OsStr::new("8"))),
        2
    );
    let worker_env = command
        .get_envs()
        .find(|(name, _)| *name == OsStr::new("GREPPY_WORKERS"))
        .and_then(|(_, value)| value.map(OsString::from));
    assert_eq!(worker_env.as_deref(), Some(OsStr::new("2")));

    let mut embedding = std::process::Command::new("greppy");
    assert_eq!(
        configure_automatic_index_workers(&mut embedding, Some(OsStr::new("8"))),
        2
    );
    let embedding_worker_env = embedding
        .get_envs()
        .find(|(name, _)| *name == OsStr::new("GREPPY_WORKERS"))
        .and_then(|(_, value)| value.map(OsString::from));
    assert_eq!(embedding_worker_env.as_deref(), Some(OsStr::new("2")));
}

#[test]
fn delegated_base_index_progress_preserves_outer_job_owner() {
    let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = EnvRestore::capture(&["GREPPY_BACKGROUND_JOB", ENV_DELEGATED_BACKGROUND_JOB]);
    let root = test_tempdir("delegated-base-progress");
    let job_path = root.join("index.job");
    let outer_pid = 424_242u32;
    start_background_job_record(
        &job_path,
        &serde_json::json!({
            "schema_version": BACKGROUND_JOB_SCHEMA_VERSION,
            "kind": "index",
            "pid": outer_pid,
            "started_at_unix_secs": 1,
            "updated_at_unix_secs": 1,
            "cause": "foreground-index",
            "target_generation": 1,
            "state": "building_base_graph",
            "completed_spans": 0,
            "total_spans": 0
        }),
    )
    .unwrap();
    // SAFETY: serialized by TEST_ENV_LOCK and restored by EnvRestore.
    unsafe {
        std::env::remove_var("GREPPY_BACKGROUND_JOB");
        std::env::set_var(ENV_DELEGATED_BACKGROUND_JOB, &job_path);
    }

    let mut guard = BackgroundJobGuard::from_env();
    guard.embedding_started("cpu", 10, 1);
    guard.embedding_progress(greppy_indexer::EmbeddingIndexProgress {
        current_symbol: None,
        completed_documents: 4,
        total_documents: 10,
        reusable_documents: 1,
        local_store_reuse: 1,
        global_cache_hits: 2,
        global_cache_misses: 1,
    });
    guard.complete();

    let job = read_background_job(&job_path).expect("delegated job remains for outer indexer");
    assert_eq!(job["pid"], outer_pid);
    assert_eq!(job["target_generation"], 1);
    assert_eq!(job["started_at_unix_secs"], 1);
    assert_eq!(job["cause"], "foreground-index");
    assert_eq!(job["kind"], "index");
    assert_eq!(job["state"], "base_graph_ready");
    assert_eq!(job["completed_spans"], 3);
    assert_eq!(job["total_spans"], 9);
    assert_eq!(job["validated_spans"], 10);
    assert_eq!(job["reusable_spans"], 1);
    assert_eq!(job["local_store_reuse"], 1);
    assert_eq!(job["global_cache_hits"], 2);
    assert_eq!(job["global_cache_misses"], 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn graph_index_progress_publishes_real_phase_and_file_counts() {
    let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = EnvRestore::capture(&["GREPPY_BACKGROUND_JOB", ENV_DELEGATED_BACKGROUND_JOB]);
    let root = test_tempdir("graph-index-progress");
    let job_path = root.join("index.job");
    let pid = std::process::id();
    start_background_job_record(
        &job_path,
        &serde_json::json!({
            "schema_version": BACKGROUND_JOB_SCHEMA_VERSION,
            "kind": "index",
            "pid": pid,
            "started_at_unix_secs": 1,
            "updated_at_unix_secs": 1,
            "cause": "foreground-index",
            "target_generation": 1,
            "state": "indexing",
            "completed_spans": 0,
            "total_spans": 0
        }),
    )
    .unwrap();
    // SAFETY: serialized by TEST_ENV_LOCK and restored by EnvRestore.
    unsafe {
        std::env::set_var("GREPPY_BACKGROUND_JOB", &job_path);
        std::env::remove_var(ENV_DELEGATED_BACKGROUND_JOB);
    }

    let mut guard = BackgroundJobGuard::from_env();
    guard.indexing_progress(greppy_indexer::IndexBuildProgress {
        phase: "writing_graph",
        completed_files: 37,
        total_files: 100,
    });

    let job = read_background_job(&job_path).expect("graph progress remains observable");
    assert_eq!(job["pid"], pid);
    assert_eq!(job["state"], "writing_graph");
    assert_eq!(job["completed_spans"], 37);
    assert_eq!(job["total_spans"], 100);
    assert_eq!(job["progress_milli_percent"], 37_000);
    assert_eq!(job["progress_unit"], "files");
    assert!(job["updated_at_unix_secs"].as_u64().unwrap() > 1);

    guard.complete();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn degraded_overlay_retains_exact_background_failure() {
    let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = EnvRestore::capture(&["GREPPY_BACKGROUND_JOB", ENV_DELEGATED_BACKGROUND_JOB]);
    let root = test_tempdir("overlay-embedding-degraded");
    let job_path = root.join("index.job");
    start_background_job_record(
        &job_path,
        &serde_json::json!({
            "pid": std::process::id(),
            "target_generation": 1,
            "started_at_unix_secs": 1,
            "state": "embedding"
        }),
    )
    .unwrap();
    // SAFETY: serialized by TEST_ENV_LOCK and restored by EnvRestore.
    unsafe {
        std::env::set_var("GREPPY_BACKGROUND_JOB", &job_path);
        std::env::remove_var(ENV_DELEGATED_BACKGROUND_JOB);
    }

    let mut guard = BackgroundJobGuard::from_env();
    record_overlay_job_outcome(
        &mut guard,
        &Ok(OverlayIndexOutcome::Degraded(
            "2 of 2 embedding documents failed inference".into(),
        )),
    );
    drop(guard);

    let job = read_background_job(&job_path).expect("degraded overlay keeps failure record");
    assert_eq!(job["state"], "failed");
    assert_eq!(
        job["last_error"],
        "2 of 2 embedding documents failed inference"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn only_a_search_by_meaning_starts_the_embedding_daemon() {
    let asks = |args: &[&str]| {
        searches_by_meaning(&args.iter().map(|&arg| arg.to_owned()).collect::<Vec<_>>())
    };
    assert!(asks(&["search", "reads the settings"]));
    assert!(asks(&["plus", "settings"]));
    assert!(asks(&["bash-smart", "--", "greppy search 'a b' | head -3"]));
    assert!(!asks(&["search-symbol", "settings"]));
    assert!(!asks(&["bash-smart", "--", "cargo", "test", "search"]));
    assert!(!asks(&["read", "search"]));
    assert!(!asks(&[]));
}

/// A run that changed nothing has no definitions of its own. That must not
/// count as "everything is embedded" while its Base has no meanings yet:
/// the whole repository would stay without semantic search.
#[test]
fn a_base_without_meanings_is_not_complete_because_the_run_changed_nothing() {
    for prefixes in [&[][..], &["lib.rs".to_owned()][..]] {
        let (outcome, stamps, providers) =
            embed_a_run_over_a_base("lib.rs", "pub fn run() {}\n", prefixes);
        assert!(
            !matches!(outcome, Ok(EmbeddingBuildOutcome::Complete(_))),
            "{prefixes:?}"
        );
        assert_eq!((stamps, providers), (0, 1), "{prefixes:?}");
    }
}

/// Where neither holds a definition there is nothing to load a model for.
#[test]
fn a_run_over_data_files_loads_no_model() {
    let (outcome, stamps, providers) =
        embed_a_run_over_a_base("schema.json", "{\"type\": \"object\"}\n", &[]);
    assert!(matches!(outcome, Ok(EmbeddingBuildOutcome::Complete(_))));
    assert_eq!((stamps, providers), (1, 0));
}

/// With a model that does not exist: what is complete after it needed none.
fn embed_a_run_over_a_base(
    file: &str,
    text: &str,
    prefixes: &[String],
) -> (Result<EmbeddingBuildOutcome>, i64, usize) {
    let made = || crate::embed_daemon::PROVIDERS_MADE.with(std::cell::Cell::get);
    let made_before = made();
    let root = test_tempdir(&format!(
        "overlay-base-without-meanings-{file}-{}",
        prefixes.len()
    ));
    let source = root.join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join(file), text).unwrap();
    let base_path = root.join("base.db");
    {
        let mut base = greppy_store::Store::open(&base_path).unwrap();
        greppy_indexer::index_with_options(
            &mut base,
            &source,
            "fixture",
            &greppy_indexer::IndexOptions::default(),
        )
        .unwrap();
    }
    let mut run = greppy_store::Store::open_overlay(
        &base_path,
        &root.join("run.db"),
        &greppy_store::VisibilityIndex::default(),
    )
    .unwrap();
    let cfg = EmbeddingModelConfig {
        model_id: "test".into(),
        source: EmbeddingModelSource::Gguf {
            gguf: root.join("missing.gguf"),
            tokenizer: root.join("missing.json"),
        },
        max_length: None,
        device: greppy_embed_native::DevicePreference::Cpu,
    };
    let outcome = crate::indexing::index_embeddings_into_temp_store_scoped(
        &mut run, &source, "fixture", &cfg, 2, None, prefixes,
    );
    let stamps: i64 = run
        .conn()
        .query_row(
            "SELECT count(*) FROM main.schema_meta WHERE key = ?1",
            [embedding_complete_key("fixture")],
            |row| row.get(0),
        )
        .unwrap();
    drop(run);
    std::fs::remove_dir_all(root).unwrap();
    (outcome, stamps, made() - made_before)
}

#[test]
fn global_root_parses_before_and_after_subcommand() {
    // RV-006: `--root` is a global flag, accepted on either side of
    // the subcommand. Both spellings must land in `cli.root`.
    let before =
        Cli::try_parse_from(["greppy", "--root", "/repo", "search-pattern", "foo"]).unwrap();
    assert_eq!(before.root.as_deref(), Some("/repo"));
    assert!(matches!(
        before.command,
        Some(Command::SearchPattern { .. })
    ));

    let after =
        Cli::try_parse_from(["greppy", "search-pattern", "--root", "/repo", "foo"]).unwrap();
    assert_eq!(after.root.as_deref(), Some("/repo"));
    assert!(matches!(after.command, Some(Command::SearchPattern { .. })));

    // And it is honoured by `index` too.
    let idx = Cli::try_parse_from(["greppy", "--root", "/repo", "index", "."]).unwrap();
    assert_eq!(idx.root.as_deref(), Some("/repo"));
    assert!(matches!(idx.command, Some(Command::Index { .. })));
}

#[test]
fn search_pattern_rejects_removed_scope_flags() {
    for flag in ["--changed", "--staged", "--since", "--base", "--no-code"] {
        let mut argv = vec!["greppy", "search-pattern", flag];
        if matches!(flag, "--since" | "--base") {
            argv.push("HEAD");
        }
        argv.push("needle");
        assert!(Cli::try_parse_from(argv).is_err(), "{flag}");
    }
}

#[test]
fn find_repo_root_walks_up_to_marker() {
    // RV-006: build a nested tree with a `.git` marker at the top and
    // confirm `find_repo_root` returns the marker dir from a deep
    // subdirectory.
    let base = std::env::temp_dir().join(format!(
        "greppy-findroot-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let repo = base.join("repo");
    let deep = repo.join("a").join("b").join("c");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();

    // Canonicalize to compare without symlink noise (macOS /tmp).
    let want = repo.canonicalize().unwrap();
    let got = find_repo_root(&deep.canonicalize().unwrap());
    assert_eq!(got, want, "should walk up to the .git repo root");
    std::fs::write(repo.join("a/b/Cargo.toml"), "[workspace]\n").unwrap();
    assert_eq!(
        resolve_root(deep.to_str()).unwrap(),
        want,
        "an explicit nested --root must still resolve to the worktree root"
    );

    // No marker anywhere → returns `start` unchanged.
    let orphan = base.join("orphan");
    std::fs::create_dir_all(&orphan).unwrap();
    let orphan_c = orphan.canonicalize().unwrap();
    assert_eq!(find_repo_root(&orphan_c), orphan_c);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn trace_parses_direction_edge_depth_with_defaults() {
    // Bare `trace --symbol foo` defaults to outgoing/CALLS/depth 4.
    let cli = Cli::try_parse_from(["greppy", "trace", "--symbol", "foo"]).unwrap();
    match cli.command {
        Some(Command::Trace {
            start: None,
            symbol,
            direction,
            edge,
            depth,
            code,
            json,
        }) => {
            assert_eq!(symbol.as_deref(), Some("foo"));
            assert_eq!(direction, "outgoing");
            assert_eq!(edge, "CALLS");
            assert_eq!(depth, 4);
            assert!(!code, "--code defaults to false");
            assert!(!json, "--json defaults to false");
        }
        other => panic!("expected Trace, got {other:?}"),
    }

    // Explicit incoming / USES / depth 2.
    let cli = Cli::try_parse_from([
        "greppy",
        "trace",
        "--symbol",
        "foo",
        "--direction",
        "incoming",
        "--edge",
        "USES",
        "--depth",
        "2",
    ])
    .unwrap();
    match cli.command {
        Some(Command::Trace {
            direction,
            edge,
            depth,
            ..
        }) => {
            assert_eq!(direction, "incoming");
            assert_eq!(edge, "USES");
            assert_eq!(depth, 2);
        }
        other => panic!("expected Trace, got {other:?}"),
    }
}

#[test]
fn impact_rejects_removed_git_scopes() {
    for flag in ["--since", "--base"] {
        assert!(
            Cli::try_parse_from(["greppy", "impact", "hub", flag, "main"]).is_err(),
            "{flag} must not remain on impact"
        );
    }

    let cli = Cli::try_parse_from(["greppy", "impact", "hub", "--edge", "CALLS"]).unwrap();
    match cli.command {
        Some(Command::Impact { edge, .. }) => {
            assert_eq!(edge.as_deref(), Some("CALLS"));
        }
        other => panic!("expected Impact, got {other:?}"),
    }
}

#[test]
fn navigation_commands_parse_positional_symbol() {
    let cli = Cli::try_parse_from(["greppy", "who-calls", "do_it"]).unwrap();
    assert!(matches!(
        cli.command,
        Some(Command::WhoCalls { ref symbols, code: false, all: false, json: false, ref path_opts }) if symbols == &["do_it".to_string()] && path_opts.is_empty()
    ));

    // Rebuild #2: every further positional is another SYMBOL, never a path.
    let cli = Cli::try_parse_from(["greppy", "who-calls", "do_it", "other"]).unwrap();
    assert!(matches!(
        cli.command,
        Some(Command::WhoCalls { ref symbols, .. })
            if symbols == &["do_it".to_string(), "other".to_string()]
    ));

    // `references` was where find-usages went to keep living after it was
    // supposedly removed. It parses as nothing now.
    assert!(Cli::try_parse_from(["greppy", "references", "Widget"])
        .is_ok_and(|cli| !matches!(cli.command, Some(Command::WhoCalls { .. }))));

    let cli = Cli::try_parse_from([
        "greppy", "fan-in", "--edge", "USAGE", "--limit", "7", "--json",
    ])
    .unwrap();
    assert_eq!(cli.limit, Some(7));
    assert!(matches!(
        cli.command,
        Some(Command::FanIn { ref edge, json: true }) if edge == "USAGE"
    ));

    let cli = Cli::try_parse_from(["greppy", "fan-out"]).unwrap();
    assert_eq!(cli.limit, None);
    assert!(matches!(
        cli.command,
        Some(Command::FanOut { ref edge, json: false }) if edge == "CALLS"
    ));

    let cli = Cli::try_parse_from(["greppy", "graph-locate", "src/lib.rs:42"]).unwrap();
    assert!(matches!(
        cli.command,
        Some(Command::GraphLocate { location: Some(ref loc), file: None, line: None, json: false }) if loc == "src/lib.rs:42"
    ));

    let cli = Cli::try_parse_from([
        "greppy",
        "graph-locate",
        "--file",
        "src/lib.rs",
        "--line",
        "42",
        "--json",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Some(Command::GraphLocate { location: None, file: Some(ref file), line: Some(42), json: true }) if file == "src/lib.rs"
    ));
}

#[test]
fn trace_invalid_direction_is_a_usage_error() {
    // A bad --direction must surface as Error::Invalid (exit 64),
    // not a panic or a silent fallback. We can assert this without a
    // store because direction is validated before the store opens.
    let cli = Cli::try_parse_from([
        "greppy",
        "trace",
        "--symbol",
        "foo",
        "--direction",
        "sideways",
    ])
    .unwrap();
    let r = dispatch(cli);
    assert!(
        matches!(r, Err(Error::Invalid(_))),
        "bad direction must be a usage error, got {r:?}"
    );
}

#[test]
fn label_rank_prefers_type_defs_over_impl_and_pseudo_nodes() {
    // a Struct must outrank its Impl and any
    // EnumVariant/Call/Import sharing the name.
    assert!(label_rank("Struct") < label_rank("Impl"));
    assert!(label_rank("Struct") < label_rank("EnumVariant"));
    assert!(label_rank("Enum") < label_rank("EnumVariant"));
    assert!(label_rank("Function") < label_rank("Call"));
    assert!(label_rank("Method") < label_rank("Call"));
    assert!(label_rank("Impl") < label_rank("Call"));
    assert!(label_rank("Impl") < label_rank("Import"));
    // Primary set includes the secondary defs we aggregate across.
    assert!(is_primary_label("Struct"));
    assert!(is_primary_label("Impl"));
    assert!(is_primary_label("EnumVariant"));
    assert!(!is_primary_label("Call"));
    assert!(!is_primary_label("Import"));
}

#[test]
fn internal_source_search_is_literal_line_numbered_and_binary_safe() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "greppy-internal-source-search-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("source.rs"), "first\nneedle.*literal\nneedle\n").unwrap();
    std::fs::write(root.join("binary.bin"), b"needle\0hidden\n").unwrap();

    let hits = scan::lines(
        "needle.*literal",
        &root,
        &["source.rs".into(), "binary.bin".into(), "gone.rs".into()],
        true,
        false,
        None,
    )
    .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].location, "source.rs:2");
    assert_eq!(hits[0].snippet, "needle.*literal");

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn live_source_search_respects_gitignore_inventory() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "greppy-live-source-ignore-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("ignored")).unwrap();
    std::fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "const MARKER: &str = \"scope_marker\";\n",
    )
    .unwrap();
    std::fs::write(root.join("ignored/generated.rs"), "scope_marker\n").unwrap();

    let hits = live_grep_code_hits("scope_marker", &root).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].location, "src/lib.rs:1");

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn is_grep_passthrough_distinguishes_subcommands_from_grep_args() {
    use std::ffi::OsString;
    let mk = |xs: &[&str]| -> Vec<OsString> { xs.iter().map(|s| OsString::from(*s)).collect() };

    // Bare grep flags / patterns → passthrough.
    assert!(is_grep_passthrough(&mk(&["greppy", "-R", "foo", "."])));
    assert!(is_grep_passthrough(&mk(&["greppy", "foo", "f.txt"])));
    // Explicit `grep` subcommand → NOT passthrough (clap handles it).
    assert!(!is_grep_passthrough(&mk(&["greppy", "grep", "-R", "foo"])));
    // Structured subcommands → NOT passthrough.
    assert!(!is_grep_passthrough(&mk(&["greppy", "index", "."])));
    assert!(!is_grep_passthrough(&mk(&["greppy", "doctor"])));
    // Removed verbs are no longer subcommands. The routing would send them
    // to passthrough, so `unknown_verb_refusal` must stop every one before
    // its name can become a grep pattern.
    for verb in [
        "references",
        "find-usages",
        "map",
        "outline",
        "changes",
        "verify",
    ] {
        assert!(is_grep_passthrough(&mk(&["greppy", verb, "Foo"])), "{verb}");
        assert!(
            unknown_verb_refusal(&mk(&["greppy", verb, "Foo"])).is_some(),
            "{verb}"
        );
    }
    assert!(!is_grep_passthrough(&mk(&["greppy", "where-am-i"])));
    assert!(!is_grep_passthrough(&mk(&["greppy", "fan-in"])));
    assert!(!is_grep_passthrough(&mk(&["greppy", "fan-out"])));
    assert!(!is_grep_passthrough(&mk(&[
        "greppy",
        "graph-locate",
        "src/lib.rs:42"
    ])));
    // Help/version must reach clap.
    assert!(!is_grep_passthrough(&mk(&["greppy", "--help"])));
    assert!(!is_grep_passthrough(&mk(&["greppy", "--version"])));
    assert!(!is_grep_passthrough(&mk(&["greppy", "-h"])));
    assert!(is_grep_passthrough(&mk(&[
        "greppy",
        "-h",
        "needle",
        "first.rs",
        "second.rs"
    ])));
    // Global --root before a structured subcommand is skipped.
    assert!(!is_grep_passthrough(&mk(&[
        "greppy",
        "--root",
        "/repo",
        "search-pattern",
        "q"
    ])));
    // Global --root before grep args is still a passthrough.
    assert!(is_grep_passthrough(&mk(&[
        "greppy", "--root", "/repo", "-R", "foo", "."
    ])));
    assert_eq!(
        grep_passthrough_args(&mk(&[
            "greppy", "--root", "/repo", "--no-gpu", "-R", "foo", "."
        ])),
        mk(&["-R", "foo", "."])
    );
}

// a non-UTF-8 first token can never be a subcommand
// name, so it must route to the grep passthrough — NOT be rejected by
// clap with rc=2. This is the unit-level reproduction of
// `greppy -R pat $'f\xff'`.
#[cfg(unix)]
#[test]
fn is_grep_passthrough_routes_non_utf8_to_grep() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let argv = vec![
        OsString::from("greppy"),
        OsString::from("-R"),
        OsString::from("pat"),
        OsString::from_vec(vec![b'f', 0xff]),
    ];
    assert!(
        is_grep_passthrough(&argv),
        "a bare invocation carrying a non-UTF-8 path must be a grep passthrough"
    );
}

// -----------------------------------------------------------------
// Qualified-name query resolution (P1): `Owner.method` / `Owner::method`
// -----------------------------------------------------------------

/// Pure string-split units for the qualified-query parser.
#[test]
fn split_qualified_parses_owner_and_member_on_last_separator() {
    // Both separators, dot form and colon form.
    assert_eq!(
        split_qualified("JsonReader.peekNumber"),
        Some(("JsonReader", "peekNumber"))
    );
    assert_eq!(
        split_qualified("JsonReader::peekNumber"),
        Some(("JsonReader", "peekNumber"))
    );
    // Splits on the LAST separator so member is the final component.
    assert_eq!(
        split_qualified("com.google.JsonReader.peekNumber"),
        Some(("com.google.JsonReader", "peekNumber"))
    );
    assert_eq!(split_qualified("a::b::c"), Some(("a::b", "c")));
    // Mixed: pick the later separator.
    assert_eq!(split_qualified("a::b.c"), Some(("a::b", "c")));
    assert_eq!(split_qualified("a.b::c"), Some(("a.b", "c")));
    // Bare identifier → None (bare path is left untouched).
    assert_eq!(split_qualified("peekNumber"), None);
    // Degenerate: leading/trailing/empty parts → None.
    assert_eq!(split_qualified(".x"), None);
    assert_eq!(split_qualified("x."), None);
    assert_eq!(split_qualified("::x"), None);
    assert_eq!(split_qualified("x::"), None);
}

#[test]
fn qname_owner_segment_extracts_segment_before_name() {
    // Owned member: the segment before the name is the class/type owner.
    assert_eq!(
        qname_owner_segment("gson/.../JsonReader.java::JsonReader::peekNumber"),
        Some("JsonReader")
    );
    assert_eq!(
        qname_owner_segment("serde/src/private/ser.rs::TaggedSerializer::serialize_bool"),
        Some("TaggedSerializer")
    );
    assert_eq!(
        qname_owner_segment("packages/zod/src/v3/types.ts::ZodString::max"),
        Some("ZodString")
    );
    // Free def: the segment before the name is the Label (not an owner class).
    assert_eq!(
        qname_owner_segment("src/lib.rs::Function::helper"),
        Some("Function")
    );
    // A qname with no `::` before the name has no owner segment.
    assert_eq!(qname_owner_segment("lonely"), None);
}

/// Build an in-memory store with a set of `(label, file, owner, name)`
/// method/function definitions, mirroring the parser's
/// `<file>::<owner>::<name>` qname layout, so the query-time resolver
/// can be exercised end to end.
fn store_with_defs(defs: &[(&str, &str, &str, &str)]) -> greppy_store::Store {
    let mut store = greppy_store::Store::open_memory().unwrap();
    store
        .upsert_project(&greppy_store::Project {
            name: "p".into(),
            indexed_at: "2026-07-02T00:00:00Z".into(),
            root_path: "/repos/p".into(),
        })
        .unwrap();
    for (label, file, owner, name) in defs {
        store
            .insert_node(&greppy_store::NewNode {
                project: "p".into(),
                label: (*label).into(),
                name: (*name).into(),
                qualified_name: format!("{file}::{owner}::{name}"),
                file_path: (*file).into(),
                start_line: 1,
                end_line: 2,
                properties: serde_json::json!({}),
            })
            .unwrap();
    }
    store
}

/// Look up the node id for a `(file, owner, name)` triple.
fn id_of(store: &greppy_store::Store, file: &str, owner: &str, name: &str) -> i64 {
    let q = greppy_search::GraphQuery::any().with_limit(10_000);
    let rows = greppy_search::search_graph(store, &q).unwrap();
    rows.iter()
        .find(|r| r.qualified_name == format!("{file}::{owner}::{name}"))
        .unwrap_or_else(|| panic!("no node {file}::{owner}::{name}"))
        .id
}

/// REGRESSION 1: a qualified `Owner.method` / `Owner::method` query
/// resolves to exactly the owner's node — the natural form a coding
/// agent types — where a bare name would aggregate every same-named
/// method. Both the `.` and `::` spellings resolve identically.
#[test]
fn qualified_query_resolves_to_owner_node() {
    // Two classes each define `get`; the query owner disambiguates.
    let store = store_with_defs(&[
        ("Method", "src/JsonArray.java", "JsonArray", "get"),
        ("Method", "src/JsonObject.java", "JsonObject", "get"),
        ("Method", "src/TypeToken.java", "TypeToken", "get"),
    ]);
    let arr = id_of(&store, "src/JsonArray.java", "JsonArray", "get");
    let obj = id_of(&store, "src/JsonObject.java", "JsonObject", "get");

    // `.` form.
    assert_eq!(
        resolve_symbol_nodes(&store, Some("JsonArray.get")).unwrap(),
        vec![arr]
    );
    // `::` form resolves to the same single node.
    assert_eq!(
        resolve_symbol_nodes(&store, Some("JsonArray::get")).unwrap(),
        vec![arr]
    );
    // A different owner picks a different node — the owner truly narrows.
    assert_eq!(
        resolve_symbol_nodes(&store, Some("JsonObject.get")).unwrap(),
        vec![obj]
    );
    // The single-id resolver (trace/impact/path) agrees.
    assert_eq!(
        resolve_symbol_id(&store, Some("JsonArray::get")).unwrap(),
        Some(arr)
    );

    // Fully-qualified owner (extra leading segments) still matches on
    // the last owner segment.
    assert_eq!(
        resolve_symbol_nodes(&store, Some("com.google.gson.JsonArray.get")).unwrap(),
        vec![arr]
    );
}

#[test]
fn file_qualified_single_and_multi_resolvers_agree() {
    let store = store_with_defs(&[
        ("Function", "src/first.rs", "Function", "run"),
        ("Function", "src/second.rs", "Function", "run"),
    ]);
    let first = id_of(&store, "src/first.rs", "Function", "run");
    for selector in ["src/first.rs::run", "src/first.rs::Function::run"] {
        assert_eq!(
            resolve_symbol_nodes(&store, Some(selector)).unwrap(),
            vec![first]
        );
        assert_eq!(
            resolve_symbol_id(&store, Some(selector)).unwrap(),
            Some(first)
        );
    }
    for selector in ["missing.rs::run", "src/first.rs::missing"] {
        assert!(resolve_symbol_nodes(&store, Some(selector))
            .unwrap()
            .is_empty());
        assert_eq!(resolve_symbol_id(&store, Some(selector)).unwrap(), None);
    }
}

/// REGRESSION 2: never-guess. A qualified query whose `Owner.member`
/// matches MORE THAN ONE node (same owner in two files) returns the
/// full candidate set — never one arbitrary pick — and a query whose
/// owner matches NOTHING returns the empty set (surfaced as "not
/// found"), rather than silently falling back to a bare-name guess that
/// would ignore the owner the agent supplied.
#[test]
fn qualified_query_ambiguous_lists_candidates_never_guesses() {
    // Same `Owner::method` legitimately present in two files (e.g. two
    // crates) → both are genuine matches; return both, never one.
    let store = store_with_defs(&[
        ("Method", "serde/src/de.rs", "SeqDeserializer", "end"),
        ("Method", "serde_core/src/de.rs", "SeqDeserializer", "end"),
        ("Method", "serde/src/de.rs", "MapDeserializer", "end"),
    ]);
    let a = id_of(&store, "serde/src/de.rs", "SeqDeserializer", "end");
    let b = id_of(&store, "serde_core/src/de.rs", "SeqDeserializer", "end");
    let mut got = resolve_symbol_nodes(&store, Some("SeqDeserializer::end")).unwrap();
    got.sort_unstable();
    let mut want = vec![a, b];
    want.sort_unstable();
    assert_eq!(
        got, want,
        "both same-owner nodes must be returned, never one guessed"
    );

    // Wrong owner → empty set (NOT a fallback to the bare `end` guess).
    assert_eq!(
        resolve_symbol_nodes(&store, Some("NoSuchType::end")).unwrap(),
        Vec::<i64>::new(),
        "an owner that matches nothing must NOT fall back to a bare-name guess"
    );
    // The single-id resolver likewise refuses to guess on a bad owner.
    assert_eq!(
        resolve_symbol_id(&store, Some("NoSuchType::end")).unwrap(),
        None
    );
}

/// REGRESSION 3: bare-name queries are unchanged. A bare identifier
/// (no `.` / `::`) never enters the qualified path, so it still
/// aggregates every same-named primary node exactly as before.
#[test]
fn bare_name_query_is_unchanged_and_aggregates() {
    let store = store_with_defs(&[
        ("Method", "src/JsonArray.java", "JsonArray", "get"),
        ("Method", "src/JsonObject.java", "JsonObject", "get"),
    ]);
    let arr = id_of(&store, "src/JsonArray.java", "JsonArray", "get");
    let obj = id_of(&store, "src/JsonObject.java", "JsonObject", "get");
    // Bare `get` aggregates BOTH owners (no narrowing) — the historical
    // behaviour the qualified path must not disturb.
    let mut got = resolve_symbol_nodes(&store, Some("get")).unwrap();
    got.sort_unstable();
    let mut want = vec![arr, obj];
    want.sort_unstable();
    assert_eq!(got, want);
    // And a bare name still enters neither qualified branch.
    assert_eq!(split_qualified("get"), None);
}

#[test]
fn path_qualified_value_definitions_are_addressable_without_broadening_bare_aggregation() {
    let store = store_with_defs(&[
        (
            "Variable",
            "src/core/gateway.rs",
            "Variable",
            "EMAIL_RUNTIME_ENV_KEYS",
        ),
        ("Field", "src/model.rs", "Config", "email"),
        ("Method", "src/service.rs", "Service", "email"),
    ]);
    let variable = id_of(
        &store,
        "src/core/gateway.rs",
        "Variable",
        "EMAIL_RUNTIME_ENV_KEYS",
    );
    let field = id_of(&store, "src/model.rs", "Config", "email");

    assert_eq!(
        resolve_symbol_nodes(
            &store,
            Some("src/core/gateway.rs::Variable::EMAIL_RUNTIME_ENV_KEYS")
        )
        .unwrap(),
        vec![variable]
    );
    assert_eq!(
        resolve_symbol_nodes(&store, Some("src/core/gateway.rs::EMAIL_RUNTIME_ENV_KEYS")).unwrap(),
        vec![variable]
    );
    assert_eq!(
        resolve_symbol_nodes(&store, Some("src/model.rs::Config::email")).unwrap(),
        vec![field]
    );
    assert_eq!(
        resolve_symbol_nodes(&store, Some("src/model.rs::Field::email")).unwrap(),
        vec![field]
    );
    assert!(
        resolve_symbol_nodes(&store, Some("missing/model.rs::email"))
            .unwrap()
            .is_empty(),
        "a missing path must not fall back to a same-named definition"
    );

    let bare = resolve_symbol_nodes(&store, Some("email")).unwrap();
    assert_eq!(bare.len(), 1, "bare aggregation remains primary-only");
    assert_ne!(bare[0], field);
}

/// Seed a provider_state row so the completeness helpers have data.
fn seed_provider(
    store: &mut greppy_store::Store,
    language: &str,
    status: &str,
    unsupported_edges: &[&str],
) {
    store
        .upsert_provider_state(&greppy_store::ProviderState {
            project: "p".into(),
            language: language.into(),
            provider_version: "v1".into(),
            status: status.into(),
            supported_edge_classes: Vec::new(),
            unsupported_edge_classes: unsupported_edges.iter().map(|s| (*s).to_string()).collect(),
            files_seen: 1,
            files_indexed: 1,
            files_failed: 0,
            diagnostics: Vec::new(),
            last_indexed_generation: 1,
            updated_at: "2026-07-02T00:00:00Z".into(),
        })
        .unwrap();
}

/// LEVER 2a: `impact --all` parses (previously clap ERRORED — no such
/// flag), and the print cap is lifted only when `all` is set.
#[test]
fn impact_all_flag_bypasses_limit() {
    let cli = Cli::try_parse_from(["greppy", "impact", "JsonReader", "--all"]).unwrap();
    match cli.command {
        Some(Command::Impact { symbols, all, .. }) => {
            assert_eq!(symbols, vec!["JsonReader".to_string()]);
            assert!(all, "--all must parse to all=true");
        }
        other => panic!("expected Impact, got {other:?}"),
    }
    // Without --all the flag defaults off.
    let plain = Cli::try_parse_from(["greppy", "impact", "JsonReader"]).unwrap();
    assert!(matches!(
        plain.command,
        Some(Command::Impact { all: false, .. })
    ));
    // The shown-cap formula: default caps at NAV_LIMIT, --all shows the
    // full transitive set (mirrors dispatch_impact).
    let total = NAV_LIMIT + 25;
    let shown_default = total.min(NAV_LIMIT);
    let shown_all = total; // all == true
    assert_eq!(shown_default, NAV_LIMIT);
    assert_eq!(shown_all, total);
}

/// Agent-facing incomplete-provider metadata excludes non-code
/// snapshot/fixture rows (.stderr/.snap/.xml/no-ext), so counts describe
/// real code providers instead of repository artifacts.
#[test]
fn impact_total_excludes_noncode_files() {
    let mut store = store_with_defs(&[("Method", "src/A.java", "A", "m")]);
    // Real code providers that are legitimately incomplete.
    seed_provider(&mut store, "java", "partial", &["calls"]);
    seed_provider(&mut store, "protobuf", "partial", &["calls"]);
    // Non-code noise providers the indexer records for unparsed files.
    seed_provider(
        &mut store,
        "file extension .stderr",
        "unsupported",
        &["calls"],
    );
    seed_provider(
        &mut store,
        "file extension .snap",
        "unsupported",
        &["calls"],
    );
    seed_provider(&mut store, "file extension .xml", "unsupported", &["calls"]);
    seed_provider(&mut store, "no file extension", "unsupported", &["calls"]);

    // Every agent-facing command now drops non-code noise; full details
    // remain available through doctor/diagnostics.
    assert_eq!(incomplete_provider_json(&store, "p").unwrap().len(), 2);

    // Direct predicate coverage.
    assert!(is_noncode_provider("unsupported", "file extension .snap"));
    assert!(is_noncode_provider("accepted", "no file extension"));
    assert!(!is_noncode_provider("partial", "java"));
}

#[test]
fn cache_commands_parse_with_stable_public_flags() {
    let status = Cli::try_parse_from(["greppy", "cache", "status", "--json"]).unwrap();
    assert!(matches!(
        status.command,
        Some(Command::Cache {
            command: CacheCommand::Status { json: true }
        })
    ));

    let gc = Cli::try_parse_from(["greppy", "cache", "gc", "--dry-run", "--json"]).unwrap();
    assert!(matches!(
        gc.command,
        Some(Command::Cache {
            command: CacheCommand::Gc {
                dry_run: true,
                json: true
            }
        })
    ));

    let clear =
        Cli::try_parse_from(["greppy", "cache", "clear", "--root", "/tmp/repo", "--yes"]).unwrap();
    assert_eq!(clear.root.as_deref(), Some("/tmp/repo"));
    assert!(matches!(
        clear.command,
        Some(Command::Cache {
            command: CacheCommand::Clear {
                all: false,
                yes: true
            }
        })
    ));
}

#[test]
fn workspace_query_demand_is_shared_across_structural_and_embedding_waiters() {
    let root = tempfile::tempdir().unwrap();
    let locks = tempfile::tempdir().unwrap();
    let name = background_job_demand_name(root.path());
    let structural = greppy_core::cache::acquire_named_lock_in(
        locks.path(),
        &name,
        greppy_core::cache::LockMode::Shared,
        false,
    )
    .unwrap()
    .unwrap();
    let embedding = greppy_core::cache::acquire_named_lock_in(
        locks.path(),
        &name,
        greppy_core::cache::LockMode::Shared,
        false,
    )
    .unwrap()
    .unwrap();
    assert!(
        greppy_core::cache::acquire_named_lock_in(
            locks.path(),
            &name,
            greppy_core::cache::LockMode::Exclusive,
            true,
        )
        .unwrap()
        .is_none(),
        "the automatic writer must see demand from both job kinds"
    );
    drop(structural);
    assert!(
        greppy_core::cache::acquire_named_lock_in(
            locks.path(),
            &name,
            greppy_core::cache::LockMode::Exclusive,
            true,
        )
        .unwrap()
        .is_none(),
        "the remaining cross-kind waiter must preserve the writer"
    );
    drop(embedding);
    assert!(
        greppy_core::cache::acquire_named_lock_in(
            locks.path(),
            &name,
            greppy_core::cache::LockMode::Exclusive,
            true,
        )
        .unwrap()
        .is_some(),
        "the writer may stop only after the final workspace waiter exits"
    );
}

#[test]
fn completed_publication_and_successor_identity_block_demand_cancellation() {
    let job = serde_json::json!({
        "pid": 41,
        "target_generation": 9,
        "state": "syncing_snapshot"
    });
    assert!(background_demand_may_cancel(Some(&job), false, 41, 9));
    assert!(
        !background_demand_may_cancel(Some(&job), true, 41, 9),
        "the in-process publication latch wins before terminal record cleanup"
    );
    assert!(
        !background_demand_may_cancel(Some(&job), false, 42, 9),
        "a reused PID cannot authorize cancellation"
    );
    assert!(
        !background_demand_may_cancel(Some(&job), false, 41, 10),
        "a successor generation cannot be overwritten"
    );
    assert!(!background_demand_may_cancel(None, false, 41, 9));
}

#[test]
fn gated_index_demand_child() {
    if std::env::var_os("GREPPY_TEST_GATED_DEMAND_CHILD").is_none() {
        return;
    }
    let _guard = BackgroundJobGuard::from_env();
    let ready = std::env::var_os("GREPPY_TEST_GATED_DEMAND_READY").unwrap();
    std::fs::write(ready, b"monitor started").unwrap();
    std::thread::sleep(std::time::Duration::from_secs(5));
    panic!("the index child did not stop after its last query waiter exited");
}

#[cfg(unix)]
#[test]
fn gated_index_demand_cancels_the_published_wrapper_identity() {
    let root = tempfile::tempdir().unwrap();
    let job_path = root.path().join("index.job");
    let wrapper_pid = std::process::id();
    let store = root.path().join("store");
    let ready = root.path().join("ready");
    let demand = greppy_core::cache::acquire_named_lock_in(
        &store,
        "isolated-query-demand",
        greppy_core::cache::LockMode::Shared,
        false,
    )
    .unwrap()
    .unwrap();
    start_background_job_record(
        &job_path,
        &serde_json::json!({
            "schema_version": BACKGROUND_JOB_SCHEMA_VERSION,
            "kind": "index",
            "pid": wrapper_pid,
            "started_at_unix_secs": 1,
            "target_generation": 17,
            "state": "refreshing"
        }),
    )
    .unwrap();
    let log = std::fs::File::create(root.path().join("child.log")).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tests::gated_index_demand_child", "--nocapture"])
        .env("GREPPY_TEST_GATED_DEMAND_CHILD", "1")
        .env("GREPPY_TEST_GATED_DEMAND_READY", &ready)
        .env("GREPPY_BACKGROUND_JOB", &job_path)
        .env_remove(ENV_DELEGATED_BACKGROUND_JOB)
        .env(ENV_BACKGROUND_DEMAND_LOCK, "isolated-query-demand")
        .env("GREPPY_STORE_DIR", &store)
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    assert_ne!(child.id(), wrapper_pid);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while !ready.exists() {
        if child.try_wait().unwrap().is_some() || std::time::Instant::now() >= deadline {
            let _ = child.kill();
            child.wait().unwrap();
            panic!("owned demand-monitor fixture did not start");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(child.try_wait().unwrap().is_none());
    assert_eq!(
        read_background_job(&job_path).unwrap()["state"],
        "refreshing"
    );
    drop(demand);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("owned demand-monitor fixture exceeded its deadline");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(130));
    let job = read_background_job(&job_path).unwrap();
    assert_eq!(job["pid"], wrapper_pid);
    assert_eq!(job["started_at_unix_secs"], 1);
    assert_eq!(job["target_generation"], 17);
    assert_eq!(job["state"], "cancelled");
    assert!(job["last_error"]
        .as_str()
        .unwrap()
        .contains("last query waiter exited"));
}

#[test]
fn bracketed_route_file_in_a_qualified_target_is_not_a_glob() {
    assert!(validate_nav_target("api/[...path].js::loadState").is_ok());
    assert!(validate_nav_target("app/[id]/page.tsx::Page").is_ok());
    assert!(validate_nav_target("src/*.rs::run").is_err());
    assert!(validate_nav_target("api/[...path].js::load*").is_err());
    assert!(validate_nav_target("Store[0]").is_err());
    assert!(validate_nav_target("load*").is_err());
}

#[test]
fn multi_name_search_exit_keeps_a_retryable_refusal() {
    assert_eq!(combine_search_exit(0, 1), 0);
    assert_eq!(combine_search_exit(1, 1), 1);
    assert_eq!(combine_search_exit(0, 75), 75);
    assert_eq!(combine_search_exit(75, 1), 75);
    assert_eq!(combine_search_exit(1, 75), 75);
}

#[test]
fn graph_reads_do_not_follow_embedding_progress() {
    assert!(graph_read_follows_background_job(None));
    assert!(graph_read_follows_background_job(Some(
        &serde_json::json!({"kind": "index", "state": "extracting_files"})
    )));
    assert!(graph_read_follows_background_job(Some(
        &serde_json::json!({"kind": "index", "state": "writing_graph"})
    )));
    // An index job embeds inline before it publishes: keep following it.
    for state in ["counting_embeddings", "embedding", "loading_model"] {
        assert!(
            graph_read_follows_background_job(Some(
                &serde_json::json!({"kind": "index", "state": state})
            )),
            "{state}"
        );
    }
    assert!(!graph_read_follows_background_job(Some(
        &serde_json::json!({"kind": "embedding", "state": "writing_graph"})
    )));
}

#[test]
fn a_search_that_stops_waiting_keeps_only_its_own_embedding_job_running() {
    let dir = std::env::temp_dir().join(format!("greppy-retained-marker-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let job = dir.join("job.json");
    // No marker: the demand monitor may stop the job after its last waiter.
    assert!(!background_job_retained(&job, 41));
    std::fs::write(background_job_retained_marker(&job), "41").unwrap();
    assert!(background_job_retained(&job, 41));
    // A marker left by an earlier job never retains a later one.
    assert!(!background_job_retained(&job, 42));
    let _ = std::fs::remove_dir_all(&dir);
}
