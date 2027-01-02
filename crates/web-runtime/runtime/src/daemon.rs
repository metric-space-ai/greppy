//! Unix-socket client/supervisor daemon (guide §6.3, §9).

use crate::artifacts::{ArtifactStore, ArtifactTransfer};
use crate::locator_diagnostics::{
    failure_observation_budget, recovery_for_locator_error, recovery_with_observed_state,
};
use crate::policy::{decide_url, NetworkProfile, UrlDecision};
use crate::protocol::{Message, WorkerKind};
use crate::session::{LocatorSnapshot, Session, SessionState};
use crate::supervisor::WorkerProcess;
use greppy_web_client::{
    new_session_id, read_frame, write_frame, ErrorObject, Handshake, Request, Response, SCHEMA,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[path = "daemon_workflow.rs"]
mod workflow;
fn isolated_id(value: &str) -> Result<&str, String> {
    if value.is_empty()
        || value.len() > 80
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("session/request id is not an isolated path component".to_owned());
    }
    Ok(value)
}

/// The tabs, the active one among them. What is put aside twice is lost, as
/// the second time nothing is left of it.
fn each_tab_once<'a>(
    tabs: &'a [String],
    active: Option<&'a String>,
) -> impl Iterator<Item = &'a String> {
    let unlisted = active.filter(|active| !tabs.contains(active));
    tabs.iter().chain(unlisted)
}

#[cfg(test)]
mod network_record_tests {
    #[test]
    fn the_active_tab_is_put_aside_once() {
        let tabs = ["a".to_owned(), "b".to_owned()];
        for active in &tabs {
            assert!(super::each_tab_once(&tabs, Some(active)).eq(&tabs));
        }
        let other = "c".to_owned();
        assert!(super::each_tab_once(&tabs, Some(&other)).eq(["a", "b", "c"]));
    }

    use super::*;

    #[test]
    fn completed_response_metadata_and_failure_enrich_request() {
        let requests = json!([{ "requestId": "fetch:0", "url": "https://fixture.invalid" }]);
        let responses = json!([{
            "requestId": "fetch:0", "status": 200, "statusText": "OK", "ok": true,
            "byteLength": 7, "bodyBytes": 7, "fromCache": false,
            "failure": { "errorText": "body reset" }, "headers": { "x-test": "yes" }
        }]);
        let enriched = enrich_network_records(requests, &responses);
        let record = &enriched[0];
        assert_eq!(record["bodyBytes"], 7);
        assert_eq!(record["fromCache"], false);
        assert_eq!(record["failure"]["errorText"], "body reset");
        assert_eq!(record["responseHeaders"]["x-test"], "yes");
        assert!(network_record_failed(record));
    }
}

#[cfg(test)]
mod startup_gate_tests {
    use super::*;

    #[test]
    fn starting_status_names_the_worker_still_coming_up() {
        assert_eq!(startup_phase(false), "controller");
        assert_eq!(startup_phase(true), "content");
        assert_eq!(
            starting_status_body("controller", 12),
            json!({ "state": "starting", "phase": "controller", "elapsed_ms": 12 })
        );
        let gate = StartupGate::new();
        assert!(!gate.is_ready());
        assert_eq!(gate.phase(), "controller");
        gate.mark_controller_ready();
        assert_eq!(gate.phase(), "content");
        let body = gate.starting_body();
        assert_eq!(body["state"], "starting");
        assert_eq!(body["phase"], "content");
        assert!(body["elapsed_ms"].as_u64().is_some());
        gate.mark_ready();
        assert!(gate.is_ready());
    }

    #[test]
    fn non_status_requests_are_retryable_while_starting() {
        let request = Request::new("run", "web.session.create", json!({}));
        let error = starting_error(&request);
        assert_eq!(error.code, "starting");
        assert!(error.retryable);
        assert_eq!(error.operation_id, request.request_id);
        assert!(is_startup_status("web.status"));
        assert!(is_startup_status("status"));
        assert!(!is_startup_status("web.session.create"));
        let response = Response::error(&request, error);
        assert_eq!(response.status, "error");
        assert!(response.result.is_none());
    }
}

fn script_stage_dir(
    controller_root: &Path,
    run_id: &str,
    session_id: &str,
    request_id: &str,
) -> Result<PathBuf, String> {
    Ok(controller_root
        .join("greppy-web-runtime")
        .join(isolated_id(run_id)?)
        .join("sessions")
        .join(isolated_id(session_id)?)
        .join("script-root")
        .join(isolated_id(request_id)?))
}

fn remove_script_stage(
    controller_root: &Path,
    run_id: &str,
    session_id: &str,
    request_id: Option<&str>,
) {
    let Ok(run_id) = isolated_id(run_id) else {
        return;
    };
    let Ok(session_id) = isolated_id(session_id) else {
        return;
    };
    let mut path = controller_root
        .join("greppy-web-runtime")
        .join(run_id)
        .join("sessions")
        .join(session_id)
        .join("script-root");
    if let Some(request_id) = request_id {
        let Ok(request_id) = isolated_id(request_id) else {
            return;
        };
        path.push(request_id);
    }
    let _ = std::fs::remove_dir_all(path);
}

struct ScriptStageGuard {
    controller_root: PathBuf,
    run_id: String,
    session_id: String,
    request_id: String,
}

impl Drop for ScriptStageGuard {
    fn drop(&mut self) {
        remove_script_stage(
            &self.controller_root,
            &self.run_id,
            &self.session_id,
            Some(&self.request_id),
        );
    }
}

fn refuse_unbounded_script_root(root: &Path) -> Result<(), String> {
    let root = root
        .canonicalize()
        .map_err(|error| format!("cannot canonicalize script root: {error}"))?;
    if root == Path::new("/") {
        return Err("script root cannot be filesystem root".to_owned());
    }
    const FORBIDDEN: &[&str] = &[
        "/etc",
        "/usr",
        "/bin",
        "/sbin",
        "/dev",
        "/proc",
        "/sys",
        "/root",
        "/System",
        "/Library",
        "/Users",
        "/home",
        "/var",
        "/private/var",
        "/private/etc",
        "/tmp",
        "/private/tmp",
    ];
    if FORBIDDEN.iter().any(|prefix| root == Path::new(prefix)) {
        return Err(format!(
            "script root cannot be a system directory: {}",
            root.display()
        ));
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() && root == Path::new(&home) {
            return Err("script root cannot be the home directory".to_owned());
        }
    }
    if root.components().count() < 4 {
        return Err("script root is too shallow to grant".to_owned());
    }
    Ok(())
}

fn path_is_within_root(root: &Path, candidate: &Path) -> bool {
    let Ok(root) = root.canonicalize() else {
        return false;
    };
    let Ok(candidate) = candidate.canonicalize() else {
        return false;
    };
    candidate.starts_with(root)
}
fn stage_script_for_controller(
    controller_root: &Path,
    script_file: &str,
    run_id: &str,
    session_id: &str,
    request_id: &str,
) -> Result<String, String> {
    let src = Path::new(script_file)
        .canonicalize()
        .map_err(|error| format!("cannot canonicalize script file: {error}"))?;
    if !src.is_file() {
        return Err("script_file is not a file".to_owned());
    }
    let root = src
        .parent()
        .ok_or_else(|| "script file has no parent directory".to_owned())?;
    refuse_unbounded_script_root(root)?;
    let dest = script_stage_dir(controller_root, run_id, session_id, request_id)?;
    if dest.exists() {
        let _ = std::fs::remove_dir_all(&dest);
    }
    let file_name = src
        .file_name()
        .ok_or_else(|| "script file name missing".to_owned())?;
    let staged = dest.join(file_name);
    let staged_result = (|| {
        std::fs::create_dir_all(&dest)
            .map_err(|error| format!("cannot stage script root: {error}"))?;
        copy_granted_modules(root, root, &dest, &mut 0, &mut 0)?;
        if !staged.is_file() {
            std::fs::copy(&src, &staged)
                .map_err(|error| format!("cannot stage script file: {error}"))?;
        }
        let dest_canon = dest
            .canonicalize()
            .map_err(|error| format!("cannot canonicalize staged root: {error}"))?;
        let staged_canon = staged
            .canonicalize()
            .map_err(|error| format!("cannot canonicalize staged script: {error}"))?;
        if !path_is_within_root(&dest_canon, &staged_canon) {
            return Err("staged script escaped isolated temp path".to_owned());
        }
        Ok(staged.to_string_lossy().into_owned())
    })();
    if staged_result.is_err() {
        let _ = std::fs::remove_dir_all(&dest);
    }
    staged_result
}

fn copy_granted_modules(
    root: &Path,
    from: &Path,
    to: &Path,
    files: &mut u32,
    bytes: &mut u64,
) -> Result<(), String> {
    if !path_is_within_root(root, from) {
        return Err("script walk escaped granted root".to_owned());
    }
    std::fs::create_dir_all(to).map_err(|error| format!("cannot stage script dir: {error}"))?;
    let staging_root = to
        .canonicalize()
        .map_err(|error| format!("cannot canonicalize staged root: {error}"))?;
    copy_granted_modules_excluding_destination(root, from, to, &staging_root, files, bytes)
}

fn copy_granted_modules_excluding_destination(
    root: &Path,
    from: &Path,
    to: &Path,
    staging_root: &Path,
    files: &mut u32,
    bytes: &mut u64,
) -> Result<(), String> {
    const MAX_FILES: u32 = 128;
    const MAX_BYTES: u64 = 4 * 1024 * 1024;
    let from_canon = from
        .canonicalize()
        .map_err(|error| format!("cannot canonicalize script walk: {error}"))?;
    if !path_is_within_root(root, &from_canon) {
        return Err("script walk escaped granted root".to_owned());
    }
    std::fs::create_dir_all(to).map_err(|error| format!("cannot stage script dir: {error}"))?;
    let entries =
        std::fs::read_dir(from).map_err(|error| format!("cannot read script root: {error}"))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read script root: {error}"))?;
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if name_text.starts_with('.') || name_text == ".." || name_text.contains('/') {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|error| format!("cannot stat script root: {error}"))?;
        if file_type.is_symlink() {
            continue;
        }
        let dest = to.join(&name);
        if dest.parent() != Some(to) {
            return Err("staged path escaped destination directory".to_owned());
        }
        if file_type.is_dir() {
            let source_dir = entry
                .path()
                .canonicalize()
                .map_err(|error| format!("cannot canonicalize script walk: {error}"))?;
            // TMPDIR can be below the granted script root. Never traverse
            // this request's output as input, including through its parents.
            if source_dir == staging_root {
                continue;
            }
            copy_granted_modules_excluding_destination(
                root,
                &source_dir,
                &dest,
                staging_root,
                files,
                bytes,
            )?;
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let canonical = match entry.path().canonicalize() {
            Ok(path) => path,
            Err(_) => {
                return Err("cannot canonicalize granted module".to_owned());
            }
        };
        if !path_is_within_root(root, &canonical) {
            return Err("granted module escaped script root".to_owned());
        }
        let ext = canonical
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("");
        if !matches!(ext, "mjs" | "js" | "cjs" | "json") {
            continue;
        }
        let meta = std::fs::metadata(&canonical)
            .map_err(|error| format!("cannot stat granted module: {error}"))?;
        *files = files.saturating_add(1);
        *bytes = bytes.saturating_add(meta.len());
        if *files > MAX_FILES || *bytes > MAX_BYTES {
            return Err("granted script root exceeds module copy budget".to_owned());
        }
        std::fs::copy(&canonical, &dest)
            .map_err(|error| format!("cannot stage granted module: {error}"))?;
    }
    Ok(())
}

pub struct DaemonConfig {
    pub socket: PathBuf,
    pub run_id: String,
    pub runtime_image_id: String,
    pub fixture_url: Option<String>,
    pub search_endpoint: Option<String>,
    pub idle_ttl: Duration,
}

pub fn serve(config: DaemonConfig) -> io::Result<()> {
    if let Some(parent) = config.socket.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[allow(clippy::fn_to_numeric_cast)]
    unsafe {
        libc::signal(
            libc::SIGTERM,
            crate::supervisor::handle_supervisor_sigterm as *const () as libc::sighandler_t,
        );
    }
    let started = Instant::now();
    let attach = crate::worker::take_parent_attach_token().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "supervisor requires inherited attach token on fd 4",
        )
    })?;
    let early_control = Arc::new(RunControl::new());
    match crate::supervisor::warmup_parent_image() {
        Ok(hash) => {
            if crate::supervisor::phase_trace_enabled() {
                eprintln!(
                    "web-runtime: phase parent-image elapsed_ms={}",
                    hash.as_millis()
                );
            }
        }
        Err(error) => {
            if crate::supervisor::phase_trace_enabled() {
                eprintln!("web-runtime: phase parent-image error={error}");
            }
        }
    }
    let startup = Arc::new(StartupGate::new());
    if crate::supervisor::phase_trace_enabled() {
        eprintln!(
            "web-runtime: phase bind-socket socket={}",
            config.socket.display()
        );
    }
    let listener = bind_socket_healing_stale(&config.socket)?;
    let mut permissions = std::fs::metadata(&config.socket)?.permissions();
    permissions.set_mode(0o600);
    std::fs::set_permissions(&config.socket, permissions)?;
    if crate::supervisor::phase_trace_enabled() {
        eprintln!("web-runtime: phase listening");
    }
    let (tx, rx) = request_inbox();
    let accept_attach = attach.clone();
    let accept_control = Arc::clone(&early_control);
    let accept_startup = Arc::clone(&startup);
    thread::Builder::new()
        .name("web-runtime-accept".into())
        .spawn(move || accept_loop(listener, tx, accept_control, accept_attach, accept_startup))
        .map_err(io::Error::other)?;
    if crate::supervisor::phase_trace_enabled() {
        eprintln!(
            "web-runtime: phase start-workers socket={}",
            config.socket.display()
        );
    }
    // The socket is bound before the workers start. If they fail to start,
    // remove it at once: otherwise the still-running accept thread keeps
    // answering "starting" and the next runtime's stale-socket probe would
    // mistake this dying process for a live one.
    let socket_path = config.socket.clone();
    let mut daemon = match Daemon::start(
        config,
        attach,
        Arc::clone(&early_control),
        Arc::clone(&startup),
    ) {
        Ok(daemon) => daemon,
        Err(error) => {
            remove_runtime_socket_files(&socket_path);
            return Err(error);
        }
    };
    startup.mark_ready();
    if crate::supervisor::phase_trace_enabled() {
        eprintln!(
            "web-runtime: phase request-ready elapsed_ms={}",
            started.elapsed().as_millis()
        );
    }
    loop {
        let (mut stream, mut request, came) = match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(pending) => pending,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if daemon.exiting {
                    break;
                }
                daemon.reap_idle_sessions();
                daemon
                    .run_control
                    .publish_sessions(snapshot_session_rows(&daemon.sessions, &daemon.run_control));
                if daemon.should_idle_exit() {
                    daemon.idle_exit();
                    break;
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        // For the queue alone: operations with a closed set of fields refuse it.
        let waited = request.payload.as_object_mut().and_then(|payload| payload.remove("waited_ms"));
        let waited = waited.and_then(|ms| ms.as_u64()).unwrap_or(0);
        daemon.asked = came.checked_sub(Duration::from_millis(waited)).unwrap_or(came);
        daemon.serial += 1;
        let mut response = dispatch_request(request, |request| daemon.handle(request));
        if let Err(greppy_web_client::FrameError::Oversize { len }) = write_frame(&mut stream, &response) {
            // Nothing of it was sent, and a closed connection says nothing.
            response.status = "error".to_owned();
            response.result = None;
            response.error = Some(ErrorObject::new(
                "resource_limit",
                format!("the answer has {len} bytes, more than fits into one"),
                response.request_id.clone(),
                34,
                "ask for less of it, for one kind of record or with a query",
            ));
            let _ = write_frame(&mut stream, &response);
        }
        if daemon.exiting {
            break;
        }
    }
    Ok(())
}

fn capability_matches(expected: &str, provided: &str) -> bool {
    if expected.is_empty() || provided.len() != expected.len() {
        return false;
    }
    provided
        .as_bytes()
        .iter()
        .zip(expected.as_bytes())
        .fold(0_u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

struct LateEngineResult {
    session_id: String,
    target_request_id: String,
    engine_request_id: u64,
    ok: bool,
    error: Option<String>,
}

struct RunControl {
    operation: crate::operation_control::OperationControl,
    heartbeats: crate::heartbeat_inbox::HeartbeatInbox,
    session_rows: std::sync::Mutex<Vec<serde_json::Value>>,
    late_engine_result: std::sync::Mutex<Option<LateEngineResult>>,
    discarded_engine_results: AtomicU64,
    controller_pid: AtomicU32,
    content_pid: AtomicU32,
    controller_generation: AtomicU64,
    content_generation: AtomicU64,
}

impl RunControl {
    fn new() -> Self {
        Self {
            operation: crate::operation_control::OperationControl::default(),
            heartbeats: crate::heartbeat_inbox::HeartbeatInbox::default(),
            session_rows: std::sync::Mutex::new(Vec::new()),
            late_engine_result: std::sync::Mutex::new(None),
            discarded_engine_results: AtomicU64::new(0),
            controller_pid: AtomicU32::new(0),
            content_pid: AtomicU32::new(0),
            controller_generation: AtomicU64::new(1),
            content_generation: AtomicU64::new(1),
        }
    }

    fn publish_sessions(&self, rows: Vec<serde_json::Value>) {
        self.heartbeats.publish(rows.iter().filter_map(|row| {
            matches!(
                row.get("state").and_then(|value| value.as_str()),
                Some("creating" | "ready" | "busy" | "failed")
            )
            .then(|| row.get("session_id").and_then(|value| value.as_str()))
            .flatten()
        }));
        *self.session_rows.lock().unwrap_or_else(|e| e.into_inner()) = rows;
    }
}

fn apply_pending_heartbeats(sessions: &mut HashMap<String, Session>, control: &RunControl) {
    control.heartbeats.drain(|id, received| {
        if let Some(session) = sessions.get_mut(id) {
            session.last_heartbeat = session.last_heartbeat.max(received);
        }
    });
}

#[cfg(test)]
mod heartbeat_application_tests {
    use super::{apply_pending_heartbeats, snapshot_session_rows, RunControl};
    use crate::policy::NetworkProfile;
    use crate::session::{Session, SessionState};
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    #[test]
    fn heartbeat_receipts_refresh_only_their_session_at_the_actual_receipt_time() {
        let control = RunControl::new();
        let before = Instant::now() - Duration::from_secs(2);
        let received = before + Duration::from_secs(1);
        let mut sessions = HashMap::new();
        for id in ["a", "b"] {
            let mut session = Session::new(id, "heartbeat-contract", NetworkProfile::Project);
            session.transition(SessionState::Ready).unwrap();
            session.last_heartbeat = before;
            sessions.insert(id.to_owned(), session);
        }
        control.publish_sessions(snapshot_session_rows(&sessions, &control));
        assert!(control.heartbeats.record("a", received));
        apply_pending_heartbeats(&mut sessions, &control);
        assert_eq!(
            sessions["a"].last_heartbeat,
            received,
            "queued heartbeat must retain actual receipt time"
        );
        assert_eq!(
            sessions["b"].last_heartbeat,
            before,
            "heartbeat refreshed an unrelated session"
        );
        assert!(control.heartbeats.record("a", before));
        apply_pending_heartbeats(&mut sessions, &control);
        assert_eq!(
            sessions["a"].last_heartbeat,
            received,
            "delayed heartbeat regressed the session activity clock"
        );
        let session = sessions.get_mut("a").unwrap();
        session.transition(SessionState::Closing).unwrap();
        session.transition(SessionState::Closed).unwrap();
        control.publish_sessions(snapshot_session_rows(&sessions, &control));
        assert!(!control.heartbeats.record("a", received));
    }
}

fn snapshot_session_rows(
    sessions: &HashMap<String, Session>,
    control: &RunControl,
) -> Vec<serde_json::Value> {
    let controller_pid = control.controller_pid.load(Ordering::Relaxed);
    let content_pid = control.content_pid.load(Ordering::Relaxed);
    let controller_generation = control.controller_generation.load(Ordering::Relaxed);
    let content_generation = control.content_generation.load(Ordering::Relaxed);
    sessions
        .values()
        .map(|session| {
            serde_json::json!({
                "session_id": session.id,
                "state": format!("{:?}", session.state).to_lowercase(),
                "run_id": session.run_id,
                "operation_id": session.operation_id,
                "heartbeat_age_ms": session.last_heartbeat.elapsed().as_millis() as u64,
                "inflight_engine_request_id": session.inflight_engine_request_id,
                "inflight_engine_method": session.inflight_engine_method,
                "discarded_engine_results": session.discarded_engine_results,
                "owner": session.owner,
                "controller_pid": controller_pid,
                "content_pid": content_pid,
                "controller_generation": controller_generation,
                "content_generation": content_generation,
            })
        })
        .collect()
}

/// Remove this runtime's control socket and its sibling attach token.
/// Called on orderly shutdown so the next start never meets a stale path.
fn remove_runtime_socket_files(socket: &Path) {
    let _ = std::fs::remove_file(socket);
    let _ = std::fs::remove_file(socket.with_extension("attach"));
}

/// Bind the control socket, healing a stale one left by a previous runtime.
///
/// Nothing removed the socket when a runtime exited (finding 040), so a
/// crash, a kill, or even an ordinary `runtime stop` left the path behind.
/// The next start then failed with EADDRINUSE, which the CLI reported as
/// "did not create its socket" followed by a spawn cooldown -- the caller
/// saw silence, not a cause. A stale path is only removed once a connect
/// proves nobody is listening; a live runtime keeps its socket and the
/// caller gets the real address-in-use error.
/// Answers `web.status` before controller and content workers finish starting.
/// The accept thread reads this gate; `serve` opens it only after both handshakes.
struct StartupGate {
    started: Instant,
    controller_ready: AtomicBool,
    ready: AtomicBool,
}

impl StartupGate {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            controller_ready: AtomicBool::new(false),
            ready: AtomicBool::new(false),
        }
    }

    fn mark_controller_ready(&self) {
        self.controller_ready.store(true, Ordering::Release);
    }

    fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
    }

    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    fn phase(&self) -> &'static str {
        startup_phase(self.controller_ready.load(Ordering::Acquire))
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn starting_body(&self) -> Value {
        starting_status_body(self.phase(), self.elapsed_ms())
    }
}

fn startup_phase(controller_ready: bool) -> &'static str {
    if controller_ready {
        "content"
    } else {
        "controller"
    }
}

fn starting_status_body(phase: &str, elapsed_ms: u64) -> Value {
    json!({
        "state": "starting",
        "phase": phase,
        "elapsed_ms": elapsed_ms,
    })
}

fn is_startup_status(operation: &str) -> bool {
    matches!(operation, "web.status" | "status")
}

fn starting_error(request: &Request) -> ErrorObject {
    let mut error = ErrorObject::new(
        "starting",
        "web-runtime workers are still starting",
        request.request_id.clone(),
        31,
        "retry this request",
    );
    error.retryable = true;
    error
}

fn bind_socket_healing_stale(path: &Path) -> io::Result<UnixListener> {
    match UnixListener::bind(path) {
        Ok(listener) => return Ok(listener),
        Err(error) if error.kind() != io::ErrorKind::AddrInUse => return Err(error),
        Err(error) => {
            if UnixStream::connect(path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!(
                        "another web-runtime is already listening on {}",
                        path.display()
                    ),
                ));
            }
            eprintln!(
                "web-runtime: removing stale socket {} left by a previous runtime",
                path.display()
            );
            std::fs::remove_file(path).map_err(|remove_error| {
                io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!(
                        "stale socket {} could not be removed ({remove_error}); original bind error: {error}",
                        path.display()
                    ),
                )
            })?;
            UnixListener::bind(path)
        }
    }
}

/// A request and when it came.
type PendingRequest = (UnixStream, Request, Instant);

fn request_inbox() -> (
    mpsc::SyncSender<PendingRequest>,
    mpsc::Receiver<PendingRequest>,
) {
    // One serialized executor needs only one prefetched request. More buffered
    // payloads cannot execute in parallel and must not accumulate during a run.
    mpsc::sync_channel(1)
}

fn dispatch_request(request: Request, handle: impl FnOnce(Request) -> Response) -> Response {
    // Preserve only response correlation before moving the payload to its handler.
    let failure = Response::error(
        &request,
        ErrorObject::new(
            "engine_error",
            format!("supervisor panicked while handling {}", request.operation),
            request.request_id.clone(),
            38,
            "retry greppy web run",
        ),
    );
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(request))) {
        Ok(response) => response,
        Err(_) => {
            if crate::supervisor::phase_trace_enabled() {
                eprintln!(
                    "web-runtime: phase handle-panic operation={}",
                    failure.operation
                );
            }
            failure
        }
    }
}

#[cfg(test)]
mod request_inbox_tests {
    use super::{accept_loop, dispatch_request, request_inbox, RunControl, StartupGate};
    use greppy_web_client::{read_frame, write_frame, Request, Response};
    use serde_json::{json, Value};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::sync::{mpsc, Arc};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    const ATTACH: &str = "private-inbox-contract-capability";

    struct Acceptor {
        socket: PathBuf,
        receiver: Option<mpsc::Receiver<super::PendingRequest>>,
        thread: Option<JoinHandle<()>>,
    }

    impl Acceptor {
        fn start() -> Self {
            let socket = std::env::temp_dir().join(format!("gi-{}.sock", std::process::id()));
            let listener = UnixListener::bind(&socket).unwrap();
            let (tx, rx) = request_inbox();
            let startup = Arc::new(StartupGate::new());
            startup.mark_ready();
            let control = Arc::new(RunControl::new());
            let thread = thread::spawn(move || {
                accept_loop(listener, tx, control, ATTACH.to_owned(), startup);
            });
            Self {
                socket,
                receiver: Some(rx),
                thread: Some(thread),
            }
        }

        fn send(&self, operation: &str, payload: Value) -> (Request, UnixStream) {
            let mut request = Request::new("inbox-contract", operation, payload);
            request.capability = ATTACH.to_owned();
            let mut stream = UnixStream::connect(&self.socket).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            write_frame(&mut stream, &request).unwrap();
            (request, stream)
        }
    }

    impl Drop for Acceptor {
        fn drop(&mut self) {
            // A disconnected receiver plus one authenticated wakeup terminates
            // the real accept loop. This fixture leaves no listener thread.
            drop(self.receiver.take());
            if self
                .thread
                .as_ref()
                .is_some_and(|thread| !thread.is_finished())
            {
                let _ = self.send("web.read", json!({}));
            }
            if let Some(thread) = self.thread.take() {
                thread.join().unwrap();
            }
            let _ = std::fs::remove_file(&self.socket);
        }
    }

    #[test]
    fn saturated_inbox_rejects_excess_work_without_blocking_control() {
        let acceptor = Acceptor::start();
        let (first, _first_stream) = acceptor.send(
            "web.read",
            json!({ "url": "about:blank", "probe": "x".repeat(64 * 1024) }),
        );
        let (excess, mut excess_stream) =
            acceptor.send("web.read", json!({ "url": "about:blank" }));
        let rejected: Response = read_frame(&mut excess_stream)
            .expect("saturated supervisor inbox did not reject the excess request");
        assert_eq!(rejected.request_id, excess.request_id);
        assert_eq!(rejected.status, "error", "{rejected:?}");
        assert_eq!(
            rejected.error.as_ref().map(|error| error.code.as_str()),
            Some("resource_limit"),
            "excess request must be refused before execution"
        );
        assert!(
            rejected
                .error
                .as_ref()
                .unwrap()
                .next_action
                .contains("not started"),
            "{rejected:?}"
        );

        let (_, mut cancel_stream) = acceptor.send(
            "web.cancel",
            json!({ "session_id": "absent", "target_request_id": "absent" }),
        );
        let cancel: Response = read_frame(&mut cancel_stream)
            .expect("full inbox blocked the cancellation control path");
        assert_eq!(cancel.status, "ok", "{cancel:?}");
        assert_eq!(cancel.result.as_ref().unwrap()["cancelled"], json!(false));

        let (_, queued, _) = acceptor
            .receiver
            .as_ref()
            .unwrap()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(queued.request_id, first.request_id);
        let (next, _next_stream) = acceptor.send("web.read", json!({ "url": "about:blank" }));
        let (_, queued_next, _) = acceptor
            .receiver
            .as_ref()
            .unwrap()
            .recv_timeout(Duration::from_secs(2))
            .expect("inbox did not admit work after its slot was released");
        assert_eq!(queued_next.request_id, next.request_id);
    }

    #[test]
    fn dispatch_moves_payload_and_preserves_panic_correlation() {
        let request = Request::new(
            "dispatch-contract",
            "web.run",
            json!({ "script_text": "x".repeat(1024 * 1024) }),
        );
        let allocation = request.payload["script_text"].as_str().unwrap().as_ptr() as usize;
        let response = dispatch_request(request, |owned| {
            let same_allocation =
                owned.payload["script_text"].as_str().unwrap().as_ptr() as usize == allocation;
            Response::ok(&owned, json!({ "same_allocation": same_allocation }))
        });
        assert_eq!(
            response.result.as_ref().unwrap()["same_allocation"],
            json!(true),
            "dispatch copied the full request payload"
        );

        let failed = Request::new("dispatch-contract", "web.read", json!({}));
        let request_id = failed.request_id.clone();
        let operation = failed.operation.clone();
        let response = dispatch_request(failed, |_| panic!("intentional dispatch contract fault"));
        assert_eq!(response.request_id, request_id);
        assert_eq!(response.operation, operation);
        assert_eq!(response.status, "error");
        assert_eq!(response.error.as_ref().unwrap().code, "engine_error");
        assert_eq!(response.error.as_ref().unwrap().exit_code, 38);
    }
}

fn accept_loop(
    listener: UnixListener,
    tx: mpsc::SyncSender<PendingRequest>,
    control: Arc<RunControl>,
    attach: String,
    startup: Arc<StartupGate>,
) {
    for connection in listener.incoming() {
        let mut stream = match connection {
            Ok(stream) => stream,
            Err(_) => continue,
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
        let request: Request = match read_frame(&mut stream) {
            Ok(request) => request,
            Err(_) => continue,
        };
        if !capability_matches(&attach, &request.capability) {
            let error = ErrorObject::new(
                "session_not_owned",
                "attach capability does not match this supervisor",
                request.request_id.clone(),
                32,
                "use the parent-issued attach token from the inherited channel",
            );
            let _ = write_frame(&mut stream, &Response::error(&request, error));
            continue;
        }
        if !startup.is_ready() {
            let response = if is_startup_status(&request.operation) {
                Response::ok(&request, startup.starting_body())
            } else {
                Response::error(&request, starting_error(&request))
            };
            let _ = write_frame(&mut stream, &response);
            continue;
        }
        match request.operation.as_str() {
            "cancel" | "web.cancel" => {
                let session_id = request
                    .payload
                    .get("session_id")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
                    .or_else(|| request.session_id.clone())
                    .unwrap_or_default();
                let target = request
                    .payload
                    .get("target_request_id")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_owned();
                if session_id.is_empty() || target.is_empty() {
                    let error = ErrorObject::new(
                        "protocol_violation",
                        "web.cancel requires session_id and target_request_id",
                        request.request_id.clone(),
                        30,
                        "pass session_id and target_request_id",
                    );
                    let _ = write_frame(&mut stream, &Response::error(&request, error));
                    continue;
                }
                let result = match control.operation.cancel(&session_id, &target) {
                    crate::operation_control::CancelResult::Requested => {
                        json!({ "cancelled": true })
                    }
                    crate::operation_control::CancelResult::AlreadyCompleted => {
                        json!({ "cancelled": false, "reason": "already_completed" })
                    }
                    crate::operation_control::CancelResult::NoMatch => {
                        json!({ "cancelled": false, "reason": "no_match" })
                    }
                };
                let _ = write_frame(&mut stream, &Response::ok(&request, result));
            }
            "heartbeat" | "web.heartbeat" => {
                if let Some(session_id) = request
                    .payload
                    .get("session_id")
                    .and_then(|value| value.as_str())
                    .or(request.session_id.as_deref())
                {
                    control.heartbeats.record(session_id, Instant::now());
                }
                let _ = write_frame(&mut stream, &Response::ok(&request, json!({ "ok": true })));
            }
            "web.session.list" | "session.list" => {
                let mut sessions = control
                    .session_rows
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let controller_pid = control.controller_pid.load(Ordering::Relaxed);
                let content_pid = control.content_pid.load(Ordering::Relaxed);
                let controller_generation = control.controller_generation.load(Ordering::Relaxed);
                let content_generation = control.content_generation.load(Ordering::Relaxed);
                for row in &mut sessions {
                    if let Some(object) = row.as_object_mut() {
                        object.insert("controller_pid".into(), json!(controller_pid));
                        object.insert("content_pid".into(), json!(content_pid));
                        object.insert("controller_generation".into(), json!(controller_generation));
                        object.insert("content_generation".into(), json!(content_generation));
                    }
                }
                if let Some(agent) = request
                    .payload
                    .get("agent_id")
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    sessions.retain(|row| {
                        row.get("owner").and_then(|value| value.as_str()) == Some(agent)
                    });
                }
                let _ = write_frame(
                    &mut stream,
                    &Response::ok(&request, json!({ "sessions": sessions })),
                );
            }
            _ => match tx.try_send((stream, request, Instant::now())) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full((mut stream, request, _))) => {
                    let error = ErrorObject::new(
                        "resource_limit",
                        greppy_web_client::INBOX_FULL,
                        request.request_id.clone(),
                        37,
                        concat!(
                            "wait for an outstanding runtime operation to finish; ",
                            "this request was not started"
                        ),
                    );
                    let _ = write_frame(&mut stream, &Response::error(&request, error));
                }
                Err(mpsc::TrySendError::Disconnected(_)) => return,
            },
        }
    }
}

/// Most that stored texts, pictures and files take at the start of a daemon.
const STORED_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Patience of a direct command with a target that is not on the page. Late
/// content arrives within seconds; a misspelt target never does, and waiting
/// for it used to cost 30 seconds each time.
const ABSENT_TARGET_MS: u64 = 6_000;

/// How long an action looks for an element that says just the words of `text=`
/// before one that has them within a longer text will do.
const WHOLE_TEXT_FIRST_MS: u64 = 1_000;

/// The words of a `text=` target as whole words of a longer text, as people
/// and other browser tools mean it: "senden" for a button "Jetzt senden".
fn within_a_longer_text(selector: &serde_json::Value) -> Option<serde_json::Value> {
    if selector["type"] != "text" || !selector["flags"].is_null() {
        return None;
    }
    let mut words = String::new();
    for word in selector["value"].as_str()?.split_whitespace() {
        if !words.is_empty() {
            words.push_str(r"\s+");
        }
        for ch in word.chars() {
            if r"\.+*?()|[]{}^$/".contains(ch) {
                words.push('\\');
            }
            words.push(ch);
        }
    }
    if words.is_empty() {
        return None;
    }
    let edge = r"[^\p{L}\p{N}]";
    let mut looser = selector.clone();
    looser["value"] = json!(format!("(^|{edge}){words}($|{edge})"));
    looser["flags"] = json!("iu");
    Some(looser)
}

fn is_no_match(error: &str) -> bool {
    recovery_for_locator_error(error).0 == "NO_MATCH"
}

/// How soon after an action its first request shows.
const FIRST_REQUEST_MS: u64 = 40;

/// How long a dialog that offers nothing is waited for.
const WAITING_DIALOG: Duration = Duration::from_secs(4);

/// How long a dialog may stay as it was after a click in it. Many fade out.
const CLICKED_DIALOG: Duration = Duration::from_millis(1_500);

/// How long a refused question about cookies may take to go away.
const REFUSED_CONSENT: Duration = Duration::from_secs(3);

/// After this long the click that refuses is repeated once.
const DEAF_BUTTON: Duration = Duration::from_millis(900);

/// How long a page that shows nothing may take until its scripts have built it.
const NOTHING_YET: Duration = Duration::from_secs(5);

/// The same for a question on a page of its own: the page behind it loads then.
const REFUSED_ON_ITS_OWN_PAGE: Duration = Duration::from_secs(15);

/// Whether the page is covered by a dialog without anything to act on.
fn is_waiting_dialog(state: &serde_json::Value) -> bool {
    let scope = &state["working_scope"];
    let its = scope["actionable_refs"].as_array();
    scope["kind"] == "modal" && its.is_some_and(Vec::is_empty)
}

/// The document an address names; its parts share one address.
fn without_fragment(url: &Value) -> String {
    let url = url.as_str().unwrap_or_default();
    url.split('#').next().unwrap_or_default().to_owned()
}

fn is_failed_navigation(error: &str) -> bool {
    error.strip_prefix("policy_denied: ").unwrap_or(error).starts_with("navigation failed: ")
}

/// So many pages back a reference leads to its tab.
const REMEMBERED_REF_RANGES: usize = 256;

/// How long a page that has just loaded may go on computing, and one after a
/// click. Some never stop.
const LOADED_BUSY_MS: u64 = 1_000;
const ACTED_BUSY_MS: u64 = 300;

/// How long an action waits for what it asked the server.
const SETTLE_MS: u64 = 5_000;

/// How long a browser that nobody has opened a session in stays at least.
const FIRST_SESSION: Duration = Duration::from_secs(10);

struct Daemon {
    socket: PathBuf,
    run_id: String,
    runtime_image_id: String,
    fixture_url: String,
    search_endpoint: Option<String>,
    ever_had_session: bool,
    store: ArtifactStore,
    controller: WorkerProcess,
    content: WorkerProcess,
    sessions: HashMap<String, Session>,
    profile_locks: HashMap<String, crate::profile_lock::ProfileLock>,
    next_engine_id: AtomicU64,
    observed_refs: crate::observed_refs::RefAllocator,
    /// When the caller of the current request sent it, and its number.
    asked: Instant,
    serial: u64,
    last_crash: Option<String>,
    crash_receipts: Vec<serde_json::Value>,
    last_request: Instant,
    idle_ttl: Duration,
    exiting: bool,
    attach_capability: String,
    run_control: Arc<RunControl>,
    workflow_deadline: Option<Instant>,
    silent_hosts: crate::text_mode::SilentHosts,
    search_pause: crate::text_mode::SearchPause,
    workflow_defer_observation: bool,
    /// Content CPU already spent in this operation by a worker that was replaced.
    content_cpu_carry_ns: u64,
    /// Baseline for the content worker that is running the rest of this operation.
    content_cpu_baseline: Option<(u32, u64)>,
}

fn enrich_network_records(mut requests: Value, responses: &Value) -> Value {
    let Some(rows) = requests.as_array_mut() else {
        return json!([]);
    };
    let response_rows = responses.as_array().map(Vec::as_slice).unwrap_or(&[]);
    for request in rows {
        let Some(request_id) = request.get("requestId").and_then(Value::as_str) else {
            continue;
        };
        let Some(response) = response_rows
            .iter()
            .find(|response| response.get("requestId").and_then(Value::as_str) == Some(request_id))
        else {
            continue;
        };
        let response = redact_json(response.clone());
        let Some(object) = request.as_object_mut() else {
            continue;
        };
        for key in [
            "status",
            "statusText",
            "ok",
            "byteLength",
            "bodyBytes",
            "fromCache",
            "failure",
        ] {
            if let Some(value) = response.get(key) {
                object.insert(key.to_owned(), value.clone());
            }
        }
        if let Some(headers) = response.get("headers") {
            object.insert("responseHeaders".into(), headers.clone());
        }
    }
    requests
}

fn network_record_failed(record: &Value) -> bool {
    record
        .get("failure")
        .is_some_and(|failure| !failure.is_null())
        || record.get("ok").and_then(Value::as_bool) == Some(false)
        || record
            .get("status")
            .and_then(Value::as_u64)
            .is_some_and(|status| status >= 400)
}

impl Daemon {
    fn start(
        config: DaemonConfig,
        attach_capability: String,
        run_control: Arc<RunControl>,
        startup: Arc<StartupGate>,
    ) -> io::Result<Self> {
        // Controller (V8) and content (Servo) init independently. Sequential handshake
        // of the 400MB image exceeded the 30s socket wait and panicked wait_for_accepting
        // before bind, leaving in-flight process-group leaders reparented to PID 1.
        let controller_token = random_token()?;
        let content_token = random_token()?;
        let data_root = data_root(&config.run_id);
        let persistent_profiles = persistent_profiles_root();
        std::fs::create_dir_all(&persistent_profiles)?;
        if crate::supervisor::phase_trace_enabled() {
            if crate::supervisor::phase_trace_enabled() {
                eprintln!("web-runtime: phase spawn-controller");
            }
        }
        let controller_startup = Arc::clone(&startup);
        let controller_thread = thread::Builder::new()
            .name("web-spawn-controller".into())
            .spawn(move || {
                let mut worker = WorkerProcess::spawn(WorkerKind::Controller, controller_token)?;
                if crate::supervisor::phase_trace_enabled() {
                    if crate::supervisor::phase_trace_enabled() {
                        eprintln!("web-runtime: phase handshake-controller");
                    }
                }
                worker.handshake()?;
                controller_startup.mark_controller_ready();
                if crate::supervisor::phase_trace_enabled() {
                    if crate::supervisor::phase_trace_enabled() {
                        eprintln!("web-runtime: phase controller-ready");
                    }
                }
                Ok::<_, io::Error>(worker)
            })
            .map_err(io::Error::other)?;
        if crate::supervisor::phase_trace_enabled() {
            if crate::supervisor::phase_trace_enabled() {
                eprintln!("web-runtime: phase spawn-content");
            }
        }
        let content_thread = thread::Builder::new()
            .name("web-spawn-content".into())
            .spawn(move || {
                let mut worker = WorkerProcess::spawn_with_persistent_profiles(
                    WorkerKind::Content,
                    content_token,
                    Some(persistent_profiles),
                )?;
                if crate::supervisor::phase_trace_enabled() {
                    if crate::supervisor::phase_trace_enabled() {
                        eprintln!("web-runtime: phase handshake-content");
                    }
                }
                worker.handshake()?;
                if crate::supervisor::phase_trace_enabled() {
                    if crate::supervisor::phase_trace_enabled() {
                        eprintln!("web-runtime: phase content-ready");
                    }
                }
                Ok::<_, io::Error>(worker)
            })
            .map_err(io::Error::other)?;
        let controller = controller_thread
            .join()
            .map_err(|_| io::Error::other("controller spawn thread panicked"))??;
        let content = content_thread
            .join()
            .map_err(|_| io::Error::other("content spawn thread panicked"))??;
        if crate::supervisor::phase_trace_enabled() {
            if crate::supervisor::phase_trace_enabled() {
                eprintln!("web-runtime: phase workers-ready");
            }
        }
        run_control
            .controller_pid
            .store(controller.pid(), Ordering::Relaxed);
        run_control
            .content_pid
            .store(content.pid(), Ordering::Relaxed);
        // Accept loop and the caller also hold the gate. Dropping this clone
        // does not open the gate; `serve` does that after `start` returns.
        drop(startup);
        Ok(Self {
            socket: config.socket,
            run_id: config.run_id.clone(),
            runtime_image_id: config.runtime_image_id,
            fixture_url: config.fixture_url.unwrap_or_default(),
            search_endpoint: config.search_endpoint,
            store: {
                let store = ArtifactStore::new(data_root)?;
                store.tidy(STORED_BYTES);
                store
            },
            ever_had_session: false,
            controller,
            content,
            sessions: HashMap::new(),
            profile_locks: HashMap::new(),
            next_engine_id: AtomicU64::new(1),
            observed_refs: crate::observed_refs::RefAllocator::default(),
            asked: Instant::now(),
            serial: 0,
            last_crash: None,
            crash_receipts: Vec::new(),
            last_request: Instant::now(),
            idle_ttl: config.idle_ttl,
            exiting: false,
            attach_capability,
            run_control,
            workflow_deadline: None,
            silent_hosts: Default::default(),
            search_pause: Default::default(),
            workflow_defer_observation: false,
            content_cpu_carry_ns: 0,
            content_cpu_baseline: None,
        })
    }

    fn handle(&mut self, request: Request) -> Response {
        if request.operation != "web.workflow" {
            return self.handle_scoped(request);
        }
        let Some(deadline) = Instant::now().checked_add(Duration::from_millis(request.deadline_ms))
        else {
            return protocol_error(&request, "workflow deadline exceeds monotonic clock range");
        };
        let previous = self.workflow_deadline.replace(deadline);
        let response = self.handle_scoped(request);
        self.workflow_deadline = previous;
        response
    }

    fn handle_scoped(&mut self, request: Request) -> Response {
        self.last_request = Instant::now();
        if request.schema != SCHEMA {
            return Response::error(
                &request,
                ErrorObject::new(
                    "protocol_violation",
                    format!("unsupported schema {}", request.schema),
                    request.request_id.clone(),
                    30,
                    "send schema greppy.web-runtime.v1",
                ),
            );
        }
        if request.run_id != self.run_id {
            let mut error = ErrorObject::new(
                "session_not_owned",
                "run_id does not match this supervisor",
                request.request_id.clone(),
                32,
                "create a session under this Greppy run",
            );
            error.session_id = request.session_id.clone();
            return Response::error(&request, error);
        }
        let content_died = !self.content.is_running();
        if request.operation != "web.shutdown" {
            self.reap_idle_sessions();
            // session.close after a timed-out web.run must not spawn replacement
            // workers: handshake of the 400MB image overruns the client read timeout
            // and those process-group leaders reparent to PID 1 when Drop kills us.
            // web.doctor is image/handshake only and must not recover engines.
            if request.operation != "web.session.close"
                && request.operation != "web.doctor"
                && request.operation != "handshake"
                && request.operation != "web.workflow"
            {
                self.ensure_workers();
            }
        }
        let touches_page = request.operation.starts_with("web.")
            && request.operation != "web.status"
            && request.operation != "web.doctor"
            && request.operation != "web.session.create"
            && request.operation != "web.session.close"
            && request.operation != "web.session.list"
            && request.operation != "web.shutdown";
        // A content worker that died before this request was recovered above
        // (pages reset, session kept usable). The call that was actually in
        // flight when the worker died gets the typed worker_restarted error
        // from engine_error below; a later call must not be refused just
        // because a recovery happened earlier (web_run_deadline_is_enforced_externally).
        let _ = content_died;
        // Only the web.run handlers filled the metrics; every other operation
        // answered with zeros, so the paths an agent actually uses -- goto,
        // click, observe -- reported nothing about what they cost. Time the
        // dispatch here and fill in whatever the handler left empty.
        let dispatch_started = Instant::now();
        let content_pid_before = self.content.pid();
        let controller_pid_before = self.controller.pid();
        let content_cpu_before_ns = sample_cpu_ns(content_pid_before);
        self.content_cpu_carry_ns = 0;
        self.content_cpu_baseline = Some((content_pid_before, content_cpu_before_ns));
        let controller_cpu_before_ns = sample_cpu_ns(controller_pid_before);
        let session_id = request
            .payload
            .get("session_id")
            .and_then(|value| value.as_str())
            .map(str::to_owned)
            .or_else(|| request.session_id.clone());
        if touches_page {
            if let Some(id) = session_id.as_deref() {
                if let Some(session) = self.sessions.get_mut(id) {
                    session.begin_navigation();
                }
            }
        }
        let network_scope = session_id.as_ref().map(|session_id| {
            let page = request
                .payload
                .get("tab_id")
                .and_then(|value| value.as_str())
                .map(str::to_owned)
                .or_else(|| {
                    self.sessions
                        .get(session_id)
                        .and_then(|session| session.page_id.clone())
                });
            json!({ "session": session_id, "page": page })
        });
        // The engine keeps a running total of bytes relayed through the policy
        // proxy. Sampling it around the dispatch turns that into the traffic
        // this one operation caused; the session field it used to report was
        // never incremented, which is why a 60 MB page showed 4096 bytes.
        let bytes_before = (touches_page && self.content.is_running())
            .then(|| {
                self.engine_call_timed(
                    "session.networkBytes",
                    network_scope.clone().unwrap_or_else(|| json!({})),
                    Duration::from_secs(2),
                )
                .ok()
            })
            .flatten()
            .and_then(|value| value.get("bytes").and_then(|b| b.as_u64()));
        let limit_request = request.clone();
        let trace_started = session_id
            .as_deref()
            .and_then(|id| self.sessions.get(id))
            .and_then(|session| session.trace.as_ref())
            .map(|_| crate::playwright_trace::trace_time_ms());
        let mut response = self.dispatch_operation(request);
        if response.metrics.wall_ms == 0 {
            response.metrics.wall_ms = dispatch_started.elapsed().as_millis() as u64;
        }
        if response.metrics.peak_rss_bytes == 0 {
            response.metrics.peak_rss_bytes = sample_rss_bytes(self.content.pid());
        }
        if response.metrics.network_bytes == 0 {
            if let Some(before) = bytes_before {
                if self.content.is_running() {
                    if let Some(after) = self
                        .engine_call_timed(
                            "session.networkBytes",
                            network_scope.clone().unwrap_or_else(|| json!({})),
                            Duration::from_secs(2),
                        )
                        .ok()
                        .and_then(|value| value.get("bytes").and_then(|b| b.as_u64()))
                    {
                        response.metrics.network_bytes = after.saturating_sub(before);
                    }
                }
            }
        }
        let content_pid_after = self.content.pid();
        let controller_pid_after = self.controller.pid();
        let content_cpu_after_ns = sample_cpu_ns(content_pid_after);
        let controller_cpu_after_ns = sample_cpu_ns(controller_pid_after);
        let (content_base_pid, content_base_ns) = self
            .content_cpu_baseline
            .unwrap_or((content_pid_before, content_cpu_before_ns));
        let carried_content_ns = self.content_cpu_carry_ns;
        self.content_cpu_carry_ns = 0;
        self.content_cpu_baseline = None;
        let mut observed_content_cpu_ns = process_cpu_delta_ns(
            content_base_pid,
            content_base_ns,
            content_pid_after,
            content_cpu_after_ns,
        )
        .saturating_add(carried_content_ns);
        let mut observed_controller_cpu_ns = process_cpu_delta_ns(
            controller_pid_before,
            controller_cpu_before_ns,
            controller_pid_after,
            controller_cpu_after_ns,
        );
        if let Some(session_id) = session_id.as_deref() {
            if let Some(session) = self.sessions.get_mut(session_id) {
                (observed_content_cpu_ns, observed_controller_cpu_ns) = account_operation_cpu(
                    session,
                    &mut response,
                    (content_base_pid, content_base_ns),
                    (content_pid_after, content_cpu_after_ns),
                    (controller_pid_before, controller_cpu_before_ns),
                    (controller_pid_after, controller_cpu_after_ns),
                    carried_content_ns,
                );
            }
        }
        if response.metrics.content_cpu_ms == 0 {
            response.metrics.content_cpu_ms = observed_content_cpu_ns / 1_000_000;
        }
        if response.metrics.controller_cpu_ms == 0 {
            response.metrics.controller_cpu_ms = observed_controller_cpu_ns / 1_000_000;
        }
        // Charge this serialized operation even when it failed. The counters
        // are independent of worker PIDs, so a respawn cannot reset or
        // underflow a session's cumulative quota.
        let cpu_limit_error = session_id.as_deref().and_then(|session_id| {
            self.sessions.get_mut(session_id).and_then(|session| {
                session
                    .limits
                    .check_cpu_time(
                        Duration::from_nanos(session.navigation_content_cpu_ns),
                        session.limits.content_cpu_time,
                        "content",
                    )
                    .and_then(|_| {
                        session.limits.check_cpu_time(
                            Duration::from_nanos(session.navigation_controller_cpu_ns),
                            session.limits.controller_cpu_time,
                            "controller",
                        )
                    })
                    .err()
            })
        });
        if let Some(_message) = cpu_limit_error {
            // A CPU budget slows the next navigation. It does not replace a
            // finished read with an error, at any host size.
            if let Some(session_id) = session_id.as_deref() {
                if let Some(session) = self.sessions.get_mut(session_id) {
                    release_navigation_budget(session);
                }
            }
        }
        if !matches!(
            limit_request.operation.as_str(),
            "web.trace.start" | "web.trace.stop"
        ) {
            if let Some(session_id) = session_id.as_deref() {
                if let (Some(session), Some(started)) =
                    (self.sessions.get_mut(session_id), trace_started)
                {
                    record_trace_outcome(
                        &mut session.trace,
                        &limit_request.operation,
                        started,
                        &mut response,
                    );
                }
            }
        }
        response
    }

    fn dispatch_operation(&mut self, request: Request) -> Response {
        match request.operation.as_str() {
            "handshake" => self.handshake(&request),
            "web.status" => self.status(&request),
            "web.doctor" => self.doctor(&request),
            "web.session.create" => self.session_create(&request),
            "web.session.list" => self.session_list(&request),
            "web.session.close" => self.session_close(&request),
            "web.shutdown" => self.shutdown(&request),
            "web.run" => self.web_run(&request),
            "web.observe" => self.web_observe(&request),
            "web.screenshot" => self.web_screenshot(&request),
            "web.read" => self.web_read(&request),
            "web.search" => self.web_search(&request),
            "web.research" => self.web_research(&request),
            "web.artifacts" => self.web_artifacts(&request),
            "web.result.next" => self.web_result_next(&request),
            "web.artifact.show" => self.web_artifact_show(&request),
            "web.artifact.path" => self.web_artifact_path(&request),
            "web.trace.start" => self.web_trace_start(&request),
            "web.trace.stop" => self.web_trace_stop(&request),
            "web.goto" => self.web_goto(&request),
            "web.back" => self.web_history(&request, "page.goBack", "web.back"),
            "web.forward" => self.web_history(&request, "page.goForward", "web.forward"),
            "web.reload" => self.web_history(&request, "page.reload", "web.reload"),
            "web.evaluate" => self.web_evaluate(&request),
            "web.structured_dom" => self.web_structured_dom(&request),
            "web.wait" => self.web_wait(&request),
            "web.workflow" => self.web_workflow(&request),
            "web.tab.new" => self.web_tab(&request, "new"),
            "web.tab.list" => self.web_tab(&request, "list"),
            "web.tab.switch" => self.web_tab(&request, "switch"),
            "web.tab.close" => self.web_tab(&request, "close"),
            "web.console" => self.web_records(&request, "console"),
            "web.network" => self.web_records(&request, "network"),
            "web.events" => self.web_records(&request, "all"),
            "web.click" => self.web_locator_method(&request, "locator.click", json!({})),
            "web.inspect" => self.web_locator_method(&request, "locator.inspect", json!({
                "attrs": request.payload.get("attrs").and_then(|v| v.as_bool()).unwrap_or(false),
                "html": request.payload.get("html").and_then(|v| v.as_bool()).unwrap_or(false),
            })),
            "web.fill" => self.web_fill(&request),
            "web.type" => self.web_type(&request),
            "web.check" => self.web_locator_method(&request, "locator.check", json!({})),
            "web.uncheck" => self.web_locator_method(&request, "locator.uncheck", json!({})),
            "web.select" => self.web_select(&request),
            "web.hover" => self.web_locator_method(&request, "locator.hover", json!({})),
            "web.press" => self.web_press(&request),
            "web.scroll" => self.web_scroll(&request),
            "web.upload" => self.web_upload(&request),
            other => Response::error(
                &request,
                ErrorObject::new(
                    "unsupported_playwright_operation",
                    format!("{other} is not implemented in this runtime build"),
                    request.request_id.clone(),
                    31,
                    "use web.status, web.session.*, or web.run",
                ),
            ),
        }
    }

    fn handshake(&self, request: &Request) -> Response {
        let mut handshake = Handshake::runtime_facts();
        handshake.runtime_build_id = self.runtime_image_id.clone();
        let mut response = Response::ok(
            request,
            serde_json::json!({
                "label": "experimental web-runtime spike",
            }),
        );
        response.handshake = Some(handshake);
        response
    }

    fn doctor(&self, request: &Request) -> Response {
        let mut handshake = Handshake::runtime_facts();
        handshake.runtime_build_id = self.runtime_image_id.clone();
        let executable = std::env::current_exe()
            .ok()
            .map(|path| path.display().to_string());
        Response::ok(
            request,
            json!({
                "executable": executable,
                "protocol_version": handshake.protocol_version,
                "runtime_build_id": handshake.runtime_build_id,
                "playwright_compatibility_version": handshake.playwright_compatibility_version,
                "servo_revision": handshake.servo_revision,
                "v8_revision": handshake.v8_revision,
                "platform": handshake.platform,
                "architecture": handshake.architecture,
                "supported_capabilities": handshake.supported_capabilities,
                "compatibility_coverage_level": handshake.compatibility_coverage_level,
                "max_message_bytes": handshake.max_message_bytes,
                "max_artifact_bytes": handshake.max_artifact_bytes,
            }),
        )
    }

    fn status(&mut self, request: &Request) -> Response {
        let idle = self
            .sessions
            .values()
            .filter(|session| session.state == SessionState::Ready)
            .count();
        let busy = self
            .sessions
            .values()
            .filter(|session| session.state == SessionState::Busy)
            .count();
        let failed = self
            .sessions
            .values()
            .filter(|session| session.state == SessionState::Failed)
            .count();
        let controller_alive = self.controller.is_running();
        let content_alive = self.content.is_running();
        Response::ok(
            request,
            serde_json::json!({
                "label": "experimental web-runtime spike",
                "runtime_version": "0.1.0",
                "runtime_build_id": self.runtime_image_id.clone(),
                "playwright_compatibility_version": "1.62.1",
                "compatibility_coverage_level": "unverified",
                "process_health": {
                    "controller_alive": controller_alive,
                    "content_alive": content_alive,
                    "healthy": controller_alive && content_alive,
                },
                "sessions": self.sessions.len(),
                "session_counts": {
                    "total": self.sessions.len(),
                    "idle": idle,
                    "active": busy,
                    "failed": failed,
                },
                "ready": idle,
                "busy": busy,
                "failed": failed,
                "workers": 2,
                "controller_alive": controller_alive,
                "content_alive": content_alive,
                "resource_totals": {
                    "sessions": self.sessions.len(),
                    "workers": 2,
                    "crash_receipts": self.crash_receipts.len(),
                },
                "last_crash": self.last_crash.clone(),
                "crash_receipts": self.crash_receipts.clone(),
                "unsupported_capability_count": 500,
                "conformance_receipt_id": "contracts/web-runtime/receipts/oracle-setcontent.json",
                "engines_linked_into_greppy_parent": false,
                "signed_distributable": false,
                "oracle_receipt": "contracts/web-runtime/receipts/oracle-setcontent.json",
                "oracle_receipts": [
                    "contracts/web-runtime/receipts/oracle-setcontent.json",
                    "contracts/web-runtime/receipts/oracle-dialog.json",
                    "contracts/web-runtime/receipts/oracle-fill.json",
                    "contracts/web-runtime/receipts/oracle-console.json",
                    "contracts/web-runtime/receipts/oracle-content.json"
                ],
                "inventory_entries": 1354,
                "discarded_engine_results": self.run_control.discarded_engine_results.load(Ordering::Relaxed),
                "compatibility_coverage_level_note": "schema implemented is not Chromium oracle behavior; oracle receipts are scoped cases only",
            }),
        )
    }

    fn session_create(&mut self, request: &Request) -> Response {
        let profile = request
            .payload
            .get("profile")
            .and_then(|v| v.as_str())
            .unwrap_or("research");
        if profile != "research" && profile != "project" {
            return Response::error(
                request,
                ErrorObject::new(
                    "protocol_violation",
                    "profile must be research or project",
                    request.request_id.clone(),
                    30,
                    "pass --profile research|project",
                ),
            );
        }
        let parsed = NetworkProfile::parse(profile).expect("validated");
        let id = new_session_id();
        let mut session = Session::new(&id, &self.run_id, parsed);
        session.owner = request_agent_id(request);
        if let Some(limits) = request.payload.get("limits") {
            session.limits.apply_payload(limits);
        }
        if session.transition(SessionState::Ready).is_err() {
            return Response::error(
                request,
                ErrorObject::new(
                    "engine_error",
                    "failed to create session",
                    request.request_id.clone(),
                    38,
                    "retry web.session.create",
                ),
            );
        }
        let profile_lock = match request
            .payload
            .get("persistent_profile")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(name) => match self.acquire_persistent_profile(name) {
                Ok(lock) => {
                    session.persistent_profile = Some(name.to_owned());
                    Some(lock)
                }
                Err(error) => {
                    let code = if error.contains("held by live") {
                        "profile_in_use"
                    } else {
                        "protocol_violation"
                    };
                    let exit = if code == "profile_in_use" { 38 } else { 30 };
                    return Response::error(
                        request,
                        ErrorObject::new(
                            code,
                            error,
                            request.request_id.clone(),
                            exit,
                            "close the other session that owns this persistent profile",
                        ),
                    );
                }
            },
            None => None,
        };
        self.sessions.insert(id.clone(), session);
        if let Some(lock) = profile_lock {
            self.profile_locks.insert(id.clone(), lock);
        }
        self.ever_had_session = true;
        self.run_control
            .publish_sessions(snapshot_session_rows(&self.sessions, &self.run_control));
        self.journal(
            &id,
            &request.request_id,
            "session.ready",
            json!({ "profile": profile }),
        );
        if let Some(created) = self.sessions.get(&id) {
            self.persist_session_snapshot(created, json!({ "event": "session.ready" }));
        }
        Response::ok(
            request,
            json!({
                "session_id": id,
                "profile": profile,
                "state": "ready",
            }),
        )
    }

    fn session_list(&self, request: &Request) -> Response {
        let mut sessions = snapshot_session_rows(&self.sessions, &self.run_control);
        if let Some(agent) = request_agent_id(request) {
            sessions.retain(|row| {
                row.get("owner").and_then(|value| value.as_str()) == Some(agent.as_str())
            });
        }
        self.run_control
            .publish_sessions(snapshot_session_rows(&self.sessions, &self.run_control));
        Response::ok(request, serde_json::json!({ "sessions": sessions }))
    }

    fn acquire_persistent_profile(
        &self,
        name: &str,
    ) -> Result<crate::profile_lock::ProfileLock, String> {
        if name.is_empty()
            || name.len() > 64
            || !name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        {
            return Err(
                "persistent_profile must be a short [A-Za-z0-9_-] name under the configured profile store".into(),
            );
        }
        crate::profile_lock::ProfileLock::acquire_named(
            &persistent_profiles_root(),
            &persistent_profile_locks_root(),
            name,
        )
        .map_err(|error| error.to_string())
    }
    fn shutdown(&mut self, request: &Request) -> Response {
        if crate::supervisor::phase_trace_enabled() {
            if crate::supervisor::phase_trace_enabled() {
                eprintln!("web-runtime: phase shutdown-begin");
            }
        }
        self.exiting = true;
        self.sessions.clear();
        if crate::supervisor::phase_trace_enabled() {
            if crate::supervisor::phase_trace_enabled() {
                eprintln!("web-runtime: phase shutdown-controller-eof");
            }
        }
        self.controller.shutdown_or_kill();
        if crate::supervisor::phase_trace_enabled() {
            if crate::supervisor::phase_trace_enabled() {
                eprintln!("web-runtime: phase shutdown-content-reap");
            }
        }
        self.content.shutdown_or_kill();
        self.profile_locks.clear();
        if crate::supervisor::phase_trace_enabled() {
            if crate::supervisor::phase_trace_enabled() {
                eprintln!("web-runtime: phase shutdown-accept-break");
            }
        }
        self.journal(
            "runtime",
            &request.request_id,
            "runtime.shutdown",
            json!({}),
        );
        // Leave no socket behind (finding 040): an orphaned path made the
        // next start fail with a silent spawn cooldown. The sibling .attach
        // token is only meaningful for this runtime, so it goes too.
        remove_runtime_socket_files(&self.socket);
        Response::ok(request, json!({ "shutdown": true }))
    }

    fn drain_late_engine_results(&mut self, session_id: &str, operation_id: &str) {
        let late = self
            .run_control
            .late_engine_result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let Some(late) = late else {
            return;
        };
        if late.session_id != session_id || late.target_request_id != operation_id {
            return;
        }
        self.journal(
            session_id,
            operation_id,
            "late.engine_result",
            json!({
                "discarded": true,
                "kind": "EngineResult",
                "engine_request_id": late.engine_request_id,
                "ok": late.ok,
                "session_id": late.session_id,
                "target_request_id": late.target_request_id,
            }),
        );
    }

    fn session_close(&mut self, request: &Request) -> Response {
        let Some(session_id) = request
            .payload
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .or_else(|| request.session_id.clone())
        else {
            return Response::error(
                request,
                ErrorObject::new(
                    "protocol_violation",
                    "session_id is required",
                    request.request_id.clone(),
                    30,
                    "pass the session id",
                ),
            );
        };
        if let Some(owner) = self
            .sessions
            .get(&session_id)
            .and_then(|session| session.owner.clone())
        {
            let steal = request
                .payload
                .get("steal")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            if request_agent_id(request).as_ref() != Some(&owner) && !steal {
                return Response::error(
                    request,
                    ErrorObject::new(
                        "policy_denied",
                        "session is leased to another agent",
                        request.request_id.clone(),
                        36,
                        "pass steal=true to take the lease",
                    ),
                );
            }
        }
        match self.sessions.remove(&session_id) {
            Some(mut session) => {
                let ephemeral = session.persistent_profile.is_none();
                let profile_lock = self.profile_locks.remove(&session_id);
                let _ = session.transition(SessionState::Closing);
                let close_failed = self.close_session_objects(&session);
                if close_failed {
                    self.content.shutdown_or_kill();
                }
                let _ = session.transition(SessionState::Closed);
                self.run_control
                    .publish_sessions(snapshot_session_rows(&self.sessions, &self.run_control));
                self.journal(
                    &session_id,
                    &request.request_id,
                    "session.closed",
                    json!({}),
                );
                if ephemeral {
                    self.remove_ephemeral_session_dir(&session_id);
                }
                drop(profile_lock);
                Response::ok(
                    request,
                    serde_json::json!({ "session_id": session_id, "state": "closed" }),
                )
            }
            None => {
                let mut error = ErrorObject::new(
                    "session_not_found",
                    format!("session {session_id} was not found"),
                    request.request_id.clone(),
                    32,
                    "create a session first",
                );
                error.session_id = Some(session_id);
                Response::error(request, error)
            }
        }
    }

    fn close_session_objects(&mut self, session: &Session) -> bool {
        if !self.content.is_running() { return false; }
        // Unknown creation outcomes cannot be orphaned: the existing failed-
        // close fallback retires Content after attempting every known owner.
        let mut failed = session.pending_pages != 0 || session.pending_contexts != 0;
        // CLI pages are also in the live-object ledger. Close their union once:
        // closing each inventory separately makes the second close fail and
        // incorrectly retires the worker shared with unrelated sessions.
        let mut pages: std::collections::BTreeSet<_> = session.objects.pages_to_close().into_iter().collect();
        pages.extend(session.tabs.iter().cloned());
        pages.extend(session.page_id.iter().cloned());
        let mut contexts: std::collections::BTreeSet<_> = session.objects.contexts_to_close().into_iter().collect();
        contexts.extend(session.engine_context_id.iter().cloned());
        for page in pages {
            failed |= self.engine_call("session.closePage", json!({"page": page})).is_err();
        }
        for context in contexts {
            failed |= self.engine_call("context.close", json!({"context": context})).is_err();
        }
        for browser in session.objects.browsers_to_close() {
            failed |= self.engine_call("browser.close", json!({"browser": browser})).is_err();
        }
        failed
    }

    fn web_run(&mut self, request: &Request) -> Response {
        let session_id = request
            .payload
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .or_else(|| request.session_id.clone());
        let Some(session_id) = session_id else {
            return Response::error(
                request,
                ErrorObject::new(
                    "protocol_violation",
                    "web.run requires session_id",
                    request.request_id.clone(),
                    30,
                    "create a session and pass --session",
                ),
            );
        };
        if !self.sessions.contains_key(&session_id) {
            let mut error = ErrorObject::new(
                "session_not_found",
                format!("session {session_id} was not found"),
                request.request_id.clone(),
                32,
                "create a session first",
            );
            error.session_id = Some(session_id);
            return Response::error(request, error);
        }
        if !self.controller.is_running() {
            if let Err(error) = self.recover_controller("controller worker exited before web.run") {
                return engine_error(request, error, 33);
            }
        }
        if !self.content.is_running() {
            if let Err(error) = self.recover_content("content worker exited before web.run") {
                return engine_error(request, error, 33);
            }
        }
        let profile = self
            .sessions
            .get(&session_id)
            .map(|session| session.profile)
            .unwrap_or(NetworkProfile::Research);
        let started = Instant::now();
        let run_budget = Duration::from_millis(request.deadline_ms.max(1_000));
        let run_deadline = started + run_budget;
        if crate::supervisor::phase_trace_enabled() {
            eprintln!(
                "web-runtime: phase run-wait point=set-profile worker=content deadline_ms={}",
                run_budget.as_millis()
            );
        }
        if let Err(error) = self.engine_call_timed(
            "session.setProfile",
            json!({ "profile": profile.as_str(), "record_memory_bytes": self.record_memory_limit(&session_id), "__download_session": session_id.clone(), "max_download_bytes": self.download_byte_limit(&session_id) }),
            run_deadline.saturating_duration_since(Instant::now()),
        ) {
            self.finish_session(&session_id);
            if error.contains("timed out") {
                let mut object = ErrorObject::new(
                    "timeout",
                    redact_secrets(&error),
                    request.request_id.clone(),
                    35,
                    "retry with a longer deadline or a smaller script",
                );
                object.session_id = Some(session_id);
                return Response::error(request, object);
            }
            return engine_error(request, error, 34);
        }
        let bind_session_page = request
            .payload
            .get("bind_session_page")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let bound_page = if bind_session_page {
            match self
                .sessions
                .get(&session_id)
                .and_then(|session| session.page_id.clone())
            {
                Some(page) => Some(page),
                None => {
                    if let Some(session) = self.sessions.get(&session_id) {
                        if let Err(message) =
                            session.limits.check_pages(session.pages.saturating_add(1))
                        {
                            return limit_error(request, message);
                        }
                    }
                    let storage_key = self
                        .sessions
                        .get(&session_id)
                        .and_then(|session| session.persistent_profile.as_ref())
                        .map(|name| format!("persistent-{name}"))
                        .unwrap_or_else(|| format!("ephemeral-{session_id}"));
                    match self.engine_call(
                        "session.ensurePage",
                        json!({ "session": session_id, "storage_key": storage_key }),
                    ) {
                        Ok(result) => {
                            let Some(page) = result
                                .get("page")
                                .and_then(|value| value.as_str())
                                .map(str::to_owned)
                            else {
                                return engine_error(request, "session has no page", 34);
                            };
                            if let Some(session) = self.sessions.get_mut(&session_id) {
                                session.page_id = Some(page.clone());
                                session.engine_context_id = result
                                    .get("context")
                                    .and_then(|value| value.as_str())
                                    .map(str::to_owned);
                                crate::object_usage::note_default_page(session);
                            }
                            Some(page)
                        }
                        Err(error) => return engine_error(request, error, 34),
                    }
                }
            }
        } else {
            None
        };
        if let Some(page) = bound_page.as_deref() {
            if let Err(error) = self.engine_call_timed(
                "session.setProfile",
                json!({ "page": page, "profile": profile.as_str(), "record_memory_bytes": self.record_memory_limit(&session_id), "__download_session": session_id.clone(), "max_download_bytes": self.download_byte_limit(&session_id) }),
                run_deadline.saturating_duration_since(Instant::now()),
            ) {
                self.finish_session(&session_id);
                if error.contains("timed out") {
                    let mut object = ErrorObject::new(
                        "timeout",
                        redact_secrets(&error),
                        request.request_id.clone(),
                        35,
                        "retry with a longer deadline or a smaller script",
                    );
                    object.session_id = Some(session_id);
                    return Response::error(request, object);
                }
                return engine_error(request, error, 34);
            }
        }
        if let Some(session) = self.sessions.get_mut(&session_id) {
            if let Err(message) = session
                .limits
                .check_cpu_time(
                    Duration::from_nanos(session.navigation_content_cpu_ns),
                    session.limits.content_cpu_time,
                    "content",
                )
                .and_then(|_| {
                    session.limits.check_cpu_time(
                        Duration::from_nanos(session.navigation_controller_cpu_ns),
                        session.limits.controller_cpu_time,
                        "controller",
                    )
                })
            {
                release_navigation_budget(session);
                return limit_error(request, message);
            }
            if let Err(message) = session.begin_operation(&request.request_id) {
                return Response::error(
                    request,
                    ErrorObject::new(
                        "engine_error",
                        message,
                        request.request_id.clone(),
                        38,
                        "wait for the session to become ready",
                    ),
                );
            }
        }
        let control = Arc::clone(&self.run_control);
        let _operation_lease = match control.operation.begin(&session_id, &request.request_id) {
            Ok(lease) => lease,
            Err(error) => {
                self.finish_session(&session_id);
                return engine_error(request, error, 38);
            }
        };
        self.run_control
            .controller_pid
            .store(self.controller.pid(), Ordering::Relaxed);
        self.run_control
            .content_pid
            .store(self.content.pid(), Ordering::Relaxed);
        self.run_control
            .publish_sessions(snapshot_session_rows(&self.sessions, &self.run_control));
        self.journal(
            &session_id,
            &request.request_id,
            "run.started",
            json!({ "operation": "web.run" }),
        );
        let source = request
            .payload
            .get("script_text")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let file = request
            .payload
            .get("script_file")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        if !self.controller.is_running() {
            if let Err(error) = self.recover_controller("controller worker exited") {
                self.finish_session(&session_id);
                return engine_error(request, error, 33);
            }
        }
        let Some(controller_root) = self.controller.temp_dir().map(Path::to_path_buf) else {
            self.finish_session(&session_id);
            return engine_error(
                request,
                "controller has no isolated script staging root",
                33,
            );
        };
        let (specifier, mut source) = match (file, source) {
            (Some(path), maybe_text) => {
                let text = match maybe_text {
                    Some(text) => text,
                    None => match std::fs::read_to_string(&path) {
                        Ok(text) => text,
                        Err(error) => {
                            self.finish_session(&session_id);
                            return Response::error(
                                request,
                                ErrorObject::new(
                                    "protocol_violation",
                                    format!("cannot read script file: {error}"),
                                    request.request_id.clone(),
                                    30,
                                    "pass a readable --script-file",
                                ),
                            );
                        }
                    },
                };
                match stage_script_for_controller(
                    &controller_root,
                    &path,
                    &self.run_id,
                    &session_id,
                    &request.request_id,
                ) {
                    Ok(staged) => (staged, text),
                    Err(error) => {
                        self.finish_session(&session_id);
                        return Response::error(
                            request,
                            ErrorObject::new(
                                "protocol_violation",
                                error,
                                request.request_id.clone(),
                                30,
                                "pass a readable --script-file inside a bounded script root",
                            ),
                        );
                    }
                }
            }
            (None, Some(text)) => ("greppy:stdin".to_owned(), text),
            (None, None) => {
                self.finish_session(&session_id);
                return Response::error(
                    request,
                    ErrorObject::new(
                        "protocol_violation",
                        "web.run requires script_text or script_file",
                        request.request_id.clone(),
                        30,
                        "use --script-file or --script-stdin",
                    ),
                );
            }
        };
        if let Some(page) = bound_page.as_deref() {
            let page = serde_json::to_string(&page)
                .expect("a runtime page id is always JSON serializable");
            source = format!(
                "import {{ greppyAttachPage }} from \"playwright\";\n\
                 const {{ browser, context, page }} = await greppyAttachPage({page});\n\
                 {source}"
            );
        }
        let _stage_guard = if specifier != "greppy:stdin" {
            Some(ScriptStageGuard {
                controller_root,
                run_id: self.run_id.clone(),
                session_id: session_id.clone(),
                request_id: request.request_id.clone(),
            })
        } else {
            None
        };
        let content_pid = self.content.pid();
        let controller_pid = self.controller.pid();
        let content_cpu_baseline_ns = sample_cpu_ns(content_pid);
        let controller_cpu_baseline_ns = sample_cpu_ns(controller_pid);
        let operation_id = request.request_id.clone();
        let remaining = run_deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        if crate::supervisor::phase_trace_enabled() {
            eprintln!(
                "web-runtime: phase run-wait point=send-script worker=controller remaining_ms={}",
                remaining.as_millis()
            );
        }
        let outcome = {
            let controller = &mut self.controller;
            let content = &mut self.content;
            let sessions = &mut self.sessions;
            let session_key = session_id.clone();
            if let Err(error) = controller.send_timeout(
                &crate::protocol::Message::run_script(
                    specifier.clone(),
                    source,
                    self.fixture_url.clone(),
                ),
                remaining,
            ) {
                Err(error)
            } else {
                if crate::supervisor::phase_trace_enabled() {
                    eprintln!(
                        "web-runtime: phase run-wait point=script-complete remaining_ms={}",
                        remaining.as_millis()
                    );
                }
                crate::supervisor::route_until_script_complete_gated(
                    controller,
                    content,
                    remaining,
                    SessionEngineGate {
                        sessions,
                        session_id: session_key,
                        content_pid,
                        controller_pid,
                        content_cpu_baseline_ns,
                        controller_cpu_baseline_ns,
                        operation_id: operation_id.clone(),
                        control: Arc::clone(&control),
                    },
                )
            }
        };
        let (network_bytes, peak_rss) = self
            .sessions
            .get(&session_id)
            .map(|session| (session.network_bytes, session.peak_rss_bytes))
            .unwrap_or((0, 0));
        // Prefer the proxy's real relay counter over the session's fixed
        // 4096-per-navigation accounting stub. Skip the ask when the run
        // timed out or was cancelled: the content worker is hung or about to
        // be killed, and even the short bound below would stall the reply.
        let run_settled = match &outcome {
            Ok(_) => true,
            Err(error) => {
                let message = error.to_string();
                error.kind() != io::ErrorKind::TimedOut
                    && !message.contains("timed out")
                    && !message.contains("cancelled")
            }
        };
        let network_bytes = if run_settled {
            self.engine_call_timed("session.networkBytes", json!({}), Duration::from_secs(2))
                .ok()
                .and_then(|value| value.get("bytes").and_then(|b| b.as_u64()))
                .unwrap_or(network_bytes)
        } else {
            network_bytes
        };
        let run_event = match &outcome {
            Ok(_) => "run.completed",
            Err(error)
                if error.kind() == io::ErrorKind::TimedOut
                    || error.to_string().contains("timed out") =>
            {
                "run.timeout"
            }
            Err(error) if error.to_string().contains("cancelled") => "run.cancelled",
            Err(_) => "run.failed",
        };
        self.journal(&session_id, &request.request_id, run_event, json!({}));
        if let Some(root) = self.controller.temp_dir() {
            remove_script_stage(root, &self.run_id, &session_id, Some(&request.request_id));
        }
        let had_inflight_engine = self
            .sessions
            .get(&session_id)
            .and_then(|session| session.inflight_engine_request_id);
        self.finish_session(&session_id);
        match outcome {
            Ok(result) => {
                let stdout = result
                    .get("stdout")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let stored = self.store_trace_archives(request, &session_id, &result);
                let trace_artifacts = stored.artifacts;
                let trace_exports = stored.exports;
                let trace_warning = stored.warning;
                let mut response = Response::ok(
                    request,
                    serde_json::json!({
                        "session_id": session_id,
                        "completed": true,
                        "stdout": stdout,
                        "trace_exports": trace_exports,
                    }),
                );
                response.artifacts = trace_artifacts;
                append_optional_warning(&mut response, trace_warning.as_deref());
                response.metrics.wall_ms = started.elapsed().as_millis() as u64;
                response.metrics.network_bytes = network_bytes;
                response.metrics.peak_rss_bytes = peak_rss.max(sample_rss_bytes(content_pid));
                response.metrics.content_cpu_ms =
                    cpu_ms_since(content_pid, content_cpu_baseline_ns);
                response.metrics.controller_cpu_ms =
                    cpu_ms_since(controller_pid, controller_cpu_baseline_ns);
                response
            }
            Err(error) => {
                let failure_trace_storage = error
                    .get_ref()
                    .and_then(|source| source.downcast_ref::<crate::supervisor::ScriptFailure>())
                    .map(|failure| self.store_trace_archives(request, &session_id, &failure.result))
                    .unwrap_or_else(StoredTraceArchives::empty);
                let failure_trace_artifacts = failure_trace_storage.artifacts;
                let failure_trace_warning = failure_trace_storage.warning;
                let message = error.to_string();
                if message.contains("cancelled") {
                    // The script is settled before draining/replacing its workers.
                    drop(_operation_lease);
                    self.drain_late_engine_results(&session_id, &operation_id);
                    if had_inflight_engine.is_some() {
                        match self.respawn_content_after_cancel("cancelled content isolate") {
                            Ok((pid_before, pid_after, generation)) => {
                                self.journal(
                                    &session_id,
                                    &operation_id,
                                    "worker.respawn",
                                    json!({
                                        "worker": "content",
                                        "pid_before": pid_before,
                                        "pid_after": pid_after,
                                        "generation": generation,
                                    }),
                                );
                            }
                            Err(error) => {
                                let mut object = ErrorObject::new(
                                    "worker_unavailable",
                                    error,
                                    request.request_id.clone(),
                                    38,
                                    "retry greppy web run",
                                );
                                object.session_id = Some(session_id.clone());
                                let mut response = Response::error(request, object);
                                response.artifacts = failure_trace_artifacts;
                                append_optional_warning(
                                    &mut response,
                                    failure_trace_warning.as_deref(),
                                );
                                return response;
                            }
                        }
                    }
                    let controller_pid_before = self.controller.pid();
                    if let Err(error) = self.recover_controller("cancelled controller isolate") {
                        let mut object = ErrorObject::new(
                            "worker_unavailable",
                            error,
                            request.request_id.clone(),
                            38,
                            "retry greppy web run",
                        );
                        object.session_id = Some(session_id.clone());
                        let mut response = Response::error(request, object);
                        response.artifacts = failure_trace_artifacts;
                        append_optional_warning(&mut response, failure_trace_warning.as_deref());
                        return response;
                    }
                    self.journal(
                        &session_id,
                        &operation_id,
                        "worker.respawn",
                        json!({
                            "worker": "controller",
                            "pid_before": controller_pid_before,
                            "pid_after": self.controller.pid(),
                            "generation": self
                                .run_control
                                .controller_generation
                                .load(Ordering::Relaxed),
                        }),
                    );
                    self.run_control
                        .publish_sessions(snapshot_session_rows(&self.sessions, &self.run_control));
                    let mut object = ErrorObject::new(
                        "cancelled",
                        "web.run was cancelled",
                        request.request_id.clone(),
                        35,
                        "retry the script or send a new web.run",
                    );
                    object.session_id = Some(session_id.clone());
                    let mut response = Response::error(request, object);
                    response.artifacts = failure_trace_artifacts;
                    append_optional_warning(&mut response, failure_trace_warning.as_deref());
                    return response;
                }
                if error.kind() == io::ErrorKind::TimedOut || message.contains("timed out") {
                    let content_cpu_ms = cpu_ms_since(content_pid, content_cpu_baseline_ns);
                    let controller_cpu_ms =
                        cpu_ms_since(controller_pid, controller_cpu_baseline_ns);
                    self.controller.kill_tree_now();
                    self.content.kill_tree_now();
                    // Do not recover here. Spawn+handshake of replacement workers can
                    // exceed the client unix read slack; Drop then SIGKILLs the supervisor
                    // while those process-group leaders reparent to PID 1.
                    let mut object = ErrorObject::new(
                        "timeout",
                        redact_secrets(&message),
                        request.request_id.clone(),
                        35,
                        "retry with a longer deadline or a smaller script",
                    );
                    object.session_id = Some(session_id.clone());
                    let mut response = Response::error(request, object);
                    response.artifacts = failure_trace_artifacts;
                    append_optional_warning(&mut response, failure_trace_warning.as_deref());
                    let timeout_manifest = format!(
                        "{{\"partial\":true,\"reason\":\"timeout\",\"session_id\":\"{session_id}\"}}"
                    );
                    if let Ok(manifest) = self.store_bytes(
                        request,
                        &session_id,
                        timeout_manifest.as_bytes(),
                        "application/json",
                        "web.run.timeout",
                        false,
                    ) {
                        if let Ok(value) = serde_json::to_value(&manifest) {
                            response.artifacts.push(value);
                        }
                    }
                    response.metrics.wall_ms = started.elapsed().as_millis() as u64;
                    response.metrics.network_bytes = network_bytes;
                    response.metrics.peak_rss_bytes = peak_rss;
                    response.metrics.content_cpu_ms = content_cpu_ms;
                    response.metrics.controller_cpu_ms = controller_cpu_ms;
                    return response;
                }
                if let Some(limit) = message.strip_prefix("resource_limit: ") {
                    let mut response = limit_error(request, limit);
                    response.artifacts = failure_trace_artifacts;
                    append_optional_warning(&mut response, failure_trace_warning.as_deref());
                    if let Some(error) = response.error.as_mut() {
                        error.session_id = Some(session_id);
                    }
                    response.metrics.wall_ms = started.elapsed().as_millis() as u64;
                    response.metrics.network_bytes = network_bytes;
                    response.metrics.peak_rss_bytes = peak_rss;
                    response.metrics.content_cpu_ms =
                        cpu_ms_since(content_pid, content_cpu_baseline_ns);
                    response.metrics.controller_cpu_ms =
                        cpu_ms_since(controller_pid, controller_cpu_baseline_ns);
                    return response;
                }
                let safe: String = redact_secrets(&message).chars().take(512).collect();
                let mut object = ErrorObject::new(
                    "controller_exception",
                    safe,
                    request.request_id.clone(),
                    33,
                    "inspect the controller script and retry",
                );
                object.session_id = Some(session_id);
                // A script that throws is still a script that ran. Without
                // these the only path a harness can read a result on reports
                // zero CPU and zero bytes, which is how `content_cpu_ms: 0`
                // came to look like a broken counter rather than a missing
                // assignment.
                let mut response = Response::error(request, object);
                response.artifacts = failure_trace_artifacts;
                append_optional_warning(&mut response, failure_trace_warning.as_deref());
                response.metrics.wall_ms = started.elapsed().as_millis() as u64;
                response.metrics.network_bytes = network_bytes;
                response.metrics.peak_rss_bytes = peak_rss.max(sample_rss_bytes(content_pid));
                response.metrics.content_cpu_ms =
                    cpu_ms_since(content_pid, content_cpu_baseline_ns);
                response.metrics.controller_cpu_ms =
                    cpu_ms_since(controller_pid, controller_cpu_baseline_ns);
                response
            }
        }
    }

    fn finish_session(&mut self, session_id: &str) {
        if let Some(session) = self.sessions.get_mut(session_id) {
            let _ = session.transition(SessionState::Ready);
        }
    }

    /// Observe without beginning/finishing another operation. Action callers
    /// use this while their original operation is still Busy.
    fn observe_page(&mut self, session_id: &str, page: &str) -> Result<serde_json::Value, String> {
        self.observe_page_bounded(session_id, page, Duration::from_secs(60), true)
    }

    fn observe_page_bounded(
        &mut self,
        session_id: &str,
        page: &str,
        budget: Duration,
        recover_worker: bool,
    ) -> Result<serde_json::Value, String> {
        self.observe_page_scoped(session_id, page, budget, recover_worker, None, false)
    }

    fn observe_page_scoped(
        &mut self,
        session_id: &str,
        page: &str,
        budget: Duration,
        recover_worker: bool,
        query: Option<&str>,
        include_html: bool,
    ) -> Result<serde_json::Value, String> {
        let session = self
            .sessions
            .get_mut(session_id)
            .ok_or("observation session no longer exists")?;
        let elapsed = session.started.elapsed();
        session.limits.check_wall_time(elapsed)?;
        let content_cpu = Duration::from_nanos(session.navigation_content_cpu_ns);
        session.limits.check_cpu_time(content_cpu, session.limits.content_cpu_time, "content")?;
        let timeout = session.limits.operation_budget(elapsed, budget);
        if timeout.is_zero() {
            return Err("observation has no remaining request/session budget".into());
        }
        let range = self.observed_refs.reserve().map_err(str::to_owned)?;
        let proposed = format!(
            "gref-{}-{}",
            std::process::id(),
            self.next_engine_id.fetch_add(1, Ordering::Relaxed)
        );
        // Keep the last confirmed scope on observation failure. Otherwise a
        // transient page error would strand the worker's still-live registry
        // and make every subsequent observation reject its document token.
        let previous = self
            .sessions
            .get(session_id)
            .and_then(|session| session.locator_snapshots.get(page))
            .cloned();
        let mut tree = self.engine_call_timed_with_recovery(
            "page.observe",
            json!({
                "page": page, "snapshot": proposed,
                "expected_snapshot": previous.as_ref().map(|snapshot| snapshot.token.as_str()),
                "ref_first": range.first, "ref_last": range.last,
                "query": query, "include_html": include_html,
            }),
            timeout,
            recover_worker,
        )?;
        let object = tree
            .as_object_mut()
            .ok_or("observe returned no page object")?;
        let token = object
            .remove("ref_snapshot")
            .and_then(|value| value.as_str().map(str::to_owned))
            .ok_or("observe returned no document scope")?;
        // The worker can retain an unchanged document's token, but page data
        // must never invent a CSS selector scope or another tab's token.
        let retained = previous.as_ref().filter(|previous| previous.token == token);
        if token != proposed && retained.is_none() {
            return Err("observe returned an unrecognized document scope".into());
        }
        let actionables = object
            .get("actionables")
            .and_then(|value| value.as_array())
            .ok_or("observe returned no actionable list")?;
        if actionables.len() > crate::observed_refs::OBSERVED_REF_LIMIT as usize {
            return Err("observe exceeded the actionable limit".into());
        }
        for actionable in actionables {
            let reference = actionable
                .get("ref")
                .and_then(|value| value.as_str())
                .and_then(|value| value.strip_prefix('@'))
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or("observe returned an invalid reference")?;
            if !range.contains(reference)
                && !retained
                    .is_some_and(|previous| reference > 0 && reference <= previous.ref_ceiling)
            {
                return Err("observe returned an unallocated reference".into());
            }
        }
        if let Some(url) = object.get("url").and_then(|value| value.as_str()) {
            let redacted = redact_secrets(url);
            object.insert("url".into(), json!(redacted));
        }
        object.insert(
            "untrusted_content_boundary".into(),
            json!("UNTRUSTED_PAGE_CONTENT"),
        );
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.shown = Some((Instant::now(), self.serial));
            session.ref_pages.insert(range.last, page.to_owned());
            while session.ref_pages.len() > REMEMBERED_REF_RANGES {
                session.ref_pages.pop_first();
            }
            session.locator_snapshots.insert(
                page.to_owned(),
                LocatorSnapshot {
                    token,
                    page_id: page.to_owned(),
                    ref_ceiling: range.last,
                    address: without_fragment(&tree["url"]),
                    dialog: crate::consent::dialog_mark(&tree),
                },
            );
        }
        Ok(tree)
    }

    fn finish_action_with_page_state(
        &mut self,
        request: &Request,
        session_id: &str,
        page: &str,
        mut result: serde_json::Value,
    ) -> Response {
        // Filling a field starts no request of its own most of the time.
        let start = match request.operation.as_str() {
            "web.fill" | "web.type" | "web.clear" | "web.scroll" | "web.hover" => 0,
            _ => FIRST_REQUEST_MS,
        };
        let busy = match request.operation.as_str() {
            "web.goto" | "web.reload" | "web.back" | "web.forward" => LOADED_BUSY_MS,
            _ if start > 0 => ACTED_BUSY_MS,
            _ => 0,
        };
        self.settle_busy(page, start, SETTLE_MS, busy);
        // Consume only a terminal failure produced by this action's native
        // navigation. This check must run even when a workflow defers the
        // full page observation until a later step.
        let terminal_failure = result
            .get("navigation_epoch")
            .and_then(serde_json::Value::as_u64)
            .and_then(|navigation_epoch| {
                match self.engine_call(
                    "page.take_navigation_failure",
                    json!({ "page": page, "navigation_epoch": navigation_epoch }),
                ) {
                    Ok(value) => value
                        .get("failure")
                        .cloned()
                        .filter(|value| !value.is_null())
                        .map(|failure| {
                            let request_id = failure
                                .get("requestId")
                                .and_then(|value| value.as_str())
                                .unwrap_or("unknown");
                            let url = failure
                                .get("url")
                                .and_then(|value| value.as_str())
                                .unwrap_or("unknown");
                            let error = failure
                                .get("errorText")
                                .and_then(|value| value.as_str())
                                .unwrap_or("transport failure");
                            let kind = failure
                                .get("kind")
                                .and_then(|value| value.as_str())
                                .unwrap_or("transport");
                            let detail = format!(
                                "navigation failed: {error} (kind={kind}, request_id={request_id}, url={url})"
                            );
                            if kind == "policy_denied" {
                                format!("policy_denied: {detail}")
                            } else {
                                detail
                            }
                        }),
                    Err(error) => Some(format!("navigation failure check failed: {error}")),
                }
            });
        if let Some(object) = result.as_object_mut() {
            object.remove("navigation_epoch");
        }
        let acted = matches!(request.operation.as_str(), "web.click" | "web.press" | "web.tap");
        let opened = if acted && terminal_failure.is_none() {
            self.adopt_opened_tab(session_id, page)
        } else {
            None
        };
        if let Some(notice) = opened.as_ref().and_then(|opened| opened.as_ref().err()) {
            result["new_tab"] = json!(notice);
        }
        let adopted = opened.and_then(Result::ok);
        if adopted.is_some() {
            result["new_tab"] = json!(format!("this link opened a new tab; {page} is still open"));
        }
        let page = adopted.as_deref().unwrap_or(page);
        let is_observed = !self.workflow_defer_observation && terminal_failure.is_none();
        let before = self
            .sessions
            .get(session_id)
            .and_then(|session| session.locator_snapshots.get(page))
            .map(|snapshot| (snapshot.address.clone(), snapshot.dialog.clone()))
            .unwrap_or_default();
        let goes = matches!(
            request.operation.as_str(),
            "web.goto" | "web.back" | "web.forward" | "web.reload"
        );
        let observation = is_observed.then(|| -> Result<Value, String> {
            let mut state = self
                .observe_page(session_id, page)
                .map(|state| self.observe_past_waiting(session_id, page, state))?;
            if goes {
                state = self.observe_past_nothing(session_id, page, state);
            }
            if acted {
                state = self.observe_past_clicked_dialog(session_id, page, state, before.1);
            }
            if goes || (acted && without_fragment(&state["url"]) != before.0) {
                let (next, refused) = self.refuse_consent(session_id, page, state);
                state = next;
                if let Some(name) = refused {
                    result["cookies"] = json!(format!("refused: {name}"));
                    if result["url"].is_string() && state["url"].is_string() {
                        let same = without_fragment(&result["url"]) == without_fragment(&state["url"]);
                        result["url"] = state["url"].clone();
                        // The first answer was that of the question's own page,
                        // which may be followed by another at its address.
                        let status = self.http_status_of(page, &state["url"]);
                        if (!same || status.is_some()) && result["status"].is_number() {
                            result["status"] = json!(status);
                            if result["ok"].is_boolean() {
                                let ok = status.is_none_or(|status| (200..300).contains(&status));
                                result["ok"] = json!(ok);
                            }
                        }
                    }
                }
            }
            Ok(state)
        });
        let navigation_error = terminal_failure.or_else(|| match observation.as_ref() {
            Some(Err(error)) if is_failed_navigation(error) => Some(error.clone()),
            _ => None,
        });
        if let Some(error) = navigation_error {
            self.finish_session(session_id);
            let mut response = engine_error(request, error, 34);
            if let Some(object) = result.as_object_mut() {
                object.insert("session_id".into(), json!(session_id));
                object.insert("tab_id".into(), json!(page));
                object.insert("ok".into(), json!(false));
                object.insert("partial".into(), json!(true));
                object.insert(
                    "untrusted_content_boundary".into(),
                    json!("UNTRUSTED_PAGE_CONTENT"),
                );
            }
            response.result = Some(result);
            return response;
        }
        let state = observation.map(page_state_envelope);
        if state.is_some() {
            let files = self.take_downloads(request, session_id, page);
            if !files.is_empty() {
                result["downloads"] = json!(files);
            }
        }
        if let Some(object) = result.as_object_mut() {
            // Identity comes from the resolved native target, including an
            // implicit active tab, not from an optional CLI request field.
            object.insert("session_id".into(), json!(session_id));
            object.insert("tab_id".into(), json!(page));
            if let Some(state) = state {
                object.insert("page_state".into(), state);
            }
        }
        self.finish_session(session_id);
        Response::ok(request, result)
    }

    /// Gives the page time for what the last action asked the server. That it
    /// does not finish is no failure: the page is shown as it is then.
    fn settle(&mut self, page: &str, start: u64, limit: u64) {
        self.settle_busy(page, start, limit, 0);
    }

    /// The same, and `busy` is how long it may go on computing by itself.
    fn settle_busy(&mut self, page: &str, start: u64, limit: u64, busy: u64) {
        let _ = self.engine_call(
            "page.settle",
            json!({ "page": page, "start": start, "limit": limit, "busy": busy }),
        );
    }

    /// "Please wait": a dialog over the page that offers nothing. It says that
    /// the answer is still to come, so the page is looked at again.
    fn observe_past_waiting(&mut self, session_id: &str, page: &str, state: Value) -> Value {
        let mut state = state;
        let began = Instant::now();
        while is_waiting_dialog(&state) && began.elapsed() < WAITING_DIALOG {
            self.settle(page, 250, SETTLE_MS);
            match self.observe_page(session_id, page) {
                Ok(next) => state = next,
                Err(_) => break,
            }
        }
        state
    }

    /// The page shows nothing at all yet. Many pages are built by their scripts
    /// only after they have loaded.
    fn observe_past_nothing(&mut self, session_id: &str, page: &str, mut state: Value) -> Value {
        let began = Instant::now();
        let shows_nothing = |state: &Value| {
            state["url"].as_str().is_some_and(|url| url.starts_with("http"))
                && state["text"].as_str().is_some_and(|text| text.trim().is_empty())
                && state["actionables"].as_array().is_some_and(Vec::is_empty)
        };
        if !shows_nothing(&state)
            || !self
                .engine_call(
                    "page.evaluate",
                    json!({ "page": page, "source": "document.scripts.length > 0" }),
                )
                .is_ok_and(|answer| answer["serialized"]["b"] == true)
        {
            return state;
        }
        while shows_nothing(&state) && began.elapsed() < NOTHING_YET {
            self.settle(page, 250, SETTLE_MS);
            match self.observe_page(session_id, page) {
                Ok(next) => state = next,
                Err(_) => break,
            }
        }
        state
    }

    /// The dialog in which was clicked is still there as it was. Pages let it
    /// fade out, or close it when the server has answered; shown too early, it
    /// looks as if the click had missed.
    fn observe_past_clicked_dialog(
        &mut self,
        session_id: &str,
        page: &str,
        mut state: Value,
        before: Option<String>,
    ) -> Value {
        let began = Instant::now();
        while before.is_some()
            && crate::consent::dialog_mark(&state) == before
            && began.elapsed() < CLICKED_DIALOG
        {
            self.settle(page, 120, SETTLE_MS);
            match self.observe_page(session_id, page) {
                Ok(next) => state = next,
                Err(_) => break,
            }
        }
        state
    }

    /// What the document at this address was answered with.
    fn http_status_of(&mut self, page: &str, url: &Value) -> Option<u64> {
        let asked = json!({ "page": page, "url": url.as_str()? });
        self.engine_call("page.statusOf", asked).ok()?["status"].as_u64()
    }

    /// The button that saves a choice refuses only while nothing is chosen.
    fn is_still_refusal(&mut self, page: &str, selector: &Value, name: &str) -> bool {
        if crate::consent::is_refusal(name) {
            return true;
        }
        let asked = json!({ "page": page, "selector": selector });
        let nothing = self.engine_call("locator.nothingChosen", asked);
        nothing.is_ok_and(|answer| answer["nothing"] == true)
    }

    /// A question about cookies over a page just opened is refused, as many
    /// browsers do it: what was asked for is behind it. Returns the page after
    /// that and the name of the button. Nothing is ever agreed to, and without
    /// such a button the question stays.
    fn refuse_consent(
        &mut self,
        session_id: &str,
        page: &str,
        mut state: Value,
    ) -> (Value, Option<String>) {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return (state, None);
        };
        if session.keeps_consent {
            session.refused_consent.remove(page);
            return (state, None);
        }
        let refused = crate::consent::host(&state)
            .is_some_and(|host| session.refusing_hosts.contains(&host));
        if refused {
            session.refused_consent.insert(page.to_owned());
        } else {
            session.refused_consent.remove(page);
        }
        let Some((reference, name)) = crate::consent::refusal(&state) else {
            return (state, None);
        };
        let Some(selector) = self.observed_selector(session_id, page, reference) else {
            return (state, None);
        };
        if !self.is_still_refusal(page, &selector, &name) {
            return (state, None);
        }
        // Such a page is left with the click, which may take that long to say so
        // or not say it at all.
        let on_its_own_page = crate::consent::is_consent_page(&state);
        let click = json!({
            "page": page, "selector": selector, "absentMs": 200,
            "timeout": if on_its_own_page { 10_000 } else { 2_000 },
        });
        let clicked = self.engine_call("locator.click", click).is_ok();
        if !clicked && !on_its_own_page {
            return (state, None);
        }
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.refused_consent.insert(page.to_owned());
            session.refusing_hosts.extend(crate::consent::host(&state));
        }
        let patience = if on_its_own_page {
            REFUSED_ON_ITS_OWN_PAGE
        } else {
            REFUSED_CONSENT
        };
        self.settle(page, FIRST_REQUEST_MS, SETTLE_MS);
        let began = Instant::now();
        let mut once_more = clicked && !on_its_own_page;
        loop {
            // A page about to be replaced may not answer.
            if let Ok(next) = self.observe_page(session_id, page) {
                state = next;
                if crate::consent::refusal(&state).is_none() {
                    // A question on a host of its own was about this one.
                    if let Some(session) = self.sessions.get_mut(session_id) {
                        session.refusing_hosts.extend(crate::consent::host(&state));
                    }
                    return (state, Some(name));
                }
                // The button was there before the script that answers for it.
                if once_more && began.elapsed() >= DEAF_BUTTON {
                    once_more = false;
                    let same = crate::consent::refusal(&state).filter(|(_, now)| *now == name);
                    let button = same.and_then(|(reference, _)| {
                        self.observed_selector(session_id, page, reference)
                    });
                    let button = button
                        .filter(|selector| self.is_still_refusal(page, selector, &name));
                    if let Some(selector) = button {
                        let click = json!({
                            "page": page, "selector": selector, "absentMs": 200, "timeout": 2_000,
                        });
                        let _ = self.engine_call("locator.click", click);
                    }
                }
            }
            if !clicked && began.elapsed() >= REFUSED_CONSENT {
                return (state, None);
            }
            if began.elapsed() >= patience {
                return (state, Some(format!("{name}, but the question is still there")));
            }
            self.settle(page, 120, SETTLE_MS);
        }
    }

    /// The window a click opened becomes the tab the next command works on,
    /// as it would come to the front for a person.
    fn adopt_opened_tab(&mut self, session_id: &str, page: &str) -> Option<Result<String, String>> {
        let opened = self.engine_call("page.popups", json!({ "page": page })).ok()?;
        let opened: Vec<String> = opened["pages"]
            .as_array()?
            .iter()
            .filter_map(|row| row["page"].as_str().map(str::to_owned))
            .collect();
        let (tab, others) = opened.split_last()?;
        for other in others {
            let _ = self.engine_call("page.close", json!({ "page": other }));
        }
        if let Some(message) = self.room_for_another_page(session_id) {
            let _ = self.engine_call("page.close", json!({ "page": tab }));
            return Some(Err(format!("a new tab was not opened: {message}")));
        }
        let session = self.sessions.get_mut(session_id)?;
        if !session.tabs.iter().any(|id| id == page) {
            session.tabs.push(page.to_owned());
        }
        session.tabs.push(tab.clone());
        session.page_id = Some(tab.clone());
        crate::object_usage::reconcile(session);
        // What is there after that is shown, finished or not.
        let _ = self.engine_call(
            "page.waitForOpened",
            json!({ "page": tab, "timeout": 15_000 }),
        );
        Some(Ok(tab.clone()))
    }

    /// Stores the files this page received since the last call and says where.
    fn take_downloads(&mut self, request: &Request, session_id: &str, page: &str) -> Vec<Value> {
        let rows = self
            .engine_call("page.downloads", json!({ "page": page }))
            .ok()
            .and_then(|answer| answer["downloads"].as_array().cloned())
            .unwrap_or_default();
        let mut files = Vec::new();
        for row in rows {
            // Without this a page script registered the file for itself.
            if !row["path"].is_string() && !row["failure"].is_string() {
                continue;
            }
            let name = row["suggestedFilename"].as_str().unwrap_or("download");
            match self.keep_download(request, session_id, page, &row) {
                Ok(path) => files.push(json!({
                    "name": name, "bytes": row["byteLength"], "path": path,
                })),
                Err(error) => files.push(json!({ "name": name, "not_stored": redact_secrets(&error) })),
            }
        }
        files
    }

    fn keep_download(
        &mut self,
        request: &Request,
        session_id: &str,
        page: &str,
        row: &Value,
    ) -> Result<String, String> {
        let root = self
            .content
            .temp_dir()
            .map(Path::to_owned)
            .ok_or("content transfer root unavailable")?;
        let id = row["requestId"].as_str().unwrap_or_default();
        let transfer = ArtifactTransfer::begin(&root, &format!("{session_id}:{id}"))
            .map_err(|error| error.to_string())?;
        self.engine_call(
            "page.saveDownload",
            json!({
                "page": page, "url": row["url"], "path": transfer.path(),
                "downloadId": id, "release": true,
            }),
        )?;
        let is_file = std::fs::symlink_metadata(transfer.path()).is_ok_and(|data| data.is_file());
        if !is_file {
            return Err("the browser process left no file".to_owned());
        }
        let bytes = std::fs::read(transfer.path()).map_err(|error| error.to_string())?;
        let stored = self
            .store_bytes(
                request,
                session_id,
                &bytes,
                "application/octet-stream",
                "web.download",
                false,
            )
            .map_err(|response| {
                response.error.map_or_else(String::new, |error| error.message.to_string())
            })?;
        let name = row["suggestedFilename"].as_str().unwrap_or("download");
        let path = self
            .store
            .name_file(&stored, &crate::text_mode::percent_decode(name))
            .map_err(|error| error.to_string())?;
        Ok(path.to_string_lossy().into_owned())
    }

    fn finish_failed_action_with_page_state(
        &mut self,
        request: &Request,
        session_id: &str,
        page: &str,
        mut response: Response,
        started: Instant,
    ) -> Response {
        // A read-only, best-effort observation is not an action retry. Keep the
        // original error even if observation fails; never restart workers just
        // to decorate an error, or grant a fresh operation/session budget.
        let observable = response.error.as_ref().is_some_and(|error| {
            matches!(
                error.code.as_str(),
                "NO_MATCH" | "AMBIGUOUS_TARGET" | "STALE_REF" | "TIMEOUT"
            )
        });
        if observable {
            let budget = failure_observation_budget(request.deadline_ms, started.elapsed());
            let state =
                page_state_envelope(self.observe_page_bounded(session_id, page, budget, false));
            if let Some(error) = response.error.as_mut() {
                if let Some(next) = recovery_with_observed_state(
                    &error.code,
                    state["status"].as_str() == Some("available"),
                ) {
                    error.next_action = next.to_owned();
                }
            }
            response.result = Some(json!({
                "session_id": session_id,
                "tab_id": page,
                "page_state": state,
                "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
            }));
        }
        self.finish_session(session_id);
        response
    }

    fn web_observe(&mut self, request: &Request) -> Response {
        let query = match request.payload.get("query") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(value)) if !value.trim().is_empty() => {
                Some(value.as_str())
            }
            _ => return protocol_error(request, "observe query must be a nonempty string"),
        };
        let format = request
            .payload
            .get("format")
            .and_then(|value| value.as_str())
            .unwrap_or("agent-tree");
        match self.with_session_page(request, "web.observe") {
            Err(response) => response,
            Ok((session_id, page)) => {
                self.settle(&page, 0, SETTLE_MS);
                let minute = Duration::from_secs(60);
                let is_html = format == "html";
                let mut seen =
                    self.observe_page_scoped(&session_id, &page, minute, true, query, is_html);
                // The page went on by itself and did not arrive: that is said
                // beside what there is to see, not in its place.
                let failed = seen.as_ref().err().filter(|error| is_failed_navigation(error)).cloned();
                if failed.is_some() {
                    seen = self.observe_page_scoped(&session_id, &page, minute, true, query, is_html);
                }
                match seen {
                    Ok(mut tree) => {
                        if let Some(failed) = failed {
                            tree["navigation_failed"] = json!(redact_secrets(&failed));
                        }
                        if query.is_none() && format == "agent-tree" {
                            tree = self.observe_past_waiting(&session_id, &page, tree);
                        }
                        let files = self.take_downloads(request, &session_id, &page);
                        if !files.is_empty() {
                            tree["downloads"] = json!(files);
                        }
                        if let Some(query) = query {
                            if greppy_web_client::observation_scope_roots(&tree, query).is_err() {
                                self.finish_session(&session_id);
                                return engine_error(request, "scoped observation returned no matching scope evidence; refusing an unfiltered result", 34);
                            }
                        }
                        if query.is_some()
                            && tree
                                .pointer("/observation_scope/roots_returned")
                                .and_then(|value| value.as_u64())
                                == Some(0)
                        {
                            self.finish_session(&session_id);
                            let mut response = Response::error(request, ErrorObject::new(
                                "NO_MATCH", "observation query matched no visible region", request.request_id.clone(), 32,
                                "inspect the query or open the intended region; use unfiltered observe only when the whole page is intended",
                            ));
                            response.result = Some(tree);
                            return response;
                        }
                        let format = request
                            .payload
                            .get("format")
                            .and_then(|value| value.as_str())
                            .unwrap_or("agent-tree");
                        match format {
                            "text" => {
                                let text = tree
                                    .get("text")
                                    .and_then(|value| value.as_str())
                                    .or_else(|| tree.get("title").and_then(|value| value.as_str()))
                                    .unwrap_or("")
                                    .to_owned();
                                let stored = self.store_bytes(
                                    request,
                                    &session_id,
                                    text.as_bytes(),
                                    "text/plain",
                                    "web.observe",
                                    false,
                                );
                                self.finish_session(&session_id);
                                match stored {
                                    Ok(manifest) => match model_facing_observe_payload(
                                        "text", "text", &text, &manifest,
                                    ) {
                                        Ok(mut payload) => {
                                            if let Some(scope) = tree.get("observation_scope") {
                                                payload["observation_scope"] = scope.clone();
                                            }
                                            Response::ok(request, payload)
                                        }
                                        Err(error) => engine_error(request, error, 39),
                                    },
                                    Err(response) => response,
                                }
                            }
                            "html" => {
                                let content = if query.is_some() {
                                    tree.get("scoped_html")
                                        .and_then(|value| value.as_str())
                                        .map(|html| json!({"html":html}))
                                        .ok_or_else(|| {
                                            "scoped observation returned no HTML".to_owned()
                                        })
                                } else {
                                    self.engine_call(
                                        "page.content",
                                        json!({ "page": page, "for_reader": true }),
                                    )
                                };
                                match content {
                                    Ok(value) => match Self::html_from_page_content(&value) {
                                        Ok(html) => {
                                            let stored = self.store_bytes(
                                                request,
                                                &session_id,
                                                html.as_bytes(),
                                                "text/html",
                                                "web.observe",
                                                false,
                                            );
                                            self.finish_session(&session_id);
                                            match stored {
                                                Ok(manifest) => match model_facing_observe_payload(
                                                    "html", "html", &html, &manifest,
                                                ) {
                                                    Ok(mut payload) => {
                                                        if let Some(scope) =
                                                            tree.get("observation_scope")
                                                        {
                                                            payload["observation_scope"] =
                                                                scope.clone();
                                                        }
                                                        Response::ok(request, payload)
                                                    }
                                                    Err(error) => engine_error(request, error, 39),
                                                },
                                                Err(response) => response,
                                            }
                                        }
                                        Err(error) => {
                                            self.finish_session(&session_id);
                                            engine_error(request, error, 34)
                                        }
                                    },
                                    Err(error) => {
                                        self.finish_session(&session_id);
                                        engine_error(request, error, 34)
                                    }
                                }
                            }
                            _ => {
                                self.finish_session(&session_id);
                                // Which tab it was, where none was named.
                                tree["session_id"] = json!(session_id);
                                tree["tab_id"] = json!(page);
                                Response::ok(request, tree)
                            }
                        }
                    }
                    Err(error) => {
                        self.finish_session(&session_id);
                        engine_error(request, error, 34)
                    }
                }
            }
        }
    }

    fn web_screenshot(&mut self, request: &Request) -> Response {
        match self.with_session_page(request, "web.screenshot") {
            Err(response) => response,
            Ok((session_id, page)) => {
                match self.engine_call("page.screenshot", json!({ "page": page })) {
                    Ok(result) => {
                        let bytes = match screenshot_png_bytes(&result) {
                            Ok(bytes) => bytes,
                            Err(error) => {
                                self.finish_session(&session_id);
                                return engine_error(request, error, 34);
                            }
                        };
                        let stored = self.store_bytes(
                            request,
                            &session_id,
                            &bytes,
                            "image/png",
                            "web.screenshot",
                            true,
                        );
                        self.finish_session(&session_id);
                        match stored {
                            Ok(manifest) => {
                                let mut payload = json!({
                                    "session_id": session_id,
                                    "digest": manifest.digest.hex,
                                    "byte_count": manifest.byte_count,
                                    "object_path": manifest.object_path,
                                    "media_type": "image/png",
                                });
                                if let Some(b64) = result.get("png_base64").cloned() {
                                    payload["png_base64"] = b64;
                                } else {
                                    payload["truncated"] = json!(true);
                                    payload["cursor"] =
                                        json!(format!("sha256:{}:0", manifest.digest.hex));
                                }
                                let mut response = Response::ok(request, payload);
                                response
                                    .artifacts
                                    .push(serde_json::to_value(manifest).unwrap_or(json!({})));
                                response
                            }
                            Err(response) => response,
                        }
                    }
                    Err(error) => {
                        self.finish_session(&session_id);
                        engine_error(request, error, 34)
                    }
                }
            }
        }
    }

    fn web_read(&mut self, request: &Request) -> Response {
        self.web_read_attempt(request, true)
    }

    fn web_read_attempt(&mut self, request: &Request, allow_retry: bool) -> Response {
        match self.with_session_page(request, "web.read") {
            Err(response) => response,
            Ok((session_id, page)) => {
                let url = match request.payload.get("url").and_then(|v| v.as_str()) {
                    Some(url) => url.to_owned(),
                    // Without an address: the page as it is shown now.
                    None => self
                        .engine_call("page.observe", json!({ "page": page, "metadata_only": true }))
                        .ok()
                        .and_then(|tree| tree["url"].as_str().map(str::to_owned))
                        .unwrap_or_default(),
                };
                if url.is_empty() || url == "about:blank" {
                    self.finish_session(&session_id);
                    return protocol_error(
                        request,
                        "no page is open to read; give an address: greppy web read URL",
                    );
                }
                let is_address = request.payload.get("url").is_some_and(Value::is_string);
                let beside = is_address
                    .then(|| self.tab_beside_unseen_page(request, &session_id, &page))
                    .flatten();
                let kept = beside.is_some().then(|| page.clone());
                let page = beside.unwrap_or(page);
                let outcome = self.navigate_and_extract(&session_id, &page, &url, request);
                self.leave_reading_tab(&session_id, kept.as_deref(), &page);
                match outcome {
                    Ok(source) => {
                        let mut response = Response::ok(
                            request,
                            json!({
                                "session_id": session_id,
                                "source": source,
                                "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
                            }),
                        );
                        self.attach_session_metrics(&session_id, &mut response);
                        self.finish_session(&session_id);
                        response
                    }
                    Err(response) => {
                        self.finish_session(&session_id);
                        if allow_retry
                            && response.error.as_ref().is_some_and(|error| {
                                crate::text_mode::incomplete_worker_frame(&error.message)
                            })
                        {
                            return self.web_read_attempt(request, false);
                        }
                        response
                    }
                }
            }
        }
    }

    pub(crate) fn host_matches_domain(href: &str, domain: &str) -> bool {
        let domain = domain.trim().trim_start_matches('.').to_ascii_lowercase();
        if domain.is_empty() {
            return true;
        }
        let host = href
            .split("://")
            .nth(1)
            .unwrap_or(href)
            .split('/')
            .next()
            .unwrap_or("")
            .rsplit('@')
            .next()
            .unwrap_or("")
            .split(':')
            .next()
            .unwrap_or("")
            .trim_end_matches('.')
            .to_ascii_lowercase();
        host == domain || host.ends_with(&format!(".{domain}"))
    }

    pub(crate) fn html_from_page_content(value: &serde_json::Value) -> Result<String, String> {
        value
            .get("html")
            .and_then(|html| html.as_str())
            .map(str::to_owned)
            .ok_or_else(|| "page.content missing html".to_owned())
    }

    fn web_search(&mut self, request: &Request) -> Response {
        let Some(query) = request.payload.get("query").and_then(|v| v.as_str()) else {
            return protocol_error(request, "web.search requires query");
        };
        let limit = request
            .payload
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(5)
            .max(1) as usize;
        if self.search_pause.is_active() {
            return Response::ok(
                request,
                json!({
                    "query": query,
                    "results": [],
                    "source": null,
                    "search_unavailable": self.search_pause.explanation(),
                    "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
                }),
            );
        }
        match self.with_session_page(request, "web.search") {
            Err(response) => response,
            Ok((session_id, page)) => {
                let search_url = self.search_url(query);
                // A search is no step away from the open page.
                let beside = self.tab_beside_unseen_page(request, &session_id, &page);
                let kept = beside.is_some().then(|| page.clone());
                let page = beside.unwrap_or(page);
                match self.navigate_and_extract(&session_id, &page, &search_url, request) {
                    Ok(mut source) => {
                        let links = self
                            .engine_call("page.observe", json!({ "page": page }))
                            .ok()
                            .and_then(|tree| tree.get("links").cloned())
                            .and_then(|value| value.as_array().cloned())
                            .unwrap_or_default();
                        let domain = request
                            .payload
                            .get("domain")
                            .and_then(|value| value.as_str())
                            .map(str::trim)
                            .filter(|value| !value.is_empty());
                        let text = source.get("text").and_then(|text| text.as_str()).unwrap_or("");
                        let hits = crate::text_mode::search_results(&links, text);
                        // Only the built-in engine's wording is known.
                        let turned_away = self.search_endpoint.is_none()
                            && crate::text_mode::SearchPause::turned_away(&source, hits.len());
                        self.search_pause.note(turned_away);
                        let results: Vec<_> = hits
                            .into_iter()
                            .filter(|link| match domain {
                                Some(domain) => link
                                    .get("href")
                                    .and_then(|value| value.as_str())
                                    .is_some_and(|href| Self::host_matches_domain(href, domain)),
                                None => true,
                            })
                            .take(limit)
                            .collect();
                        source["classification"] = json!("aggregator");
                        self.leave_reading_tab(&session_id, kept.as_deref(), &page);
                        self.finish_session(&session_id);
                        let mut result = json!({
                            "query": query,
                            "results": results,
                            "source": source,
                            "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
                        });
                        if turned_away {
                            result["search_unavailable"] =
                                json!(self.search_pause.explanation());
                        }
                        Response::ok(request, result)
                    }
                    Err(response) => {
                        self.leave_reading_tab(&session_id, kept.as_deref(), &page);
                        self.finish_session(&session_id);
                        response
                    }
                }
            }
        }
    }

    fn web_research(&mut self, request: &Request) -> Response {
        let Some(query) = request.payload.get("query").and_then(|v| v.as_str()) else {
            return protocol_error(request, "web.research requires query");
        };
        let depth = request
            .payload
            .get("depth")
            .and_then(|v| v.as_str())
            .unwrap_or("standard");
        let requested = request
            .payload
            .get("max_sources")
            .and_then(|v| v.as_u64())
            .unwrap_or(3)
            .clamp(1, 8) as usize;
        let max_sources = match depth {
            "shallow" => 1,
            "deep" => requested.max(6).min(8),
            _ => requested,
        };
        let search = self.web_search(request);
        if search.status != "ok" {
            return search;
        }
        let unavailable = search
            .result
            .as_ref()
            .and_then(|value| value.get("search_unavailable"))
            .cloned();
        let results = search
            .result
            .as_ref()
            .and_then(|value| value.get("results"))
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        let mut admitted = Vec::new();
        let mut omitted = 0u32;
        let mut omitted_reasons = Vec::new();
        for result in results {
            if admitted.len() >= max_sources {
                break;
            }
            let Some(href) = result
                .get("href")
                .and_then(|v| v.as_str())
                .and_then(crate::text_mode::research_target_url)
            else {
                continue;
            };
            let mut read_req = request.clone();
            read_req.payload =
                json!({ "url": href.as_str(), "session_id": request.payload.get("session_id") });
            match self.web_read(&read_req) {
                response if response.status == "ok" => {
                    if let Some(source) = response
                        .result
                        .and_then(|value| value.get("source").cloned())
                    {
                        admitted.push(source);
                    } else {
                        omitted += 1;
                        omitted_reasons.push(json!({
                            "url": href,
                            "reason": "read returned no source",
                        }));
                    }
                }
                response => {
                    omitted += 1;
                    omitted_reasons.push(json!({
                        "url": href,
                        "status": response.status,
                        "error": response.error,
                    }));
                }
            }
        }
        let snippets: Vec<_> = admitted
            .iter()
            .map(|source| {
                json!({
                    "url": source.get("final_url"),
                    "title": source.get("title"),
                    "snippet": source.get("text").and_then(|v| v.as_str()).unwrap_or("").chars().take(280).collect::<String>(),
                    "digest": source.get("digest"),
                })
            })
            .collect();
        let continuation = if omitted > 0 {
            json!(format!("offset={}", admitted.len()))
        } else {
            serde_json::Value::Null
        };
        let mut result = json!({
            "query_summary": query,
            "admitted_sources": admitted.len(),
            "omitted": omitted,
            "omitted_reasons": omitted_reasons,
            "evidence": snippets,
            "sources": admitted,
            "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
            "continuation_token": continuation,
        });
        if let Some(unavailable) = unavailable {
            result["search_unavailable"] = unavailable;
        }
        Response::ok(request, result)
    }

    fn web_artifacts(&mut self, request: &Request) -> Response {
        let session_id = request
            .payload
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .or_else(|| request.session_id.clone());
        let Some(session_id) = session_id else {
            return protocol_error(request, "web.artifacts requires session_id");
        };
        if !self.sessions.contains_key(&session_id) {
            return missing_session(request, &session_id);
        }
        match self.store.list_session(&session_id) {
            Ok(list) => Response::ok(
                request,
                json!({ "session_id": session_id, "artifacts": list }),
            ),
            Err(error) => engine_error(request, error.to_string(), 39),
        }
    }

    fn web_result_next(&mut self, request: &Request) -> Response {
        let session_id = request
            .payload
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .or_else(|| request.session_id.clone());
        let Some(session_id) = session_id else {
            return protocol_error(request, "web.result.next requires session_id");
        };
        if !self.sessions.contains_key(&session_id) {
            return missing_session(request, &session_id);
        }
        let Some(cursor) = request.payload.get("cursor").and_then(|v| v.as_str()) else {
            return protocol_error(request, "web.result.next requires cursor");
        };
        let (digest, offset) = match parse_result_cursor(cursor) {
            Ok(parsed) => parsed,
            Err(error) => return protocol_error(request, &error),
        };
        let listed = match self.store.list_session(&session_id) {
            Ok(list) => list,
            Err(error) => return engine_error(request, error.to_string(), 39),
        };
        let Some(manifest) = listed
            .iter()
            .find(|row| row.digest.hex.eq_ignore_ascii_case(&digest))
        else {
            return protocol_error(
                request,
                "cursor does not refer to an artifact of this session",
            );
        };
        if manifest.is_restricted() {
            return match manifest.model_facing_ref() {
                Ok(facing) => Response::ok(
                    request,
                    json!({
                        "session_id": session_id,
                        "truncated": false,
                        "cursor": serde_json::Value::Null,
                        "digest": manifest.digest.hex,
                        "byte_count": 0,
                        "offset": offset,
                        "media_type": manifest.media_type,
                        "artifact": facing,
                        "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
                    }),
                ),
                Err(error) => engine_error(request, error, 39),
            };
        }
        let bytes = match self.store.read_object(&digest) {
            Ok(bytes) => bytes,
            Err(error) => return engine_error(request, error.to_string(), 39),
        };
        if offset > bytes.len() {
            return protocol_error(request, "cursor offset is past the artifact");
        }
        let chunk = &bytes[offset..bytes.len().min(offset + RESULT_NEXT_CHUNK)];
        let next_offset = offset + chunk.len();
        let truncated = next_offset < bytes.len();
        let next_cursor = if truncated {
            json!(format!("sha256:{digest}:{next_offset}"))
        } else {
            serde_json::Value::Null
        };
        Response::ok(
            request,
            json!({
                "session_id": session_id,
                "truncated": truncated,
                "cursor": next_cursor,
                "digest": manifest.digest.hex,
                "byte_count": chunk.len(),
                "offset": offset,
                "media_type": manifest.media_type,
                "bytes_base64": encode_base64(chunk),
                "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
            }),
        )
    }

    fn web_artifact_show(&mut self, request: &Request) -> Response {
        match self.find_session_artifact(request) {
            Err(response) => response,
            Ok((session_id, manifest)) => {
                let path = self
                    .store
                    .root()
                    .join(&manifest.object_path)
                    .display()
                    .to_string();
                if manifest.is_restricted() {
                    return match manifest.model_facing_ref() {
                        Ok(mut facing) => {
                            if let Some(object) = facing.as_object_mut() {
                                object.insert("session_id".into(), json!(session_id));
                                object.insert("absolute_path".into(), json!(path));
                                object.insert("byte_count".into(), json!(manifest.byte_count));
                                object.insert("media_type".into(), json!(manifest.media_type));
                            }
                            Response::ok(request, facing)
                        }
                        Err(error) => engine_error(request, error, 39),
                    };
                }
                Response::ok(
                    request,
                    json!({
                        "session_id": session_id,
                        "digest": manifest.digest.hex,
                        "byte_count": manifest.byte_count,
                        "media_type": manifest.media_type,
                        "producing_operation": manifest.producing_operation,
                        "path": path,
                        "object_path": manifest.object_path,
                        "redaction_status": manifest.redaction_status,
                    }),
                )
            }
        }
    }

    fn web_artifact_path(&mut self, request: &Request) -> Response {
        match self.find_session_artifact(request) {
            Err(response) => response,
            Ok((session_id, manifest)) => {
                let path = self
                    .store
                    .root()
                    .join(&manifest.object_path)
                    .display()
                    .to_string();
                Response::ok(
                    request,
                    json!({
                        "session_id": session_id,
                        "digest": manifest.digest.hex,
                        "path": path,
                        "byte_count": manifest.byte_count,
                        "media_type": manifest.media_type,
                    }),
                )
            }
        }
    }

    fn find_session_artifact(
        &self,
        request: &Request,
    ) -> Result<(String, crate::artifacts::ArtifactManifest), Response> {
        let session_id = request
            .payload
            .get("session_id")
            .and_then(|value| value.as_str())
            .map(str::to_owned)
            .or_else(|| request.session_id.clone());
        let Some(session_id) = session_id else {
            return Err(protocol_error(request, "web.artifact requires session_id"));
        };
        if !self.sessions.contains_key(&session_id) {
            return Err(missing_session(request, &session_id));
        }
        let Some(id) = request
            .payload
            .get("id")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Err(protocol_error(request, "web.artifact requires id"));
        };
        let listed = match self.store.list_session(&session_id) {
            Ok(list) => list,
            Err(error) => return Err(engine_error(request, error.to_string(), 39)),
        };
        let id_lower = id.to_ascii_lowercase();
        let matches: Vec<_> = listed
            .into_iter()
            .filter(|manifest| {
                let hex = manifest.digest.hex.to_ascii_lowercase();
                hex == id_lower || (id_lower.len() >= 8 && hex.starts_with(&id_lower))
            })
            .collect();
        match matches.len() {
            0 => Err(protocol_error(
                request,
                "artifact id does not refer to an artifact of this session",
            )),
            1 => Ok((session_id, matches.into_iter().next().expect("len 1"))),
            _ => Err(protocol_error(
                request,
                "artifact id is ambiguous; pass a longer digest prefix",
            )),
        }
    }

    /// Navigate; if the page's scripts hang, replace the content worker and try
    /// once more. Otherwise that one page fails every later command.
    fn goto_past_a_stuck_page(
        &mut self,
        session_id: &str,
        page: String,
        mut params: serde_json::Value,
    ) -> Result<(String, serde_json::Value), String> {
        params["page"] = json!(page);
        let url = params["url"].as_str().unwrap_or_default().to_owned();
        if self.silent_hosts.is_silent(&url) {
            let limit = crate::text_mode::SilentHosts::RETRY_LIMIT_MS;
            params["timeout"] = json!(params["timeout"].as_u64().unwrap_or(limit).min(limit));
        }
        let mut first = params.clone();
        if self.workflow_deadline.is_none() {
            first["stuckAfterMs"] = json!(15_000);
        }
        let mut answer = self.engine_call("page.goto", first.clone());
        if answer.as_ref().is_err_and(|error| crate::text_mode::connection_was_stale(error)) {
            answer = self.engine_call("page.goto", first);
        }
        let outcome = answer.as_ref().map(|_| ()).map_err(String::as_str);
        self.silent_hosts.note(&url, outcome);
        let error = match answer {
            Ok(result) => return Ok((page, result)),
            Err(error) => error,
        };
        if !crate::text_mode::page_is_stuck(&error) {
            return Err(error);
        }
        self.carry_replaced_content_cpu();
        self.respawn_content_after_cancel(&format!("page scripts hang: {error}"))?;
        self.arm_content_cpu_baseline();
        let page = self.open_session_page(session_id)?;
        self.apply_session_profile(session_id, &page)?;
        params["page"] = json!(page);
        let result = self.engine_call("page.goto", params)?;
        Ok((page, result))
    }

    fn web_goto(&mut self, request: &Request) -> Response {
        let Some(url) = request
            .payload
            .get("url")
            .and_then(|value| value.as_str())
            .filter(|url| !url.is_empty())
        else {
            return protocol_error(request, "web.goto requires url");
        };
        let url = url.to_owned();
        let consent = request.payload.get("cookies").and_then(Value::as_str);
        match self.with_session_page(request, "web.goto") {
            Err(response) => response,
            Ok((session_id, page)) => {
                if let Some(session) = self.sessions.get_mut(&session_id) {
                    session.keeps_consent = consent == Some("keep");
                }
                let beside = self.tab_beside_unseen_page(request, &session_id, &page);
                let kept = beside.is_some().then(|| page.clone()).filter(|page| {
                    self.sessions.get(&session_id).is_some_and(|it| it.tabs.contains(page))
                });
                let page = beside.unwrap_or(page);
                let url = crate::address::absolute(&url, || {
                    self.engine_call("page.url", json!({ "page": page }))
                        .ok()
                        .and_then(|value| value["url"].as_str().map(str::to_owned))
                        .unwrap_or_default()
                });
                match self.goto_past_a_stuck_page(
                    &session_id,
                    page,
                    json!({ "url": url, "timeout": 30_000, "loadGraceMs": 8_000 }),
                ) {
                    Ok((page, result)) => {
                        let mut receipt = json!({
                            "session_id": session_id,
                            "url": result.get("url").cloned().unwrap_or(json!(url)),
                            "status": result.get("status").cloned().unwrap_or(json!(0)),
                            "ok": result.get("ok").cloned().unwrap_or(json!(false)),
                            "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
                        });
                        if result.get("stillLoading") == Some(&json!(true)) {
                            receipt["still_loading"] = json!(true);
                        }
                        if let Some(kept) = kept {
                            receipt["new_tab"] = json!(format!(
                                "opened beside {kept}, which is still open; its references stay good"
                            ));
                        }
                        self.finish_action_with_page_state(request, &session_id, &page, receipt)
                    }
                    Err(error) => {
                        self.finish_session(&session_id);
                        engine_error(request, error, 34)
                    }
                }
            }
        }
    }

    /// Tabs are pages inside one session: a `web.tab` call adds, lists,
    /// switches or closes a page while the session's cookies and storage stay
    /// shared. `session.page_id` names the active one; `session.tabs` keeps
    /// the rest so switching does not lose them.
    fn web_tab(&mut self, request: &Request, action: &str) -> Response {
        match self.with_session_page(request, "web.tab") {
            Err(response) => response,
            Ok((session_id, active)) => {
                let target = request
                    .payload
                    .get("tab")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned);
                // Sessions created before tabs existed carry an active page
                // that is not in the list yet; adopt it rather than losing it.
                if let Some(session) = self.sessions.get_mut(&session_id) {
                    if !session.tabs.contains(&active) {
                        session.tabs.push(active.clone());
                    }
                }
                let result = match action {
                    "new" => {
                        if let Some(message) = self.room_for_another_page(&session_id) {
                            self.finish_session(&session_id);
                            return limit_error(request, message);
                        }
                        let context = self
                            .sessions
                            .get(&session_id)
                            .and_then(|session| session.engine_context_id.clone());
                        match self.engine_call("context.newPage", json!({ "context": context })) {
                            Ok(value) => match value.get("page").and_then(|v| v.as_str()) {
                                Some(page) => {
                                    let page = page.to_owned();
                                    if let Some(session) = self.sessions.get_mut(&session_id) {
                                        session.tabs.push(page.clone());
                                        session.page_id = Some(page.clone());
                                        crate::object_usage::reconcile(session);
                                    }
                                    Ok(json!({ "tab": page, "active": true }))
                                }
                                None => Err("engine returned no page id".to_owned()),
                            },
                            Err(error) => Err(error),
                        }
                    }
                    "switch" => match target {
                        None => Err("web.tab switch requires a tab id".to_owned()),
                        Some(tab) => self.activate_tab(&session_id, &tab),
                    },
                    "close" => {
                        let tab = target.unwrap_or_else(|| active.clone());
                        let swapped = self.sessions.get(&session_id).is_some_and(|session| {
                            let canonical = session.canonical_tab(&tab);
                            session
                                .swapped_tabs
                                .iter()
                                .any(|id| id == &tab || id == &canonical)
                        });
                        if swapped {
                            self.forget_swapped_tab(&session_id, &tab);
                            let remaining = self
                                .sessions
                                .get(&session_id)
                                .map(|session| session.tabs.clone())
                                .unwrap_or_default();
                            Ok(json!({ "closed": tab, "tabs": remaining, "swapped": true }))
                        } else {
                            let remaining = self.close_tab(&session_id, &tab);
                            Ok(json!({ "closed": tab, "tabs": remaining }))
                        }
                    }
                    _ => {
                        let (tabs, swapped, active_id) = self
                            .sessions
                            .get(&session_id)
                            .map(|session| {
                                (
                                    session.tabs.clone(),
                                    session.swapped_tabs.clone(),
                                    session.page_id.clone(),
                                )
                            })
                            .unwrap_or_default();
                        let mut rows: Vec<serde_json::Value> = tabs
                            .iter()
                            .map(|id| {
                                let url = self
                                    .engine_call("page.url", json!({ "page": id }))
                                    .ok()
                                    .and_then(|v| v.get("url").cloned())
                                    .unwrap_or(json!(""));
                                json!({
                                    "tab": id,
                                    "active": Some(id.clone()) == active_id,
                                    "swapped": false,
                                    "url": url,
                                })
                            })
                            .collect();
                        for id in swapped {
                            let url = self
                                .swap_path(&session_id, &id)
                                .ok()
                                .and_then(|path| std::fs::read_to_string(path).ok())
                                .and_then(|raw| crate::tab_swap::PageSnapshot::from_json(&raw).ok())
                                .map(|snapshot| snapshot.url)
                                .unwrap_or_default();
                            rows.push(json!({
                                "tab": id,
                                "active": false,
                                "swapped": true,
                                "url": url,
                            }));
                        }
                        Ok(json!({ "tabs": rows, "count": rows.len() }))
                    }
                };
                match result {
                    Ok(mut value) => {
                        if let Some(object) = value.as_object_mut() {
                            object.insert("session_id".into(), json!(session_id));
                        }
                        // It was loaded anew: what was known of it is outdated.
                        if value["restored"] == true {
                            let page = value["tab"].as_str().unwrap_or_default().to_owned();
                            return self.finish_action_with_page_state(
                                request,
                                &session_id,
                                &page,
                                value,
                            );
                        }
                        self.finish_session(&session_id);
                        Response::ok(request, value)
                    }
                    Err(message) => {
                        self.finish_session(&session_id);
                        engine_error(request, message, 34)
                    }
                }
            }
        }
    }

    /// Return what the page recorded: console messages, network requests, or
    /// both merged into one time-ordered stream.
    ///
    /// The content worker already keeps both lists per page; this only lifts
    /// them to the protocol so a caller can ask without writing a script.
    /// Records come from the page and are therefore untrusted.
    fn web_records(&mut self, request: &Request, kind: &str) -> Response {
        match self.with_session_page(request, "web.records") {
            Err(response) => response,
            Ok((session_id, page)) => {
                let mut console = json!([]);
                let mut console_dropped = 0;
                let mut requests = json!([]);
                let mut request_retention = json!({});
                let mut response_retention = json!({});
                if kind != "network" {
                    match self.engine_call("page.consoleMessages", json!({ "page": page })) {
                        Ok(value) => {
                            console = value.get("messages").cloned().unwrap_or(json!([]));
                            console_dropped = value["dropped"].as_u64().unwrap_or(0);
                        }
                        Err(error) => {
                            self.finish_session(&session_id);
                            return engine_error(request, error, 34);
                        }
                    }
                }
                if kind != "console" {
                    match self.engine_call("page.requests", json!({ "page": page })) {
                        Ok(value) => {
                            request_retention =
                                value.get("retention").cloned().unwrap_or(json!({}));
                            requests = value
                                .get("requests")
                                .cloned()
                                .unwrap_or_else(|| value.clone());
                        }
                        Err(error) => {
                            self.finish_session(&session_id);
                            return engine_error(request, error, 34);
                        }
                    }
                }
                if kind == "network" {
                    let responses =
                        match self.engine_call("page.responses", json!({ "page": page })) {
                            Ok(value) => {
                                response_retention =
                                    value.get("retention").cloned().unwrap_or(json!({}));
                                value
                                    .get("responses")
                                    .cloned()
                                    .unwrap_or_else(|| value.clone())
                            }
                            Err(error) => {
                                self.finish_session(&session_id);
                                return engine_error(request, error, 34);
                            }
                        };
                    requests = enrich_network_records(requests, &responses);
                    if request.payload.get("filter").and_then(Value::as_str) == Some("failed") {
                        requests = Value::Array(
                            requests
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter(|record| network_record_failed(record))
                                .cloned()
                                .collect(),
                        );
                    }
                    if let Some(query) = request.payload.get("query").and_then(Value::as_str) {
                        let predicates = match greppy_web_client::record_query::parse(query) {
                            Ok(predicates) => predicates,
                            Err(message) => {
                                self.finish_session(&session_id);
                                return Response::error(
                                    request,
                                    ErrorObject::new(
                                        "invalid_argument",
                                        format!("web network: {message}"),
                                        request.request_id.clone(),
                                        30,
                                        "use the web match predicate grammar, for example `status>=400`",
                                    ),
                                );
                            }
                        };
                        requests = Value::Array(
                            requests
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter(|record| {
                                    greppy_web_client::record_query::matches(record, &predicates)
                                })
                                .cloned()
                                .collect(),
                        );
                    }
                }
                self.finish_session(&session_id);
                let counts = json!({
                    "console": console.as_array().map(Vec::len).unwrap_or(0),
                    "requests": requests.as_array().map(Vec::len).unwrap_or(0),
                });
                let mut result = json!({
                    "session_id": session_id,
                    "counts": counts,
                    "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
                });
                if let Some(object) = result.as_object_mut() {
                    if kind != "network" {
                        object.insert("console".into(), console);
                        if console_dropped > 0 {
                            object.insert("older_messages_dropped".into(), json!(console_dropped));
                        }
                    }
                    if kind != "console" {
                        object.insert("requests".into(), requests);
                    }
                    if kind == "network" {
                        let complete = request_retention.get("complete").and_then(Value::as_bool)
                            == Some(true)
                            && response_retention.get("complete").and_then(Value::as_bool)
                                == Some(true);
                        object.insert(
                            "coverage".into(),
                            json!({
                                "complete": complete,
                                "requests": request_retention,
                                "responses": response_retention,
                            }),
                        );
                    }
                }
                Response::ok(request, result)
            }
        }
    }

    /// Turn the engine's tagged value encoding into plain JSON.
    ///
    /// The content worker serializes JavaScript values structurally —
    /// `{"o":[{"k":…,"v":…}]}` for objects, `{"b":…}`, `{"n":…}`, `{"s":…}`,
    /// `{"a":[…]}`, and `{"v":"null"|"undefined"|"NaN"|…}` for the rest. That
    /// shape is right for round-tripping but unusable for a caller who just
    /// wants the value, so `web.evaluate` hands back plain JSON and keeps the
    /// tagged form alongside it for anything that needs the distinction
    /// between `null` and `undefined`.
    fn plain_value(tagged: &serde_json::Value) -> serde_json::Value {
        if let Some(entries) = tagged.get("o").and_then(|value| value.as_array()) {
            let mut object = serde_json::Map::new();
            for entry in entries {
                let Some(key) = entry.get("k").and_then(|key| key.as_str()) else {
                    continue;
                };
                let value = entry.get("v").map(Self::plain_value).unwrap_or(json!(null));
                object.insert(key.to_owned(), value);
            }
            return serde_json::Value::Object(object);
        }
        if let Some(items) = tagged.get("a").and_then(|value| value.as_array()) {
            return serde_json::Value::Array(items.iter().map(Self::plain_value).collect());
        }
        for key in ["b", "n", "s"] {
            if let Some(value) = tagged.get(key) {
                return value.clone();
            }
        }
        match tagged.get("v").and_then(|value| value.as_str()) {
            // `undefined`, `NaN` and the infinities have no JSON spelling.
            // Reporting them as null loses information the caller may need,
            // so they stay as their engine name in string form.
            Some("null") | None => json!(null),
            Some(other) => json!(other),
        }
    }

    /// Wait for an internal Boolean predicate within one request/session budget.
    /// Never replace a shared worker merely because this wait expires. A true
    /// result remains true if the bounded follow-up observation is unavailable.
    fn web_wait(&mut self, request: &Request) -> Response {
        let started = Instant::now();
        let Some(source) = request
            .payload
            .get("source")
            .and_then(|v| v.as_str())
            .filter(|source| !source.trim().is_empty())
            .map(str::to_owned)
        else {
            return protocol_error(
                request,
                "web.wait requires a non-empty internal Boolean source expression",
            );
        };
        let Some(timeout_ms) = request.payload.get("timeout_ms").and_then(|v| v.as_u64()) else {
            return protocol_error(request, "web.wait requires an unsigned integer timeout_ms");
        };
        // deadline_ms 0 is unset. delay/40 carries timeout_ms and must not
        // expire while the session page is still being acquired.
        let bounded_ms = if request.deadline_ms == 0 {
            timeout_ms
        } else {
            request.deadline_ms.min(timeout_ms)
        };
        let request_deadline = started
            .checked_add(Duration::from_millis(bounded_ms))
            .unwrap_or(started);
        let (session_id, page) =
            match self.with_session_page_until(request, "web.wait", Some(request_deadline)) {
                Ok(context) => context,
                Err(response) => return response,
            };
        let source = match self.bind_condition_source(request, &session_id, &page, source) {
            Ok(source) => source,
            Err(response) => {
                self.finish_session(&session_id);
                return response;
            }
        };
        let session_remaining = self.sessions.get(&session_id).and_then(|session| {
            session
                .limits
                .remaining_wall_time(session.started.elapsed())
        });
        let budget = crate::wait_contract::remaining_wait_budget(
            request.deadline_ms,
            timeout_ms,
            started.elapsed(),
            session_remaining,
        );
        let wait_deadline = Instant::now()
            .checked_add(budget)
            .unwrap_or_else(Instant::now);
        let result = if budget.as_millis() == 0 {
            Err("timeout: no remaining wait budget".to_string())
        } else {
            // One send/receive budget, without restarting a worker and thereby
            // silently replacing the document the caller intended to wait on.
            match crate::wait_contract::monotonic_ns() {
                Ok(now) => self.engine_call_timed_with_recovery("page.waitForBoolean", json!({
                    "page": page, "source": source,
                    "timeout": budget.as_millis().min(u64::MAX as u128) as u64,
                    "deadline_monotonic_ns": now.saturating_add(budget.as_nanos().min(u64::MAX as u128) as u64),
                }), budget, false),
                Err(error) => Err(format!("wait clock unavailable: {error}")),
            }
        };
        match result {
            Ok(value) if value.get("serialized").and_then(|v| v.get("b")) == Some(&json!(true)) => {
                let waited_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                let observation_budget = wait_deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_secs(2));
                let state = if self.workflow_defer_observation {
                    json!({"status":"deferred","reason":"intermediate workflow step"})
                } else {
                    page_state_envelope(self.observe_page_bounded(
                        &session_id,
                        &page,
                        observation_budget,
                        false,
                    ))
                };
                let document = self
                    .sessions
                    .get(&session_id)
                    .and_then(|session| session.locator_snapshots.get(&page))
                    .map(|snapshot| snapshot.token.clone());
                self.finish_session(&session_id);
                Response::ok(
                    request,
                    json!({
                        "session_id": session_id, "tab_id": page,
                        "document_id": if state["status"] == "available" { document } else { None },
                        "held": true,
                        "waited_ms": waited_ms,
                        "page_state": state,
                        "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
                    }),
                )
            }
            other => {
                let error = other
                    .err()
                    .unwrap_or_else(|| "INVALID_WAIT_PREDICATE".into());
                let (code, message, recovery) = crate::wait_contract::wait_error_detail(&error);
                self.finish_session(&session_id);
                Response::error(
                    request,
                    ErrorObject::new(code, message, request.request_id.clone(), 34, recovery),
                )
            }
        }
    }

    /// Evaluate a page expression and return its serialized, untrusted value.
    /// Read/inspect commands use this primitive; the bounded Boolean wait has
    /// its own operation so setup, evaluation and observation share a deadline.
    fn web_evaluate(&mut self, request: &Request) -> Response {
        let source = request
            .payload
            .get("source")
            .and_then(|value| value.as_str())
            .map(str::to_owned);
        let Some(source) = source else {
            return Response::error(
                request,
                ErrorObject::new(
                    "protocol_violation",
                    "web.evaluate requires a source expression",
                    request.request_id.clone(),
                    30,
                    "pass params.source",
                ),
            );
        };
        match self.with_session_page(request, "web.evaluate") {
            Err(response) => response,
            Ok((session_id, page)) => {
                let source = match self.bind_condition_source(request, &session_id, &page, source) {
                    Ok(source) => source,
                    Err(response) => {
                        self.finish_session(&session_id);
                        return response;
                    }
                };
                match self.engine_call("page.evaluate", json!({ "page": page, "source": source })) {
                    Ok(value) => {
                        // A script can click and send a form as well.
                        self.settle(&page, FIRST_REQUEST_MS, SETTLE_MS);
                        let files = self.take_downloads(request, &session_id, &page);
                        self.finish_session(&session_id);
                        let tagged = value.get("serialized").cloned().unwrap_or(json!(null));
                        let mut result = json!({
                            "session_id": session_id,
                            "value": Self::plain_value(&tagged),
                            "serialized": tagged,
                            "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
                        });
                        if !files.is_empty() {
                            result["downloads"] = json!(files);
                        }
                        Response::ok(request, result)
                    }
                    Err(error) => {
                        self.finish_session(&session_id);
                        if request.payload.get("condition_ref").is_some() {
                            locator_error(request, error)
                        } else {
                            engine_error(request, error, 34)
                        }
                    }
                }
            }
        }
    }

    fn web_structured_dom(&mut self, request: &Request) -> Response {
        match self.with_session_page(request, "web.structured_dom") {
            Err(response) => response,
            Ok((session_id, page)) => {
                let mut structured = request.payload.clone();
                if let Some(object) = structured.as_object_mut() {
                    object.remove("session_id");
                    object.remove("tab_id");
                    object.remove("agent_id");
                }
                let response = match self.engine_call(
                    "page.structuredDom",
                    json!({"page":page,"request":structured}),
                ) {
                    Ok(value) => {
                        let tagged = value.get("serialized").cloned().unwrap_or(json!(null));
                        Self::structured_dom_response(request, &session_id, tagged)
                    }
                    Err(error) => engine_error(request, error, 34),
                };
                self.finish_session(&session_id);
                response
            }
        }
    }

    fn structured_dom_response(
        request: &Request,
        session_id: &str,
        tagged: serde_json::Value,
    ) -> Response {
        let value = Self::plain_value(&tagged);
        let mut response = Response::ok(
            request,
            json!({
                "session_id": session_id,
                "value": value,
                "serialized": tagged,
                "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
            }),
        );
        // find/extract historically travel through web.evaluate. Keep that raw
        // protocol contract while the engine uses a distinct trusted IPC route.
        response.operation = "web.evaluate".into();
        response
    }

    fn bind_condition_source(
        &self,
        request: &Request,
        session_id: &str,
        page: &str,
        source: String,
    ) -> Result<String, Response> {
        let Some(selector) = request.payload.get("condition_ref") else {
            return Ok(source);
        };
        if selector.get("type").and_then(|kind| kind.as_str()) != Some("ref") {
            return Err(protocol_error(
                request,
                "condition_ref requires an observed ref selector",
            ));
        }
        let bound = self.bind_observed_selector(request, session_id, page, selector.clone())?;
        Ok(crate::selector_runtime::observed_ref_condition_source(
            &source, &bound,
        ))
    }

    fn web_history(&mut self, request: &Request, method: &str, operation: &str) -> Response {
        match self.with_session_page(request, operation) {
            Err(response) => response,
            Ok((session_id, page)) => {
                match self.engine_call(method, json!({ "page": page, "timeout": 30_000 })) {
                    Ok(result) => {
                        let url = result.get("url").cloned().unwrap_or(json!(""));
                        self.finish_action_with_page_state(
                            request,
                            &session_id,
                            &page,
                            json!({
                                "session_id": session_id,
                                "url": url,
                                "ok": result.get("ok").cloned().unwrap_or(json!(true)),
                                "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
                            }),
                        )
                    }
                    Err(error) => {
                        self.finish_session(&session_id);
                        engine_error(request, error, 34)
                    }
                }
            }
        }
    }

    // All native target-taking paths must bind refs before the content worker
    // resolves a node. Type/targeted press focus first, but that is not a reason
    // to bypass the same session/page/snapshot validation used by other actions.
    fn bind_observed_selector(
        &self,
        request: &Request,
        session_id: &str,
        page: &str,
        selector: serde_json::Value,
    ) -> Result<serde_json::Value, Response> {
        if selector.get("type").and_then(|value| value.as_str()) != Some("ref") {
            return Ok(selector);
        }
        let Some(ref_number) = selector.get("value").and_then(|value| value.as_u64()) else {
            return Err(protocol_error(
                request,
                "ref selector requires a positive integer value",
            ));
        };
        self.observed_selector(session_id, page, ref_number).ok_or_else(|| {
            locator_error(
                request,
                "STALE_REF: run web.observe and use a ref from its current page snapshot",
            )
        })
    }

    fn observed_selector(&self, session_id: &str, page: &str, reference: u64) -> Option<Value> {
        let snapshot = self.sessions.get(session_id)?.locator_snapshots.get(page)?;
        let known = snapshot.page_id == page && reference > 0 && reference <= snapshot.ref_ceiling;
        known.then(|| {
            json!({
                "type": "css",
                "value": format!("[data-greppy-ref=\"{}:{reference}\"]", snapshot.token),
                "snapshot": snapshot.token,
                "observed_ref": reference,
            })
        })
    }

    /// Click the element that says just the words of a `text=` target, else the
    /// only one that has them within a longer text. Whether it was the latter.
    fn click_what_says(
        &mut self,
        params: serde_json::Value,
        looser: serde_json::Value,
    ) -> (Result<serde_json::Value, String>, bool) {
        let click = "locator.click";
        // Who wants to refuse must not get "Reject and subscribe".
        let is_refusal = crate::consent::is_refusal_target(&params["selector"]);
        let patience = params["absentMs"].as_u64().unwrap_or(ABSENT_TARGET_MS);
        let mut attempt = params.clone();
        attempt["absentMs"] = json!(WHOLE_TEXT_FIRST_MS.min(patience));
        let missing = match self.engine_call(click, attempt.clone()) {
            Err(error) if is_no_match(&error) => error,
            outcome => return (outcome, false),
        };
        attempt["selector"] = looser;
        if is_refusal {
            let selector = &attempt["selector"];
            let named = json!({ "page": params["page"], "selector": selector, "clicked": true });
            let says = self.engine_call("locator.allTextContents", named).ok();
            let says = says.as_ref().and_then(|it| it["values"].as_array());
            let refuses = |text: &Value| text.as_str().is_some_and(crate::consent::is_refusal);
            if !says.is_some_and(|texts| texts.iter().all(refuses)) {
                attempt["selector"] = Value::Null;
            }
        }
        if attempt["selector"].is_null() {
            return (self.engine_call(click, params), false);
        }
        attempt["absentMs"] = json!(0);
        let unclear = match self.engine_call(click, attempt) {
            Err(error) => error,
            clicked => return (clicked, true),
        };
        if patience <= WHOLE_TEXT_FIRST_MS {
            return (Err(missing), false);
        }
        // Nothing or several: the element that says just this may still come.
        let outcome = self.engine_call(click, params);
        let several = !is_no_match(&unclear);
        match outcome {
            Err(error) if several && is_no_match(&error) => (Err(unclear), false),
            outcome => (outcome, false),
        }
    }

    fn web_locator_method(
        &mut self,
        request: &Request,
        method: &str,
        extra: serde_json::Value,
    ) -> Response {
        let started = Instant::now();
        let Some(selector) = request.payload.get("selector").cloned() else {
            return protocol_error(request, &format!("{} requires selector", request.operation));
        };
        match self.with_session_page(request, &request.operation) {
            Err(response) => response,
            Ok((session_id, page)) => {
                let selector =
                    match self.bind_observed_selector(request, &session_id, &page, selector) {
                        Ok(selector) => selector,
                        Err(response) => {
                            if method == "locator.inspect" {
                                self.finish_session(&session_id);
                                return response;
                            }
                            return self.finish_failed_action_with_page_state(
                                request,
                                &session_id,
                                &page,
                                response,
                                started,
                            );
                        }
                    };
                let timeout = request
                    .payload
                    .get("timeout")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(30_000);
                // `open` has done already what this click is for.
                let refuses = method == "locator.click"
                    && crate::consent::is_refusal_target(&selector);
                let is_done = refuses
                    && self
                        .sessions
                        .get(&session_id)
                        .is_some_and(|session| session.refused_consent.contains(&page));
                let absent = if is_done { 300 } else { ABSENT_TARGET_MS };
                let mut params = json!({
                    "page": page,
                    "selector": selector,
                    "timeout": timeout,
                    "absentMs": absent.min(timeout),
                });
                if let Some(object) = extra.as_object() {
                    if let Some(dst) = params.as_object_mut() {
                        for (key, value) in object {
                            dst.insert(key.clone(), value.clone());
                        }
                    }
                }
                if refuses && params["selector"]["type"] == "text" {
                    params["selector"]["whole_control"] = json!(true);
                }
                let looser = (method == "locator.click")
                    .then(|| within_a_longer_text(&params["selector"]))
                    .flatten();
                let (outcome, within) = match looser {
                    None => (self.engine_call(method, params), false),
                    Some(looser) => self.click_what_says(params, looser),
                };
                match outcome {
                    Ok(result) => {
                        if method == "locator.inspect" {
                            self.finish_session(&session_id);
                            let tagged = result.get("serialized").cloned().unwrap_or(json!(null));
                            return Response::ok(
                                request,
                                json!({
                                    "session_id": session_id,
                                    "value": Self::plain_value(&tagged),
                                    "serialized": tagged,
                                    "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
                                }),
                            );
                        }
                        let dispatch = result.get("dispatch").cloned();
                        let mut response = json!({
                            "session_id": session_id,
                            "ok": true,
                            "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
                        });
                        if within {
                            response["target"] =
                                json!("the only element with these words in a longer text");
                        }
                        if let (Some(dispatch), Some(object)) = (dispatch, response.as_object_mut())
                        {
                            object.insert("dispatch".into(), dispatch);
                        }
                        if let (Some(navigation_epoch), Some(object)) = (
                            result.get("navigation_epoch").cloned(),
                            response.as_object_mut(),
                        ) {
                            object.insert("navigation_epoch".into(), navigation_epoch);
                        }
                        self.finish_action_with_page_state(request, &session_id, &page, response)
                    }
                    Err(error) => {
                        let response = locator_error(request, error);
                        let is_absent = |error: &ErrorObject| {
                            error.code == "NO_MATCH" || error.message.contains("lies outside the page")
                        };
                        if is_done && response.error.as_ref().is_some_and(is_absent) {
                            let done = json!({
                                "session_id": session_id,
                                "ok": true,
                                "cookies": "already refused when the page was opened",
                                "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
                            });
                            return self
                                .finish_action_with_page_state(request, &session_id, &page, done);
                        }
                        if method == "locator.inspect" {
                            self.finish_session(&session_id);
                            response
                        } else {
                            self.finish_failed_action_with_page_state(
                                request,
                                &session_id,
                                &page,
                                response,
                                started,
                            )
                        }
                    }
                }
            }
        }
    }

    fn web_fill(&mut self, request: &Request) -> Response {
        let Some(value) = request
            .payload
            .get("value")
            .and_then(|value| value.as_str())
        else {
            return protocol_error(request, "web.fill requires value");
        };
        self.web_locator_method(
            request,
            "locator.fill",
            json!({ "value": value, "editable": true }),
        )
    }

    fn web_select(&mut self, request: &Request) -> Response {
        let Some(value) = request
            .payload
            .get("value")
            .and_then(|value| value.as_str())
        else {
            return protocol_error(request, "web.select requires value");
        };
        self.web_locator_method(request, "locator.selectOption", json!({ "value": value }))
    }

    fn web_type(&mut self, request: &Request) -> Response {
        let started = Instant::now();
        let Some(text) = request
            .payload
            .get("text")
            .and_then(|value| value.as_str())
            .map(str::to_owned)
        else {
            return protocol_error(request, "web.type requires text");
        };
        let Some(selector) = request.payload.get("selector").cloned() else {
            return protocol_error(request, "web.type requires selector");
        };
        match self.with_session_page(request, "web.type") {
            Err(response) => response,
            Ok((session_id, page)) => {
                let selector =
                    match self.bind_observed_selector(request, &session_id, &page, selector) {
                        Ok(selector) => selector,
                        Err(response) => {
                            return self.finish_failed_action_with_page_state(
                                request,
                                &session_id,
                                &page,
                                response,
                                started,
                            );
                        }
                    };
                let timeout = request
                    .payload
                    .get("timeout")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(30_000);
                let focus = self.engine_call(
                    "locator.focus",
                    json!({ "page": page, "selector": selector, "timeout": timeout, "absentMs": ABSENT_TARGET_MS.min(timeout) }),
                );
                if let Err(error) = focus {
                    return self.finish_failed_action_with_page_state(
                        request,
                        &session_id,
                        &page,
                        locator_error(request, error),
                        started,
                    );
                }
                match self.engine_call("page.keyboard.type", json!({ "page": page, "text": text }))
                {
                    Ok(_) => self.finish_action_with_page_state(
                        request,
                        &session_id,
                        &page,
                        json!({
                            "session_id": session_id,
                            "ok": true,
                            "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
                        }),
                    ),
                    Err(error) => self.finish_failed_action_with_page_state(
                        request,
                        &session_id,
                        &page,
                        locator_error(request, error),
                        started,
                    ),
                }
            }
        }
    }

    fn web_press(&mut self, request: &Request) -> Response {
        let started = Instant::now();
        let Some(key) = request
            .payload
            .get("key")
            .and_then(|value| value.as_str())
            .filter(|key| !key.is_empty())
            .map(str::to_owned)
        else {
            return protocol_error(request, "web.press requires key");
        };
        match self.with_session_page(request, "web.press") {
            Err(response) => response,
            Ok((session_id, page)) => {
                if let Some(selector) = request.payload.get("selector").cloned() {
                    let selector =
                        match self.bind_observed_selector(request, &session_id, &page, selector) {
                            Ok(selector) => selector,
                            Err(response) => {
                                return self.finish_failed_action_with_page_state(
                                    request,
                                    &session_id,
                                    &page,
                                    response,
                                    started,
                                );
                            }
                        };
                    let timeout = request
                        .payload
                        .get("timeout")
                        .and_then(|value| value.as_u64())
                        .unwrap_or(30_000);
                    if let Err(error) = self.engine_call(
                        "locator.focus",
                        json!({ "page": page, "selector": selector, "timeout": timeout, "absentMs": ABSENT_TARGET_MS.min(timeout) }),
                    ) {
                        return self.finish_failed_action_with_page_state(
                            request,
                            &session_id,
                            &page,
                            locator_error(request, error),
                            started,
                        );
                    }
                }
                match self.engine_call("page.keyboard.press", json!({ "page": page, "key": key })) {
                    Ok(_) => self.finish_action_with_page_state(
                        request,
                        &session_id,
                        &page,
                        json!({
                            "session_id": session_id,
                            "ok": true,
                            "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
                        }),
                    ),
                    Err(error) => self.finish_failed_action_with_page_state(
                        request,
                        &session_id,
                        &page,
                        locator_error(request, error),
                        started,
                    ),
                }
            }
        }
    }

    fn web_scroll(&mut self, request: &Request) -> Response {
        let started = Instant::now();
        if request.payload.get("selector").is_some() {
            return self.web_locator_method(request, "locator.scrollIntoViewIfNeeded", json!({}));
        }
        let delta_y = request
            .payload
            .get("delta_y")
            .and_then(|value| value.as_i64())
            .unwrap_or(0);
        match self.with_session_page(request, "web.scroll") {
            Err(response) => response,
            Ok((session_id, page)) => {
                match self.engine_call(
                    "page.mouse.wheel",
                    json!({ "page": page, "x": 0, "y": 0, "deltaX": 0, "deltaY": delta_y }),
                ) {
                    Ok(_) => {
                        // The wheel event reaches the DOM, so listeners fire,
                        // but in Servo the viewport is moved by the compositor
                        // rather than by the event. Without this the caller
                        // gets `ok` and a page that never moved. Report where
                        // the viewport actually ended up so a scroll that hit
                        // the bottom is visible rather than silently ignored.
                        let scrolled = self
                            .engine_call(
                                "page.scrollBy",
                                json!({ "page": page, "deltaY": delta_y }),
                            )
                            .map(|value| value["scrollY"].clone())
                            .unwrap_or(json!(null));
                        self.finish_action_with_page_state(
                            request,
                            &session_id,
                            &page,
                            json!({
                                "session_id": session_id,
                                "ok": true,
                                "scroll_y": scrolled,
                                "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
                            }),
                        )
                    }
                    Err(error) => self.finish_failed_action_with_page_state(
                        request,
                        &session_id,
                        &page,
                        locator_error(request, error),
                        started,
                    ),
                }
            }
        }
    }

    fn web_upload(&mut self, request: &Request) -> Response {
        let started = Instant::now();
        let Some(selector) = request.payload.get("selector").cloned() else {
            return protocol_error(request, "web.upload requires selector");
        };
        let css = selector
            .get("type")
            .and_then(|value| value.as_str())
            .filter(|kind| *kind == "css")
            .and_then(|_| selector.get("value").and_then(|value| value.as_str()))
            .map(str::to_owned);
        let Some(css) = css else {
            return protocol_error(request, "web.upload requires a css= TARGET");
        };
        let files = request.payload.get("files").cloned().unwrap_or(json!([]));
        match self.with_session_page(request, "web.upload") {
            Err(response) => response,
            Ok((session_id, page)) => {
                match self.engine_call(
                    "page.setInputFiles",
                    json!({ "page": page, "selector": css, "files": files }),
                ) {
                    Ok(_) => self.finish_action_with_page_state(
                        request,
                        &session_id,
                        &page,
                        json!({
                            "session_id": session_id,
                            "ok": true,
                            "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
                        }),
                    ),
                    Err(error) => self.finish_failed_action_with_page_state(
                        request,
                        &session_id,
                        &page,
                        locator_error(request, error),
                        started,
                    ),
                }
            }
        }
    }

    fn with_session_page(
        &mut self,
        request: &Request,
        operation: &str,
    ) -> Result<(String, String), Response> {
        self.with_session_page_until(request, operation, None)
    }

    fn with_session_page_until(
        &mut self,
        request: &Request,
        operation: &str,
        deadline: Option<Instant>,
    ) -> Result<(String, String), Response> {
        let deadline = match (deadline, self.workflow_deadline) {
            (Some(first), Some(second)) => Some(first.min(second)),
            (first, second) => first.or(second),
        };
        let session_id = request
            .payload
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .or_else(|| request.session_id.clone());
        let Some(session_id) = session_id else {
            return Err(protocol_error(
                request,
                &format!("{operation} requires session_id"),
            ));
        };
        if !self.sessions.contains_key(&session_id) {
            return Err(missing_session(request, &session_id));
        }
        if !self.content.is_running() {
            if deadline.is_some() {
                return Err(engine_error(request, "content worker is unavailable; bounded wait did not restart or replace its document", 33));
            }
            self.recover_content("content worker exited before session operation")
                .map_err(|error| engine_error(request, error, 33))?;
        }
        // An explicit tab is a scoped target, not a request to silently use or
        // switch the session's active page. Validate ownership before any work.
        let requested_page = match request.payload.get("tab_id") {
            None => None,
            Some(value) => {
                let Some(tab) = value.as_str().filter(|tab| !tab.is_empty()) else {
                    return Err(protocol_error(request, "tab_id must be a non-empty string"));
                };
                let known = self
                    .sessions
                    .get(&session_id)
                    .is_some_and(|session| session.owns_tab(tab));
                if !known {
                    let mut error = ErrorObject::new(
                        "TAB_NOT_FOUND",
                        "the requested tab does not belong to this session (or was reset)",
                        request.request_id.clone(),
                        30,
                        "run greppy web tab list --session SID and use a tab from that session",
                    );
                    error.session_id = Some(session_id.clone());
                    return Err(Response::error(request, error));
                }
                Some(tab.to_owned())
            }
        };
        let requested_page =
            requested_page.or_else(|| self.tab_of_reference(request, &session_id));
        let mut content_rss = sample_rss_bytes(self.content.pid());
        let controller_rss = sample_rss_bytes(self.controller.pid());
        if crate::limits::should_recycle_content(
            content_rss,
            crate::limits::effective_cpu_count(),
            crate::limits::max_ram_bytes(),
        ) && matches!(operation, "web.read" | "web.search" | "web.goto")
            // Without an address it is the open page that is to be read.
            && (operation != "web.read"
                || request.payload.get("url").is_some_and(Value::is_string))
        {
            let limit = crate::limits::content_rss_recycle_bytes(
                crate::limits::effective_cpu_count(),
                crate::limits::max_ram_bytes(),
            )
            .unwrap_or(content_rss);
            // The page that makes way for the one asked for.
            let leaving = requested_page.clone().or_else(|| {
                let session = self.sessions.get(&session_id)?;
                session.page_id.clone()
            });
            if let Err(error) =
                self.recycle_content_keeping_session(&session_id, &leaving, content_rss, limit)
            {
                self.finish_session(&session_id);
                return Err(engine_error(request, error, 34));
            }
            content_rss = sample_rss_bytes(self.content.pid());
        }
        let wall_time_error = self.sessions.get_mut(&session_id).and_then(|session| {
            session.peak_rss_bytes = session.peak_rss_bytes.max(content_rss);
            if let Err(message) = session.begin_operation(&request.request_id) {
                Some(("engine", message))
            } else if let Err(message) = session.limits.check_wall_time(session.started.elapsed()) {
                let _ = session.transition(SessionState::Failed);
                Some(("wall_limit", message))
            } else if let Err(message) = session.limits.check_content_rss(content_rss) {
                let _ = session.transition(SessionState::Failed);
                Some(("limit", message))
            } else if let Err(message) = session.limits.check_controller_memory(controller_rss) {
                let _ = session.transition(SessionState::Failed);
                Some(("limit", message))
            } else if let Err(message) = session.limits.check_cpu_time(
                Duration::from_nanos(session.navigation_content_cpu_ns),
                session.limits.content_cpu_time,
                "content",
            ) {
                Some(("budget", message))
            } else if let Err(message) = session.limits.check_cpu_time(
                Duration::from_nanos(session.navigation_controller_cpu_ns),
                session.limits.controller_cpu_time,
                "controller",
            ) {
                Some(("budget", message))
            } else {
                None
            }
        });
        match wall_time_error {
            Some(("engine", message)) => return Err(engine_error(request, message, 38)),
            Some(("wall_limit", message)) => {
                // A session's elapsed-time quota says nothing about shared
                // worker health, regardless of which operation discovers it.
                // Refuse the expired session without destroying live tabs.
                return Err(limit_error(request, message));
            }
            Some(("budget", message)) => {
                if let Some(session) = self.sessions.get_mut(&session_id) {
                    release_navigation_budget(session);
                }
                return Err(limit_error(request, message));
            }
            Some(("limit", message)) => {
                let _ = self.recover_content(&format!("wall time exceeded: {message}"));
                return Err(limit_error(request, message));
            }
            Some(_) => unreachable!(),
            None => {}
        }
        let page_hint = requested_page.or_else(|| {
            self.sessions
                .get(&session_id)
                .and_then(|session| session.page_id.clone())
        });
        let page_hint = if let Some(tab) = page_hint {
            match self.prepare_requested_tab(&session_id, &tab) {
                Ok(page) => page,
                Err(error) => {
                    self.finish_session(&session_id);
                    return Err(engine_error(request, error, 34));
                }
            }
        } else {
            None
        };
        let page = match page_hint {
            Some(page) => page,
            None => {
                if let Some(message) = self.room_for_another_page(&session_id) {
                    return Err(limit_error(request, message));
                }
                if deadline.is_some() {
                    self.finish_session(&session_id);
                    return Err(protocol_error(
                        request,
                        "web.wait requires an existing page; open or select a tab first",
                    ));
                }
                match self.open_session_page(&session_id) {
                    Ok(page) => page,
                    Err(error) => {
                        self.finish_session(&session_id);
                        return Err(engine_error(request, error, 34));
                    }
                }
            }
        };
        let profile = self
            .sessions
            .get(&session_id)
            .map(|session| session.profile)
            .unwrap_or(NetworkProfile::Research);
        let profile_result = if let Some(end) = deadline {
            let remaining = end.saturating_duration_since(Instant::now());
            let remaining = self
                .sessions
                .get(&session_id)
                .map(|session| {
                    session
                        .limits
                        .operation_budget(session.started.elapsed(), remaining)
                })
                .unwrap_or(Duration::ZERO);
            if remaining < Duration::from_millis(1) {
                Err("timeout: no remaining wait setup budget".into())
            } else {
                self.engine_call_timed_with_recovery(
                    "session.setProfile",
                    json!({"page":page,"profile":profile.as_str(),"record_memory_bytes":self.record_memory_limit(&session_id),"__download_session":session_id.clone(),"max_download_bytes":self.download_byte_limit(&session_id)}),
                    remaining,
                    false,
                )
            }
        } else {
            self.apply_session_profile(&session_id, &page)
        };
        if let Err(error) = profile_result {
            self.finish_session(&session_id);
            if deadline.is_some() {
                let (code, message, recovery) = crate::wait_contract::wait_error_detail(&error);
                return Err(Response::error(
                    request,
                    ErrorObject::new(code, message, request.request_id.clone(), 34, recovery),
                ));
            }
            return Err(engine_error(request, error, 34));
        }
        Ok((session_id, page))
    }

    /// The tab that the reference of this request comes from. It becomes the
    /// active one: `click @204` works where `@204` was seen.
    fn tab_of_reference(&mut self, request: &Request, session_id: &str) -> Option<String> {
        let target = ["selector", "condition_ref"]
            .iter()
            .filter_map(|key| request.payload.get(*key))
            .find(|target| target["type"] == "ref")?;
        let reference = target["value"].as_u64()?;
        let session = self.sessions.get_mut(session_id)?;
        let (_, tab) = session.ref_pages.range(reference..).next()?;
        let tab = tab.clone();
        let is_spare = |tab: &String| session.spare_tabs.contains(tab);
        let is_beside = is_spare(&tab) || session.page_id.as_ref().is_some_and(is_spare);
        // A tab the caller opened itself is one it can also name.
        if !is_beside || session.page_id.as_ref() == Some(&tab) || !session.tabs.contains(&tab) {
            return None;
        }
        session.page_id = Some(tab.clone());
        Some(tab)
    }

    /// A tab for what this request loads, where the caller has not seen the
    /// page it would replace: an agent that sends two `open` at once gets the
    /// references of both, and those of the first have to stay good.
    fn tab_beside_unseen_page(
        &mut self,
        request: &Request,
        session_id: &str,
        page: &str,
    ) -> Option<String> {
        let session = self.sessions.get(session_id)?;
        let (at, serial) = session.shown?;
        let is_unseen = serial != self.serial
            && (self.asked < at || request.operation == "web.search");
        if !is_unseen || !session.locator_snapshots.contains_key(page) {
            if request.operation == "web.goto" {
                self.close_spare_tabs(session_id, page);
            }
            return None;
        }
        if request.payload.get("tab_id").is_some() {
            return None;
        }
        let session = self.sessions.get_mut(session_id)?;
        if !session.tabs.iter().any(|id| id == page) {
            session.tabs.push(page.to_owned());
        }
        let is_only_tab = session.tabs.len() == 1;
        // Room is made by putting the oldest page away, which may be this one.
        if self.room_for_another_page(session_id).is_some() {
            return None;
        }
        let session = self.sessions.get(session_id)?;
        let context = session.engine_context_id.clone();
        let opened = self.engine_call("context.newPage", json!({ "context": context })).ok()?;
        let tab = opened["page"].as_str()?.to_owned();
        if self.apply_session_profile(session_id, &tab).is_err() {
            let _ = self.engine_call("page.close", json!({ "page": tab }));
            return None;
        }
        let session = self.sessions.get_mut(session_id)?;
        session.tabs.push(tab.clone());
        session.page_id = Some(tab.clone());
        if is_only_tab {
            session.spare_tabs.push(page.to_owned());
        }
        session.spare_tabs.push(tab.clone());
        crate::object_usage::reconcile(session);
        Some(tab)
    }

    fn close_spare_tabs(&mut self, session_id: &str, but: &str) {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return;
        };
        for tab in std::mem::take(&mut session.spare_tabs) {
            if tab != but {
                self.close_tab(session_id, &tab);
            }
        }
    }

    /// Closes a tab and returns those that are left.
    fn close_tab(&mut self, session_id: &str, tab: &str) -> Vec<String> {
        let mut remaining = Vec::new();
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.tabs.retain(|id| id != tab);
            session.locator_snapshots.remove(tab);
            session.objects.forget_page(tab);
            crate::object_usage::reconcile(session);
            if session.page_id.as_deref() == Some(tab) {
                session.page_id = session.tabs.last().cloned();
            }
            remaining = session.tabs.clone();
        }
        // Closing the last tab would leave the session without a page; the
        // next operation recreates one on demand.
        let _ = self.engine_call("page.close", json!({ "page": tab }));
        remaining
    }

    /// Closes the tab that a text was read in, and goes back to the page that
    /// was open beside it.
    fn leave_reading_tab(&mut self, session_id: &str, beside: Option<&str>, tab: &str) {
        let Some(beside) = beside else { return };
        self.close_tab(session_id, tab);
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.spare_tabs.retain(|id| id != tab);
            session.page_id = Some(beside.to_owned());
        }
    }

    /// Create the session's page in the current content worker.
    fn open_session_page(&mut self, session_id: &str) -> Result<String, String> {
        let storage_key = self
            .sessions
            .get(session_id)
            .and_then(|session| session.persistent_profile.as_ref())
            .map(|name| format!("persistent-{name}"))
            .unwrap_or_else(|| format!("ephemeral-{session_id}"));
        let result = self.engine_call(
            "session.ensurePage",
            json!({ "session": session_id, "storage_key": storage_key }),
        )?;
        let page = result
            .get("page")
            .and_then(|value| value.as_str())
            .ok_or("session has no page")?
            .to_owned();
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.page_id = Some(page.clone());
            session.engine_context_id = result
                .get("context")
                .and_then(|value| value.as_str())
                .map(str::to_owned);
            crate::object_usage::note_default_page(session);
        }
        Ok(page)
    }

    fn apply_session_profile(
        &mut self,
        session_id: &str,
        page: &str,
    ) -> Result<serde_json::Value, String> {
        let profile = self
            .sessions
            .get(session_id)
            .map(|session| session.profile)
            .unwrap_or(NetworkProfile::Research);
        self.engine_call(
            "session.setProfile",
            json!({ "page": page, "profile": profile.as_str(), "record_memory_bytes": self.record_memory_limit(session_id), "__download_session": session_id, "max_download_bytes": self.download_byte_limit(session_id) }),
        )
    }

    /// The text of the page as it is shown now.
    fn page_text(
        &mut self,
        session_id: &str,
        page: &str,
        request: &Request,
        attempt: u64,
    ) -> Result<String, Response> {
        let max_transfer_bytes = self
            .sessions
            .get(session_id)
            .map(|session| {
                session
                    .limits
                    .max_artifact_bytes
                    .saturating_sub(session.artifact_bytes)
            })
            .ok_or_else(|| engine_error(request, "session disappeared", 39))?;
        let transfer_root = self
            .content
            .temp_dir()
            .map(Path::to_owned)
            .ok_or_else(|| engine_error(request, "content transfer root unavailable", 39))?;
        let transfer_capability = self.content.capability().to_owned();
        let transfer = ArtifactTransfer::begin(
            &transfer_root,
            &format!("{session_id}:{}:{attempt}", request.request_id),
        )
        .map_err(|error| engine_error(request, error.to_string(), 39))?;
        let transfer_result = self
            .engine_call(
                "page.textToFile",
                json!({
                    "page": page,
                    "path": transfer.path(),
                    "capability": transfer_capability,
                    "max_bytes": max_transfer_bytes,
                }),
            )
            .map_err(|error| engine_error(request, error, 34))?;
        let transfer_bytes = transfer_result
            .get("byte_count")
            .and_then(|value| value.as_u64())
            .ok_or_else(|| engine_error(request, "page.textToFile missing byte_count", 39))?;
        let transfer_digest = transfer_result
            .get("digest")
            .and_then(|value| value.as_str())
            .ok_or_else(|| engine_error(request, "page.textToFile missing digest", 39))?;
        transfer
            .read_verified(transfer_bytes, transfer_digest)
            .map_err(|error| engine_error(request, error.to_string(), 39))
            .and_then(|bytes| {
                String::from_utf8(bytes)
                    .map_err(|error| engine_error(request, error.to_string(), 39))
            })
    }

    fn navigate_and_extract(
        &mut self,
        session_id: &str,
        page: &str,
        url: &str,
        request: &Request,
    ) -> Result<serde_json::Value, Response> {
        let profile = self
            .sessions
            .get(session_id)
            .map(|session| session.profile)
            .unwrap_or(NetworkProfile::Research);
        if let UrlDecision::Deny { reason } = decide_url(profile, url) {
            return Err({
                let mut error = ErrorObject::new(
                    "policy_denied",
                    format!("{reason}: {}", redact_secrets(url)),
                    request.request_id.clone(),
                    36,
                    policy_recovery(reason),
                );
                error.session_id = Some(session_id.to_owned());
                Response::error(request, error)
            });
        }
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.begin_navigation();
            if let Err(message) = session
                .limits
                .check_requests(session.requests.saturating_add(1))
            {
                return Err(limit_error(request, message));
            }
            // The document is not aborted when the budget is already tight.
            // Side resources are dropped instead; the text comes back degraded.
            session.requests = session.requests.saturating_add(1);
        }
        let text_mode = crate::text_mode::is_text_read(&request.operation);
        let mut goto_params = json!({ "page": page, "url": url });
        if let Some(session) = self.sessions.get(session_id) {
            goto_params["networkBudget"] = json!(session.limits.max_network_bytes);
        }
        if text_mode {
            // Do not wait for images and the load event. On one core that
            // wait ran to the 30s engine timeout (exit 34) on JS-heavy pages.
            goto_params["textOnly"] = json!(true);
            goto_params["waitUntil"] = json!("domcontentloaded");
            // No default clock. A short timeout made 512 MiB hosts return a
            // different page than 4 GiB hosts. --deadline is the optional stop.
        }
        let mut partial_reason: Option<String> = None;
        let as_shown = request.operation == "web.read"
            && request.payload.get("url").is_none_or(serde_json::Value::is_null);
        if !as_shown {
            // Messages of the pages read before would count against this one.
            let _ = self.engine_call("page.clearConsoleMessages", json!({ "page": page }));
        }
        let arrival = if as_shown {
            Ok((page.to_owned(), json!({})))
        } else {
            self.goto_past_a_stuck_page(session_id, page.to_owned(), goto_params)
        };
        let mut arrival_status = None;
        let (page, error) = match arrival {
            Ok((page, arrived)) => {
                arrival_status = arrived["status"].as_u64();
                if arrived["stillLoading"] == json!(true) {
                    partial_reason = Some(crate::text_mode::SILENT_PART.to_owned());
                }
                (page, None)
            }
            Err(error) => (page.to_owned(), Some(error)),
        };
        let page = page.as_str();
        if let Some(error) = error {
            if crate::text_mode::incomplete_worker_frame(&error)
                || error.contains("died while reading")
            {
                return Err(engine_error(
                    request,
                    crate::text_mode::worker_frame_message(),
                    34,
                ));
            }
            // The page still shows what was there before; that text belongs to
            // another address.
            let answered = !error.contains(crate::text_mode::SilentHosts::NO_ANSWER);
            if answered && crate::text_mode::degrade_reason(&error).is_some() {
                partial_reason = Some(error);
            } else {
                return Err(engine_error(request, error, 34));
            }
        }
        if let Err(response) = self.apply_page_record_limits(session_id, page, request) {
            let message = response
                .error
                .as_ref()
                .map(|error| error.message.to_string())
                .unwrap_or_default();
            if crate::text_mode::degrade_reason(&message).is_some() {
                partial_reason = Some(message);
            } else {
                return Err(response);
            }
        }
        let mut text = self.page_text(session_id, page, request, 0)?;
        // Many pages are built by their scripts only after they have loaded.
        let arrived_empty = !as_shown && partial_reason.is_none();
        for attempt in 1..=16 {
            if !arrived_empty || !text.trim().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50 * attempt.min(8)));
            text = self.page_text(session_id, page, request, attempt)?;
        }
        let tree = self
            .engine_call(
                "page.observe",
                json!({ "page": page, "metadata_only": true }),
            )
            .map_err(|error| engine_error(request, error, 34))?;
        let recorded = self
            .engine_call("page.requests", json!({ "page": page, "documents_only": true }))
            .unwrap_or_else(|_| json!({ "requests": [] }));
        let http_status = self.http_status_of(page, &tree["url"]).or(arrival_status);
        if text.trim().is_empty() {
            if let Some(reason) = &partial_reason {
                if crate::text_mode::degrade_reason(reason).is_none() {
                    return Err(engine_error(request, reason.clone(), 34));
                }
            }
        }
        let (fitted, framed) = crate::text_mode::cap_text_for_frame(&text);
        let text = fitted.to_owned();
        let mut reason_code = partial_reason
            .as_deref()
            .and_then(crate::text_mode::degrade_reason)
            .unwrap_or("")
            .to_owned();
        if framed {
            reason_code = "frame".to_owned();
        }
        let degraded = partial_reason.is_some() || framed;
        if degraded && reason_code.is_empty() {
            reason_code = "session_limit".to_owned();
        }
        let title = tree
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let stored = self.store_bytes(
            request,
            session_id,
            text.as_bytes(),
            "text/plain",
            &request.operation,
            false,
        )?;
        let file = self
            .take_downloads(request, session_id, page)
            .into_iter()
            .next();
        let mut source = model_facing_source(
            json!({
                "requested_url": redact_secrets(url),
                "final_url": tree.get("url").and_then(|value| value.as_str()).map(redact_secrets),
                "redirect_chain": redirect_chain(url, tree.get("url"), recorded.get("requests"))
                    .into_iter()
                    .map(|hop| redact_secrets(&hop))
                    .collect::<Vec<_>>(),
                "retrieved_at": stored.timestamp,
                "title": title,
                "media_type": "text/html",
                "text": text,
                "digest": stored.digest.hex,
                "artifact_digest": stored.digest.hex,
                "http_status": http_status,
                "classification": "original",
                "degraded": degraded,
                "reason": if degraded { Some(reason_code) } else { None },
                "partial": degraded,
                "partial_reason": partial_reason,
                "content_refused": tree.get("content_refused"),
                "session_id": session_id,
                "operation_id": request.request_id,
                "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
            }),
            &stored,
        )
        .map_err(|error| engine_error(request, error, 39))?;
        if source["text_truncated"] == json!(true) {
            // The request id opens nothing, so name the command that does.
            source["full_text_command"] = json!(format!(
                "greppy web artifact export {} --session {session_id} --to FILE",
                stored.digest.hex
            ));
        }
        if let Some(file) = file {
            source["file"] = file;
        }
        Ok(source)
    }

    fn store_bytes(
        &mut self,
        request: &Request,
        session_id: &str,
        bytes: &[u8],
        media_type: &str,
        operation: &str,
        sensitive: bool,
    ) -> Result<crate::artifacts::ArtifactManifest, Response> {
        if let Some(session) = self.sessions.get_mut(session_id) {
            if let Err(message) = session
                .limits
                .check_artifact_bytes(session.artifact_bytes, bytes.len() as u64)
            {
                return Err(limit_error(request, message));
            }
            session.artifact_bytes = session.artifact_bytes.saturating_add(bytes.len() as u64);
        }
        self.store
            .put(
                bytes,
                media_type,
                session_id,
                &self.run_id,
                &format!("{operation}:{}", request.request_id),
                sensitive,
            )
            .map_err(|error| engine_error(request, error.to_string(), 39))
    }

    fn store_trace_archives(
        &mut self,
        request: &Request,
        session_id: &str,
        result: &serde_json::Value,
    ) -> StoredTraceArchives {
        let mut artifacts = Vec::new();
        let mut exports = Vec::new();
        let Some(archives) = result
            .get("trace_archives")
            .and_then(|value| value.as_array())
        else {
            return StoredTraceArchives {
                artifacts,
                exports,
                warning: None,
            };
        };
        for archive in archives {
            let Some(encoded) = archive.get("encoded").and_then(|value| value.as_str()) else {
                continue;
            };
            let bytes = match decode_base64(encoded) {
                Ok(bytes) => bytes,
                Err(error) => return StoredTraceArchives::failed(artifacts, exports, error),
            };
            let manifest = match self.store_bytes(
                request,
                session_id,
                &bytes,
                "application/zip",
                "web.run.trace",
                true,
            ) {
                Ok(manifest) => manifest,
                Err(response) => {
                    let warning = response
                        .error
                        .map(|error| error.message.to_string())
                        .unwrap_or_else(|| "trace archive storage failed".into());
                    return StoredTraceArchives::failed(artifacts, exports, warning);
                }
            };
            let digest = manifest.digest.hex;
            let requested_path = archive
                .get("requested_path")
                .and_then(|value| value.as_str())
                .filter(|path| !path.is_empty());
            if let Some(path) = requested_path {
                exports.push(json!({"id":digest.clone(),"path":path}));
            }
            artifacts.push(json!({"id":digest.clone(),"digest":digest,"byte_count":manifest.byte_count,"media_type":manifest.media_type,"sensitive":true,"requested_path":requested_path}));
        }
        StoredTraceArchives {
            artifacts,
            exports,
            warning: None,
        }
    }

    fn web_trace_start(&mut self, request: &Request) -> Response {
        let Some(session_id) = request
            .payload
            .get("session_id")
            .and_then(|v| v.as_str())
            .or(request.session_id.as_deref())
        else {
            return protocol_error(request, "web.trace.start requires session_id");
        };
        let Some(session) = self.sessions.get_mut(session_id) else {
            return missing_session(request, session_id);
        };
        if session.trace.is_some() {
            return protocol_error(request, "a trace is already recording for this session");
        }
        match crate::playwright_trace::TraceRecorder::new() {
            Ok(trace) => {
                session.trace = Some(trace);
                Response::ok(
                    request,
                    json!({"session_id":session_id,"schema_version":crate::playwright_trace::TRACE_SCHEMA_VERSION}),
                )
            }
            Err(error) => engine_error(request, error, 39),
        }
    }

    fn web_trace_stop(&mut self, request: &Request) -> Response {
        let Some(session_id) = request
            .payload
            .get("session_id")
            .and_then(|v| v.as_str())
            .or(request.session_id.as_deref())
            .map(str::to_owned)
        else {
            return protocol_error(request, "web.trace.stop requires session_id");
        };
        let Some(trace) = self
            .sessions
            .get_mut(&session_id)
            .and_then(|s| s.trace.take())
        else {
            return protocol_error(request, "no trace is recording for this session");
        };
        let bytes = trace.finish();
        match self.store_bytes(
            request,
            &session_id,
            &bytes,
            "application/zip",
            "web.trace.stop",
            true,
        ) {
            Ok(manifest) => {
                let digest = manifest.digest.hex;
                let artifact = json!({"id":digest.clone(),"digest":digest,"byte_count":manifest.byte_count,"media_type":manifest.media_type,"sensitive":true});
                let mut response = Response::ok(
                    request,
                    json!({"session_id":session_id,"artifact":artifact.clone(),"schema_version":crate::playwright_trace::TRACE_SCHEMA_VERSION}),
                );
                response.artifacts.push(artifact);
                response
            }
            Err(response) => response,
        }
    }

    fn search_url(&self, query: &str) -> String {
        if let Some(endpoint) = &self.search_endpoint {
            if endpoint.contains('?') {
                format!("{endpoint}&q={}", urlencoding(query))
            } else {
                format!("{endpoint}?q={}", urlencoding(query))
            }
        } else {
            format!("https://html.duckduckgo.com/html/?q={}", urlencoding(query))
        }
    }

    fn engine_call(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        self.engine_call_timed(method, params, Duration::from_secs(60))
    }

    fn engine_call_timed(
        &mut self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        self.engine_call_timed_with_recovery(method, params, timeout, true)
    }

    /// The call, once more after a file that came in place of a page is shown.
    fn engine_call_timed_with_recovery(
        &mut self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
        recover_worker: bool,
    ) -> Result<serde_json::Value, String> {
        if !matches!(method, "page.observe" | "page.textToFile") {
            return self.engine_call_once(method, params, timeout, recover_worker);
        }
        let end = Instant::now() + timeout;
        let mut result = self.engine_call_once(method, params.clone(), timeout, recover_worker)?;
        for _ in 0..3 {
            let file = &result["unread_file"];
            if file.is_null() {
                return Ok(result);
            }
            let patience = end.saturating_duration_since(Instant::now());
            let shown = self.read_file(file, patience);
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // Not shown as unreadable: the next call may take its time.
                return Err("timeout: a file came in place of the page, and there was no time left to read it".to_owned());
            }
            let show = json!({
                "page": params["page"], "id": file["id"], "name": file["name"],
                "shown": shown,
            });
            self.engine_call_once("page.showFile", show, left, recover_worker)?;
            let left = end.saturating_duration_since(Instant::now());
            result = self.engine_call_once(method, params.clone(), left, recover_worker)?;
        }
        Err("the page is replaced by one file after the other".to_owned())
    }

    fn read_file(&self, file: &Value, patience: Duration) -> crate::files::Shown {
        let name = file["name"].as_str().unwrap_or("download");
        let read = || -> io::Result<crate::files::Shown> {
            use std::os::unix::fs::OpenOptionsExt;
            let folder = self
                .content
                .temp_dir()
                .ok_or_else(|| io::Error::other("no copy was kept"))?;
            let path = file["path"].as_str().ok_or_else(|| {
                io::Error::other(file["failure"].as_str().unwrap_or("no copy was kept").to_owned())
            })?;
            // Only what this browser has stored itself.
            let path = std::path::Path::new(path).canonicalize()?;
            let opened = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)?;
            if !path.starts_with(folder.canonicalize()?) || !opened.metadata()?.is_file() {
                return Err(io::Error::other("it is not where files are kept"));
            }
            let patience = self.workflow_deadline.map_or(patience, |deadline| {
                patience.min(deadline.saturating_duration_since(Instant::now()))
            });
            crate::file_reader::read(name, opened, patience)
        };
        read().unwrap_or_else(|error| crate::files::Shown {
            note: format!("File {name}. It was not stored: {error}"),
            pages: Vec::new(),
            headings: Vec::new(),
        })
    }

    fn engine_call_once(
        &mut self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
        recover_worker: bool,
    ) -> Result<serde_json::Value, String> {
        let started = Instant::now();
        let timeout = self.workflow_deadline.map_or(timeout, |deadline| {
            timeout.min(deadline.saturating_duration_since(started))
        });
        if self.workflow_deadline.is_some() && timeout.as_millis() == 0 {
            return Err("timeout: workflow request budget exhausted before engine dispatch".into());
        }
        let recover_worker = recover_worker && self.workflow_deadline.is_none();
        let mut params = params;
        if self.workflow_deadline.is_some() {
            if let Some(object) = params.as_object_mut() {
                let budget_ms = timeout.as_millis().min(u64::MAX as u128) as u64;
                let operation_ms = object
                    .get("timeout")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(budget_ms);
                object.insert("timeout".into(), json!(operation_ms.min(budget_ms)));
            }
        }
        if !self.content.is_running() {
            let detail = self.content.death_detail();
            if !recover_worker {
                return Err("content worker is unavailable; observation did not restart it".into());
            }
            self.recover_content("content worker exited")?;
            return Err(worker_restarted_message(detail));
        }
        self.content
            .prepare_engine_params(method, &mut params)
            .map_err(|error| error.to_string())?;
        let request_id = self.next_engine_id.fetch_add(1, Ordering::Relaxed);
        let stale = self.content.discard_stale_engine_results();
        if stale > 0 {
            self.run_control
                .discarded_engine_results
                .fetch_add(stale, Ordering::Relaxed);
        }
        if let Err(error) = self.content.send_timeout(
            &Message::engine_call(request_id, method.to_owned(), params),
            timeout,
        ) {
            let message = error.to_string();
            // Refused before any byte is written, so the worker protocol is
            // still aligned. Restarting here would drop the live page.
            if recover_worker && !message.contains("encoded frame length") {
                let _ = self.recover_content(&format!("content send failed: {message}"));
            }
            return Err(message);
        }
        // Diagnostic reads spend one bounded budget across send and receive.
        // Preserve the existing ordinary-call contract in this scoped change.
        let deadline = if recover_worker {
            Instant::now() + timeout
        } else {
            started + timeout
        };
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!("timed out after {timeout:?} waiting for {method}"));
            }
            // A worker can die immediately after the liveness check above.  Do not
            // then hold the request hostage for the full engine timeout: poll the
            // protocol reader in small slices so child death is observed before the
            // client-side request deadline expires.
            let poll = remaining.min(Duration::from_millis(50));
            match self.content.recv(poll) {
                Ok(Message::EngineResult {
                    request_id: got,
                    ok,
                    result,
                    error,
                    ..
                }) if got == request_id => {
                    return if ok {
                        Ok(result)
                    } else {
                        Err(error.unwrap_or_else(|| "engine call failed".to_owned()))
                    };
                }
                Ok(Message::EngineResult {
                    request_id: got,
                    ok,
                    error,
                    ..
                }) => {
                    self.run_control
                        .discarded_engine_results
                        .fetch_add(1, Ordering::Relaxed);
                    if crate::supervisor::phase_trace_enabled() {
                        eprintln!("web-runtime: discarded unmatched EngineResult id={got} want={request_id} ok={ok} err={error:?}"
                    );
                    }
                }
                Ok(other) => return Err(format!("unexpected content message {other:?}")),
                Err(error) => {
                    if error.kind() == io::ErrorKind::TimedOut {
                        if !self.content.is_running() {
                            let detail = self.content.death_detail();
                            if !recover_worker {
                                return Err("content worker exited during observation; it was not restarted".into());
                            }
                            self.recover_content("content worker exited while handling request")?;
                            return Err(worker_restarted_message(detail));
                        }
                        continue;
                    }
                    let died = !self.content.is_running();
                    let detail = self.content.death_detail();
                    let message = error.to_string();
                    let frame_died = crate::text_mode::incomplete_worker_frame(&message);
                    if recover_worker && (died || frame_died) {
                        let _ = self.recover_content(&format!("content worker: {message}"));
                    } else if recover_worker {
                        let _ = self.recover_content(&format!("content worker: {message}"));
                    }
                    if died || frame_died {
                        let detail = detail.or_else(|| {
                            frame_died.then(|| crate::text_mode::worker_frame_message().to_owned())
                        });
                        return Err(worker_restarted_message(detail));
                    }
                    return Err(message);
                }
            }
        }
    }

    fn download_byte_limit(&self, session_id: &str) -> u64 {
        self.sessions.get(session_id).map(|session| session.limits.max_download_bytes).unwrap_or(0)
    }

    fn record_memory_limit(&self, session_id: &str) -> u64 {
        self.sessions.get(session_id).map(|session| session.limits.content_rss_bytes)
            .unwrap_or_else(|| crate::limits::SessionLimits::default().content_rss_bytes)
    }

    fn apply_page_record_limits(
        &mut self,
        session_id: &str,
        page: &str,
        request: &Request,
    ) -> Result<(), Response> {
        let usage = self
            .engine_call("page.recordUsage", json!({ "page": page }))
            .map_err(|error| engine_error(request, error, 34))?;
        let usage = serde_json::from_value(usage)
            .map_err(|error| engine_error(request, format!("invalid record usage: {error}"), 34))?;
        match apply_record_limits(&mut self.sessions, session_id, &usage) {
            Ok(()) => Ok(()),
            Err(message) => Err(limit_error(request, message)),
        }
    }

    fn ensure_workers(&mut self) {
        if !self.content.is_running() {
            let _ = self.recover_content("content worker exited");
        }
        if !self.controller.is_running() {
            let _ = self.recover_controller("controller worker exited");
        }
    }

    fn record_crash(&mut self, worker: &str, reason: &str, recovered: bool) {
        let reason = redact_secrets(reason);
        let reason = if reason.len() > 4096 {
            format!("{} [truncated]", reason.chars().take(1024).collect::<String>())
        } else {
            reason
        };
        self.last_crash = Some(reason.clone());
        let recovered_at_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0);
        if self.crash_receipts.len() == 64 {
            self.crash_receipts.remove(0);
        }
        self.crash_receipts.push(json!({
            "kind": "worker_crash",
            "worker": worker,
            "reason": reason,
            "recovered": recovered,
            "recovered_at_unix_ms": recovered_at_unix_ms,
        }));
    }

    fn recover_controller(&mut self, reason: &str) -> Result<(), String> {
        let token = match random_token() {
            Ok(token) => token,
            Err(error) => {
                self.record_crash("controller", reason, false);
                return Err(error.to_string());
            }
        };
        let mut controller = match WorkerProcess::spawn(WorkerKind::Controller, token) {
            Ok(controller) => controller,
            Err(error) => {
                self.record_crash("controller", reason, false);
                return Err(error.to_string());
            }
        };
        if let Err(error) = controller.handshake() {
            self.record_crash("controller", reason, false);
            return Err(error.to_string());
        }
        self.controller.kill_tree();
        self.controller = controller;
        self.run_control
            .controller_pid
            .store(self.controller.pid(), Ordering::Relaxed);
        self.run_control
            .controller_generation
            .fetch_add(1, Ordering::Relaxed);
        self.record_crash("controller", reason, true);
        Ok(())
    }

    fn replace_content_worker(&mut self, reason: &str) -> Result<(u32, u32, u64), String> {
        let pid_before = self.content.pid();
        let token = match random_token() {
            Ok(token) => token,
            Err(error) => {
                self.record_crash("content", reason, false);
                return Err(error.to_string());
            }
        };
        let mut content = match WorkerProcess::spawn_with_persistent_profiles(
            WorkerKind::Content,
            token,
            Some(persistent_profiles_root()),
        ) {
            Ok(content) => content,
            Err(error) => {
                self.record_crash("content", reason, false);
                return Err(error.to_string());
            }
        };
        if let Err(error) = content.handshake() {
            self.record_crash("content", reason, false);
            return Err(error.to_string());
        }
        self.content.kill_tree();
        self.content = content;
        self.run_control
            .content_pid
            .store(self.content.pid(), Ordering::Relaxed);
        let generation = self
            .run_control
            .content_generation
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        self.record_crash("content", reason, true);
        Ok((pid_before, self.content.pid(), generation))
    }

    fn respawn_content_after_cancel(&mut self, reason: &str) -> Result<(u32, u32, u64), String> {
        let ids = self.replace_content_worker(reason)?;
        for session in self.sessions.values_mut() {
            session.page_id = None;
            session.engine_context_id = None;
            session.tabs.clear();
            session.tab_aliases.clear();
            session.locator_snapshots.clear();
            crate::object_usage::reset(session);
        }
        Ok(ids)
    }

    fn recover_content(&mut self, reason: &str) -> Result<(), String> {
        self.replace_content_worker(reason)?;
        let mut recovered = Vec::new();
        for session in self.sessions.values_mut() {
            session.page_id = None;
            session.engine_context_id = None;
            session.tabs.clear();
            session.tab_aliases.clear();
            session.locator_snapshots.clear();
            crate::object_usage::reset(session);
            if session.state == SessionState::Busy {
                let request_id = session.operation_id.clone().unwrap_or_default();
                let _ = session.transition(SessionState::Ready);
                recovered.push((session.id.clone(), request_id));
            } else if session.state == SessionState::Ready {
                recovered.push((session.id.clone(), String::new()));
            }
        }
        for (session_id, request_id) in recovered {
            self.journal(
                &session_id,
                &request_id,
                "session.recovered",
                json!({ "reason": redact_secrets(reason) }),
            );
            if let Some(session) = self.sessions.get(&session_id) {
                self.persist_session_snapshot(
                    session,
                    json!({ "event": "session.recovered", "reason": redact_secrets(reason) }),
                );
            }
        }
        self.journal(
            "runtime",
            "",
            "content.recovered",
            json!({ "reason": redact_secrets(reason) }),
        );
        Ok(())
    }

    /// Every open page but `leaving` is put aside first and comes back when it
    /// is asked for.
    fn recycle_content_keeping_session(
        &mut self,
        session_id: &str,
        leaving: &Option<String>,
        rss: u64,
        limit: u64,
    ) -> Result<(), String> {
        let reason = format!(
            "content rss {rss} exceeded recycle budget {limit}; replacing the content worker before the next navigation"
        );
        let mut open = Vec::new();
        for (id, session) in &self.sessions {
            let tabs = each_tab_once(&session.tabs, session.page_id.as_ref())
                .filter(|tab| id != session_id || Some(*tab) != leaving.as_ref())
                .filter(|tab| !session.swapped_tabs.contains(tab))
                .cloned()
                .collect::<Vec<_>>();
            open.push((id.clone(), session.page_id.clone(), tabs));
        }
        for (id, _, tabs) in &open {
            for tab in tabs {
                let _ = self.swap_live_page(id, tab);
            }
        }
        self.carry_replaced_content_cpu();
        self.replace_content_worker(&reason)?;
        self.arm_content_cpu_baseline();
        for (id, active, _) in open {
            let Some(session) = self.sessions.get_mut(&id) else {
                continue;
            };
            session.page_id = active.filter(|tab| session.swapped_tabs.contains(tab));
            session.engine_context_id = None;
            session.tabs.clear();
            let kept = &session.swapped_tabs;
            session.tab_aliases.retain(|_, tab| kept.contains(tab));
            session.locator_snapshots.clear();
            crate::object_usage::reset(session);
        }
        self.journal(
            session_id,
            "",
            "content.recycled",
            json!({ "rss_bytes": rss, "limit_bytes": limit }),
        );
        Ok(())
    }

    fn carry_replaced_content_cpu(&mut self) {
        if let Some((pid, baseline)) = self.content_cpu_baseline.take() {
            let now = sample_cpu_ns(pid);
            self.content_cpu_carry_ns = self.content_cpu_carry_ns.saturating_add(
                process_cpu_delta_ns(pid, baseline, pid, now),
            );
        }
    }

    fn arm_content_cpu_baseline(&mut self) {
        let pid = self.content.pid();
        self.content_cpu_baseline = Some((pid, sample_cpu_ns(pid)));
    }

    fn live_page_count(&self) -> u32 {
        self.sessions
            .values()
            .map(|session| {
                let mut count = session.tabs.len() as u32;
                if let Some(page) = session.page_id.as_ref() {
                    let listed = session.tabs.iter().any(|id| id == page)
                        || session.swapped_tabs.iter().any(|id| id == page);
                    if !listed {
                        count += 1;
                    }
                }
                count
            })
            .sum()
    }

    fn oldest_live_page(&self) -> Option<(String, String)> {
        let mut sessions: Vec<_> = self.sessions.iter().collect();
        sessions.sort_by_key(|(_, session)| session.started);
        for (session_id, session) in sessions {
            if let Some(page) = session.tabs.first() {
                return Some((session_id.clone(), page.clone()));
            }
            if let Some(page) = session.page_id.clone() {
                if !session.swapped_tabs.iter().any(|id| id == &page) {
                    return Some((session_id.clone(), page));
                }
            }
        }
        None
    }

    fn live_page_ceiling(&self) -> u32 {
        self.sessions
            .values()
            .map(|session| session.limits.max_pages.max(1))
            .min()
            .unwrap_or(1)
    }

    fn make_room_for_live_page(&mut self) {
        let mut attempts = 0;
        while self.live_page_count() >= self.live_page_ceiling() {
            attempts += 1;
            if attempts > 32 {
                break;
            }
            let Some((session_id, page_id)) = self.oldest_live_page() else {
                break;
            };
            if self.swap_live_page(&session_id, &page_id).is_err() {
                break;
            }
        }
    }

    fn room_for_another_page(&mut self, session_id: &str) -> Option<String> {
        let overflow = self.sessions.get(session_id).and_then(|session| {
            session
                .limits
                .check_pages(session.pages.saturating_add(1))
                .err()
        });
        if overflow.is_none() {
            return None;
        }
        self.make_room_for_live_page();
        self.sessions.get(session_id).and_then(|session| {
            session
                .limits
                .check_pages(session.pages.saturating_add(1))
                .err()
        })
    }

    fn prepare_requested_tab(
        &mut self,
        session_id: &str,
        tab: &str,
    ) -> Result<Option<String>, String> {
        let canonical = self
            .sessions
            .get(session_id)
            .map(|session| session.canonical_tab(tab))
            .unwrap_or_else(|| tab.to_owned());
        let swapped = self.sessions.get(session_id).is_some_and(|session| {
            session
                .swapped_tabs
                .iter()
                .any(|id| id == tab || id == &canonical)
        });
        if swapped {
            return Ok(Some(self.restore_swapped_page(session_id, &canonical)?));
        }
        let live = self.sessions.get(session_id).is_some_and(|session| {
            session.page_id.as_deref() == Some(canonical.as_str())
                || session.tabs.iter().any(|id| id == &canonical)
        });
        if live { Ok(Some(canonical)) } else { Ok(None) }
    }

    fn activate_tab(
        &mut self,
        session_id: &str,
        tab: &str,
    ) -> Result<serde_json::Value, String> {
        let canonical = self
            .sessions
            .get(session_id)
            .map(|session| session.canonical_tab(tab))
            .unwrap_or_else(|| tab.to_owned());
        let swapped = self.sessions.get(session_id).is_some_and(|session| {
            session
                .swapped_tabs
                .iter()
                .any(|id| id == tab || id == &canonical)
        });
        if swapped {
            let page = self.restore_swapped_page(session_id, &canonical)?;
            return Ok(json!({ "tab": page, "active": true, "restored": true }));
        }
        let known = self
            .sessions
            .get(session_id)
            .is_some_and(|session| session.tabs.iter().any(|id| id == &canonical));
        if !known {
            return Err(format!("no tab {tab} in this session"));
        }
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.page_id = Some(canonical.clone());
        }
        Ok(json!({ "tab": canonical, "active": true }))
    }

    fn swap_path(&self, session_id: &str, page_id: &str) -> Result<PathBuf, String> {
        let session_id = isolated_id(session_id)?;
        let page_id = isolated_id(page_id)?;
        Ok(data_root(&self.run_id)
            .join("tab-swap")
            .join(session_id)
            .join(format!("{page_id}.json")))
    }

    fn forget_swapped_tab(&mut self, session_id: &str, page_id: &str) {
        let canonical = self
            .sessions
            .get(session_id)
            .map(|session| session.canonical_tab(page_id))
            .unwrap_or_else(|| page_id.to_owned());
        for id in [page_id.to_owned(), canonical.clone()] {
            if let Ok(path) = self.swap_path(session_id, &id) {
                let _ = std::fs::remove_file(path);
            }
        }
        if let Some(session) = self.sessions.get_mut(session_id) {
            session
                .swapped_tabs
                .retain(|id| id != page_id && id != &canonical);
            session
                .tab_aliases
                .retain(|from, to| from != page_id && to != page_id);
        }
    }

    fn capture_snapshot(&mut self, page_id: &str) -> crate::tab_swap::PageSnapshot {
        let mut snapshot = crate::tab_swap::PageSnapshot::blank();
        snapshot.notes.push(
            "document.cookie only; HttpOnly cookies and the history stack are not captured".into(),
        );
        if let Ok(value) = self.engine_call("page.url", json!({ "page": page_id })) {
            snapshot.url = value
                .get("url")
                .and_then(|url| url.as_str())
                .unwrap_or("")
                .to_string();
        } else {
            snapshot.notes.push("url was not readable".into());
        }
        if let Ok(value) = self.engine_call("page.title", json!({ "page": page_id })) {
            snapshot.title = value
                .get("title")
                .and_then(|title| title.as_str())
                .unwrap_or("")
                .to_string();
        }
        if let Ok(value) = self.engine_call("page.cookies", json!({ "page": page_id })) {
            snapshot.document_cookie = value
                .get("cookie")
                .and_then(|cookie| cookie.as_str())
                .unwrap_or("")
                .to_string();
        }
        // An address is opened again; only what has none is kept as it stands.
        let content = (!crate::tab_swap::restore_via_navigation(&snapshot.url))
            .then(|| self.engine_call("page.content", json!({ "page": page_id })));
        if let Some(Ok(value)) = content {
            if let Some(html) = value.get("html").and_then(|html| html.as_str()) {
                let (html, truncated) = crate::tab_swap::cap_html(html.to_string());
                snapshot.html = html;
                snapshot.html_truncated = truncated;
                if truncated {
                    snapshot
                        .notes
                        .push("outerHTML exceeded 1 MiB and was omitted".into());
                }
            }
        }
        match self.engine_call(
            "page.evaluate",
            json!({ "page": page_id, "source": crate::tab_swap::capture_script() }),
        ) {
            Ok(value) => match crate::tab_swap::parse_evaluate_state(&value) {
                Some(state) => {
                    snapshot.scroll_x = state.scroll_x;
                    snapshot.scroll_y = state.scroll_y;
                    snapshot.local_storage = state.local_storage;
                    snapshot.session_storage = state.session_storage;
                }
                None => snapshot
                    .notes
                    .push("scroll and storage did not parse".into()),
            },
            Err(_) => snapshot
                .notes
                .push("scroll and storage were not captured".into()),
        }
        snapshot
    }

    fn swap_live_page(&mut self, session_id: &str, page_id: &str) -> Result<(), String> {
        let snapshot = self.capture_snapshot(page_id);
        let path = self.swap_path(session_id, page_id)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::write(&path, snapshot.to_json()).map_err(|error| error.to_string())?;
        self.engine_call("page.close", json!({ "page": page_id }))?;
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.tabs.retain(|id| id != page_id);
            session.locator_snapshots.remove(page_id);
            if !session.swapped_tabs.iter().any(|id| id == page_id) {
                session.swapped_tabs.push(page_id.to_string());
            }
            session.pages = session.tabs.len() as u32;
            if session.page_id.as_deref() == Some(page_id) {
                session.page_id = session.tabs.last().cloned();
            }
        }
        Ok(())
    }

    fn restore_swapped_page(&mut self, session_id: &str, page_id: &str) -> Result<String, String> {
        let page_id = self
            .sessions
            .get(session_id)
            .map(|session| session.canonical_tab(page_id))
            .unwrap_or_else(|| page_id.to_owned());
        let path = self.swap_path(session_id, &page_id)?;
        let snapshot = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| crate::tab_swap::PageSnapshot::from_json(&raw).ok())
            .ok_or_else(|| format!("tab {page_id} is not swapped"))?;
        self.make_room_for_live_page();
        let context = self
            .sessions
            .get(session_id)
            .and_then(|session| session.engine_context_id.clone());
        let created = if let Some(context) = context {
            self.engine_call("context.newPage", json!({ "context": context }))?
        } else {
            let storage_key = self
                .sessions
                .get(session_id)
                .and_then(|session| session.persistent_profile.clone())
                .map(|name| format!("persistent-{name}"))
                .unwrap_or_else(|| format!("ephemeral-{session_id}"));
            self.engine_call(
                "session.ensurePage",
                json!({ "session": session_id, "storage_key": storage_key }),
            )?
        };
        let new_page = created
            .get("page")
            .and_then(|value| value.as_str())
            .ok_or_else(|| "engine returned no page id".to_owned())?
            .to_string();
        // What may be loaded is known to the new page before anything is.
        self.apply_session_profile(session_id, &new_page)?;
        if crate::tab_swap::restore_via_navigation(&snapshot.url) {
            let _ = self.engine_call(
                "page.goto",
                json!({ "page": new_page, "url": snapshot.url }),
            );
        } else if let Some(html) = snapshot.html.clone() {
            let _ = self.engine_call(
                "page.setContent",
                json!({ "page": new_page, "html": html }),
            );
        }
        let cookies: Vec<_> = crate::tab_swap::cookie_pairs(&snapshot.document_cookie)
            .into_iter()
            .map(|(name, value)| json!({ "name": name, "value": value, "path": "/" }))
            .collect();
        if !cookies.is_empty() {
            let _ = self.engine_call(
                "page.addCookies",
                json!({ "page": new_page, "cookies": cookies }),
            );
        }
        let _ = self.engine_call(
            "page.evaluate",
            json!({
                "page": new_page,
                "source": crate::tab_swap::restore_script(&snapshot),
            }),
        );
        self.forget_swapped_tab(session_id, &page_id);
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.tab_aliases.insert(page_id, new_page.clone());
            session.swapped_tabs.retain(|id| id != &new_page);
            if !session.tabs.contains(&new_page) {
                session.tabs.push(new_page.clone());
            }
            session.page_id = Some(new_page.clone());
            session.pages = session.tabs.len() as u32;
            if session.engine_context_id.is_none() {
                session.engine_context_id = created
                    .get("context")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned);
            }
        }
        Ok(new_page)
    }

    fn persist_session_snapshot(&self, session: &Session, extra: serde_json::Value) {
        let path = self
            .store
            .root()
            .join("sessions")
            .join(&session.id)
            .join("session.json");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let body = json!({
            "session_id": session.id,
            "run_id": session.run_id,
            "state": format!("{:?}", session.state).to_lowercase(),
            "profile": session.profile.as_str(),
            "persistent_profile": session.persistent_profile,
            "ephemeral": session.persistent_profile.is_none(),
            "extra": extra,
        });
        if let Ok(bytes) = serde_json::to_vec_pretty(&body) {
            let _ = std::fs::write(path, bytes);
        }
    }

    fn journal(&self, session_id: &str, request_id: &str, event: &str, extra: serde_json::Value) {
        let path = self
            .store
            .root()
            .join("sessions")
            .join(session_id)
            .join("journal.jsonl");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let line = journal_line(event, session_id, &self.run_id, request_id, extra);
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            use std::io::Write;
            let _ = writeln!(file, "{line}");
        }
    }

    fn remove_ephemeral_session_dir(&self, session_id: &str) {
        if let Some(root) = self.controller.temp_dir() {
            remove_script_stage(root, &self.run_id, session_id, None);
        }
        let path = self.store.root().join("sessions").join(session_id);
        let _ = std::fs::remove_dir_all(path);
    }

    fn should_idle_exit(&self) -> bool {
        // Who started it may still be about to ask for the first session, but
        // it does not wait for one forever.
        let patience = if self.ever_had_session {
            self.idle_ttl
        } else {
            self.idle_ttl.max(FIRST_SESSION)
        };
        self.sessions.is_empty() && self.last_request.elapsed() >= patience
    }

    fn idle_exit(&mut self) {
        if crate::supervisor::phase_trace_enabled() {
            if crate::supervisor::phase_trace_enabled() {
                eprintln!("web-runtime: phase idle-exit");
            }
        }
        self.exiting = true;
        self.sessions.clear();
        self.controller.shutdown_or_kill();
        self.content.shutdown_or_kill();
        self.profile_locks.clear();
        let _ = std::fs::remove_file(&self.socket);
        self.journal(
            "runtime",
            "",
            "runtime.idle_exit",
            json!({ "idle_ttl_ms": self.idle_ttl.as_millis() as u64 }),
        );
    }

    fn reap_idle_sessions(&mut self) {
        apply_pending_heartbeats(&mut self.sessions, &self.run_control);
        let now = Instant::now();
        let stale: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, session)| is_left_alone(session, now))
            .map(|(id, _)| id.clone())
            .collect();
        for session_id in stale {
            if let Some(session) = self.sessions.remove(&session_id) {
                let ephemeral = session.persistent_profile.is_none();
                let profile_lock = self.profile_locks.remove(&session_id);
                let close_failed = self.close_session_objects(&session);
                if close_failed {
                    self.content.shutdown_or_kill();
                }
                if ephemeral {
                    self.remove_ephemeral_session_dir(&session_id);
                }
                drop(profile_lock);
            }
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if self.exiting {
            return;
        }
        if crate::supervisor::phase_trace_enabled() {
            if crate::supervisor::phase_trace_enabled() {
                eprintln!("web-runtime: phase supervisor-drop");
            }
        }
        self.exiting = true;
        self.controller.shutdown_or_kill();
        self.content.shutdown_or_kill();
        self.profile_locks.clear();
    }
}

fn data_root(run_id: &str) -> PathBuf {
    persistent_store_root().join("web-runtime").join(run_id)
}

fn persistent_profiles_root() -> PathBuf {
    persistent_store_root().join("web-runtime").join("profiles")
}

fn persistent_profile_locks_root() -> PathBuf {
    persistent_store_root()
        .join("web-runtime")
        .join("profile-locks")
}

fn persistent_store_root() -> PathBuf {
    std::env::var("GREPPY_STORE_DIR")
        .or_else(|_| std::env::var("GREPPY_RUNTIME_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("greppy-web-runtime"))
}

fn urlencoding(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

const RESULT_NEXT_CHUNK: usize = 64 * 1024;

fn parse_result_cursor(cursor: &str) -> Result<(String, usize), String> {
    let rest = cursor
        .strip_prefix("sha256:")
        .ok_or_else(|| "cursor must start with sha256:".to_owned())?;
    let (digest, offset) = rest
        .rsplit_once(':')
        .ok_or_else(|| "cursor missing offset".to_owned())?;
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("cursor digest is not sha256 hex".to_owned());
    }
    let offset: usize = offset
        .parse()
        .map_err(|_| "cursor offset is not a number".to_owned())?;
    Ok((digest.to_ascii_lowercase(), offset))
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let a = chunk[0] as u32;
        let b = chunk.get(1).copied().unwrap_or(0) as u32;
        let c = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (a << 16) | (b << 8) | c;
        out.push(TABLE[((triple >> 18) & 63) as usize] as char);
        out.push(TABLE[((triple >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn confine_screenshot_sidecar(path: &str) -> Result<PathBuf, String> {
    let requested = PathBuf::from(path);
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap_or_else(|_| std::env::temp_dir());
    let canon = requested
        .canonicalize()
        .map_err(|error| error.to_string())?;
    if !canon.starts_with(&root) {
        return Err(format!("path outside worker temp: {}", canon.display()));
    }
    let name = canon
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if !name.starts_with("greppy-web-shot-") || !name.ends_with(".png") {
        return Err("refusing non-screenshot sidecar".into());
    }
    Ok(canon)
}

fn screenshot_png_bytes(result: &serde_json::Value) -> Result<Vec<u8>, String> {
    if let Some(b64) = result.get("png_base64").and_then(|value| value.as_str()) {
        if !b64.is_empty() {
            return decode_base64(b64);
        }
    }
    if let Some(path) = result.get("png_path").and_then(|value| value.as_str()) {
        let confined = confine_screenshot_sidecar(path)?;
        let bytes = std::fs::read(&confined).map_err(|error| error.to_string())?;
        let _ = std::fs::remove_file(&confined);
        return Ok(bytes);
    }
    Err("screenshot missing png".into())
}

fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    fn val(c: u8) -> Result<u8, String> {
        match c {
            b'A'..=b'Z' => Ok(c - b'A'),
            b'a'..=b'z' => Ok(c - b'a' + 26),
            b'0'..=b'9' => Ok(c - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err("invalid base64".into()),
        }
    }
    let filtered: Vec<u8> = input
        .bytes()
        .filter(|c| *c != b'=' && !c.is_ascii_whitespace())
        .collect();
    let mut out = Vec::new();
    for chunk in filtered.chunks(4) {
        let a = val(chunk[0])?;
        let b = val(*chunk.get(1).unwrap_or(&b'A'))?;
        let c = val(*chunk.get(2).unwrap_or(&b'A'))?;
        let d = val(*chunk.get(3).unwrap_or(&b'A'))?;
        let triple = ((a as u32) << 18) | ((b as u32) << 12) | ((c as u32) << 6) | d as u32;
        out.push(((triple >> 16) & 255) as u8);
        if chunk.len() > 2 {
            out.push(((triple >> 8) & 255) as u8);
        }
        if chunk.len() > 3 {
            out.push((triple & 255) as u8);
        }
    }
    Ok(out)
}

fn append_nonfatal_warning(response: &mut Response, message: &str) {
    let warning: String = message.chars().take(256).collect();
    let result = response
        .result
        .get_or_insert_with(|| json!({}))
        .as_object_mut();
    let Some(result) = result else { return };
    let warnings = result
        .entry("warnings")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    if let Some(warnings) = warnings.as_array_mut() {
        warnings.push(json!(warning));
    }
}

fn append_optional_warning(response: &mut Response, warning: Option<&str>) {
    if let Some(warning) = warning {
        append_nonfatal_warning(response, warning);
    }
}

struct StoredTraceArchives {
    artifacts: Vec<serde_json::Value>,
    exports: Vec<serde_json::Value>,
    warning: Option<String>,
}

impl StoredTraceArchives {
    fn empty() -> Self {
        Self {
            artifacts: Vec::new(),
            exports: Vec::new(),
            warning: None,
        }
    }

    fn failed(
        artifacts: Vec<serde_json::Value>,
        exports: Vec<serde_json::Value>,
        warning: impl Into<String>,
    ) -> Self {
        Self {
            artifacts,
            exports,
            warning: Some(warning.into().chars().take(256).collect()),
        }
    }
}

fn record_trace_outcome(
    trace: &mut Option<crate::playwright_trace::TraceRecorder>,
    operation: &str,
    started: u64,
    response: &mut Response,
) {
    let Some(recorder) = trace.as_mut() else {
        return;
    };
    if let Err(message) = recorder.record(operation, started, response.status != "ok") {
        if response.status == "ok" {
            append_nonfatal_warning(response, &message);
        }
        *trace = None;
    }
}

fn protocol_error(request: &Request, message: &str) -> Response {
    Response::error(
        request,
        ErrorObject::new(
            "protocol_violation",
            message,
            request.request_id.clone(),
            30,
            "see greppy web --help",
        ),
    )
}

fn missing_session(request: &Request, session_id: &str) -> Response {
    let mut error = ErrorObject::new(
        "session_not_found",
        format!("session {session_id} was not found"),
        request.request_id.clone(),
        32,
        "create a session first",
    );
    error.session_id = Some(session_id.to_owned());
    Response::error(request, error)
}

fn policy_recovery(reason: &str) -> &'static str {
    if reason.starts_with("research profile denies loopback and private networks") {
        "do not retry this URL in the unchanged research session. For explicitly requested local development only, run `greppy web session create --profile project --json`, then pass the returned session ID with `--session SID` to the local operation. Project permits loopback; LAN and cloud metadata remain blocked"
    } else {
        "choose a permitted public HTTP(S) URL; do not retry the unchanged denied operation or restart the runtime. LAN and cloud metadata remain blocked in both profiles"
    }
}

fn engine_error(request: &Request, message: impl Into<String>, exit_code: i32) -> Response {
    let message = message.into();
    // Worker-owned transfer/session budget refusals carry the same explicit
    // prefix as controller relay refusals. Keep that reason instead of turning
    // an enforced artifact bound into an opaque engine failure.
    if let Some(reason) = message.strip_prefix("resource_limit: ") {
        return limit_error(request, reason);
    }
    if message.starts_with(crate::locator_diagnostics::INVALID_SELECTOR) {
        return locator_error(request, message);
    }
    if let Some(reason) = message.strip_prefix("policy_denied:") {
        let mut error = ErrorObject::new(
            "policy_denied",
            redact_secrets(&message),
            request.request_id.clone(),
            exit_code,
            policy_recovery(reason.trim_start()),
        );
        error.session_id = request.session_id.clone();
        error.retryable = false;
        return Response::error(request, error);
    }
    // The call is lost here on purpose: the worker died at an unknown point,
    // so replaying it could repeat a half-applied action. What the caller
    // needs is a signal it can branch on (finding 030): the CLI forgets the
    // session on this text, and a direct protocol client -- an SDK, a
    // foreign harness -- gets the same in a typed field instead of prose.
    if message.starts_with("content worker crashed and was restarted") {
        let mut error = ErrorObject::new(
            "worker_restarted",
            redact_secrets(&message),
            request.request_id.clone(),
            38,
            "open a new session, then repeat this call",
        );
        error.session_id = request.session_id.clone();
        error.retryable = true;
        return Response::error(request, error);
    }
    if message.contains(crate::text_mode::SilentHosts::NO_ANSWER) {
        return Response::error(
            request,
            ErrorObject::new(
                "no_answer",
                redact_secrets(&message),
                request.request_id.clone(),
                exit_code,
                "nothing was loaded; the browser and the session are fine",
            ),
        );
    }
    Response::error(
        request,
        ErrorObject::new(
            "engine_error",
            redact_secrets(&message),
            request.request_id.clone(),
            exit_code,
            "inspect greppy web doctor and the current page state; do not automatically repeat the failed operation",
        ),
    )
}

fn page_state_envelope(observation: Result<serde_json::Value, String>) -> serde_json::Value {
    match observation {
        Ok(snapshot) => json!({
            "schema": "greppy.web.page-state.v1",
            "status": "available", "snapshot": snapshot,
        }),
        Err(error) => json!({
            "schema": "greppy.web.page-state.v1",
            "status": "unavailable",
            "error": {"code": "OBSERVATION_UNAVAILABLE", "message": redact_secrets(&error)},
        }),
    }
}

fn locator_error(request: &Request, message: impl Into<String>) -> Response {
    let message = redact_secrets(&message.into());
    let (code, next_action) = recovery_for_locator_error(&message);
    Response::error(
        request,
        ErrorObject::new(code, message, request.request_id.clone(), 34, next_action),
    )
}

/// Whether nobody has used the session for as long as it may be idle. Requests
/// are handled one after another and this is asked between two of them: one that
/// is still busy was left so by a request that broke off. It would keep the
/// browser alive forever.
fn is_left_alone(session: &Session, now: Instant) -> bool {
    now.saturating_duration_since(session.last_heartbeat) > session.limits.idle_ttl
}

fn release_navigation_budget(session: &mut Session) {
    session.begin_navigation();
    if matches!(session.state, SessionState::Busy | SessionState::Failed) {
        let _ = session.transition(SessionState::Ready);
    }
}

fn worker_restarted_message(detail: Option<String>) -> String {
    let mut message =
        "content worker crashed and was restarted; session pages were reset".to_owned();
    if let Some(detail) = detail {
        message.push_str(". ");
        message.push_str(&detail);
    }
    message
}

fn limit_error(request: &Request, message: impl Into<String>) -> Response {
    Response::error(
        request,
        ErrorObject::new(
            "resource_limit",
            redact_secrets(&message.into()),
            request.request_id.clone(),
            37,
            "this session has used up its budget; continue with a new one: greppy web session create",
        ),
    )
}

const MODEL_TEXT_CHARS: usize = 4096;

fn model_facing_observe_payload(
    format: &str,
    content_key: &str,
    content: &str,
    manifest: &crate::artifacts::ArtifactManifest,
) -> Result<serde_json::Value, String> {
    if manifest.is_restricted() {
        let mut facing = manifest.model_facing_ref()?;
        if let Some(object) = facing.as_object_mut() {
            object.insert("format".into(), json!(format));
            object.insert(
                "untrusted_content_boundary".into(),
                json!("UNTRUSTED_PAGE_CONTENT"),
            );
        }
        return Ok(facing);
    }
    Ok(json!({
        "format": format,
        content_key: content,
        "digest": manifest.digest.hex,
        "path": manifest.object_path,
        "label": manifest.producing_operation,
        "redaction_status": manifest.redaction_status,
        "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
    }))
}

fn model_facing_source(
    mut source: serde_json::Value,
    manifest: &crate::artifacts::ArtifactManifest,
) -> Result<serde_json::Value, String> {
    let restricted = manifest.is_restricted();
    if restricted {
        let facing = manifest.model_facing_ref()?;
        if let Some(object) = source.as_object_mut() {
            object.remove("text");
            object.remove("html");
            object.remove("bytes");
            object.remove("full_text");
            object.remove("png_base64");
            object.insert("digest".into(), facing["digest"].clone());
            object.insert("path".into(), facing["path"].clone());
            object.insert("label".into(), facing["label"].clone());
            object.insert(
                "redaction_status".into(),
                facing["redaction_status"].clone(),
            );
            object.insert("text_truncated".into(), json!(false));
        }
        return Ok(source);
    }
    if let Some(text) = source.get("text").and_then(|value| value.as_str()) {
        // Inspect only the bounded prefix. Counting every character and
        // cloning the whole artifact here made even a 4 KiB answer pay for
        // another complete multi-megabyte text pass and allocation.
        let truncate_at = text
            .char_indices()
            .nth(MODEL_TEXT_CHARS)
            .map(|(byte, _)| byte);
        let truncated = truncate_at.is_some();
        if truncated {
            let digest_ok = source
                .get("digest")
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty())
                .is_some()
                || !manifest.digest.hex.is_empty();
            if !digest_ok {
                return Err("artifact digest missing".to_owned());
            }
        }
        if let Some(object) = source.as_object_mut() {
            if let (Some(end), Some(Value::String(text))) = (truncate_at, object.get_mut("text")) {
                text.truncate(end);
            }
            object.insert("text_truncated".into(), json!(truncated));
            if truncated {
                object.insert("full_text".into(), json!("artifact"));
            }
            object.insert("digest".into(), json!(manifest.digest.hex));
            object.insert("path".into(), json!(manifest.object_path));
            object.insert("label".into(), json!(manifest.producing_operation));
            object.insert("redaction_status".into(), json!(manifest.redaction_status));
        }
    }
    Ok(source)
}

fn journal_line(
    event: &str,
    session_id: &str,
    run_id: &str,
    request_id: &str,
    extra: serde_json::Value,
) -> serde_json::Value {
    json!({
        "event": event,
        "session_id": session_id,
        "run_id": run_id,
        "request_id": request_id,
        "extra": extra,
    })
}

pub(crate) fn redact_secrets(input: &str) -> String {
    let mut out = input.to_owned();
    if let Some(scheme) = out.find("://") {
        let rest_at = scheme + 3;
        if let Some(at_rel) = out[rest_at..].find('@') {
            let creds = &out[rest_at..rest_at + at_rel];
            if let Some(colon) = creds.find(':') {
                let user = creds[..colon].to_owned();
                out.replace_range(rest_at..rest_at + at_rel, &format!("{user}:****"));
            }
        }
    }
    for key in [
        "password",
        "token",
        "secret",
        "authorization",
        "cookie",
        "api_key",
        "access_token",
        "refresh_token",
        "id_token",
    ] {
        let needle = format!("{key}=");
        let mut search_from = 0;
        let lower = out.to_ascii_lowercase();
        while let Some(rel) = lower[search_from..].find(&needle) {
            let start = search_from + rel + needle.len();
            let end = out[start..]
                .find(|ch: char| matches!(ch, '&' | ' ' | '"' | '\'' | '\n' | '\r'))
                .map(|idx| start + idx)
                .unwrap_or(out.len());
            out.replace_range(start..end, "****");
            search_from = start + 4;
        }
    }
    redact_labeled_secrets(&mut out);
    out
}

fn redact_labeled_secrets(out: &mut String) {
    let labels = [
        "authorization:",
        "proxy-authorization:",
        "cookie:",
        "set-cookie:",
        "bearer ",
    ];
    loop {
        let lower = out.to_ascii_lowercase();
        let mut hit: Option<(usize, usize)> = None;
        for label in labels {
            let mut search_from = 0;
            while let Some(rel) = lower[search_from..].find(label) {
                let start = search_from + rel + label.len();
                let start = start
                    + out[start..]
                        .chars()
                        .take_while(|ch| ch.is_whitespace())
                        .map(char::len_utf8)
                        .sum::<usize>();
                let rest_of_line = label.contains("cookie") || label.contains("authorization");
                let end = out[start..]
                    .find(|ch: char| {
                        if rest_of_line {
                            matches!(ch, '\n' | '\r' | '"')
                        } else {
                            matches!(ch, ' ' | '"' | '\'' | '\n' | '\r' | '&' | ',')
                        }
                    })
                    .map(|idx| start + idx)
                    .unwrap_or(out.len());
                if end > start && out[start..end] != *"****" {
                    hit = Some((start, end));
                    break;
                }
                search_from = start.max(search_from + label.len());
            }
            if hit.is_some() {
                break;
            }
        }
        match hit {
            Some((start, end)) => out.replace_range(start..end, "****"),
            None => break,
        }
    }
}

fn sensitive_header_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "x-auth-token"
            | "x-csrf-token"
    )
}

fn sensitive_object_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "password"
            | "token"
            | "secret"
            | "authorization"
            | "cookie"
            | "cookies"
            | "credential"
            | "api_key"
            | "access_token"
            | "refresh_token"
            | "id_token"
    )
}

pub(crate) fn redact_json(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(text) => json!(redact_secrets(&text)),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(redact_json).collect())
        }
        serde_json::Value::Object(mut map) => {
            if let (Some(serde_json::Value::String(name)), Some(serde_json::Value::String(value))) =
                (map.get("name").cloned(), map.get("value").cloned())
            {
                let redacted = if sensitive_header_name(&name) {
                    "****".to_owned()
                } else {
                    redact_secrets(&value)
                };
                map.insert("value".into(), json!(redacted));
            }
            let keys: Vec<String> = map.keys().cloned().collect();
            for key in keys {
                if key == "value" && map.get("name").and_then(|item| item.as_str()).is_some() {
                    continue;
                }
                if let Some(child) = map.remove(&key) {
                    let redacted = if sensitive_object_key(&key) {
                        json!("****")
                    } else {
                        redact_json(child)
                    };
                    map.insert(key, redacted);
                }
            }
            serde_json::Value::Object(map)
        }
        other => other,
    }
}

fn redirect_chain(
    requested: &str,
    final_url: Option<&serde_json::Value>,
    requests: Option<&serde_json::Value>,
) -> Vec<String> {
    let mut chain = vec![requested.to_owned()];
    if let Some(serde_json::Value::Array(rows)) = requests {
        // The log holds every navigation of the session; this one starts at the
        // latest request for the requested address.
        let same = |url: &str| url.trim_end_matches('/') == requested.trim_end_matches('/');
        let start = rows
            .iter()
            .rposition(|row| {
                row.get("main_frame").and_then(|value| value.as_bool()) == Some(true)
                    && row.get("url").and_then(|value| value.as_str()).is_some_and(same)
            })
            .unwrap_or(rows.len());
        for row in &rows[start..] {
            let Some(url) = row.get("url").and_then(|value| value.as_str()) else {
                continue;
            };
            let main = row
                .get("main_frame")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            if !main {
                continue;
            }
            if chain.last().map(String::as_str) != Some(url) {
                chain.push(url.to_owned());
            }
        }
    }
    if let Some(final_url) = final_url.and_then(|value| value.as_str()) {
        if chain.last().map(String::as_str) != Some(final_url) {
            chain.push(final_url.to_owned());
        }
    }
    chain
}

#[cfg(target_os = "linux")]
fn sample_rss_bytes(pid: u32) -> u64 {
    crate::process_rss::sample_rss_bytes(pid)
}

#[cfg(not(target_os = "linux"))]
fn sample_rss_bytes(pid: u32) -> u64 {
    let output = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "rss="])
        .output();
    let Ok(output) = output else {
        return 0;
    };
    let kb = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .unwrap_or(0);
    kb.saturating_mul(1024)
}

#[cfg(test)]
fn sample_cpu_ms(pid: u32) -> u64 {
    sample_cpu_ns(pid) / 1_000_000
}

/// Return CPU from one serialized operation interval. A worker replacement
/// ends the interval; its new lifetime is measured from its own next sample.
fn process_cpu_delta_ns(before_pid: u32, before_ns: u64, after_pid: u32, after_ns: u64) -> u64 {
    (before_pid == after_pid)
        .then_some(after_ns.saturating_sub(before_ns))
        .unwrap_or(0)
}

fn account_operation_cpu(
    session: &mut Session,
    response: &mut Response,
    content_before: (u32, u64),
    content_after: (u32, u64),
    controller_before: (u32, u64),
    controller_after: (u32, u64),
    carried_content_ns: u64,
) -> (u64, u64) {
    let content_ns = process_cpu_delta_ns(
        content_before.0,
        content_before.1,
        content_after.0,
        content_after.1,
    )
    .saturating_add(carried_content_ns);
    let controller_ns = process_cpu_delta_ns(
        controller_before.0,
        controller_before.1,
        controller_after.0,
        controller_after.1,
    );
    session.content_cpu_used_ns = session.content_cpu_used_ns.saturating_add(content_ns);
    session.controller_cpu_used_ns = session.controller_cpu_used_ns.saturating_add(controller_ns);
    session.navigation_content_cpu_ns = session.navigation_content_cpu_ns.saturating_add(content_ns);
    session.navigation_controller_cpu_ns = session.navigation_controller_cpu_ns.saturating_add(controller_ns);
    if response.metrics.content_cpu_ms == 0 {
        response.metrics.content_cpu_ms = content_ns / 1_000_000;
    }
    if response.metrics.controller_cpu_ms == 0 {
        response.metrics.controller_cpu_ms = controller_ns / 1_000_000;
    }
    (content_ns, controller_ns)
}

fn cpu_ms_since(pid: u32, baseline_ns: u64) -> u64 {
    process_cpu_delta_ns(pid, baseline_ns, pid, sample_cpu_ns(pid)) / 1_000_000
}

fn sample_cpu_ns(pid: u32) -> u64 {
    #[cfg(target_os = "linux")]
    if let Some(ns) = sample_cpu_ns_proc(pid) {
        return ns;
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(ns) = sample_cpu_ns_rusage(pid) {
            if ns > 0 {
                return ns;
            }
        }
    }
    let output = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "time="])
        .output();
    let Ok(output) = output else {
        return 0;
    };
    parse_ps_time(String::from_utf8_lossy(&output.stdout).trim()).saturating_mul(1_000_000)
}

// Linux ps time= rounds to whole seconds, hiding short controller work.
// proc stat reports user and system CPU in scheduler ticks (usually 10ms).
#[cfg(target_os = "linux")]
fn proc_stat_cpu_ns(stat: &str, ticks_per_second: u64) -> Option<u64> {
    if ticks_per_second == 0 {
        return None;
    }
    // comm (field 2) can contain spaces and parentheses. Fields after its
    // final closing parenthesis begin at state (field 3).
    let (_, fields) = stat.rsplit_once(") ")?;
    let mut fields = fields.split_whitespace();
    let user = fields.nth(11)?.parse::<u64>().ok()?;
    let system = fields.next()?.parse::<u64>().ok()?;
    let ticks = u128::from(user) + u128::from(system);
    Some((ticks * 1_000_000_000 / u128::from(ticks_per_second)).min(u128::from(u64::MAX)) as u64)
}

#[cfg(target_os = "linux")]
fn sample_cpu_ns_proc(pid: u32) -> Option<u64> {
    static TICKS: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    let ticks = (*TICKS.get_or_init(|| {
        let value = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        (value > 0).then_some(value as u64)
    }))?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    proc_stat_cpu_ns(&stat, ticks)
}

#[cfg(target_os = "macos")]
fn mach_timebase() -> (u64, u64) {
    static TIMEBASE: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *TIMEBASE.get_or_init(|| {
        #[repr(C)]
        struct MachTimebaseInfo {
            numer: u32,
            denom: u32,
        }
        extern "C" {
            fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
        }
        let mut info = MachTimebaseInfo { numer: 1, denom: 1 };
        let rc = unsafe { mach_timebase_info(&mut info) };
        if rc != 0 || info.denom == 0 {
            (1, 1)
        } else {
            (u64::from(info.numer), u64::from(info.denom))
        }
    })
}

#[cfg(target_os = "macos")]
fn mach_ticks_to_ns(ticks: u64) -> u64 {
    let (numer, denom) = mach_timebase();
    (u128::from(ticks) * u128::from(numer) / u128::from(denom)) as u64
}

#[cfg(target_os = "macos")]
fn sample_cpu_ns_rusage(pid: u32) -> Option<u64> {
    #[repr(C)]
    struct RusageInfoV0 {
        ri_uuid: [u8; 16],
        ri_user_time: u64,
        ri_system_time: u64,
        ri_pkg_idle_wkups: u64,
        ri_interrupt_wkups: u64,
        ri_pageins: u64,
        ri_wired_size: u64,
        ri_resident_size: u64,
        ri_phys_footprint: u64,
        ri_proc_start_abstime: u64,
        ri_proc_exit_abstime: u64,
    }
    extern "C" {
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut std::ffi::c_void) -> i32;
    }
    const RUSAGE_INFO_V0: i32 = 0;
    let mut info = std::mem::MaybeUninit::<RusageInfoV0>::uninit();
    let rc = unsafe { proc_pid_rusage(pid as i32, RUSAGE_INFO_V0, info.as_mut_ptr().cast()) };
    if rc != 0 {
        return None;
    }
    let info = unsafe { info.assume_init() };
    let ticks = info.ri_user_time.saturating_add(info.ri_system_time);
    Some(mach_ticks_to_ns(ticks))
}

fn parse_ps_time(text: &str) -> u64 {
    let text = text.trim();
    if text.is_empty() {
        return 0;
    }
    let mut parts = text.split(':');
    let mut values = [0_f64; 3];
    let mut count = 0;
    for part in parts.by_ref() {
        if count >= 3 {
            break;
        }
        values[count] = part.parse().unwrap_or(0.0);
        count += 1;
    }
    let seconds = match count {
        1 => values[0],
        2 => values[0] * 60.0 + values[1],
        3 => values[0] * 3600.0 + values[1] * 60.0 + values[2],
        _ => 0.0,
    };
    (seconds * 1000.0) as u64
}

fn gate_session_engine(
    sessions: &mut HashMap<String, Session>,
    session_id: &str,
    content_pid: u32,
    controller_pid: u32,
    content_cpu_baseline_ns: u64,
    controller_cpu_baseline_ns: u64,
    method: &str,
    _params: &serde_json::Value,
) -> Result<(), String> {
    crate::object_usage::validate_close(sessions, session_id, method, _params)?;
    let Some(session) = sessions.get_mut(session_id) else {
        return Err("session was closed".to_owned());
    };
    session.limits.check_wall_time(session.started.elapsed())?;
    let content_rss = sample_rss_bytes(content_pid);
    session.peak_rss_bytes = session.peak_rss_bytes.max(content_rss);
    // RSS over the derived recycle point is handled by replacing the worker
    // before the next read. It is not an error, and neither is controller RSS.
    let _ = session.limits.check_content_rss(content_rss);
    let _ = session
        .limits
        .check_controller_memory(sample_rss_bytes(controller_pid));
    if matches!(
        method,
        "page.goto" | "page.reload" | "page.goBack" | "page.goForward" | "page.frameGoto"
    ) {
        session.begin_navigation();
    }
    let content_cpu_ns = session.navigation_content_cpu_ns.saturating_add(process_cpu_delta_ns(
        content_pid,
        content_cpu_baseline_ns,
        content_pid,
        sample_cpu_ns(content_pid),
    ));
    let controller_cpu_ns = session
        .navigation_controller_cpu_ns
        .saturating_add(process_cpu_delta_ns(
            controller_pid,
            controller_cpu_baseline_ns,
            controller_pid,
            sample_cpu_ns(controller_pid),
        ));
    // CPU time is not an exit. The navigation keeps the text it already has.
    let _ = session.limits.check_cpu_time(
        Duration::from_nanos(content_cpu_ns),
        session.limits.content_cpu_time,
        "content",
    );
    let _ = session.limits.check_cpu_time(
        Duration::from_nanos(controller_cpu_ns),
        session.limits.controller_cpu_time,
        "controller",
    );
    match method {
        "session.attachPage" => {
            let requested = _params.get("page").and_then(|value| value.as_str());
            if requested != session.page_id.as_deref() {
                return Err("session active page does not match requested page".to_owned());
            }
        }
        "browser.newContext" => {
            crate::object_usage::validate_creation(session, method, _params)?;
            session
                .limits
                .check_contexts(session.contexts.saturating_add(1))?;
            session.pending_contexts = session.pending_contexts.saturating_add(1);
            crate::object_usage::reconcile(session);
        }
        "context.newPage" | "session.ensurePage" => {
            crate::object_usage::validate_creation(session, method, _params)?;
            session
                .limits
                .check_pages(session.pages.saturating_add(1))?;
            session.pending_pages = session.pending_pages.saturating_add(1);
            crate::object_usage::reconcile(session);
        }
        "page.goto" | "page.reload" | "page.goBack" | "page.goForward" | "page.frameGoto" => {
            session
                .limits
                .check_requests(session.requests.saturating_add(1))?;
            // Over budget does not cancel the document. The content worker
            // drops later side resources and the read returns degraded.
            let _ = session
                .limits
                .check_network_bytes(session.navigation_network_bytes, 4096);
            session.requests = session.requests.saturating_add(1);
        }
        _ => {}
    }
    Ok(())
}

struct SessionEngineGate<'a> {
    sessions: &'a mut HashMap<String, Session>,
    session_id: String,
    content_pid: u32,
    controller_pid: u32,
    content_cpu_baseline_ns: u64,
    controller_cpu_baseline_ns: u64,
    operation_id: String,
    control: Arc<RunControl>,
}

impl crate::supervisor::EngineGate for SessionEngineGate<'_> {
    fn is_cancelled(&self) -> bool {
        self.control
            .operation
            .is_cancelled(&self.session_id, &self.operation_id)
    }

    fn poll_control(&mut self) {
        apply_pending_heartbeats(self.sessions, &self.control);
        self.control
            .publish_sessions(snapshot_session_rows(self.sessions, &self.control));
    }

    fn note_inflight_engine(&mut self, request_id: u64, method: &str) {
        if let Some(session) = self.sessions.get_mut(&self.session_id) {
            session.inflight_engine_request_id = Some(request_id);
            session.inflight_engine_method = Some(method.to_owned());
        }
        self.control
            .publish_sessions(snapshot_session_rows(self.sessions, &self.control));
    }

    fn note_discarded_engine_result(&mut self, request_id: u64, ok: bool, error: Option<String>) {
        self.control
            .discarded_engine_results
            .fetch_add(1, Ordering::Relaxed);
        *self
            .control
            .late_engine_result
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(LateEngineResult {
            session_id: self.session_id.clone(),
            target_request_id: self.operation_id.clone(),
            engine_request_id: request_id,
            ok,
            error,
        });
        if let Some(session) = self.sessions.get_mut(&self.session_id) {
            session.discarded_engine_results = session.discarded_engine_results.saturating_add(1);
        }
    }

    fn note_discarded_count(&mut self, n: u64) {
        if n == 0 {
            return;
        }
        self.control
            .discarded_engine_results
            .fetch_add(n, Ordering::Relaxed);
        if let Some(session) = self.sessions.get_mut(&self.session_id) {
            session.discarded_engine_results = session.discarded_engine_results.saturating_add(n);
        }
    }

    fn inflight_engine_id(&self) -> Option<u64> {
        self.sessions
            .get(&self.session_id)
            .and_then(|session| session.inflight_engine_request_id)
    }

    fn before_call(&mut self, method: &str, params: &serde_json::Value) -> Result<(), String> {
        self.poll_control();
        if self.is_cancelled() {
            return Err("cancelled".into());
        }
        gate_session_engine(
            self.sessions,
            &self.session_id,
            self.content_pid,
            self.controller_pid,
            self.content_cpu_baseline_ns,
            self.controller_cpu_baseline_ns,
            method,
            params,
        )
    }

    fn after_call(&mut self, method: &str, params: &Value, ok: bool, result: &Value) -> Result<(), String> {
        let session = self.sessions.get_mut(&self.session_id).ok_or("session was closed")?;
        crate::object_usage::after_call(session, method, params, ok, result)
    }

    fn after_records(&mut self, records: &crate::record_usage::RecordUsage) -> Result<(), String> {
        apply_record_limits(self.sessions, &self.session_id, records)
    }
}

fn apply_record_limits(
    sessions: &mut HashMap<String, Session>,
    session_id: &str,
    records: &crate::record_usage::RecordUsage,
) -> Result<(), String> {
    if records.retention_overflow {
        return Err("retained page records exceeded their memory budget; close the page or session to release its history".to_owned());
    }
    let Some(session) = sessions.get_mut(session_id) else {
        return Err("session was closed".to_owned());
    };
    let console_bytes = records.console_bytes;
    let download_bytes = records.download_bytes;
    session.limits.check_console_bytes(0, console_bytes)?;
    session.limits.check_download_bytes(0, download_bytes)?;
    session.console_bytes = console_bytes;
    session.download_bytes = download_bytes;
    // `network_bytes` is what the current document has loaded. Less than last
    // time means that a click or a script led to another one, which has its own
    // budget, as after `begin_navigation`. The session total only grows.
    let snapshot = records.network_bytes;
    let known = session.navigation_network_bytes;
    let new = if snapshot < known { snapshot } else { snapshot - known };
    session.navigation_network_bytes = snapshot;
    session.network_bytes = session.network_bytes.saturating_add(new);
    session
        .limits
        .check_network_bytes(0, session.navigation_network_bytes)?;
    Ok(())
}

impl Daemon {
    fn attach_session_metrics(&self, session_id: &str, response: &mut Response) {
        if let Some(session) = self.sessions.get(session_id) {
            response.metrics.network_bytes = session.network_bytes;
            response.metrics.peak_rss_bytes = session.peak_rss_bytes;
        }
        if response.metrics.peak_rss_bytes == 0 {
            response.metrics.peak_rss_bytes = sample_rss_bytes(self.content.pid());
        }
    }
}

fn random_token() -> io::Result<String> {
    use std::io::Read;
    let mut bytes = [0_u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn request_agent_id(request: &Request) -> Option<String> {
    request
        .payload
        .get("agent_id")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub fn socket_exists(path: &Path) -> bool {
    path.exists()
}

#[cfg(test)]
mod script_stage_tests {
    use super::{
        bind_socket_healing_stale, copy_granted_modules, isolated_id, path_is_within_root,
        record_trace_outcome, refuse_unbounded_script_root, remove_script_stage, script_stage_dir,
        stage_script_for_controller,
    };
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};

    fn unique_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir()
            .join("greppy-stage-unit")
            .join("bounded")
            .join(format!("r{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn parse_result_cursor_reads_digest_and_offset() {
        let digest = "ab".repeat(32);
        let (got, offset) = super::parse_result_cursor(&format!("sha256:{digest}:12")).unwrap();
        assert_eq!(got, digest);
        assert_eq!(offset, 12);
        assert!(super::parse_result_cursor("offset=12").is_err());
        assert!(super::parse_result_cursor("sha256:short:0").is_err());
        assert!(super::parse_result_cursor(&format!("sha256:{digest}:x")).is_err());
    }

    #[test]
    fn structured_find_and_extract_preserve_raw_evaluate_envelope() {
        let serialized = json!({
            "o": [
                {"k": "count", "v": {"n": 1.0}},
                {"k": "nodes", "v": {"a": [{"o": [{"k": "text", "v": {"s": "match"}}]}]}},
            ]
        });
        let expected = json!({
            "session_id": "strict-csp",
            "value": {"count": 1.0, "nodes": [{"text": "match"}]},
            "serialized": serialized,
            "untrusted_content_boundary": "UNTRUSTED_PAGE_CONTENT",
        });

        for operation in ["find", "extract"] {
            let request = super::Request::new(
                format!("structured-{operation}"),
                "web.structured_dom",
                json!({"op": operation}),
            );
            let response = super::Daemon::structured_dom_response(
                &request,
                "strict-csp",
                expected["serialized"].clone(),
            );

            assert_eq!(response.operation, "web.evaluate");
            assert_eq!(response.result, Some(expected.clone()));
        }
    }

    #[test]
    fn trace_overflow_warning_preserves_completed_mutation_outcome() {
        let request = super::Request::new("trace-overflow", "web.click", json!({}));
        let mut mutation_count = 0;
        mutation_count += 1;
        let mut response = super::Response::ok(
            &request,
            json!({"clicked": true, "mutation_count": mutation_count}),
        );
        let mut trace = crate::playwright_trace::TraceRecorder::new().unwrap();
        trace.fill_to_recording_limit();
        let mut trace = Some(trace);
        record_trace_outcome(
            &mut trace,
            "web.click",
            crate::playwright_trace::trace_time_ms(),
            &mut response,
        );

        assert_eq!(mutation_count, 1);
        assert_eq!(response.status, "ok");
        assert_eq!(response.result.as_ref().unwrap()["clicked"], true);
        assert_eq!(response.result.as_ref().unwrap()["mutation_count"], 1);
        let warning = response.result.as_ref().unwrap()["warnings"][0]
            .as_str()
            .unwrap();
        assert!(warning.contains("trace recording exceeded"));
        assert!(warning.chars().count() <= 256);
        assert!(trace.is_none(), "overflowed recorder must be discarded");
    }

    #[test]
    fn isolated_id_rejects_path_escape() {
        assert!(isolated_id("wrs_abc").is_ok());
        assert!(isolated_id("../etc").is_err());
        assert!(isolated_id("a/b").is_err());
        assert!(isolated_id("").is_err());
    }

    #[test]
    fn refuse_unbounded_script_root_rejects_system_and_home() {
        assert!(refuse_unbounded_script_root(Path::new("/")).is_err());
        if Path::new("/etc").exists() {
            assert!(refuse_unbounded_script_root(Path::new("/etc")).is_err());
        }
        if let Ok(home) = std::env::var("HOME") {
            if Path::new(&home).exists() {
                assert!(refuse_unbounded_script_root(Path::new(&home)).is_err());
            }
        }
        let root = unique_root("refuse");
        assert!(
            refuse_unbounded_script_root(&root).is_ok(),
            "{}",
            root.display()
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn stage_uses_isolated_temp_and_skips_symlink_escape() {
        let root = unique_root("stage");
        fs::write(root.join("entry.mjs"), "export const n = 1;\n").unwrap();
        fs::write(root.join("helper.mjs"), "export const n = 2;\n").unwrap();
        let secret = root.join("secret.mjs");
        let _ = fs::remove_file(&secret);
        symlink("/etc/passwd", &secret).unwrap();

        let controller_root = unique_root("controller-stage");
        let staged = stage_script_for_controller(
            &controller_root,
            root.join("entry.mjs").to_str().unwrap(),
            "run_stage",
            "wrs_stage1",
            "wrq_stage1",
        )
        .expect("stage");
        let staged = PathBuf::from(staged);
        let expected =
            script_stage_dir(&controller_root, "run_stage", "wrs_stage1", "wrq_stage1").unwrap();
        assert!(expected.starts_with(&controller_root));
        assert!(
            path_is_within_root(&expected, &staged.canonicalize().unwrap()),
            "{}",
            staged.display()
        );
        assert!(expected.join("helper.mjs").is_file());
        assert!(
            !expected.join("secret.mjs").exists(),
            "symlink escape must not be staged"
        );
        remove_script_stage(
            &controller_root,
            "run_stage",
            "wrs_stage1",
            Some("wrq_stage1"),
        );
        assert!(!expected.exists(), "per-request stage must be cleaned up");
        let _ = fs::remove_dir_all(controller_root);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn copy_granted_modules_excludes_only_its_nested_output() {
        let root = unique_root("nested-output");
        fs::create_dir_all(root.join("cache")).unwrap();
        fs::write(root.join("main.mjs"), "import './cache/old.mjs';\n").unwrap();
        fs::write(root.join("cache/old.mjs"), "export const n = 7;\n").unwrap();
        let dest = root.join("cache/request/stage");
        let mut files = 0;
        let mut bytes = 0;
        copy_granted_modules(&root, &root, &dest, &mut files, &mut bytes).unwrap();
        assert_eq!(files, 2);
        assert_eq!(
            fs::read_to_string(dest.join("cache/old.mjs")).unwrap(),
            "export const n = 7;\n"
        );
        assert!(dest.join("main.mjs").is_file());
        assert!(!dest.join("cache/request/stage").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn copy_granted_modules_fails_closed_on_walk_escape() {
        let root = unique_root("walk");
        let outside = std::env::temp_dir()
            .join("greppy-stage-unit")
            .join("outside")
            .join(format!("r{}", std::process::id()));
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("escape.mjs"), "export const n = 0;\n").unwrap();
        let dest = unique_root("walk-dest");
        let err = copy_granted_modules(&root, &outside, &dest, &mut 0, &mut 0).unwrap_err();
        assert!(err.contains("escaped granted root"), "{err}");
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
        let _ = fs::remove_dir_all(dest);
    }

    #[test]
    fn socket_bind_heals_only_a_stale_path() {
        let root = unique_root("socket");
        let path = root.join("runtime.sock");

        let live = UnixListener::bind(&path).unwrap();
        let error = bind_socket_healing_stale(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
        assert!(
            UnixStream::connect(&path).is_ok(),
            "live listener was displaced"
        );

        drop(live);
        let healed = bind_socket_healing_stale(&path).expect("stale socket should be replaced");
        assert!(
            UnixStream::connect(&path).is_ok(),
            "healed listener is not live"
        );
        drop(healed);
        let _ = fs::remove_dir_all(root);
    }
}
#[cfg(test)]
mod redirect_chain_tests {
    use super::redirect_chain;
    use serde_json::json;

    #[test]
    fn engine_failure_guidance_is_nonretrying() {
        for operation in ["web.read", "web.click"] {
            let request = super::Request::new("recovery-contract", operation, json!({}));
            let error = super::engine_error(&request, "navigation timed out", 34)
                .error
                .unwrap();
            assert_eq!(error.code, "engine_error");
            assert_eq!(error.exit_code, 34);
            assert!(!error.retryable);
            assert!(error.next_action.contains("greppy web doctor"));
            assert!(error.next_action.contains("do not automatically repeat"));
            assert!(!error.next_action.contains("retry the operation"));
        }
    }

    #[test]
    fn trusted_transfer_limit_preserves_resource_error_and_exit_contract() {
        let request = super::Request::new("artifact-limit", "web.read", json!({}));
        let response = super::engine_error(
            &request,
            "resource_limit: artifact limit exceeded (100 > 8)",
            34,
        );
        assert_eq!(response.status, "error");
        let error = response.error.unwrap();
        assert_eq!(error.code, "resource_limit");
        assert_eq!(error.exit_code, 37);
        assert_eq!(error.message.as_ref(), "artifact limit exceeded (100 > 8)");
        assert!(!error.retryable);
        let unrelated = super::engine_error(
            &request,
            "page JavaScript raised Error: resource_limit: page data",
            34,
        );
        let error = unrelated.error.unwrap();
        assert_eq!(error.code, "engine_error");
        assert_eq!(error.exit_code, 34);
    }

    #[test]
    fn a_text_target_is_also_looked_for_within_a_longer_text() {
        let looser = super::within_a_longer_text(&json!({"type": "text", "value": "Jetzt  (neu)"}));
        let looser = looser.expect("a looser target");
        assert_eq!(looser["flags"], "iu");
        assert_eq!(
            looser["value"],
            r"(^|[^\p{L}\p{N}])Jetzt\s+\(neu\)($|[^\p{L}\p{N}])"
        );
        for other in [
            json!({"type": "text", "value": " "}),
            json!({"type": "text", "value": "x", "flags": "i"}),
            json!({"type": "css", "value": "x"}),
        ] {
            assert!(super::within_a_longer_text(&other).is_none(), "{other}");
        }
    }

    #[test]
    fn missing_target_guidance_differs_from_ambiguous_target_guidance() {
        let request = super::Request::new("locator-diagnostic", "web.click", json!({}));
        let missing = super::locator_error(
            &request,
            "timed out waiting for actionable locator target (failed_check=attached; count=0)",
        );
        assert_eq!(missing.status, "error");
        let error = missing.error.unwrap();
        assert_eq!(error.code, "NO_MATCH");
        assert_eq!(error.exit_code, 34);
        assert!(!error.retryable);
        assert!(error.next_action.contains("no target matched"));
        assert!(!error.next_action.contains("narrow"));
        let ambiguous = super::locator_error(&request, "strict mode: selector matched 2 nodes");
        let error = ambiguous.error.unwrap();
        assert_eq!(error.code, "AMBIGUOUS_TARGET");
        assert_eq!(error.exit_code, 34);
        assert!(error.next_action.contains("narrow"));
    }

    #[test]
    fn failed_action_observation_cannot_extend_its_request_budget() {
        use std::time::Duration;
        assert_eq!(
            super::failure_observation_budget(30_000, Duration::ZERO),
            Duration::from_secs(2)
        );
        assert_eq!(
            super::failure_observation_budget(1_000, Duration::from_millis(750)),
            Duration::from_millis(250)
        );
        assert_eq!(
            super::failure_observation_budget(1_000, Duration::from_secs(1)),
            Duration::ZERO
        );
        assert_eq!(
            super::failure_observation_budget(1_000, Duration::from_secs(2)),
            Duration::ZERO
        );
        assert_eq!(
            super::failure_observation_budget(0, Duration::ZERO),
            Duration::ZERO
        );
    }

    #[test]
    fn policy_denial_has_nonretrying_profile_guidance() {
        let mut request = super::Request::new("policy-test", "web.open", json!({}));
        request.session_id = Some("wrs_policy_test".into());
        let response = super::engine_error(
            &request,
            "policy_denied: research profile denies loopback and private networks",
            34,
        );
        let error = response.error.unwrap();
        assert_eq!(error.code, "policy_denied");
        assert_eq!(error.exit_code, 34);
        assert!(!error.retryable);
        assert_eq!(error.session_id, request.session_id);
        assert!(error
            .next_action
            .contains("session create --profile project --json"));
        assert!(error.next_action.contains("explicitly requested local"));
        assert!(error
            .next_action
            .contains("LAN and cloud metadata remain blocked"));
        assert!(!error.next_action.contains("retry the operation"));
    }

    #[test]
    fn policy_denial_never_suggests_project_as_metadata_bypass() {
        for reason in [
            "cloud metadata endpoint denied",
            "LAN and non-public endpoints denied",
        ] {
            let request = super::Request::new("policy-test", "web.open", json!({}));
            let response = super::engine_error(&request, format!("policy_denied: {reason}"), 34);
            let error = response.error.unwrap();
            assert_eq!(error.code, "policy_denied");
            assert!(!error.retryable);
            assert!(!error.next_action.contains("session create"));
            assert!(error.next_action.contains("permitted public"));
        }
    }

    #[test]
    fn parse_ps_time_minutes_and_seconds() {
        assert_eq!(super::parse_ps_time("0:01.50"), 1500);
        assert_eq!(super::parse_ps_time("1:00.00"), 60_000);
        assert_eq!(super::parse_ps_time("0:00.15"), 150);
        assert_eq!(super::parse_ps_time("2:26.50"), 146_500);
        assert_eq!(super::parse_ps_time("1:02:03"), 3_723_000);
        assert_eq!(super::parse_ps_time(""), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_cpu_keeps_subsecond_ticks_and_handles_parenthesized_names() {
        let stat = "123 (controller ) worker) R 1 2 3 4 5 6 7 8 9 10 7 3 99 88";
        assert_eq!(super::proc_stat_cpu_ns(stat, 100), Some(100_000_000));
        assert_eq!(super::proc_stat_cpu_ns(stat, 1000), Some(10_000_000));
        assert_eq!(super::proc_stat_cpu_ns(stat, 0), None);
        assert_eq!(super::proc_stat_cpu_ns("123 (worker) R 1", 100), None);
        assert_eq!(super::proc_stat_cpu_ns("123 worker R 1", 100), None);
        let invalid = stat.replace("7 3 99", "oops 3 99");
        assert_eq!(super::proc_stat_cpu_ns(&invalid, 100), None);
    }

    #[test]
    fn sample_cpu_ms_sees_this_process() {
        let start = std::time::Instant::now();
        let mut acc = 0_u64;
        while start.elapsed() < std::time::Duration::from_millis(30) {
            acc = acc.wrapping_add((0..10_000).sum());
        }
        std::hint::black_box(acc);
        let ns = super::sample_cpu_ns(std::process::id());
        assert!(
            ns > 1_000_000,
            "this process should have >1ms CPU after a 30ms spin, got {ns} ns"
        );
        let ms = super::sample_cpu_ms(std::process::id());
        assert!(ms > 0, "this process should have nonzero CPU, got {ms}");
    }

    #[test]
    fn serialized_operation_cpu_deltas_stay_with_their_session() {
        let mut session_a = super::Session::new("a", "run", super::NetworkProfile::Research);
        let mut session_b = super::Session::new("b", "run", super::NetworkProfile::Research);
        let request = super::Request::new("cpu", "web.read", json!({}));
        let mut failed = super::Response::error(
            &request,
            super::ErrorObject::new("failed", "failed", "cpu", 1, "retry"),
        );
        failed.metrics.content_cpu_ms = 999_999;
        failed.metrics.controller_cpu_ms = 999_999;

        super::account_operation_cpu(
            &mut session_a,
            &mut failed,
            (7, 100),
            (7, 110),
            (9, 200),
            (9, 203),
            0,
        );
        super::account_operation_cpu(
            &mut session_b,
            &mut failed,
            (7, 110),
            (7, 150),
            (9, 203),
            (9, 210),
            0,
        );
        super::account_operation_cpu(
            &mut session_a,
            &mut failed,
            (7, 150),
            (7, 151),
            (9, 210),
            (9, 211),
            0,
        );

        assert_eq!(session_a.content_cpu_used_ns, 11);
        assert_eq!(session_b.content_cpu_used_ns, 40);
        assert_eq!(session_a.controller_cpu_used_ns, 4);
        assert_eq!(session_b.controller_cpu_used_ns, 7);
        assert_eq!(failed.status, "error");
        assert_eq!(failed.metrics.content_cpu_ms, 999_999);
    }

    #[test]
    fn repeated_session_operations_exhaust_the_cumulative_cpu_limit() {
        let mut session = super::Session::new("cpu", "run", super::NetworkProfile::Research);
        session.limits.content_cpu_time = std::time::Duration::from_nanos(10);

        session.content_cpu_used_ns += 6;
        assert!(session
            .limits
            .check_cpu_time(
                std::time::Duration::from_nanos(session.content_cpu_used_ns),
                session.limits.content_cpu_time,
                "content",
            )
            .is_ok());

        session.content_cpu_used_ns += 5;
        assert!(session
            .limits
            .check_cpu_time(
                std::time::Duration::from_nanos(session.content_cpu_used_ns),
                session.limits.content_cpu_time,
                "content",
            )
            .is_err());
    }

    #[test]
    fn worker_restart_does_not_reset_or_underflow_session_cpu() {
        let mut session = super::Session::new("restart", "run", super::NetworkProfile::Research);
        let request = super::Request::new("restart", "web.read", json!({}));
        let mut response = super::Response::ok(&request, json!({}));
        super::account_operation_cpu(
            &mut session,
            &mut response,
            (11, 100),
            (11, 107),
            (12, 5),
            (12, 8),
            0,
        );
        super::account_operation_cpu(
            &mut session,
            &mut response,
            (11, 107),
            (12, 1),
            (12, 8),
            (13, 1),
            0,
        );
        assert_eq!(session.content_cpu_used_ns, 7);
        assert_eq!(session.controller_cpu_used_ns, 3);

        super::account_operation_cpu(
            &mut session,
            &mut response,
            (12, 1),
            (12, 4),
            (13, 1),
            (13, 4),
            0,
        );
        assert_eq!(session.content_cpu_used_ns, 10);
        assert_eq!(session.controller_cpu_used_ns, 6);
        assert_eq!(session.navigation_content_cpu_ns, 10);
    }

    #[test]
    fn a_recycled_worker_still_reports_content_cpu() {
        let mut session = super::Session::new("recycle", "run", super::NetworkProfile::Research);
        let request = super::Request::new("recycle", "web.read", json!({}));
        let mut response = super::Response::ok(&request, json!({}));
        super::account_operation_cpu(
            &mut session,
            &mut response,
            (20, 0),
            (21, 50),
            (3, 0),
            (3, 0),
            6_500_000_000,
        );
        assert_eq!(response.metrics.content_cpu_ms, 6_500);
        assert_eq!(session.content_cpu_used_ns, 6_500_000_000);
        assert_ne!(response.metrics.content_cpu_ms, 0);
    }

    #[test]
    fn a_new_navigation_clears_the_page_budget_and_keeps_the_session_total() {
        let mut session = super::Session::new("nav", "run", super::NetworkProfile::Research);
        session.limits.content_cpu_time = std::time::Duration::from_nanos(10);
        let request = super::Request::new("nav", "web.read", json!({}));
        let mut response = super::Response::ok(&request, json!({}));
        super::account_operation_cpu(
            &mut session,
            &mut response,
            (1, 0),
            (1, 30),
            (2, 0),
            (2, 0),
            0,
        );
        assert!(session
            .limits
            .check_cpu_time(
                std::time::Duration::from_nanos(session.navigation_content_cpu_ns),
                session.limits.content_cpu_time,
                "content",
            )
            .is_err());
        session.begin_navigation();
        assert_eq!(session.navigation_content_cpu_ns, 0);
        assert_eq!(session.content_cpu_used_ns, 30);
        assert!(session
            .limits
            .check_cpu_time(
                std::time::Duration::from_nanos(session.navigation_content_cpu_ns),
                session.limits.content_cpu_time,
                "content",
            )
            .is_ok());
    }

    #[test]
    fn a_new_navigation_resets_the_network_budget_without_rebilling_old_responses() {
        let mut sessions = std::collections::HashMap::new();
        let mut session = super::Session::new("nav", "run", super::NetworkProfile::Research);
        session.limits.max_network_bytes = 100;
        session.transition(super::SessionState::Ready).unwrap();
        sessions.insert("nav".to_owned(), session);
        let usage = |network_bytes| crate::record_usage::RecordUsage {
            console_bytes: 0,
            download_bytes: 0,
            network_bytes,
            retention_overflow: false,
        };
        super::apply_record_limits(&mut sessions, "nav", &usage(80)).unwrap();
        assert_eq!(sessions["nav"].navigation_network_bytes, 80);
        assert_eq!(sessions["nav"].network_bytes, 80);
        // The same snapshot is the retained log, not a second copy of those bytes.
        super::apply_record_limits(&mut sessions, "nav", &usage(80)).unwrap();
        assert_eq!(sessions["nav"].network_bytes, 80);
        let exceeded = super::apply_record_limits(&mut sessions, "nav", &usage(120)).unwrap_err();
        assert!(exceeded.contains("network limit"), "{exceeded}");
        assert_eq!(sessions["nav"].state, super::SessionState::Ready);
        assert_eq!(sessions["nav"].network_bytes, 120);
        sessions.get_mut("nav").unwrap().begin_navigation();
        assert_eq!(sessions["nav"].navigation_network_bytes, 0);
        assert_eq!(sessions["nav"].network_bytes, 120);
        // Goto clears the previous document, so the next snapshot is a new page.
        super::apply_record_limits(&mut sessions, "nav", &usage(60)).unwrap();
        assert_eq!(sessions["nav"].navigation_network_bytes, 60);
        assert_eq!(sessions["nav"].network_bytes, 180);
        assert_ne!(sessions["nav"].state, super::SessionState::Failed);
    }

    #[test]
    fn a_session_that_a_broken_request_left_busy_is_left_alone_like_any_other() {
        let mut session = super::Session::new("nav", "run", super::NetworkProfile::Research);
        session.transition(super::SessionState::Ready).unwrap();
        session.begin_operation("broke off").unwrap();
        let now = session.last_heartbeat;
        assert!(!super::is_left_alone(&session, now));
        assert!(!super::is_left_alone(&session, now + session.limits.idle_ttl));
        let later = now + session.limits.idle_ttl + std::time::Duration::from_secs(1);
        assert!(super::is_left_alone(&session, later));
    }

    #[test]
    fn a_budget_failure_returns_the_session_to_ready() {
        let mut session = super::Session::new("nav", "run", super::NetworkProfile::Research);
        session.transition(super::SessionState::Ready).unwrap();
        session.begin_operation("op").unwrap();
        session.navigation_content_cpu_ns = 99;
        session.navigation_network_bytes = 50;
        session.transition(super::SessionState::Failed).unwrap();
        super::release_navigation_budget(&mut session);
        assert_eq!(session.state, super::SessionState::Ready);
        assert_eq!(session.navigation_content_cpu_ns, 0);
        assert_eq!(session.navigation_network_bytes, 0);
        assert_eq!(session.content_cpu_used_ns, 0);
    }

    #[test]
    fn recorded_main_frame_hops_are_kept() {
        let requests = json!([
            {"url": "http://example.test/start", "main_frame": true},
            {"url": "http://example.test/asset.css", "main_frame": false},
            {"url": "http://example.test/end", "main_frame": true, "redirect": true}
        ]);
        let chain = redirect_chain(
            "http://example.test/start",
            Some(&json!("http://example.test/end")),
            Some(&requests),
        );
        assert_eq!(
            chain,
            vec![
                "http://example.test/start".to_owned(),
                "http://example.test/end".to_owned()
            ]
        );
    }

    #[test]
    fn earlier_navigations_are_no_redirects() {
        let requests = json!([
            {"url": "https://a.test/", "main_frame": true},
            {"url": "https://search.test/?q=a", "main_frame": true},
            {"url": "https://a.test/", "main_frame": true},
            {"url": "https://a.test/de", "main_frame": true, "redirect": true}
        ]);
        let end = json!("https://a.test/de");
        assert_eq!(
            redirect_chain("https://a.test/", Some(&end), Some(&requests)),
            ["https://a.test/", "https://a.test/de"]
        );
    }

    #[test]
    fn final_url_is_appended_when_requests_are_missing() {
        let chain = redirect_chain(
            "http://example.test/start",
            Some(&json!("http://example.test/end")),
            None,
        );
        assert_eq!(
            chain,
            vec![
                "http://example.test/start".to_owned(),
                "http://example.test/end".to_owned()
            ]
        );
    }

    #[test]
    fn redact_secrets_masks_userinfo_and_password_query() {
        assert_eq!(
            super::redact_secrets("https://alice:s3cret@example.test/x"),
            "https://alice:****@example.test/x"
        );
        let masked = super::redact_secrets("http://example.test/?password=s3cret&q=1");
        assert!(!masked.contains("s3cret"), "{masked}");
        assert!(masked.contains("password=****"), "{masked}");
    }

    #[test]
    fn redact_secrets_masks_authorization_cookie_and_bearer() {
        for sample in [
            "Authorization: Bearer s3cret",
            "Cookie: session=s3cret; theme=dark",
            "Set-Cookie: id=s3cret; HttpOnly",
            "proxy-authorization: Basic s3cret",
            "token leaked as Bearer s3cret in log",
            "https://example.test/?access_token=s3cret",
        ] {
            let masked = super::redact_secrets(sample);
            assert!(!masked.contains("s3cret"), "{sample} -> {masked}");
        }
    }

    #[test]
    fn redact_json_masks_header_objects_and_credential_keys() {
        let masked = super::redact_json(json!({
            "requests": [{
                "url": "https://alice:s3cret@example.test/",
                "headers": [
                    {"name": "Authorization", "value": "Bearer s3cret"},
                    {"name": "Accept", "value": "text/html"}
                ]
            }],
            "cookies": [{"value": "s3cret"}]
        }));
        let dumped = masked.to_string();
        assert!(!dumped.contains("s3cret"), "{dumped}");
        assert!(dumped.contains("Accept"), "{dumped}");
        assert!(dumped.contains("text/html"), "{dumped}");
    }

    #[test]
    fn journal_line_includes_request_id_for_correlation() {
        let line = super::journal_line(
            "session.ready",
            "wrs_1",
            "run_x",
            "wrq_9",
            json!({ "profile": "project" }),
        );
        assert_eq!(line["event"], "session.ready");
        assert_eq!(line["session_id"], "wrs_1");
        assert_eq!(line["run_id"], "run_x");
        assert_eq!(line["request_id"], "wrq_9");
        assert_eq!(line["extra"]["profile"], "project");
    }

    fn sample_manifest(sensitive: bool, digest_hex: &str) -> crate::artifacts::ArtifactManifest {
        crate::artifacts::ArtifactManifest {
            contract: "greppy.web-runtime.artifact-manifest.v1".to_owned(),
            digest: crate::artifacts::DigestFields {
                algorithm: "sha256".to_owned(),
                hex: digest_hex.to_owned(),
            },
            byte_count: 12,
            media_type: "text/plain".to_owned(),
            producing_operation: "web.read".to_owned(),
            session_id: "wrs_1".to_owned(),
            run_id: "run".to_owned(),
            timestamp: "0.000Z".to_owned(),
            redaction_status: if sensitive {
                "redacted_for_model".to_owned()
            } else {
                "not_redacted".to_owned()
            },
            sensitive,
            credential_labeled: sensitive,
            object_path: format!("objects/sha256/{digest_hex}"),
        }
    }

    #[test]
    fn model_facing_source_truncates_long_text() {
        let long = "x".repeat(5000);
        let manifest = sample_manifest(false, "abc");
        let compact = super::model_facing_source(
            json!({
                "text": long,
                "digest": "abc"
            }),
            &manifest,
        )
        .unwrap();
        assert_eq!(compact["text_truncated"], true);
        assert_eq!(compact["text"].as_str().unwrap().chars().count(), 4096);
        assert_eq!(compact["full_text"], "artifact");
        assert_eq!(compact["digest"], "abc");
        assert_eq!(compact["path"], "objects/sha256/abc");
        assert_eq!(compact["label"], "web.read");
        assert_eq!(compact["redaction_status"], "not_redacted");
    }

    #[test]
    fn model_facing_source_preserves_unicode_at_the_character_boundary() {
        let manifest = sample_manifest(false, "abc");
        for (length, truncated) in [(4095, false), (4096, false), (4097, true)] {
            let compact = super::model_facing_source(
                json!({"text": "🦀".repeat(length), "digest": "abc"}),
                &manifest,
            )
            .unwrap();
            assert_eq!(compact["text"], "🦀".repeat(length.min(4096)));
            assert_eq!(compact["text_truncated"], truncated);
            assert_eq!(compact["full_text"].is_null(), !truncated);
        }
    }

    #[test]
    fn model_facing_source_omits_sensitive_bytes_from_payload() {
        let secret = "SUPER_SECRET_TOKEN_value=hunter2";
        let digest = crate::artifacts::hex_sha256(secret.as_bytes());
        let manifest = sample_manifest(true, &digest);
        let compact = super::model_facing_source(
            json!({
                "text": secret,
                "html": format!("<p>{secret}</p>"),
                "full_text": secret,
                "bytes": secret,
                "digest": digest,
                "title": "ok",
            }),
            &manifest,
        )
        .unwrap();
        let dumped = compact.to_string();
        assert!(
            !dumped.contains("SUPER_SECRET_TOKEN"),
            "sensitive bytes leaked into model-facing payload: {dumped}"
        );
        assert!(
            !dumped.contains("hunter2"),
            "sensitive bytes leaked into model-facing payload: {dumped}"
        );
        assert!(compact.get("text").is_none(), "{compact:?}");
        assert!(compact.get("html").is_none(), "{compact:?}");
        assert!(compact.get("full_text").is_none(), "{compact:?}");
        assert!(compact.get("bytes").is_none(), "{compact:?}");
        assert_eq!(compact["digest"], digest);
        assert_eq!(compact["path"], format!("objects/sha256/{digest}"));
        assert_eq!(compact["label"], "web.read");
        assert_eq!(compact["redaction_status"], "redacted_for_model");
        assert_eq!(compact["title"], "ok");
    }

    #[test]
    fn model_facing_observe_payload_omits_sensitive_html() {
        let secret = "observe-secret-cookie=s3cret";
        let digest = crate::artifacts::hex_sha256(secret.as_bytes());
        let manifest = sample_manifest(true, &digest);
        let payload =
            super::model_facing_observe_payload("html", "html", secret, &manifest).unwrap();
        let dumped = payload.to_string();
        assert!(!dumped.contains("s3cret"), "{dumped}");
        assert!(!dumped.contains("observe-secret-cookie"), "{dumped}");
        assert!(payload.get("html").is_none(), "{payload:?}");
        assert_eq!(payload["format"], "html");
        assert_eq!(payload["digest"], digest);
        assert_eq!(payload["path"], format!("objects/sha256/{digest}"));
        assert_eq!(payload["label"], "web.read");
        assert_eq!(payload["redaction_status"], "redacted_for_model");
    }

    #[test]
    fn model_facing_source_fails_closed_without_digest_when_sensitive() {
        let manifest = sample_manifest(true, "");
        let err = super::model_facing_source(json!({ "text": "secret", "digest": "" }), &manifest)
            .unwrap_err();
        assert!(err.contains("digest"), "{err}");
    }

    #[test]
    fn html_from_page_content_rejects_missing_html() {
        assert_eq!(
            super::Daemon::html_from_page_content(&json!({"html": "<p>ok</p>"})).unwrap(),
            "<p>ok</p>"
        );
        assert_eq!(
            super::Daemon::html_from_page_content(&json!({})).unwrap_err(),
            "page.content missing html"
        );
        assert_eq!(
            super::Daemon::html_from_page_content(&json!({"html": null})).unwrap_err(),
            "page.content missing html"
        );
    }
}
