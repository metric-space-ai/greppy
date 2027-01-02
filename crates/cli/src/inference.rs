//! The inference surface the commands touch: which backend a build has,
//! what the daemons report, and how far the embedding pass has come.
//!
//! The daemons themselves live in `inference_daemon.rs`, `embed_daemon.rs`
//! and `summarize_daemon.rs`; this is the part `lib.rs` used to carry.

use super::*;

pub(crate) fn inference_device_identity(device: &greppy_embed_native::DevicePreference) -> String {
    if *device == greppy_embed_native::DevicePreference::Cuda {
        if let Some(index) =
            env_nonempty(ENV_QWEN_CUDA_DEVICE).or_else(|| env_nonempty(ENV_EMBED_CUDA_DEVICE))
        {
            return format!("cuda:{index}");
        }
    }
    device.as_str().to_string()
}

pub(crate) fn embedding_backend_plan(cfg: &EmbeddingModelConfig) -> (String, Option<String>) {
    let EmbeddingModelSource::Gguf { gguf, .. } = &cfg.source;
    let model_bytes = std::fs::metadata(gguf)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let required = greppy_embed_native::estimated_gpu_memory(
        greppy_embed_native::InferenceModelKind::EmbeddingGemma,
        model_bytes,
    );
    let selector = inference_device_identity(&cfg.device);
    let policy = greppy_embed_native::InferencePolicy::from_selector(Some(&selector), false);
    let registry = policy.ok().map(|policy| {
        greppy_embed_native::InferenceBackendRegistry::probe_policy(&policy, required)
    });
    let backend = registry
        .as_ref()
        .and_then(|registry| registry.selected_backend)
        .map(greppy_embed_native::BackendKind::as_str)
        .unwrap_or("unavailable")
        .to_string();
    let device = registry
        .and_then(|registry| registry.selected_device_id)
        .or_else(|| (selector != "auto").then_some(selector));
    (backend, device)
}

pub(crate) fn embedding_generation_complete(
    store: &greppy_store::Store,
    project: &str,
    graph_generation: u64,
    model_id: &str,
) -> bool {
    let key = embedding_complete_key(project);
    store
        .conn()
        .query_row(
            "SELECT value FROM schema_meta WHERE key = ?1",
            [&key],
            |row| row.get::<_, String>(0),
        )
        .ok()
        == Some(format!("{graph_generation}|{model_id}"))
}

/// Delta-only global preparation is safe only with a complete immutable Base.
pub(crate) fn base_embedding_generation_complete(
    store: &greppy_store::Store,
    project: &str,
    model_id: &str,
) -> bool {
    store.is_overlay()
        && store
            .conn()
            .query_row(
                "SELECT EXISTS (
            SELECT 1 FROM greppy_base.workspace_state w, greppy_base.schema_meta m
            WHERE m.key = ?1 AND m.value = CAST(w.graph_generation AS TEXT) || '|' || ?2
        )",
                rusqlite::params![embedding_complete_key(project), model_id],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false)
}

pub(crate) fn background_embedding_path_prefixes() -> Result<Vec<String>> {
    if std::env::var("GREPPY_BACKGROUND_KIND").ok().as_deref() != Some("embedding") {
        return Ok(Vec::new());
    }
    serde_json::from_str(
        &std::env::var("GREPPY_BACKGROUND_EMBED_PATHS").unwrap_or_else(|_| "[]".into()),
    )
    .map_err(|e| Error::Invalid(format!("background embedding path scope: {e}")))
}

/// Scoped readiness is generation/model-specific and never changes the global stamp.
pub(crate) fn embedding_scope_complete_key(project: &str, prefixes: &[String]) -> String {
    let mut prefixes = prefixes.to_vec();
    prefixes.sort();
    prefixes.dedup();
    format!(
        "{}:scope:{}",
        embedding_complete_key(project),
        serde_json::to_string(&prefixes).expect("string paths")
    )
}

pub(crate) fn embedding_scope_complete(
    store: &greppy_store::Store,
    project: &str,
    generation: u64,
    model_id: &str,
    prefixes: &[String],
) -> bool {
    embedding_generation_complete(store, project, generation, model_id)
        || (!prefixes.is_empty()
            && store
                .conn()
                .query_row(
                    "SELECT value FROM schema_meta WHERE key = ?1",
                    [embedding_scope_complete_key(project, prefixes)],
                    |row| row.get::<_, String>(0),
                )
                .ok()
                == Some(format!("{generation}|{model_id}")))
}

pub(crate) fn embedding_progress_value(
    root: &std::path::Path,
    cfg: &EmbeddingModelConfig,
    graph_generation: u64,
) -> serde_json::Value {
    if let Some(mut job) = read_background_job(&background_job_path(root)) {
        let alive = job
            .get("pid")
            .and_then(serde_json::Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
            .is_some_and(process_is_alive);
        job["alive"] = serde_json::json!(alive);
        job["graph_generation"] = serde_json::json!(graph_generation);
        return job;
    }

    let (backend, device) = embedding_backend_plan(cfg);
    serde_json::json!({
        "schema_version": BACKGROUND_JOB_SCHEMA_VERSION,
        "kind": "embedding",
        "state": "starting",
        "alive": false,
        "backend": backend,
        "device": device,
        "graph_generation": graph_generation,
        "completed_spans": 0,
        "total_spans": serde_json::Value::Null,
        "work_assessment": "pending_validation",
        "progress_milli_percent": 0,
        "rate_milli_spans_per_second": serde_json::Value::Null,
        "eta_seconds": serde_json::Value::Null,
        "eta_minutes": serde_json::Value::Null,
        "eta_unix_secs": serde_json::Value::Null,
        "last_error": serde_json::Value::Null,
    })
}

/// Announce the first assessed workload after the launch/validation status.
/// This is a phase transition, not a polling log; terminal failures still flow
/// through the caller's publication observation and error handling.
pub(crate) fn embedding_validation_progress_update(
    progress: Option<&serde_json::Value>,
    announced: &mut bool,
) -> Option<String> {
    let progress = progress?;
    if *announced
        || progress.get("state").and_then(serde_json::Value::as_str) == Some("failed")
        || progress
            .get("last_error")
            .is_some_and(|error| !error.is_null())
        || progress
            .get("work_assessment")
            .and_then(serde_json::Value::as_str)
            != Some("validated")
    {
        return None;
    }
    *announced = true;
    Some(embedding_progress_text(progress))
}

pub(crate) fn embedding_progress_text(progress: &serde_json::Value) -> String {
    let backend = progress
        .get("backend")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    if progress
        .get("work_assessment")
        .and_then(serde_json::Value::as_str)
        == Some("pending_validation")
        || progress.get("state").and_then(serde_json::Value::as_str) == Some("counting_embeddings")
    {
        return format!(
            "semantic index building — validating spans, pending work and ETA measuring (backend {backend})"
        );
    }
    let completed = progress
        .get("completed_spans")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let total = progress
        .get("total_spans")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if let Some(eta) = progress
        .get("eta_seconds")
        .and_then(serde_json::Value::as_u64)
    {
        format!(
            "semantic index building — {completed}/{total} spans, ETA ~{} (backend {backend})",
            format_embedding_eta(eta)
        )
    } else {
        format!(
            "semantic index building — {completed}/{total} spans, ETA measuring (backend {backend})"
        )
    }
}

pub(crate) fn inference_registry_status() -> Result<greppy_embed_native::InferenceBackendRegistry> {
    let cli = cli_inference_override();
    let no_gpu = cli.no_gpu || env_bool(ENV_NO_GPU)?;
    let configured = cli.device.or_else(|| env_nonempty(ENV_DEVICE));
    let policy = greppy_embed_native::InferencePolicy::from_selector(configured.as_deref(), no_gpu)
        .map_err(|error| Error::Invalid(error.to_string()))?;
    Ok(greppy_embed_native::InferenceBackendRegistry::probe_policy(
        &policy,
        combined_inference_gpu_memory(),
    ))
}

pub(crate) fn inference_model_status(embedding_args: EmbeddingCliArgs<'_>) -> serde_json::Value {
    let embedding = match embedding_config_optional(embedding_args) {
        Ok(Some(cfg)) => {
            let EmbeddingModelSource::Gguf { gguf, tokenizer } = cfg.source;
            serde_json::json!({
                "model_id": cfg.model_id,
                "format": "gguf-q4k",
                "embedded": cached_model_digest(&gguf).is_some(),
                "model_sha256": model_file_digest(&gguf).ok(),
                "tokenizer_sha256": model_file_digest(&tokenizer).ok(),
                "model_bytes": std::fs::metadata(&gguf).ok().map(|metadata| metadata.len()),
                "prompt_version": greppy_embed_native::PROMPT_VERSION,
                "task_profile": greppy_embed_native::CODE_RETRIEVAL_PROFILE,
            })
        }
        Ok(None) => serde_json::json!({
            "model_id": DEFAULT_EMBEDDINGGEMMA_MODEL_ID,
            "format": "gguf-q4k",
            "embedded": true,
            "model_sha256": env!("GREPPY_EMBEDDED_GGUF_SHA"),
            "tokenizer_sha256": env!("GREPPY_EMBEDDED_TOK_SHA"),
            "runtime_state": "not_loaded",
            "prompt_version": greppy_embed_native::PROMPT_VERSION,
            "task_profile": greppy_embed_native::CODE_RETRIEVAL_PROFILE,
        }),
        Err(error) => serde_json::json!({"state": "faulted", "last_error": error.to_string()}),
    };
    let summary = match qwen_summary_config_optional() {
        Ok(Some(cfg)) => serde_json::json!({
            "model_id": cfg.model_id,
            "format": "gguf-q4-k-m-mtp",
            "embedded": cached_model_digest(&cfg.gguf).is_some(),
            "model_sha256": model_file_digest(&cfg.gguf).ok(),
            "tokenizer_sha256": model_file_digest(&cfg.tokenizer).ok(),
            "model_bytes": std::fs::metadata(&cfg.gguf).ok().map(|metadata| metadata.len()),
            "prompt_version": greppy_qwen35_native::PROMPT_VERSION,
        }),
        Ok(None) => serde_json::json!({
            "model_id": greppy_qwen35_native::MODEL_ID,
            "format": "gguf-q4-k-m-mtp",
            "embedded": true,
            "model_sha256": env!("GREPPY_EMBEDDED_QWEN35_GGUF_SHA"),
            "tokenizer_sha256": env!("GREPPY_EMBEDDED_QWEN35_TOK_SHA"),
            "runtime_state": "not_loaded",
            "prompt_version": greppy_qwen35_native::PROMPT_VERSION,
        }),
        Err(error) => serde_json::json!({"state": "faulted", "last_error": error.to_string()}),
    };
    serde_json::json!({"embedding": embedding, "summary": summary})
}

pub(crate) fn inference_daemon_status(embedding_args: EmbeddingCliArgs<'_>) -> serde_json::Value {
    #[cfg(any(unix, windows))]
    {
        let embedding = match embedding_config_for_daemon_probe(embedding_args) {
            Ok(Some(cfg)) => {
                let key = embedding_query_cache_key(&cfg);
                embed_daemon::status(&cfg, &key)
            }
            Ok(None) => serde_json::json!({"state": "unavailable"}),
            Err(error) => serde_json::json!({"state": "faulted", "last_error": error.to_string()}),
        };
        let summary = match qwen_summary_config_optional() {
            Ok(Some(cfg)) => {
                let key = qwen_summary_model_key(&cfg);
                summarize_daemon::status(&key)
            }
            Ok(None) => serde_json::json!({"state": "unavailable"}),
            Err(error) => serde_json::json!({"state": "faulted", "last_error": error.to_string()}),
        };
        serde_json::json!({"embedding": embedding, "summary": summary})
    }
    #[cfg(not(any(unix, windows)))]
    {
        serde_json::json!({
            "embedding": {"state": "unsupported"},
            "summary": {"state": "unsupported"},
        })
    }
}

pub(crate) fn embedding_asset_missing_error(error: &Error) -> bool {
    matches!(error, Error::Config(message) if message.contains("EmbeddingGemma assets are unavailable"))
}

pub(crate) fn embedding_config_for_index(
    args: EmbeddingCliArgs<'_>,
) -> Result<Option<EmbeddingModelConfig>> {
    if test_inference_skipped() && !test_embedding_completion_forced() {
        return Ok(None);
    }
    #[cfg(debug_assertions)]
    if std::env::var_os(ENV_TEST_EMBED_ASSET_MISSING).is_some() {
        return embedding_config_required(args).map(Some);
    }
    if test_inference_skipped() {
        return embedding_config_required(args).map(Some);
    }
    // Whether there is anything to embed is known later, and unpacking the
    // model writes 300 MB: `with_model_files` does it then.
    embedding_config_for_daemon_probe(args)
}

/// The configuration with its model files in place.
pub(crate) fn with_model_files(cfg: &EmbeddingModelConfig) -> Result<EmbeddingModelConfig> {
    let EmbeddingModelSource::Gguf { gguf, tokenizer } = &cfg.source;
    let (own_gguf, own_tokenizer) = embeddinggemma_assets::identity_paths();
    if *gguf != std::path::Path::new(&own_gguf)
        || *tokenizer != std::path::Path::new(&own_tokenizer)
    {
        return Ok(cfg.clone());
    }
    let (model_id, source) = embedded_embedding_model()?;
    Ok(EmbeddingModelConfig {
        model_id,
        source,
        ..cfg.clone()
    })
}

fn embedded_embedding_model() -> Result<(String, EmbeddingModelSource)> {
    let (gguf, tokenizer) = embeddinggemma_assets::paths()
        .ok_or_else(|| Error::Config("embedded EmbeddingGemma assets are unavailable".into()))?;
    let source = EmbeddingModelSource::Gguf {
        gguf: gguf.into(),
        tokenizer: tokenizer.into(),
    };
    let source_digest = embedding_source_content_digest(&source)?;
    let model_id = format!("{DEFAULT_EMBEDDINGGEMMA_MODEL_ID}@sha256:{source_digest}");
    Ok((model_id, source))
}

pub(crate) fn embedding_config_for_required_use(
    args: EmbeddingCliArgs<'_>,
) -> Result<EmbeddingModelConfig> {
    embedding_config_required(args)
}

/// Resolve the mandatory embedded EmbeddingGemma model. The `Option` remains
/// only for non-fatal query paths that predate the always-embedded contract.
pub(crate) fn embedding_config_optional(
    args: EmbeddingCliArgs<'_>,
) -> Result<Option<EmbeddingModelConfig>> {
    if test_inference_skipped() {
        return Ok(None);
    }
    embedding_config_required(args).map(Some)
}

/// Resolve the daemon identity without materializing embedded assets.
pub(crate) fn embedding_config_for_daemon_probe(
    args: EmbeddingCliArgs<'_>,
) -> Result<Option<EmbeddingModelConfig>> {
    let device = embedding_device_preference(args.device, args.no_gpu)?;
    let (gguf, tokenizer) = embeddinggemma_assets::identity_paths();
    Ok(Some(EmbeddingModelConfig {
        model_id: embedded_embedding_model_id(),
        source: EmbeddingModelSource::Gguf {
            gguf: gguf.into(),
            tokenizer: tokenizer.into(),
        },
        max_length: None,
        device,
    }))
}

pub(crate) fn qwen_summary_config_optional() -> Result<Option<QwenSummaryConfig>> {
    if test_inference_skipped() {
        return Ok(None);
    }
    let (gguf, tokenizer) = qwen35_assets::identity_paths();
    Ok(Some(QwenSummaryConfig {
        model_id: greppy_qwen35_native::MODEL_ID.to_string(),
        gguf: gguf.into(),
        tokenizer: tokenizer.into(),
        device: qwen_summary_device_preference()?,
    }))
}

/// Only the actual model owner prepares assets; shared clients need identity alone.
pub(crate) fn qwen_summary_config_materialized(
    cfg: &QwenSummaryConfig,
) -> Result<QwenSummaryConfig> {
    let (gguf, tokenizer) = qwen35_assets::identity_paths();
    if cfg.gguf != std::path::Path::new(&gguf) || cfg.tokenizer != std::path::Path::new(&tokenizer)
    {
        return Ok(cfg.clone());
    }
    let (gguf, tokenizer) = qwen35_assets::paths().ok_or_else(|| {
        let detail = format!(
            "Qwen3.5 owner could not prepare model assets under {}; check model-cache permissions, free space and asset integrity",
            greppy_core::cache::models_root().display()
        );
        #[cfg(any(unix, windows))]
        summarize_daemon::report_configuration_failure(&detail);
        Error::Config(detail)
    })?;
    Ok(QwenSummaryConfig {
        gguf: gguf.into(),
        tokenizer: tokenizer.into(),
        ..cfg.clone()
    })
}

pub(crate) fn qwen_summary_device_preference() -> Result<greppy_qwen35_native::DevicePreference> {
    let cli = cli_inference_override();
    if cli.no_gpu || env_bool(ENV_NO_GPU)? {
        return enforce_product_gpu(greppy_qwen35_native::DevicePreference::Cpu);
    }
    let raw = cli
        .device
        .or_else(|| env_nonempty(ENV_DEVICE))
        .unwrap_or_else(|| "auto".to_string());
    let preference = greppy_qwen35_native::DevicePreference::parse(&raw)
        .map_err(|e| Error::Invalid(e.to_string()))?;
    enforce_product_gpu(preference)
}

pub(crate) fn qwen_summary_model_key(cfg: &QwenSummaryConfig) -> String {
    format!(
        "{}:{}:{}:{}:{}:{}:{}",
        cfg.model_id,
        greppy_qwen35_native::PROMPT_VERSION,
        greppy_qwen35_native::TRIAGE_PROMPT_VERSION,
        greppy_qwen35_native::BRIEF_FILTER_VERSION,
        inference_device_identity(&cfg.device),
        model_file_digest(&cfg.gguf).unwrap_or_else(|_| "unknown".into()),
        model_file_digest(&cfg.tokenizer).unwrap_or_else(|_| "unknown".into())
    )
}

pub(crate) fn embedding_config_required(
    args: EmbeddingCliArgs<'_>,
) -> Result<EmbeddingModelConfig> {
    #[cfg(debug_assertions)]
    if std::env::var_os(ENV_TEST_EMBED_ASSET_MISSING).is_some() {
        return Err(Error::Config(
            "embedded EmbeddingGemma assets are unavailable (test failpoint)".into(),
        ));
    }
    let device = embedding_device_preference(args.device, args.no_gpu)?;
    if test_inference_skipped() {
        return Ok(EmbeddingModelConfig {
            model_id: embedded_embedding_model_id(),
            source: EmbeddingModelSource::Gguf {
                gguf: "__greppy_test_skip_inference__.gguf".into(),
                tokenizer: "__greppy_test_skip_inference__.tokenizer.json".into(),
            },
            max_length: None,
            device,
        });
    }
    let (model_id, source) = embedded_embedding_model()?;
    Ok(EmbeddingModelConfig {
        model_id,
        source,
        max_length: None,
        device,
    })
}

fn embedded_embedding_model_id() -> String {
    use sha2::{Digest, Sha256};

    let mut combined = Sha256::new();
    for (name, digest) in [
        (
            "embeddinggemma-300M-Q4_K.gguf",
            env!("GREPPY_EMBEDDED_GGUF_SHA"),
        ),
        ("tokenizer.json", env!("GREPPY_EMBEDDED_TOK_SHA")),
    ] {
        combined.update(name.as_bytes());
        combined.update([0]);
        combined.update(digest.as_bytes());
        combined.update([0]);
    }
    let digest = combined.finalize();
    format!("{DEFAULT_EMBEDDINGGEMMA_MODEL_ID}@sha256:{digest:x}")
}

pub(crate) fn embedding_source_content_digest(source: &EmbeddingModelSource) -> Result<String> {
    use sha2::{Digest, Sha256};

    let EmbeddingModelSource::Gguf { gguf, tokenizer } = source;
    let paths = vec![gguf.clone(), tokenizer.clone()];
    let mut combined = Sha256::new();
    for path in paths {
        let digest = model_file_digest(&path)
            .map_err(|error| Error::io(format!("digest model file {}", path.display()), error))?;
        combined.update(path.file_name().unwrap_or_default().as_encoded_bytes());
        combined.update([0]);
        combined.update(digest.as_bytes());
        combined.update([0]);
    }
    Ok(format!("{:x}", combined.finalize()))
}

pub(crate) fn embedding_device_preference(
    cli_device: Option<&str>,
    cli_no_gpu: bool,
) -> Result<greppy_embed_native::DevicePreference> {
    if cli_no_gpu || env_bool(ENV_NO_GPU)? {
        return enforce_product_gpu(greppy_embed_native::DevicePreference::Cpu);
    }
    let raw = cli_device
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| env_nonempty(ENV_DEVICE))
        .unwrap_or_else(|| "auto".to_string());
    let preference = raw
        .parse::<greppy_embed_native::DevicePreference>()
        .map_err(|e| Error::Invalid(e.to_string()))?;
    enforce_product_gpu(preference)
}

fn enforce_product_gpu(
    preference: greppy_embed_native::DevicePreference,
) -> Result<greppy_embed_native::DevicePreference> {
    // Explicit `cpu` is legal on a product binary: both models ship CPU
    // kernels next to Metal/CUDA. `auto` does not use those kernels; the
    // native loader keeps it on the platform GPU. The `cpu-only` cargo
    // feature stays debug-only and is not required for `--device cpu`.
    // Reject a backend the host cannot load before the native loader starts.
    // `auto` stays legal and picks Metal on macOS, CUDA on Linux.
    let unavailable = match preference {
        #[cfg(target_os = "macos")]
        greppy_embed_native::DevicePreference::Cuda => Some("CUDA is not available on macOS"),
        #[cfg(not(target_os = "macos"))]
        greppy_embed_native::DevicePreference::Metal => Some("Metal is only available on macOS"),
        _ => None,
    };
    if let Some(reason) = unavailable {
        return Err(Error::Invalid(format!(
            "{reason}; use --device auto (Metal on macOS, CUDA on Linux)"
        )));
    }
    Ok(preference)
}

/// Cache key for query embeddings: logical model id + prompt/task contract +
/// content digests. A same-size/same-mtime model replacement cannot reuse a
/// vector computed by different weights.
pub(crate) fn embedding_query_cache_key(cfg: &EmbeddingModelConfig) -> String {
    fn file_fp(path: &std::path::Path) -> String {
        model_file_digest(path).unwrap_or_else(|_| format!("{}:unknown", path.display()))
    }
    let EmbeddingModelSource::Gguf { gguf, tokenizer } = &cfg.source;
    let source_fp = format!("gguf;{};{}", file_fp(gguf), file_fp(tokenizer));
    format!(
        "{}|{}|{}|{}",
        cfg.model_id,
        greppy_embed_native::PROMPT_VERSION,
        greppy_search::EMBEDDINGGEMMA_CODE_RETRIEVAL_PROFILE,
        source_fp
    )
}

pub(crate) fn model_file_digest(path: &std::path::Path) -> std::io::Result<String> {
    if let Some(digest) = cached_model_digest(path) {
        return Ok(digest);
    }
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub(crate) fn embedding_complete_key(project: &str) -> String {
    format!("embedding_complete:{project}")
}

#[cfg(test)]
mod scoped_readiness_tests {
    use super::*;

    #[test]
    fn scope_stamp_does_not_claim_global_or_other_generation_readiness() {
        let store = greppy_store::Store::open_memory().unwrap();
        let paths = vec!["src/scrape".to_owned(), "src/person".to_owned()];
        let key = embedding_scope_complete_key("p", &paths);
        store
            .conn()
            .execute(
                "INSERT INTO schema_meta(key, value) VALUES (?1, ?2)",
                rusqlite::params![key, "7|model-a"],
            )
            .unwrap();
        assert!(embedding_scope_complete(&store, "p", 7, "model-a", &paths));
        let reversed = vec![paths[1].clone(), paths[0].clone(), paths[0].clone()];
        assert!(embedding_scope_complete(
            &store, "p", 7, "model-a", &reversed
        ));
        assert!(!embedding_generation_complete(&store, "p", 7, "model-a"));
        assert!(!embedding_scope_complete(&store, "p", 8, "model-a", &paths));
        assert!(!embedding_scope_complete(&store, "p", 7, "model-b", &paths));
        assert!(!embedding_scope_complete(
            &store,
            "p",
            7,
            "model-a",
            &["src/other".into()]
        ));
        assert!(!embedding_scope_complete(&store, "p", 7, "model-a", &[]));
        store
            .conn()
            .execute(
                "INSERT INTO schema_meta(key, value) VALUES (?1, ?2)",
                rusqlite::params![embedding_complete_key("p"), "7|model-a"],
            )
            .unwrap();
        assert!(embedding_scope_complete(
            &store,
            "p",
            7,
            "model-a",
            &["src/other".into()]
        ));
    }
}
