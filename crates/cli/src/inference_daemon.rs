//! Shared lifecycle and local transport for the two embedded inference daemons.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

// Version 4 separates clients requiring actual backend status and strict macOS
// Metal loading from live version 3 daemons, which could silently use CPU.
pub(super) const PROTOCOL_VERSION: u32 = 4;
const READER_WORKERS: usize = 4;
const CONNECTION_READ_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECTION_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const LOOP_INTERVAL: Duration = Duration::from_millis(100);
const CRASH_COOLDOWN: Duration = Duration::from_secs(2);
const CAPACITY_RETRY_INITIAL_DELAY: Duration = Duration::from_millis(10);
const CAPACITY_RETRY_MAX_DELAY: Duration = Duration::from_millis(100);
const ENV_RUNTIME_DIR: &str = "GREPPY_RUNTIME_DIR";
const ENV_WEB_RUNTIME_DIR: &str = "GREPPY_WEB_RUNTIME_DIR";
/// Cold Qwen loads on a busy Mac can exceed a minute. Summary requests do not
/// spend that time against the inference deadline; the embedding daemon does
/// not use this budget.
pub(super) const SUMMARY_MODEL_LOAD_BUDGET: Duration = Duration::from_secs(180);
const SUMMARY_LOG_PREFIX: &str = "summarize-daemon";
const LOADING_STATUS_POLL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RequestOutcome<T> {
    Response(T),
    DaemonBusy,
    NoDaemon,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SpawnOutcome {
    Spawned,
    SpawnFailed,
    Contended,
    Cooldown,
    CoordinationFailed(String),
}

impl SpawnOutcome {
    pub(super) fn attempted(&self) -> bool {
        matches!(self, Self::Spawned | Self::SpawnFailed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LifecycleState {
    Starting,
    Loading,
    Ready,
    Evicted,
    Faulted,
}

impl LifecycleState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Loading => "loading",
            Self::Ready => "ready",
            Self::Evicted => "evicted",
            Self::Faulted => "faulted",
        }
    }
}

#[derive(Debug)]
struct RuntimeStatus {
    state: LifecycleState,
    state_started: Instant,
    active_request_id: Option<String>,
    active_request_started: Option<Instant>,
    completed_requests: u64,
    rejected_requests: u64,
    last_error: Option<String>,
    backend: Option<String>,
}

impl Default for RuntimeStatus {
    fn default() -> Self {
        Self {
            state: LifecycleState::Starting,
            state_started: Instant::now(),
            active_request_id: None,
            active_request_started: None,
            completed_requests: 0,
            rejected_requests: 0,
            last_error: None,
            backend: None,
        }
    }
}

struct RuntimeScope {
    identity: Option<Vec<u8>>,
    state_dir: std::path::PathBuf,
    #[cfg(unix)]
    socket_dir: std::path::PathBuf,
}

impl RuntimeScope {
    fn from_env() -> Self {
        Self::for_kind("embedding")
    }

    fn for_kind(kind: &str) -> Self {
        Self::from_roots(
            kind,
            env_absolute_path(ENV_RUNTIME_DIR),
            env_absolute_path(ENV_WEB_RUNTIME_DIR),
        )
    }

    fn from_roots(
        kind: &str,
        shared: Option<std::path::PathBuf>,
        browser: Option<std::path::PathBuf>,
    ) -> Self {
        // Browser isolation must never create another model owner. The legacy
        // runtime override still isolates an entire explicit test harness.
        let explicit_runtime = if kind == "web-runtime" {
            browser.or(shared)
        } else {
            shared
        };
        let identity = explicit_runtime
            .as_ref()
            .map(|path| runtime_identity(b"runtime-dir\0", path));
        let state_dir = explicit_runtime
            .as_ref()
            .cloned()
            .unwrap_or_else(default_runtime_dir)
            .join("daemon-state");
        #[cfg(unix)]
        let socket_dir = explicit_runtime
            .as_ref()
            .filter(|path| path.as_os_str().len() <= 32)
            .cloned()
            .unwrap_or_else(unix_runtime_dir);
        Self {
            identity,
            state_dir,
            #[cfg(unix)]
            socket_dir,
        }
    }
}

fn default_runtime_dir() -> std::path::PathBuf {
    #[cfg(unix)]
    {
        unix_runtime_dir()
    }
    #[cfg(windows)]
    {
        return std::env::temp_dir().join("greppy-daemon");
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::env::temp_dir().join("greppy-daemon")
    }
}

/// Own the heavy model allocation for one device across every normal Greppy
/// store and worktree. An explicit GREPPY_RUNTIME_DIR remains an intentional
/// isolation boundary for release harnesses; GREPPY_STORE_DIR is not.
pub(super) fn acquire_model_owner(
    kind: &str,
    device: &str,
) -> std::io::Result<greppy_core::cache::FileLock> {
    let runtime = RuntimeScope::from_env();
    let name = format!("inference-{kind}-{device}.owner");
    greppy_core::cache::acquire_named_lock_in(
        &runtime.state_dir,
        &name,
        greppy_core::cache::LockMode::Exclusive,
        false,
    )?
    .ok_or_else(|| std::io::Error::other(format!("failed to acquire {name}")))
}

fn env_absolute_path(name: &str) -> Option<std::path::PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .map(absolute_path)
}

fn absolute_path(path: std::path::PathBuf) -> std::path::PathBuf {
    if path.is_absolute() {
        path
    } else {
        std::path::absolute(&path).unwrap_or(path)
    }
}

fn runtime_identity(prefix: &[u8], path: &std::path::Path) -> Vec<u8> {
    let mut identity = Vec::with_capacity(prefix.len() + path.as_os_str().len());
    identity.extend_from_slice(prefix);
    identity.extend_from_slice(path.to_string_lossy().as_bytes());
    identity
}

/// The build a daemon was spawned from. Two builds that speak the same
/// protocol can still differ in behaviour, so a client never reuses a daemon
/// of another release or another binary: the version plus the executable's
/// size and modification time separate them without hashing the binary.
/// Read on every call, never cached: a long-lived client must follow an
/// upgrade of the executable, or it would spawn the new binary under the old
/// identity and the daemon would refuse the address.
fn build_identity() -> Vec<u8> {
    let mut identity = env!("CARGO_PKG_VERSION").as_bytes().to_vec();
    if let Some(meta) = std::env::current_exe()
        .ok()
        .and_then(|exe| std::fs::metadata(exe).ok())
    {
        identity.extend_from_slice(&meta.len().to_le_bytes());
        if let Some(modified) = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        {
            identity.extend_from_slice(&modified.as_secs().to_le_bytes());
        }
    }
    identity
}

fn endpoint_digest(kind: &str, identity: &str, runtime_identity: Option<&[u8]>) -> String {
    let mut hash = Sha256::new();
    hash.update(b"greppy-inference-daemon\0");
    hash.update(PROTOCOL_VERSION.to_le_bytes());
    hash.update(b"\0build\0");
    hash.update(build_identity());
    hash.update(kind.as_bytes());
    hash.update(b"\0");
    hash.update(identity.as_bytes());
    if let Some(runtime_identity) = runtime_identity {
        hash.update(b"\0runtime-scope\0");
        hash.update(runtime_identity);
    }
    hex_encode(&hash.finalize())[..32].to_string()
}

#[derive(Debug, Clone)]
pub(super) struct Endpoint {
    kind: &'static str,
    digest: String,
    address: String,
    state_dir: std::path::PathBuf,
}

impl Endpoint {
    pub(super) fn for_identity(kind: &'static str, identity: &str) -> Option<Self> {
        let runtime = RuntimeScope::for_kind(kind);
        let digest = endpoint_digest(kind, identity, runtime.identity.as_deref());
        #[cfg(unix)]
        let address = {
            ensure_private_dir(&runtime.socket_dir).ok()?;
            runtime
                .socket_dir
                .join(format!("{kind}-{digest}.sock"))
                .to_string_lossy()
                .into_owned()
        };
        #[cfg(windows)]
        let address = format!(r"\\.\pipe\greppy-{kind}-{digest}");
        #[cfg(not(any(unix, windows)))]
        return None;
        Some(Self {
            kind,
            digest,
            address,
            state_dir: runtime.state_dir,
        })
    }

    pub(super) fn address(&self) -> &str {
        &self.address
    }

    fn lock_name(&self) -> String {
        format!("daemon-{}-{}.owner", self.kind, self.digest)
    }

    fn spawn_lock_name(&self) -> String {
        format!("daemon-{}-{}.spawn", self.kind, self.digest)
    }

    fn cooldown_path(&self) -> std::path::PathBuf {
        self.state_dir
            .join(format!("{}-{}.cooldown", self.kind, self.digest))
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ServerPolicy {
    pub model_ttl: Duration,
    pub exit_ttl: Duration,
    pub request_deadline: Duration,
    pub hard_request_timeout: Option<Duration>,
    pub max_request_bytes: usize,
    pub max_response_bytes: usize,
}

struct RequestJob {
    id: String,
    raw: String,
    enqueued: Instant,
    deadline: Instant,
    stream: TransportStream,
}

#[derive(Default)]
struct FairQueueState {
    by_client: HashMap<String, VecDeque<RequestJob>>,
    rotation: VecDeque<String>,
}

#[derive(Default)]
struct FairRequestQueue {
    state: Mutex<FairQueueState>,
    ready: Condvar,
}

impl FairRequestQueue {
    fn push(&self, client_id: String, job: RequestJob) {
        if let Ok(mut state) = self.state.lock() {
            let is_new = !state.by_client.contains_key(&client_id);
            state
                .by_client
                .entry(client_id.clone())
                .or_default()
                .push_back(job);
            if is_new {
                state.rotation.push_back(client_id);
            }
            self.ready.notify_one();
        }
    }

    fn len(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.by_client.values().map(VecDeque::len).sum())
            .unwrap_or_default()
    }

    fn is_empty(&self) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.rotation.is_empty())
    }

    fn pop_timeout(&self, timeout: Duration) -> Option<RequestJob> {
        let mut state = self.state.lock().ok()?;
        if state.rotation.is_empty() {
            let waited = self.ready.wait_timeout(state, timeout).ok()?;
            state = waited.0;
            if state.rotation.is_empty() {
                return None;
            }
        }
        let client_id = state.rotation.pop_front()?;
        let (job, has_more) = {
            let queue = state.by_client.get_mut(&client_id)?;
            let job = queue.pop_front();
            (job, !queue.is_empty())
        };
        if has_more {
            state.rotation.push_back(client_id);
        } else {
            state.by_client.remove(&client_id);
        }
        job
    }
}

pub(super) fn request(
    endpoint: &Endpoint,
    mut value: serde_json::Value,
    timeout: Duration,
    max_request_bytes: usize,
    max_response_bytes: usize,
) -> RequestOutcome<serde_json::Value> {
    let Some(object) = value.as_object_mut() else {
        return RequestOutcome::Failed;
    };
    object.insert("protocol".into(), PROTOCOL_VERSION.into());
    object
        .entry("request_id")
        .or_insert_with(|| request_id().into());
    object
        .entry("client_id")
        .or_insert_with(|| std::process::id().to_string().into());

    let encoded = match serialize_json_frame(&value, max_request_bytes) {
        Ok(encoded) => encoded,
        Err(_) => return RequestOutcome::Failed,
    };
    let deadline = Instant::now() + timeout;
    let mut retry_delay = CAPACITY_RETRY_INITIAL_DELAY;
    let mut capacity_seen = false;
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return if capacity_seen {
                RequestOutcome::DaemonBusy
            } else {
                RequestOutcome::Failed
            };
        };
        if remaining.is_zero() {
            return if capacity_seen {
                RequestOutcome::DaemonBusy
            } else {
                RequestOutcome::Failed
            };
        }
        match request_once(endpoint, &encoded, deadline, max_response_bytes) {
            RequestAttempt::Response(response) => return RequestOutcome::Response(response),
            RequestAttempt::NoDaemon => return RequestOutcome::NoDaemon,
            RequestAttempt::Failed if capacity_seen => return RequestOutcome::DaemonBusy,
            RequestAttempt::Failed => return RequestOutcome::Failed,
            RequestAttempt::RetryableCapacity => {
                capacity_seen = true;
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return RequestOutcome::DaemonBusy;
                };
                std::thread::sleep(retry_delay.min(remaining));
                retry_delay = retry_delay
                    .checked_mul(2)
                    .unwrap_or(CAPACITY_RETRY_MAX_DELAY)
                    .min(CAPACITY_RETRY_MAX_DELAY);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RequestAttempt<T> {
    Response(T),
    RetryableCapacity,
    NoDaemon,
    Failed,
}

fn request_once(
    endpoint: &Endpoint,
    encoded: &[u8],
    deadline: Instant,
    max_response_bytes: usize,
) -> RequestAttempt<serde_json::Value> {
    request_once_with_transport(
        encoded,
        deadline,
        max_response_bytes,
        |timeout| TransportStream::connect(endpoint, timeout),
        Instant::now,
    )
}

// Keep one absolute request deadline across connection, write, read and capacity
// retries. Injectable connection and clock allow testing phase exhaustion with
// real socket frames, without sleeps or a scheduler-sensitive timing assertion.
fn request_once_with_transport(
    encoded: &[u8],
    deadline: Instant,
    max_response_bytes: usize,
    connect: impl FnOnce(Duration) -> std::io::Result<TransportStream>,
    mut now: impl FnMut() -> Instant,
) -> RequestAttempt<serde_json::Value> {
    let remaining = deadline.saturating_duration_since(now());
    if remaining.is_zero() {
        return RequestAttempt::Failed;
    }
    let mut stream = match connect(remaining) {
        Ok(stream) => stream,
        Err(error) if no_daemon_error(&error) => return RequestAttempt::NoDaemon,
        Err(_) => return RequestAttempt::Failed,
    };
    let remaining = deadline.saturating_duration_since(now());
    if remaining.is_zero() {
        return RequestAttempt::Failed;
    }
    let write_timeout = CONNECTION_WRITE_TIMEOUT.min(remaining);
    if stream.set_timeouts(write_timeout, remaining).is_err() {
        return RequestAttempt::Failed;
    }
    if write_frame(&mut stream, encoded, write_timeout).is_err() {
        return RequestAttempt::Failed;
    }
    let remaining = deadline.saturating_duration_since(now());
    if remaining.is_zero() {
        return RequestAttempt::Failed;
    }
    let response = match read_frame(&mut stream, max_response_bytes, remaining) {
        Ok(response) => response,
        Err(_) => return RequestAttempt::Failed,
    };
    // A readable response can race with expiry (or a descheduled caller).
    // Do not accept it as an on-time result merely because the read succeeded.
    if now() >= deadline {
        return RequestAttempt::Failed;
    }
    match serde_json::from_str(&response) {
        Ok(response) if retryable_capacity_response(&response) => RequestAttempt::RetryableCapacity,
        Ok(response) => RequestAttempt::Response(response),
        Err(_) => RequestAttempt::Failed,
    }
}

fn retryable_capacity_response(response: &serde_json::Value) -> bool {
    let classified = response
        .get("error_kind")
        .and_then(serde_json::Value::as_str)
        == Some("capacity")
        && response
            .get("retryable")
            .and_then(serde_json::Value::as_bool)
            == Some(true);
    classified
        || matches!(
            response.get("error").and_then(serde_json::Value::as_str),
            Some("inference queue full" | "daemon busy")
        )
}

#[cfg(debug_assertions)]
fn configured_summary_model_load_budget() -> Duration {
    const ENV_TEST_MODEL_LOAD_BUDGET: &str = "GREPPY_TEST_MODEL_LOAD_BUDGET_MS";
    if let Some(ms) = std::env::var(ENV_TEST_MODEL_LOAD_BUDGET)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
    {
        return Duration::from_millis(ms);
    }
    SUMMARY_MODEL_LOAD_BUDGET
}

#[cfg(not(debug_assertions))]
fn configured_summary_model_load_budget() -> Duration {
    // Release builds ignore GREPPY_TEST_MODEL_LOAD_BUDGET_MS. The variable is a
    // debug/test seam only, same as GREPPY_TEST_SKIP_INFERENCE.
    SUMMARY_MODEL_LOAD_BUDGET
}

pub(super) fn summary_model_load_budget() -> Duration {
    configured_summary_model_load_budget()
}

fn model_load_budget_for(log_prefix: &str) -> Option<Duration> {
    if log_prefix == SUMMARY_LOG_PREFIX {
        Some(summary_model_load_budget())
    } else {
        None
    }
}

/// `ready` is when the model became ready. Time from `enqueued` until `ready`
/// does not count against `request_deadline`, and that exemption cannot exceed
/// `load_budget`. A `ready` in the future (or `ready == now` while the load is
/// still running) keeps exempting until the budget is spent. A model that was
/// already ready (`ready <= enqueued`) grants no exemption.
fn queued_request_expired(
    enqueued: Instant,
    ready: Instant,
    now: Instant,
    request_deadline: Duration,
    load_budget: Duration,
) -> bool {
    let elapsed = now.saturating_duration_since(enqueued);
    let loading_end = if ready > now { now } else { ready };
    let exempt = loading_end
        .saturating_duration_since(enqueued)
        .min(load_budget);
    elapsed.saturating_sub(exempt) >= request_deadline
}

fn model_ready_instant(status: &RuntimeStatus, enqueued: Instant, now: Instant) -> Instant {
    match status.state {
        LifecycleState::Loading => now,
        LifecycleState::Ready if status.state_started > enqueued => status.state_started,
        _ => enqueued,
    }
}

fn request_deadline_expired(
    status: &Arc<Mutex<RuntimeStatus>>,
    job: &RequestJob,
    policy: ServerPolicy,
    log_prefix: &str,
) -> bool {
    let Some(load_budget) = model_load_budget_for(log_prefix) else {
        return Instant::now() >= job.deadline;
    };
    let now = Instant::now();
    let ready = status
        .lock()
        .map(|status| model_ready_instant(&status, job.enqueued, now))
        .unwrap_or(job.enqueued);
    queued_request_expired(
        job.enqueued,
        ready,
        now,
        policy.request_deadline,
        load_budget,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadWaitDecision {
    Continue,
    Fail,
}

/// After the caller's read timeout, keep the same in-flight request only while
/// the daemon is still loading the model (or is busy with this request) and the
/// total wait is inside `load_budget + read_timeout`.
fn load_wait_decision(
    state: &str,
    active_request_id: Option<&str>,
    request_id: &str,
    elapsed: Duration,
    load_budget: Duration,
    read_timeout: Duration,
) -> LoadWaitDecision {
    let limit = read_timeout.saturating_add(load_budget);
    if elapsed >= limit {
        return LoadWaitDecision::Fail;
    }
    let loading = state == "loading";
    let our_request = state == "busy" && active_request_id == Some(request_id);
    if loading || our_request {
        LoadWaitDecision::Continue
    } else {
        LoadWaitDecision::Fail
    }
}

fn worker_watchdog_timed_out(
    state: LifecycleState,
    state_elapsed: Duration,
    active_elapsed: Option<Duration>,
    hard_timeout: Duration,
    load_budget: Option<Duration>,
) -> bool {
    match load_budget {
        Some(load_budget) if state == LifecycleState::Loading => state_elapsed >= load_budget,
        Some(_) => active_elapsed.is_some_and(|elapsed| elapsed >= hard_timeout),
        None => {
            active_elapsed.is_some_and(|elapsed| elapsed >= hard_timeout)
                || (state == LifecycleState::Loading && state_elapsed >= hard_timeout)
        }
    }
}

#[derive(Debug)]
struct WatchdogExpiry {
    phase: LifecycleState,
    budget: Duration,
    elapsed: Duration,
}

fn worker_watchdog_expiry(
    status: &RuntimeStatus,
    hard_timeout: Duration,
    load_budget: Option<Duration>,
    now: Instant,
) -> Option<WatchdogExpiry> {
    let state_elapsed = now.saturating_duration_since(status.state_started);
    // A cold load has its own budget. Inference starts at the later of the
    // request and Ready transition; its clock must not include model loading.
    let active_elapsed = status
        .active_request_started
        .map(|started| now.saturating_duration_since(started.max(status.state_started)));
    if !worker_watchdog_timed_out(
        status.state,
        state_elapsed,
        active_elapsed,
        hard_timeout,
        load_budget,
    ) {
        return None;
    }
    Some(WatchdogExpiry {
        phase: status.state,
        budget: if status.state == LifecycleState::Loading {
            load_budget.unwrap_or(hard_timeout)
        } else {
            hard_timeout
        },
        elapsed: if status.state == LifecycleState::Loading {
            state_elapsed
        } else {
            active_elapsed.unwrap_or_default()
        },
    })
}

pub(super) fn diagnostic(endpoint: &Endpoint) -> serde_json::Value {
    let request = serde_json::json!({"op": "status"});
    match self::request(
        endpoint,
        request,
        Duration::from_millis(500),
        16 * 1024,
        16 * 1024,
    ) {
        RequestOutcome::Response(mut status) => {
            if let Some(object) = status.as_object_mut() {
                object.insert("endpoint".into(), endpoint.address().into());
            }
            status
        }
        RequestOutcome::NoDaemon => serde_json::json!({
            "endpoint": endpoint.address(),
            "protocol": PROTOCOL_VERSION,
            "state": "stopped",
        }),
        RequestOutcome::DaemonBusy => serde_json::json!({
            "endpoint": endpoint.address(),
            "protocol": PROTOCOL_VERSION,
            "state": "busy",
        }),
        RequestOutcome::Failed => serde_json::json!({
            "endpoint": endpoint.address(),
            "protocol": PROTOCOL_VERSION,
            "state": "faulted",
            "last_error": "daemon status request failed",
        }),
    }
}

/// Like [`request`], but a read timeout while the summary model is loading does
/// not fail the call and does not send a second infer. Capacity retries keep
/// the original `read_timeout` and the same request id.
pub(super) fn request_waiting_for_model_load(
    endpoint: &Endpoint,
    mut value: serde_json::Value,
    read_timeout: Duration,
    load_budget: Duration,
    max_request_bytes: usize,
    max_response_bytes: usize,
    mut on_wait: impl FnMut(Duration, &str),
) -> RequestOutcome<serde_json::Value> {
    let Some(request_id) = prepare_request_identity(&mut value) else {
        return RequestOutcome::Failed;
    };
    let encoded = match serialize_json_frame(&value, max_request_bytes) {
        Ok(encoded) => encoded,
        Err(_) => return RequestOutcome::Failed,
    };
    let started = Instant::now();
    let wait = ModelLoadWait {
        started,
        read_timeout,
        load_budget,
        request_id,
    };
    let capacity_deadline = started + read_timeout;
    let mut retry_delay = CAPACITY_RETRY_INITIAL_DELAY;
    let mut capacity_seen = false;
    loop {
        if capacity_seen && Instant::now() >= capacity_deadline {
            return RequestOutcome::DaemonBusy;
        }
        let connect_timeout = if capacity_seen {
            capacity_deadline.saturating_duration_since(Instant::now())
        } else {
            read_timeout.max(Duration::from_millis(1))
        };
        if connect_timeout.is_zero() {
            return if capacity_seen {
                RequestOutcome::DaemonBusy
            } else {
                RequestOutcome::Failed
            };
        }
        match send_infer_and_wait_for_model(
            endpoint,
            &encoded,
            &wait,
            max_response_bytes,
            connect_timeout,
            &mut on_wait,
        ) {
            RequestAttempt::Response(response) if retryable_capacity_response(&response) => {
                capacity_seen = true;
                let Some(remaining) = capacity_deadline.checked_duration_since(Instant::now())
                else {
                    return RequestOutcome::DaemonBusy;
                };
                if remaining.is_zero() {
                    return RequestOutcome::DaemonBusy;
                }
                std::thread::sleep(retry_delay.min(remaining));
                retry_delay = retry_delay
                    .checked_mul(2)
                    .unwrap_or(CAPACITY_RETRY_MAX_DELAY)
                    .min(CAPACITY_RETRY_MAX_DELAY);
            }
            RequestAttempt::Response(response) => return RequestOutcome::Response(response),
            RequestAttempt::NoDaemon => return RequestOutcome::NoDaemon,
            RequestAttempt::Failed if capacity_seen => return RequestOutcome::DaemonBusy,
            RequestAttempt::Failed | RequestAttempt::RetryableCapacity => {
                return RequestOutcome::Failed;
            }
        }
    }
}

struct ModelLoadWait {
    started: Instant,
    read_timeout: Duration,
    load_budget: Duration,
    request_id: String,
}

fn prepare_request_identity(value: &mut serde_json::Value) -> Option<String> {
    let object = value.as_object_mut()?;
    object.insert("protocol".into(), PROTOCOL_VERSION.into());
    object
        .entry("request_id")
        .or_insert_with(|| request_id().into());
    object
        .entry("client_id")
        .or_insert_with(|| std::process::id().to_string().into());
    object
        .get("request_id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
        .map(ToOwned::to_owned)
}

fn send_infer_and_wait_for_model(
    endpoint: &Endpoint,
    encoded: &[u8],
    wait: &ModelLoadWait,
    max_response_bytes: usize,
    connect_timeout: Duration,
    on_wait: &mut impl FnMut(Duration, &str),
) -> RequestAttempt<serde_json::Value> {
    let mut stream = match TransportStream::connect(endpoint, connect_timeout) {
        Ok(stream) => stream,
        Err(error) if no_daemon_error(&error) => return RequestAttempt::NoDaemon,
        Err(_) => return RequestAttempt::Failed,
    };
    let write_timeout = CONNECTION_WRITE_TIMEOUT.min(connect_timeout);
    if stream.set_timeouts(write_timeout, connect_timeout).is_err() {
        return RequestAttempt::Failed;
    }
    if write_frame(&mut stream, encoded, write_timeout).is_err() {
        return RequestAttempt::Failed;
    }
    let mut pending = Vec::new();
    let total = wait.read_timeout.saturating_add(wait.load_budget);
    loop {
        let elapsed = wait.started.elapsed();
        if elapsed >= total {
            return RequestAttempt::Failed;
        }
        let remaining = total.saturating_sub(elapsed);
        let slice = LOADING_STATUS_POLL
            .min(wait.read_timeout.max(Duration::from_millis(1)))
            .min(remaining);
        match read_frame_buffered(&mut stream, &mut pending, max_response_bytes, slice) {
            Ok(frame) => {
                if wait.started.elapsed() >= total {
                    return RequestAttempt::Failed;
                }
                return match serde_json::from_str(&frame) {
                    Ok(response) => RequestAttempt::Response(response),
                    Err(_) => RequestAttempt::Failed,
                };
            }
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                let elapsed = wait.started.elapsed();
                let status = diagnostic(endpoint);
                let state = status
                    .get("state")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let active = status
                    .get("active_request_id")
                    .and_then(serde_json::Value::as_str)
                    .map(ToOwned::to_owned);
                on_wait(elapsed, &state);
                if elapsed >= wait.read_timeout
                    && load_wait_decision(
                        &state,
                        active.as_deref(),
                        &wait.request_id,
                        elapsed,
                        wait.load_budget,
                        wait.read_timeout,
                    ) == LoadWaitDecision::Fail
                {
                    return RequestAttempt::Failed;
                }
            }
            Err(_) => return RequestAttempt::Failed,
        }
    }
}

pub(super) fn spawn_once(endpoint: &Endpoint, spawn: impl FnOnce() -> Option<()>) -> SpawnOutcome {
    spawn_holding(endpoint, spawn).0
}

/// `spawn_once`, but the others stay contenders as long as the caller keeps the
/// lock. Let go once the daemon answers: before that, the next one would start
/// a second daemon in the place of the first.
pub(super) fn spawn_holding(
    endpoint: &Endpoint,
    spawn: impl FnOnce() -> Option<()>,
) -> (SpawnOutcome, Option<greppy_core::cache::FileLock>) {
    if cooldown_active(endpoint) {
        return (SpawnOutcome::Cooldown, None);
    }
    let lock = match greppy_core::cache::acquire_named_lock(
        &endpoint.spawn_lock_name(),
        greppy_core::cache::LockMode::Exclusive,
        true,
    ) {
        Ok(Some(lock)) => lock,
        Ok(None) => return (SpawnOutcome::Contended, None),
        Err(error) => {
            let error = format!("cannot acquire daemon spawn lock: {error}");
            return (SpawnOutcome::CoordinationFailed(error), None);
        }
    };
    let outcome = if spawn().is_some() {
        SpawnOutcome::Spawned
    } else {
        SpawnOutcome::SpawnFailed
    };
    (outcome, Some(lock))
}

/// A GPU that faulted ignores every later command of the same process, also
/// after the model was loaded again. Only a new process gets a working queue.
pub(super) fn gpu_unusable(error: &str) -> bool {
    error.contains("kIOGPUCommandBufferCallbackError")
}

pub(super) fn record_spawn_failure(endpoint: &Endpoint, spawn_attempted: bool) {
    if !spawn_attempted || cooldown_active(endpoint) {
        return;
    }
    let path = endpoint.cooldown_path();
    let Some(parent) = path.parent() else {
        return;
    };
    if ensure_private_dir(parent).is_err() {
        return;
    }
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return,
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    if let Ok(mut file) = options.open(path) {
        let _ = file.write_all(b"greppy-daemon-crash-cooldown\n");
        let _ = file.sync_all();
    }
}

fn cooldown_active(endpoint: &Endpoint) -> bool {
    endpoint
        .cooldown_path()
        .metadata()
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|elapsed| elapsed < CRASH_COOLDOWN)
}

pub(super) fn retry_delays() -> impl Iterator<Item = Duration> {
    [50u64, 100, 200, 400, 800, 800, 800]
        .into_iter()
        .map(Duration::from_millis)
}

/// Configure `command` to run detached from this process group without
/// spawning it. Callers that need to decorate the command further (the web
/// runtime hands over an attach token) or keep the child handle use this;
/// [`spawn_detached`] remains the one-call variant.
pub(crate) fn detach_command(command: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = command;
    }
}

/// Mark ambient descriptors close-on-exec in the detached child only.
/// Register this before any explicit child FD handoff: a later `dup2` hook
/// installs that channel at its fixed descriptor and clears CLOEXEC there.
/// Rust's exec-error pipe remains open long enough to report pre-exec/exec
/// failures and is closed automatically only by a successful exec.
#[cfg(unix)]
pub(crate) fn seal_detached_child_fds(command: &mut std::process::Command) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    let maximum = unsafe { libc::getdtablesize() };
    if maximum < 0 {
        return Err(std::io::Error::last_os_error());
    }
    unsafe {
        command.pre_exec(move || {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
                if libc::syscall(
                    libc::SYS_close_range,
                    3 as libc::c_uint,
                    libc::c_uint::MAX,
                    CLOSE_RANGE_CLOEXEC,
                ) == 0
                {
                    return Ok(());
                }
            }
            for fd in 3..maximum {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags >= 0
                    && flags & libc::FD_CLOEXEC == 0
                    && libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn seal_detached_child_fds(_command: &mut std::process::Command) -> std::io::Result<()> {
    Ok(())
}

pub(super) fn spawn_detached(command: &mut std::process::Command) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        // Inference owners outlive a requesting workflow and must release
        // its host admission lease and other ambient channels on exec.
        seal_detached_child_fds(command)?;
        detach_command(command);
        command.spawn().map(|_| ())
    }
    #[cfg(windows)]
    {
        spawn_detached_windows(command)
    }
    #[cfg(not(any(unix, windows)))]
    {
        command.spawn().map(|_| ())
    }
}

#[cfg(windows)]
fn spawn_detached_windows(command: &std::process::Command) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null;
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    };

    if command.get_current_dir().is_some() || command.get_envs().next().is_some() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "detached daemon commands must inherit the current directory and environment",
        ));
    }

    let mut application = command
        .get_program()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    if application.len() == 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "detached daemon executable is empty",
        ));
    }

    let mut command_line = Vec::new();
    append_windows_command_arg(&mut command_line, command.get_program());
    for arg in command.get_args() {
        command_line.push(u16::from(b' '));
        append_windows_command_arg(&mut command_line, arg);
    }
    command_line.push(0);

    let stdin = open_inheritable_null(windows_sys::Win32::Foundation::GENERIC_READ)?;
    let stdout = open_inheritable_null(windows_sys::Win32::Foundation::GENERIC_WRITE)?;
    let mut inherited_handles = [stdin.raw(), stdout.raw()];
    let attributes = OwnedProcThreadAttributeList::new(&mut inherited_handles)?;

    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = stdin.raw();
    startup.StartupInfo.hStdOutput = stdout.raw();
    startup.StartupInfo.hStdError = stdout.raw();
    startup.lpAttributeList = attributes.ptr;
    let mut process: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let flags = {
        use windows_sys::Win32::System::Threading::{
            CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS,
            EXTENDED_STARTUPINFO_PRESENT,
        };
        CREATE_NEW_PROCESS_GROUP
            | CREATE_NO_WINDOW
            | DETACHED_PROCESS
            | EXTENDED_STARTUPINFO_PRESENT
    };
    let created = unsafe {
        CreateProcessW(
            application.as_mut_ptr(),
            command_line.as_mut_ptr(),
            null(),
            null(),
            1,
            flags,
            null(),
            null(),
            &startup.StartupInfo,
            &mut process,
        )
    };
    if created == 0 {
        return Err(std::io::Error::last_os_error());
    }
    unsafe {
        windows_sys::Win32::Foundation::CloseHandle(process.hThread);
        windows_sys::Win32::Foundation::CloseHandle(process.hProcess);
    }
    Ok(())
}

#[cfg(windows)]
struct OwnedWindowsHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl OwnedWindowsHandle {
    fn raw(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.0
    }
}

#[cfg(windows)]
impl Drop for OwnedWindowsHandle {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
fn open_inheritable_null(access: u32) -> std::io::Result<OwnedWindowsHandle> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let mut security = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    let nul = [u16::from(b'N'), u16::from(b'U'), u16::from(b'L'), 0];
    let handle = unsafe {
        CreateFileW(
            nul.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &mut security,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(OwnedWindowsHandle(handle))
    }
}

#[cfg(windows)]
struct OwnedProcThreadAttributeList {
    _storage: Vec<usize>,
    ptr: windows_sys::Win32::System::Threading::LPPROC_THREAD_ATTRIBUTE_LIST,
}

#[cfg(windows)]
impl OwnedProcThreadAttributeList {
    fn new(handles: &mut [windows_sys::Win32::Foundation::HANDLE]) -> std::io::Result<Self> {
        use std::ptr::{null, null_mut};
        use windows_sys::Win32::System::Threading::{
            InitializeProcThreadAttributeList, UpdateProcThreadAttribute,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
        };

        let mut bytes = 0usize;
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes);
        }
        if bytes == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let words = bytes.div_ceil(std::mem::size_of::<usize>());
        let mut storage = vec![0usize; words];
        let ptr = storage.as_mut_ptr().cast();
        if unsafe { InitializeProcThreadAttributeList(ptr, 1, 0, &mut bytes) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let owned = Self {
            _storage: storage,
            ptr,
        };
        let updated = unsafe {
            UpdateProcThreadAttribute(
                owned.ptr,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                std::mem::size_of_val(handles),
                null_mut(),
                null(),
            )
        };
        if updated == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(owned)
    }
}

#[cfg(windows)]
impl Drop for OwnedProcThreadAttributeList {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::System::Threading::DeleteProcThreadAttributeList(self.ptr);
        }
    }
}

#[cfg(windows)]
fn append_windows_command_arg(command_line: &mut Vec<u16>, arg: &std::ffi::OsStr) {
    use std::os::windows::ffi::OsStrExt;

    let encoded = arg.encode_wide().collect::<Vec<_>>();
    let quoted = encoded.is_empty()
        || encoded.iter().any(|unit| {
            *unit == u16::from(b' ') || *unit == u16::from(b'\t') || *unit == u16::from(b'"')
        });
    if !quoted {
        command_line.extend(encoded);
        return;
    }

    command_line.push(u16::from(b'"'));
    let mut backslashes = 0usize;
    for unit in encoded {
        if unit == u16::from(b'\\') {
            backslashes += 1;
            continue;
        }
        if unit == u16::from(b'"') {
            command_line.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes * 2 + 1));
        } else {
            command_line.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes));
        }
        backslashes = 0;
        command_line.push(unit);
    }
    command_line.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes * 2));
    command_line.push(u16::from(b'"'));
}

#[allow(clippy::too_many_arguments)]
pub(super) fn serve<M, Load, BackendName, Validate, Handle>(
    endpoint: Endpoint,
    supplied_address: &str,
    policy: ServerPolicy,
    prewarm: bool,
    mut load: Load,
    mut backend_name: BackendName,
    mut validate: Validate,
    mut handle: Handle,
    log_prefix: &'static str,
) -> !
where
    Load: FnMut() -> Result<M, String>,
    BackendName: FnMut(&M) -> String,
    Validate: FnMut(&str) -> Result<(), serde_json::Value>,
    Handle: FnMut(&str, &mut Option<M>) -> serde_json::Value,
{
    let code = run_server(
        endpoint,
        supplied_address,
        policy,
        prewarm,
        &mut load,
        &mut backend_name,
        &mut validate,
        &mut handle,
        log_prefix,
    );
    std::process::exit(code)
}

#[allow(clippy::too_many_arguments)]
fn run_server<M, Load, BackendName, Validate, Handle>(
    endpoint: Endpoint,
    supplied_address: &str,
    policy: ServerPolicy,
    prewarm: bool,
    mut load: Load,
    mut backend_name: BackendName,
    mut validate: Validate,
    mut handle: Handle,
    log_prefix: &'static str,
) -> i32
where
    Load: FnMut() -> Result<M, String>,
    BackendName: FnMut(&M) -> String,
    Validate: FnMut(&str) -> Result<(), serde_json::Value>,
    Handle: FnMut(&str, &mut Option<M>) -> serde_json::Value,
{
    if supplied_address != endpoint.address() {
        return 64;
    }
    let owner_lock = match greppy_core::cache::acquire_named_lock(
        &endpoint.lock_name(),
        greppy_core::cache::LockMode::Exclusive,
        true,
    ) {
        Ok(Some(lock)) => lock,
        Ok(None) => return 0,
        Err(_) => return 1,
    };
    let listener = match TransportListener::bind(&endpoint) {
        Ok(listener) => listener,
        Err(_) => return 1,
    };
    let _ = std::fs::remove_file(endpoint.cooldown_path());
    let endpoint_guard = EndpointGuard::new(endpoint.clone());
    let status = Arc::new(Mutex::new(RuntimeStatus::default()));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pending_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let last_activity = Arc::new(Mutex::new(Instant::now()));
    let (accepted_tx, accepted_rx) = mpsc::channel();
    let job_queue = Arc::new(FairRequestQueue::default());

    spawn_accept_loop(
        listener,
        accepted_tx,
        Arc::clone(&stop),
        Arc::clone(&pending_requests),
        Arc::clone(&last_activity),
    );
    spawn_reader_workers(
        accepted_rx,
        Arc::clone(&job_queue),
        policy,
        Arc::clone(&status),
        Arc::clone(&stop),
        Arc::clone(&pending_requests),
        Arc::clone(&last_activity),
    );
    spawn_hung_worker_watchdog(
        endpoint.clone(),
        Arc::clone(&status),
        Arc::clone(&stop),
        policy.hard_request_timeout,
        model_load_budget_for(log_prefix),
        log_prefix,
    );

    let mut model = None;
    let mut last_model_completed = Instant::now();
    if prewarm {
        set_state(&status, LifecycleState::Loading, None);
        match load() {
            Ok(loaded) => {
                let backend = backend_name(&loaded);
                model = Some(loaded);
                set_ready(&status, backend);
            }
            Err(error) => set_state(&status, LifecycleState::Faulted, Some(error)),
        }
        last_model_completed = Instant::now();
        if let Ok(mut activity) = last_activity.lock() {
            *activity = Instant::now();
        }
    }

    loop {
        if let Some(mut job) = job_queue.pop_timeout(LOOP_INTERVAL) {
            if request_deadline_expired(&status, &job, policy, log_prefix) {
                reject(&status);
                write_response(
                    &mut job.stream,
                    serde_json::json!({"request_id": job.id, "error": "deadline exceeded"}),
                    policy.max_response_bytes,
                );
                finish_request(&pending_requests, &last_activity);
                continue;
            }
            set_active(&status, Some(job.id.clone()));
            if let Err(mut response) = validate(&job.raw) {
                if let Some(object) = response.as_object_mut() {
                    object
                        .entry("request_id")
                        .or_insert_with(|| job.id.clone().into());
                }
                reject(&status);
                set_active(&status, None);
                write_response(&mut job.stream, response, policy.max_response_bytes);
                finish_request(&pending_requests, &last_activity);
                continue;
            }
            if model.is_none() {
                set_state(&status, LifecycleState::Loading, None);
                match load() {
                    Ok(loaded) => {
                        let backend = backend_name(&loaded);
                        model = Some(loaded);
                        set_ready(&status, backend);
                    }
                    Err(error) => {
                        set_state(&status, LifecycleState::Faulted, Some(error.clone()));
                        set_active(&status, None);
                        write_response(
                            &mut job.stream,
                            serde_json::json!({"request_id": job.id, "error": format!("model load: {error}")}),
                            policy.max_response_bytes,
                        );
                        finish_request(&pending_requests, &last_activity);
                        continue;
                    }
                }
            }
            let mut response = handle(&job.raw, &mut model);
            let response_error = response
                .get("error")
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned);
            if let Some(object) = response.as_object_mut() {
                object
                    .entry("request_id")
                    .or_insert_with(|| job.id.clone().into());
            }
            if response_error.as_deref().is_some_and(gpu_unusable) {
                // Leave before answering, so that the client's next request
                // starts a new process instead of reaching this one.
                if log_enabled(log_prefix) {
                    eprintln!("{log_prefix}: leaving after a GPU fault");
                }
                stop.store(true, std::sync::atomic::Ordering::Release);
                drop(model);
                drop(endpoint_guard);
                drop(owner_lock);
                write_response(&mut job.stream, response, policy.max_response_bytes);
                return 0;
            }
            write_response(&mut job.stream, response, policy.max_response_bytes);
            last_model_completed = Instant::now();
            complete(&status, model.is_some(), response_error);
            finish_request(&pending_requests, &last_activity);
        }

        let model_idle = last_model_completed.elapsed();
        if model.is_some() && model_idle >= policy.model_ttl && job_queue.is_empty() {
            model = None;
            set_state(&status, LifecycleState::Evicted, None);
            if log_enabled(log_prefix) {
                eprintln!("{log_prefix}: model evicted after {model_idle:?} idle");
            }
        }
        if activity_idle(&last_activity) >= policy.exit_ttl
            && pending_requests.load(std::sync::atomic::Ordering::Acquire) == 0
        {
            break;
        }
    }

    stop.store(true, std::sync::atomic::Ordering::Release);
    drop(model);
    drop(endpoint_guard);
    drop(owner_lock);
    0
}

fn spawn_accept_loop(
    listener: TransportListener,
    accepted: mpsc::Sender<TransportStream>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    pending_requests: Arc<std::sync::atomic::AtomicUsize>,
    last_activity: Arc<Mutex<Instant>>,
) {
    std::thread::spawn(move || {
        while !stop.load(std::sync::atomic::Ordering::Acquire) {
            match listener.accept() {
                Ok(stream) => {
                    pending_requests.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    if accepted.send(stream).is_err() {
                        finish_request(&pending_requests, &last_activity);
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(LOOP_INTERVAL);
                }
                Err(_) => std::thread::sleep(LOOP_INTERVAL),
            }
        }
    });
}

fn spawn_reader_workers(
    accepted: mpsc::Receiver<TransportStream>,
    jobs: Arc<FairRequestQueue>,
    policy: ServerPolicy,
    status: Arc<Mutex<RuntimeStatus>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    pending_requests: Arc<std::sync::atomic::AtomicUsize>,
    last_activity: Arc<Mutex<Instant>>,
) {
    let accepted = Arc::new(Mutex::new(accepted));
    for _ in 0..READER_WORKERS {
        let accepted = Arc::clone(&accepted);
        let jobs = Arc::clone(&jobs);
        let status = Arc::clone(&status);
        let stop = Arc::clone(&stop);
        let pending_requests = Arc::clone(&pending_requests);
        let last_activity = Arc::clone(&last_activity);
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                let stream = match accepted.lock().ok().and_then(|rx| rx.recv().ok()) {
                    Some(stream) => stream,
                    None => break,
                };
                read_and_queue(
                    stream,
                    &jobs,
                    policy,
                    &status,
                    &pending_requests,
                    &last_activity,
                );
            }
        });
    }
}

fn read_and_queue(
    mut stream: TransportStream,
    jobs: &FairRequestQueue,
    policy: ServerPolicy,
    status: &Arc<Mutex<RuntimeStatus>>,
    pending_requests: &Arc<std::sync::atomic::AtomicUsize>,
    last_activity: &Arc<Mutex<Instant>>,
) {
    if stream
        .set_timeouts(CONNECTION_WRITE_TIMEOUT, CONNECTION_READ_TIMEOUT)
        .is_err()
    {
        finish_request(pending_requests, last_activity);
        return;
    }
    let raw = match read_frame(
        &mut stream,
        policy.max_request_bytes,
        CONNECTION_READ_TIMEOUT,
    ) {
        Ok(raw) => raw,
        Err(_) => {
            reject(status);
            write_response(
                &mut stream,
                serde_json::json!({"error": "request too large or incomplete"}),
                policy.max_response_bytes,
            );
            finish_request(pending_requests, last_activity);
            return;
        }
    };
    let value: serde_json::Value = match serde_json::from_str(raw.trim()) {
        Ok(value) => value,
        Err(_) => {
            reject(status);
            write_response(
                &mut stream,
                serde_json::json!({"error": "malformed request"}),
                policy.max_response_bytes,
            );
            finish_request(pending_requests, last_activity);
            return;
        }
    };
    let id = value
        .get("request_id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .map(ToOwned::to_owned)
        .unwrap_or_else(request_id);
    let client_id = value
        .get("client_id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| id.split('-').next().unwrap_or(&id).to_string());
    if value.get("protocol").and_then(serde_json::Value::as_u64)
        != Some(u64::from(PROTOCOL_VERSION))
    {
        reject(status);
        write_response(
            &mut stream,
            serde_json::json!({"request_id": id, "error": "protocol-version mismatch"}),
            policy.max_response_bytes,
        );
        finish_request(pending_requests, last_activity);
        return;
    }
    match value.get("op").and_then(serde_json::Value::as_str) {
        Some("ping") => {
            write_response(
                &mut stream,
                serde_json::json!({"request_id": id, "ok": true}),
                policy.max_response_bytes,
            );
            finish_request(pending_requests, last_activity);
            return;
        }
        Some("status") => {
            let response = status_response(
                status,
                &id,
                pending_requests.load(std::sync::atomic::Ordering::Acquire),
                jobs.len(),
            );
            write_response(&mut stream, response, policy.max_response_bytes);
            finish_request(pending_requests, last_activity);
            return;
        }
        _ => {}
    }
    let enqueued = Instant::now();
    let deadline = enqueued + policy.request_deadline;
    jobs.push(
        client_id,
        RequestJob {
            id: id.clone(),
            raw,
            enqueued,
            deadline,
            stream,
        },
    );
}

fn status_response(
    status: &Arc<Mutex<RuntimeStatus>>,
    request_id: &str,
    pending_requests: usize,
    queued_requests: usize,
) -> serde_json::Value {
    let Ok(status) = status.lock() else {
        return serde_json::json!({"request_id": request_id, "error": "status unavailable"});
    };
    serde_json::json!({
        "request_id": request_id,
        "protocol": PROTOCOL_VERSION,
        "daemon_pid": std::process::id(),
        "state": if matches!(status.state, LifecycleState::Ready) && status.active_request_id.is_some() {
            "busy"
        } else {
            status.state.as_str()
        },
        "state_elapsed_ms": status.state_started.elapsed().as_millis(),
        "active_request_id": status.active_request_id,
        "active_request_elapsed_ms": status
            .active_request_started
            .map(|started| started.elapsed().as_millis()),
        "completed_requests": status.completed_requests,
        "rejected_requests": status.rejected_requests,
        "last_error": status.last_error,
        "backend": status.backend,
        "queue_policy": "fair-round-robin-unbounded",
        "pending_requests": pending_requests,
        "queued_requests": queued_requests,
    })
}

#[cfg(test)]
fn capacity_response(request_id: Option<&str>, error: &'static str) -> serde_json::Value {
    let mut response = serde_json::json!({
        "error": error,
        "error_kind": "capacity",
        "retryable": true,
    });
    if let (Some(request_id), Some(object)) = (request_id, response.as_object_mut()) {
        object.insert("request_id".into(), request_id.into());
    }
    response
}

fn finish_request(
    pending_requests: &std::sync::atomic::AtomicUsize,
    last_activity: &Mutex<Instant>,
) {
    let previous = pending_requests.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    debug_assert!(previous > 0, "pending inference request counter underflow");
    if let Ok(mut activity) = last_activity.lock() {
        *activity = Instant::now();
    }
}

fn activity_idle(last_activity: &Mutex<Instant>) -> Duration {
    last_activity
        .lock()
        .map(|activity| activity.elapsed())
        .unwrap_or_default()
}

fn write_response(
    stream: &mut TransportStream,
    value: serde_json::Value,
    max_response_bytes: usize,
) {
    let bytes = serialize_json_frame(&value, max_response_bytes).or_else(|_| {
        serialize_json_frame(
            &serde_json::json!({"error": "response too large"}),
            max_response_bytes,
        )
    });
    if let Ok(bytes) = bytes {
        let _ = write_frame(stream, &bytes, CONNECTION_WRITE_TIMEOUT);
    }
}

fn serialize_json_frame(value: &serde_json::Value, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let mut frame = LimitedFrame::new(max_bytes);
    serde_json::to_writer(&mut frame, value)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    frame.write_all(b"\n")?;
    Ok(frame.into_inner())
}

struct LimitedFrame {
    bytes: Vec<u8>,
    max_bytes: usize,
}

impl LimitedFrame {
    fn new(max_bytes: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(max_bytes.min(4096)),
            max_bytes,
        }
    }

    fn into_inner(self) -> Vec<u8> {
        self.bytes
    }
}

impl Write for LimitedFrame {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let Some(next_len) = self.bytes.len().checked_add(bytes.len()) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "daemon frame exceeds limit",
            ));
        };
        if next_len > self.max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "daemon frame exceeds limit",
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn write_frame(
    stream: &mut TransportStream,
    bytes: &[u8],
    timeout: Duration,
) -> std::io::Result<()> {
    let deadline = Instant::now() + timeout;
    let mut written = 0usize;
    while written < bytes.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "daemon frame write timed out",
            ));
        }
        #[cfg(unix)]
        stream.bound_write_timeout(remaining)?;
        match stream.write(&bytes[written..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "daemon frame write returned zero",
                ));
            }
            Ok(count) => written = written.saturating_add(count),
            Err(error) if retryable_io(&error) => std::thread::sleep(Duration::from_millis(5)),
            Err(error) => return Err(error),
        }
    }
    stream.flush()
}

fn read_frame(
    stream: &mut TransportStream,
    max_bytes: usize,
    timeout: Duration,
) -> std::io::Result<String> {
    read_frame_buffered(stream, &mut Vec::new(), max_bytes, timeout)
}

/// Like [`read_frame`], but bytes already pulled from the socket stay in
/// `pending` when the slice times out so a later read on the same connection
/// cannot skip a partial frame.
fn read_frame_buffered(
    stream: &mut TransportStream,
    pending: &mut Vec<u8>,
    max_bytes: usize,
    timeout: Duration,
) -> std::io::Result<String> {
    let deadline = Instant::now() + timeout;
    let mut buffer = [0u8; 4096];
    loop {
        if let Some(newline) = pending.iter().position(|byte| *byte == b'\n') {
            let mut frame: Vec<u8> = pending.drain(..=newline).collect();
            frame.pop();
            if frame.len() > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "daemon frame exceeds limit",
                ));
            }
            return String::from_utf8(frame)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "daemon frame read timed out",
            ));
        }
        #[cfg(unix)]
        stream.bound_read_timeout(remaining)?;
        match stream.read(&mut buffer) {
            #[cfg(windows)]
            Ok(0) => {
                // A byte-mode named pipe in PIPE_NOWAIT mode reports an
                // empty read as zero bytes while the peer is still alive.
                std::thread::sleep(Duration::from_millis(5));
            }
            #[cfg(not(windows))]
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "daemon frame ended before newline",
                ));
            }
            Ok(read) => {
                let room = max_bytes.saturating_add(1).saturating_sub(pending.len());
                pending.extend_from_slice(&buffer[..read.min(room)]);
                if pending.len() > max_bytes {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "daemon frame exceeds limit",
                    ));
                }
            }
            Err(error) if retryable_io(&error) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error),
        }
    }
}

fn retryable_io(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock
        || matches!(error.raw_os_error(), Some(231 | 232 | 233 | 997))
}

fn set_state(status: &Arc<Mutex<RuntimeStatus>>, state: LifecycleState, error: Option<String>) {
    if let Ok(mut status) = status.lock() {
        if status.state != state {
            status.state_started = Instant::now();
        }
        status.state = state;
        status.last_error = error;
        if state != LifecycleState::Ready {
            status.backend = None;
        }
    }
}

fn set_ready(status: &Arc<Mutex<RuntimeStatus>>, backend: String) {
    if let Ok(mut status) = status.lock() {
        if status.state != LifecycleState::Ready {
            status.state_started = Instant::now();
        }
        status.state = LifecycleState::Ready;
        status.last_error = None;
        status.backend = Some(backend);
    }
}

fn set_active(status: &Arc<Mutex<RuntimeStatus>>, request_id: Option<String>) {
    if let Ok(mut status) = status.lock() {
        status.active_request_started = request_id.as_ref().map(|_| Instant::now());
        status.active_request_id = request_id;
    }
}

fn complete(status: &Arc<Mutex<RuntimeStatus>>, model_loaded: bool, error: Option<String>) {
    if let Ok(mut status) = status.lock() {
        status.active_request_id = None;
        status.active_request_started = None;
        status.completed_requests = status.completed_requests.saturating_add(1);
        status.last_error = error;
        let next_state = if model_loaded {
            LifecycleState::Ready
        } else {
            LifecycleState::Faulted
        };
        if status.state != next_state {
            status.state_started = Instant::now();
        }
        status.state = next_state;
        if !model_loaded {
            status.backend = None;
        }
    }
}

fn spawn_hung_worker_watchdog(
    endpoint: Endpoint,
    status: Arc<Mutex<RuntimeStatus>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    timeout: Option<Duration>,
    load_budget: Option<Duration>,
    log_prefix: &'static str,
) {
    let Some(timeout) = timeout else {
        return;
    };
    std::thread::spawn(move || {
        while !stop.load(std::sync::atomic::Ordering::Acquire) {
            std::thread::sleep(LOOP_INTERVAL);
            let expired = status.lock().ok().and_then(|status| {
                worker_watchdog_expiry(&status, timeout, load_budget, Instant::now())
            });
            if let Some(expired) = expired {
                if log_enabled(log_prefix) {
                    eprintln!(
                        "{log_prefix}: inference worker watchdog timeout phase={} budget_ms={} elapsed_ms={}; exiting",
                        expired.phase.as_str(),
                        expired.budget.as_millis(),
                        expired.elapsed.as_millis(),
                    );
                }
                // Inference backends cannot be safely interrupted in-process.
                // Exiting releases the owner lock; the next client repairs the
                // stale endpoint and starts one clean model instance.
                record_spawn_failure(&endpoint, true);
                std::process::exit(70);
            }
        }
    });
}

fn reject(status: &Arc<Mutex<RuntimeStatus>>) {
    if let Ok(mut status) = status.lock() {
        status.rejected_requests = status.rejected_requests.saturating_add(1);
    }
}

fn request_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let counter = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{}-{counter}", std::process::id())
}

fn log_enabled(prefix: &str) -> bool {
    let variable = if prefix == "embed-daemon" {
        "GREPPY_EMBED_DAEMON_LOG"
    } else {
        "GREPPY_SUMMARIZE_DAEMON_LOG"
    };
    std::env::var_os(variable).is_some()
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

#[cfg(unix)]
fn ensure_private_dir(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if !path.exists() {
        std::fs::create_dir_all(path)?;
    }
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "daemon runtime directory is not an owned directory",
        ));
    }
    // Clients in a write-confined sandbox may connect to an existing shared
    // daemon. Do not require a chmod merely to resolve its endpoint.
    if metadata.permissions().mode() & 0o777 != 0o700 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    let secured = std::fs::symlink_metadata(path)?;
    if secured.permissions().mode() & 0o077 != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "daemon runtime directory is accessible by other users",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn unix_runtime_dir() -> std::path::PathBuf {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        let candidate = std::path::PathBuf::from(runtime).join("greppy");
        if candidate.as_os_str().len() <= 32 {
            return candidate;
        }
    }
    std::path::PathBuf::from("/tmp").join(format!("greppy-daemon-{}", unsafe { libc::geteuid() }))
}

#[cfg(windows)]
fn ensure_private_dir(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}

#[cfg(unix)]
fn no_daemon_error(error: &std::io::Error) -> bool {
    // ENOTSOCK: a stale REGULAR file occupies the endpoint path. macOS/BSD
    // report ENOTSOCK from connect(2) in that case (Linux reports
    // ECONNREFUSED, already classified below). Treating it as anything but
    // "no daemon" would permanently brick the endpoint: only the no-daemon
    // classification triggers a spawn, and only the spawned owner repairs
    // the stale path (TransportListener::bind removes dead endpoint files).
    if error.raw_os_error() == Some(libc::ENOTSOCK) {
        return true;
    }
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
    )
}

#[cfg(windows)]
fn no_daemon_error(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(2 | 53 | 231 | 233))
}

struct EndpointGuard {
    endpoint: Endpoint,
}

impl EndpointGuard {
    fn new(endpoint: Endpoint) -> Self {
        Self { endpoint }
    }
}

impl Drop for EndpointGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(&self.endpoint.address);
        }
        #[cfg(windows)]
        let _ = &self.endpoint;
    }
}

#[cfg(unix)]
struct TransportStream(std::os::unix::net::UnixStream);

#[cfg(unix)]
impl TransportStream {
    fn connect(endpoint: &Endpoint, timeout: Duration) -> std::io::Result<Self> {
        unix_connect_with_timeout(std::path::Path::new(&endpoint.address), timeout).map(Self)
    }

    fn set_timeouts(&self, write: Duration, read: Duration) -> std::io::Result<()> {
        self.0.set_write_timeout(Some(write))?;
        self.0.set_read_timeout(Some(read))
    }

    // A deadline check outside a blocking syscall is insufficient: after a
    // partial frame, the next syscall must use the remaining budget, not the
    // original connection timeout. Preserve any stricter transport cap.
    fn bound_read_timeout(&self, remaining: Duration) -> std::io::Result<()> {
        let cap = self.0.read_timeout()?;
        let timeout = cap.map_or(remaining, |cap| cap.min(remaining));
        match self.0.set_read_timeout(Some(timeout)) {
            Ok(()) => Ok(()),
            Err(error) if cap.is_some() && peer_closed_rearm_error(&error) => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn bound_write_timeout(&self, remaining: Duration) -> std::io::Result<()> {
        let cap = self.0.write_timeout()?;
        let timeout = cap.map_or(remaining, |cap| cap.min(remaining));
        match self.0.set_write_timeout(Some(timeout)) {
            Ok(()) => Ok(()),
            Err(error) if cap.is_some() && peer_closed_rearm_error(&error) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// macOS rejects `SO_RCVTIMEO`/`SO_SNDTIMEO` with `EINVAL` on an AF_UNIX
/// stream once the peer has shut its side down, even while the peer's final
/// bytes are still buffered. The frame reader re-arms the timeout before every
/// chunk, so a daemon that writes its response and closes could turn a fully
/// delivered multi-chunk frame into a transport failure. When a cap is already
/// armed it stays in force, and the deadline check after the read still bounds
/// the request; failing to tighten it is not a failure of the request.
#[cfg(unix)]
fn peer_closed_rearm_error(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EINVAL | libc::ENOTCONN | libc::EPIPE)
    )
}

#[cfg(unix)]
fn unix_connect_with_timeout(
    path: &std::path::Path,
    timeout: Duration,
) -> std::io::Result<std::os::unix::net::UnixStream> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let path = path.as_os_str().as_bytes();
    let mut address = std::mem::MaybeUninit::<libc::sockaddr_un>::zeroed();
    // SAFETY: A zeroed sockaddr_un is valid to initialize field by field before use.
    let address = unsafe { address.assume_init_mut() };
    if path.len() >= address.sun_path.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "daemon endpoint path is too long",
        ));
    }
    address.sun_family = libc::sa_family_t::try_from(libc::AF_UNIX).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "AF_UNIX does not fit sa_family_t",
        )
    })?;
    #[cfg(any(
        target_os = "aix",
        target_os = "freebsd",
        target_os = "haiku",
        target_os = "ios",
        target_os = "macos",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "tvos",
        target_os = "visionos",
        target_os = "watchos"
    ))]
    {
        address.sun_len =
            u8::try_from(std::mem::offset_of!(libc::sockaddr_un, sun_path) + path.len() + 1)
                .map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "daemon endpoint address is too long",
                    )
                })?;
    }
    for (target, source) in address.sun_path.iter_mut().zip(path.iter().copied()) {
        *target = libc::c_char::from_ne_bytes([source]);
    }
    let address_len = libc::socklen_t::try_from(
        std::mem::offset_of!(libc::sockaddr_un, sun_path) + path.len() + 1,
    )
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "daemon endpoint address is too long",
        )
    })?;

    // SAFETY: socket returns a new owned descriptor or -1 without aliasing Rust values.
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: raw was just returned by socket and ownership is transferred exactly once.
    let socket = unsafe { OwnedFd::from_raw_fd(raw) };
    let original_flags = unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_GETFL) };
    if original_flags < 0
        || unsafe {
            libc::fcntl(
                socket.as_raw_fd(),
                libc::F_SETFL,
                original_flags | libc::O_NONBLOCK,
            )
        } < 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let descriptor_flags = unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_GETFD) };
    if descriptor_flags < 0
        || unsafe {
            libc::fcntl(
                socket.as_raw_fd(),
                libc::F_SETFD,
                descriptor_flags | libc::FD_CLOEXEC,
            )
        } < 0
    {
        return Err(std::io::Error::last_os_error());
    }

    let connected = unsafe {
        libc::connect(
            socket.as_raw_fd(),
            std::ptr::from_ref(address).cast::<libc::sockaddr>(),
            address_len,
        )
    };
    if connected < 0 {
        let error = std::io::Error::last_os_error();
        if !matches!(
            error.raw_os_error(),
            Some(libc::EINPROGRESS | libc::EALREADY | libc::EAGAIN)
        ) {
            return Err(error);
        }
        poll_connected(socket.as_raw_fd(), timeout)?;
    }
    if unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_SETFL, original_flags) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(std::os::unix::net::UnixStream::from(socket))
}

#[cfg(unix)]
fn poll_connected(fd: std::os::fd::RawFd, timeout: Duration) -> std::io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout_ms = i32::try_from(remaining.as_millis().saturating_add(u128::from(
            !remaining.subsec_nanos().is_multiple_of(1_000_000),
        )))
        .unwrap_or(i32::MAX);
        let mut descriptor = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: descriptor points to one initialized pollfd for the duration of the call.
        let ready = unsafe { libc::poll(&mut descriptor, 1, timeout_ms) };
        if ready == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "daemon connect timed out",
            ));
        }
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted && Instant::now() < deadline {
                continue;
            }
            return Err(error);
        }

        let mut socket_error: libc::c_int = 0;
        let mut error_len = libc::socklen_t::try_from(std::mem::size_of_val(&socket_error))
            .expect("socket error length fits socklen_t");
        // SAFETY: socket_error and error_len are valid writable values of the declared sizes.
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                std::ptr::from_mut(&mut socket_error).cast(),
                &mut error_len,
            )
        } < 0
        {
            return Err(std::io::Error::last_os_error());
        }
        return if socket_error == 0 {
            Ok(())
        } else {
            Err(std::io::Error::from_raw_os_error(socket_error))
        };
    }
}

#[cfg(unix)]
impl Read for TransportStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buffer)
    }
}

#[cfg(unix)]
impl Write for TransportStream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

#[cfg(unix)]
struct TransportListener(std::os::unix::net::UnixListener);

#[cfg(unix)]
impl TransportListener {
    fn bind(endpoint: &Endpoint) -> std::io::Result<Self> {
        let path = std::path::Path::new(&endpoint.address);
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent)?;
        }
        if path.exists() {
            if TransportStream::connect(endpoint, Duration::from_millis(100)).is_ok() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    "daemon endpoint is live",
                ));
            }
            std::fs::remove_file(path)?;
        }
        let listener = std::os::unix::net::UnixListener::bind(path)?;
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .and_then(|()| listener.set_nonblocking(true))
        {
            let _ = std::fs::remove_file(path);
            return Err(error);
        }
        Ok(Self(listener))
    }

    fn accept(&self) -> std::io::Result<TransportStream> {
        self.0.accept().map(|(stream, _)| TransportStream(stream))
    }
}

#[cfg(windows)]
struct TransportStream(std::fs::File);

#[cfg(windows)]
impl TransportStream {
    fn connect(endpoint: &Endpoint, timeout: Duration) -> std::io::Result<Self> {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::Foundation::{
            ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING,
        };
        use windows_sys::Win32::System::Pipes::{
            SetNamedPipeHandleState, WaitNamedPipeW, PIPE_NOWAIT, PIPE_READMODE_BYTE,
        };

        let deadline = Instant::now() + timeout;
        let name = wide_string(&endpoint.address);
        loop {
            unsafe {
                if WaitNamedPipeW(name.as_ptr(), 50) == 0 {
                    let error = std::io::Error::last_os_error();
                    if !windows_pipe_busy(&error, ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT)
                        || Instant::now() >= deadline
                    {
                        return Err(error);
                    }
                    continue;
                }
                let handle = CreateFileW(
                    name.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    std::ptr::null_mut(),
                );
                if handle == INVALID_HANDLE_VALUE {
                    let error = std::io::Error::last_os_error();
                    if windows_pipe_busy(&error, ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT)
                        && Instant::now() < deadline
                    {
                        continue;
                    }
                    return Err(error);
                }
                let mode = PIPE_READMODE_BYTE | PIPE_NOWAIT;
                if SetNamedPipeHandleState(handle, &mode, std::ptr::null(), std::ptr::null()) == 0 {
                    let error = std::io::Error::last_os_error();
                    drop(std::fs::File::from_raw_handle(handle));
                    return Err(error);
                }
                return Ok(Self(std::fs::File::from_raw_handle(handle)));
            }
        }
    }

    fn set_timeouts(&self, _write: Duration, _read: Duration) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
fn windows_pipe_busy(error: &std::io::Error, pipe_busy: u32, timeout: u32) -> bool {
    error.raw_os_error().is_some_and(|code| {
        u32::try_from(code).is_ok_and(|code| code == pipe_busy || code == timeout)
    })
}

#[cfg(windows)]
impl Read for TransportStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buffer)
    }
}

#[cfg(windows)]
impl Write for TransportStream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

#[cfg(windows)]
struct TransportListener {
    endpoint: String,
    pending: Mutex<Option<std::fs::File>>,
}

#[cfg(windows)]
impl TransportListener {
    fn bind(endpoint: &Endpoint) -> std::io::Result<Self> {
        Ok(Self {
            endpoint: endpoint.address.clone(),
            pending: Mutex::new(Some(create_named_pipe(&endpoint.address)?)),
        })
    }

    fn accept(&self) -> std::io::Result<TransportStream> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING};
        use windows_sys::Win32::System::Pipes::ConnectNamedPipe;

        let mut pending = self
            .pending
            .lock()
            .map_err(|_| std::io::Error::other("named-pipe listener poisoned"))?;
        if pending.is_none() {
            *pending = Some(create_named_pipe(&self.endpoint)?);
        }
        let handle = pending
            .as_ref()
            .expect("pending pipe created")
            .as_raw_handle();
        if unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) } != 0 {
            return Ok(TransportStream(
                pending.take().expect("connected pipe must exist"),
            ));
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(code) if code == i32::try_from(ERROR_PIPE_CONNECTED).unwrap_or(535) => Ok(
                TransportStream(pending.take().expect("connected pipe must exist")),
            ),
            Some(code) if code == i32::try_from(ERROR_PIPE_LISTENING).unwrap_or(536) => Err(
                std::io::Error::new(std::io::ErrorKind::WouldBlock, "pipe has no client"),
            ),
            _ => {
                pending.take();
                Err(error)
            }
        }
    }
}

#[cfg(windows)]
fn create_named_pipe(endpoint: &str) -> std::io::Result<std::fs::File> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{LocalFree, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows_sys::Win32::System::Pipes::{
        CreateNamedPipeW, PIPE_NOWAIT, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    };

    let descriptor_text = wide_string("D:P(A;;GA;;;OW)(A;;GA;;;SY)");
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            descriptor_text.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let length = u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>())
        .map_err(|_| std::io::Error::other("security attributes size does not fit u32"))?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: length,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let name = wide_string(endpoint);
    let handle = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            256 * 1024,
            100,
            &attributes,
        )
    };
    unsafe {
        LocalFree(descriptor);
    }
    if handle == INVALID_HANDLE_VALUE {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { std::fs::File::from_raw_handle(handle) })
    }
}

#[cfg(windows)]
fn wide_string(value: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn inheritable_locked_file(path: &std::path::Path) -> std::fs::File {
        use std::os::fd::AsRawFd;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        let fd = file.as_raw_fd();
        assert_eq!(unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) }, 0);
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) },
            0
        );
        file
    }

    #[cfg(unix)]
    fn lock_available(path: &std::path::Path) -> bool {
        use std::os::fd::AsRawFd;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
    }

    /// Children that other tests start at the same time hold an inheritable
    /// lease, too, until they run their own program.
    #[cfg(unix)]
    fn lock_becomes_available(path: &std::path::Path) -> bool {
        (0..100).any(|_| {
            lock_available(path) || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                false
            }
        })
    }

    #[cfg(unix)]
    fn lease_probe_command() -> std::process::Command {
        // Keep the probe alive until its owner closes stdin, even if another
        // child's pre-exec descriptor scan takes longer than a fixed sleep.
        let mut command = std::process::Command::new("/bin/cat");
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        command
    }

    #[cfg(unix)]
    struct LeaseProbe(std::process::Child);

    #[cfg(unix)]
    impl Drop for LeaseProbe {
        fn drop(&mut self) {
            // Reap only this test's child, including during assertion unwind.
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(unix)]
    #[test]
    fn detached_fd_seal_releases_parent_lease_while_daemon_remains_alive() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("heavy.lock");
        let lease = inheritable_locked_file(&path);
        use std::os::fd::AsRawFd;
        let flags_before = unsafe { libc::fcntl(lease.as_raw_fd(), libc::F_GETFD) };
        let mut command = lease_probe_command();
        seal_detached_child_fds(&mut command).unwrap();
        let mut daemon = LeaseProbe(command.spawn().unwrap());
        assert_eq!(
            unsafe { libc::fcntl(lease.as_raw_fd(), libc::F_GETFD) },
            flags_before
        );
        drop(lease);
        assert!(
            lock_becomes_available(&path),
            "detached daemon inherited the host lease"
        );
        assert!(
            daemon.0.try_wait().unwrap().is_none(),
            "daemon did not remain alive"
        );
    }

    #[cfg(unix)]
    #[test]
    fn inference_spawn_entrypoint_drops_lease_while_detached_owner_stays_live() {
        use std::io::{Read, Write};
        use std::os::fd::{AsRawFd, OwnedFd};
        use std::os::unix::process::CommandExt;
        struct OwnedProbe {
            pid: libc::pid_t,
            stop: std::os::unix::net::UnixStream,
        }
        impl Drop for OwnedProbe {
            fn drop(&mut self) {
                let _ = self.stop.write_all(b"stop\n");
                // Only reap our direct child. Its explicit stdin channel
                // also closes when this parent exits; no unrelated daemon
                // or PID receives a signal.
                let mut status = 0;
                loop {
                    let result = unsafe { libc::waitpid(self.pid, &mut status, 0) };
                    if result >= 0
                        || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                    {
                        break;
                    }
                }
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("heavy.lock");
        let lease = inheritable_locked_file(&path);
        let flags_before = unsafe { libc::fcntl(lease.as_raw_fd(), libc::F_GETFD) };
        let marker = temp.path().join("owned.pid");
        let (stop_reader, stop_writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let stderr_path = temp.path().join("owned.stderr");
        let started = std::time::Instant::now();
        let (mut pid_reader, pid_writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let pid_fd = pid_writer.as_raw_fd();
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args([
                "-c",
                "printf '%s' \"$$\" > \"$1\"; IFS= read -r stop",
                "greppy-owned-detached-probe",
            ])
            .arg(&marker)
            .stdin(std::process::Stdio::from(OwnedFd::from(stop_reader)))
            .stdout(std::process::Stdio::null())
            .stderr(std::fs::File::create(&stderr_path).unwrap());
        // Capture the exact child PID before exec. A successful spawn means
        // these bytes were already written, so cleanup ownership is installed
        // before any readiness deadline can fail.
        unsafe {
            command.pre_exec(move || {
                let bytes = libc::getpid().to_ne_bytes();
                if libc::write(pid_fd, bytes.as_ptr().cast(), bytes.len()) != bytes.len() as isize {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        spawn_detached(&mut command).unwrap();
        drop(pid_writer);
        let mut bytes = [0; std::mem::size_of::<libc::pid_t>()];
        pid_reader.read_exact(&mut bytes).unwrap();
        let pid = libc::pid_t::from_ne_bytes(bytes);
        let _owner = OwnedProbe {
            pid,
            stop: stop_writer,
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if let Some(ready_pid) = std::fs::read_to_string(&marker)
                .ok()
                .and_then(|text| text.parse::<libc::pid_t>().ok())
            {
                assert_eq!(ready_pid, pid);
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "owned detached probe did not start"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            unsafe { libc::fcntl(lease.as_raw_fd(), libc::F_GETFD) },
            flags_before
        );
        drop(lease);
        assert!(
            lock_becomes_available(&path),
            "inference spawn retained the parent's host lease"
        );
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) },
            0,
            "detached owner already exited; that cannot prove descriptor sealing; \
             wait status={status}, elapsed={:?}, stderr={:?}",
            started.elapsed(),
            std::fs::read_to_string(&stderr_path).unwrap_or_default()
        );
    }

    #[cfg(unix)]
    #[test]
    fn inference_spawn_failure_preserves_parent_descriptor_flags() {
        use std::os::fd::AsRawFd;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("heavy.lock");
        let lease = inheritable_locked_file(&path);
        let before = unsafe { libc::fcntl(lease.as_raw_fd(), libc::F_GETFD) };
        let mut command = std::process::Command::new(temp.path().join("missing-inference-owner"));
        assert!(spawn_detached(&mut command).is_err());
        assert_eq!(
            unsafe { libc::fcntl(lease.as_raw_fd(), libc::F_GETFD) },
            before
        );
        drop(lease);
        assert!(lock_becomes_available(&path));
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_running_child_still_retains_inherited_parent_lease() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("heavy.lock");
        let lease = inheritable_locked_file(&path);
        let mut child = LeaseProbe(lease_probe_command().spawn().unwrap());
        drop(lease);
        assert!(
            !lock_available(&path),
            "ordinary heavy child lost its inherited lease"
        );
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "child did not remain alive"
        );
        drop(child);
        assert!(lock_becomes_available(&path));
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_ordinary_spawn_keeps_lease_while_detached_child_drops_it() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("heavy.lock");
        let lease = inheritable_locked_file(&path);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let detached_barrier = barrier.clone();
        let detached = std::thread::spawn(move || {
            let mut command = lease_probe_command();
            seal_detached_child_fds(&mut command).unwrap();
            detached_barrier.wait();
            LeaseProbe(command.spawn().unwrap())
        });
        let ordinary_barrier = barrier.clone();
        let ordinary = std::thread::spawn(move || {
            let mut command = lease_probe_command();
            ordinary_barrier.wait();
            LeaseProbe(command.spawn().unwrap())
        });
        barrier.wait();
        let mut detached = detached.join().unwrap();
        let mut ordinary = ordinary.join().unwrap();
        assert!(
            ordinary.0.try_wait().unwrap().is_none(),
            "ordinary lease probe exited before the inheritance assertion"
        );
        drop(lease);
        assert!(
            !lock_available(&path),
            "concurrent ordinary child lost the lease"
        );
        drop(ordinary);
        assert!(
            lock_becomes_available(&path),
            "detached child retained the lease"
        );
        assert!(detached.0.try_wait().unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn failed_detached_spawn_does_not_change_parent_descriptor_flags() {
        use std::os::fd::AsRawFd;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("heavy.lock");
        let lease = inheritable_locked_file(&path);
        let flags_before = unsafe { libc::fcntl(lease.as_raw_fd(), libc::F_GETFD) };
        let mut command = std::process::Command::new(temp.path().join("missing-runtime"));
        seal_detached_child_fds(&mut command).unwrap();
        assert!(command.spawn().is_err());
        assert_eq!(
            unsafe { libc::fcntl(lease.as_raw_fd(), libc::F_GETFD) },
            flags_before
        );
        assert_eq!(unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_UN) }, 0);
        drop(lease);
        assert!(lock_becomes_available(&path));
    }

    #[test]
    fn active_loaded_model_reports_busy_without_losing_backend() {
        let status = Arc::new(Mutex::new(RuntimeStatus::default()));
        set_ready(&status, "cuda".into());
        set_active(&status, Some("active-summary".into()));
        let running = status_response(&status, "probe", 2, 0);
        assert_eq!(running["state"], "busy");
        assert_eq!(running["backend"], "cuda");
        assert_eq!(running["active_request_id"], "active-summary");
        complete(&status, true, None);
        let finished = status_response(&status, "probe", 1, 0);
        assert_eq!(finished["state"], "ready");
        assert_eq!(finished["backend"], "cuda");
        assert!(finished["active_request_id"].is_null());
    }

    #[test]
    fn runtime_status_reports_only_the_loaded_backend() {
        let status = Arc::new(Mutex::new(RuntimeStatus::default()));
        assert!(status_response(&status, "starting", 0, 0)["backend"].is_null());

        set_state(&status, LifecycleState::Loading, None);
        assert!(status_response(&status, "loading", 0, 0)["backend"].is_null());

        set_ready(&status, "metal".into());
        assert_eq!(status_response(&status, "ready", 0, 0)["backend"], "metal");

        set_state(&status, LifecycleState::Evicted, None);
        assert!(status_response(&status, "evicted", 0, 0)["backend"].is_null());

        set_ready(&status, "metal".into());
        set_state(
            &status,
            LifecycleState::Faulted,
            Some("inference failed".into()),
        );
        assert!(status_response(&status, "faulted", 0, 0)["backend"].is_null());
    }

    /// The embedding daemon writes its response and closes. On macOS the
    /// reader could not re-arm SO_RCVTIMEO after that and dropped the
    /// buffered remainder of any frame longer than one read; the summary
    /// quality gate saw "N of M embedding documents failed inference".
    #[cfg(unix)]
    #[test]
    fn read_frame_drains_a_multi_chunk_response_after_the_peer_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("peer-closed.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        // Longer than one 4096-byte read, shorter than the socket buffer so
        // the peer can write everything and close before the client reads.
        let body = "x".repeat(6_000);
        let (closed_tx, closed_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn({
            let body = body.clone();
            move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream.write_all(body.as_bytes()).unwrap();
                stream.write_all(b"\n").unwrap();
                drop(stream);
                closed_tx.send(()).unwrap();
            }
        });
        let mut stream = TransportStream(std::os::unix::net::UnixStream::connect(&path).unwrap());
        stream
            .set_timeouts(Duration::from_secs(5), Duration::from_secs(5))
            .unwrap();
        closed_rx.recv().unwrap();
        let frame = read_frame(&mut stream, 1 << 20, Duration::from_secs(5)).unwrap();
        assert_eq!(frame, body);
        server.join().unwrap();
    }

    #[test]
    fn endpoint_identity_is_stable_and_versioned() {
        let a = Endpoint::for_identity("summary", "model|prompt|cpu").unwrap();
        let b = Endpoint::for_identity("summary", "model|prompt|cpu").unwrap();
        let c = Endpoint::for_identity("summary", "model|prompt|cuda").unwrap();
        assert_eq!(a.address(), b.address());
        assert_ne!(a.address(), c.address());
        assert!(a.address().contains("summary-"));
    }

    #[test]
    fn endpoint_identity_is_stable_and_names_this_build() {
        assert!(build_identity().starts_with(env!("CARGO_PKG_VERSION").as_bytes()));
        assert_eq!(
            endpoint_digest("summary", "model|prompt|auto", None),
            endpoint_digest("summary", "model|prompt|auto", None)
        );
    }

    #[test]
    fn new_clients_do_not_reuse_pre_gpu_contract_daemons() {
        // Captured version 3 endpoint identities for the same Auto model.
        // Reusing either would bypass the new loaded-backend/Metal contract.
        for (kind, legacy) in [
            ("embedding", "fe9209ef93b6fe7c4784c35e0eafac45"),
            ("summary", "33cb66d9a4b281f23aa5491fc007924d"),
        ] {
            assert_ne!(endpoint_digest(kind, "model|prompt|auto", None), legacy);
        }
    }

    #[test]
    fn endpoint_identity_is_scoped_only_for_explicit_runtime_roots() {
        let legacy = endpoint_digest("summary", "model|prompt|cpu", None);
        let runtime_a = endpoint_digest(
            "summary",
            "model|prompt|cpu",
            Some(b"runtime-dir\0/tmp/store-a"),
        );
        let runtime_b = endpoint_digest(
            "summary",
            "model|prompt|cpu",
            Some(b"runtime-dir\0/tmp/store-b"),
        );
        assert_ne!(legacy, runtime_a);
        assert_ne!(runtime_a, runtime_b);
        assert_eq!(
            legacy,
            endpoint_digest("summary", "model|prompt|cpu", None),
            "workspace/store selection must not split the machine daemon"
        );
    }

    #[test]
    fn private_browser_roots_do_not_split_inference_ownership() {
        for kind in ["embedding", "summary"] {
            for shared in [None, Some(std::path::PathBuf::from("/tmp/release-harness"))] {
                let a = RuntimeScope::from_roots(
                    kind,
                    shared.clone(),
                    Some("/tmp/greppy-agent-a".into()),
                );
                let b = RuntimeScope::from_roots(kind, shared, Some("/tmp/greppy-agent-b".into()));
                assert_eq!(a.identity, b.identity);
                assert_eq!(a.state_dir, b.state_dir, "model locks must be shared");
                assert_eq!(
                    endpoint_digest(kind, "same-model|cpu", a.identity.as_deref()),
                    endpoint_digest(kind, "same-model|cpu", b.identity.as_deref()),
                );
            }
        }
        let a = RuntimeScope::from_roots("web-runtime", None, Some("/tmp/browser-a".into()));
        let b = RuntimeScope::from_roots("web-runtime", None, Some("/tmp/browser-b".into()));
        assert_ne!(a.identity, b.identity);
        assert_ne!(a.state_dir, b.state_dir);
    }

    #[test]
    fn separate_agent_processes_contend_for_the_same_model_owner() {
        const CHILD: &str = "GREPPY_TEST_SHARED_OWNER_CHILD";
        const TEST: &str =
            "inference_daemon::tests::separate_agent_processes_contend_for_the_same_model_owner";
        if std::env::var_os(CHILD).is_some() {
            let runtime = RuntimeScope::from_env();
            let lock = greppy_core::cache::acquire_named_lock_in(
                &runtime.state_dir,
                "inference-embedding-cpu.owner",
                greppy_core::cache::LockMode::Exclusive,
                true,
            )
            .unwrap();
            assert!(
                lock.is_none(),
                "private browser root bypassed the shared owner"
            );
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("daemon-state");
        let _owner = greppy_core::cache::acquire_named_lock_in(
            &state,
            "inference-embedding-cpu.owner",
            greppy_core::cache::LockMode::Exclusive,
            false,
        )
        .unwrap()
        .unwrap();
        for agent in ["first-agent", "second-agent"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env(ENV_RUNTIME_DIR, temp.path())
                .env(ENV_WEB_RUNTIME_DIR, temp.path().join(agent))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{agent}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sandboxed_client_can_resolve_an_existing_shared_endpoint_without_writes() {
        const CHILD: &str = "GREPPY_TEST_READ_ONLY_ENDPOINT_CHILD";
        const TEST: &str = "inference_daemon::tests::sandboxed_client_can_resolve_an_existing_shared_endpoint_without_writes";
        if std::env::var_os(CHILD).is_some() {
            assert!(Endpoint::for_identity("embedding", "same-model|cpu").is_some());
            return;
        }
        let temp = tempfile::Builder::new()
            .prefix("g-endpoint-")
            .tempdir_in("/tmp")
            .unwrap();
        ensure_private_dir(temp.path()).unwrap();
        let output = std::process::Command::new("/usr/bin/sandbox-exec")
            .args(["-p", "(version 1)(allow default)(deny file-write*)"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env(ENV_RUNTIME_DIR, temp.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "read-only endpoint resolution failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn retry_backoff_is_bounded() {
        let delays = retry_delays().collect::<Vec<_>>();
        assert_eq!(delays.first(), Some(&Duration::from_millis(50)));
        assert!(delays.iter().copied().sum::<Duration>() < Duration::from_secs(4));
    }

    #[cfg(windows)]
    #[test]
    fn windows_detached_spawn_does_not_hold_redirected_parent_streams() {
        const TEST_NAME: &str = "inference_daemon::tests::windows_detached_spawn_does_not_hold_redirected_parent_streams";
        let executable = std::env::current_exe().unwrap();
        let stem = executable
            .file_stem()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or_default();
        let directory = executable.parent().unwrap();
        let started = directory.join("greppy-detach-daemon-started");
        let completed = directory.join("greppy-detach-daemon-completed");
        let release = directory.join("greppy-detach-daemon-release");

        if stem == "greppy-detach-daemon" {
            std::fs::write(&started, b"started\n").unwrap();
            let deadline = Instant::now() + Duration::from_secs(15);
            while !release.is_file() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            std::fs::write(&completed, b"completed\n").unwrap();
            return;
        }
        if stem == "greppy-detach-intermediate" {
            let mut daemon = std::process::Command::new(directory.join("greppy-detach-daemon.exe"));
            daemon.arg("--exact").arg(TEST_NAME).arg("--nocapture");
            spawn_detached(&mut daemon).unwrap();
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let binaries = temp.path().join("path with spaces");
        std::fs::create_dir(&binaries).unwrap();
        let intermediate = binaries.join("greppy-detach-intermediate.exe");
        let daemon = binaries.join("greppy-detach-daemon.exe");
        std::fs::copy(&executable, &intermediate).unwrap();
        std::fs::copy(&executable, &daemon).unwrap();

        let output = std::process::Command::new(&intermediate)
            .arg("--exact")
            .arg(TEST_NAME)
            .arg("--nocapture")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "intermediate test process failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let started_marker = binaries.join("greppy-detach-daemon-started");
        let started_deadline = Instant::now() + Duration::from_secs(5);
        while !started_marker.is_file() && Instant::now() < started_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(started_marker.is_file(), "detached child did not start");
        assert!(
            !binaries.join("greppy-detach-daemon-completed").is_file(),
            "detached child retained redirected streams until its hold interval expired"
        );
        std::fs::write(binaries.join("greppy-detach-daemon-release"), b"release\n").unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !binaries.join("greppy-detach-daemon-completed").is_file()
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(binaries.join("greppy-detach-daemon-completed").is_file());
    }

    #[test]
    fn crash_cooldown_is_endpoint_scoped_and_not_refreshed() {
        let endpoint = Endpoint::for_identity(
            "cooldown-test",
            &format!("{}-{}", std::process::id(), request_id()),
        )
        .unwrap();
        assert!(!cooldown_active(&endpoint));
        record_spawn_failure(&endpoint, false);
        assert!(!cooldown_active(&endpoint));

        record_spawn_failure(&endpoint, true);
        assert!(cooldown_active(&endpoint));
        let first_modified = endpoint
            .cooldown_path()
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap();
        std::thread::sleep(Duration::from_millis(20));
        record_spawn_failure(&endpoint, true);
        let second_modified = endpoint
            .cooldown_path()
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap();
        assert_eq!(first_modified, second_modified);
        assert_eq!(
            spawn_once(&endpoint, || panic!("cooldown must suppress spawn")),
            SpawnOutcome::Cooldown
        );
        let _ = std::fs::remove_file(endpoint.cooldown_path());
    }

    #[test]
    fn spawn_lock_contention_is_distinct_from_an_absent_daemon() {
        let endpoint = Endpoint::for_identity(
            "spawn-contention-test",
            &format!("{}-{}", std::process::id(), request_id()),
        )
        .unwrap();
        let lock = greppy_core::cache::acquire_named_lock(
            &endpoint.spawn_lock_name(),
            greppy_core::cache::LockMode::Exclusive,
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            spawn_once(&endpoint, || panic!("contender must not spawn")),
            SpawnOutcome::Contended
        );
        drop(lock);
    }

    #[test]
    fn spawn_lock_setup_error_is_distinct_from_contention() {
        let _guard = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().unwrap();
        let invalid_store = root.path().join("not-a-directory");
        std::fs::write(&invalid_store, b"data").unwrap();
        let previous = std::env::var_os("GREPPY_STORE_DIR");
        // SAFETY: serialized by the crate-wide environment lock and restored below.
        unsafe { std::env::set_var("GREPPY_STORE_DIR", &invalid_store) };
        let endpoint = Endpoint::for_identity(
            "spawn-error-test",
            &format!("{}-{}", std::process::id(), request_id()),
        )
        .unwrap();
        let outcome = spawn_once(&endpoint, || {
            panic!("lock setup failure must prevent spawn")
        });
        // SAFETY: still serialized by the crate-wide environment lock.
        unsafe {
            match previous {
                Some(value) => std::env::set_var("GREPPY_STORE_DIR", value),
                None => std::env::remove_var("GREPPY_STORE_DIR"),
            }
        }
        match outcome {
            SpawnOutcome::CoordinationFailed(error) => {
                assert!(
                    error.contains("cannot acquire daemon spawn lock"),
                    "{error}"
                );
                assert!(
                    error.contains("refusing non-directory cache namespace"),
                    "{error}"
                );
            }
            other => panic!("expected coordination failure, got {other:?}"),
        }
    }

    #[test]
    fn json_frame_limit_counts_the_newline_at_the_exact_boundary() {
        let value = serde_json::json!({"result": "ok"});
        let mut expected = serde_json::to_vec(&value).unwrap();
        expected.push(b'\n');

        assert_eq!(
            serialize_json_frame(&value, expected.len()).unwrap(),
            expected
        );
        let error = serialize_json_frame(&value, expected.len() - 1).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn client_request_limit_is_enforced_before_connect() {
        let endpoint = Endpoint::for_identity(
            "request-limit-test",
            &format!("{}-{}", std::process::id(), request_id()),
        )
        .unwrap();
        let request_value = serde_json::json!({
            "op": "infer",
            "request_id": "fixed-request-id",
            "payload": "bounded",
        });
        let mut framed_value = request_value.clone();
        framed_value
            .as_object_mut()
            .unwrap()
            .insert("protocol".into(), PROTOCOL_VERSION.into());
        framed_value
            .as_object_mut()
            .unwrap()
            .insert("client_id".into(), std::process::id().to_string().into());
        let exact_limit = serialize_json_frame(&framed_value, 4096).unwrap().len();

        assert_eq!(
            request(
                &endpoint,
                request_value.clone(),
                Duration::from_millis(50),
                exact_limit - 1,
                4096,
            ),
            RequestOutcome::Failed
        );
        assert_eq!(
            request(
                &endpoint,
                request_value,
                Duration::from_millis(50),
                exact_limit,
                4096,
            ),
            RequestOutcome::NoDaemon
        );
    }

    #[test]
    fn retryable_capacity_responses_are_explicitly_classified() {
        let response = capacity_response(Some("request-1"), "inference queue full");
        assert_eq!(response["error_kind"], "capacity");
        assert_eq!(response["retryable"], true);
        assert!(retryable_capacity_response(&response));
        assert!(retryable_capacity_response(
            &serde_json::json!({"error": "daemon busy"})
        ));
        assert!(!retryable_capacity_response(
            &serde_json::json!({"error": "model load failed"})
        ));
    }

    #[cfg(unix)]
    #[test]
    fn stale_non_socket_endpoint_classifies_as_no_daemon() {
        // A regular file at the endpoint path must classify as "no daemon"
        // so the client attempts a spawn and the new owner repairs the path
        // (macOS connect(2) reports ENOTSOCK there; Linux ECONNREFUSED).
        // Anything else deadlocks the endpoint forever: no spawn, no repair.
        let endpoint = Endpoint::for_identity(
            "stale-file-client-test",
            &format!("{}-{}", std::process::id(), request_id()),
        )
        .unwrap();
        std::fs::write(endpoint.address(), b"stale").unwrap();
        let outcome = request(
            &endpoint,
            serde_json::json!({"op": "status"}),
            Duration::from_millis(200),
            4096,
            4096,
        );
        std::fs::remove_file(endpoint.address()).unwrap();
        assert_eq!(outcome, RequestOutcome::NoDaemon);
    }

    #[cfg(unix)]
    #[test]
    fn daemon_owner_repairs_stale_endpoint() {
        use std::os::unix::fs::FileTypeExt;

        let endpoint = Endpoint::for_identity(
            "stale-test",
            &format!("{}-{}", std::process::id(), request_id()),
        )
        .unwrap();
        std::fs::write(endpoint.address(), b"stale").unwrap();
        let listener = TransportListener::bind(&endpoint).unwrap();
        assert!(std::fs::symlink_metadata(endpoint.address())
            .unwrap()
            .file_type()
            .is_socket());
        drop(listener);
        std::fs::remove_file(endpoint.address()).unwrap();
    }

    #[test]
    fn local_transport_round_trip() {
        let endpoint = Endpoint::for_identity(
            "transport-test",
            &format!("{}-{}", std::process::id(), request_id()),
        )
        .unwrap();
        let listener = TransportListener::bind(&endpoint).unwrap();
        let server = std::thread::spawn(move || loop {
            match listener.accept() {
                Ok(mut stream) => {
                    let request = read_frame(&mut stream, 4096, Duration::from_secs(2)).unwrap();
                    let value: serde_json::Value = serde_json::from_str(&request).unwrap();
                    assert_eq!(
                        value.get("protocol").and_then(serde_json::Value::as_u64),
                        Some(u64::from(PROTOCOL_VERSION))
                    );
                    write_frame(
                        &mut stream,
                        b"{\"state\":\"ready\"}\n",
                        Duration::from_secs(2),
                    )
                    .unwrap();
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("transport accept failed: {error}"),
            }
        });
        let response = request(
            &endpoint,
            serde_json::json!({"op": "status"}),
            Duration::from_secs(2),
            4096,
            4096,
        );
        assert!(matches!(
            response,
            RequestOutcome::Response(ref value) if value["state"] == "ready"
        ));
        server.join().unwrap();
        #[cfg(unix)]
        let _ = std::fs::remove_file(endpoint.address());
    }

    #[test]
    fn capacity_retry_deadline_preserves_daemon_busy_outcome() {
        let endpoint = Endpoint::for_identity(
            "capacity-deadline-test",
            &format!("{}-{}", std::process::id(), request_id()),
        )
        .unwrap();
        let listener = TransportListener::bind(&endpoint).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            while !server_stop.load(std::sync::atomic::Ordering::Acquire) {
                match listener.accept() {
                    Ok(mut stream) => {
                        read_frame(&mut stream, 4096, Duration::from_millis(100)).unwrap();
                        write_response(
                            &mut stream,
                            capacity_response(None, "inference queue full"),
                            4096,
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(error) => panic!("capacity server accept failed: {error}"),
                }
            }
        });

        let started = Instant::now();
        let outcome = request(
            &endpoint,
            serde_json::json!({"op": "infer"}),
            Duration::from_millis(75),
            4096,
            4096,
        );
        stop.store(true, std::sync::atomic::Ordering::Release);
        server.join().unwrap();
        assert_eq!(outcome, RequestOutcome::DaemonBusy);
        assert!(started.elapsed() < Duration::from_secs(1));
        #[cfg(unix)]
        let _ = std::fs::remove_file(endpoint.address());
    }

    #[test]
    fn thirty_two_spawn_contenders_have_one_owner() {
        let endpoint = Endpoint::for_identity(
            "lock-test",
            &format!("{}-{}", std::process::id(), request_id()),
        )
        .unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(33));
        let acquired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut threads = Vec::new();
        for _ in 0..32 {
            let barrier = Arc::clone(&barrier);
            let acquired = Arc::clone(&acquired);
            let lock_name = endpoint.lock_name();
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                let lock = greppy_core::cache::acquire_named_lock(
                    &lock_name,
                    greppy_core::cache::LockMode::Exclusive,
                    true,
                )
                .expect("lock attempt");
                if lock.is_some() {
                    acquired.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                barrier.wait();
                drop(lock);
            }));
        }
        barrier.wait();
        barrier.wait();
        for thread in threads {
            thread.join().expect("spawn contender");
        }
        assert_eq!(acquired.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn status_and_ping_remain_available_while_prewarm_model_loads() {
        let endpoint = Endpoint::for_identity(
            "prewarm-status-test",
            &format!("{}-{}", std::process::id(), request_id()),
        )
        .unwrap();
        let server_endpoint = endpoint.clone();
        let server_address = endpoint.address().to_string();
        let (load_started_tx, load_started_rx) = mpsc::sync_channel(1);
        let (release_load_tx, release_load_rx) = mpsc::sync_channel(1);
        let (load_finished_tx, load_finished_rx) = mpsc::sync_channel(1);
        let server = std::thread::spawn(move || {
            run_server(
                server_endpoint,
                &server_address,
                ServerPolicy {
                    model_ttl: Duration::from_secs(1),
                    // Keep enough post-load margin for a contended CI host.
                    // The prewarm below still exceeds this TTL, so a server
                    // that incorrectly measures idleness from process start
                    // deterministically exits before the ready probe.
                    exit_ttl: Duration::from_secs(2),
                    request_deadline: Duration::from_secs(1),
                    hard_request_timeout: None,
                    max_request_bytes: 4096,
                    max_response_bytes: 4096,
                },
                true,
                move || {
                    load_started_tx.send(()).expect("signal prewarm load");
                    release_load_rx.recv().expect("release prewarm load");
                    load_finished_tx.send(()).expect("signal prewarm complete");
                    Ok::<_, String>(())
                },
                |_| "test-backend".to_string(),
                |_| Ok(()),
                |_raw, model| serde_json::json!({"ok": model.is_some()}),
                "prewarm-status-test",
            )
        });

        load_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("prewarm load started after listener setup");
        let status = request(
            &endpoint,
            serde_json::json!({"op": "status"}),
            Duration::from_secs(1),
            4096,
            4096,
        );
        assert!(
            matches!(
                status,
                RequestOutcome::Response(ref value)
                    if value["state"] == "loading"
                        && value["backend"].is_null()
                        && value["daemon_pid"].as_u64().unwrap_or_default() > 0
            ),
            "status was unavailable during prewarm load: {status:?}"
        );
        let ping = request(
            &endpoint,
            serde_json::json!({"op": "ping"}),
            Duration::from_secs(1),
            4096,
            4096,
        );
        assert!(
            matches!(
                ping,
                RequestOutcome::Response(ref value) if value["ok"] == true
            ),
            "ping was unavailable during prewarm load: {ping:?}"
        );

        // A long prewarm must not consume the daemon's post-load idle lifetime.
        // The old lifecycle measured exit_ttl from process start and exited on
        // the first loop iteration after a sufficiently slow model load.
        std::thread::sleep(Duration::from_millis(2_100));
        release_load_tx.send(()).expect("finish prewarm load");
        load_finished_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("prewarm load completed");
        std::thread::sleep(LOOP_INTERVAL + Duration::from_millis(50));
        assert!(
            !server.is_finished(),
            "daemon exited immediately because prewarm consumed exit_ttl"
        );
        let ready = request(
            &endpoint,
            serde_json::json!({"op": "status"}),
            Duration::from_secs(1),
            4096,
            4096,
        );
        assert!(
            matches!(
                ready,
                RequestOutcome::Response(ref value)
                    if value["state"] == "ready" && value["backend"] == "test-backend"
            ),
            "status was unavailable after a slow prewarm load: {ready:?}"
        );
        assert_eq!(server.join().expect("prewarm status server"), 0);
    }

    #[test]
    fn live_server_serializes_clients_evicts_and_reloads_one_model() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let endpoint = Endpoint::for_identity(
            "lifecycle-test",
            &format!("{}-{}", std::process::id(), request_id()),
        )
        .unwrap();
        let server_endpoint = endpoint.clone();
        let server_address = endpoint.address().to_string();
        let loads = Arc::new(AtomicUsize::new(0));
        let handled = Arc::new(AtomicUsize::new(0));
        let server_loads = Arc::clone(&loads);
        let server_handled = Arc::clone(&handled);
        let (release_first_tx, release_first_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            run_server(
                server_endpoint,
                &server_address,
                ServerPolicy {
                    // Even an expired model stays loaded for accepted work.
                    // This proves queue ownership without depending on CPU scheduling.
                    model_ttl: Duration::ZERO,
                    exit_ttl: Duration::from_millis(700),
                    request_deadline: Duration::from_secs(10),
                    hard_request_timeout: None,
                    max_request_bytes: 4096,
                    max_response_bytes: 4096,
                },
                false,
                move || {
                    let owner = server_loads.fetch_add(1, Ordering::SeqCst) + 1;
                    Ok::<_, String>(owner)
                },
                |owner| format!("test-{owner}"),
                |raw| {
                    let value: serde_json::Value = serde_json::from_str(raw)
                        .map_err(|_| serde_json::json!({"error": "malformed request"}))?;
                    if value.get("op").and_then(serde_json::Value::as_str) == Some("infer") {
                        Ok(())
                    } else {
                        Err(serde_json::json!({"error": "unsupported operation"}))
                    }
                },
                move |_raw, model| {
                    if server_handled.fetch_add(1, Ordering::SeqCst) == 0 {
                        release_first_rx
                            .recv_timeout(Duration::from_secs(10))
                            .expect("release the accepted request burst");
                    }
                    std::thread::sleep(Duration::from_millis(15));
                    serde_json::json!({
                        "ok": model.is_some(),
                        "model_owner": model.as_ref().copied(),
                    })
                },
                "lifecycle-test",
            )
        });

        let mut reachable = false;
        for _ in 0..100 {
            if matches!(
                request(
                    &endpoint,
                    serde_json::json!({"op": "status"}),
                    Duration::from_millis(250),
                    4096,
                    4096,
                ),
                RequestOutcome::Response(_)
            ) {
                reachable = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(reachable, "lifecycle daemon became reachable");

        // A client that has not sent a frame is not queued inference work and
        // must not pin GPU memory after the real request burst drains.
        let slow = TransportStream::connect(&endpoint, Duration::from_secs(1)).unwrap();

        let barrier = Arc::new(std::sync::Barrier::new(33));
        let mut clients = Vec::new();
        for _ in 0..32 {
            let barrier = Arc::clone(&barrier);
            let endpoint = endpoint.clone();
            clients.push(std::thread::spawn(move || {
                barrier.wait();
                request(
                    &endpoint,
                    serde_json::json!({"op": "infer"}),
                    Duration::from_secs(15),
                    4096,
                    4096,
                )
            }));
        }
        barrier.wait();
        let accepted_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let status = diagnostic(&endpoint);
            // One client is being handled; the other 31 must be fully queued.
            if status["queued_requests"].as_u64().unwrap_or_default() == 31 {
                break;
            }
            assert!(
                Instant::now() < accepted_deadline,
                "concurrent clients were not accepted before release: {status}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        release_first_tx
            .send(())
            .expect("release the accepted request burst");
        let mut model_owners = std::collections::BTreeSet::new();
        for client in clients {
            match client.join().expect("client thread") {
                RequestOutcome::Response(value) if value["ok"] == true => {
                    model_owners.insert(
                        value["model_owner"]
                            .as_u64()
                            .expect("successful response identifies its model owner"),
                    );
                }
                RequestOutcome::Response(value) => {
                    panic!("client received error response: {value}")
                }
                RequestOutcome::DaemonBusy | RequestOutcome::NoDaemon | RequestOutcome::Failed => {
                    panic!("live daemon lost a client request")
                }
            }
        }
        assert_eq!(
            model_owners,
            std::collections::BTreeSet::from([1]),
            "accepted requests must retain the current model until the queue drains"
        );
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        assert_eq!(handled.load(Ordering::SeqCst), 32);
        assert_eq!(
            diagnostic(&endpoint)["rejected_requests"]
                .as_u64()
                .unwrap_or_default(),
            0,
            "accepted concurrent inference must not be rejected for queue capacity"
        );

        let evict_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let status = diagnostic(&endpoint);
            let state = status["state"].as_str().map(str::to_string);
            if state.as_deref() == Some("evicted") {
                assert!(status["backend"].is_null());
                break;
            }
            assert!(
                Instant::now() < evict_deadline,
                "model did not evict: {state:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(slow);
        // The reload is proven by the response itself: the second model owner
        // served it. With the deliberately zero idle TTL it may already be evicted
        // again before the diagnostic probe reaches the server.
        match request(
            &endpoint,
            serde_json::json!({"op": "infer"}),
            Duration::from_secs(3),
            4096,
            4096,
        ) {
            RequestOutcome::Response(value) if value["ok"] == true => {
                assert_eq!(value["model_owner"], 2, "{value}");
            }
            _ => panic!("reload request failed"),
        }
        let status = diagnostic(&endpoint);
        if status["state"] != "evicted" {
            assert_eq!(status["backend"], "test-2", "{status}");
        }
        assert_eq!(loads.load(Ordering::SeqCst), 2);
        assert_eq!(server.join().expect("server thread"), 0);
    }

    #[cfg(unix)]
    #[test]
    fn slow_client_does_not_block_inference_or_prematurely_end_server() {
        let endpoint = Endpoint::for_identity(
            "slow-client-test",
            &format!("{}-{}", std::process::id(), request_id()),
        )
        .unwrap();
        let server_endpoint = endpoint.clone();
        let server_address = endpoint.address().to_string();
        let server = std::thread::spawn(move || {
            run_server(
                server_endpoint,
                &server_address,
                ServerPolicy {
                    model_ttl: Duration::from_secs(2),
                    exit_ttl: Duration::from_millis(300),
                    request_deadline: Duration::from_secs(1),
                    hard_request_timeout: None,
                    max_request_bytes: 4096,
                    max_response_bytes: 4096,
                },
                false,
                || Ok::<_, String>(()),
                |_| "test-backend".to_string(),
                |_| Ok(()),
                |_raw, model| serde_json::json!({"ok": model.is_some()}),
                "slow-client-test",
            )
        });
        wait_for_server(&endpoint);

        let mut slow = TransportStream::connect(&endpoint, Duration::from_secs(1)).unwrap();
        slow.set_timeouts(Duration::from_secs(1), Duration::from_secs(1))
            .unwrap();
        slow.write_all(b"{").unwrap();
        std::thread::sleep(Duration::from_millis(30));

        let started = Instant::now();
        assert!(matches!(
            request(
                &endpoint,
                serde_json::json!({"op": "infer"}),
                Duration::from_secs(1),
                4096,
                4096,
            ),
            RequestOutcome::Response(ref value) if value["ok"] == true
        ));
        assert!(started.elapsed() < Duration::from_millis(500));

        std::thread::sleep(Duration::from_millis(400));
        let status = diagnostic(&endpoint);
        assert!(status["pending_requests"].as_u64().unwrap_or(0) >= 1);
        drop(slow);
        assert_eq!(server.join().expect("slow-client server"), 0);
    }

    #[test]
    fn a_gpu_fault_ends_the_server_before_the_client_hears_of_it() {
        let endpoint = Endpoint::for_identity(
            "gpu-fault-test",
            &format!("{}-{}", std::process::id(), request_id()),
        )
        .unwrap();
        let policy = ServerPolicy {
            model_ttl: Duration::from_secs(20),
            exit_ttl: Duration::from_secs(20),
            request_deadline: Duration::from_secs(2),
            hard_request_timeout: None,
            max_request_bytes: 4096,
            max_response_bytes: 4096,
        };
        let serve = |answer: serde_json::Value| {
            let endpoint = endpoint.clone();
            std::thread::spawn(move || {
                let address = endpoint.address().to_string();
                run_server(
                    endpoint,
                    &address,
                    policy,
                    false,
                    || Ok::<_, String>(()),
                    |_| "test-backend".to_string(),
                    |_| Ok(()),
                    |_raw, _model| answer.clone(),
                    "gpu-fault-test",
                )
            })
        };
        let ask = || {
            request(
                &endpoint,
                serde_json::json!({"op": "infer"}),
                Duration::from_secs(2),
                4096,
                4096,
            )
        };
        let faulted = serve(
            serde_json::json!({"error": "summarize: generation unavailable: Metal batched prefill failed: Caused GPU Address Fault Error (0000000b:kIOGPUCommandBufferCallbackErrorPageFault)"}),
        );
        wait_for_server(&endpoint);
        assert!(matches!(ask(), RequestOutcome::Response(ref value)
            if value["error"].as_str().is_some_and(gpu_unusable)));
        assert!(matches!(ask(), RequestOutcome::NoDaemon));
        assert_eq!(faulted.join().expect("faulted server"), 0);

        // An ordinary error keeps the process and its model.
        let healthy = serve(serde_json::json!({"error": "summarize: empty source"}));
        wait_for_server(&endpoint);
        for _ in 0..2 {
            assert!(matches!(ask(), RequestOutcome::Response(ref value)
                if value["error"] == "summarize: empty source"));
        }
        assert!(!healthy.is_finished());
    }

    #[test]
    fn concurrent_work_is_accepted_and_processed_without_capacity_rejection() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let endpoint = Endpoint::for_identity(
            "queue-test",
            &format!("{}-{}", std::process::id(), request_id()),
        )
        .unwrap();
        let server_endpoint = endpoint.clone();
        let server_address = endpoint.address().to_string();
        let loads = Arc::new(AtomicUsize::new(0));
        let server_loads = Arc::clone(&loads);
        let server = std::thread::spawn(move || {
            run_server(
                server_endpoint,
                &server_address,
                ServerPolicy {
                    model_ttl: Duration::from_secs(2),
                    exit_ttl: Duration::from_millis(500),
                    request_deadline: Duration::from_secs(3),
                    hard_request_timeout: None,
                    max_request_bytes: 4096,
                    max_response_bytes: 4096,
                },
                false,
                move || {
                    server_loads.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, String>(())
                },
                |_| "test-backend".to_string(),
                |_| Ok(()),
                |_raw, model| {
                    std::thread::sleep(Duration::from_millis(10));
                    serde_json::json!({"ok": model.is_some()})
                },
                "queue-test",
            )
        });
        wait_for_server(&endpoint);

        let barrier = Arc::new(std::sync::Barrier::new(21));
        let mut clients = Vec::new();
        for _ in 0..20 {
            let endpoint = endpoint.clone();
            let barrier = Arc::clone(&barrier);
            clients.push(std::thread::spawn(move || {
                barrier.wait();
                request(
                    &endpoint,
                    serde_json::json!({"op": "infer"}),
                    Duration::from_secs(3),
                    4096,
                    4096,
                )
            }));
        }
        barrier.wait();

        let mut completed = 0usize;
        let mut deadline_rejections = 0usize;
        for client in clients {
            let RequestOutcome::Response(value) = client.join().expect("queue client") else {
                panic!("live queue server lost a client");
            };
            match value.get("error").and_then(serde_json::Value::as_str) {
                Some("deadline exceeded") => deadline_rejections += 1,
                Some(other) => panic!("unexpected queue response: {other}"),
                None if value["ok"] == true => completed += 1,
                None => panic!("unexpected queue response: {value}"),
            }
        }
        assert_eq!(completed, 20);
        assert_eq!(deadline_rejections, 0);
        assert_eq!(completed + deadline_rejections, 20);
        assert_eq!(
            diagnostic(&endpoint)["rejected_requests"]
                .as_u64()
                .unwrap_or_default(),
            0
        );
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        assert_eq!(server.join().expect("queue server"), 0);
    }

    const CRASH_HELPER_IDENTITY: &str = "GREPPY_TEST_DAEMON_CRASH_IDENTITY";
    const HANG_HELPER: &str = "GREPPY_TEST_DAEMON_HANG";
    const HANG_LOAD_HELPER: &str = "GREPPY_TEST_DAEMON_HANG_LOAD";
    const WATCHDOG_PREFIX: &str = "GREPPY_TEST_DAEMON_WATCHDOG_PREFIX";

    #[test]
    fn daemon_subprocess_helper() {
        let Ok(identity) = std::env::var(CRASH_HELPER_IDENTITY) else {
            return;
        };
        let endpoint = Endpoint::for_identity("crash-test", &identity).unwrap();
        let address = endpoint.address().to_string();
        let hang = std::env::var_os(HANG_HELPER).is_some();
        let hang_load = std::env::var_os(HANG_LOAD_HELPER).is_some();
        let log_prefix = match std::env::var(WATCHDOG_PREFIX).ok().as_deref() {
            Some(SUMMARY_LOG_PREFIX) => SUMMARY_LOG_PREFIX,
            _ => "crash-test",
        };
        let code = run_server(
            endpoint,
            &address,
            ServerPolicy {
                model_ttl: Duration::from_secs(5),
                exit_ttl: Duration::from_secs(10),
                request_deadline: Duration::from_secs(1),
                hard_request_timeout: (hang || hang_load).then_some(Duration::from_millis(100)),
                max_request_bytes: 4096,
                max_response_bytes: 4096,
            },
            hang_load,
            move || {
                if hang_load {
                    std::thread::sleep(Duration::from_secs(5));
                }
                Ok::<_, String>(())
            },
            |_| "test-backend".to_string(),
            |_| Ok(()),
            move |_raw, model| {
                if hang {
                    std::thread::sleep(Duration::from_secs(5));
                }
                serde_json::json!({"ok": model.is_some()})
            },
            log_prefix,
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn hung_worker_exits_and_replacement_repairs_endpoint() {
        let identity = format!("{}-{}", std::process::id(), request_id());
        let endpoint = Endpoint::for_identity("crash-test", &identity).unwrap();
        let mut hung = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("inference_daemon::tests::daemon_subprocess_helper")
            .arg("--nocapture")
            .env(CRASH_HELPER_IDENTITY, &identity)
            .env(HANG_HELPER, "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn hung daemon test child");
        wait_for_server(&endpoint);

        assert!(matches!(
            request(
                &endpoint,
                serde_json::json!({"op": "infer"}),
                Duration::from_secs(1),
                4096,
                4096,
            ),
            RequestOutcome::Failed | RequestOutcome::NoDaemon
        ));
        assert_eq!(hung.wait().expect("reap watchdog daemon").code(), Some(70));
        assert!(cooldown_active(&endpoint));

        let mut replacement = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("inference_daemon::tests::daemon_subprocess_helper")
            .arg("--nocapture")
            .env(CRASH_HELPER_IDENTITY, &identity)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn replacement daemon test child");
        wait_for_server(&endpoint);
        assert!(matches!(
            request(
                &endpoint,
                serde_json::json!({"op": "infer"}),
                Duration::from_secs(1),
                4096,
                4096,
            ),
            RequestOutcome::Response(ref value) if value["ok"] == true
        ));
        replacement.kill().expect("kill replacement daemon child");
        let _ = replacement.wait();
        #[cfg(unix)]
        let _ = std::fs::remove_file(endpoint.address());
    }

    #[test]
    fn hung_prewarm_load_is_terminated() {
        let identity = format!("{}-{}", std::process::id(), request_id());
        let endpoint = Endpoint::for_identity("crash-test", &identity).unwrap();
        let mut hung = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("inference_daemon::tests::daemon_subprocess_helper")
            .arg("--nocapture")
            .env(CRASH_HELPER_IDENTITY, &identity)
            .env(HANG_LOAD_HELPER, "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn hung prewarm daemon test child");
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = hung.try_wait().expect("poll prewarm watchdog daemon") {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = hung.kill();
                let _ = hung.wait();
                panic!("prewarm watchdog daemon did not terminate");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(status.code(), Some(70));
        assert!(cooldown_active(&endpoint));
        #[cfg(unix)]
        let _ = std::fs::remove_file(endpoint.address());
        let _ = std::fs::remove_file(endpoint.cooldown_path());
    }

    #[test]
    fn killed_daemon_is_replaced_and_stale_endpoint_is_repaired() {
        let identity = format!("{}-{}", std::process::id(), request_id());
        let endpoint = Endpoint::for_identity("crash-test", &identity).unwrap();
        let spawn = || {
            std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("inference_daemon::tests::daemon_subprocess_helper")
                .arg("--nocapture")
                .env(CRASH_HELPER_IDENTITY, &identity)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn daemon test child")
        };

        let mut first = spawn();
        wait_for_server(&endpoint);
        first.kill().expect("kill first daemon child");
        let first_status = first.wait().expect("reap first daemon child");
        assert!(!first_status.success());

        let mut second = spawn();
        wait_for_server(&endpoint);
        assert!(matches!(
            request(
                &endpoint,
                serde_json::json!({"op": "infer"}),
                Duration::from_secs(1),
                4096,
                4096,
            ),
            RequestOutcome::Response(ref value) if value["ok"] == true
        ));
        second.kill().expect("kill replacement daemon child");
        let _ = second.wait();
        #[cfg(unix)]
        let _ = std::fs::remove_file(endpoint.address());
    }

    fn wait_for_server(endpoint: &Endpoint) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if matches!(
                request(
                    endpoint,
                    serde_json::json!({"op": "status"}),
                    Duration::from_millis(250),
                    4096,
                    4096,
                ),
                RequestOutcome::Response(_)
            ) {
                return;
            }
            assert!(Instant::now() < deadline, "daemon did not become reachable");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn request_deadline_is_not_restarted_between_transport_phases() {
        use std::os::unix::net::UnixStream;

        let start = Instant::now();
        let deadline = start + Duration::from_secs(5);
        // Each clock observation is a phase boundary: before connect, before
        // write, before read, after read. The response is already available, so a
        // success after either exhausted boundary cannot be blamed on timing.
        for (elapsed, sent_request, succeeds) in [
            ([0, 5, 5, 5], false, false),
            ([0, 1, 5, 5], true, false),
            ([0, 1, 2, 5], true, false),
            ([0, 1, 2, 3], true, true),
        ] {
            let (client, mut peer) = UnixStream::pair().unwrap();
            let probe = client.try_clone().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            peer.write_all(b"{\"state\":\"ready\"}\n").unwrap();
            let mut times = elapsed.into_iter();
            let result = request_once_with_transport(
                b"{\"op\":\"status\"}\n",
                deadline,
                4096,
                |budget| {
                    assert_eq!(budget, Duration::from_secs(5));
                    Ok(TransportStream(client))
                },
                || start + Duration::from_secs(times.next().expect("unexpected phase")),
            );
            if succeeds {
                assert_eq!(
                    result,
                    RequestAttempt::Response(serde_json::json!({"state": "ready"}))
                );
                assert!(probe.write_timeout().unwrap().unwrap() <= Duration::from_secs(4));
                assert!(probe.read_timeout().unwrap().unwrap() <= Duration::from_secs(3));
            } else {
                assert_eq!(result, RequestAttempt::Failed);
            }
            drop(probe);
            // The request stream has dropped; read only the expected request,
            // avoiding platform-specific reset semantics for an unread reply.
            if sent_request {
                let mut request = [0; 16];
                peer.read_exact(&mut request).unwrap();
                assert_eq!(&request, b"{\"op\":\"status\"}\n");
            } else {
                match peer.read(&mut [0; 1]) {
                    Ok(0) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
                    other => panic!("expired connection must send no request: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn expired_request_deadline_does_not_attempt_connection() {
        let instant = Instant::now();
        let result = request_once_with_transport(
            b"{}\n",
            instant,
            4096,
            |_| panic!("an expired request must not connect"),
            || instant,
        );
        assert_eq!(result, RequestAttempt::Failed);
    }

    #[cfg(unix)]
    #[test]
    fn frame_io_binds_blocking_socket_timeout_to_its_own_budget() {
        use std::os::unix::net::UnixStream;
        let budget = Duration::from_secs(5);
        // No wall-clock race: queued data makes both operations immediate.
        // Inspect the kernel timeout instead of asserting scheduler latency.
        let (reader, mut writer) = UnixStream::pair().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        writer.write_all(b"ready\n").unwrap();
        let mut reader = TransportStream(reader);
        assert_eq!(read_frame(&mut reader, 64, budget).unwrap(), "ready");
        assert!(
            reader.0.read_timeout().unwrap().unwrap() <= budget,
            "a read syscall must not retain a timeout longer than the frame budget"
        );

        let (writer, mut reader) = UnixStream::pair().unwrap();
        writer
            .set_write_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let mut writer = TransportStream(writer);
        write_frame(&mut writer, b"ready\n", budget).unwrap();
        assert!(
            writer.0.write_timeout().unwrap().unwrap() <= budget,
            "a write syscall must not retain a timeout longer than the frame budget"
        );
        let mut value = [0; 6];
        reader.read_exact(&mut value).unwrap();
        assert_eq!(&value, b"ready\n");
    }

    #[cfg(unix)]
    #[test]
    fn frame_io_bounds_unlimited_sockets_and_preserves_stricter_caps() {
        use std::os::unix::net::UnixStream;
        let budget = Duration::from_secs(5);
        for configured in [None, Some(Duration::from_secs(1))] {
            let expected_cap = configured.unwrap_or(budget);
            let (reader, mut peer) = UnixStream::pair().unwrap();
            reader.set_read_timeout(configured).unwrap();
            peer.write_all(b"ready\n").unwrap();
            let mut reader = TransportStream(reader);
            assert_eq!(read_frame(&mut reader, 64, budget).unwrap(), "ready");
            assert!(reader.0.read_timeout().unwrap().unwrap() <= expected_cap);
            assert_eq!(reader.0.write_timeout().unwrap(), None);

            let (writer, mut peer) = UnixStream::pair().unwrap();
            writer.set_write_timeout(configured).unwrap();
            let mut writer = TransportStream(writer);
            write_frame(&mut writer, b"ready\n", budget).unwrap();
            assert!(writer.0.write_timeout().unwrap().unwrap() <= expected_cap);
            assert_eq!(writer.0.read_timeout().unwrap(), None);
            let mut value = [0; 6];
            peer.read_exact(&mut value).unwrap();
            assert_eq!(&value, b"ready\n");
        }
    }

    #[cfg(unix)]
    #[test]
    fn frame_reader_rejects_oversize_and_slow_clients() {
        let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
        writer.write_all(b"1234\n").unwrap();
        assert_eq!(
            read_frame(&mut TransportStream(reader), 5, Duration::from_millis(100)).unwrap(),
            "1234"
        );

        let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
        writer.write_all(b"1234\n").unwrap();
        let error =
            read_frame(&mut TransportStream(reader), 4, Duration::from_millis(100)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);

        let (reader, _writer) = std::os::unix::net::UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let started = Instant::now();
        let error =
            read_frame(&mut TransportStream(reader), 16, Duration::from_millis(30)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn queued_request_expired_starts_at_ready_and_caps_the_load_budget() {
        let enqueued = Instant::now();
        let deadline = Duration::from_secs(60);
        let budget = Duration::from_secs(180);
        let ready = enqueued + Duration::from_secs(63);
        assert!(
            !queued_request_expired(enqueued, ready, ready, deadline, budget),
            "a request that only waited on the load has not started its deadline"
        );
        assert!(!queued_request_expired(
            enqueued,
            ready,
            ready + Duration::from_secs(59),
            deadline,
            budget
        ));
        assert!(queued_request_expired(
            enqueued,
            ready,
            ready + Duration::from_secs(60),
            deadline,
            budget
        ));

        let already_ready = enqueued.checked_sub(Duration::from_secs(10)).unwrap();
        assert!(!queued_request_expired(
            enqueued,
            already_ready,
            enqueued + Duration::from_secs(59),
            deadline,
            budget
        ));
        assert!(queued_request_expired(
            enqueued,
            already_ready,
            enqueued + Duration::from_secs(60),
            deadline,
            budget
        ));

        let still_loading = enqueued + Duration::from_secs(200);
        assert!(!queued_request_expired(
            enqueued,
            still_loading,
            enqueued + Duration::from_secs(239),
            deadline,
            budget
        ));
        assert!(
            queued_request_expired(
                enqueued,
                still_loading,
                enqueued + Duration::from_secs(240),
                deadline,
                budget
            ),
            "exemption stops at the load budget even if the model is not ready"
        );
    }

    #[test]
    fn load_wait_decision_continues_only_for_loading_or_our_busy_request() {
        let budget = Duration::from_secs(180);
        let read = Duration::from_secs(60);
        assert_eq!(
            load_wait_decision("loading", None, "id", Duration::from_secs(61), budget, read),
            LoadWaitDecision::Continue
        );
        assert_eq!(
            load_wait_decision(
                "loading",
                Some("other"),
                "id",
                Duration::from_secs(239),
                budget,
                read
            ),
            LoadWaitDecision::Continue
        );
        assert_eq!(
            load_wait_decision(
                "loading",
                None,
                "id",
                Duration::from_secs(240),
                budget,
                read
            ),
            LoadWaitDecision::Fail
        );
        assert_eq!(
            load_wait_decision(
                "busy",
                Some("id"),
                "id",
                Duration::from_secs(70),
                budget,
                read
            ),
            LoadWaitDecision::Continue
        );
        assert_eq!(
            load_wait_decision(
                "busy",
                Some("other"),
                "id",
                Duration::from_secs(70),
                budget,
                read
            ),
            LoadWaitDecision::Fail
        );
        assert_eq!(
            load_wait_decision("ready", None, "id", Duration::from_secs(70), budget, read),
            LoadWaitDecision::Fail
        );
        assert_eq!(
            load_wait_decision("faulted", None, "id", Duration::from_secs(10), budget, read),
            LoadWaitDecision::Fail
        );
    }

    #[test]
    fn summary_watchdog_uses_the_load_budget_and_embedding_does_not() {
        let hard = Duration::from_secs(75);
        let load = Duration::from_secs(180);
        assert!(!worker_watchdog_timed_out(
            LifecycleState::Loading,
            Duration::from_secs(75),
            Some(Duration::from_secs(75)),
            hard,
            Some(load),
        ));
        assert!(worker_watchdog_timed_out(
            LifecycleState::Loading,
            Duration::from_secs(180),
            Some(Duration::from_secs(180)),
            hard,
            Some(load),
        ));
        assert!(!worker_watchdog_timed_out(
            LifecycleState::Ready,
            Duration::from_secs(1),
            Some(Duration::from_secs(74)),
            hard,
            Some(load),
        ));
        assert!(worker_watchdog_timed_out(
            LifecycleState::Ready,
            Duration::from_secs(1),
            Some(Duration::from_secs(75)),
            hard,
            Some(load),
        ));
        assert!(
            worker_watchdog_timed_out(
                LifecycleState::Loading,
                Duration::from_secs(75),
                None,
                hard,
                None,
            ),
            "embedding keeps the hard timeout while loading"
        );
        let _lock = test_env_lock();
        assert!(model_load_budget_for("embed-daemon").is_none());
        std::env::remove_var("GREPPY_TEST_MODEL_LOAD_BUDGET_MS");
        assert_eq!(
            model_load_budget_for(SUMMARY_LOG_PREFIX),
            Some(SUMMARY_MODEL_LOAD_BUDGET)
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    fn debug_build_honors_model_load_budget_override() {
        let _lock = test_env_lock();
        let _guard = EnvVarGuard::set("GREPPY_TEST_MODEL_LOAD_BUDGET_MS", "15");
        assert_eq!(summary_model_load_budget(), Duration::from_millis(15));
        assert_eq!(
            model_load_budget_for(SUMMARY_LOG_PREFIX),
            Some(Duration::from_millis(15))
        );
        assert!(model_load_budget_for("embed-daemon").is_none());
    }

    #[test]
    fn cold_model_load_does_not_consume_ready_watchdog_budget() {
        let status = Arc::new(Mutex::new(RuntimeStatus::default()));
        set_active(&status, Some("cold-request".into()));
        set_state(&status, LifecycleState::Loading, None);
        {
            let mut state = status.lock().unwrap();
            state.active_request_started = Some(state.state_started - Duration::from_secs(2));
        }
        set_ready(&status, "metal".into());
        let state = status.lock().unwrap();
        let hard = Duration::from_millis(100);
        let load = Some(Duration::from_millis(800));
        assert!(
            worker_watchdog_expiry(
                &state,
                hard,
                load,
                state.state_started + Duration::from_millis(99)
            )
            .is_none(),
            "cold model load consumed the ready inference budget"
        );
        let expiry = worker_watchdog_expiry(&state, hard, load, state.state_started + hard)
            .expect("ready inference must still expire at its hard budget");
        assert_eq!(expiry.phase, LifecycleState::Ready);
        assert_eq!(expiry.budget, hard);
        assert_eq!(expiry.elapsed, hard);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn summary_loading_watchdog_uses_model_load_budget() {
        let _lock = test_env_lock();
        let log = tempfile::NamedTempFile::new().expect("watchdog failure log");
        let identity = format!("{}-{}", std::process::id(), request_id());
        let endpoint = Endpoint::for_identity("crash-test", &identity).unwrap();
        let mut hung = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("inference_daemon::tests::daemon_subprocess_helper")
            .arg("--nocapture")
            .env(CRASH_HELPER_IDENTITY, &identity)
            .env(HANG_LOAD_HELPER, "1")
            .env(WATCHDOG_PREFIX, SUMMARY_LOG_PREFIX)
            .env("GREPPY_TEST_MODEL_LOAD_BUDGET_MS", "800")
            .env("GREPPY_SUMMARIZE_DAEMON_LOG", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(log.reopen().unwrap()))
            .spawn()
            .expect("spawn summary load watchdog child");
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = hung.try_wait().expect("poll summary load watchdog") {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = hung.kill();
                let _ = hung.wait();
                panic!("summary model-load budget did not stop the worker");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(status.code(), Some(70));
        // Parent scheduling cannot establish when the child's watchdog fired.
        // Its own monotonic observation proves the actual phase and budget.
        let diagnostic = std::fs::read_to_string(log.path()).unwrap();
        let timeout = diagnostic
            .lines()
            .find(|line| line.contains("watchdog timeout phase=loading "))
            .unwrap_or_else(|| panic!("missing loading watchdog diagnostic: {diagnostic}"));
        let field = |name: &str| -> u128 {
            timeout
                .split_whitespace()
                .find_map(|part| part.strip_prefix(name))
                .unwrap_or_else(|| panic!("missing {name}: {timeout}"))
                .trim_end_matches(';')
                .parse()
                .expect("watchdog timing must be numeric")
        };
        assert_eq!(field("budget_ms="), 800);
        assert!(
            field("elapsed_ms=") >= 800,
            "summary model load ended before its load budget: {timeout}"
        );
        #[cfg(unix)]
        let _ = std::fs::remove_file(endpoint.address());
        let _ = std::fs::remove_file(endpoint.cooldown_path());
    }

    #[test]
    fn cold_summary_load_keeps_one_infer_for_the_queued_request() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _lock = test_env_lock();
        let endpoint = Endpoint::for_identity(
            "summary-cold-load",
            &format!("{}-{}", std::process::id(), request_id()),
        )
        .unwrap();
        let server_endpoint = endpoint.clone();
        let server_address = endpoint.address().to_string();
        let loads = Arc::new(AtomicUsize::new(0));
        let infers = Arc::new(AtomicUsize::new(0));
        let server_loads = Arc::clone(&loads);
        let server_infers = Arc::clone(&infers);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let server = std::thread::spawn(move || {
            run_server(
                server_endpoint,
                &server_address,
                ServerPolicy {
                    model_ttl: Duration::from_secs(5),
                    exit_ttl: Duration::from_secs(3),
                    request_deadline: Duration::from_millis(250),
                    hard_request_timeout: None,
                    max_request_bytes: 4096,
                    max_response_bytes: 4096,
                },
                false,
                move || {
                    server_loads.fetch_add(1, Ordering::SeqCst);
                    let _ = release_rx.recv_timeout(Duration::from_secs(8));
                    Ok::<_, String>(())
                },
                |_| "test-backend".to_string(),
                move |raw| {
                    let value: serde_json::Value =
                        serde_json::from_str(raw).unwrap_or(serde_json::Value::Null);
                    if value.get("op").and_then(serde_json::Value::as_str) == Some("infer") {
                        server_infers.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(())
                },
                |_raw, model| serde_json::json!({"ok": model.is_some()}),
                SUMMARY_LOG_PREFIX,
            )
        });
        let _release = ReleaseOnDrop(Some(release_tx));
        wait_for_server(&endpoint);

        let client_read = Duration::from_millis(1_500);
        let load_budget = Duration::from_secs(8);
        let endpoint_a = endpoint.clone();
        let first = std::thread::spawn(move || {
            request_waiting_for_model_load(
                &endpoint_a,
                serde_json::json!({"op": "infer"}),
                client_read,
                load_budget,
                4096,
                4096,
                |_, _| {},
            )
        });
        let loading_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let status = diagnostic(&endpoint);
            if status["state"] == "loading" {
                break;
            }
            assert!(
                Instant::now() < loading_deadline,
                "cold load did not start: {status}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let endpoint_b = endpoint.clone();
        let second = std::thread::spawn(move || {
            request_waiting_for_model_load(
                &endpoint_b,
                serde_json::json!({"op": "infer"}),
                client_read,
                load_budget,
                4096,
                4096,
                |_, _| {},
            )
        });
        // Past both the client read timeout and the server request deadline,
        // and still inside the model-load budget.
        std::thread::sleep(Duration::from_millis(2_000));
        drop(_release);

        let first = first.join().expect("first cold-load client");
        let second = second.join().expect("queued cold-load client");
        assert!(
            matches!(first, RequestOutcome::Response(ref value) if value["ok"] == true && value.get("error").is_none()),
            "first request lost the summary: {first:?}"
        );
        assert!(
            matches!(second, RequestOutcome::Response(ref value) if value["ok"] == true && value.get("error").is_none()),
            "queued request was dropped while the model loaded: {second:?}"
        );
        assert_eq!(loads.load(Ordering::SeqCst), 1, "model loaded once");
        assert_eq!(infers.load(Ordering::SeqCst), 2, "one infer per summary");
        assert_eq!(
            diagnostic(&endpoint)["rejected_requests"]
                .as_u64()
                .unwrap_or(1),
            0
        );
        assert_eq!(server.join().expect("cold-load server"), 0);
    }

    fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(debug_assertions)]
    struct EnvVarGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    #[cfg(debug_assertions)]
    impl EnvVarGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }
    }

    #[cfg(debug_assertions)]
    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            if let Some(previous) = self.previous.take() {
                std::env::set_var(self.key, previous);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }

    struct ReleaseOnDrop(Option<mpsc::SyncSender<()>>);

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }
}
