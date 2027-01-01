//! Shared web-CLI helpers: RPC, supervisor spawn, envelope/error mapping.

use greppy_core::error::{Error, Result};
#[cfg(unix)]
use greppy_web_client::Request;
#[cfg(unix)]
use greppy_web_client::RuntimeStatusProbe;
use greppy_web_client::StatusProbeError;
use greppy_web_client::{new_request_id, ErrorObject, Handshake, Response, SCHEMA};
use serde_json::json;
#[cfg(unix)]
use std::cell::RefCell;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
#[cfg(unix)]
use std::process::{Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, Default, clap::ValueEnum, PartialEq, Eq)]
pub enum RunMode {
    /// Start the script with its own browser, context, and page.
    #[default]
    Standalone,
    /// Bind the script to the selected session's current browser, context, and page.
    Active,
}

pub const EXIT_WEB_INVALID: i32 = 30;
pub const EXIT_WEB_UNAVAILABLE: i32 = 31;
#[allow(dead_code)]
pub const EXIT_WEB_SESSION: i32 = 32;
#[allow(dead_code)]
pub const EXIT_WEB_SCRIPT: i32 = 33;
#[allow(dead_code)]
pub const EXIT_WEB_ENGINE: i32 = 34;
#[allow(dead_code)]
pub const EXIT_WEB_TIMEOUT: i32 = 35;
#[allow(dead_code)]
pub const EXIT_WEB_POLICY: i32 = 36;
#[allow(dead_code)]
pub const EXIT_WEB_LIMIT: i32 = 37;
#[allow(dead_code)]
pub const EXIT_WEB_WORKER: i32 = 38;
#[allow(dead_code)]
pub const EXIT_WEB_ARTIFACT: i32 = 39;

pub fn web_runtime_socket(run_id: &str) -> Option<PathBuf> {
    crate::inference_daemon::Endpoint::for_identity("web-runtime", run_id)
        .map(|endpoint| PathBuf::from(endpoint.address()))
}

#[allow(dead_code)]
pub(super) fn web_run_id() -> String {
    web_run_id_for(None)
}

pub(super) fn web_run_id_for(root: Option<&str>) -> String {
    if let Ok(run_id) = std::env::var("GREPPY_RUN_ID") {
        if !run_id.is_empty() {
            return run_id;
        }
    }
    if let Ok(agent) = std::env::var("GREPPY_WEB_AGENT") {
        let agent = agent.trim();
        if !agent.is_empty() {
            return format!("run_{agent}");
        }
    }
    workspace_run_id(root)
}

fn workspace_run_id(root: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    let key = workspace_dir(root);
    let mut hash = Sha256::new();
    hash.update(b"greppy-web-run\0");
    hash.update(key.to_string_lossy().as_bytes());
    let digest = hash.finalize();
    format!(
        "run_ws_{}",
        digest[..6]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    )
}

pub(super) fn workspace_dir(root: Option<&str>) -> PathBuf {
    if let Some(root) = root {
        if !root.is_empty() {
            return PathBuf::from(root);
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn current_scope_path(root: Option<&str>) -> PathBuf {
    workspace_dir(root).join(".greppy/web/current.json")
}

#[derive(Debug, Clone, Default)]
pub(super) struct CurrentScope {
    pub session: Option<String>,
    pub tab: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct SessionRoute {
    runtime_image_id: String,
    #[serde(default)]
    legacy: bool,
}

fn session_route_path(root: Option<&str>, session: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(session.as_bytes());
    let name = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    workspace_dir(root)
        .join(".greppy/web/session-routes")
        .join(format!("{name}.json"))
}

fn runtime_route_path(root: Option<&str>, runtime_image_id: &str, legacy: bool) -> PathBuf {
    use sha2::{Digest, Sha256};
    let generation = format!("{runtime_image_id}:legacy={legacy}");
    let name = format!("{:x}.json", Sha256::digest(generation.as_bytes()));
    workspace_dir(root)
        .join(".greppy/web/runtime-routes")
        .join(name)
}

fn load_session_route(root: Option<&str>, session: &str) -> Option<SessionRoute> {
    let bytes = std::fs::read(session_route_path(root, session)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn save_session_route(
    root: Option<&str>,
    session: &str,
    ctx: &SupervisorCtx,
) -> std::result::Result<(), ErrorObject> {
    let path = session_route_path(root, session);
    let route = SessionRoute {
        runtime_image_id: ctx.runtime_image_id.clone(),
        legacy: ctx.legacy,
    };
    persist_route(&path, &route)
}

fn save_runtime_route(
    root: Option<&str>,
    ctx: &SupervisorCtx,
) -> std::result::Result<(), ErrorObject> {
    let route = SessionRoute {
        runtime_image_id: ctx.runtime_image_id.clone(),
        legacy: ctx.legacy,
    };
    persist_route(
        &runtime_route_path(root, &ctx.runtime_image_id, ctx.legacy),
        &route,
    )
}

fn persist_route(path: &Path, route: &SessionRoute) -> std::result::Result<(), ErrorObject> {
    let Some(parent) = path.parent() else {
        return Err(unavailable("invalid runtime route path"));
    };
    std::fs::create_dir_all(parent)
        .map_err(|error| unavailable(&format!("cannot create runtime route directory: {error}")))?;
    let bytes = serde_json::to_vec_pretty(route)
        .map_err(|error| unavailable(&format!("cannot encode runtime route: {error}")))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .map_err(|error| unavailable(&format!("cannot create session route: {error}")))?;
    use std::io::Write as _;
    temporary
        .write_all(&bytes)
        .and_then(|_| temporary.flush())
        .map_err(|error| unavailable(&format!("cannot persist session route: {error}")))?;
    temporary
        .persist(path)
        .map_err(|error| unavailable(&format!("cannot install session route: {}", error.error)))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| unavailable(&format!("cannot protect session route: {error}")))?;
    }
    Ok(())
}

fn known_runtime_routes(root: Option<&str>) -> Vec<SessionRoute> {
    let directory = workspace_dir(root).join(".greppy/web/runtime-routes");
    std::fs::read_dir(directory)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| std::fs::read(entry.path()).ok())
        .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
        .collect()
}

pub(super) fn remove_session_route(root: Option<&str>, session: &str) {
    let _ = std::fs::remove_file(session_route_path(root, session));
}

fn remove_runtime_routes(root: Option<&str>, runtime_image_id: &str, legacy: bool) {
    let clear_scope = read_current_scope(root)
        .session
        .as_deref()
        .and_then(|session| load_session_route(root, session))
        .is_some_and(|route| route.runtime_image_id == runtime_image_id && route.legacy == legacy);
    let _ = std::fs::remove_file(runtime_route_path(root, runtime_image_id, legacy));
    let directory = workspace_dir(root).join(".greppy/web/session-routes");
    if let Ok(entries) = std::fs::read_dir(directory) {
        for entry in entries.flatten() {
            let path = entry.path();
            let matches = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<SessionRoute>(&bytes).ok())
                .is_some_and(|route| {
                    route.runtime_image_id == runtime_image_id && route.legacy == legacy
                });
            if matches {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    if clear_scope {
        let _ = std::fs::remove_file(current_scope_path(root));
    }
}

fn select_route_capability(
    saved_cookie: Option<String>,
    current_token: Option<String>,
    is_current_image: bool,
) -> Option<String> {
    saved_cookie.or_else(|| is_current_image.then_some(current_token).flatten())
}
/// Drop only the remembered session that the runtime actually rejected.
///
/// A stored session belongs to a runtime that may be gone -- after a crash,
/// a `runtime stop`, a rebuilt binary or a reboot. Passing the dead id on
/// makes every command fail, including `open`, which should recover. A failed
/// explicit request for some other session is not evidence against this cache.
pub(super) fn forget_current_session(root: Option<&str>, rejected_session: &str) -> bool {
    let scope = read_current_scope(root);
    if scope.session.as_deref() != Some(rejected_session) {
        return false;
    }
    let path = current_scope_path(root);
    if scope.tab.is_none() {
        return std::fs::remove_file(&path).is_ok();
    }
    // A tab belongs to the rejected session; do not retain an orphan tab id.
    std::fs::write(&path, "{}\n").is_ok()
}

/// Did the runtime reject the request because the remembered session is
/// unusable — either gone, or wedged in a terminal state?
///
/// A session that failed once stays failed: every later call answers
/// `illegal session transition Failed -> Busy`. From the caller's side that is
/// the same situation as a session that no longer exists, and the same cure
/// applies — forget it and open a new one. Without this a single failed
/// operation poisons every command that follows.
pub(super) fn is_missing_session(error: &ErrorObject) -> bool {
    // Messages may contain untrusted option labels or other page content.
    // Only the runtime's typed missing-session result can invalidate a cached
    // session; diagnostic wording is not a lifecycle signal.
    error.code == "session_not_found"
}

/// A remembered session that has ended is replaced. One that the caller named
/// and that was never the remembered one must still fail as not found.
///
/// Of several commands at once each finds the same ended session, and the first
/// has replaced it when the next one looks: that one goes on in the new session.
pub(super) fn ended_session_is_replaceable(
    root: Option<&str>,
    ended: &str,
    named: bool,
    error: &ErrorObject,
) -> bool {
    is_missing_session(error)
        && (!named || read_current_scope(root).session.as_deref() == Some(ended))
}

pub(super) fn read_current_scope(root: Option<&str>) -> CurrentScope {
    let path = current_scope_path(root);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return CurrentScope::default();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return CurrentScope::default();
    };
    CurrentScope {
        session: value
            .get("session")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        tab: value
            .get("tab")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    }
}

pub(super) fn write_current_scope(
    root: Option<&str>,
    session: &str,
    tab: Option<&str>,
) -> std::result::Result<(), ErrorObject> {
    let path = current_scope_path(root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| invalid(&format!("cannot create {}: {error}", parent.display())))?;
    }
    let mut body = json!({ "session": session });
    if let Some(tab) = tab.filter(|tab| !tab.is_empty()) {
        body["tab"] = json!(tab);
    }
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&body).unwrap_or_else(|_| b"{}\n".to_vec()),
    )
    .map_err(|error| invalid(&format!("cannot write {}: {error}", path.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn nonempty_flag(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub(super) fn no_session(message: &str) -> ErrorObject {
    ErrorObject::new(
        "NO_SESSION",
        message,
        new_request_id(),
        EXIT_WEB_INVALID,
        "greppy web open URL",
    )
}

pub(super) fn resolve_session(
    root: Option<&str>,
    flagged: Option<String>,
) -> std::result::Result<String, ErrorObject> {
    if let Some(session) = nonempty_flag(flagged) {
        return Ok(session);
    }
    if let Ok(session) = std::env::var("GREPPY_WEB_SESSION") {
        let session = session.trim();
        if !session.is_empty() {
            return Ok(session.to_owned());
        }
    }
    if let Some(session) = read_current_scope(root).session {
        return Ok(session);
    }
    Err(no_session(
        "no current web session; pass --session, set GREPPY_WEB_SESSION, or run greppy web open URL",
    ))
}

/// Did the caller name the session, rather than continue the remembered one?
pub(super) fn names_session(flagged: &Option<String>) -> bool {
    let filled = |name: &str| !name.trim().is_empty();
    flagged.as_deref().is_some_and(filled)
        || std::env::var("GREPPY_WEB_SESSION").is_ok_and(|name| filled(&name))
}

pub(super) fn resolve_tab(root: Option<&str>, flagged: Option<String>) -> Option<String> {
    if let Some(tab) = nonempty_flag(flagged) {
        return Some(tab);
    }
    if let Ok(tab) = std::env::var("GREPPY_WEB_TAB") {
        let tab = tab.trim();
        if !tab.is_empty() {
            return Some(tab.to_owned());
        }
    }
    read_current_scope(root).tab
}

pub(super) fn inject_agent_id(mut payload: serde_json::Value) -> serde_json::Value {
    if let Ok(agent) = std::env::var("GREPPY_WEB_AGENT") {
        let agent = agent.trim();
        if !agent.is_empty() {
            if let Some(object) = payload.as_object_mut() {
                object.entry("agent_id").or_insert_with(|| json!(agent));
            }
        }
    }
    payload
}

pub(super) fn status(json: bool, root: Option<&str>) -> Result<i32> {
    match ensure_supervisor(root, &SupervisorSpawn::default()) {
        Ok(ctx) => rpc_on(&ctx, json, "web.status", json!({}), None),
        Err(error) => emit_error(json, error),
    }
}

pub(super) fn runtime_run_id(root: Option<&str>) -> (String, String) {
    let run_id = web_run_id_for(root);
    let identity = match root {
        Some(root) => format!("{run_id}:{root}"),
        None => run_id.clone(),
    };
    (run_id, identity)
}

fn runtime_identity_for_image(identity: &str, runtime_image_id: &str) -> String {
    format!("{identity}:image:{runtime_image_id}")
}

fn valid_runtime_image_id(runtime_image_id: &str) -> bool {
    runtime_image_id
        .strip_prefix("sha256:")
        .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn valid_session_route_image(route: &SessionRoute) -> bool {
    // Pre-generation daemons advertise their historical build tag, not a
    // content SHA. It never selects a socket: legacy routes use only the
    // workspace-derived legacy identity and that socket's own attach cookie.
    // The authenticated live status must still match the saved build tag.
    route.legacy || valid_runtime_image_id(&route.runtime_image_id)
}

pub(super) fn runtime_status(json: bool, root: Option<&str>) -> Result<i32> {
    runtime_control_status(json, root, None)
}

fn runtime_control_status(
    json: bool,
    root: Option<&str>,
    stop_acknowledged: Option<bool>,
) -> Result<i32> {
    let (run_id, identity) = runtime_run_id(root);
    let runtime = match resolve_runtime() {
        Ok(runtime) => runtime,
        Err(error) => return emit_error(json, error),
    };
    let image = match greppy_web_client::runtime_image_id(&runtime.executable) {
        Ok(image) => image,
        Err(error) => {
            return emit_error(
                json,
                unavailable(&format!("cannot identify web-runtime executable: {error}")),
            )
        }
    };
    let identity = runtime_identity_for_image(&identity, &image);
    let Some(socket) = web_runtime_socket(&identity) else {
        return emit_error(json, unavailable("cannot allocate web-runtime socket"));
    };
    if stop_acknowledged == Some(true) {
        // Reuse the existing owned-drain confirmation budget, not a new request.
        let _ = wait_runtime_socket_closed(&socket);
    }
    let running = socket_connected(&socket);
    let live = match crate::web_attach::current_token().or_else(|| load_attach_cookie(&socket)) {
        Some(capability) if running => live_runtime_status(&socket, &run_id, &capability),
        _ => None,
    };
    let mut payload = json!({
        "schema": SCHEMA,
        "status": "ok",
        "result": {
            "running": running,
            "owned": live.is_some(),
            "runtime_build_id": live.as_ref().map(|status| &status.runtime_image_id),
            "sessions": live.as_ref().map(|status| status.sessions),
            "run_id": run_id,
            "socket": socket,
        }
    });
    let mut code = 0;
    if let Some(acknowledged) = stop_acknowledged {
        payload["result"]["stop_requested"] = json!(acknowledged);
        payload["result"]["stopped"] = json!(!running);
        if running {
            let next = if live.is_some() || acknowledged {
                "inspect greppy web runtime status --json; shutdown has not been confirmed"
            } else {
                "run greppy web runtime stop from the runtime's authenticated owner context"
            };
            let error = ErrorObject::new(
                "runtime_stop_unconfirmed",
                "web runtime is still reachable; shutdown was not confirmed",
                new_request_id(),
                EXIT_WEB_UNAVAILABLE,
                next,
            );
            code = error.exit_code;
            payload["status"] = json!("error");
            payload["error"] = json!(error);
        }
    }
    emit_web(json, &payload)?;
    Ok(code)
}

pub(super) fn runtime_stop(json: bool, root: Option<&str>) -> Result<i32> {
    let acknowledged = shutdown_runtime(root);
    runtime_control_status(json, root, Some(acknowledged))
}

pub(super) fn runtime_restart(json: bool, root: Option<&str>) -> Result<i32> {
    if let Err(error) = crate::web_attach::claim_persistent_parent() {
        return emit_error(
            json,
            unavailable(&format!("failed to claim runtime owner: {error}")),
        );
    }
    shutdown_runtime(root);
    match ensure_supervisor(root, &SupervisorSpawn::default()) {
        Ok(ctx) => rpc_on(&ctx, json, "web.status", json!({}), None),
        Err(error) => emit_error(json, error),
    }
}

pub(super) fn doctor(json: bool, _root: Option<&str>) -> Result<i32> {
    crate::startup_trace("web.doctor.enter");
    let runtime = match resolve_runtime() {
        Ok(runtime) => runtime,
        Err(error) => return emit_error(json, error),
    };
    crate::startup_trace("web.doctor.resolved");
    let handshake = Handshake::runtime_facts();
    let runtime_build_id = match greppy_web_client::runtime_image_id(&runtime.executable) {
        Ok(identity) => identity,
        Err(error) => {
            return emit_error(
                json,
                unavailable(&format!("cannot identify web-runtime executable: {error}")),
            )
        }
    };
    let stamp = runtime
        .dist
        .as_ref()
        .map(|dist| dist.join(".greppy-web-runtime-dist"));
    let payload = json!({
        "schema": SCHEMA,
        "status": "ok",
        "result": {
            "executable": runtime.executable,
            "dist": runtime.dist,
            "stamp": stamp,
            "protocol_version": handshake.protocol_version,
            "runtime_build_id": runtime_build_id,
            "playwright_compatibility_version": handshake.playwright_compatibility_version,
            "servo_revision": handshake.servo_revision,
            "v8_revision": handshake.v8_revision,
            "platform": handshake.platform,
            "architecture": handshake.architecture,
            "supported_capabilities": handshake.supported_capabilities,
            "compatibility_coverage_level": handshake.compatibility_coverage_level,
            "max_message_bytes": handshake.max_message_bytes,
            "max_artifact_bytes": handshake.max_artifact_bytes,
        }
    });
    emit_web(json, &payload)?;
    Ok(0)
}

pub(super) fn run(
    root: Option<&str>,
    session: Option<String>,
    script_file: Option<String>,
    script_stdin: bool,
    timeout: Option<u64>,
    mode: RunMode,
    json: bool,
) -> Result<i32> {
    let session = match resolve_session(root, session) {
        Ok(session) => session,
        Err(error) => return emit_error(json, error),
    };
    if script_file.is_some() && script_stdin {
        return emit_error(
            json,
            invalid("web run accepts only one of --script-file or --script-stdin"),
        );
    }
    let (script_source, script_file_field, script_text) = if script_stdin {
        let mut text = String::new();
        io::stdin()
            .read_to_string(&mut text)
            .map_err(|error| Error::Io {
                context: "read --script-stdin".into(),
                source: error,
            })?;
        if text.is_empty() {
            return emit_error(json, invalid("--script-stdin was empty"));
        }
        ("stdin", None, Some(text))
    } else if let Some(path) = script_file {
        let text = std::fs::read_to_string(&path).map_err(|error| Error::Io {
            context: format!("read script {path}"),
            source: error,
        })?;
        ("file", Some(path), Some(text))
    } else {
        return emit_error(
            json,
            invalid("web run requires --script-file FILE or --script-stdin"),
        );
    };
    let payload = build_run_payload(
        &session,
        script_source,
        script_file_field.as_deref(),
        script_text.as_deref(),
        timeout,
        mode,
    );
    match rpc_response(root, "web.run", payload, Some(session.clone())) {
        Err(error) => emit_error(json, error),
        Ok(mut response) => {
            if let Err(error) = export_trace_artifacts(root, &session, &response) {
                if response.status == "ok" {
                    return emit_error(json, error);
                }
                response.artifacts.push(json!({
                    "kind": "trace_export_error",
                    "code": error.code,
                    "message": error.message,
                    "requested_exports_preserved": true,
                }));
            }
            emit_response(json, response)
        }
    }
}

fn export_trace_artifacts(
    root: Option<&str>,
    session: &str,
    response: &Response,
) -> std::result::Result<(), ErrorObject> {
    let exports = trace_exports(response);
    for export in &exports {
        let id = export
            .get("id")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let destination = export
            .get("path")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        if id.is_empty() || destination.is_empty() {
            return Err(invalid("trace export metadata was incomplete"));
        }
        let artifact = rpc_response(
            root,
            "web.artifact.path",
            json!({"session_id":session,"id":id}),
            Some(session.to_owned()),
        )?;
        if artifact.status != "ok" {
            return Err(artifact
                .error
                .unwrap_or_else(|| invalid("trace artifact path failed")));
        }
        let source = artifact
            .result
            .as_ref()
            .and_then(|value| value.get("path"))
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let bytes = std::fs::read(source).map_err(|error| {
            ErrorObject::new(
                "ARTIFACT_IO",
                format!("cannot read trace artifact: {error}"),
                response.request_id.clone(),
                EXIT_WEB_ARTIFACT,
                "retry web run",
            )
        })?;
        export_regular_file(Path::new(destination), &bytes)?;
    }
    Ok(())
}

fn trace_exports(response: &Response) -> Vec<serde_json::Value> {
    let mut exports = response
        .result
        .as_ref()
        .and_then(|value| value.get("trace_exports"))
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    for artifact in &response.artifacts {
        if let (Some(id), Some(path)) = (
            artifact.get("id").and_then(|value| value.as_str()),
            artifact
                .get("requested_path")
                .and_then(|value| value.as_str()),
        ) {
            let duplicate = exports.iter().any(|export| {
                export.get("id").and_then(|value| value.as_str()) == Some(id)
                    && export.get("path").and_then(|value| value.as_str()) == Some(path)
            });
            if !path.is_empty() && !duplicate {
                exports.push(json!({"id":id,"path":path}));
            }
        }
    }
    exports
}

fn build_run_payload(
    session: &str,
    script_source: &str,
    script_file: Option<&str>,
    script_text: Option<&str>,
    timeout: Option<u64>,
    mode: RunMode,
) -> serde_json::Value {
    let mut payload = json!({
        "session_id": session,
        "script_source": script_source,
    });
    if let Some(path) = script_file {
        payload["script_file"] = json!(path);
    }
    if let Some(text) = script_text {
        payload["script_text"] = json!(text);
    }
    if let Some(timeout) = timeout {
        payload["timeout_seconds"] = json!(timeout);
    }
    if mode == RunMode::Active {
        payload["bind_session_page"] = json!(true);
    }
    payload
}

pub(super) fn screenshot(
    root: Option<&str>,
    session: Option<String>,
    output: Option<String>,
    render_complete: bool,
    json: bool,
) -> Result<i32> {
    let session = match resolve_session(root, session) {
        Ok(session) => session,
        Err(error) => return emit_error(json, error),
    };
    let payload = json!({
        "session_id": session,
        "renderComplete": render_complete,
    });
    match ensure_supervisor(root, &SupervisorSpawn::default()) {
        Err(error) => emit_error(json, error),
        Ok(ctx) => {
            #[cfg(not(unix))]
            {
                let _ = (ctx, payload, session, output);
                emit_error(json, unavailable("web runtime sockets require Unix"))
            }
            #[cfg(unix)]
            {
                let mut request = Request::new(&ctx.run_id, "web.screenshot", payload);
                request.session_id = Some(session);
                request.capability = ctx.capability.clone();
                match greppy_web_client::unix_request_in_turn(
                    &ctx.socket,
                    &request,
                    Duration::from_secs(120),
                ) {
                    Err(error) => emit_error(
                        json,
                        ErrorObject::new(
                            "runtime_unavailable",
                            error.to_string(),
                            request.request_id,
                            EXIT_WEB_UNAVAILABLE,
                            "retry greppy web doctor",
                        ),
                    ),
                    Ok(mut response) => {
                        if response.status == "ok" {
                            if let Some(dest) = output.as_deref() {
                                if let Err(error) =
                                    export_screenshot_artifact(&ctx.run_id, &mut response, dest)
                                {
                                    return emit_error(json, error);
                                }
                            }
                        }
                        emit_response(json, response)
                    }
                }
            }
        }
    }
}

pub(super) fn artifact_store_root(run_id: &str) -> PathBuf {
    let base = std::env::var("GREPPY_STORE_DIR")
        .or_else(|_| std::env::var("GREPPY_WEB_RUNTIME_DIR"))
        .or_else(|_| std::env::var("GREPPY_RUNTIME_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("greppy-web-runtime"));
    base.join("web-runtime").join(run_id)
}

pub(super) fn export_screenshot_artifact(
    run_id: &str,
    response: &mut Response,
    dest: &str,
) -> std::result::Result<(), ErrorObject> {
    let object_path = response
        .result
        .as_ref()
        .and_then(|value| value.get("object_path"))
        .and_then(|value| value.as_str())
        .unwrap_or("");
    if object_path.is_empty()
        || Path::new(object_path).is_absolute()
        || Path::new(object_path)
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(invalid(
            "screenshot object_path is not a confined artifact path",
        ));
    }
    let src = artifact_store_root(run_id).join(object_path);
    if is_symlink(&src) {
        return Err(invalid("refusing symlink artifact object"));
    }
    let bytes = std::fs::read(&src).map_err(|error| {
        ErrorObject::new(
            "artifact_unavailable",
            format!("cannot read screenshot artifact: {error}"),
            new_request_id(),
            EXIT_WEB_ARTIFACT,
            "retry greppy web screenshot",
        )
    })?;
    export_regular_file(Path::new(dest), &bytes)?;
    // --output delivers the image as a file. Keep its receipt and artifact
    // identity, without duplicating the image bytes into the agent context.
    // Only change the reply after the export succeeds.
    if let Some(result) = response
        .result
        .as_mut()
        .and_then(serde_json::Value::as_object_mut)
    {
        result.remove("png_base64");
        result.remove("cursor");
        result.remove("truncated");
        result.insert("output_path".into(), json!(dest));
    }
    Ok(())
}

pub(super) fn lexical_output_path(dest: &Path) -> std::result::Result<PathBuf, ErrorObject> {
    if dest.as_os_str().is_empty() {
        return Err(invalid("--output path is empty"));
    }
    let mut out = if dest.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().map_err(|error| {
            invalid(&format!(
                "cannot resolve --output against current_dir: {error}"
            ))
        })?
    };
    for component in dest.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(invalid("--output path is empty"));
    }
    Ok(out)
}

/// Where a file can go that may not be written at `dest`: an agent has no
/// `/tmp`, but a directory of its own.
fn instead_of(dest: &Path, temporary: &Path) -> String {
    match dest.file_name() {
        Some(name) if !dest.starts_with(temporary) => {
            format!("; write {} instead", temporary.join(name).display())
        }
        _ => String::new(),
    }
}

pub(super) fn export_regular_file(
    dest: &Path,
    bytes: &[u8],
) -> std::result::Result<(), ErrorObject> {
    let dest = lexical_output_path(dest)?;
    let mut cursor = dest.clone();
    loop {
        match std::fs::symlink_metadata(&cursor) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(invalid(
                    "refusing --output that is or is reached through a symlink",
                ));
            }
            Ok(meta) if cursor == dest => {
                if meta.is_dir() {
                    return Err(invalid("refusing to overwrite a directory --output"));
                }
                return Err(invalid("refusing to overwrite an existing --output file"));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(invalid("--output ancestor is not a directory"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound && cursor == dest => {}
            Err(error) => {
                return Err(invalid(&format!("cannot stat --output path: {error}")));
            }
        }
        match cursor.parent() {
            Some(parent) if parent != cursor.as_path() && !parent.as_os_str().is_empty() => {
                cursor = parent.to_path_buf();
            }
            _ => break,
        }
    }
    #[cfg(unix)]
    {
        use std::fs::OpenOptions;
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&dest)
            .map_err(|error| {
                let place = match error.kind() {
                    io::ErrorKind::PermissionDenied => instead_of(&dest, &std::env::temp_dir()),
                    _ => String::new(),
                };
                invalid(&format!(
                    "cannot create --output {}: {error}{place}",
                    dest.display()
                ))
            })?;
        file.write_all(bytes)
            .map_err(|error| invalid(&format!("cannot write --output: {error}")))?;
        file.flush()
            .map_err(|error| invalid(&format!("cannot flush --output: {error}")))?;
    }
    #[cfg(not(unix))]
    {
        let _ = bytes;
        return Err(unavailable("web screenshot --output requires Unix"));
    }
    #[cfg(unix)]
    Ok(())
}

#[derive(Default)]
pub(super) struct SupervisorSpawn {
    pub(super) fixture_url: Option<String>,
    pub(super) search_endpoint: Option<String>,
}

pub(super) fn rpc(
    root: Option<&str>,
    json_out: bool,
    operation: &str,
    payload: serde_json::Value,
    session_id: Option<String>,
) -> Result<i32> {
    rpc_with_spawn(
        root,
        json_out,
        operation,
        payload,
        session_id,
        SupervisorSpawn::default(),
    )
}

fn requested_rpc_session(payload: &serde_json::Value, fallback: Option<&str>) -> Option<String> {
    // The runtime gives the payload priority over the envelope session.
    payload
        .get("session_id")
        .and_then(|value| value.as_str())
        .or(fallback)
        .map(str::to_owned)
}

pub(super) fn rpc_with_spawn(
    root: Option<&str>,
    json_out: bool,
    operation: &str,
    payload: serde_json::Value,
    session_id: Option<String>,
    spawn: SupervisorSpawn,
) -> Result<i32> {
    rpc_with_spawn_legacy(root, json_out, operation, payload, session_id, spawn, None)
}

pub(super) fn rpc_structured_dom(
    root: Option<&str>,
    json_out: bool,
    payload: serde_json::Value,
    session_id: String,
    legacy_source: &str,
) -> Result<i32> {
    rpc_with_spawn_legacy(
        root,
        json_out,
        "web.structured_dom",
        payload,
        Some(session_id),
        SupervisorSpawn::default(),
        Some(legacy_source),
    )
}

fn rpc_with_spawn_legacy(
    root: Option<&str>,
    json_out: bool,
    operation: &str,
    payload: serde_json::Value,
    session_id: Option<String>,
    spawn: SupervisorSpawn,
    legacy_source: Option<&str>,
) -> Result<i32> {
    // Match the runtime's payload-first resolution, not a user-controlled
    // error message or an unrelated currently selected session.
    let rejected_session = requested_rpc_session(&payload, session_id.as_deref());
    match supervisor_for_session(root, &spawn, rejected_session.as_deref()) {
        Ok(ctx) => {
            // Older live daemons predate the typed DOM channel. Preserve
            // their existing query implementation, under their normal CSP
            // enforcement. Never route caller JavaScript through the trusted
            // channel or select legacy behavior for a new image generation.
            let (operation, payload) = match legacy_source.filter(|_| ctx.legacy) {
                Some(source) => (
                    "web.evaluate",
                    json!({"session_id": rejected_session, "source": source}),
                ),
                None => (operation, payload),
            };
            let looser = looser_text_query(operation, &payload);
            match rpc_on_response(&ctx, operation, payload, session_id) {
                Ok(mut response) => {
                    if let Some((query, looser)) = looser {
                        answer_with_longer_texts(&ctx, &mut response, &query, looser);
                    }
                    // A remembered session that turns out to be gone or wedged
                    // would otherwise poison every later command too. Forgetting
                    // it here means this call still reports the failure honestly
                    // and the next one starts clean, without the caller having to
                    // know that a state file exists.
                    if response.error.as_ref().is_some_and(is_missing_session)
                        || operation == "web.session.close"
                        || operation == "session.close"
                    {
                        if let Some(session) = rejected_session.as_deref() {
                            forget_current_session(root, session);
                            remove_session_route(root, session);
                        }
                    } else {
                        let routed_session = response
                            .result
                            .as_ref()
                            .and_then(|value| value.get("session_id"))
                            .and_then(|value| value.as_str())
                            .or(rejected_session.as_deref());
                        if let Some(session) = routed_session {
                            if let Err(error) = save_session_route(root, session, &ctx) {
                                return emit_error(json_out, error);
                            }
                        }
                    }
                    let response = super::results::with_whole_text(root, json_out, response);
                    emit_response(json_out, response)
                }
                Err(error) => {
                    if is_missing_session(&error) {
                        if let Some(session) = rejected_session.as_deref() {
                            forget_current_session(root, session);
                            remove_session_route(root, session);
                        }
                    }
                    emit_error(json_out, error)
                }
            }
        }
        Err(error) => emit_error(json_out, error),
    }
}

/// For a `text=` query, which compares the whole text of an element: the query
/// for a part of it, and the same request with that.
fn looser_text_query(
    operation: &str,
    payload: &serde_json::Value,
) -> Option<(String, serde_json::Value)> {
    if operation != "web.structured_dom" {
        return None;
    }
    let query = super::see::part_query(payload["query"].as_str()?)?;
    let mut request = payload.clone();
    request["query"] = json!(query);
    Some((query, request))
}

/// "No match" alone reads as if the page did not say it: answer with the
/// elements that say it within a longer text, and say that they do.
fn answer_with_longer_texts(
    ctx: &SupervisorCtx,
    response: &mut greppy_web_client::Response,
    query: &str,
    request: serde_json::Value,
) {
    let count = |response: &greppy_web_client::Response| {
        let value = response.result.as_ref()?.get("value")?;
        value.get("count")?.as_f64()
    };
    if count(response) != Some(0.0) {
        return;
    }
    let session = requested_rpc_session(&request, None);
    let found = rpc_on_response(ctx, "web.structured_dom", request, session);
    let Some(mut found) = found
        .ok()
        .filter(|found| count(found).is_some_and(|count| count > 0.0))
    else {
        return;
    };
    if let Some(result) = found.result.as_mut() {
        result["hint"] = json!(super::see::part_note(query));
    }
    *response = found;
}

/// Session creation and its first dependent request must select the same
/// configured owner, including an explicit search endpoint or fixture.
pub(super) fn supervisor_for_session(
    root: Option<&str>,
    spawn: &SupervisorSpawn,
    session: Option<&str>,
) -> std::result::Result<SupervisorCtx, ErrorObject> {
    if let Some(session) = session {
        let mut current_image: Option<Option<String>> = None;
        let mut matches_current_image = |runtime_image_id: &str, legacy: bool| -> bool {
            if legacy {
                return false;
            }
            let image = current_image.get_or_insert_with(|| {
                resolve_runtime().ok().and_then(|runtime| {
                    greppy_web_client::runtime_image_id(&runtime.executable).ok()
                })
            });
            image.as_deref() == Some(runtime_image_id)
        };
        if let Some(route) = load_session_route(root, session) {
            if !valid_session_route_image(&route) {
                remove_session_route(root, session);
                return Err(unavailable(
                    "saved session route has an invalid runtime image identity",
                ));
            }
            let (route_run_id, route_identity) = runtime_run_id(root);
            let route_identity = if route.legacy {
                route_identity
            } else {
                runtime_identity_for_image(&route_identity, &route.runtime_image_id)
            };
            let Some(route_socket) = web_runtime_socket(&route_identity) else {
                return Err(unavailable("cannot allocate saved session runtime socket"));
            };
            let capability = select_route_capability(
                load_attach_cookie(&route_socket),
                crate::web_attach::current_token(),
                matches_current_image(&route.runtime_image_id, route.legacy),
            );
            if let Some(capability) = capability {
                if let Some(live) = route_runtime_status(
                    &route_socket,
                    &route_run_id,
                    &capability,
                    RUNTIME_BUSY_BUDGET,
                )? {
                    if live.runtime_image_id == route.runtime_image_id {
                        return Ok(SupervisorCtx {
                            socket: route_socket,
                            run_id: route_run_id,
                            capability,
                            runtime_image_id: route.runtime_image_id,
                            legacy: route.legacy,
                        });
                    }
                }
            } else if socket_connected(&route_socket) {
                return Err(not_owned(
                    "saved session has no available owner capability in this context",
                ));
            }
            remove_session_route(root, session);
        }
        for route in known_runtime_routes(root) {
            if !valid_session_route_image(&route) {
                continue;
            }
            let (route_run_id, route_identity) = runtime_run_id(root);
            let route_identity = if route.legacy {
                route_identity
            } else {
                runtime_identity_for_image(&route_identity, &route.runtime_image_id)
            };
            let Some(route_socket) = web_runtime_socket(&route_identity) else {
                continue;
            };
            let capability = select_route_capability(
                load_attach_cookie(&route_socket),
                crate::web_attach::current_token(),
                matches_current_image(&route.runtime_image_id, route.legacy),
            );
            if let Some(capability) = capability {
                if let Some(live) = live_runtime_status(&route_socket, &route_run_id, &capability) {
                    if live.runtime_image_id == route.runtime_image_id
                        && runtime_has_session(&route_socket, &route_run_id, &capability, session)
                    {
                        let ctx = SupervisorCtx {
                            socket: route_socket,
                            run_id: route_run_id,
                            capability,
                            runtime_image_id: route.runtime_image_id,
                            legacy: route.legacy,
                        };
                        save_session_route(root, session, &ctx)?;
                        return Ok(ctx);
                    }
                }
            }
        }
        // Upgrade from clients which predate route files: interrogate only the
        // authenticated legacy workspace endpoint, and adopt it only when its
        // owner-filtered session inventory contains this exact session.
        let (legacy_run_id, legacy_identity) = runtime_run_id(root);
        if let Some(legacy_socket) = web_runtime_socket(&legacy_identity) {
            let capability = load_attach_cookie(&legacy_socket);
            if let Some(capability) = capability {
                if let Some(live) = route_runtime_status(
                    &legacy_socket,
                    &legacy_run_id,
                    &capability,
                    RUNTIME_BUSY_BUDGET,
                )? {
                    if runtime_has_session(&legacy_socket, &legacy_run_id, &capability, session) {
                        let ctx = SupervisorCtx {
                            socket: legacy_socket,
                            run_id: legacy_run_id,
                            capability,
                            runtime_image_id: live.runtime_image_id,
                            legacy: true,
                        };
                        save_runtime_route(root, &ctx)?;
                        save_session_route(root, session, &ctx)?;
                        return Ok(ctx);
                    }
                }
            } else if socket_connected(&legacy_socket) {
                return Err(not_owned(
                    "legacy session has no available owner capability in this context",
                ));
            }
        }
    }
    ensure_supervisor(root, spawn)
}

#[cfg(not(unix))]
fn runtime_has_session(_socket: &Path, _run_id: &str, _capability: &str, _session: &str) -> bool {
    false
}

#[cfg(unix)]
fn runtime_has_session(socket: &Path, run_id: &str, capability: &str, session: &str) -> bool {
    let agent = std::env::var("GREPPY_WEB_AGENT")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let payload = agent
        .as_ref()
        .map_or_else(|| json!({}), |agent| json!({ "agent_id": agent.trim() }));
    let mut request = Request::new(run_id, "web.session.list", payload);
    request.capability = capability.to_owned();
    greppy_web_client::unix_request_in_turn(socket, &request, Duration::from_millis(400))
        .ok()
        .filter(|response| response.status == "ok" && response.error.is_none())
        .and_then(|response| response.result)
        .and_then(|result| {
            result
                .get("sessions")
                .and_then(|value| value.as_array())
                .cloned()
        })
        .is_some_and(|sessions| {
            session_inventory_contains(&sessions, session, agent.as_deref().map(str::trim))
        })
}

fn session_inventory_contains(
    sessions: &[serde_json::Value],
    session: &str,
    agent: Option<&str>,
) -> bool {
    sessions.iter().any(|row| {
        row.get("session_id")
            .or_else(|| row.get("id"))
            .and_then(|value| value.as_str())
            == Some(session)
            && match agent {
                Some(agent) => row.get("owner").and_then(|value| value.as_str()) == Some(agent),
                None => row.get("owner").is_none_or(|value| value.is_null()),
            }
    })
}

pub(super) struct SupervisorCtx {
    socket: PathBuf,
    run_id: String,
    capability: String,
    runtime_image_id: String,
    legacy: bool,
}

type LiveRuntimeStatus = greppy_web_client::RuntimeStatus;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeDisposition {
    Reuse,
    DrainOwned,
    RefuseUnowned,
    Spawn,
}

fn runtime_disposition(
    live: Option<&LiveRuntimeStatus>,
    connected: bool,
    expected_runtime_image_id: &str,
) -> RuntimeDisposition {
    match live {
        Some(status) if status.runtime_image_id == expected_runtime_image_id => {
            RuntimeDisposition::Reuse
        }
        Some(status) if status.sessions == Some(0) => RuntimeDisposition::DrainOwned,
        Some(_) => RuntimeDisposition::RefuseUnowned,
        None if connected => RuntimeDisposition::RefuseUnowned,
        None => RuntimeDisposition::Spawn,
    }
}

pub(super) fn rpc_on(
    ctx: &SupervisorCtx,
    json_out: bool,
    operation: &str,
    payload: serde_json::Value,
    session_id: Option<String>,
) -> Result<i32> {
    let scope = super::view::Scope {
        session: session_id.clone().or_else(|| {
            payload
                .get("session_id")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        }),
        tab: payload
            .get("tab_id")
            .and_then(|v| v.as_str())
            .map(str::to_owned),
    };
    match rpc_on_response(ctx, operation, payload, session_id) {
        Ok(response) => emit_response_with_scope(json_out, response, scope),
        Err(error) => emit_error(json_out, error),
    }
}

pub(super) fn rpc_response(
    root: Option<&str>,
    operation: &str,
    payload: serde_json::Value,
    session_id: Option<String>,
) -> std::result::Result<Response, ErrorObject> {
    rpc_response_with_spawn(
        root,
        operation,
        payload,
        session_id,
        &SupervisorSpawn::default(),
    )
}

/// The reply, or `None` when the session lives on a runtime from before the
/// typed DOM channel, whose caller then keeps to what that runtime knows.
pub(super) fn rpc_response_unless_legacy(
    root: Option<&str>,
    operation: &str,
    payload: serde_json::Value,
    session_id: &str,
) -> std::result::Result<Option<Response>, ErrorObject> {
    let ctx = supervisor_for_session(root, &SupervisorSpawn::default(), Some(session_id))?;
    if ctx.legacy {
        return Ok(None);
    }
    rpc_on_response(&ctx, operation, payload, Some(session_id.to_owned())).map(Some)
}

pub(super) fn rpc_response_with_spawn(
    root: Option<&str>,
    operation: &str,
    payload: serde_json::Value,
    session_id: Option<String>,
    spawn: &SupervisorSpawn,
) -> std::result::Result<Response, ErrorObject> {
    let requested_session = requested_rpc_session(&payload, session_id.as_deref());
    let ctx = supervisor_for_session(root, spawn, requested_session.as_deref())?;
    rpc_on_response(&ctx, operation, payload, session_id)
}

pub(super) fn rpc_on_response(
    ctx: &SupervisorCtx,
    operation: &str,
    payload: serde_json::Value,
    session_id: Option<String>,
) -> std::result::Result<Response, ErrorObject> {
    #[cfg(not(unix))]
    {
        let _ = (ctx, operation, payload, session_id);
        return Err(unavailable("web runtime sockets require Unix"));
    }
    #[cfg(unix)]
    {
        let payload = inject_agent_id(payload.clone());
        let mut request = Request::new(&ctx.run_id, operation, payload.clone());
        request.session_id = session_id;
        request.capability = ctx.capability.clone();
        let wait = if operation == "web.wait" {
            let deadline_ms = payload
                .get("timeout_ms")
                .and_then(|value| value.as_u64())
                .unwrap_or(10_000);
            request.deadline_ms = deadline_ms;
            // The extra transport margin delivers the native deadline result;
            // it does not extend the engine condition budget.
            Duration::from_millis(deadline_ms.saturating_add(5_000))
        } else if operation == "web.run" {
            let deadline_ms = payload
                .get("timeout_seconds")
                .and_then(|value| value.as_u64())
                .map(|seconds| seconds.saturating_mul(1000))
                .unwrap_or(120_000)
                .max(1);
            request.deadline_ms = deadline_ms;
            Duration::from_millis(deadline_ms.saturating_add(5_000))
        } else {
            Duration::from_secs(120)
        };
        greppy_web_client::unix_request_in_turn(&ctx.socket, &request, wait)
            .map(|response| {
                if operation == "web.observe" {
                    if let Some(query) = payload.get("query").and_then(serde_json::Value::as_str) {
                        return greppy_web_client::guard_scoped_observation(query, response);
                    }
                }
                response
            })
            .map_err(|error| {
                ErrorObject::new(
                    "runtime_unavailable",
                    error.to_string(),
                    request.request_id,
                    EXIT_WEB_UNAVAILABLE,
                    "retry greppy web doctor",
                )
            })
    }
}

// Only authenticated runtimes prepared for this agent are retained here.
// The existing parent attach authority remains the sole lifecycle owner.
type AgentRuntimeScopes = std::collections::HashMap<PathBuf, (SupervisorCtx, PathBuf)>;

fn agent_runtimes() -> &'static std::sync::Mutex<AgentRuntimeScopes> {
    static OWNED: std::sync::OnceLock<std::sync::Mutex<AgentRuntimeScopes>> =
        std::sync::OnceLock::new();
    OWNED.get_or_init(Default::default)
}

/// Prepare a web tool in its trusted parent, before tool write confinement.
/// Identity follows the actual CLI arguments; route writes stay in the worktree.
pub fn prepare_agent_runtime(args: &[String], worktree: &Path) -> io::Result<()> {
    use super::{SessionsCommand, WebCommand};
    use clap::Parser;
    // Help, version, explain and invalid argv keep the CLI's own fast path.
    let Ok(cli) = crate::Cli::try_parse_from(
        std::iter::once("greppy").chain(args.iter().map(String::as_str)),
    ) else {
        return Ok(());
    };
    let Some(crate::Command::Web { command }) = cli.command else {
        return Ok(());
    };
    if matches!(
        command,
        WebCommand::Sessions(
            SessionsCommand::Status { .. }
                | SessionsCommand::Doctor { .. }
                | SessionsCommand::Runtime { .. }
        ) | WebCommand::Chain(super::ChainCommand::Do { explain: true, .. })
            | WebCommand::Chain(super::ChainCommand::Script {
                command: super::chain::ScriptCommand::Save { .. }
                    | super::chain::ScriptCommand::List { .. }
                    | super::chain::ScriptCommand::Show { .. }
                    | super::chain::ScriptCommand::Rm { .. }
            })
            | WebCommand::Results(super::ResultsCommand::Result { .. })
    ) {
        return Ok(());
    }
    let root = worktree.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "agent web worktree is not UTF-8",
        )
    })?;
    let spawn = SupervisorSpawn {
        fixture_url: None,
        search_endpoint: None,
    };
    let ctx = ensure_supervisor_with_identity(Some(root), cli.root.as_deref(), &spawn)
        .map_err(|error| io::Error::other(error.message.into_string()))?;
    agent_runtimes()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(ctx.socket.clone(), (ctx, worktree.to_owned()));
    Ok(())
}

/// Drop only the authenticated runtime scopes actually prepared by this parent.
pub fn shutdown_agent_runtimes() {
    let owned = std::mem::take(
        &mut *agent_runtimes()
            .lock()
            .unwrap_or_else(|error| error.into_inner()),
    );
    #[cfg(unix)]
    for (_, (ctx, worktree)) in owned {
        let mut request = Request::new(&ctx.run_id, "web.shutdown", json!({}));
        request.capability = ctx.capability;
        if greppy_web_client::unix_request(&ctx.socket, &request, Duration::from_secs(3))
            .ok()
            .is_some_and(|response| response.status == "ok" && response.error.is_none())
        {
            remove_runtime_routes(worktree.to_str(), &ctx.runtime_image_id, ctx.legacy);
        }
    }
    #[cfg(not(unix))]
    let _ = owned;
}

pub(super) fn ensure_supervisor(
    root: Option<&str>,
    spawn: &SupervisorSpawn,
) -> std::result::Result<SupervisorCtx, ErrorObject> {
    ensure_supervisor_with_identity(root, root, spawn)
}

fn ensure_supervisor_with_identity(
    root: Option<&str>,
    identity_root: Option<&str>,
    spawn: &SupervisorSpawn,
) -> std::result::Result<SupervisorCtx, ErrorObject> {
    if std::env::var_os("GREPPY_WEB_FIXTURE_URL").is_some() {
        return Err(invalid(
            "GREPPY_WEB_FIXTURE_URL is not a production path; pass --fixture-url to web-runtime",
        ));
    }
    let ResolvedRuntime { dist, executable } = resolve_runtime()?;
    let expected_runtime_image_id =
        greppy_web_client::runtime_image_id(&executable).map_err(|error| {
            unavailable(&format!("cannot identify web-runtime executable: {error}"))
        })?;
    let (run_id, identity) = runtime_run_id(identity_root);
    let identity = runtime_identity_for_image(&identity, &expected_runtime_image_id);
    #[cfg(not(unix))]
    {
        let _ = (
            root,
            dist,
            executable,
            expected_runtime_image_id,
            run_id,
            identity,
            spawn,
        );
        return Err(unavailable("web runtime sockets require Unix"));
    }
    #[cfg(unix)]
    {
        let endpoint = crate::inference_daemon::Endpoint::for_identity("web-runtime", &identity)
            .ok_or_else(|| unavailable("cannot allocate web-runtime socket"))?;
        let socket = PathBuf::from(endpoint.address());
        if crate::web_attach::current_token().is_none() {
            if let Some(cookie) = load_attach_cookie(&socket) {
                crate::web_attach::adopt_persistent_token(cookie);
            } else if socket_connected(&socket) {
                // A sibling may still be writing the cookie. Failing here was
                // exit 32 for one of four parallel session creates on 1 vCPU.
                match wait_for_attach_cookie(&socket, Duration::from_secs(5)) {
                    Some(cookie) => crate::web_attach::adopt_persistent_token(cookie),
                    None => {
                        return Err(not_owned(
                            "web-runtime is running but this process has no inherited attach token",
                        ));
                    }
                }
            }
        }
        let mut capability = match crate::web_attach::current_token() {
            Some(token) => {
                let _ = crate::web_attach::claim_persistent_parent();
                token
            }
            None => crate::web_attach::claim_persistent_parent().map_err(|error| {
                unavailable(&format!("failed to generate attach token: {error}"))
            })?,
        };
        let live = wait_runtime_status(&socket, &run_id, &capability)
            .map_err(StatusProbeError::into_error)?;
        match runtime_disposition(
            live.as_ref(),
            socket_connected(&socket),
            &expected_runtime_image_id,
        ) {
            RuntimeDisposition::Reuse => {
                let ctx = SupervisorCtx {
                    socket,
                    run_id,
                    capability,
                    runtime_image_id: expected_runtime_image_id,
                    legacy: false,
                };
                save_runtime_route(root, &ctx)?;
                return Ok(ctx);
            }
            RuntimeDisposition::DrainOwned => drain_stale_owned_runtime(
                &socket,
                &run_id,
                &capability,
                root,
                live.as_ref().expect("owned runtime status"),
            )?,
            RuntimeDisposition::RefuseUnowned => {
                return Err(if live.is_none() {
                    StatusProbeError::Transport.into_error()
                } else {
                    not_owned("authenticated web-runtime generation has live or unknown sessions")
                });
            }
            RuntimeDisposition::Spawn => {}
        }
        let spawned_child: RefCell<Option<std::process::Child>> = RefCell::new(None);
        let issued_for_child = capability.clone();
        let mut attach_pass = None;
        let mut attach_error = None;
        let mut startup_log = None;
        let mut spawn_error = None;
        let already_there = std::cell::Cell::new(false);
        let (spawned, starting) = crate::inference_daemon::spawn_holding(&endpoint, || {
            // Another command got it ready between our look and the lock.
            if socket_connected(&socket) {
                already_there.set(true);
                return None;
            }
            // Only the spawn winner may publish the token or unlink the socket.
            // A contending process that did this deleted the live socket and
            // replaced the owner cookie, so its session create returned exit 32.
            save_attach_cookie(&socket, &issued_for_child);
            let _ = std::fs::remove_file(&socket);
            // A regular private file cannot backpressure a worker like an
            // inherited stderr pipe. Retain it only on failure; its path makes
            // engine startup errors inspectable instead of discarding them.
            let log = match tempfile::Builder::new()
                .prefix("web-startup-")
                .suffix(".log")
                .tempfile_in(socket.parent()?)
            {
                Ok(log) => log,
                Err(error) => {
                    spawn_error = Some(format!("cannot create private startup log: {error}"));
                    return None;
                }
            };
            let stderr = match log.reopen() {
                Ok(file) => file,
                Err(error) => {
                    spawn_error = Some(format!("cannot open private startup log: {error}"));
                    return None;
                }
            };
            startup_log = Some(log);
            let mut command = ProcessCommand::new(&executable);
            command
                .arg("--socket")
                .arg(endpoint.address())
                .arg("--run-id")
                .arg(&run_id);
            if let Some(dist) = &dist {
                command.arg("--dist").arg(dist);
            }
            if let Some(fixture_url) = &spawn.fixture_url {
                command.arg("--fixture-url").arg(fixture_url);
            }
            if let Some(search_endpoint) = &spawn.search_endpoint {
                command.arg("--search-endpoint").arg(search_endpoint);
            }
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::from(stderr));
            crate::inference_daemon::detach_command(&mut command);
            if let Err(error) = crate::inference_daemon::seal_detached_child_fds(&mut command) {
                spawn_error = Some(format!(
                    "cannot protect detached web-runtime descriptors: {error}"
                ));
                return None;
            }
            match crate::web_attach::give_child_attach_token(&mut command, &issued_for_child) {
                Ok(pass) => attach_pass = Some(pass),
                Err(error) => {
                    attach_error = Some(error);
                    return None;
                }
            }
            match command.spawn() {
                Ok(child) => {
                    *spawned_child.borrow_mut() = Some(child);
                    Some(())
                }
                Err(error) => {
                    spawn_error = Some(error.to_string());
                    None
                }
            }
        });
        drop(attach_pass);
        if let Some(error) = attach_error {
            return Err(unavailable(&format!(
                "failed to pass attach token on inherited fd: {error}"
            )));
        }
        let spawned = if already_there.get() {
            crate::inference_daemon::SpawnOutcome::Contended
        } else {
            spawned
        };
        let contended = matches!(spawned, crate::inference_daemon::SpawnOutcome::Contended);
        match spawned {
            crate::inference_daemon::SpawnOutcome::Spawned
            | crate::inference_daemon::SpawnOutcome::Contended => {}
            crate::inference_daemon::SpawnOutcome::Cooldown => {
                crate::inference_daemon::record_spawn_failure(&endpoint, spawned.attempted());
                return Err(unavailable(
                    "web-runtime recently crashed; wait before retrying",
                ));
            }
            crate::inference_daemon::SpawnOutcome::SpawnFailed => {
                crate::inference_daemon::record_spawn_failure(&endpoint, true);
                return Err(unavailable(&format!(
                    "failed to spawn web-runtime {}: {}",
                    executable.display(),
                    spawn_error
                        .as_deref()
                        .unwrap_or("spawn coordination failed")
                )));
            }
            crate::inference_daemon::SpawnOutcome::CoordinationFailed(error) => {
                return Err(spawn_coordination_unavailable(error));
            }
        }
        let started = Instant::now();
        let mut saw_starting = false;
        let mut startup_exit = None;
        let mut poll_attempt = 0u32;
        loop {
            if contended {
                // The token of whoever is starting it. A file of an earlier
                // runtime may still be there, so look every time.
                if let Some(cookie) = load_attach_cookie(&socket) {
                    if cookie != capability {
                        crate::web_attach::take_over_token(cookie.clone());
                        capability = cookie;
                    }
                }
            }
            match observe_runtime_startup(&socket, &run_id, &capability) {
                RuntimeProbe::Ready(live) if live.runtime_image_id == expected_runtime_image_id => {
                    let ctx = SupervisorCtx {
                        socket,
                        run_id,
                        capability,
                        runtime_image_id: expected_runtime_image_id,
                        legacy: false,
                    };
                    drop(starting);
                    save_runtime_route(root, &ctx)?;
                    return Ok(ctx);
                }
                RuntimeProbe::Starting | RuntimeProbe::Busy => saw_starting = true,
                RuntimeProbe::Ready(_) | RuntimeProbe::Pending | RuntimeProbe::Failed(_) => {}
            }
            if started.elapsed() >= startup_wait_budget(saw_starting) {
                break;
            }
            if started.elapsed() >= Duration::from_secs(1) {
                if let Some(child) = spawned_child.borrow_mut().as_mut() {
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            startup_exit = Some(status.to_string());
                            break;
                        }
                        Err(error) => {
                            startup_exit = Some(format!("cannot inspect child: {error}"));
                            break;
                        }
                        Ok(None) => {}
                    }
                }
            }
            std::thread::sleep(startup_poll_interval(poll_attempt));
            poll_attempt = poll_attempt.saturating_add(1);
        }
        if let Some(mut child) = spawned_child.borrow_mut().take() {
            reap_detached_runtime(&mut child, &socket, &run_id, &capability);
        }
        crate::inference_daemon::record_spawn_failure(&endpoint, spawned.attempted());
        let retained_log = startup_log.and_then(|log| log.keep().ok().map(|(_, path)| path));
        let cause = retained_log.as_deref().and_then(last_line);
        Err(unavailable(&format!(
            "web-runtime did not create its socket{}; executable: {}; {}; {}",
            cause.map_or_else(String::new, |cause| format!(": {cause}")),
            executable.display(),
            startup_exit.unwrap_or_else(|| "startup readiness deadline exceeded".to_owned()),
            retained_log.map_or_else(
                || "no startup log available; run greppy web doctor to inspect the installed bundle".to_owned(),
                |path| format!("startup stderr retained at {}; inspect this log before retrying", path.display()),
            )
        )))
    }
}

/// What a program that did not start said last.
fn last_line(log: &Path) -> Option<String> {
    let text = String::from_utf8_lossy(&std::fs::read(log).ok()?).into_owned();
    let line = text.lines().rev().find(|line| !line.trim().is_empty())?;
    Some(line.trim().chars().take(400).collect())
}

fn spawn_coordination_unavailable(error: String) -> ErrorObject {
    ErrorObject::new(
        "runtime_storage_unavailable",
        error,
        new_request_id(),
        EXIT_WEB_UNAVAILABLE,
        "fix the Greppy data-root path and ownership, then retry",
    )
}

fn attach_cookie_path(socket: &Path) -> PathBuf {
    socket.with_extension("attach")
}

fn wait_for_attach_cookie(socket: &Path, budget: Duration) -> Option<String> {
    let started = Instant::now();
    loop {
        if let Some(cookie) = load_attach_cookie(socket) {
            return Some(cookie);
        }
        if started.elapsed() >= budget {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn load_attach_cookie(socket: &Path) -> Option<String> {
    let text = std::fs::read_to_string(attach_cookie_path(socket)).ok()?;
    let token = text.trim().to_owned();
    (token.len() >= 16).then_some(token)
}

fn save_attach_cookie(socket: &Path, token: &str) {
    let path = attach_cookie_path(socket);
    if std::fs::write(&path, format!("{token}\n")).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
}

const RUNTIME_READY_BUDGET: Duration = Duration::from_secs(60);
const RUNTIME_STARTING_BUDGET: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, PartialEq, Eq)]
enum RuntimeProbe {
    Ready(LiveRuntimeStatus),
    Starting,
    Pending,
    Busy,
    Failed(StatusProbeError),
}

fn startup_wait_budget(saw_starting: bool) -> Duration {
    if saw_starting {
        RUNTIME_STARTING_BUDGET
    } else {
        RUNTIME_READY_BUDGET
    }
}

fn startup_poll_interval(attempt: u32) -> Duration {
    Duration::from_millis((5u64 << attempt.min(4)).min(50))
}

fn observe_runtime_startup(socket: &Path, run_id: &str, capability: &str) -> RuntimeProbe {
    #[cfg(unix)]
    {
        return match greppy_web_client::probe_runtime_status(socket, run_id, capability) {
            Ok(RuntimeStatusProbe::Ready(status)) => RuntimeProbe::Ready(status),
            Ok(RuntimeStatusProbe::Starting) => RuntimeProbe::Starting,
            Err(StatusProbeError::NotRunning) => RuntimeProbe::Pending,
            Err(StatusProbeError::Busy) => RuntimeProbe::Busy,
            Err(error) => RuntimeProbe::Failed(error),
        };
    }
    #[cfg(not(unix))]
    {
        let _ = (socket, run_id, capability);
        RuntimeProbe::Pending
    }
}

fn wait_runtime_status(
    socket: &Path,
    run_id: &str,
    capability: &str,
) -> std::result::Result<Option<LiveRuntimeStatus>, StatusProbeError> {
    let started = Instant::now();
    let mut saw_starting = false;
    let mut poll_attempt = 0u32;
    loop {
        match observe_runtime_startup(socket, run_id, capability) {
            RuntimeProbe::Ready(status) => return Ok(Some(status)),
            RuntimeProbe::Starting => saw_starting = true,
            RuntimeProbe::Busy if started.elapsed() < RUNTIME_BUSY_BUDGET => continue,
            RuntimeProbe::Busy => return Err(StatusProbeError::Busy),
            RuntimeProbe::Pending => {}
            RuntimeProbe::Failed(error) => return Err(error),
        }
        if !socket_connected(socket) {
            return Ok(None);
        }
        if started.elapsed() >= startup_wait_budget(saw_starting) {
            return Err(StatusProbeError::Starting);
        }
        std::thread::sleep(startup_poll_interval(poll_attempt));
        poll_attempt = poll_attempt.saturating_add(1);
    }
}

#[cfg(unix)]
fn drain_stale_owned_runtime(
    socket: &Path,
    run_id: &str,
    capability: &str,
    root: Option<&str>,
    stale: &LiveRuntimeStatus,
) -> std::result::Result<(), ErrorObject> {
    // Browser DOM state is process-local and cannot cross an executable image
    // boundary. An authenticated drain releases profile locks and worker trees;
    // persistent project-profile cookies remain in the shared profile store.
    // Clear only this workspace's selected ephemeral session after the old
    // supervisor acknowledges shutdown so the replacement starts cleanly.
    let mut request = Request::new(
        run_id,
        "web.shutdown",
        json!({
            "reason": "runtime_image_replaced",
            "stale_runtime_image_id": &stale.runtime_image_id,
                "session_count": stale.sessions,
        }),
    );
    request.capability = capability.to_owned();
    let response = greppy_web_client::unix_request(socket, &request, Duration::from_secs(3))
        .map_err(|error| {
            unavailable(&format!(
                "owned stale web-runtime could not be drained safely: {error}"
            ))
        })?;
    if let Some(error) = response.error {
        return Err(unavailable(&format!(
            "owned stale web-runtime refused shutdown: {}",
            error.message
        )));
    }
    if let Some(session) = read_current_scope(root).session {
        forget_current_session(root, &session);
    }
    if !wait_runtime_socket_closed(socket) {
        return Err(unavailable(
            "owned stale web-runtime acknowledged shutdown but did not release its socket",
        ));
    }
    Ok(())
}

fn wait_runtime_socket_closed(socket: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while socket_connected(socket) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    !socket_connected(socket)
}

pub(super) fn socket_connected(socket: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::net::UnixStream::connect(socket).is_ok()
    }
    #[cfg(not(unix))]
    {
        let _ = socket;
        false
    }
}

pub(super) fn not_owned(message: &str) -> ErrorObject {
    let mut error = StatusProbeError::NotOwned.into_error();
    error.message = message.into();
    error
}

/// Longest wait for the answer of a runtime that is working on another command.
const RUNTIME_BUSY_BUDGET: Duration = Duration::from_secs(75);

fn route_runtime_status(
    socket: &Path,
    run_id: &str,
    capability: &str,
    patience: Duration,
) -> std::result::Result<Option<LiveRuntimeStatus>, ErrorObject> {
    #[cfg(unix)]
    {
        match greppy_web_client::probe_runtime_status_within(socket, run_id, capability, patience) {
            Ok(RuntimeStatusProbe::Ready(status)) => Ok(Some(status)),
            Ok(RuntimeStatusProbe::Starting) => Err(StatusProbeError::Starting.into_error()),
            Err(StatusProbeError::NotRunning) => Ok(None),
            Err(error) => Err(error.into_error()),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (socket, run_id, capability, patience);
        Ok(None)
    }
}

fn live_runtime_status(
    socket: &std::path::Path,
    run_id: &str,
    capability: &str,
) -> Option<LiveRuntimeStatus> {
    #[cfg(unix)]
    {
        route_runtime_status(socket, run_id, capability, Duration::from_millis(400))
            .ok()
            .flatten()
    }
    #[cfg(not(unix))]
    {
        let _ = (socket, run_id, capability);
        None
    }
}

pub fn shutdown_if_running() {
    shutdown_runtime(None);
}

pub(super) fn shutdown_runtime(root: Option<&str>) -> bool {
    #[cfg(unix)]
    {
        let (run_id, identity) = runtime_run_id(root);
        let Ok(runtime) = resolve_runtime() else {
            return false;
        };
        let Ok(image) = greppy_web_client::runtime_image_id(&runtime.executable) else {
            return false;
        };
        let identity = runtime_identity_for_image(&identity, &image);
        let Some(capability) = crate::web_attach::current_token().or_else(|| {
            crate::inference_daemon::Endpoint::for_identity("web-runtime", &identity)
                .and_then(|endpoint| load_attach_cookie(&PathBuf::from(endpoint.address())))
        }) else {
            return false;
        };
        if let Some(endpoint) =
            crate::inference_daemon::Endpoint::for_identity("web-runtime", &identity)
        {
            let socket = PathBuf::from(endpoint.address());
            let mut request = Request::new(&run_id, "web.shutdown", json!({}));
            request.capability = capability;
            if greppy_web_client::unix_request(&socket, &request, Duration::from_secs(3))
                .ok()
                .is_some_and(|response| response.status == "ok" && response.error.is_none())
            {
                remove_runtime_routes(root, &image, false);
                return true;
            }
        }
        false
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        false
    }
}

pub(super) fn wait_child_exit(child: &mut std::process::Child, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return true,
            Ok(None) if Instant::now() >= deadline => return false,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

pub(super) fn reap_detached_runtime(
    child: &mut std::process::Child,
    socket: &std::path::Path,
    run_id: &str,
    capability: &str,
) {
    // Supervisor owns worker Children/PGIDs. Ask it to shut them down; do not pgrep.
    #[cfg(unix)]
    {
        if socket.exists() {
            let mut request = Request::new(run_id, "web.shutdown", json!({}));
            request.capability = capability.to_owned();
            let _ = greppy_web_client::unix_request(socket, &request, Duration::from_secs(2));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (socket, run_id, capability);
    }
    if wait_child_exit(child, Duration::from_secs(3)) {
        return;
    }
    #[cfg(unix)]
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    if wait_child_exit(child, Duration::from_secs(1)) {
        return;
    }
    let _ = child.kill();
    let _ = child.try_wait();
}

pub(super) fn emit_response(json_out: bool, response: Response) -> Result<i32> {
    emit_response_with_scope(json_out, response, super::view::Scope::default())
}

fn emit_response_with_scope(
    json_out: bool,
    response: Response,
    scope: super::view::Scope,
) -> Result<i32> {
    let code = response
        .error
        .as_ref()
        .map(|error| error.exit_code)
        .unwrap_or(0);
    emit_web_with_scope(
        json_out,
        &serde_json::to_value(&response).unwrap_or(json!({})),
        scope,
    )?;
    Ok(code)
}

pub(super) fn emit_error(json_out: bool, error: ErrorObject) -> Result<i32> {
    let code = error.exit_code;
    let payload = json!({
        "schema": SCHEMA,
        "request_id": error.operation_id,
        "status": "error",
        "error": error,
    });
    emit_web(json_out, &payload)?;
    Ok(code)
}

pub(super) fn emit_web(json_out: bool, payload: &serde_json::Value) -> Result<()> {
    emit_web_with_scope(json_out, payload, super::view::Scope::default())
}

fn emit_web_with_scope(
    json_out: bool,
    payload: &serde_json::Value,
    scope: super::view::Scope,
) -> Result<()> {
    if super::chain_output::capture(json_out, payload, &scope)? {
        return Ok(());
    }
    emit_web_uncaptured(json_out, payload, scope)
}

pub(super) fn emit_web_uncaptured(
    json_out: bool,
    payload: &serde_json::Value,
    scope: super::view::Scope,
) -> Result<()> {
    if !json_out && super::view::enabled() && !super::chain_output::machine_active() {
        // Looking again at the tab in use does not name it each time.
        let mut unnamed = None;
        if payload["operation"] == "web.observe" && payload["result"]["tab_id"].is_string() {
            let payload = unnamed.insert(payload.clone());
            if let Some(result) = payload["result"].as_object_mut() {
                result.remove("session_id");
                result.remove("tab_id");
            }
        }
        let shown = unnamed.as_ref().unwrap_or(payload);
        match super::view::render(shown, scope, &super::view::cache_dir()) {
            Ok(text) => {
                print!("{text}");
                return Ok(());
            }
            Err(error) => {
                // Output storage must never turn a dispatched action into a silent retry.
                eprintln!("compact web view unavailable: {error}; returning the unabridged reply (byte budget not applied); no action repeated");
            }
        }
    }
    if json_out {
        println!(
            "{}",
            serde_json::to_string(payload)
                .map_err(|error| Error::Invalid(format!("web json encode failed: {error}")))?
        );
    } else if let Some(error) = payload.get("error") {
        println!(
            "{}",
            error
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("web runtime error")
        );
    } else if let Some(result) = payload.get("result") {
        println!("{result}");
    } else {
        println!("{payload}");
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
pub(super) fn unavailable(message: &str) -> ErrorObject {
    ErrorObject::new(
        "runtime_unavailable",
        message,
        new_request_id(),
        EXIT_WEB_UNAVAILABLE,
        "install the web-runtime distributable (one linked executable)",
    )
}

#[cfg(target_os = "windows")]
pub(super) fn unavailable(_message: &str) -> ErrorObject {
    ErrorObject::new(
        "runtime_unavailable",
        "web tool is not available on Windows in 0.4.0",
        new_request_id(),
        EXIT_WEB_UNAVAILABLE,
        "use the web tool on macOS or Linux; Windows web-runtime localization follows in 0.4.1",
    )
}

pub(super) fn invalid(message: &str) -> ErrorObject {
    ErrorObject::new(
        "protocol_violation",
        message,
        new_request_id(),
        EXIT_WEB_INVALID,
        "see greppy web --help",
    )
}

pub(super) struct ResolvedRuntime {
    pub(super) dist: Option<PathBuf>,
    pub(super) executable: PathBuf,
}

pub(super) fn is_symlink(path: &std::path::Path) -> bool {
    path.symlink_metadata()
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
}

pub(super) fn resolve_runtime() -> std::result::Result<ResolvedRuntime, ErrorObject> {
    if let Ok(dist) = std::env::var("GREPPY_WEB_RUNTIME_DIST") {
        return images_from_dist(std::path::Path::new(&dist));
    }
    if let Ok(path) = std::env::var("GREPPY_WEB_RUNTIME") {
        let path = PathBuf::from(path);
        return runtime_from_file(&path, None)
            .ok_or_else(|| unavailable("GREPPY_WEB_RUNTIME is not a usable executable"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(runtime) = resolve_bundled_runtime(&exe) {
            return runtime;
        }
    }
    if let Some(unpacked) = crate::embedded_web_runtime::path() {
        return unpacked
            .map(|executable| ResolvedRuntime {
                dist: None,
                executable,
            })
            .map_err(|error| unavailable(&error.to_string()));
    }
    images_from_path_env().ok_or_else(|| unavailable("web-runtime distributable is not installed"))
}

fn resolve_bundled_runtime(
    exe: &Path,
) -> Option<std::result::Result<ResolvedRuntime, ErrorObject>> {
    // On macOS current_exe may retain the launcher symlink. Resolve the CLI
    // before finding its siblings, otherwise an old ~/.local/bin/web-runtime
    // silently overrides the runtime shipped inside the current signed app.
    let exe = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
    let dir = exe.parent()?;
    let sibling_dist = dir.join("web-runtime");
    if sibling_dist.join(".greppy-web-runtime-dist").is_file() {
        return Some(images_from_dist(&sibling_dist));
    }
    if let Some(runtime) = runtime_from_file(&dir.join(runtime_executable_name()), None) {
        return Some(Ok(runtime));
    }
    if exe.file_name().is_some_and(|name| name == "web-runtime") {
        return runtime_from_file(&exe, None).map(Ok);
    }
    None
}

#[cfg(test)]
#[test]
fn a_query_for_a_whole_text_has_one_for_a_part_of_it() {
    let ask = |operation: &str, query: &str| {
        let payload =
            json!({"op":"extract","query":query,"limit":9,"fields":["text"],"session_id":"s"});
        looser_text_query(operation, &payload)
    };
    let (query, request) = ask("web.structured_dom", "text=Pilz  GmbH (DE)").unwrap();
    assert_eq!(query, r"text~/Pilz\s+GmbH\s+\(DE\)/i");
    assert_eq!(
        request,
        json!({"op":"extract","query":query,"limit":9,"fields":["text"],"session_id":"s"})
    );
    assert!(super::see::validate_query(&query).is_ok());
    assert!(ask("web.structured_dom", "text=").is_none());
    assert!(ask("web.structured_dom", "css=#go").is_none());
    assert!(ask("web.evaluate", "text=Pilz").is_none());
    assert!(super::see::part_hint("text~/it's/i").ends_with(r"use 'text~/it'\''s/i'"));
}

#[cfg(all(test, unix))]
mod installation_tests {
    use super::*;

    #[test]
    fn launcher_symlink_uses_the_target_bundle_not_a_stale_launcher_sibling() {
        let root = tempfile::tempdir().unwrap();
        let app_bin = root
            .path()
            .join("GreppyWorkspaceFS.app/Contents/Resources/bin");
        let launcher_bin = root.path().join("local/bin");
        for bin in [&app_bin, &launcher_bin] {
            let dist = bin.join("web-runtime");
            std::fs::create_dir_all(dist.join("bin")).unwrap();
            std::fs::write(dist.join(".greppy-web-runtime-dist"), b"package\n").unwrap();
            std::fs::write(dist.join("bin/web-runtime"), b"runtime\n").unwrap();
        }
        std::fs::write(app_bin.join("greppy"), b"cli\n").unwrap();
        std::os::unix::fs::symlink(app_bin.join("greppy"), launcher_bin.join("greppy")).unwrap();
        let resolved = resolve_bundled_runtime(&launcher_bin.join("greppy"))
            .unwrap()
            .unwrap();
        assert_eq!(
            resolved.dist.unwrap(),
            app_bin.canonicalize().unwrap().join("web-runtime")
        );
    }
}

pub(super) fn images_from_dist(
    dist: &std::path::Path,
) -> std::result::Result<ResolvedRuntime, ErrorObject> {
    if is_symlink(dist) {
        return Err(unavailable("refusing symlink web-runtime dist"));
    }
    let stamp = dist.join(".greppy-web-runtime-dist");
    if is_symlink(&stamp) || !stamp.is_file() {
        return Err(unavailable(
            "web-runtime dist is missing the .greppy-web-runtime-dist stamp",
        ));
    }
    let bin = dist.join("bin");
    if is_symlink(&bin) {
        return Err(unavailable("refusing symlink web-runtime dist/bin"));
    }
    if !bin.is_dir() {
        return Err(unavailable(if cfg!(windows) {
            "web-runtime dist is missing bin/web-runtime.exe"
        } else {
            "web-runtime dist is missing bin/web-runtime"
        }));
    }
    let executable_name = runtime_executable_name();
    let executable = bin.join(executable_name);
    if is_symlink(&executable) {
        return Err(unavailable("refusing symlink web-runtime dist/bin member"));
    }
    if !executable.is_file() {
        return Err(unavailable(if cfg!(windows) {
            "web-runtime dist is missing bin/web-runtime.exe"
        } else {
            "web-runtime dist is missing bin/web-runtime"
        }));
    }
    if let Ok(entries) = std::fs::read_dir(&bin) {
        for entry in entries.flatten() {
            if entry.file_name() != executable_name {
                return Err(unavailable("web-runtime dist/bin has unexpected members"));
            }
        }
    }
    Ok(ResolvedRuntime {
        dist: Some(dist.to_path_buf()),
        executable,
    })
}

pub(super) const fn runtime_executable_name() -> &'static str {
    if cfg!(windows) {
        "web-runtime.exe"
    } else {
        "web-runtime"
    }
}

pub(super) fn runtime_from_file(
    path: &std::path::Path,
    dist: Option<PathBuf>,
) -> Option<ResolvedRuntime> {
    if is_symlink(path) || !path.is_file() {
        return None;
    }
    Some(ResolvedRuntime {
        dist,
        executable: path.to_path_buf(),
    })
}

pub(super) fn images_from_path_env() -> Option<ResolvedRuntime> {
    Some(ResolvedRuntime {
        dist: None,
        executable: find_binary("web-runtime")?,
    })
}

pub(super) fn find_binary(name: &str) -> Option<PathBuf> {
    let env_name = format!("GREPPY_{}", name.to_uppercase().replace('-', "_"));
    if let Ok(path) = std::env::var(&env_name) {
        let path = PathBuf::from(path);
        if path.is_file() && !is_symlink(&path) {
            return Some(path);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(name);
            if candidate.is_file() && !is_symlink(&candidate) {
                return Some(candidate);
            }
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(name);
            if candidate.is_file() && !is_symlink(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

pub(super) fn query_syntax(message: &str) -> ErrorObject {
    ErrorObject::new(
        "QUERY_SYNTAX",
        message,
        new_request_id(),
        EXIT_WEB_INVALID,
        "see greppy web --help",
    )
}

/// Engine locator recipe built from a SPEC §3 target query.
#[derive(Debug)]
pub(super) struct ParsedTarget {
    pub selector: serde_json::Value,
}

pub(super) fn parse_target(
    raw: &str,
    first: bool,
    last: bool,
    nth: Option<i64>,
) -> std::result::Result<ParsedTarget, ErrorObject> {
    let nth_count = [first, last, nth.is_some()]
        .into_iter()
        .filter(|flag| *flag)
        .count();
    if nth_count > 1 {
        return Err(query_syntax("use only one of --first, --last, or --nth"));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(query_syntax("target query is empty"));
    }
    if let Some(rest) = trimmed.strip_prefix('@') {
        if rest.bytes().all(|b| b.is_ascii_digit()) && !rest.is_empty() {
            if first || last || nth.is_some() {
                return Err(query_syntax(
                    "ref @N already identifies one observed node; do not add --first, --last, or --nth",
                ));
            }
            let value = rest
                .parse::<u64>()
                .map_err(|_| query_syntax("ref @N is outside the supported integer range"))?;
            if value == 0 {
                return Err(query_syntax("ref numbering starts at @1"));
            }
            return Ok(ParsedTarget {
                selector: json!({ "type": "ref", "value": value }),
            });
        }
        return Err(query_syntax("ref must be @ followed by digits"));
    }
    for (prefix, kind) in [("css=", "css"), ("xpath=", "xpath"), ("text=", "text")] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let value = parse_complete_selector_value(rest)?;
            if value.is_empty() {
                return Err(query_syntax(&format!("{prefix} value is empty")));
            }
            let mut selector = json!({ "type": kind, "value": value });
            if let Some(index) = if first {
                Some(0)
            } else if last {
                Some(-1)
            } else {
                nth
            } {
                selector["nth"] = json!(index);
            }
            return Ok(ParsedTarget { selector });
        }
    }
    let mut css = None;
    let mut xpath = None;
    let mut text = None;
    let mut role = None;
    let mut name = None;
    let (mut text_flags, mut name_flags) = (None, None);
    let mut rest = trimmed;
    while !rest.is_empty() {
        let (atom, next) = parse_target_atom(rest)?;
        match atom {
            TargetAtom::Css(value) => assign_once(&mut css, value, "css")?,
            TargetAtom::Xpath(value) => assign_once(&mut xpath, value, "xpath")?,
            TargetAtom::Text(value) => assign_once(&mut text, value, "text")?,
            TargetAtom::Role(value) => assign_once(&mut role, value, "role")?,
            TargetAtom::Name(value) => assign_once(&mut name, value, "name")?,
            TargetAtom::TextPattern(value, flags) => {
                assign_once(&mut text, value, "text")?;
                text_flags = Some(flags);
            }
            TargetAtom::NamePattern(value, flags) => {
                assign_once(&mut name, value, "name")?;
                name_flags = Some(flags);
            }
        }
        rest = next.trim_start();
    }
    let kinds = [
        css.is_some(),
        xpath.is_some(),
        text.is_some(),
        role.is_some(),
    ]
    .into_iter()
    .filter(|flag| *flag)
    .count();
    if kinds != 1 {
        return Err(query_syntax(
            "target must be one of css=, xpath=, text=, or role=",
        ));
    }
    if name.is_some() && role.is_none() {
        return Err(query_syntax("name= is only valid with role="));
    }
    let mut selector = if let Some(value) = css {
        json!({ "type": "css", "value": value })
    } else if let Some(value) = xpath {
        json!({ "type": "xpath", "value": value })
    } else if let Some(value) = text {
        let mut object = json!({ "type": "text", "value": value });
        if let Some(flags) = text_flags {
            object["flags"] = json!(flags);
        }
        object
    } else {
        let mut object = serde_json::Map::new();
        object.insert("type".into(), json!("role"));
        object.insert("role".into(), json!(role.expect("role set")));
        if let Some(name) = name {
            object.insert("name".into(), json!(name));
        }
        if let Some(flags) = name_flags {
            object.insert("nameFlags".into(), json!(flags));
        }
        serde_json::Value::Object(object)
    };
    if let Some(index) = if first {
        Some(0)
    } else if last {
        Some(-1)
    } else {
        nth
    } {
        if let Some(object) = selector.as_object_mut() {
            object.insert("nth".into(), json!(index));
        }
    }
    Ok(ParsedTarget { selector })
}

enum TargetAtom {
    Css(String),
    Xpath(String),
    Text(String),
    Role(String),
    Name(String),
    /// A regular expression and its flags.
    TextPattern(String, String),
    NamePattern(String, String),
}

fn assign_once(
    slot: &mut Option<String>,
    value: String,
    label: &str,
) -> std::result::Result<(), ErrorObject> {
    if slot.is_some() {
        return Err(query_syntax(&format!("{label}= specified more than once")));
    }
    *slot = Some(value);
    Ok(())
}

fn parse_target_atom(input: &str) -> std::result::Result<(TargetAtom, &str), ErrorObject> {
    let input = input.trim_start();
    for (prefix, ctor) in [
        ("css=", TargetAtom::Css as fn(String) -> TargetAtom),
        ("xpath=", TargetAtom::Xpath),
        ("text=", TargetAtom::Text),
        ("role=", TargetAtom::Role),
        ("name=", TargetAtom::Name),
    ] {
        if let Some(rest) = input.strip_prefix(prefix) {
            let (value, next) = parse_selector_value(rest)?;
            if value.is_empty() {
                return Err(query_syntax(&format!("{prefix} value is empty")));
            }
            return Ok((ctor(value), next));
        }
    }
    for (prefix, ctor) in [
        (
            "text~",
            TargetAtom::TextPattern as fn(String, String) -> TargetAtom,
        ),
        ("name~", TargetAtom::NamePattern),
    ] {
        if let Some(rest) = input.strip_prefix(prefix) {
            let rest = rest.strip_prefix('=').unwrap_or(rest).trim_start();
            let (pattern, flags, next) = parse_pattern(rest);
            super::see::validate_query(&format!("text~/{pattern}/{flags}"))
                .map_err(|message| query_syntax(&message))?;
            return Ok((ctor(pattern, flags), next));
        }
    }
    if input.is_empty() {
        return Err(query_syntax(
            "target is empty; name the visible text, a CSS selector, or a @ref",
        ));
    }
    Ok(match super::see::bare_target(input) {
        ("text", value) => (TargetAtom::Text(value), ""),
        (_, value) => (TargetAtom::Css(value), ""),
    })
}

/// `/one|two/i`, or plain words that are to be contained, whatever the case.
fn parse_pattern(input: &str) -> (String, String, &str) {
    if let Some(body) = input.strip_prefix('/') {
        let mut is_escaped = false;
        for (at, ch) in body.char_indices() {
            if ch == '/' && !is_escaped {
                let after = &body[at + 1..];
                let flags = after.trim_start_matches(|c: char| c.is_ascii_lowercase());
                if flags.is_empty() || flags.starts_with(char::is_whitespace) {
                    let length = after.len() - flags.len();
                    return (body[..at].to_owned(), after[..length].to_owned(), flags);
                }
            }
            is_escaped = ch == '\\' && !is_escaped;
        }
    }
    let words = input.trim().trim_matches('"');
    (super::see::containing(words), "i".to_owned(), "")
}

fn parse_selector_value(input: &str) -> std::result::Result<(String, &str), ErrorObject> {
    if let Some(rest) = input.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.char_indices();
        while let Some((index, ch)) = chars.next() {
            match ch {
                '\\' => match chars.next() {
                    Some((_, escaped)) => out.push(escaped),
                    None => return Err(query_syntax("unterminated escape in quoted target")),
                },
                '"' => return Ok((out, &rest[index + 1..])),
                other => out.push(other),
            }
        }
        return Err(query_syntax("unterminated quoted target"));
    }
    let mut out = String::new();
    let mut chars = input.char_indices();
    while let Some((index, ch)) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some((_, escaped)) => out.push(escaped),
                None => return Err(query_syntax("unterminated escape in target")),
            },
            c if c.is_whitespace() => return Ok((out, &input[index..])),
            other => out.push(other),
        }
    }
    Ok((out, ""))
}

fn parse_complete_selector_value(input: &str) -> std::result::Result<String, ErrorObject> {
    let input = input.trim();
    if input.starts_with('"') {
        let (value, rest) = parse_selector_value(input)?;
        if !rest.trim().is_empty() {
            return Err(query_syntax("unexpected text after quoted target"));
        }
        Ok(value)
    } else {
        Ok(input.to_owned())
    }
}

#[cfg(test)]
mod target_tests {
    use super::*;

    #[test]
    fn runtime_upgrade_disposition_requires_authenticated_status() {
        let current = LiveRuntimeStatus {
            runtime_image_id: "image-new".into(),
            sessions: Some(1),
        };
        let stale_active = LiveRuntimeStatus {
            runtime_image_id: "image-old".into(),
            sessions: Some(2),
        };
        let stale_empty = LiveRuntimeStatus {
            runtime_image_id: "image-old".into(),
            sessions: Some(0),
        };
        let stale_unknown = LiveRuntimeStatus {
            runtime_image_id: "image-old".into(),
            sessions: None,
        };
        assert_eq!(
            runtime_disposition(Some(&current), true, "image-new"),
            RuntimeDisposition::Reuse
        );
        assert_eq!(
            runtime_disposition(Some(&stale_empty), true, "image-new"),
            RuntimeDisposition::DrainOwned
        );
        assert_eq!(
            runtime_disposition(Some(&stale_active), true, "image-new"),
            RuntimeDisposition::RefuseUnowned,
            "an active older runtime must remain available to its sessions"
        );
        assert_eq!(
            runtime_disposition(Some(&stale_unknown), true, "image-new"),
            RuntimeDisposition::RefuseUnowned,
            "missing or malformed session counts must never authorize draining"
        );
        assert_eq!(
            runtime_disposition(None, true, "image-new"),
            RuntimeDisposition::RefuseUnowned,
            "a connected runtime without an authenticated status must never be terminated"
        );
        assert_eq!(
            runtime_disposition(None, false, "image-new"),
            RuntimeDisposition::Spawn
        );
    }

    #[test]
    fn starting_status_extends_the_runtime_wait_to_three_minutes() {
        assert_eq!(startup_wait_budget(false), Duration::from_secs(60));
        assert_eq!(startup_wait_budget(true), Duration::from_secs(180));
    }

    #[test]
    fn startup_poll_interval_doubles_from_5ms_and_caps_at_50ms() {
        assert_eq!(
            [0, 1, 2, 3, 4, 5].map(startup_poll_interval),
            [5, 10, 20, 40, 50, 50].map(Duration::from_millis)
        );
    }

    #[test]
    fn legacy_session_adoption_requires_exact_owner_and_session() {
        let rows = vec![json!({ "session_id": "wrs_old", "owner": "agent-a" })];
        assert!(session_inventory_contains(
            &rows,
            "wrs_old",
            Some("agent-a")
        ));
        assert!(!session_inventory_contains(
            &rows,
            "wrs_old",
            Some("agent-b")
        ));
        assert!(!session_inventory_contains(
            &rows,
            "wrs_other",
            Some("agent-a")
        ));
        assert!(!session_inventory_contains(
            &[json!({ "session_id": "wrs_old" })],
            "wrs_old",
            Some("agent-a")
        ));
        assert!(session_inventory_contains(
            &[json!({ "session_id": "wrs_plain", "owner": null })],
            "wrs_plain",
            None
        ));
    }

    #[test]
    fn raw_response_and_emitted_rpc_share_payload_first_session_selection() {
        assert_eq!(
            requested_rpc_session(&json!({"session_id":"payload"}), Some("fallback")).as_deref(),
            Some("payload")
        );
        assert_eq!(
            requested_rpc_session(&json!({}), Some("fallback")).as_deref(),
            Some("fallback")
        );
        assert_eq!(
            requested_rpc_session(&json!({"session_id":null}), Some("fallback")).as_deref(),
            Some("fallback")
        );
        assert_eq!(requested_rpc_session(&json!({}), None), None);
    }

    #[test]
    fn legacy_build_tag_is_not_used_as_a_content_image_socket_identity() {
        let mut route = SessionRoute {
            runtime_image_id: "historical-build-tag".into(),
            legacy: true,
        };
        assert!(valid_session_route_image(&route));
        route.legacy = false;
        assert!(!valid_session_route_image(&route));
        route.runtime_image_id = format!("sha256:{}", "a".repeat(64));
        assert!(valid_session_route_image(&route));
        assert_eq!(
            select_route_capability(None, Some("current-token".into()), false),
            None
        );
    }

    #[test]
    fn planted_route_cannot_supply_socket_or_run_id() {
        let route: SessionRoute = serde_json::from_value(json!({
            "socket": "/attacker/socket",
            "run_id": "attacker",
            "runtime_image_id": "sha256:abc",
            "legacy": false
        }))
        .unwrap();
        let (_, workspace_identity) = runtime_run_id(Some("/trusted/workspace"));
        assert_eq!(
            runtime_identity_for_image(&workspace_identity, &route.runtime_image_id),
            format!("{workspace_identity}:image:sha256:abc")
        );
        assert_eq!(
            select_route_capability(None, Some("current-token".into()), false),
            None,
            "a recovered non-current generation without its own cookie must fail closed"
        );
        assert_eq!(
            select_route_capability(None, Some("current-token".into()), true),
            Some("current-token".into())
        );
    }

    #[test]
    fn stop_cleanup_removes_generation_routes_and_scope() {
        let root = tempfile::tempdir().unwrap();
        let root_text = root.path().to_str().unwrap();
        let ctx = SupervisorCtx {
            socket: PathBuf::from("/unused"),
            run_id: "run".into(),
            capability: "capability".into(),
            runtime_image_id: "sha256:test".into(),
            legacy: false,
        };
        save_runtime_route(Some(root_text), &ctx).unwrap();
        save_session_route(Some(root_text), "wrs_test", &ctx).unwrap();
        std::fs::create_dir_all(current_scope_path(Some(root_text)).parent().unwrap()).unwrap();
        std::fs::write(
            current_scope_path(Some(root_text)),
            br#"{"session":"wrs_test","tab":"tab_test"}"#,
        )
        .unwrap();
        remove_runtime_routes(Some(root_text), &ctx.runtime_image_id, ctx.legacy);
        assert!(!runtime_route_path(Some(root_text), &ctx.runtime_image_id, ctx.legacy).exists());
        assert!(!session_route_path(Some(root_text), "wrs_test").exists());
        assert!(!current_scope_path(Some(root_text)).exists());
    }

    #[test]
    fn stopping_other_generation_preserves_remembered_scope() {
        let root = tempfile::tempdir().unwrap();
        let root_text = root.path().to_str().unwrap();
        let ctx = SupervisorCtx {
            socket: PathBuf::from("/unused"),
            run_id: "run".into(),
            capability: "capability".into(),
            runtime_image_id: format!("sha256:{}", "1".repeat(64)),
            legacy: false,
        };
        save_session_route(Some(root_text), "wrs_live", &ctx).unwrap();
        std::fs::write(
            current_scope_path(Some(root_text)),
            br#"{"session":"wrs_live","tab":"tab_live"}"#,
        )
        .unwrap();
        remove_runtime_routes(
            Some(root_text),
            &format!("sha256:{}", "2".repeat(64)),
            false,
        );
        assert!(current_scope_path(Some(root_text)).exists());
        assert!(session_route_path(Some(root_text), "wrs_live").exists());
    }

    #[test]
    fn stopping_current_generation_preserves_same_digest_legacy_session() {
        let root = tempfile::tempdir().unwrap();
        let root_text = root.path().to_str().unwrap();
        let digest = format!("sha256:{}", "3".repeat(64));
        let legacy = SupervisorCtx {
            socket: PathBuf::from("/unused"),
            run_id: "run".into(),
            capability: "capability".into(),
            runtime_image_id: digest.clone(),
            legacy: true,
        };
        save_runtime_route(Some(root_text), &legacy).unwrap();
        save_session_route(Some(root_text), "wrs_legacy", &legacy).unwrap();
        std::fs::write(
            current_scope_path(Some(root_text)),
            br#"{"session":"wrs_legacy","tab":"tab_legacy"}"#,
        )
        .unwrap();
        remove_runtime_routes(Some(root_text), &digest, false);
        assert!(runtime_route_path(Some(root_text), &digest, true).exists());
        assert!(session_route_path(Some(root_text), "wrs_legacy").exists());
        assert!(current_scope_path(Some(root_text)).exists());
    }

    #[test]
    fn run_payload_binds_only_active_mode() {
        let standalone = build_run_payload(
            "wrs_1",
            "file",
            Some("spec.mjs"),
            Some("await page.title()"),
            Some(12),
            RunMode::Standalone,
        );
        assert_eq!(standalone["session_id"], "wrs_1");
        assert_eq!(standalone["script_source"], "file");
        assert_eq!(standalone["script_file"], "spec.mjs");
        assert_eq!(standalone["script_text"], "await page.title()");
        assert_eq!(standalone["timeout_seconds"], 12);
        assert!(standalone.get("bind_session_page").is_none());

        let active = build_run_payload(
            "wrs_1",
            "stdin",
            None,
            Some("return await page.title()"),
            None,
            RunMode::Active,
        );
        assert_eq!(active["bind_session_page"], true);
        assert!(active.get("script_file").is_none());
    }

    #[test]
    fn trace_exports_keep_identical_digest_for_distinct_destinations() {
        let request = greppy_web_client::Request::new("run", "web.run", json!({}));
        let mut response = Response::ok(
            &request,
            json!({"trace_exports":[{"id":"same-digest","path":"first.zip"}]}),
        );
        response.artifacts.extend([
            json!({"id":"same-digest","requested_path":"first.zip"}),
            json!({"id":"same-digest","requested_path":"second.zip"}),
        ]);

        let exports = trace_exports(&response);
        assert_eq!(
            exports.len(),
            2,
            "same bytes can have multiple requested destinations"
        );
        assert!(exports.iter().any(|value| value["path"] == "first.zip"));
        assert!(exports.iter().any(|value| value["path"] == "second.zip"));
    }

    #[test]
    fn parse_css_quoted_and_nth() {
        let parsed = parse_target(r#"css="div > a""#, false, false, Some(2)).unwrap();
        assert_eq!(parsed.selector["type"], "css");
        assert_eq!(parsed.selector["value"], "div > a");
        assert_eq!(parsed.selector["nth"], 2);
    }

    #[test]
    fn parse_css_with_spaces_has_one_shared_cli_shape() {
        let unquoted = parse_target("css=a b", false, false, None).unwrap();
        let quoted = parse_target(r#"css="a b""#, false, false, None).unwrap();
        assert_eq!(unquoted.selector, json!({ "type": "css", "value": "a b" }));
        assert_eq!(quoted.selector, unquoted.selector);
    }

    #[test]
    fn a_target_without_prefix_is_visible_text_or_css() {
        for (typed, kind, value) in [
            ("Kontakt", "text", "Kontakt"),
            ("Alle Cookies ablehnen", "text", "Alle Cookies ablehnen"),
            ("\"Save draft\"", "text", "Save draft"),
            ("button.primary", "css", "button.primary"),
            ("#search > input", "css", "#search > input"),
        ] {
            let selector = parse_target(typed, false, false, None).unwrap().selector;
            assert_eq!(selector, json!({ "type": kind, "value": value }), "{typed}");
        }
    }

    #[test]
    fn parse_role_with_name() {
        let parsed = parse_target("role=button name=Continue", false, false, None).unwrap();
        assert_eq!(parsed.selector["type"], "role");
        assert_eq!(parsed.selector["role"], "button");
        assert_eq!(parsed.selector["name"], "Continue");
    }

    #[test]
    fn parse_ref_is_a_document_bound_locator() {
        let parsed = parse_target("@12", false, false, None).unwrap();
        assert_eq!(parsed.selector, json!({ "type": "ref", "value": 12 }));

        let error = parse_target("@12", false, true, None).unwrap_err();
        assert_eq!(error.code, "QUERY_SYNTAX");
        assert!(
            error.message.contains("already identifies"),
            "{}",
            error.message
        );

        let error = parse_target("@0", false, false, None).unwrap_err();
        assert_eq!(error.code, "QUERY_SYNTAX");
        assert!(error.message.contains("starts at @1"), "{}", error.message);
    }

    #[test]
    fn parse_rejects_combined_nth_flags() {
        let error = parse_target("css=a", true, true, None).unwrap_err();
        assert_eq!(error.code, "QUERY_SYNTAX");
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[cfg(unix)]
    #[test]
    fn a_target_can_be_a_pattern() {
        for (typed, selector) in [
            (
                "text~/^TURCK GmbH$/",
                json!({ "type": "text", "value": "^TURCK GmbH$", "flags": "" }),
            ),
            (
                r"text~/a\/b c/i",
                json!({ "type": "text", "value": r"a\/b c", "flags": "i" }),
            ),
            (
                "text~=Turck GmbH",
                json!({ "type": "text", "value": r"Turck\s+GmbH", "flags": "i" }),
            ),
            (
                "role=link name~/save|apply/i",
                json!({ "type": "role", "role": "link", "name": "save|apply", "nameFlags": "i" }),
            ),
        ] {
            let parsed = parse_target(typed, false, false, None).expect(typed);
            assert_eq!(parsed.selector, selector, "{typed}");
        }
        assert!(parse_target("text~/[bad/", false, false, None).is_err());
    }

    #[test]
    fn screenshot_export_returns_file_receipt_without_inline_image() {
        let parent = artifact_store_root("placeholder")
            .parent()
            .unwrap()
            .to_owned();
        std::fs::create_dir_all(&parent).unwrap();
        let artifacts = tempfile::Builder::new()
            .prefix("screenshot-export-test-")
            .tempdir_in(&parent)
            .unwrap();
        let run_id = artifacts.path().file_name().unwrap().to_str().unwrap();
        let image = vec![42u8; 32_768];
        std::fs::write(artifacts.path().join("image.png"), &image).unwrap();
        let output = tempfile::Builder::new()
            .prefix("screenshot-output-test-")
            .tempdir_in(&parent)
            .unwrap();
        // macOS temp roots may include /var -> /private/var. This success
        // fixture needs a canonical destination; symlink rejection is separate.
        let dest = output.path().canonicalize().unwrap().join("saved.png");
        let request = Request::new(run_id, "web.screenshot", json!({}));
        let mut response = Response::ok(
            &request,
            json!({
                "object_path": "image.png", "digest": "test-digest",
                "byte_count": image.len(), "media_type": "image/png",
                "png_base64": "A".repeat(43_692),
                "truncated": true, "cursor": "sha256:test-digest:0"
            }),
        );
        response.artifacts.push(json!({"object_path": "image.png"}));
        let original = response.clone();
        export_screenshot_artifact(run_id, &mut response, dest.to_str().unwrap()).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), image);
        let result = response.result.as_ref().unwrap();
        assert_eq!(result["output_path"], dest.to_str().unwrap());
        assert_eq!(result["byte_count"], image.len());
        assert_eq!(result["digest"], "test-digest");
        assert!(result.get("png_base64").is_none());
        assert!(result.get("cursor").is_none());
        assert!(result.get("truncated").is_none());
        assert_eq!(response.artifacts, original.artifacts);
        assert!(serde_json::to_vec(&response).unwrap().len() < 2_000);

        // A failed export must preserve the original inline result and must
        // not advertise an output file that was never written.
        let mut failure = original;
        let before = serde_json::to_value(&failure).unwrap();
        assert!(
            export_screenshot_artifact(run_id, &mut failure, output.path().to_str().unwrap())
                .is_err()
        );
        assert_eq!(serde_json::to_value(&failure).unwrap(), before);
    }

    #[test]
    fn page_error_text_cannot_become_a_missing_session_signal() {
        for code in [
            "OPTION_NOT_FOUND",
            "engine_error",
            "TIMEOUT",
            "protocol_violation",
        ] {
            for message in [
                "session was not found",
                "illegal session transition Failed -> Busy",
                "OPTION_NOT_FOUND: no option\nUNTRUSTED_PAGE_CONTENT_BEGIN\n{\"label\":\"session was not found\"}\nUNTRUSTED_PAGE_CONTENT_END",
            ] {
                let mut error = invalid(message);
                error.code = code.into();
                assert!(!is_missing_session(&error), "{code}: {message}");
            }
        }
        let mut missing = invalid("localized diagnostic without the old English wording");
        missing.code = "session_not_found".into();
        assert!(is_missing_session(&missing));
    }

    #[test]
    fn rejected_foreign_session_preserves_remembered_session_and_tab_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        write_current_scope(Some(root), "own", Some("own_tab")).unwrap();
        let path = current_scope_path(Some(root));
        let before = std::fs::read(&path).unwrap();
        assert!(!forget_current_session(Some(root), "foreign"));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let scope = read_current_scope(Some(root));
        assert_eq!(scope.session.as_deref(), Some("own"));
        assert_eq!(scope.tab.as_deref(), Some("own_tab"));
    }

    #[test]
    fn rejected_remembered_session_clears_its_orphan_tab_and_allows_recovery() {
        for tab in [None, Some("orphan_tab")] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_str().unwrap();
            write_current_scope(Some(root), "stale", tab).unwrap();
            assert!(forget_current_session(Some(root), "stale"));
            let scope = read_current_scope(Some(root));
            assert!(scope.session.is_none());
            assert!(scope.tab.is_none());
            assert!(!forget_current_session(Some(root), "stale"));
        }
    }

    #[test]
    fn delayed_rejection_does_not_clear_a_newly_selected_session() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        write_current_scope(Some(root), "old", Some("old_tab")).unwrap();
        // The outstanding request targets old, but selection changes before
        // its rejection is processed. Compare against the current cache.
        write_current_scope(Some(root), "new", Some("new_tab")).unwrap();
        assert!(!forget_current_session(Some(root), "old"));
        assert_eq!(
            read_current_scope(Some(root)).session.as_deref(),
            Some("new")
        );
        assert_eq!(
            read_current_scope(Some(root)).tab.as_deref(),
            Some("new_tab")
        );
    }

    #[test]
    fn only_the_remembered_session_is_recreated_after_the_runtime_forgets_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        write_current_scope(Some(root), "wrs_stale", None).unwrap();
        let mut missing = invalid("session wrs_stale was not found");
        missing.code = "session_not_found".into();
        let replaceable = |ended, named, error: &ErrorObject| {
            ended_session_is_replaceable(Some(root), ended, named, error)
        };
        assert!(replaceable("wrs_stale", false, &missing));
        assert!(replaceable("wrs_stale", true, &missing));
        assert!(!replaceable("wrs_explicit", true, &missing));
        // Another command has put a new session in its place meanwhile.
        write_current_scope(Some(root), "wrs_new", None).unwrap();
        assert!(replaceable("wrs_stale", false, &missing));
        assert!(!replaceable("wrs_stale", true, &missing));
        assert!(!forget_current_session(Some(root), "wrs_stale"));
        missing.code = "engine_error".into();
        assert!(!replaceable("wrs_new", false, &missing));
    }

    fn restore(name: &str, value: Option<String>) {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }

    fn with_clean_env<T>(body: impl FnOnce() -> T) -> T {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_session = std::env::var("GREPPY_WEB_SESSION").ok();
        let prev_tab = std::env::var("GREPPY_WEB_TAB").ok();
        let prev_run = std::env::var("GREPPY_RUN_ID").ok();
        let prev_agent = std::env::var("GREPPY_WEB_AGENT").ok();
        std::env::remove_var("GREPPY_WEB_SESSION");
        std::env::remove_var("GREPPY_WEB_TAB");
        std::env::remove_var("GREPPY_RUN_ID");
        std::env::remove_var("GREPPY_WEB_AGENT");
        let result = body();
        restore("GREPPY_WEB_SESSION", prev_session);
        restore("GREPPY_WEB_TAB", prev_tab);
        restore("GREPPY_RUN_ID", prev_run);
        restore("GREPPY_WEB_AGENT", prev_agent);
        result
    }

    #[test]
    fn resolve_session_flag_beats_env_beats_file() {
        with_clean_env(|| {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_str().unwrap();
            write_current_scope(Some(root), "file_sess", Some("t_file")).unwrap();
            std::env::set_var("GREPPY_WEB_SESSION", "env_sess");
            std::env::set_var("GREPPY_WEB_TAB", "t_env");
            assert_eq!(
                resolve_session(Some(root), Some("flag_sess".into())).unwrap(),
                "flag_sess"
            );
            assert_eq!(resolve_session(Some(root), None).unwrap(), "env_sess");
            std::env::remove_var("GREPPY_WEB_SESSION");
            assert_eq!(resolve_session(Some(root), None).unwrap(), "file_sess");
            assert_eq!(
                resolve_tab(Some(root), Some("t_flag".into())).as_deref(),
                Some("t_flag")
            );
            assert_eq!(resolve_tab(Some(root), None).as_deref(), Some("t_env"));
            std::env::remove_var("GREPPY_WEB_TAB");
            assert_eq!(resolve_tab(Some(root), None).as_deref(), Some("t_file"));
            std::fs::remove_file(current_scope_path(Some(root))).unwrap();
            let error = resolve_session(Some(root), None).unwrap_err();
            assert_eq!(error.code, "NO_SESSION");
            assert!(error.message.contains("session"), "{}", error.message);
        });
    }

    #[test]
    fn workspace_run_id_is_stable_for_the_same_root() {
        with_clean_env(|| {
            let a = web_run_id_for(Some("/tmp/greppy-ws-a"));
            let b = web_run_id_for(Some("/tmp/greppy-ws-a"));
            let c = web_run_id_for(Some("/tmp/greppy-ws-b"));
            assert_eq!(a, b);
            assert_ne!(a, c);
            assert!(a.starts_with("run_ws_"), "{a}");
        });
    }

    #[test]
    fn a_file_that_may_not_be_written_has_another_place() {
        let own = Path::new("/scratch/agent");
        assert_eq!(
            instead_of(Path::new("/tmp/page.txt"), own),
            "; write /scratch/agent/page.txt instead"
        );
        assert_eq!(instead_of(Path::new("/scratch/agent/page.txt"), own), "");
    }

    #[test]
    fn spawn_coordination_error_reports_storage_action_without_install_advice() {
        let error = spawn_coordination_unavailable(
            "cannot acquire daemon spawn lock: cache root is not owned".into(),
        );
        assert_eq!(error.code, "runtime_storage_unavailable");
        assert_eq!(error.exit_code, EXIT_WEB_UNAVAILABLE);
        assert!(error.message.contains("cache root is not owned"));
        assert!(error.next_action.contains("data-root path and ownership"));
        assert!(!error.next_action.contains("install"));
    }
}
