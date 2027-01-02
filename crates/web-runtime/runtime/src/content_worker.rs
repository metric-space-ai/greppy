use crate::history_receipt::HistoryReceipt;
use crate::policy::{decide_url, NetworkProfile, SharedProfile, UrlDecision};
use crate::policy_proxy::PolicyProxy;
use crate::protocol::{
    read_message, timeout_ms_from_json, write_message, Message, WorkerKind, MAX_FRAME_BYTES,
};
use crate::selector_runtime::{OFF_PAGE_JS, SELECTOR_RUNTIME};
use crate::web_api_shims::shim_source;
use crate::worker::require_worker_auth;
use dpi::PhysicalSize;
use serde_json::json;
use servo::{
    ConsoleLogLevel, CreateNewWebViewRequest, DevicePoint, EmbedderControl, EventLoopWaker,
    InputEvent, InputEventId, InputEventResult, JSValue, LoadStatus, MouseButton,
    MouseButtonAction, MouseButtonEvent, MouseMoveEvent, NavigationRequest, Opts, Preferences,
    RenderingContext, RgbaImage, Servo, ServoBuilder, SimpleDialog, SoftwareRenderingContext,
    TouchEvent, TouchEventType, TouchId, TouchPointerType, TraversalId, UserContentManager, UserScript,
    WebResourceLoad, WebResourceResponse, WebResourceResponseCompleted, WebView, WebViewBuilder,
    WebViewDelegate, WebViewId, WebViewPoint, WheelDelta, WheelEvent, WheelMode,
};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use url::Url;

/// How long nothing may arrive for a page that only waits for the network.
const SILENT_RESOURCE: Duration = Duration::from_secs(8);
/// The same for a parsed page that lacks only its `load` event: a tracker that
/// never answers.
const SILENT_AFTER_PARSING: Duration = Duration::from_secs(2);
/// After this long a page that already has [`ENOUGH_TEXT`] is shown, whatever its
/// scripts still do and whatever else still arrives.
const LONG_ENOUGH: Duration = Duration::from_secs(12);
const ENOUGH_TEXT: &str =
    "!!document.body && document.body.innerText.trim().length >= 400";
const ACTION_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a file at the address of a page may take to be read with it.
const FILE_ARRIVAL: Duration = Duration::from_secs(20);
const CONTENT_CONFIG_DIR_ENV: &str = "GREPPY_WEB_CONTENT_CONFIG_DIR";
const PERSISTENT_PROFILE_ROOT_ENV: &str = "GREPPY_WEB_PERSISTENT_PROFILE_ROOT";
const FIELD_RUNTIME: &str = include_str!("../js/field-runtime.js");
const KEYBOARD_RUNTIME: &str = concat!(
    include_str!("../js/field-runtime.js"),
    include_str!("../js/keyboard-runtime.js")
);
const WAIT_FOR_FUNCTION_RUNTIME: &str = include_str!("../js/wait-for-function-runtime.js");
const SELECT_CHOICES_RUNTIME: &str = greppy_web_client::SELECT_CHOICES_JS;
const SELECT_OPTION_RUNTIME: &str = include_str!("../js/select-option-runtime.js");
const NAVIGATION_DOCUMENT_PROBE: &str = include_str!("../js/navigation-document-probe.js");
const MAX_NETWORK_RECORDS_PER_PAGE: usize = 2_000;
/// What is kept of a page's console. Some pages log a megabyte of blanks every
/// second: all of it was kept, and the answer to `web console` fit no frame.
const MAX_CONSOLE_BYTES_PER_PAGE: usize = MAX_FRAME_BYTES / 2;
const MAX_CONSOLE_MESSAGE_BYTES: usize = 16 * 1024;

fn shortened_console_message(mut message: String) -> String {
    let length = message.len();
    if length > MAX_CONSOLE_MESSAGE_BYTES {
        message.truncate(message.floor_char_boundary(MAX_CONSOLE_MESSAGE_BYTES));
        message.shrink_to_fit();
        message.push_str(&format!("… [cut here, the message has {length} bytes]"));
    }
    message
}
use crate::retained_records::{RecordBudget, RetainedRecords};
#[cfg(debug_assertions)]
static LIVE_DELEGATES: AtomicU64 = AtomicU64::new(0);

/// How many threads that run the scripts of pages have panicked. Nobody else
/// hears of it: the page just never answers again.
static LOST_SCRIPT_THREADS: AtomicU64 = AtomicU64::new(0);

/// How long a page may take to show that the lost thread was not its own.
const LOST_PAGE: Duration = Duration::from_secs(1);

fn count_lost_script_threads() {
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        if std::thread::current().name().is_some_and(|name| name.starts_with("Script#")) {
            LOST_SCRIPT_THREADS.fetch_add(1, Ordering::Relaxed);
        }
        report(panic);
    }));
}

struct SlowOp<'a> {
    method: &'a str,
    started: Instant,
}

impl Drop for SlowOp<'_> {
    fn drop(&mut self) {
        let ms = self.started.elapsed().as_millis();
        if ms >= 200 {
            if crate::supervisor::phase_trace_enabled() {
                if crate::supervisor::phase_trace_enabled() {
                    eprintln!("web-runtime: slow-op {} {ms}ms", self.method);
                }
            }
        }
    }
}

fn confine_worker_path(path: &Path) -> io::Result<PathBuf> {
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap_or_else(|_| std::env::temp_dir());
    let requested = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::temp_dir().join(path)
    };
    let mut prefix = requested.as_path();
    let mut suffix = Vec::new();
    while !prefix.exists() {
        match prefix.file_name() {
            Some(name) => {
                suffix.push(name.to_os_string());
                prefix = prefix.parent().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("path outside worker temp: {}", requested.display()),
                    )
                })?;
            }
            None => break,
        }
    }
    let mut out = prefix
        .canonicalize()
        .unwrap_or_else(|_| prefix.to_path_buf());
    for name in suffix.into_iter().rev() {
        if name == Component::ParentDir.as_os_str() || name == ".." {
            out.pop();
            continue;
        }
        if name == Component::CurDir.as_os_str() || name == "." {
            continue;
        }
        out.push(name);
    }
    if !out.starts_with(&root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("path outside worker temp: {}", out.display()),
        ));
    }
    Ok(out)
}

fn js_text(text: &str) -> io::Result<String> {
    serde_json::to_string(text).map_err(io::Error::other)
}

/// How long an action waits for a target the page does not have at all. A
/// direct command sets it: its caller sees the page and can choose again.
fn absent_patience(params: &serde_json::Value) -> Option<Duration> {
    let ms = params.get("absentMs").and_then(|value| value.as_u64())?;
    Some(Duration::from_millis(ms))
}

fn call_timeout(params: &serde_json::Value) -> Duration {
    Duration::from_millis(timeout_ms_from_json(
        params.get("timeout"),
        ACTION_TIMEOUT.as_millis() as u64,
        20,
        120_000,
    ))
}

/// How long pages keep animating after the last engine call. An agent thinks
/// for seconds between two calls; painting a carousel or a map meanwhile kept
/// one core busy for the whole run and nobody saw the frames.
const FRAMES_AFTER_LAST_CALL: Duration = Duration::from_secs(3);

/// An answer that takes longer is one the server holds back until it has news.
const LONGEST_ANSWER: Duration = Duration::from_secs(10);

/// When this worker last served an engine call.
struct LastCall(Mutex<CallState>);

enum CallState {
    None,
    Running,
    EndedAt(Instant),
}

static LAST_CALL: LastCall = LastCall(Mutex::new(CallState::None));

impl LastCall {
    fn set(&self, state: CallState) {
        *self.0.lock().unwrap_or_else(|error| error.into_inner()) = state;
    }

    /// A page that is still loading needs its frames however long the call
    /// takes: scripts wait for them before they finish the document.
    fn wants_frames(&self, now: Instant) -> bool {
        match *self.0.lock().unwrap_or_else(|error| error.into_inner()) {
            CallState::None | CallState::Running => true,
            CallState::EndedAt(end) => now.saturating_duration_since(end) < FRAMES_AFTER_LAST_CALL,
        }
    }
}

/// How long after a command its effects are still laid out and drawn at once.
const UNSEEN_AFTER_CALL: Duration = Duration::from_millis(500);

/// Calls that wait for a page and return no picture of it.
fn shows_no_frame(method: &str) -> bool {
    matches!(
        method,
        "page.goto" | "page.reload" | "page.goBack" | "page.goForward" | "page.settle"
    )
}

#[derive(Clone)]
struct WakeFlag {
    state: Arc<(Mutex<WakeInner>, Condvar)>,
}

struct WakeInner {
    generation: u64,
    consumed: u64,
}

impl WakeFlag {
    fn new() -> Self {
        Self {
            state: Arc::new((
                Mutex::new(WakeInner {
                    generation: 1,
                    consumed: 0,
                }),
                Condvar::new(),
            )),
        }
    }

    fn generation(&self) -> u64 {
        self.lock().generation
    }

    fn wait_for_generation(&self, last: u64, timeout: Duration) -> bool {
        let (lock, cvar) = &*self.state;
        let mut inner = lock.lock().unwrap_or_else(|error| error.into_inner());
        if inner.generation != last {
            return true;
        }
        if timeout.is_zero() {
            return false;
        }
        let started = Instant::now();
        while inner.generation == last {
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return false;
            }
            let (guard, timed_out) = match cvar.wait_timeout(inner, remaining) {
                Ok(pair) => pair,
                Err(error) => error.into_inner(),
            };
            inner = guard;
            if timed_out.timed_out() && inner.generation == last {
                return false;
            }
        }
        true
    }

    #[cfg(test)]
    fn notify_without_generation(&self) {
        self.state.1.notify_all();
    }

    fn take_pending(&self) -> bool {
        let mut inner = self.lock();
        if inner.generation == inner.consumed {
            return false;
        }
        inner.consumed = inner.generation;
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WakeInner> {
        self.state
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

impl EventLoopWaker for WakeFlag {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {
        {
            let mut inner = self.lock();
            inner.generation = inner.generation.wrapping_add(1);
        }
        self.state.1.notify_all();
    }
}

fn parse_wait_done_signal(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("__greppyWaitDone:")?;
    let (nonce, status) = rest.split_once(':')?;
    if nonce.len() != 32
        || !nonce
            .as_bytes()
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    if !matches!(status, "ok" | "timeout" | "error") {
        return None;
    }
    if rest.len() != nonce.len() + 1 + status.len() {
        return None;
    }
    Some((nonce, status))
}

fn alloc_wait_nonce() -> io::Result<String> {
    let mut rnd = [0_u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut rnd)?;
    if rnd.iter().all(|byte| *byte == 0) {
        return Err(io::Error::other("wait nonce entropy was all zeros"));
    }
    Ok(rnd.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// A destructive read may pump a navigation between dispatch and callback.
/// Reject old-document results, but never retry a read which returned an error.
fn take_wait_completion_in_document<T>(
    generation: &Cell<u64>,
    expected: u64,
    take: impl FnOnce() -> io::Result<Option<T>>,
) -> io::Result<Option<T>> {
    if generation.get() != expected {
        return Ok(None);
    }
    let completed = take()?;
    if generation.get() != expected {
        Ok(None)
    } else {
        Ok(completed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakePoll {
    Ready,
    NeedSpin { from: u64, to: u64 },
    TimedOut,
}
const ANIMATION_FRAME_BUDGET: Duration = Duration::from_millis(16);

fn animation_frame_budget(remaining: Duration) -> Duration {
    remaining.min(ANIMATION_FRAME_BUDGET)
}

fn poll_wake_step(
    wake: &WakeFlag,
    mut predicate: impl FnMut() -> bool,
    timeout: Duration,
) -> WakePoll {
    let observed = wake.generation();
    if predicate() {
        return WakePoll::Ready;
    }
    if wake.wait_for_generation(observed, timeout) {
        return WakePoll::NeedSpin {
            from: observed,
            to: wake.generation(),
        };
    }
    if predicate() {
        WakePoll::Ready
    } else {
        WakePoll::TimedOut
    }
}

fn recorded_url_contains(rec: &serde_json::Value, needle: &str) -> bool {
    rec.get("url")
        .and_then(|url| url.as_str())
        .map(|url| url.contains(needle))
        .unwrap_or(false)
}

/// Event-driven recorded-wait. `ready` must not consume; `take` consumes at
/// most once per successful return. Putting `take()` inside `poll_wake_step`
/// drops the value when the predicate is `take().is_some()`.
fn wait_for_recorded_loop<T>(
    wake: &WakeFlag,
    timeout: Duration,
    timeout_label: &str,
    mut before_wait: impl FnMut() -> io::Result<()>,
    mut pump_animating: impl FnMut(Duration) -> bool,
    mut on_need_spin: impl FnMut(),
    mut ready: impl FnMut() -> bool,
    mut take: impl FnMut() -> Option<T>,
) -> io::Result<T> {
    let deadline = Instant::now() + timeout.max(Duration::from_millis(20));
    loop {
        before_wait()?;
        if let Some(value) = take() {
            return Ok(value);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                timeout_label.to_owned(),
            ));
        }
        if pump_animating(remaining) {
            continue;
        }
        match poll_wake_step(wake, &mut ready, remaining) {
            WakePoll::Ready => {}
            WakePoll::TimedOut => {
                if let Some(value) = take() {
                    return Ok(value);
                }
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    timeout_label.to_owned(),
                ));
            }
            WakePoll::NeedSpin { .. } => on_need_spin(),
        }
    }
}

struct RouteRule {
    pattern: String,
    action: String,
    body: Vec<u8>,
    status: u16,
    content_type: String,
    continue_headers: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DialogAction {
    Accept,
    Dismiss,
}

struct Delegate {
    new_frame_ready: RefCell<bool>,
    record_budget: Rc<RecordBudget>,
    download_budget: Rc<RefCell<Arc<servo::DownloadBudget>>>,
    routes: RefCell<Vec<RouteRule>>,
    file_paths: RefCell<Vec<std::path::PathBuf>>,
    requests: RefCell<RetainedRecords>,
    dropped_requests: Cell<u64>,
    downloads: RefCell<RetainedRecords>,
    download_files: RefCell<HashMap<String, Arc<servo::CapturedWebResourceDownload>>>,
    /// Files whose content already stands in the page.
    shown_files: RefCell<HashSet<String>>,
    // The opener's ID cannot retain its WebView -> Delegate -> popup cycle.
    // Retain the child's actual delegate so adoption preserves event state.
    popups: RefCell<Vec<(WebView, WebViewId, Rc<Delegate>)>>,
    opener_id: RefCell<Option<String>>,
    last_dialogs: RefCell<Vec<serde_json::Value>>,
    dialog_action: RefCell<DialogAction>,
    prompt_text: RefCell<Option<String>>,
    init_scripts: RefCell<Vec<String>>,
    viewport: RefCell<(u32, u32)>,
    extra_headers: RefCell<Vec<(String, String)>>,
    last_console: RefCell<RetainedRecords>,
    profile: SharedProfile,
    denied_navigation: RefCell<Option<String>>,
    last_file_choosers: RefCell<Vec<serde_json::Value>>,
    last_responses: RefCell<RetainedRecords>,
    dropped_responses: Cell<u64>,
    text_only: Cell<bool>,
    network_budget: Cell<u64>,
    observed_network: Cell<u64>,
    /// Documents and data that were asked for and have not arrived, by fetch.
    awaited_answers: RefCell<Vec<(String, Instant)>>,
    /// When a command last did something to the page.
    acted: Cell<Instant>,
    budget_exhausted: Cell<bool>,
    current_main_frame_request: RefCell<Option<String>>,
    main_frame_navigation_epoch: Cell<u64>,
    /// The document the running `page.goto` asked for.
    awaited_document: RefCell<Option<AwaitedDocument>>,
    navigation_intent_generation: Cell<u64>,
    pending_navigation_intent: RefCell<Option<(u64, String, Option<String>)>>,
    promoted_navigation_url: RefCell<Option<String>>,
    navigation_failure: RefCell<Option<serde_json::Value>>,
    rendering_context: Rc<dyn RenderingContext>,
    wait_notices: RefCell<HashMap<String, String>>,
    /// Main-document lifecycle, owned by Servo rather than page script. A
    /// navigation discards the old Window and all of its installed waiters.
    document_generation: Cell<u64>,
    history_receipt: RefCell<HistoryReceipt<TraversalId>>,
    /// Receipts for synthetic input: Servo acknowledges every input event,
    /// and a painter-side drop (no display list yet -> empty hit test)
    /// arrives as InputEventResult::DispatchFailed. Confirmed delivery
    /// (finding 034) retries on that instead of losing clicks silently.
    input_receipts: RefCell<HashMap<InputEventId, InputEventResult>>,
    wake: WakeFlag,
    /// Auxiliary webviews (popups) do not inherit the parent's user content
    /// manager; without threading it through here a popup would miss the Web
    /// API shims and die on the very ReferenceError they exist to prevent.
    user_content: Rc<UserContentManager>,
}

#[cfg(debug_assertions)]
impl Drop for Delegate {
    fn drop(&mut self) {
        LIVE_DELEGATES.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Delegate {
    fn new(
        rendering_context: Rc<dyn RenderingContext>,
        profile: SharedProfile,
        wake: WakeFlag,
        user_content: Rc<UserContentManager>,
        record_budget: Rc<RecordBudget>,
        download_budget: Rc<RefCell<Arc<servo::DownloadBudget>>>,
    ) -> Self {
        #[cfg(debug_assertions)]
        LIVE_DELEGATES.fetch_add(1, Ordering::Relaxed);
        Self {
            new_frame_ready: RefCell::new(false),
            record_budget: Rc::clone(&record_budget),
            download_budget,
            routes: RefCell::new(Vec::new()),
            file_paths: RefCell::new(Vec::new()),
            requests: RefCell::new(RetainedRecords::with_budget(
                MAX_NETWORK_RECORDS_PER_PAGE,
                Rc::clone(&record_budget),
            )),
            dropped_requests: Cell::new(0),
            downloads: RefCell::new(RetainedRecords::with_budget(
                usize::MAX,
                Rc::clone(&record_budget),
            )),
            download_files: RefCell::new(HashMap::new()),
            shown_files: RefCell::new(HashSet::new()),
            popups: RefCell::new(Vec::new()),
            last_dialogs: RefCell::new(Vec::new()),
            dialog_action: RefCell::new(DialogAction::Accept),
            prompt_text: RefCell::new(None),
            init_scripts: RefCell::new(Vec::new()),
            viewport: RefCell::new((1280, 720)),
            extra_headers: RefCell::new(Vec::new()),
            last_console: RefCell::new(
                RetainedRecords::with_budget(usize::MAX, Rc::clone(&record_budget))
                    .newest(MAX_CONSOLE_BYTES_PER_PAGE),
            ),
            profile,
            denied_navigation: RefCell::new(None),
            last_file_choosers: RefCell::new(Vec::new()),
            last_responses: RefCell::new(RetainedRecords::with_budget(
                MAX_NETWORK_RECORDS_PER_PAGE,
                Rc::clone(&record_budget),
            )),
            dropped_responses: Cell::new(0),
            text_only: Cell::new(false),
            network_budget: Cell::new(crate::limits::DEFAULT_NETWORK_BUDGET),
            observed_network: Cell::new(0),
            awaited_answers: RefCell::new(Vec::new()),
            acted: Cell::new(Instant::now()),
            budget_exhausted: Cell::new(false),
            current_main_frame_request: RefCell::new(None),
            main_frame_navigation_epoch: Cell::new(0),
            awaited_document: RefCell::new(None),
            navigation_intent_generation: Cell::new(0),
            pending_navigation_intent: RefCell::new(None),
            promoted_navigation_url: RefCell::new(None),
            navigation_failure: RefCell::new(None),
            opener_id: RefCell::new(None),
            rendering_context,
            wait_notices: RefCell::new(HashMap::new()),
            document_generation: Cell::new(0),
            history_receipt: RefCell::new(HistoryReceipt::new()),
            input_receipts: RefCell::new(HashMap::new()),
            wake,
            user_content,
        }
    }

    fn mark_request_failure(&self, request_id: &str, error_text: &str) {
        if self.requests.borrow_mut().update_last(request_id, |row| {
            row["failure"] = json!({ "errorText": error_text });
        }) {
            self.wake.wake();
        }
    }

    /// Adds what the site refused to the scripts of its own page, which then
    /// lacks that part and does not say so itself.
    fn with_refused_content(&self, mut state: serde_json::Value) -> serde_json::Value {
        let requests = self.requests.borrow();
        let responses = self.last_responses.borrow();
        if let (Ok(requests), Ok(responses)) = (requests.snapshot(), responses.snapshot()) {
            if let Some(refused) = refused_content(requests, responses, state["url"].as_str()) {
                state["content_refused"] = json!(refused);
            }
        }
        state
    }

    fn record_main_frame_failure(&self, request_id: &str, url: &str, error_text: &str, kind: &str) {
        if self.current_main_frame_request.borrow().as_deref() == Some(request_id) {
            let preserve_specific_failure = kind == "transport"
                && self
                    .navigation_failure
                    .borrow()
                    .as_ref()
                    .is_some_and(|failure| {
                        failure.get("requestId").and_then(|value| value.as_str())
                            == Some(request_id)
                            && failure.get("kind").and_then(|value| value.as_str())
                                != Some("transport")
                    });
            if preserve_specific_failure {
                return;
            }
            self.navigation_failure.replace(Some(json!({
                "requestId": request_id,
                "url": url,
                "errorText": error_text,
                "kind": kind,
                "navigationEpoch": self.main_frame_navigation_epoch.get(),
            })));
            self.wake.wake();
        }
    }

    fn navigation_failure_after(
        &self,
        kind: &str,
        baseline_epoch: u64,
    ) -> Option<serde_json::Value> {
        let current_epoch = self.main_frame_navigation_epoch.get();
        self.navigation_failure
            .borrow()
            .as_ref()
            .filter(|failure| {
                navigation_failure_matches_after(failure, kind, current_epoch, baseline_epoch)
            })
            .cloned()
    }

    fn note_wait_signal(&self, text: &str) {
        let Some((token, status)) = parse_wait_done_signal(text) else {
            return;
        };
        self.wait_notices
            .borrow_mut()
            .entry(token.to_owned())
            .or_insert_with(|| status.to_owned());
    }

    fn wait_notice(&self, token: &str) -> Option<String> {
        self.wait_notices.borrow().get(token).cloned()
    }

    fn clear_wait_notice(&self, token: &str) {
        self.wait_notices.borrow_mut().remove(token);
    }
}

impl WebViewDelegate for Delegate {
    fn request_navigation(&self, _webview: WebView, navigation: NavigationRequest) {
        if NavTrace::enabled() {
            eprintln!(
                "web-runtime: nav-event phase=intent main_frame={} url={}",
                navigation.is_for_main_frame, navigation.url
            );
        }
        if !navigation.is_for_main_frame {
            match decide_url(self.profile.get(), navigation.url.as_str()) {
                UrlDecision::Allow => navigation.allow(),
                UrlDecision::Deny { .. } => navigation.deny(),
            }
            return;
        }
        let generation = self.navigation_intent_generation.get().wrapping_add(1);
        self.navigation_intent_generation.set(generation);
        let decision = decide_url(self.profile.get(), navigation.url.as_str());
        let denied = match &decision {
            UrlDecision::Deny { reason } => Some((*reason).to_owned()),
            UrlDecision::Allow => None,
        };
        self.pending_navigation_intent.replace(Some((
            generation,
            navigation.url.to_string(),
            denied,
        )));
        self.wake.wake();
        if matches!(decision, UrlDecision::Deny { .. }) {
            navigation.deny();
            return;
        }
        navigation.allow();
    }

    fn notify_url_changed(&self, _webview: WebView, url: Url) {
        if let Some(awaited) = self.awaited_document.borrow_mut().as_mut() {
            awaited.shown(&url);
        }
        self.wake.wake();
    }

    fn notify_load_status_changed(&self, _webview: WebView, status: LoadStatus) {
        if NavTrace::enabled() {
            eprintln!(
                "web-runtime: nav-event phase=load-status status={status:?} epoch={}",
                self.main_frame_navigation_epoch.get()
            );
        }
        if status == LoadStatus::HeadParsed {
            self.document_generation
                .set(self.document_generation.get().wrapping_add(1));
        }
        self.wake.wake();
    }

    fn notify_traversal_complete(&self, _webview: WebView, traversal_id: TraversalId) {
        if self.history_receipt.borrow_mut().complete(&traversal_id) {
            self.wake.wake();
        }
    }

    fn notify_input_event_handled(
        &self,
        _webview: WebView,
        event_id: InputEventId,
        result: InputEventResult,
    ) {
        self.input_receipts.borrow_mut().insert(event_id, result);
        self.wake.wake();
    }

    fn notify_new_frame_ready(&self, webview: WebView) {
        *self.new_frame_ready.borrow_mut() = true;
        // Text reads do not need llvmpipe. Painting here was most of the
        // content CPU on a one-core host.
        if !self.text_only.get() && LAST_CALL.wants_frames(Instant::now()) {
            webview.paint();
        }
        self.wake.wake();
    }

    fn notify_animating_changed(&self, _webview: WebView, animating: bool) {
        if animating {
            self.wake.wake();
        }
    }

    fn show_console_message(&self, _webview: WebView, level: ConsoleLogLevel, message: String) {
        self.note_wait_signal(&message);
        if message.starts_with("__greppyWaitDone:") {
            self.wake.wake();
            return;
        }
        let kind = match level {
            ConsoleLogLevel::Log => "log",
            ConsoleLogLevel::Debug => "debug",
            ConsoleLogLevel::Info => "info",
            ConsoleLogLevel::Warn => "warning",
            ConsoleLogLevel::Error => "error",
            ConsoleLogLevel::Trace => "trace",
            ConsoleLogLevel::Dir => "dir",
        };
        self.last_console.borrow_mut().push(json!({
            "type": kind,
            "text": shortened_console_message(message),
        }));
        self.wake.wake();
    }

    fn request_create_new(&self, parent: WebView, request: CreateNewWebViewRequest) {
        let delegate = Rc::new(Delegate::new(
            Rc::clone(&self.rendering_context),
            self.profile.clone(),
            self.wake.clone(),
            Rc::clone(&self.user_content),
            Rc::clone(&self.record_budget),
            Rc::clone(&self.download_budget),
        ));
        let child = request
            .builder(Rc::clone(&self.rendering_context))
            .delegate(Rc::clone(&delegate) as Rc<dyn WebViewDelegate>)
            .user_content_manager(Rc::clone(&self.user_content))
            .build();
        child.show();
        self.popups
            .borrow_mut()
            .push((child, parent.id(), delegate));
    }

    fn show_embedder_control(&self, _webview: WebView, embedder_control: EmbedderControl) {
        match embedder_control {
            EmbedderControl::FilePicker(mut picker) => {
                self.last_file_choosers.borrow_mut().push(json!({
                    "multiple": picker.allow_select_multiple(),
                }));
                let paths = self.file_paths.borrow().clone();
                self.wake.wake();
                if paths.is_empty() {
                    picker.dismiss();
                } else {
                    picker.select(&paths);
                    picker.submit();
                }
            }
            EmbedderControl::SimpleDialog(dialog) => {
                let kind = match &dialog {
                    SimpleDialog::Alert(_) => "alert",
                    SimpleDialog::Confirm(_) => "confirm",
                    SimpleDialog::Prompt(_) => "prompt",
                };
                let default_value = match &dialog {
                    SimpleDialog::Prompt(prompt_dialog) => prompt_dialog.current_value().to_owned(),
                    _ => String::new(),
                };
                let action = *self.dialog_action.borrow();
                let prompt = self.prompt_text.borrow().clone();
                self.last_dialogs.borrow_mut().push(json!({
                    "type": kind,
                    "message": dialog.message(),
                    "defaultValue": default_value,
                    "action": match action {
                        DialogAction::Accept => "accept",
                        DialogAction::Dismiss => "dismiss",
                    },
                }));
                match (action, dialog) {
                    (DialogAction::Accept, SimpleDialog::Prompt(mut prompt_dialog)) => {
                        if let Some(text) = prompt {
                            prompt_dialog.set_current_value(&text);
                        }
                        prompt_dialog.confirm();
                    }
                    (DialogAction::Accept, other) => other.confirm(),
                    (DialogAction::Dismiss, dialog) => dialog.dismiss(),
                }
            }
            other => drop(other),
        }
    }

    fn load_web_resource(&self, _webview: WebView, load: WebResourceLoad) {
        let url = load.request.url.to_string();
        let request_id = format!(
            "{}:{}",
            load.request.id.fetch_id, load.request.id.redirect_count
        );
        let mut headers: Vec<serde_json::Value> = load
            .request
            .headers
            .iter()
            .filter_map(|(name, value)| {
                value.to_str().ok().map(|value| {
                    json!({
                        "name": name.as_str(),
                        "value": value,
                    })
                })
            })
            .collect();
        for (name, value) in self.extra_headers.borrow().iter() {
            let extras = extra_request_headers(&[(name.clone(), value.clone())]);
            if extras.is_empty() {
                continue;
            }
            headers.retain(|entry| {
                entry
                    .get("name")
                    .and_then(|n| n.as_str())
                    .is_none_or(|n| !n.eq_ignore_ascii_case(name))
            });
            headers.push(json!({ "name": name, "value": value }));
        }
        // What a page made itself and keeps in memory; nothing goes out for it.
        // Most workers start from such an address. It holds the address of its
        // page, so a route for that page is none for it.
        let own_data = !load.request.is_for_main_frame && load.request.url.scheme() == "blob";
        let abort_match = !own_data
            && self
                .routes
                .borrow()
                .iter()
                .any(|rule| rule.action == "abort" && pattern_matches(&rule.pattern, &url));
        let policy = if own_data {
            UrlDecision::Allow
        } else {
            decide_url(self.profile.get(), &url)
        };
        let failure = match &policy {
            UrlDecision::Deny { reason } => Some(format!("policy_denied: {reason}")),
            UrlDecision::Allow if abort_match => Some("net::ERR_FAILED".to_owned()),
            UrlDecision::Allow => None,
        };
        let mut requests = self.requests.borrow_mut();
        if load.request.is_for_main_frame {
            let promoted = self.promoted_navigation_url.borrow().as_deref() == Some(url.as_str());
            if !load.request.is_redirect && !promoted {
                self.main_frame_navigation_epoch
                    .set(self.main_frame_navigation_epoch.get().wrapping_add(1));
            }
            if !load.request.is_redirect {
                // Also when a click or a script leads there, announced or not.
                self.observed_network.set(0);
                self.budget_exhausted.set(false);
            }
            if promoted {
                self.promoted_navigation_url.replace(None);
            }
            self.current_main_frame_request
                .replace(Some(request_id.clone()));
            if let Some(awaited) = self.awaited_document.borrow_mut().as_mut() {
                // A form sent before may be answered at the same address.
            if load.request.is_redirect || load.request.method == http::Method::GET {
                awaited.request(load.request.is_redirect, &load.request.url);
            }
            }
            self.navigation_failure.replace(None);
            if NavTrace::enabled() {
                eprintln!(
                    "web-runtime: nav-event phase=request request_id={request_id} redirect={} promoted={promoted} epoch={} url={url}",
                    load.request.is_redirect,
                    self.main_frame_navigation_epoch.get()
                );
            }
        }
        // What scripts fetch has no destination.
        let kind = format!("{:?}", load.request.destination).to_ascii_lowercase();
        let by_script = !load.request.is_for_main_frame && matches!(kind.as_str(), "none" | "");
        requests.push(json!({
            "requestId": request_id,
            "url": url,
            "method": load.request.method.to_string(),
            "main_frame": load.request.is_for_main_frame,
            "redirect": load.request.is_redirect,
            "by_script": by_script,
            "headers": headers,
            "failure": failure.as_ref().map(|error_text| json!({ "errorText": error_text })),
        }));
        self.dropped_requests.set(requests.dropped());
        drop(requests);
        self.wake.wake();
        if let UrlDecision::Deny { reason } = policy {
            if load.request.is_for_main_frame {
                *self.denied_navigation.borrow_mut() = Some(reason.to_owned());
                self.record_main_frame_failure(&request_id, &url, reason, "policy_denied");
            }
            let denied_url = load.request.url.clone();
            load.intercept(WebResourceResponse::new(denied_url))
                .cancel();
            return;
        }
        let matched = self
            .routes
            .borrow()
            .iter()
            .find(|rule| !own_data && pattern_matches(&rule.pattern, &url))
            .map(|rule| {
                (
                    rule.action.clone(),
                    rule.body.clone(),
                    rule.status,
                    rule.content_type.clone(),
                    rule.continue_headers.clone(),
                )
            });
        if crate::text_mode::cancel_subresource(
            load.request.is_for_main_frame,
            self.text_only.get(),
            self.budget_exhausted.get(),
            &kind,
            load.request.url.host_str().unwrap_or(""),
        ) {
            let request_url = load.request.url.clone();
            load.intercept(WebResourceResponse::new(request_url))
                .cancel();
            return;
        }
        if load.request.is_for_main_frame || by_script {
            let fetch = load.request.id.fetch_id.to_string();
            let mut awaited = self.awaited_answers.borrow_mut();
            let since = awaited
                .iter()
                .position(|(known, _)| *known == fetch)
                .map_or_else(Instant::now, |at| awaited.swap_remove(at).1);
            awaited.push((fetch, since));
        }
        let Some((action, body, status, content_type, continue_headers)) = matched else {
            let extras = extra_request_headers(&self.extra_headers.borrow());
            load.continue_with_download_budget(extras, Arc::clone(&self.download_budget.borrow()));
            return;
        };
        let request_url = load.request.url.clone();
        match action.as_str() {
            "abort" => {
                self.mark_request_failure(&request_id, "net::ERR_FAILED");
                if load.request.is_for_main_frame {
                    *self.denied_navigation.borrow_mut() = Some("net::ERR_FAILED".to_owned());
                    self.record_main_frame_failure(
                        &request_id,
                        &url,
                        "net::ERR_FAILED",
                        "route_aborted",
                    );
                }
                load.intercept(WebResourceResponse::new(request_url))
                    .cancel();
            }
            "fulfill" => {
                let status_code =
                    http::StatusCode::from_u16(status).unwrap_or(http::StatusCode::OK);
                let mut header_map = http::HeaderMap::new();
                if let Ok(value) = http::HeaderValue::from_str(&content_type) {
                    header_map.insert(http::header::CONTENT_TYPE, value);
                }
                let mut intercepted = load.intercept(
                    WebResourceResponse::new(request_url.clone())
                        .status_code(status_code)
                        .headers(header_map),
                );
                if !body.is_empty() {
                    intercepted.send_body_data(body.clone());
                }
                intercepted.finish();
                let status_text = status_code.canonical_reason().unwrap_or("").to_owned();
                let body_b64 = base64_encode(&body);
                let mut responses = self.last_responses.borrow_mut();
                responses.push(json!({
                    "requestId": request_id,
                    "url": request_url.to_string(),
                    "status": status,
                    "statusText": status_text,
                    "ok": status < 400,
                    "bodyBase64": body_b64,
                    "byteLength": body.len(),
                    "headers": {
                        "content-type": content_type,
                    },
                }));
                self.dropped_responses.set(responses.dropped());
                drop(responses);
                self.wake.wake();
                let lower = content_type.to_ascii_lowercase();
                let is_download = lower.contains("octet-stream") || lower.contains("attachment");
                if is_download {
                    let suggested = request_url
                        .path_segments()
                        .and_then(|segments| segments.last())
                        .filter(|name| !name.is_empty())
                        .unwrap_or("download")
                        .to_owned();
                    self.downloads.borrow_mut().push(json!({
                        "requestId": request_id,
                        "url": request_url.to_string(),
                        "byteLength": body.len(),
                        "bodyBase64": body_b64,
                        "suggestedFilename": suggested,
                        "contentType": content_type,
                    }));
                    self.wake.wake();
                }
            }
            "continue" => {
                let mut merged = self.extra_headers.borrow().clone();
                merged.extend(continue_headers);
                let extras = extra_request_headers(&merged);
                load.continue_with_download_budget(extras, Arc::clone(&self.download_budget.borrow()));
            }
            _ => {}
        }
    }
    fn web_resource_response_completed(
        &self,
        _webview: WebView,
        response: WebResourceResponseCompleted,
    ) {
        let request_id = format!("{}:{}", response.id.fetch_id, response.id.redirect_count);
        let fetch = response.id.fetch_id.to_string();
        self.awaited_answers
            .borrow_mut()
            .retain(|(known, _)| *known != fetch);
        if NavTrace::enabled() {
            eprintln!(
                "web-runtime: nav-event phase=response-completed request_id={request_id} failure={:?} epoch={} url={}",
                response.failure,
                self.main_frame_navigation_epoch.get(),
                response.url
            );
        }
        let headers: serde_json::Map<String, serde_json::Value> = response
            .headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.as_str().to_owned(), json!(value)))
            })
            .collect();
        let mut row = json!({
            "requestId": request_id,
            "url": response.url.to_string(),
            "statusText": String::from_utf8_lossy(&response.status_message),
            "bodyBytes": response.body_bytes,
            "byteLength": response.body_bytes,
            "fromCache": response.from_cache,
            "headers": headers,
        });
        if let Some(download) = response.download.as_ref() {
            if !self.download_files.borrow().contains_key(&request_id) {
                let disposition = response.headers.get(http::header::CONTENT_DISPOSITION)
                    .and_then(|value| value.to_str().ok()).unwrap_or("");
                let filename = disposition.split(';').skip(1).find_map(|part| {
                    let (key, value) = part.trim().split_once('=')?;
                    key.trim().eq_ignore_ascii_case("filename").then(|| value.trim().trim_matches('"'))
                }).filter(|name| !name.is_empty()).or_else(|| response.url.path_segments()
                    .and_then(|mut parts| parts.next_back()).filter(|name| !name.is_empty()))
                    .unwrap_or("download");
                let before = self.downloads.borrow().len();
                self.downloads.borrow_mut().push(json!({
                    "requestId": request_id,
                    "url": response.url.to_string(),
                    "byteLength": response.body_bytes,
                    "suggestedFilename": filename,
                    "path": download.path.as_ref().map(|path| path.to_string_lossy().into_owned()),
                    "failure": download.failure,
                }));
                if self.downloads.borrow().len() > before {
                    self.download_files.borrow_mut().insert(request_id.clone(), Arc::clone(download));
                }
            }
        }
        if let Some(status) = response.status_code {
            row["status"] = json!(status);
            row["ok"] = json!((200..400).contains(&status));
            if status == 204
                && self.current_main_frame_request.borrow().as_deref() == Some(request_id.as_str())
            {
                self.record_main_frame_failure(
                    &request_id,
                    response.url.as_str(),
                    "HTTP 204 No Content cannot create a document",
                    "no_document",
                );
            }
        }
        if let Some(failure) = response.failure {
            row["failure"] = json!({ "errorText": failure.clone() });
            self.record_main_frame_failure(
                &request_id,
                response.url.as_str(),
                &failure,
                "transport",
            );
        }
        let mut responses = self.last_responses.borrow_mut();
        if responses.iter().any(|existing| {
            existing.get("requestId").and_then(|id| id.as_str()) == Some(request_id.as_str())
        }) {
            responses.update_last(&request_id, |existing| {
                merge_terminal_response(existing, row)
            });
        } else {
            responses.push(row);
        }
        self.dropped_responses.set(responses.dropped());
        let total = self.observed_network.get().saturating_add(response.body_bytes as u64);
        self.observed_network.set(total);
        if total > self.network_budget.get() {
            self.budget_exhausted.set(true);
        }
        self.wake.wake();
    }
}

fn release_navigation_caches(delegate: &Delegate) {
    // Request and response logs stay. web.network reads every navigation in
    // the session; clearing them left only the last document. The budget
    // counters reset so the next page can load its own side resources.
    delegate.observed_network.set(0);
    delegate.budget_exhausted.set(false);
    // glibc keeps freed arenas. Without this the content process grows across
    // navigations even after the previous document is gone.
    #[cfg(target_os = "linux")]
    {
        // SAFETY: malloc_trim only returns already-freed glibc arenas to the
        // OS. No Rust allocation is borrowed across the call.
        unsafe { libc::malloc_trim(0) };
    }
}

fn network_retention_metadata(retained: usize, dropped: u64) -> serde_json::Value {
    json!({
        "limit": MAX_NETWORK_RECORDS_PER_PAGE,
        "retained": retained,
        "dropped": dropped,
        "complete": dropped == 0,
    })
}

fn response_information_score(response: &serde_json::Value) -> usize {
    let failure = response
        .get("failure")
        .is_some_and(|value| !value.is_null()) as usize
        * 1_000;
    let status = response
        .get("status")
        .and_then(|value| value.as_u64())
        .is_some() as usize
        * 100;
    let headers = response
        .get("headers")
        .and_then(|value| value.as_object())
        .map_or(0, |value| value.len() * 10);
    let body = response
        .get("bodyBytes")
        .and_then(|value| value.as_u64())
        .is_some() as usize
        * 10;
    failure + status + headers + body
}

fn merge_terminal_response(existing: &mut serde_json::Value, incoming: serde_json::Value) {
    let existing_key = (response_information_score(existing), existing.to_string());
    let incoming_key = (response_information_score(&incoming), incoming.to_string());
    let (mut richer, other) = if incoming_key > existing_key {
        (incoming, existing.clone())
    } else {
        (existing.clone(), incoming)
    };
    let Some(richer_object) = richer.as_object_mut() else {
        return;
    };
    let Some(other_object) = other.as_object() else {
        return;
    };
    for (key, value) in other_object {
        let missing = richer_object.get(key).is_none_or(|current| {
            current.is_null()
                || current.as_str().is_some_and(str::is_empty)
                || current.as_object().is_some_and(serde_json::Map::is_empty)
        });
        if missing {
            richer_object.insert(key.clone(), value.clone());
        }
    }
    for key in ["bodyBytes", "byteLength"] {
        if let Some(maximum) = [richer_object.get(key), other_object.get(key)]
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_u64)
            .max()
        {
            richer_object.insert(key.to_owned(), json!(maximum));
        }
    }
    *existing = richer;
}

fn extra_request_headers(extras: &[(String, String)]) -> http::HeaderMap {
    let mut headers = http::HeaderMap::new();
    for (name, value) in extras {
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "host"
                | "content-length"
                | "transfer-encoding"
                | "content-encoding"
                | "connection"
                | "proxy-connection"
                | "proxy-authorization"
                | "keep-alive"
                | "te"
                | "trailer"
                | "upgrade"
        ) {
            continue;
        }
        let Ok(name) = http::HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let Ok(value) = http::HeaderValue::from_str(value) else {
            continue;
        };
        headers.insert(name, value);
    }
    headers
}

fn pattern_matches(pattern: &str, url: &str) -> bool {
    if pattern == "**/*" || pattern == "*" {
        return true;
    }
    if let Some(rest) = pattern.strip_prefix("**/") {
        return url.contains(rest.trim_end_matches('*'));
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        return url.starts_with(prefix);
    }
    url == pattern || url.contains(pattern)
}

enum ObjectLife {
    Live {
        generation: u64,
        parent: Option<String>,
    },
    Disposed {
        generation: u64,
    },
}

impl ObjectLife {
    fn disposed(generation: u64) -> Self {
        Self::Disposed { generation }
    }
}

enum PageSlot {
    Live {
        pair: (WebView, Rc<Delegate>),
        bundle: Option<Rc<EngineBundle>>,
        generation: u64,
        context_id: Option<String>,
        browser_id: Option<String>,
    },
    Disposed {
        generation: u64,
    },
}

impl PageSlot {
    fn live(
        webview: WebView,
        delegate: Rc<Delegate>,
        bundle: Option<Rc<EngineBundle>>,
        context_id: Option<String>,
        browser_id: Option<String>,
    ) -> Self {
        Self::Live {
            pair: (webview, delegate),
            bundle,
            generation: 1,
            context_id,
            browser_id,
        }
    }
}

struct EngineBundle {
    servo: Servo,
    rendering_context: Rc<dyn RenderingContext>,
    profile: SharedProfile,
    wake: WakeFlag,
    user_content: Rc<UserContentManager>,
    record_budget: Rc<RecordBudget>,
    download_budget: Rc<RefCell<Arc<servo::DownloadBudget>>>,
    _proxy: PolicyProxy,
}

fn object_disposed(kind: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("object_disposed: {kind} has been closed"),
    )
}

fn reject_generation(kind: &str, stored: u64, wanted: Option<u64>, live: bool) -> io::Result<()> {
    if wanted.is_some_and(|value| value != stored) || !live {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("object_disposed: {kind} has been closed (generation {stored})"),
        ));
    }
    Ok(())
}

fn alloc_pump_token(nonce: &Cell<u64>) -> String {
    let n = nonce.get();
    nonce.set(n.wrapping_add(1));
    format!("__greppyPump{n}")
}

fn track_pump_token(pending: &RefCell<Vec<String>>, nonce: &Cell<u64>) -> String {
    let token = alloc_pump_token(nonce);
    pending.borrow_mut().push(token.clone());
    token
}

#[allow(dead_code)]
fn reclaim_tracked_token(pending: &RefCell<Vec<String>>, token: &str) {
    pending.borrow_mut().retain(|name| name != token);
}

fn reclaim_all_tracked_tokens(pending: &RefCell<Vec<String>>) {
    pending.borrow_mut().clear();
}

enum WaitOutcome {
    Ok(JSValue),
    Timeout,
    Error(String),
}

fn wait_for_function_waiter_script(
    source: &str,
    token: &str,
    timeout_ms: u128,
    frame_index: Option<u64>,
    strict_boolean: bool,
) -> io::Result<String> {
    let source_js = serde_json::to_string(source).map_err(io::Error::other)?;
    let token_js = serde_json::to_string(token).map_err(io::Error::other)?;
    let mut waiter = String::from("(function(source, token, timeoutMs, strictBoolean) { ");
    waiter.push_str(WAIT_FOR_FUNCTION_RUNTIME);
    waiter.push_str("\nreturn greppyWaitForFunction(source, token, timeoutMs, strictBoolean); })(");
    waiter.push_str(&source_js);
    waiter.push_str(", ");
    waiter.push_str(&token_js);
    waiter.push_str(", ");
    waiter.push_str(&timeout_ms.to_string());
    waiter.push_str(if strict_boolean { ", true" } else { ", false" });
    waiter.push_str(")");
    if let Some(index) = frame_index {
        let waiter_js = serde_json::to_string(&waiter).map_err(io::Error::other)?;
        let mut wrapped = String::from(
            "(function(index, waiter) { var frame = document.querySelectorAll('iframe')[index]; if (!frame) throw new Error('no frame'); return frame.contentWindow.eval(waiter); })(",
        );
        wrapped.push_str(&index.to_string());
        wrapped.push_str(", ");
        wrapped.push_str(&waiter_js);
        wrapped.push_str(")");
        Ok(wrapped)
    } else {
        Ok(waiter)
    }
}

struct ContentEngine {
    servo: Servo,
    rendering_context: Rc<dyn RenderingContext>,
    pages: HashMap<String, PageSlot>,
    browsers: HashMap<String, ObjectLife>,
    contexts: HashMap<String, ObjectLife>,
    context_bundles: HashMap<String, Rc<EngineBundle>>,
    retired_network_bytes: u64,
    session_contexts: HashMap<String, String>,
    next_id: u64,
    record_memory_limit: usize,
    download_budget: Arc<servo::DownloadBudget>,
    download_budgets: servo::DownloadBudgets,
    pump_nonce: Cell<u64>,
    pump_pending: RefCell<Vec<String>>,
    renderer_error: RefCell<Option<String>>,
    parent_alive: Arc<AtomicBool>,
    wake: WakeFlag,
    profile: SharedProfile,
    /// Carries the Web API shims. Shared by every page, so a shim reaches
    /// frames and popups too, not just the tab the agent drove.
    user_content: Rc<UserContentManager>,
    transfer_capability: String,
    transfer_root: PathBuf,
    _proxy: PolicyProxy,
}

impl Drop for ContentEngine {
    fn drop(&mut self) {
        // Additional Servo instances borrow the process-global JS engine and
        // embedder namespace owned by `self.servo`; drop every dependent page
        // and bundle before Rust reaches the owner's field drop.
        self.pages.clear();
        self.context_bundles.clear();
    }
}

fn authorize_text_transfer(
    path: &Path,
    supplied_capability: &str,
    expected_capability: &str,
    transfer_root: &Path,
) -> io::Result<()> {
    let same_length = supplied_capability.len() == expected_capability.len();
    let difference = supplied_capability
        .bytes()
        .zip(expected_capability.bytes())
        .fold(0_u8, |difference, (left, right)| {
            difference | (left ^ right)
        });
    if !same_length || difference != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "page.textToFile requires daemon authorization",
        ));
    }
    let valid_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit()));
    if path.parent() != Some(transfer_root) || !valid_name {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "page.textToFile destination is not daemon-owned",
        ));
    }
    Ok(())
}

fn create_rendering_context(size: PhysicalSize<u32>) -> io::Result<Rc<dyn RenderingContext>> {
    if crate::rendering_backend::uses_builtin() {
        return Ok(Rc::new(
            crate::software_rendering::BuiltinRenderingContext::new(size),
        ));
    }
    let libwayland_available = crate::rendering_backend::libwayland_client_available();
    let wayland_display_set =
        std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty());
    crate::rendering_backend::open_rendering_backend(
        libwayland_available,
        wayland_display_set,
        || SoftwareRenderingContext::new(size).map_err(|error| format!("{error:?}")),
    )
    .map(|context| Rc::new(context) as Rc<dyn RenderingContext>)
    .map_err(|error| io::Error::other(error.to_string()))
}

impl ContentEngine {
    fn new(parent_alive: Arc<AtomicBool>, transfer_capability: String) -> io::Result<Self> {
        trace_startup("renderer-create");
        let rendering_context = create_rendering_context(PhysicalSize {
            width: 1280,
            height: 720,
        })?;
        trace_startup("renderer-make-current");
        rendering_context.make_current().map_err(|error| {
            io::Error::other(format!("renderer make_current failed: {error:?}"))
        })?;

        let profile = SharedProfile::new(NetworkProfile::Research);
        trace_startup("policy-proxy-spawn");
        let proxy = PolicyProxy::spawn(profile.clone())?;
        let preferences = engine_preferences(&proxy.uri());
        let wake = WakeFlag::new();
        let mut opts = Opts::default();
        if let Some(path) = std::env::var_os(CONTENT_CONFIG_DIR_ENV) {
            let path = PathBuf::from(path);
            std::fs::create_dir_all(&path)?;
            opts.config_dir = Some(path);
        }
        trace_startup("servo-build");
        let servo = ServoBuilder::default()
            .opts(opts)
            .preferences(preferences)
            .event_loop_waker(Box::new(wake.clone()))
            .build();
        trace_startup("user-content-init");
        let user_content = Rc::new(UserContentManager::new(&servo));
        user_content.add_script(Rc::new(UserScript::new(shim_source().to_owned(), None)));
        Ok(Self {
            servo,
            rendering_context,
            pages: HashMap::new(),
            browsers: HashMap::new(),
            contexts: HashMap::new(),
            context_bundles: HashMap::new(),
            retired_network_bytes: 0,
            session_contexts: HashMap::new(),
            next_id: 1,
            record_memory_limit: crate::limits::SessionLimits::default()
                .content_rss_bytes
                .try_into()
                .unwrap_or(usize::MAX),
            download_budget: Arc::new(servo::DownloadBudget::new(
                crate::limits::SessionLimits::default().max_download_bytes)),
            download_budgets: servo::DownloadBudgets::default(),
            pump_nonce: Cell::new(1),
            pump_pending: RefCell::new(Vec::new()),
            renderer_error: RefCell::new(None),
            parent_alive,
            wake,
            profile,
            user_content,
            transfer_capability,
            transfer_root: std::env::temp_dir().join("transfers"),
            _proxy: proxy,
        })
    }

    fn parent_dead(&self) -> bool {
        !self.parent_alive.load(Ordering::Relaxed)
    }

    fn parent_gone() -> io::Error {
        io::Error::new(
            io::ErrorKind::BrokenPipe,
            "supervisor closed content worker stdin",
        )
    }

    fn alloc_id(&mut self, prefix: &str) -> String {
        let id = format!("{prefix}-{}-{}", std::process::id(), self.next_id);
        self.next_id += 1;
        id
    }

    fn build_bundle(&self, storage_key: &str) -> io::Result<Rc<EngineBundle>> {
        let rendering_context = create_rendering_context(PhysicalSize {
            width: 1280,
            height: 720,
        })?;
        rendering_context.make_current().map_err(|error| {
            io::Error::other(format!("renderer make_current failed: {error:?}"))
        })?;
        let profile = SharedProfile::new(self.profile.get());
        let proxy = PolicyProxy::spawn(profile.clone())?;
        let preferences = engine_preferences(&proxy.uri());
        let wake = WakeFlag::new();
        let mut opts = Opts::default();
        let persistent_name = storage_key.strip_prefix("persistent-");
        if persistent_name.is_some_and(|name| {
            name.is_empty()
                || name.len() > 64
                || !name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid persistent profile storage key",
            ));
        }
        let config_root = persistent_name
            .and_then(|_| std::env::var_os(PERSISTENT_PROFILE_ROOT_ENV))
            .or_else(|| std::env::var_os(CONTENT_CONFIG_DIR_ENV));
        if let Some(path) = config_root {
            let path = match persistent_name {
                Some(name) => PathBuf::from(path).join(name).join("browser"),
                None => PathBuf::from(path).join(storage_key),
            };
            std::fs::create_dir_all(&path)?;
            opts.config_dir = Some(path);
        }
        // `self.servo` owns Servo's process-global SpiderMonkey setup and the
        // embedder thread's pipeline namespace for the lifetime of this engine.
        let servo = unsafe {
            ServoBuilder::default()
                .opts(opts)
                .preferences(preferences)
                .event_loop_waker(Box::new(wake.clone()))
                .build_with_shared_process_state()
        };
        let user_content = Rc::new(UserContentManager::new(&servo));
        user_content.add_script(Rc::new(UserScript::new(shim_source().to_owned(), None)));
        Ok(Rc::new(EngineBundle {
            servo,
            rendering_context,
            profile,
            wake,
            user_content,
            record_budget: Rc::new(RecordBudget::new(self.record_memory_limit)),
            download_budget: Rc::new(RefCell::new(Arc::clone(&self.download_budget))),
            _proxy: proxy,
        }))
    }

    fn spin_all_event_loops(&self) {
        if let Err(error) = self.rendering_context.make_current() {
            self.renderer_error
                .borrow_mut()
                .get_or_insert_with(|| format!("root renderer make_current failed: {error:?}"));
            return;
        }
        self.servo.spin_event_loop();
        for bundle in self.context_bundles.values() {
            if let Err(error) = bundle.rendering_context.make_current() {
                self.renderer_error.borrow_mut().get_or_insert_with(|| {
                    format!("context renderer make_current failed: {error:?}")
                });
                return;
            }
            bundle.servo.spin_event_loop();
        }
    }

    fn wake_for_webview(&self, webview: &WebView) -> WakeFlag {
        self.pages
            .values()
            .find_map(|slot| match slot {
                PageSlot::Live {
                    pair: (candidate, _),
                    bundle: Some(bundle),
                    ..
                } if candidate == webview => Some(bundle.wake.clone()),
                _ => None,
            })
            .unwrap_or_else(|| self.wake.clone())
    }

    fn profile_for_page(&self, page_id: &str) -> io::Result<NetworkProfile> {
        match self.pages.get(page_id) {
            Some(PageSlot::Live {
                bundle: Some(bundle),
                ..
            }) => Ok(bundle.profile.get()),
            Some(PageSlot::Live { .. }) => Ok(self.profile.get()),
            Some(PageSlot::Disposed { generation }) => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("object_disposed: Page has been closed (generation {generation})"),
            )),
            None => Err(object_disposed("Page")),
        }
    }

    fn network_bytes_for(&self, params: &serde_json::Value) -> u64 {
        if let Some(page) = params.get("page").and_then(|value| value.as_str()) {
            return match self.pages.get(page) {
                Some(PageSlot::Live {
                    bundle: Some(bundle),
                    ..
                }) => bundle._proxy.bytes_transferred(),
                Some(PageSlot::Live { .. }) => self._proxy.bytes_transferred(),
                _ => 0,
            };
        }
        if let Some(session) = params.get("session").and_then(|value| value.as_str()) {
            if let Some(bundle) = self
                .session_contexts
                .get(session)
                .and_then(|context| self.context_bundles.get(context))
            {
                return bundle._proxy.bytes_transferred();
            }
            return 0;
        }
        // Controller scripts can create several explicit contexts without a
        // daemon-owned page. Their calls are serialized, so the before/after
        // delta intentionally covers every context participating in that run.
        self.context_bundles
            .values()
            .map(|bundle| bundle._proxy.bytes_transferred())
            .sum::<u64>()
            .saturating_add(self.retired_network_bytes)
            .saturating_add(self._proxy.bytes_transferred())
    }

    fn retire_bundle(&mut self, context_id: &str) {
        if let Some(bundle) = self.context_bundles.remove(context_id) {
            self.retired_network_bytes = self
                .retired_network_bytes
                .saturating_add(bundle._proxy.bytes_transferred());
        }
    }

    fn spin_until_on(
        &self,
        wake: &WakeFlag,
        timeout: Duration,
        mut predicate: impl FnMut() -> bool,
    ) -> io::Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.parent_dead() {
                return Err(Self::parent_gone());
            }
            if predicate() {
                return Ok(true);
            }
            // Load-status and WebResourceRequested are event-loop messages.
            // Continue-with-headers waits on that same loop; a missed waker
            // must not sit on the Condvar until ACTION_TIMEOUT with status=Started.
            self.spin_all_event_loops();
            if predicate() {
                return Ok(true);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            match poll_wake_step(
                wake,
                &mut predicate,
                remaining.min(Duration::from_millis(10)),
            ) {
                WakePoll::Ready => return Ok(true),
                WakePoll::TimedOut => {
                    if Instant::now() >= deadline {
                        return Ok(false);
                    }
                }
                WakePoll::NeedSpin { .. } => {
                    self.spin_all_event_loops();
                }
            }
        }
    }

    /// Lets the page finish what the last action started: the list that a
    /// choice reloads, the document that a script asks for. `start` is how long
    /// a first request may take to appear, `limit` ends the wait in any case.
    /// `busy` is how long a page may go on computing without asking for anything:
    /// on one core, scripts need a while to show what they have fetched.
    fn settle(
        &self,
        page_id: &str,
        start: Duration,
        limit: Duration,
        mut busy: Duration,
    ) -> io::Result<()> {
        let (webview, delegate) = self.page(page_id)?.clone();
        let wake = self.wake_for_webview(&webview);
        let began = Instant::now();
        let waits = || {
            let acted = delegate.acted.get();
            delegate.awaited_answers.borrow().iter().any(|(_, since)| {
                *since >= acted && since.elapsed() < LONGEST_ANSWER
            })
        };
        let left = || limit.saturating_sub(began.elapsed());
        self.spin_until_on(&wake, start.min(limit), waits)?;
        loop {
            if !waits() {
                let (looked, used) = (Instant::now(), own_cpu_time());
                let look = Duration::from_millis(40).min(busy).min(left());
                self.spin_until_on(&wake, look, waits)?;
                busy = busy.saturating_sub(looked.elapsed());
                let computed = own_cpu_time().saturating_sub(used) > looked.elapsed() / 4;
                if !waits() {
                    if computed && !busy.is_zero() && !left().is_zero() {
                        continue;
                    }
                    break;
                }
            }
            if left().is_zero() {
                break;
            }
            self.spin_until_on(&wake, left(), || !waits())?;
            if webview.load_status() != LoadStatus::Complete {
                self.spin_until_on(&wake, left(), || {
                    webview.load_status() == LoadStatus::Complete
                })?;
            }
            // The answer still has to reach the script that asked, and that
            // script may ask again.
            let _ = self.evaluate_until(
                webview.clone(),
                "new Promise(done => setTimeout(done, 0)).then(() => 1)",
                left().min(Duration::from_millis(250)),
            );
            self.spin_until_on(&wake, Duration::from_millis(20).min(left()), waits)?;
        }
        Ok(())
    }

    /// How far a navigation must get before `goto` returns.
    ///
    /// Playwright lets the caller choose. Servo's HeadParsed signal is only a
    /// parsing progress marker, while Complete is the full-load boundary; the
    /// document-start lifecycle receipt supplies DOMContentLoaded between them.
    fn load_committed_for(
        &self,
        webview: &WebView,
        last_js: &mut Instant,
        until: WaitUntil,
    ) -> bool {
        match (webview.load_status(), until) {
            (LoadStatus::Complete, _) => true,
            // HeadParsed is earlier than DOMContentLoaded. In particular,
            // readyState `interactive` is also too early while deferred
            // scripts are still pending, so use the document-start listener
            // installed by the user-content bundle as the lifecycle receipt.
            (LoadStatus::HeadParsed, WaitUntil::DomContentLoaded)
                if last_js.elapsed() >= Duration::from_millis(25) =>
            {
                *last_js = Instant::now();
                match self.evaluate_until(
                    webview.clone(),
                    "globalThis.__greppyDOMContentLoaded === true",
                    Duration::from_millis(150),
                ) {
                    Ok(JSValue::Boolean(loaded)) => loaded,
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn spin_until_loaded(
        &self,
        webview: &WebView,
        timeout: Duration,
        url_settled: impl FnMut() -> bool,
    ) -> io::Result<bool> {
        self.spin_until_loaded_until(webview, timeout, WaitUntil::Load, || false, url_settled)
    }

    fn spin_until_loaded_until(
        &self,
        webview: &WebView,
        timeout: Duration,
        until: WaitUntil,
        mut terminal_failure: impl FnMut() -> bool,
        mut url_settled: impl FnMut() -> bool,
    ) -> io::Result<bool> {
        let deadline = Instant::now() + timeout;
        let wake = self.wake_for_webview(webview);
        let mut last_js = Instant::now() - Duration::from_millis(200);
        let mut trace = NavTrace::begin();
        loop {
            if self.parent_dead() {
                return Err(Self::parent_gone());
            }
            if terminal_failure() {
                trace.finish(webview);
                return Ok(true);
            }
            trace.note(webview, &mut url_settled);
            if url_settled() && self.load_committed_for(webview, &mut last_js, until) {
                trace.finish(webview);
                return Ok(true);
            }
            self.spin_all_event_loops();
            if terminal_failure() {
                trace.finish(webview);
                return Ok(true);
            }
            trace.note(webview, &mut url_settled);
            if url_settled() && self.load_committed_for(webview, &mut last_js, until) {
                trace.finish(webview);
                return Ok(true);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                trace.timeout(webview);
                return Ok(false);
            }
            match poll_wake_step(
                &wake,
                &mut || false,
                remaining.min(Duration::from_millis(10)),
            ) {
                WakePoll::Ready | WakePoll::TimedOut => {
                    if Instant::now() >= deadline {
                        trace.timeout(webview);
                        return Ok(false);
                    }
                }
                WakePoll::NeedSpin { .. } => {
                    self.spin_all_event_loops();
                }
            }
        }
    }

    fn next_pump_token(&self) -> String {
        track_pump_token(&self.pump_pending, &self.pump_nonce)
    }

    fn live_webviews(&self) -> Vec<WebView> {
        self.pages
            .values()
            .filter_map(|slot| match slot {
                PageSlot::Live { pair, .. } => Some(pair.0.clone()),
                PageSlot::Disposed { .. } => None,
            })
            .collect()
    }

    fn sweep_pump_namespace(&self, webview: &WebView) -> bool {
        let script = r#"(function() {
          var names = Object.getOwnPropertyNames(window);
          var floor = Number(window.__greppyInternalPumpFloor) || 0;
          for (var i = 0; i < names.length; i++) {
            var k = names[i];
            if (k.indexOf('__greppyPump') === 0) {
              var generation = Number(k.slice('__greppyPump'.length));
              if (Number.isFinite(generation)) floor = Math.max(floor, generation);
              try { delete window[k]; } catch (_err) {}
            }
          }
          window.__greppyInternalPumpFloor = floor;
          var left = 0;
          names = Object.getOwnPropertyNames(window);
          for (var j = 0; j < names.length; j++) {
            if (names[j].indexOf('__greppyPump') === 0) left++;
          }
          return left;
        })()"#;
        matches!(
            self.evaluate_until(webview.clone(), script, Duration::from_millis(80)),
            Ok(JSValue::Number(value)) if value == 0.0
        )
    }

    fn reclaim_pump_tokens(&self) {
        if self.pump_pending.borrow().is_empty() {
            return;
        }
        let views = self.live_webviews();
        if views.is_empty() {
            reclaim_all_tracked_tokens(&self.pump_pending);
            return;
        }
        let mut all_clear = true;
        for webview in views {
            if !self.sweep_pump_namespace(&webview) {
                all_clear = false;
            }
        }
        if all_clear {
            reclaim_all_tracked_tokens(&self.pump_pending);
        }
    }

    fn settle_pump_tokens(&self, webview: &WebView) {
        // Each confirmed per-token cleanup advances the floor and removes its
        // ledger entry. Avoid another JS roundtrip and two whole-window walks
        // when nothing remains; unconfirmed cleanup still requires the sweep.
        if self.pump_pending.borrow().is_empty() {
            return;
        }
        if self.sweep_pump_namespace(webview) {
            reclaim_all_tracked_tokens(&self.pump_pending);
        }
    }

    fn settle_pump_token(&self, webview: &WebView, token: &str) {
        let generation = token
            .strip_prefix("__greppyPump")
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(u64::MAX);
        let script = format!(
            "(function() {{ var floor = Number(window.__greppyInternalPumpFloor) || 0; window.__greppyInternalPumpFloor = Math.max(floor, {generation}); try {{ delete window['{token}']; }} catch (_err) {{}} return !Object.prototype.hasOwnProperty.call(window, '{token}'); }})()"
        );
        if matches!(
            self.evaluate_until(webview.clone(), &script, Duration::from_millis(200)),
            Ok(JSValue::Boolean(true))
        ) {
            reclaim_tracked_token(&self.pump_pending, token);
        }
    }

    /// The page as it is now, after renderings were left out.
    fn catch_up_with_frames(&self, params: &serde_json::Value) {
        let page = params.get("page").and_then(|value| value.as_str());
        let Some((webview, _)) = page.and_then(|page| self.page(page).ok()) else {
            return;
        };
        let deadline = Instant::now() + Duration::from_millis(500);
        self.pump_servo(webview, Duration::from_millis(60), deadline);
    }

    fn pump_servo(&self, webview: &WebView, min: Duration, deadline: Instant) -> bool {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < Duration::from_millis(4) {
            return false;
        }
        let wait = min.min(remaining);
        let ms = wait.as_millis().max(1);
        self.pump_servo_with_token(webview, &self.next_pump_token(), ms, wait, deadline)
    }

    fn pump_servo_with_token(
        &self,
        webview: &WebView,
        token: &str,
        ms: u128,
        wait: Duration,
        deadline: Instant,
    ) -> bool {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let generation = token
            .strip_prefix("__greppyPump")
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(u64::MAX);
        let schedule = format!(
            "(function() {{ var floor = Number(window.__greppyInternalPumpFloor) || 0; if (floor >= {generation}) {{ delete window['{token}']; return 0; }} window['{token}'] = 0; setTimeout(function() {{ var currentFloor = Number(window.__greppyInternalPumpFloor) || 0; if (currentFloor >= {generation}) {{ delete window['{token}']; }} else {{ window['{token}'] = 1; }} }}, {ms}); return 0; }})()"
        );
        let schedule_budget = remaining.min(Duration::from_millis(200));
        if self
            .evaluate_until(webview.clone(), &schedule, schedule_budget)
            .is_err()
        {
            self.settle_pump_token(webview, token);
            return false;
        }
        let poll = format!("window['{token}']");
        let min_until = Instant::now() + wait;
        let mut next_poll = min_until;
        let mut completed = false;
        while Instant::now() < deadline {
            if self.parent_dead() {
                break;
            }
            webview.paint();
            self.spin_all_event_loops();
            if Instant::now() >= next_poll {
                let poll_budget = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(80));
                if poll_budget.is_zero() {
                    break;
                }
                match self.evaluate_until(webview.clone(), &poll, poll_budget) {
                    Ok(JSValue::Number(value)) if value >= 1.0 => {
                        completed = true;
                        break;
                    }
                    Err(_) => break,
                    _ => {}
                }
                next_poll = Instant::now() + Duration::from_millis(8);
            }
            thread::sleep(Duration::from_millis(2));
        }
        self.settle_pump_token(webview, token);
        completed
    }

    fn page(&self, page_id: &str) -> io::Result<&(WebView, Rc<Delegate>)> {
        match self.pages.get(page_id) {
            Some(PageSlot::Live { pair, .. }) => Ok(pair),
            Some(PageSlot::Disposed { generation }) => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("object_disposed: Page has been closed (generation {generation})"),
            )),
            None => Err(object_disposed("Page")),
        }
    }

    fn dispose_page(&mut self, page_id: &str) {
        if let Some(PageSlot::Live { generation, .. }) = self.pages.get(page_id) {
            let generation = *generation;
            self.pages
                .insert(page_id.to_owned(), PageSlot::Disposed { generation });
        }
    }

    fn dispose_all_pages(&mut self) {
        let live: Vec<(String, u64)> = self
            .pages
            .iter()
            .filter_map(|(id, slot)| match slot {
                PageSlot::Live { generation, .. } => Some((id.clone(), *generation)),
                PageSlot::Disposed { .. } => None,
            })
            .collect();
        for (id, generation) in live {
            self.pages.insert(id, PageSlot::Disposed { generation });
        }
    }

    fn dispose_pages_owned_by_context(&mut self, context_id: &str) {
        let live: Vec<(String, u64)> = self
            .pages
            .iter()
            .filter_map(|(id, slot)| match slot {
                PageSlot::Live {
                    generation,
                    context_id: Some(owner),
                    ..
                } if owner == context_id => Some((id.clone(), *generation)),
                _ => None,
            })
            .collect();
        for (id, generation) in live {
            self.pages.insert(id, PageSlot::Disposed { generation });
        }
    }

    fn dispose_pages_owned_by_browser(&mut self, browser_id: &str) {
        let live: Vec<(String, u64)> = self
            .pages
            .iter()
            .filter_map(|(id, slot)| match slot {
                PageSlot::Live {
                    generation,
                    browser_id: Some(owner),
                    ..
                } if owner == browser_id => Some((id.clone(), *generation)),
                _ => None,
            })
            .collect();
        for (id, generation) in live {
            self.pages.insert(id, PageSlot::Disposed { generation });
        }
    }

    fn reject_stale_objects(&self, method: &str, params: &serde_json::Value) -> io::Result<()> {
        if matches!(
            method,
            "chromium.launch" | "page.close" | "page.isClosed" | "context.close" | "browser.close"
        ) {
            return Ok(());
        }
        if let Some(page_id) = params.get("page").and_then(|value| value.as_str()) {
            let wanted = params.get("generation").and_then(|value| value.as_u64());
            match self.pages.get(page_id) {
                Some(PageSlot::Live { generation, .. }) => {
                    reject_generation("Page", *generation, wanted, true)?;
                }
                Some(PageSlot::Disposed { generation }) => {
                    reject_generation("Page", *generation, wanted, false)?;
                }
                None => return Err(object_disposed("Page")),
            }
        }
        if let Some(context_id) = params.get("context").and_then(|value| value.as_str()) {
            let wanted = params.get("generation").and_then(|value| value.as_u64());
            match self.contexts.get(context_id) {
                Some(ObjectLife::Live { generation, .. }) => {
                    reject_generation("BrowserContext", *generation, wanted, true)?;
                }
                Some(ObjectLife::Disposed { generation }) => {
                    reject_generation("BrowserContext", *generation, wanted, false)?;
                }
                None if method.starts_with("context.") => {
                    return Err(object_disposed("BrowserContext"));
                }
                None => {}
            }
        }
        if let Some(browser_id) = params.get("browser").and_then(|value| value.as_str()) {
            let wanted = params.get("generation").and_then(|value| value.as_u64());
            match self.browsers.get(browser_id) {
                Some(ObjectLife::Live { generation, .. }) => {
                    reject_generation("Browser", *generation, wanted, true)?;
                }
                Some(ObjectLife::Disposed { generation }) => {
                    reject_generation("Browser", *generation, wanted, false)?;
                }
                None if method.starts_with("browser.") => {
                    return Err(object_disposed("Browser"));
                }
                None => {}
            }
        }
        Ok(())
    }

    fn evaluate(&self, webview: WebView, script: &str) -> io::Result<JSValue> {
        self.evaluate_until(webview, script, ACTION_TIMEOUT)
    }

    fn evaluate_structured_dom(
        &self,
        webview: WebView,
        request: &serde_json::Value,
    ) -> io::Result<JSValue> {
        let saved = Rc::new(RefCell::new(None));
        let callback_slot = Rc::clone(&saved);
        webview.evaluate_structured_dom(request.to_string(), move |result| {
            *callback_slot.borrow_mut() = Some(result);
        });
        let ready = Rc::clone(&saved);
        let wake = self.wake_for_webview(&webview);
        if !self.spin_until_on(&wake, ACTION_TIMEOUT, move || ready.borrow().is_some())? {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out evaluating structured DOM query",
            ));
        }
        let result = saved.borrow_mut().take().expect("evaluation completed");
        result.map_err(|error| {
            let refused = match &error {
                servo::JavaScriptEvaluationError::EvaluationFailure(Some(info)) => {
                    crate::locator_diagnostics::query_refusal(&info.message)
                }
                _ => None,
            };
            io::Error::other(
                refused.unwrap_or_else(|| format!("structured DOM query failed: {error:?}")),
            )
        })
    }

    /// Playwright awaits a Promise returned by `page.evaluate`. Servo's
    /// evaluate callback reports the Promise object itself, whose enumerable
    /// property map is empty, so serialize it through a page-realm slot and
    /// keep pumping the event loop until the Promise settles.
    fn evaluate_awaited(
        &self,
        webview: WebView,
        delegate: &Delegate,
        script: &str,
    ) -> io::Result<JSValue> {
        self.evaluate_awaited_until(webview, delegate, script, ACTION_TIMEOUT)
    }

    fn evaluate_awaited_until(
        &self,
        webview: WebView,
        delegate: &Delegate,
        script: &str,
        timeout: Duration,
    ) -> io::Result<JSValue> {
        let deadline = Instant::now().checked_add(timeout).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid evaluate timeout")
        })?;
        let token = alloc_wait_nonce()?;
        let key = Self::wait_slot_key(&token);
        let key_js = serde_json::to_string(&key).map_err(io::Error::other)?;
        let source_js = serde_json::to_string(script).map_err(io::Error::other)?;
        let wrapper = |value_of: &str, source_js: &str| {
            format!(
                r#"(function(key, source) {{
  var value;
  try {{ value = {value_of}; }} catch (error) {{
    return [-1, {{ name: String(error && error.name || "Error"), message: String(error && error.message || error) }}];
  }}
  if (!value || typeof value.then !== "function") return [0, value];
  var slot = {{ done: 0, status: "", value: undefined }};
  window[key] = slot;
  Promise.resolve(value).then(function(resolved) {{
    slot.done = 1; slot.status = "ok"; slot.value = resolved;
  }}, function(error) {{
    slot.done = 1; slot.status = "error";
    slot.value = String(error && error.message ? error.message : error);
  }});
  return [1, null];
}})({key_js}, {source_js})"#
            )
        };
        let document_generation = delegate.document_generation.get();
        let remaining = || deadline.saturating_duration_since(Instant::now());
        let first =
            self.evaluate_until(webview.clone(), &wrapper("eval(source)", &source_js), remaining());
        if first.as_ref().is_ok_and(eval_is_forbidden) {
            self.drop_wait_slot(&webview, &token, None);
            return Err(io::Error::other(
                "this page's security policy forbids scripts from outside; use `greppy web extract QUERY --fields text,href`, `web find` or `web read` instead",
            ));
        }
        let first = match first {
            Ok(value) => value,
            Err(error) => {
                self.drop_wait_slot(&webview, &token, None);
                return Err(Self::evaluate_await_error(error));
            }
        };
        let JSValue::Array(mut parts) = first else {
            self.drop_wait_slot(&webview, &token, None);
            return Err(io::Error::other(
                "page.evaluate returned an invalid await envelope",
            ));
        };
        if parts.len() < 2 {
            self.drop_wait_slot(&webview, &token, None);
            return Err(io::Error::other(
                "page.evaluate returned an incomplete await envelope",
            ));
        }
        let value = parts.remove(1);
        let status = parts.remove(0);
        if matches!(status, JSValue::Number(number) if number == -1.0) {
            let JSValue::Object(error) = value else {
                return Err(io::Error::other(
                    "page.evaluate returned an invalid error envelope",
                ));
            };
            let Some(JSValue::String(name)) = error.get("name") else {
                return Err(io::Error::other(
                    "page.evaluate returned an incomplete error envelope",
                ));
            };
            let Some(JSValue::String(message)) = error.get("message") else {
                return Err(io::Error::other(
                    "page.evaluate returned an incomplete error envelope",
                ));
            };
            // eval(source) compiles inside a valid wrapper: Servo therefore
            // reports its SyntaxError as EvaluationFailure, not CompilationFailure.
            // Preserve the actual exception class rather than guessing from text.
            // A script may also deliberately throw SyntaxError at runtime, so do
            // not claim that every such exception proves compilation failed.
            let diagnostic = if name == "SyntaxError" {
                format!("page JavaScript raised SyntaxError: {message}; check its syntax and the runtime-supported ECMAScript features, or retry with a simpler expression")
            } else {
                format!("page JavaScript raised {name}: {message}")
            };
            return Err(io::Error::other(diagnostic));
        }
        let pending = match status {
            JSValue::Number(value) => value != 0.0,
            JSValue::Boolean(value) => value,
            _ => false,
        };
        if !pending {
            return Ok(value);
        }

        loop {
            let completed = match self.take_completed_evaluate_slot(&webview, &token, deadline) {
                Ok(completed) => completed,
                Err(error) => {
                    self.drop_wait_slot(&webview, &token, None);
                    return Err(Self::evaluate_await_error(error));
                }
            };
            if let Some((status, value)) = completed {
                return match status.as_str() {
                    "ok" => Ok(value),
                    "error" => Err(io::Error::other(match value {
                        JSValue::String(message) => {
                            format!("page.evaluate Promise rejected: {message}")
                        }
                        other => format!("page.evaluate Promise rejected: {other:?}"),
                    })),
                    other => Err(io::Error::other(format!(
                        "page.evaluate Promise completed with invalid status {other:?}"
                    ))),
                };
            }
            if delegate.document_generation.get() != document_generation {
                self.drop_wait_slot(&webview, &token, None);
                return Err(io::Error::other(
                    "page.evaluate Promise was interrupted by navigation",
                ));
            }
            if Instant::now() >= deadline {
                self.drop_wait_slot(&webview, &token, None);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timeout awaiting page.evaluate Promise",
                ));
            }
            if !self.pump_servo(&webview, Duration::from_millis(10), deadline) {
                self.spin_all_event_loops();
            }
        }
    }

    fn evaluate_await_error(error: io::Error) -> io::Error {
        if error.kind() == io::ErrorKind::TimedOut {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "timeout awaiting page.evaluate Promise",
            )
        } else {
            error
        }
    }

    fn take_completed_evaluate_slot(
        &self,
        webview: &WebView,
        token: &str,
        deadline: Instant,
    ) -> io::Result<Option<(String, JSValue)>> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timeout awaiting page.evaluate Promise",
            ));
        }
        let key_js =
            serde_json::to_string(&Self::wait_slot_key(token)).map_err(io::Error::other)?;
        let script = format!(
            "(function(key) {{ var slot = window[key]; if (!slot || !slot.done) return [0, '', null]; var status = String(slot.status || ''); var value = slot.value; try {{ delete window[key]; }} catch (_e) {{}} return [1, status, value]; }})({key_js})"
        );
        match self.evaluate_until(webview.clone(), &script, remaining)? {
            JSValue::Array(mut items) if items.len() >= 3 => {
                let value = items.remove(2);
                let status = match items.remove(1) {
                    JSValue::String(value) => value,
                    _ => String::new(),
                };
                let done = match items.remove(0) {
                    JSValue::Number(value) => value != 0.0,
                    JSValue::Boolean(value) => value,
                    _ => false,
                };
                Ok(done.then_some((status, value)))
            }
            _ => Ok(None),
        }
    }

    fn evaluate_until(
        &self,
        webview: WebView,
        script: &str,
        timeout: Duration,
    ) -> io::Result<JSValue> {
        self.evaluate_before_deadline(webview, script, Instant::now() + timeout)
    }

    fn evaluate_before_deadline(
        &self,
        webview: WebView,
        script: &str,
        deadline: Instant,
    ) -> io::Result<JSValue> {
        let unobserved = || io::Error::new(
            io::ErrorKind::TimedOut,
            "timed out evaluating page JavaScript (failed_check=unobserved)",
        );
        if Instant::now() >= deadline {
            return Err(unobserved());
        }
        let saved = Rc::new(RefCell::new(None));
        let callback_slot = Rc::clone(&saved);
        webview.evaluate_javascript(script, move |result| {
            *callback_slot.borrow_mut() = Some((Instant::now(), result));
        });
        let ready = Rc::clone(&saved);
        let wake = self.wake_for_webview(&webview);
        // The generic pump can notice a reply before checking its own clock.
        // Keep the original caller's absolute deadline and check actual receipt.
        self.spin_until_on(&wake, deadline.saturating_duration_since(Instant::now()), move || {
            ready.borrow().is_some()
        })?;
        let result = crate::locator_diagnostics::take_timely_dom_reply(
            deadline, saved.borrow_mut().take(),
        ).ok_or_else(unobserved)?;
        result.map_err(|error| {
            let concise = match &error {
                servo::JavaScriptEvaluationError::CompilationFailure => Some(
                    "page JavaScript could not be compiled; check its syntax and the runtime-supported ECMAScript features, or retry with a simpler expression"
                        .to_owned(),
                ),
                servo::JavaScriptEvaluationError::EvaluationFailure(Some(info)) => {
                    Some(crate::locator_diagnostics::raised(
                        &info.message,
                        info.line_number,
                        info.column,
                    ))
                }
                _ => None,
            };
            io::Error::other(
                concise
                    .unwrap_or_else(|| format!("page JavaScript failed: {error:?}")),
            )
        })
    }

    fn wait_for_recorded<T>(
        &self,
        webview: &WebView,
        timeout: Duration,
        timeout_label: &str,
        ready: impl FnMut() -> bool,
        take: impl FnMut() -> Option<T>,
    ) -> io::Result<T> {
        let wake = self.wake_for_webview(webview);
        wait_for_recorded_loop(
            &wake,
            timeout,
            timeout_label,
            || {
                if self.parent_dead() {
                    Err(Self::parent_gone())
                } else {
                    Ok(())
                }
            },
            |remaining| {
                if !webview.animating() {
                    return false;
                }
                let observed = wake.generation();
                let _ = wake.wait_for_generation(observed, animation_frame_budget(remaining));
                webview.paint();
                self.spin_all_event_loops();
                true
            },
            || {
                webview.paint();
                self.spin_all_event_loops();
            },
            ready,
            take,
        )
    }

    fn wait_for_function_truthy(
        &self,
        webview: WebView,
        delegate: &Delegate,
        source: &str,
        timeout: Duration,
        frame_index: Option<u64>,
        strict_boolean: bool,
    ) -> io::Result<serde_json::Value> {
        let timeout = if strict_boolean {
            timeout
        } else {
            timeout.max(Duration::from_millis(20))
        };
        if timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timeout: waitForFunction",
            ));
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid wait timeout"))?;
        // Cleanup keeps its legacy best-effort allowance. Destructive completion
        // retrieval below always spends this caller deadline, including public PW.
        let io_deadline = strict_boolean.then_some(deadline);
        let wake = self.wake_for_webview(&webview);
        let mut token = alloc_wait_nonce()?;
        let mut document_generation = delegate.document_generation.get();
        delegate.clear_wait_notice(&token);
        let waiter = wait_for_function_waiter_script(
            source,
            &token,
            timeout.as_millis(),
            frame_index,
            strict_boolean,
        )?;
        let install_budget = deadline.saturating_duration_since(Instant::now());
        let install_budget = if strict_boolean {
            install_budget
        } else {
            install_budget.max(Duration::from_millis(1))
        };
        if install_budget.is_zero() || (strict_boolean && install_budget < Duration::from_millis(1))
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timeout: waitForFunction",
            ));
        }
        let first = match self.evaluate_until(webview.clone(), &waiter, install_budget) {
            Ok(value) => value,
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                self.drop_wait_slot(&webview, &token, io_deadline);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timeout: waitForFunction",
                ));
            }
            Err(error) => {
                self.drop_wait_slot(&webview, &token, io_deadline);
                return Err(error);
            }
        };
        // Evaluation pumps Servo too: a navigation can commit while the
        // installation reply is in flight. Only the installed document may
        // certify its reply; otherwise the loop rebinds before inspecting it.
        if delegate.document_generation.get() == document_generation {
            if let Some(result) = self.finish_if_expected_nonce(
                &webview,
                delegate,
                &token,
                document_generation,
                Some(deadline),
                strict_boolean,
            )? {
                return result;
            }
            if delegate.document_generation.get() == document_generation
                && jsvalue_is_truthy(&first)
            {
                self.drop_wait_slot(&webview, &token, io_deadline);
                if !strict_boolean {
                    self.settle_pump_tokens(&webview);
                }
                return serialize_wait_value(first);
            }
        }
        loop {
            if self.parent_dead() {
                self.drop_wait_slot(&webview, &token, io_deadline);
                return Err(Self::parent_gone());
            }
            if delegate.document_generation.get() != document_generation {
                // Reinstall on the new Document with the ORIGINAL deadline.
                // The old nonce must not certify this new document, even if
                // an old console completion was already in the delegate.
                delegate.clear_wait_notice(&token);
                token = alloc_wait_nonce()?;
                document_generation = delegate.document_generation.get();
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining < Duration::from_millis(1) {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timeout: waitForFunction",
                    ));
                }
                let waiter = wait_for_function_waiter_script(
                    source,
                    &token,
                    remaining.as_millis(),
                    frame_index,
                    strict_boolean,
                )?;
                let first = match self.evaluate_until(webview.clone(), &waiter, remaining) {
                    Ok(value) => value,
                    Err(error) => {
                        self.drop_wait_slot(&webview, &token, io_deadline);
                        return Err(error);
                    }
                };
                if delegate.document_generation.get() == document_generation {
                    if let Some(result) = self.finish_if_expected_nonce(
                        &webview,
                        delegate,
                        &token,
                        document_generation,
                        Some(deadline),
                        strict_boolean,
                    )? {
                        return result;
                    }
                    if delegate.document_generation.get() == document_generation
                        && jsvalue_is_truthy(&first)
                    {
                        self.drop_wait_slot(&webview, &token, io_deadline);
                        if !strict_boolean {
                            self.settle_pump_tokens(&webview);
                        }
                        return serialize_wait_value(first);
                    }
                }
                continue;
            }
            if let Some(result) = self.finish_if_expected_nonce(
                &webview,
                delegate,
                &token,
                document_generation,
                Some(deadline),
                strict_boolean,
            )? {
                return result;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.drop_wait_slot(&webview, &token, io_deadline);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timeout: waitForFunction",
                ));
            }
            // Servo requires regular event-loop spins while requestAnimationFrame
            // callbacks are pending (`WebView::animating`). That is the rAF clock,
            // not a Rust predicate sample.
            if webview.animating() {
                let observed = wake.generation();
                let _ = wake.wait_for_generation(observed, animation_frame_budget(remaining));
                webview.paint();
                self.spin_all_event_loops();
                continue;
            }
            match poll_wake_step(
                &wake,
                || {
                    delegate.wait_notice(&token).is_some()
                        || delegate.document_generation.get() != document_generation
                },
                remaining,
            ) {
                WakePoll::Ready => {}
                WakePoll::TimedOut => {
                    if let Some(result) = self.finish_if_expected_nonce(
                        &webview,
                        delegate,
                        &token,
                        document_generation,
                        Some(deadline),
                        strict_boolean,
                    )? {
                        return result;
                    }
                    if delegate.document_generation.get() != document_generation {
                        continue;
                    }
                    self.drop_wait_slot(&webview, &token, io_deadline);
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timeout: waitForFunction",
                    ));
                }
                WakePoll::NeedSpin { .. } => {
                    webview.paint();
                    self.spin_all_event_loops();
                }
            }
        }
    }

    fn wait_slot_key(token: &str) -> String {
        format!("__greppyWait_{token}")
    }

    fn drop_wait_slot(&self, webview: &WebView, token: &str, deadline: Option<Instant>) {
        let budget = crate::wait_contract::wait_io_budget(deadline, Duration::from_millis(80));
        if budget.is_zero() {
            // The installed JS deadline still cancels observers/frames. Do not
            // start another synchronous evaluation after the caller's budget.
            return;
        }
        let Ok(key_js) = serde_json::to_string(&Self::wait_slot_key(token)) else {
            return;
        };
        let mut script = String::from("(function(key) { var slot = window[key]; if (slot && typeof slot.cleanup === 'function') { try { slot.cleanup(); } catch (_e) {} } try { delete window[key]; } catch (_e) {} return 0; })(");
        script.push_str(&key_js);
        script.push_str(")");
        let _ = self.evaluate_until(webview.clone(), &script, budget);
    }

    fn take_completed_wait_slot(
        &self,
        webview: &WebView,
        token: &str,
        deadline: Option<Instant>,
    ) -> io::Result<Option<(String, JSValue)>> {
        let budget = crate::wait_contract::wait_completion_budget(deadline);
        if budget.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timeout: waitForFunction",
            ));
        }
        let key_js =
            serde_json::to_string(&Self::wait_slot_key(token)).map_err(io::Error::other)?;
        let mut script = String::from("(function(key) { var slot = window[key]; if (!slot || !slot.done) return [0, '', null]; var status = String(slot.status || ''); var value = slot.value; if (typeof slot.cleanup === 'function') { try { slot.cleanup(); } catch (_e) {} } try { delete window[key]; } catch (_e) {} return [1, status, value]; })(");
        script.push_str(&key_js);
        script.push_str(")");
        match self.evaluate_until(webview.clone(), &script, budget)? {
            JSValue::Array(mut items) if items.len() >= 3 => {
                let value = items.remove(2);
                let status_value = items.remove(1);
                let done_value = items.remove(0);
                let done = match done_value {
                    JSValue::Number(value) => value != 0.0,
                    JSValue::Boolean(value) => value,
                    _ => false,
                };
                if !done {
                    return Ok(None);
                }
                let status = match status_value {
                    JSValue::String(value) => value,
                    _ => String::new(),
                };
                Ok(Some((status, value)))
            }
            _ => Ok(None),
        }
    }

    fn finish_if_expected_nonce(
        &self,
        webview: &WebView,
        delegate: &Delegate,
        token: &str,
        document_generation: u64,
        deadline: Option<Instant>,
        strict_budget: bool,
    ) -> io::Result<Option<io::Result<serde_json::Value>>> {
        let Some(notice) = delegate.wait_notice(token) else {
            return Ok(None);
        };
        let Some((status, value)) = take_wait_completion_in_document(
            &delegate.document_generation,
            document_generation,
            || self.take_completed_wait_slot(webview, token, deadline),
        )?
        else {
            delegate.clear_wait_notice(token);
            return Ok(None);
        };
        let status = if status.is_empty() { notice } else { status };
        delegate.clear_wait_notice(token);
        Ok(Some(self.finish_wait_outcome(
            webview,
            match status.as_str() {
                "ok" => WaitOutcome::Ok(value),
                "timeout" => WaitOutcome::Timeout,
                "error" => WaitOutcome::Error(match value {
                    JSValue::String(message) => message,
                    other => format!("{other:?}"),
                }),
                other => WaitOutcome::Error(other.to_owned()),
            },
            strict_budget,
        )))
    }

    fn finish_wait_outcome(
        &self,
        webview: &WebView,
        outcome: WaitOutcome,
        strict_budget: bool,
    ) -> io::Result<serde_json::Value> {
        match outcome {
            WaitOutcome::Ok(value) => {
                if !strict_budget {
                    self.settle_pump_tokens(webview);
                }
                serialize_wait_value(value)
            }
            WaitOutcome::Timeout => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timeout: waitForFunction",
            )),
            WaitOutcome::Error(message) => Err(io::Error::other(message)),
        }
    }

    fn run_init_scripts(&self, page_id: &str) -> io::Result<()> {
        let scripts = self.page(page_id)?.1.init_scripts.borrow().clone();
        if scripts.is_empty() {
            return Ok(());
        }
        let (webview, _) = self.page(page_id)?.clone();
        for source in scripts {
            let _ = self.evaluate(webview.clone(), &source);
        }
        Ok(())
    }

    fn assign_pending_files(&self, page_id: &str, selector: &str) -> io::Result<serde_json::Value> {
        let paths = self.page(page_id)?.1.file_paths.borrow().clone();
        if paths.is_empty() {
            return Ok(json!({ "dom_files": 0, "changed": 0, "skipped": true }));
        }
        let mut payloads = Vec::new();
        for path in &paths {
            let path = confine_worker_path(path)?;
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    return Ok(json!({
                        "dom_files": 0,
                        "changed": 0,
                        "error": format!("cannot read {}: {error}", path.display()),
                    }));
                }
            };
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("upload.bin")
                .to_owned();
            let modified = std::fs::metadata(&path)?.modified()?;
            let modified_ms = match modified.duration_since(std::time::UNIX_EPOCH) {
                Ok(elapsed) => i64::try_from(elapsed.as_millis()).map_err(io::Error::other)?,
                Err(before_epoch) => {
                    -i64::try_from(before_epoch.duration().as_millis()).map_err(io::Error::other)?
                }
            };
            payloads.push(json!({
                "name": name,
                "type": "application/octet-stream",
                "b64": base64_encode(&bytes),
                "lastModified": modified_ms,
            }));
        }
        let (webview, _) = self.page(page_id)?.clone();
        let selector_json = serde_json::to_string(&selector).map_err(io::Error::other)?;
        let files_json = serde_json::to_string(&payloads).map_err(io::Error::other)?;
        let script = format!(
            r#"(function(selector, files) {{
  var input = document.querySelector(selector);
  if (!input) return {{ dom_files: 0, changed: 0, error: "no input" }};
  try {{
    if (typeof DataTransfer === "undefined" || typeof File === "undefined") {{
      return {{
        dom_files: 0,
        changed: 0,
        error: "Servo 0.5.0 page JS has no DataTransfer/File constructors; HTMLInputElement.files cannot be assigned without FilePicker"
      }};
    }}
    var dt = new DataTransfer();
    files.forEach(function(file) {{
      var raw = atob(file.b64);
      var buf = new Uint8Array(raw.length);
      for (var i = 0; i < raw.length; i++) buf[i] = raw.charCodeAt(i);
      dt.items.add(new File([buf], file.name, {{ type: file.type || "application/octet-stream", lastModified: file.lastModified }}));
    }});
    input.files = dt.files;
    var changed = 0;
    var onChange = function() {{ changed += 1; }};
    input.addEventListener("input", onChange);
    input.addEventListener("change", onChange);
    input.dispatchEvent(new Event("input", {{ bubbles: true }}));
    input.dispatchEvent(new Event("change", {{ bubbles: true }}));
    input.removeEventListener("input", onChange);
    input.removeEventListener("change", onChange);
    return {{
      dom_files: input.files ? input.files.length : 0,
      changed: changed,
      name: input.files && input.files[0] ? input.files[0].name : ""
    }};
  }} catch (error) {{
    return {{
      dom_files: 0,
      changed: 0,
      error: String(error)
    }};
  }}
}})({selector_json}, {files_json})"#
        );
        match self.evaluate(webview, &script) {
            Ok(value) => Ok(jsvalue_to_json(value)),
            Err(error) => Ok(json!({
                "dom_files": 0,
                "changed": 0,
                "error": error.to_string(),
            })),
        }
    }

    fn locator_eval(&self, params: &serde_json::Value, expr: &str) -> io::Result<JSValue> {
        let page_id = required_str(params, "page")?;
        let selector = params
            .get("selector")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let (webview, _) = self.page(&page_id)?.clone();
        let source = format!(
            "(function(selector) {{ {SELECTOR_RUNTIME} var nodes = greppyResolveOne(selector); if (!greppyObservedRefMatches(selector, nodes)) throw new Error('STALE_REF: observed node no longer belongs to the active document'); if (nodes.length !== 1) throw new Error('strict mode: expected 1 node, got ' + nodes.length); {expr} }})({selector})"
        );
        self.evaluate(webview, &source)
    }

    fn handle(&mut self, method: &str, params: serde_json::Value) -> io::Result<serde_json::Value> {
        let _slow = SlowOp {
            method,
            started: Instant::now(),
        };
        self.reject_stale_objects(method, &params)?;
        self.reclaim_pump_tokens();
        for slot in self.pages.values() {
            if let PageSlot::Live { pair, .. } = slot {
                pair.1.text_only.set(false);
            }
        }
        self.renderer_error.borrow_mut().take();
        let acts = method == "page.evaluate"
            || ["locator.", "page.keyboard", "page.mouse", "page.touchscreen"]
                .iter()
                .any(|group| method.starts_with(group));
        if let (true, Some(page)) = (acts, params.get("page").and_then(|page| page.as_str())) {
            if let Ok((_, delegate)) = self.page(page) {
                delegate.acted.set(Instant::now());
            }
        }
        let result = (|| -> io::Result<serde_json::Value> {
            match method {
            "page.settle" => {
                let page_id = required_str(&params, "page")?;
                let ms = |name: &str| {
                    Duration::from_millis(params.get(name).and_then(|ms| ms.as_u64()).unwrap_or(0))
                };
                self.settle(&page_id, ms("start"), ms("limit"), ms("busy"))?;
                Ok(json!({}))
            }
            "chromium.launch" => {
                let browser = self.alloc_id("browser");
                self.browsers.insert(
                    browser.clone(),
                    ObjectLife::Live {
                        generation: 1,
                        parent: None,
                    },
                );
                Ok(json!({ "browser": browser, "generation": 1 }))
            }
            "browser.newContext" => {
                if let Some(browser_id) = params.get("browser").and_then(|value| value.as_str()) {
                    match self.browsers.get(browser_id) {
                        Some(ObjectLife::Live { .. }) => {}
                        _ => return Err(object_disposed("Browser")),
                    }
                }
                let context = self.alloc_id("context");
                let browser_id = params
                    .get("browser")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned);
                let bundle = self.build_bundle(&context)?;
                self.contexts.insert(
                    context.clone(),
                    ObjectLife::Live {
                        generation: 1,
                        parent: browser_id,
                    },
                );
                self.context_bundles.insert(context.clone(), bundle);
                Ok(json!({ "context": context, "generation": 1 }))
            }
            "context.newPage" | "session.ensurePage" => {
                let mut context_id = params
                    .get("context")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned);
                if method == "session.ensurePage" {
                    let session = required_str(&params, "session")?;
                    context_id = match self.session_contexts.get(&session) {
                        Some(context) => Some(context.clone()),
                        None => {
                            let context = self.alloc_id("session-context");
                            let storage_key = params
                                .get("storage_key")
                                .and_then(|value| value.as_str())
                                .unwrap_or(&context);
                            let bundle = self.build_bundle(storage_key)?;
                            self.contexts.insert(
                                context.clone(),
                                ObjectLife::Live {
                                    generation: 1,
                                    parent: None,
                                },
                            );
                            self.context_bundles.insert(context.clone(), bundle);
                            self.session_contexts.insert(session, context.clone());
                            Some(context)
                        }
                    };
                }
                let browser_id = context_id
                    .as_deref()
                    .and_then(|id| match self.contexts.get(id) {
                        Some(ObjectLife::Live { parent, .. }) => parent.clone(),
                        _ => None,
                    });
                if let Some(context_id) = context_id.as_deref() {
                    match self.contexts.get(context_id) {
                        Some(ObjectLife::Live { .. }) => {}
                        _ => return Err(object_disposed("BrowserContext")),
                    }
                }
                let page = self.alloc_id("page");
                let bundle = context_id
                    .as_deref()
                    .and_then(|context| self.context_bundles.get(context))
                    .cloned();
                let (servo, rendering_context, profile, wake, user_content) = match bundle.as_ref() {
                    Some(bundle) => (
                        &bundle.servo,
                        Rc::clone(&bundle.rendering_context),
                        bundle.profile.clone(),
                        bundle.wake.clone(),
                        Rc::clone(&bundle.user_content),
                    ),
                    None => (
                        &self.servo,
                        Rc::clone(&self.rendering_context),
                        self.profile.clone(),
                        self.wake.clone(),
                        Rc::clone(&self.user_content),
                    ),
                };
                let record_budget = bundle.as_ref().map(|bundle| Rc::clone(&bundle.record_budget)).unwrap_or_else(|| Rc::new(RecordBudget::new(self.record_memory_limit)));
                let download_budget = bundle.as_ref().map(|bundle| Rc::clone(&bundle.download_budget))
                    .unwrap_or_else(|| Rc::new(RefCell::new(Arc::clone(&self.download_budget))));
                let delegate = Rc::new(Delegate::new(
                    Rc::clone(&rendering_context),
                    profile,
                    wake.clone(),
                    Rc::clone(&user_content),
                    record_budget,
                    download_budget,
                ));
                let webview = WebViewBuilder::new(servo, rendering_context)
                    .delegate(delegate.clone())
                    .user_content_manager(user_content)
                    .build();
                webview.show();
                webview.focus();
                let created = webview.clone();
                // A URL can be visible before initial HeadParsed/Complete
                // events settle. Publishing then makes the first async
                // evaluation look interrupted by a navigation it never made.
                if !self.spin_until_on(&wake, ACTION_TIMEOUT, move || {
                    created.url().is_some() && created.load_status() == LoadStatus::Complete
                })? {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out creating page",
                    ));
                }
                self.pages.insert(
                    page.clone(),
                    PageSlot::live(
                        webview,
                        delegate,
                        bundle,
                        context_id.clone(),
                        browser_id,
                    ),
                );
                Ok(json!({ "page": page, "context": context_id, "generation": 1 }))
            }
            "session.setProfile" => {
                let name = required_str(&params, "profile")?;
                let parsed = NetworkProfile::parse(&name).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "profile must be research or project",
                    )
                })?;
                let record_limit = params.get("record_memory_bytes").and_then(|value| value.as_u64()).map(|limit| usize::try_from(limit).unwrap_or(usize::MAX));
                let download_budget = match (
                    params.get("__download_session").and_then(|value| value.as_str()),
                    params.get("max_download_bytes").and_then(|value| value.as_u64()),
                ) {
                    (Some(session), Some(limit)) if !session.is_empty() =>
                        Some(self.download_budgets.for_session(session, limit)),
                    (None, None) => None,
                    _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid download session authority")),
                };
                if let Some(page) = params.get("page").and_then(|value| value.as_str()) {
                    if let Some(PageSlot::Live { pair, .. }) = self.pages.get(page) {
                        if let Some(budget) = &download_budget {
                            pair.1.download_budget.replace(Arc::clone(budget));
                        }
                    }
                    if let Some(PageSlot::Live { bundle: Some(bundle), .. }) = self.pages.get(page) {
                        bundle.profile.set(parsed);
                        if let Some(limit) = record_limit { bundle.record_budget.set_limit(limit); }

                        return Ok(json!({ "profile": bundle.profile.get().as_str() }));
                    }
                }
                // Controller scripts set the default before constructing their
                // explicit contexts. A bundled daemon page never mutates it.
                self.profile.set(parsed);
                if let Some(limit) = record_limit { self.record_memory_limit = limit; }
                if let Some(budget) = download_budget { self.download_budget = budget; }
                Ok(json!({ "profile": self.profile.get().as_str() }))
            }
            "session.attachPage" => {
                let page = required_str(&params, "page")?;
                let (page_generation, context_id, browser_id, url) =
                    match self.pages.get(&page) {
                        Some(PageSlot::Live {
                            pair,
                            generation,
                            context_id,
                            browser_id,
                            ..
                        }) => (
                            *generation,
                            context_id.clone(),
                            browser_id.clone(),
                            pair.0
                                .url()
                                .map(|url| url.to_string())
                                .unwrap_or_else(|| "about:blank".to_owned()),
                        ),
                        _ => {
                            return Err(io::Error::new(
                                io::ErrorKind::NotFound,
                                "session active page is unavailable",
                            ))
                        }
                    };
                let browser = browser_id
                    .unwrap_or_else(|| self.alloc_id("browser"));
                if !self.browsers.contains_key(&browser) {
                    self.browsers.insert(
                        browser.clone(),
                        ObjectLife::Live {
                            generation: 1,
                            parent: None,
                        },
                    );
                }
                let context = context_id
                    .unwrap_or_else(|| self.alloc_id("context"));
                if !self.contexts.contains_key(&context) {
                    self.contexts.insert(
                        context.clone(),
                        ObjectLife::Live {
                            generation: 1,
                            parent: Some(browser.clone()),
                        },
                    );
                }
                if let Some(PageSlot::Live {
                    context_id,
                    browser_id,
                    ..
                }) = self.pages.get_mut(&page)
                {
                    *context_id = Some(context.clone());
                    *browser_id = Some(browser.clone());
                }
                let context_generation = match self.contexts.get(&context) {
                    Some(ObjectLife::Live { generation, .. }) => *generation,
                    _ => return Err(object_disposed("BrowserContext")),
                };
                let browser_generation = match self.browsers.get(&browser) {
                    Some(ObjectLife::Live { generation, .. }) => *generation,
                    _ => return Err(object_disposed("Browser")),
                };
                Ok(json!({
                    "browser": browser,
                    "browserGeneration": browser_generation,
                    "context": context,
                    "contextGeneration": context_generation,
                    "page": page,
                    "pageGeneration": page_generation,
                    "url": url,
                }))
            }
            "session.networkBytes" => {
                // Real bytes relayed through the policy proxy, both
                // directions — the metric behind web.run's network_bytes,
                // which previously reported a fixed 4096-per-navigation
                // accounting stub.
                Ok(json!({ "bytes": self.network_bytes_for(&params) }))
            }
            #[cfg(debug_assertions)]
            "runtime.resourceUsage" => Ok(json!({
                "pages": self.pages.len(),
                "contexts": self.contexts.len(),
                "browsers": self.browsers.len(),
                "delegates": LIVE_DELEGATES.load(Ordering::Relaxed),
                "retained_record_bytes": self.pages.values().filter_map(|slot| match slot {
                    PageSlot::Live { pair: (_, delegate), .. } => Some(
                        delegate.requests.borrow().bytes() +
                        delegate.last_responses.borrow().bytes() +
                        delegate.last_console.borrow().bytes() +
                        delegate.downloads.borrow().bytes()),
                    _ => None,
                }).sum::<usize>(),
            })),
            "page.goto" => {
                let page_id = required_str(&params, "page")?;
                let url = required_str(&params, "url")?;
                let page_profile = self.profile_for_page(&page_id)?;
                if let UrlDecision::Deny { reason } = decide_url(page_profile, &url) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("policy_denied: {reason}"),
                    ));
                }
                let url = Url::parse(&url)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
                let (webview, delegate) = self.page(&page_id)?.clone();
                delegate.denied_navigation.replace(None);
                let previous = webview.url();
                // Navigating to the URL the page already shows leaves `url`
                // unchanged, so a URL comparison cannot tell the new document
                // from the old one: the settle check below passed on the spot,
                // at the old document's `Complete`, and the query that followed
                // ran against a document being torn down. The same page then
                // answered 2, then 0, then 2 (Fund 028). Stamp the outgoing
                // document instead -- a fresh one never carries the stamp.
                let same_url = previous.as_ref().is_some_and(|old| urls_match(old, &url));
                let stamped = same_url
                    && self
                        .evaluate_until(
                            webview.clone(),
                            "window.__greppyNavStamp = 1; true",
                            Duration::from_millis(150),
                        )
                        .is_ok();
                let goto_started = NavTrace::enabled().then(Instant::now);
                // Extra headers ride WebResourceLoad::continue_with_headers in
                // the fetch pipeline (above TLS). UrlRequest/load_request is
                // top-level navigation only and has stalled at HeadParsed.
                delegate.navigation_failure.replace(None);
                release_navigation_caches(&delegate);
                let text_only = params
                    .get("textOnly")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false);
                delegate.text_only.set(text_only);
                if let Some(budget) = params.get("networkBudget").and_then(|value| value.as_u64()) {
                    delegate.network_budget.set(budget);
                }
                delegate.observed_network.set(0);
                delegate.budget_exhausted.set(false);
                let navigation_epoch_before = delegate.main_frame_navigation_epoch.get();
                let document_generation_before = delegate.document_generation.get();
                // Only addresses that are fetched name the document by a request.
                let fetched = matches!(url.scheme(), "http" | "https");
                delegate
                    .awaited_document
                    .replace(fetched.then(|| AwaitedDocument::new(url.clone())));
                webview.load(url.clone());
                let loading = webview.clone();
                let expected = url.clone();
                let denied = Rc::clone(&delegate);
                // Advertising and trackers can keep `load` away for minutes on a
                // page that is long readable. With a grace the caller gets the
                // parsed document and at most that much more waiting.
                let load_grace = params
                    .get("loadGraceMs")
                    .and_then(|value| value.as_u64())
                    .map(Duration::from_millis);
                let until = match load_grace {
                    Some(_) => WaitUntil::DomContentLoaded,
                    None => WaitUntil::from_params(&params)?,
                };
                let engine = &*self;
                let mut last_stamp = Instant::now() - Duration::from_millis(200);
                let mut settled_at = None;
                // A script that never returns blocks this navigation and every
                // later command on the site. Say so instead of waiting it out.
                let stuck_after = params
                    .get("stuckAfterMs")
                    .and_then(|value| value.as_u64())
                    .map(Duration::from_millis);
                let stuck = Cell::new(false);
                let mut asked = Instant::now();
                let mut answered = asked;
                let mut lost_threads = LOST_SCRIPT_THREADS.load(Ordering::Relaxed);
                let mut scripts_hang = || {
                    let Some(limit) = stuck_after else {
                        return false;
                    };
                    let lost_now = LOST_SCRIPT_THREADS.load(Ordering::Relaxed);
                    if std::mem::replace(&mut lost_threads, lost_now) != lost_now {
                        // A frame has a thread of its own, unless it is of the same site.
                        let answer = engine.evaluate_until(loading.clone(), "1", LOST_PAGE);
                        if answer.is_err() && !engine.parent_dead() {
                            stuck.set(true);
                        }
                    }
                    if asked.elapsed() >= limit / 5 {
                        if engine
                            .evaluate_until(loading.clone(), "1", limit / 10)
                            .is_ok()
                        {
                            answered = Instant::now();
                        }
                        asked = Instant::now();
                        stuck.set(answered.elapsed() >= limit);
                    }
                    stuck.get()
                };
                // The document is here and its scripts answer, but it waits for a
                // file whose server says nothing. Its text will not get better.
                let stalled = Cell::new(false);
                let traffic = json!({ "page": page_id });
                let mut received = engine.network_bytes_for(&traffic);
                let mut quiet_since = Instant::now();
                let mut looked_at = None;
                let mut waits_for_silence = || {
                    let has_document = || {
                        denied.document_generation.get() != document_generation_before
                            || response_for_request(
                                &denied.last_responses.borrow(),
                                denied.current_main_frame_request.borrow().as_deref(),
                            )
                            .is_some_and(|row| row["status"].is_u64())
                    };
                    if looked_at.is_none() && has_document() {
                        looked_at = Some(Instant::now() + LONG_ENOUGH);
                    }
                    if looked_at.is_some_and(|due| due <= Instant::now()) {
                        let wait = Duration::from_millis(500);
                        let text = engine.evaluate_until(loading.clone(), ENOUGH_TEXT, wait);
                        stalled.set(matches!(text, Ok(JSValue::Boolean(true))));
                        looked_at = Some(Instant::now() + Duration::from_secs(1));
                    }
                    if quiet_since.elapsed() < Duration::from_secs(1) || !has_document() {
                        return stalled.get();
                    }
                    let now = engine.network_bytes_for(&traffic);
                    if now != received {
                        received = now;
                        quiet_since = Instant::now();
                    } else if quiet_since.elapsed() >= SILENT_RESOURCE {
                        // A page still busy with its own work is not waiting.
                        if engine
                            .evaluate_until(loading.clone(), "1", Duration::from_millis(500))
                            .is_ok()
                        {
                            stalled.set(true);
                        } else {
                            quiet_since = Instant::now();
                        }
                    }
                    stalled.get()
                };
                if !self.spin_until_loaded_until(
                    &loading,
                    call_timeout(&params),
                    until,
                    || {
                        scripts_hang()
                            || waits_for_silence()
                            || denied.denied_navigation.borrow().is_some()
                            || denied
                                .navigation_failure_after("no_document", navigation_epoch_before)
                                .is_some()
                    },
                    || {
                        let url_settled = loading.url().is_some_and(|current| {
                            let awaited = denied.awaited_document.borrow();
                            let Some(awaited) = awaited.as_ref() else {
                                return urls_match(&current, &expected)
                                    || previous.as_ref().is_some_and(|old| current != *old);
                            };
                            let returns = previous
                                .as_ref()
                                .is_some_and(|old| awaited.is_at(old));
                            awaited.arrived
                                || (!returns && same_resource(&current, &expected))
                                // A redirect can commit a new document at the
                                // previous URL. Its request and document epochs,
                                // rather than a URL change, prove the commit.
                                || (returns
                                    && awaited.requested
                                    && (same_url
                                        || denied.document_generation.get()
                                            != document_generation_before))
                        });
                        // `Complete` may still be the word of the document
                        // before; the new one knows its own state.
                        if url_settled && !same_url {
                            let since = *settled_at.get_or_insert_with(Instant::now);
                            return loading.load_status() != LoadStatus::Complete
                                || since.elapsed() >= Duration::from_secs(2)
                                || (last_stamp.elapsed() >= Duration::from_millis(10) && {
                                    last_stamp = Instant::now();
                                    matches!(
                                        engine.evaluate_until(
                                            loading.clone(),
                                            "document.readyState === 'complete'",
                                            Duration::from_millis(150),
                                        ),
                                        Ok(JSValue::Boolean(true))
                                    )
                                });
                        }
                        if !url_settled || !same_url {
                            return url_settled;
                        }
                        // The old document was too busy to take the stamp. Its
                        // URL already matches, so only a new document counts.
                        if !stamped {
                            return denied.document_generation.get() != document_generation_before;
                        }
                        // Poll at the same 25ms cadence the readyState probe uses.
                        if last_stamp.elapsed() < Duration::from_millis(25) {
                            return false;
                        }
                        last_stamp = Instant::now();
                        matches!(
                            engine.evaluate_until(
                                loading.clone(),
                                "typeof window.__greppyNavStamp === 'undefined'",
                                Duration::from_millis(150),
                            ),
                            Ok(JSValue::Boolean(true))
                        )
                    },
                )? {
                    let current = webview.url();
                    let status = webview.load_status();
                    // Without a new document the page still shows the last one,
                    // which must not pass for an answer from this address.
                    let own = delegate.awaited_document.borrow().as_ref().map(|own| own.arrived);
                    let arrived = own.unwrap_or(
                        delegate.document_generation.get() != document_generation_before,
                    ) || (status != LoadStatus::Started
                            && !same_url
                            && current.as_ref().is_some_and(|at| urls_match(at, &url)));
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        if arrived {
                            format!("timed out navigating to {url} (status={status:?})")
                        } else {
                            format!(
                                "timed out navigating to {url}: {} did not answer; use another source or try later",
                                url.host_str().unwrap_or("the server")
                            )
                        },
                    ));
                }
                if stalled.get()
                    && delegate.document_generation.get() == document_generation_before
                {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "timed out navigating to {url}: a server this page needs {}; use another source or try later",
                            crate::text_mode::SilentHosts::NO_ANSWER
                        ),
                    ));
                }
                if stuck.get() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("timed out navigating to {url}{}", crate::text_mode::STUCK_PAGE),
                    ));
                }
                if let Some(reason) = delegate.denied_navigation.borrow().clone() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("policy_denied: {reason}"),
                    ));
                }
                let no_document = delegate
                    .navigation_failure_after("no_document", navigation_epoch_before);
                if let Some(failure) = no_document {
                    delegate.navigation_failure.borrow_mut().take();
                    let request_id = failure
                        .get("requestId")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown");
                    let failure_url = failure
                        .get("url")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown");
                    let epoch = failure
                        .get("navigationEpoch")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    return Err(io::Error::other(format!(
                        "navigation failed: HTTP 204 No Content cannot create a document (kind=no_document, request_id={request_id}, navigation_epoch={epoch}, url={failure_url})"
                    )));
                }
                if let Some(final_url) = webview.url() {
                    if let UrlDecision::Deny { reason } =
                        decide_url(page_profile, final_url.as_str())
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!("policy_denied: {reason}"),
                        ));
                    }
                }
                let still_loading = match load_grace {
                    _ if stalled.get() => true,
                    Some(grace) => {
                        let mut received = self.network_bytes_for(&traffic);
                        let mut quiet_since = Instant::now();
                        let silent = Cell::new(false);
                        let loaded = self.spin_until_loaded_until(
                            &loading,
                            grace,
                            WaitUntil::Load,
                            || {
                                let now = self.network_bytes_for(&traffic);
                                if now != received {
                                    received = now;
                                    quiet_since = Instant::now();
                                } else if quiet_since.elapsed() >= SILENT_AFTER_PARSING {
                                    // Scripts at work may still ask for more.
                                    let wait = Duration::from_millis(100);
                                    let idle = self.evaluate_until(loading.clone(), "1", wait);
                                    silent.set(idle.is_ok());
                                    quiet_since = Instant::now();
                                }
                                silent.get()
                            },
                            || true,
                        )?;
                        silent.get() || !loaded
                    }
                    None => false,
                };
                // Hypothese 11 (Fund 023): die Navigation nimmt dem View den
                // Zustand, den die Eingabezustellung braucht. show() wurde beim
                // Anlegen gerufen, nach load() aber nie wieder.
                // show() lief nur beim Anlegen; ohne Wiederholung nach der
                // Navigation stellt Servo keine synthetische Eingabe mehr zu
                // (Fund 023). Kein zusaetzlicher spin_event_loop hier: ein
                // Extra-Umlauf mitten in der Navigation bringt die
                // Ereignisreihenfolge durcheinander -- Touch verlor dabei sein
                // touchend.
                webview.show();
                webview.focus();
                let loaded_ms = goto_started.map(|t| t.elapsed().as_millis());
                if !text_only {
                    webview.paint();
                }
                delegate.text_only.set(false);
                self.spin_all_event_loops();
                // Complete is the load signal. Subresource scripts are waited
                // by waitForFunction / init scripts on the event loop; a
                // wall-clock sleep after every goto burned the 60s script
                // budget without observing script start.
                self.spin_all_event_loops();
                let painted_ms = goto_started.map(|t| t.elapsed().as_millis());
                self.run_init_scripts(&page_id)?;
                if let (Some(started), Some(loaded), Some(painted)) =
                    (goto_started, loaded_ms, painted_ms)
                {
                    if crate::supervisor::phase_trace_enabled() {
                        eprintln!("web-runtime: goto-trace loaded_ms={loaded} painted_ms={painted} init_ms={} url={url}",
                        started.elapsed().as_millis(),
                    );
                    }
                }
                let final_url = webview
                    .url()
                    .map(|u| u.to_string())
                    .unwrap_or_else(|| url.to_string());
                let current_request = delegate.current_main_frame_request.borrow().clone();
                let recorded = delegate.last_responses.borrow();
                let matched = response_for_request(&recorded, current_request.as_deref());
                let http = url.scheme() == "http" || url.scheme() == "https";
                let recorded_status = matched
                    .and_then(|row| row.get("status"))
                    .and_then(|value| value.as_u64());
                let status_text = matched
                    .and_then(|row| row.get("statusText"))
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_owned();
                let headers = matched
                    .and_then(|row| row.get("headers"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let recorded_failure = matched
                    .and_then(|row| row.pointer("/failure/errorText"))
                    .and_then(|value| value.as_str())
                    .map(str::to_owned);
                drop(recorded);
                if let Some(failure) = recorded_failure {
                    delegate.navigation_failure.borrow_mut().take();
                    return Err(io::Error::other(format!(
                        "navigation failed: {failure}"
                    )));
                }
                // CONNECT-tunneled fetches often never match last_responses, so a
                // missing recorded status is not proof of failure. A typed
                // terminal transport failure is rejected above; otherwise accept
                // a rendered document.
                //
                // A known response needs no document probe. For an unrecorded
                // HTTP response, return one boolean from the page instead of
                // copying its entire rendered text and HTML through JSValue.
                // A failed probe remains UNKNOWN, never proof of an empty page.
                if http
                    && recorded_status.is_none()
                    && matches!(
                        self.evaluate(webview.clone(), NAVIGATION_DOCUMENT_PROBE),
                        Ok(JSValue::Boolean(true))
                    )
                {
                    return Err(io::Error::other(format!(
                        "navigation failed: no HTTP response for {url}"
                    )));
                }
                let status = recorded_status.unwrap_or(200);
                Ok(json!({
                    "requestId": current_request,
                    "url": final_url,
                    "status": status,
                    "statusText": if status_text.is_empty() && status < 400 {
                        "OK".to_owned()
                    } else {
                        status_text
                    },
                    "ok": status < 400,
                    "headers": headers,
                    "stillLoading": still_loading,
                }))
            }
            "locator.click" => {
                let resolved = self.resolve_actionable(&params)?;
                let (dispatch, navigation_epoch) =
                    self.dispatch_locator_click(&params, &resolved)?;
                Ok(json!({ "dispatch": dispatch, "navigation_epoch": navigation_epoch }))
            }
            "locator.tap" => {
                let resolved = self.resolve_actionable(&params)?;
                let page_id = required_str(&params, "page")?;
                let (webview, delegate) = self.page(&page_id)?.clone();
                tap_at(
                    &webview,
                    &delegate,
                    resolved.x,
                    resolved.y,
                    resolved.width,
                    resolved.height,
                    || self.spin_all_event_loops(),
                )?;
                self.spin_all_event_loops();
                Ok(json!({}))
            }
            "page.touch.tap" => {
                let page_id = required_str(&params, "page")?;
                let x = params.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let y = params.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let (webview, delegate) = self.page(&page_id)?.clone();
                tap_at(&webview, &delegate, x, y, 0.0, 0.0, || {
                    self.spin_all_event_loops()
                })?;
                self.spin_all_event_loops();
                Ok(json!({}))
            }
            "locator.dblclick" => {
                let resolved = self.resolve_actionable(&params)?;
                let page_id = required_str(&params, "page")?;
                let (webview, delegate) = self.page(&page_id)?.clone();
                self.present_exclusively(&webview);
                click_at(
                    &webview,
                    &delegate,
                    resolved.x,
                    resolved.y,
                    resolved.width,
                    resolved.height,
                    || self.spin_all_event_loops(),
                )?;
                self.spin_all_event_loops();
                click_at(
                    &webview,
                    &delegate,
                    resolved.x,
                    resolved.y,
                    resolved.width,
                    resolved.height,
                    || self.spin_all_event_loops(),
                )?;
                self.spin_all_event_loops();
                let _ = self.locator_eval(
                    &params,
                    "nodes[0].dispatchEvent(new MouseEvent('dblclick', { bubbles: true })); return true",
                );
                Ok(json!({}))
            }
            "locator.fill" => {
                self.resolve_actionable(&params)?;
                let page_id = required_str(&params, "page")?;
                let value = required_str(&params, "value")?;
                let (webview, _) = self.page(&page_id)?.clone();
                self.present_exclusively(&webview);
                // fill_script focuses the field. Pointer input here is both
                // redundant work and an observable, unintended click.
                let selector = params
                    .get("selector")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let script = fill_script(&selector, &value);
                self.evaluate(webview, &script)?;
                Ok(json!({}))
            }
            "locator.innerText" => {
                let page_id = required_str(&params, "page")?;
                let selector = params
                    .get("selector")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let (webview, _) = self.page(&page_id)?.clone();
                match self.evaluate(webview, &inner_text_script(&selector))? {
                    JSValue::String(text) => Ok(json!({ "text": text })),
                    other => Err(io::Error::other(format!(
                        "innerText returned non-string: {other:?}"
                    ))),
                }
            }
            "page.evaluate" => {
                let page_id = required_str(&params, "page")?;
                let source = required_str(&params, "source")?;
                let (webview, delegate) = self.page(&page_id)?.clone();
                evaluate_serialized(self.evaluate_awaited(webview, &delegate, &source)?)
            }
            "page.structuredDom" => {
                let page_id = required_str(&params, "page")?;
                let request = params.get("request").ok_or_else(|| io::Error::other("missing request"))?;
                let (webview, _) = self.page(&page_id)?.clone();
                evaluate_serialized(self.evaluate_structured_dom(webview, request)?)
            }
            "page.waitForFunction" | "page.waitForBoolean" => {
                let page_id = required_str(&params, "page")?;
                let source = required_str(&params, "source")?;
                let (webview, delegate) = self.page(&page_id)?.clone();
                let timeout = if method == "page.waitForBoolean" {
                    let maximum = Duration::from_millis(
                        params
                            .get("timeout")
                            .and_then(|v| v.as_u64())
                            .ok_or_else(|| {
                                io::Error::new(
                                    io::ErrorKind::InvalidInput,
                                    "invalid Boolean wait timeout",
                                )
                            })?,
                    );
                    let deadline = params
                        .get("deadline_monotonic_ns")
                        .and_then(|v| v.as_u64())
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::InvalidInput,
                                "missing Boolean wait deadline",
                            )
                        })?;
                    crate::wait_contract::worker_remaining(
                        crate::wait_contract::monotonic_ns()?,
                        deadline,
                        maximum,
                    )
                } else {
                    call_timeout(&params)
                };
                self.wait_for_function_truthy(
                    webview,
                    &delegate,
                    &source,
                    timeout,
                    None,
                    method == "page.waitForBoolean",
                )
            }
            "page.frameWaitForFunction" => {
                let page_id = required_str(&params, "page")?;
                let index = params.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                let source = required_str(&params, "source")?;
                let (webview, delegate) = self.page(&page_id)?.clone();
                self.wait_for_function_truthy(
                    webview,
                    &delegate,
                    &source,
                    call_timeout(&params),
                    Some(index),
                    false,
                )
            }
            "browser.close" => {
                if let Some(browser_id) = params.get("browser").and_then(|value| value.as_str()) {
                    if let Some(ObjectLife::Live { generation, .. }) = self.browsers.get(browser_id)
                    {
                        let generation = *generation;
                        self.browsers
                            .insert(browser_id.to_owned(), ObjectLife::disposed(generation));
                    }
                    let owned: Vec<(String, u64)> = self
                        .contexts
                        .iter()
                        .filter_map(|(id, life)| match life {
                            ObjectLife::Live {
                                generation,
                                parent: Some(parent),
                            } if parent == browser_id => Some((id.clone(), *generation)),
                            _ => None,
                        })
                        .collect();
                    for (id, generation) in owned {
                        self.contexts
                            .insert(id.clone(), ObjectLife::Disposed { generation });
                        self.retire_bundle(&id);
                        self.session_contexts.retain(|_, context| context != &id);
                    }
                    self.dispose_pages_owned_by_browser(browser_id);
                } else {
                    self.dispose_all_pages();
                }
                Ok(json!({}))
            }
            "page.close" => {
                let page_id = required_str(&params, "page")?;
                self.dispose_page(&page_id);
                Ok(json!({}))
            }
            "session.closePage" => {
                let page_id = required_str(&params, "page")?;
                self.dispose_page(&page_id);
                Ok(json!({}))
            }
            "page.isClosed" => {
                let page_id = required_str(&params, "page")?;
                let closed = !matches!(self.pages.get(&page_id), Some(PageSlot::Live { .. }));
                Ok(json!({ "closed": closed }))
            }
            "page.url" => {
                let page_id = required_str(&params, "page")?;
                let (webview, _) = self.page(&page_id)?.clone();
                Ok(json!({
                    "url": webview.url().map(|url| url.to_string()).unwrap_or_default()
                }))
            }
            "page.title" => {
                let page_id = required_str(&params, "page")?;
                let (webview, _) = self.page(&page_id)?.clone();
                match self.evaluate(webview, "document.title")? {
                    JSValue::String(title) => Ok(json!({ "title": title })),
                    other => Ok(json!({ "title": format!("{other:?}") })),
                }
            }
            "page.content" => {
                let page_id = required_str(&params, "page")?;
                let (webview, _) = self.page(&page_id)?.clone();
                // For a reader the page is what its author wrote; a page that is
                // set aside keeps the marks by which its elements are found.
                let source = if params.get("for_reader") == Some(&json!(true)) {
                    format!("{}(document.documentElement)", greppy_web_client::NODE_HTML_JS)
                } else {
                    "document.documentElement.outerHTML".to_owned()
                };
                match self.evaluate(webview, &source)? {
                    JSValue::String(html) => Ok(json!({ "html": html })),
                    other => Err(io::Error::other(format!("content returned {other:?}"))),
                }
            }
            "page.showFile" => {
                let page_id = required_str(&params, "page")?;
                self.show_file(&page_id, &params)?;
                Ok(json!({}))
            }
            "page.textToFile" => {
                let page_id = required_str(&params, "page")?;
                if let Some(file) = self.unread_file(&page_id)? {
                    return Ok(json!({ "unread_file": file }));
                }
                let path = PathBuf::from(required_str(&params, "path")?);
                let capability = required_str(&params, "capability")?;
                authorize_text_transfer(
                    &path,
                    &capability,
                    &self.transfer_capability,
                    &self.transfer_root,
                )?;
                let max_bytes = params
                    .get("max_bytes")
                    .and_then(serde_json::Value::as_u64)
                    .ok_or_else(|| io::Error::other("page.textToFile requires max_bytes"))?;
                let (webview, _) = self.page(&page_id)?.clone();
                let text = match self.evaluate(
                    webview,
                    concat!(
                        "(function(){",
                        include_str!("../../../web-client/src/deep-dom.js"),
                        "return document.body ? greppyText(document.body) : \"\"; })()"
                    ),
                )? {
                    JSValue::String(text) => text,
                    other => return Err(io::Error::other(format!("text returned {other:?}"))),
                };
                let bytes = text.as_bytes();
                if bytes.len() as u64 > max_bytes {
                    return Err(io::Error::other(format!(
                        "resource_limit: artifact limit exceeded ({} > {max_bytes})",
                        bytes.len()
                    )));
                }
                let write_result = (|| {
                    let mut file = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)?;
                    std::io::Write::write_all(&mut file, bytes)?;
                    file.sync_all()?;
                    let mut permissions = file.metadata()?.permissions();
                    permissions.set_readonly(true);
                    std::fs::set_permissions(&path, permissions)?;
                    Ok::<_, io::Error>(())
                })();
                if let Err(error) = write_result {
                    let _ = std::fs::remove_file(&path);
                    return Err(error);
                }
                Ok(json!({
                    "byte_count": bytes.len(),
                    "digest": crate::artifacts::hex_sha256(bytes),
                }))
            }
            "page.take_navigation_failure" => {
                let page_id = required_str(&params, "page")?;
                let expected_epoch = params
                    .get("navigation_epoch")
                    .and_then(serde_json::Value::as_u64);
                let (_, delegate) = self.page(&page_id)?.clone();
                let matches_action = delegate
                    .navigation_failure
                    .borrow()
                    .as_ref()
                    .and_then(|failure| failure.get("navigationEpoch"))
                    .and_then(serde_json::Value::as_u64)
                    == expected_epoch;
                let failure = matches_action
                    .then(|| delegate.navigation_failure.borrow_mut().take())
                    .flatten();
                Ok(json!({ "failure": failure }))
            }
            "page.observe" => {
                let page_id = required_str(&params, "page")?;
                let snapshot = params.get("snapshot").and_then(|value| value.as_str());
                let expected_snapshot = params.get("expected_snapshot").and_then(|value| value.as_str());
                let first = params
                    .get("ref_first")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0);
                let last = params
                    .get("ref_last")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0);
                let (webview, delegate) = self.page(&page_id)?.clone();
                if let Some(failure) = delegate.navigation_failure.borrow_mut().take() {
                    let request_id = failure.get("requestId").and_then(|value| value.as_str()).unwrap_or("unknown");
                    let url = failure.get("url").and_then(|value| value.as_str()).unwrap_or("unknown");
                    let error = failure.get("errorText").and_then(|value| value.as_str()).unwrap_or("transport failure");
                    let kind = failure.get("kind").and_then(|value| value.as_str()).unwrap_or("transport");
                    let error = explain_dns_failure(error);
                    let detail = format!(
                        "navigation failed: {error} (kind={kind}, request_id={request_id}, url={url})"
                    );
                    return Err(io::Error::other(if kind == "policy_denied" {
                        format!("policy_denied: {detail}")
                    } else {
                        detail
                    }));
                }
                if let Some(file) = self.unread_file(&page_id)? {
                    return Ok(json!({ "unread_file": file }));
                }
                // Read/research only need this metadata before their existing
                // bounded text transfer. Do not build an unused observation
                // (layout text, headings, links, scopes and refs) for them.
                if params.get("metadata_only").and_then(|value| value.as_bool()) == Some(true) {
                    // `location` refuses to answer while another document takes over.
                    return match self.evaluate(
                        webview,
                        "JSON.stringify({url: document.URL, title: document.title})",
                    )? {
                        JSValue::String(encoded) => serde_json::from_str(&encoded)
                            .map(|state| delegate.with_refused_content(state))
                            .map_err(|error| io::Error::other(format!("page metadata json: {error}"))),
                        other => Err(io::Error::other(format!("page metadata returned {other:?}"))),
                    };
                }
                let query = params.get("query").and_then(|value| value.as_str());
                let include_html = params
                    .get("include_html")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false);
                match self.evaluate(
                    webview,
                    &observe_script(snapshot, first, last, query, include_html, expected_snapshot),
                )? {
                    JSValue::String(text) => serde_json::from_str(&text)
                        .map(|state| delegate.with_refused_content(state))
                        .map_err(|error| io::Error::other(format!("observe json: {error}"))),
                    JSValue::Object(values) => Ok(jsvalue_to_json(JSValue::Object(values))),
                    other => Err(io::Error::other(format!("observe returned {other:?}"))),
                }
            }
            "page.screenshot" => {
                let page_id = required_str(&params, "page")?;
                let (webview, delegate) = self.page(&page_id)?.clone();
                let clip = params.get("clip").and_then(|value| {
                    if !value.is_object() {
                        return None;
                    }
                    let x = value
                        .get("x")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0)
                        .max(0.0) as u32;
                    let y = value
                        .get("y")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0)
                        .max(0.0) as u32;
                    let width = value
                        .get("width")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(1.0)
                        .max(1.0) as u32;
                    let height = value
                        .get("height")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(1.0)
                        .max(1.0) as u32;
                    Some((x, y, width, height))
                });
                // renderComplete: the agent explicitly asks for the finished
                // rendering — Servo's readiness machine (load fired, every
                // image and web font in) instead of the instant framebuffer.
                // The default answers "what does the page look like NOW".
                let png = if params
                    .get("renderComplete")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false)
                {
                    self.screenshot_png_render_complete(
                        &webview,
                        &delegate.rendering_context,
                        &delegate.wake,
                        clip,
                    )?
                } else {
                    self.screenshot_png(&webview, &delegate.rendering_context, clip)?
                };
                screenshot_engine_result(&png)
            }
            "locator.inspect" => {
                let attrs = params
                    .get("attrs")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let html = params
                    .get("html")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let describe = greppy_web_client::DESCRIBE_NODE_JS;
                let node_html = greppy_web_client::NODE_HTML_JS;
                let source = format!(
                    "var describe = {describe}; var out = {{ count: 1, node: describe(nodes[0], {attrs}) }}; if ({html}) out.html = {node_html}(nodes[0]).slice(0, 20000); return out;"
                );
                Ok(
                    json!({ "serialized": serialize_jsvalue(self.locator_eval(&params, &source)?)? }),
                )
            }
            "locator.count" => {
                let page_id = required_str(&params, "page")?;
                let selector = params
                    .get("selector")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let (webview, _) = self.page(&page_id)?.clone();
                let script = format!(
                    "(function(selector) {{ {SELECTOR_RUNTIME} return greppyResolveNodes(selector).length; }})({selector})"
                );
                match self.evaluate(webview, &script)? {
                    JSValue::Number(count) => Ok(json!({ "count": count as u64 })),
                    other => Err(io::Error::other(format!("count returned {other:?}"))),
                }
            }
            "locator.isVisible" => {
                let page_id = required_str(&params, "page")?;
                let selector = params
                    .get("selector")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let (webview, _) = self.page(&page_id)?.clone();
                match self.evaluate(webview, &resolve_script(&selector))? {
                    JSValue::Object(values) => {
                        let count = number_field(&values, "count").unwrap_or(0.0);
                        let visible = bool_field(&values, "visible").unwrap_or_else(|_| {
                            let width = number_field(&values, "width").unwrap_or(0.0);
                            let height = number_field(&values, "height").unwrap_or(0.0);
                            count == 1.0 && width > 0.0 && height > 0.0
                        });
                        Ok(json!({ "visible": count == 1.0 && visible }))
                    }
                    _ => Ok(json!({ "visible": false })),
                }
            }
            "locator.waitFor" => {
                let _ = self.resolve_actionable(&params)?;
                Ok(json!({}))
            }
            "locator.hover" => {
                let resolved = self.resolve_actionable(&params)?;
                let page_id = required_str(&params, "page")?;
                let (webview, delegate) = self.page(&page_id)?.clone();
                hover_at(
                    &webview,
                    &delegate,
                    resolved.x,
                    resolved.y,
                    resolved.width,
                    resolved.height,
                    &mut || self.spin_all_event_loops(),
                )?;
                self.spin_all_event_loops();
                Ok(json!({}))
            }
            "locator.check" | "locator.uncheck" => {
                let resolved = self.resolve_actionable(&params)?;
                let checked = method == "locator.check";
                let current = self.locator_checked_state(&params)?;
                if current == checked {
                    return Ok(json!({ "dispatch": "noop" }));
                }
                // A checkbox transition is an activation, not a property
                // assignment. Reuse the same acknowledged native click path
                // as `locator.click` so click/input/change and framework
                // handlers all observe one real transition (Fund 033).
                let (dispatch, navigation_epoch) =
                    self.dispatch_locator_click(&params, &resolved)?;
                let actual = self.locator_checked_state(&params)?;
                if actual != checked {
                    return Err(io::Error::other(format!(
                        "checkbox activation did not produce the requested state: expected checked={checked}, observed checked={actual}"
                    )));
                }
                Ok(json!({ "dispatch": dispatch, "navigation_epoch": navigation_epoch }))
            }
            "locator.selectOption" => {
                let _ = self.resolve_actionable(&params)?;
                let value = required_str(&params, "value")?;
                let value = serde_json::to_string(&value).map_err(io::Error::other)?;
                // Re-resolve through locator_eval so document-bound refs are
                // checked again immediately before the selection is applied.
                let result = self.locator_eval(&params, &format!(
                    "{SELECT_CHOICES_RUNTIME}\n{SELECT_OPTION_RUNTIME}\nreturn greppySelectOption(nodes[0], {value});"
                ))?;
                match result {
                    JSValue::Boolean(true) => Ok(json!({})),
                    _ => Err(io::Error::other(
                        "SELECTION_NOT_APPLIED: selection did not produce a verified result",
                    )),
                }
            }
            "locator.inputValue" => {
                match self.locator_eval(&params, "return String(nodes[0].value || '')")? {
                    JSValue::String(value) => Ok(json!({ "value": value })),
                    other => Ok(json!({ "value": format!("{other:?}") })),
                }
            }
            "locator.getAttribute" => {
                let name = required_str(&params, "name")?;
                let name_json = serde_json::to_string(&name).map_err(io::Error::other)?;
                match self.locator_eval(
                    &params,
                    &format!("return nodes[0].getAttribute({name_json})"),
                )? {
                    JSValue::String(value) => Ok(json!({ "value": value })),
                    JSValue::Null => Ok(json!({ "value": serde_json::Value::Null })),
                    other => Ok(json!({ "value": format!("{other:?}") })),
                }
            }
            "locator.isChecked" => match self.locator_eval(&params, "return !!nodes[0].checked")? {
                JSValue::Boolean(value) => Ok(json!({ "checked": value })),
                _ => Ok(json!({ "checked": false })),
            },
            "locator.isEnabled" => match self.locator_eval(
                &params,
                "return !(nodes[0].disabled || nodes[0].getAttribute('aria-disabled') === 'true')",
            )? {
                JSValue::Boolean(value) => Ok(json!({ "enabled": value })),
                _ => Ok(json!({ "enabled": false })),
            },
            "locator.isDisabled" => match self.locator_eval(
                &params,
                "return !!(nodes[0].disabled || nodes[0].getAttribute('aria-disabled') === 'true')",
            )? {
                JSValue::Boolean(value) => Ok(json!({ "disabled": value })),
                _ => Ok(json!({ "disabled": false })),
            },
            "locator.isHidden" => {
                let visible = self.handle("locator.isVisible", params)?;
                Ok(
                    json!({ "hidden": !visible.get("visible").and_then(|v| v.as_bool()).unwrap_or(false) }),
                )
            }
            "locator.innerHTML" => {
                match self.locator_eval(&params, "return String(nodes[0].innerHTML || '')")? {
                    JSValue::String(html) => Ok(json!({ "html": html })),
                    other => Ok(json!({ "html": format!("{other:?}") })),
                }
            }
            "locator.focus" => {
                let started = Instant::now();
                let patience = absent_patience(&params).unwrap_or_default();
                loop {
                    let answer = self.locator_eval(
                        &params,
                        "(greppyFocusable(nodes[0])).focus(); return true",
                    );
                    match answer {
                        Err(error)
                            if error.to_string().contains("expected 1 node, got 0")
                                && started.elapsed() < patience =>
                        {
                            let (webview, _) = self.page(&required_str(&params, "page")?)?.clone();
                            let wake = self.wake_for_webview(&webview);
                            self.spin_until_on(&wake, Duration::from_millis(100), || false)?;
                        }
                        answer => {
                            answer?;
                            break;
                        }
                    }
                }
                Ok(json!({}))
            }
            "locator.blur" => {
                self.locator_eval(&params, "nodes[0].blur(); return true")?;
                Ok(json!({}))
            }
            "locator.boundingBox" => {
                let resolved = self.resolve_actionable(&params)?;
                Ok(json!({
                    "x": resolved.x,
                    "y": resolved.y,
                    "width": resolved.width,
                    "height": resolved.height,
                }))
            }
            "locator.screenshot" => {
                let resolved = self.resolve_actionable(&params)?;
                let page_id = required_str(&params, "page")?;
                let (webview, delegate) = self.page(&page_id)?.clone();
                let clip = Some((
                    resolved.x.max(0.0) as u32,
                    resolved.y.max(0.0) as u32,
                    resolved.width.max(1.0) as u32,
                    resolved.height.max(1.0) as u32,
                ));
                let png = self.screenshot_png(&webview, &delegate.rendering_context, clip)?;
                screenshot_engine_result(&png)
            }
            "locator.allTextContents" => {
                let page_id = required_str(&params, "page")?;
                let selector = params
                    .get("selector")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let (webview, _) = self.page(&page_id)?.clone();
                // Those that a click would take, or all.
                let clicked = params.get("clicked").and_then(|value| value.as_bool()) == Some(true);
                let nodes = if clicked { "greppyResolveOne(selector)" } else { "greppyResolveNodes(selector)" };
                let source = format!(
                    "(function(selector) {{ {SELECTOR_RUNTIME} return ({nodes}).map(function(el) {{ return ((el.innerText || el.textContent || '') + '').trim(); }}); }})({selector})"
                );
                Ok(json!({ "values": jsvalue_to_json(self.evaluate(webview, &source)?) }))
            }
            "locator.evaluate" => {
                let source = required_str(&params, "source")?;
                let page_id = required_str(&params, "page")?;
                let selector = params
                    .get("selector")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let (webview, _) = self.page(&page_id)?.clone();
                let script = format!(
                    "(function(selector, source) {{ {SELECTOR_RUNTIME} var nodes = greppyResolveNodes(selector); if (nodes.length !== 1) throw new Error('strict mode'); return (0, eval)('(' + source + ')')(nodes[0]); }})({selector}, {})",
                    serde_json::to_string(&source).map_err(io::Error::other)?
                );
                evaluate_serialized(self.evaluate(webview, &script)?)
            }
            "locator.nothingChosen" => {
                let nothing = self.locator_eval(&params, crate::consent::NOTHING_CHOSEN_JS)?;
                Ok(json!({ "nothing": matches!(nothing, JSValue::Boolean(true)) }))
            }
            "locator.evaluateAll" => {
                let source = required_str(&params, "source")?;
                let page_id = required_str(&params, "page")?;
                let selector = params
                    .get("selector")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let (webview, _) = self.page(&page_id)?.clone();
                let script = format!(
                    "(function(selector, source) {{ {SELECTOR_RUNTIME} var nodes = greppyResolveNodes(selector); return (0, eval)('(' + source + ')')(nodes); }})({selector}, {})",
                    serde_json::to_string(&source).map_err(io::Error::other)?
                );
                evaluate_serialized(self.evaluate(webview, &script)?)
            }
            "locator.dispatchEvent" => {
                let event = required_str(&params, "event")?;
                let event_json = serde_json::to_string(&event).map_err(io::Error::other)?;
                self.locator_eval(
                    &params,
                    &format!(
                        "nodes[0].dispatchEvent(new Event({event_json}, {{ bubbles: true }})); return true"
                    ),
                )?;
                Ok(json!({}))
            }
            "locator.isEditable" => match self.locator_eval(
                &params,
                "return !nodes[0].disabled && (nodes[0].isContentEditable || 'value' in nodes[0])",
            )? {
                JSValue::Boolean(value) => Ok(json!({ "editable": value })),
                _ => Ok(json!({ "editable": false })),
            },
            "locator.scrollIntoViewIfNeeded" => {
                self.locator_eval(&params, "nodes[0].scrollIntoView(); return true")?;
                Ok(json!({}))
            }
            "locator.selectText" => {
                self.locator_eval(
                    &params,
                    "if (nodes[0].select) { nodes[0].select(); } else if (nodes[0].setSelectionRange && typeof nodes[0].value === 'string') { nodes[0].setSelectionRange(0, nodes[0].value.length); } return true",
                )?;
                Ok(json!({}))
            }
            "page.setExtraHTTPHeaders" => {
                let page_id = required_str(&params, "page")?;
                let headers = params
                    .get("headers")
                    .and_then(|value| value.as_object())
                    .cloned()
                    .unwrap_or_default();
                let stored: Vec<(String, String)> = headers
                    .into_iter()
                    .filter_map(|(name, value)| {
                        value.as_str().map(|value| (name, value.to_owned()))
                    })
                    .collect();
                self.page(&page_id)?.1.extra_headers.replace(stored);
                Ok(json!({}))
            }
            "page.addScriptTag" => {
                let page_id = required_str(&params, "page")?;
                let content = params
                    .get("content")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let src = params
                    .get("url")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let (webview, _) = self.page(&page_id)?.clone();
                let script = format!(
                    "(function(content, src) {{ var el = document.createElement('script'); if (src) el.src = src; else el.text = content; (document.head || document.documentElement).appendChild(el); return true; }})({}, {})",
                    serde_json::to_string(&content).map_err(io::Error::other)?,
                    serde_json::to_string(&src).map_err(io::Error::other)?
                );
                self.evaluate(webview, &script)?;
                Ok(json!({}))
            }
            "page.addStyleTag" => {
                let page_id = required_str(&params, "page")?;
                let content = params
                    .get("content")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let (webview, _) = self.page(&page_id)?.clone();
                let script = format!(
                    "(function(css) {{ var el = document.createElement('style'); el.textContent = css; (document.head || document.documentElement).appendChild(el); return true; }})({})",
                    serde_json::to_string(&content).map_err(io::Error::other)?
                );
                self.evaluate(webview, &script)?;
                Ok(json!({}))
            }
            "page.setContent" => {
                let page_id = required_str(&params, "page")?;
                let html = required_str(&params, "html")?;
                let (webview, _) = self.page(&page_id)?.clone();
                let source = format!(
                    "(function(html) {{ document.open(); document.write(html); document.close(); return document.documentElement.outerHTML.length; }})({})",
                    serde_json::to_string(&html).map_err(io::Error::other)?
                );
                self.evaluate(webview.clone(), &source)?;
                webview.paint();
                self.spin_all_event_loops();
                self.run_init_scripts(&page_id)?;
                Ok(json!({}))
            }
            "page.reload" => {
                let page_id = required_str(&params, "page")?;
                let (webview, _) = self.page(&page_id)?.clone();
                let url = webview
                    .url()
                    .ok_or_else(|| io::Error::other("page has no url to reload"))?;
                let mut goto_params = json!({ "page": page_id, "url": url.as_str() });
                if let Some(timeout) = params.get("timeout") {
                    goto_params["timeout"] = timeout.clone();
                }
                if let Some(wait_until) = params.get("waitUntil") {
                    goto_params["waitUntil"] = wait_until.clone();
                }
                self.handle("page.goto", goto_params)
            }
            "page.waitForLoadState" => {
                let page_id = required_str(&params, "page")?;
                let (webview, _) = self.page(&page_id)?.clone();
                let loading = webview.clone();
                let until = WaitUntil::from_params(&params)?;
                if !self.spin_until_loaded_until(
                    &loading,
                    call_timeout(&params),
                    until,
                    || false,
                    || true,
                )? {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for load state",
                    ));
                }
                Ok(json!({}))
            }
            // A new tab starts with an empty, finished document, so its load
            // state says nothing about the page that is on its way.
            "page.waitForOpened" => {
                let page_id = required_str(&params, "page")?;
                let (webview, _) = self.page(&page_id)?.clone();
                let started = Instant::now();
                let timeout = call_timeout(&params);
                loop {
                    let left = timeout.saturating_sub(started.elapsed());
                    let shown = match self.evaluate_until(
                        webview.clone(),
                        "location.href + ' ' + document.readyState",
                        left.max(Duration::from_millis(50)),
                    ) {
                        Ok(JSValue::String(shown)) => shown,
                        // The document was replaced meanwhile.
                        _ => String::new(),
                    };
                    let empty = shown.starts_with("about:blank ");
                    let on_its_way = webview
                        .url()
                        .is_some_and(|url| url.as_str() != "about:blank");
                    let waited = started.elapsed();
                    if shown.ends_with(" complete")
                        && (!empty || (!on_its_way && waited > Duration::from_millis(500)))
                    {
                        break;
                    }
                    if self.parent_dead() {
                        return Err(Self::parent_gone());
                    }
                    if waited > timeout {
                        break;
                    }
                    self.spin_all_event_loops();
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(json!({}))
            }
            "page.keyboard.type" => {
                let page_id = required_str(&params, "page")?;
                let text = required_str(&params, "text")?;
                let (webview, _) = self.page(&page_id)?.clone();
                let source = format!(
                    "(function(text) {{ {KEYBOARD_RUNTIME} greppyType(greppyActive(), text); return true; }})({})",
                    serde_json::to_string(&text).map_err(io::Error::other)?
                );
                self.evaluate(webview, &source)?;
                Ok(json!({}))
            }
            "page.keyboard.insertText" => {
                let page_id = required_str(&params, "page")?;
                let text = required_str(&params, "text")?;
                let (webview, _) = self.page(&page_id)?.clone();
                let source = format!(
                    "(function(text) {{ {KEYBOARD_RUNTIME} greppyInsertText(greppyActive(), text); return true; }})({})",
                    serde_json::to_string(&text).map_err(io::Error::other)?
                );
                self.evaluate(webview, &source)?;
                Ok(json!({}))
            }
            "page.scrollBy" => {
                let page_id = required_str(&params, "page")?;
                let delta = params.get("deltaY").and_then(|v| v.as_i64()).unwrap_or(0);
                let (webview, _) = self.page(&page_id)?.clone();
                // Many applications keep the document still and scroll a part.
                let source = format!(
                    "(function(by) {{
                      var before = window.scrollY;
                      window.scrollBy(0, by);
                      if (window.scrollY !== before) return window.scrollY;
                      for (var n = document.elementFromPoint(innerWidth / 2, innerHeight / 2); n; n = n.parentElement) {{
                        if (n.scrollHeight <= n.clientHeight + 1 || !/auto|scroll/.test(getComputedStyle(n).overflowY)) continue;
                        var at = n.scrollTop;
                        n.scrollTop = at + by;
                        if (n.scrollTop !== at) return n.scrollTop;
                      }}
                      return window.scrollY;
                    }})({delta})"
                );
                Ok(json!({ "scrollY": jsvalue_to_json(self.evaluate(webview, &source)?) }))
            }
            "page.keyboard.press" => {
                let page_id = required_str(&params, "page")?;
                let key = required_str(&params, "key")?;
                let (webview, _) = self.page(&page_id)?.clone();
                let source = format!(
                    "(function(key) {{ {KEYBOARD_RUNTIME} greppyPress(greppyActive(), key); return true; }})({})",
                    serde_json::to_string(&key).map_err(io::Error::other)?
                );
                self.evaluate(webview.clone(), &source)?;
                Ok(json!({}))
            }
            "page.keyboard.down" => {
                let page_id = required_str(&params, "page")?;
                let key = required_str(&params, "key")?;
                let (webview, _) = self.page(&page_id)?.clone();
                let source = format!(
                    "(function(key) {{ {KEYBOARD_RUNTIME} greppyDown(greppyActive(), key); return true; }})({})",
                    serde_json::to_string(&key).map_err(io::Error::other)?
                );
                self.evaluate(webview, &source)?;
                Ok(json!({}))
            }
            "page.keyboard.up" => {
                let page_id = required_str(&params, "page")?;
                let key = required_str(&params, "key")?;
                let (webview, _) = self.page(&page_id)?.clone();
                let source = format!(
                    "(function(key) {{ {KEYBOARD_RUNTIME} greppyUp(greppyActive(), key); return true; }})({})",
                    serde_json::to_string(&key).map_err(io::Error::other)?
                );
                self.evaluate(webview, &source)?;
                Ok(json!({}))
            }
            "page.setDialogPolicy" => {
                let page_id = required_str(&params, "page")?;
                let action = params
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("accept");
                let delegate = &self.page(&page_id)?.1;
                *delegate.dialog_action.borrow_mut() = if action == "dismiss" {
                    DialogAction::Dismiss
                } else {
                    DialogAction::Accept
                };
                delegate.prompt_text.replace(
                    params
                        .get("prompt")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned),
                );
                Ok(json!({}))
            }
            "page.dialogs" => {
                let page_id = required_str(&params, "page")?;
                let consume = params
                    .get("consume")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false);
                let dialogs = if consume {
                    self.page(&page_id)?
                        .1
                        .last_dialogs
                        .borrow_mut()
                        .drain(..)
                        .collect::<Vec<_>>()
                } else {
                    self.page(&page_id)?.1.last_dialogs.borrow().clone()
                };
                Ok(json!({ "dialogs": dialogs }))
            }
            "page.recordUsage" => {
                let page_id = required_str(&params, "page")?;
                let delegate = &self.page(&page_id)?.1;
                let mut usage = crate::record_usage::RecordUsage::from_rows(
                    &delegate.last_console.borrow(),
                    &delegate.downloads.borrow(),
                    &delegate.last_responses.borrow(),
                );
                // The log keeps the answers of every page before; the limit is
                // one for each page.
                usage.network_bytes = delegate.observed_network.get();
                if delegate.last_console.borrow().overflowed() ||
                    delegate.downloads.borrow().overflowed() ||
                    delegate.requests.borrow().overflowed() ||
                    delegate.last_responses.borrow().overflowed() {
                    usage.retention_overflow = true;
                }
                serde_json::to_value(usage).map_err(io::Error::other)
            }
            "page.consoleMessages" => {
                let page_id = required_str(&params, "page")?;
                let console = self.page(&page_id)?.1.last_console.borrow();
                Ok(json!({
                    "messages": console.snapshot()?,
                    "dropped": console.dropped(),
                    "sequences": console.sequences(),
                    "last_sequence": console.event_cursor(),
                }))
            }
            "page.clearConsoleMessages" => {
                let page_id = required_str(&params, "page")?;
                self.page(&page_id)?.1.last_console.borrow_mut().clear();
                Ok(json!({}))
            }
            "page.clearPageErrors" => {
                let page_id = required_str(&params, "page")?;
                self.page(&page_id)?
                    .1
                    .last_console
                    .borrow_mut()
                    .retain(|row| {
                        row.get("type").and_then(|value| value.as_str()) != Some("error")
                    });
                Ok(json!({}))
            }
            "page.fileChoosers" => {
                let page_id = required_str(&params, "page")?;
                let consume = params
                    .get("consume")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false);
                let choosers = if consume {
                    self.page(&page_id)?
                        .1
                        .last_file_choosers
                        .borrow_mut()
                        .drain(..)
                        .collect::<Vec<_>>()
                } else {
                    self.page(&page_id)?.1.last_file_choosers.borrow().clone()
                };
                Ok(json!({ "choosers": choosers }))
            }
            "context.close" => {
                if let Some(context_id) = params.get("context").and_then(|value| value.as_str()) {
                    if let Some(ObjectLife::Live { generation, .. }) = self.contexts.get(context_id)
                    {
                        let generation = *generation;
                        self.contexts
                            .insert(context_id.to_owned(), ObjectLife::Disposed { generation });
                    }
                    self.dispose_pages_owned_by_context(context_id);
                    self.retire_bundle(context_id);
                    self.session_contexts.retain(|_, context| context != context_id);
                }
                Ok(json!({}))
            }
            "page.addRoute" => {
                let page_id = required_str(&params, "page")?;
                let pattern = required_str(&params, "pattern")?;
                let action = params
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("continue")
                    .to_owned();
                let body = match params.get("bodyBase64").and_then(|value| value.as_str()) {
                    Some(b64) if !b64.is_empty() => base64_decode(b64)?,
                    Some(_) => Vec::new(),
                    None => {
                        if params.get("body").is_some() {
                            return Err(io::Error::other(
                                "fulfill body must be bodyBase64; UTF-8 strings are not a canonical body",
                            ));
                        }
                        Vec::new()
                    }
                };
                let status = params.get("status").and_then(|v| v.as_u64()).unwrap_or(200) as u16;
                let content_type = params
                    .get("contentType")
                    .and_then(|value| value.as_str())
                    .unwrap_or("text/html")
                    .to_owned();
                let continue_headers = params
                    .get("headers")
                    .and_then(|value| value.as_object())
                    .map(|object| {
                        object
                            .iter()
                            .filter_map(|(name, value)| {
                                value.as_str().map(|value| (name.clone(), value.to_owned()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                self.page(&page_id)?.1.routes.borrow_mut().push(RouteRule {
                    pattern,
                    action,
                    body,
                    status,
                    content_type,
                    continue_headers,
                });
                Ok(json!({}))
            }
            "page.unroute" => {
                let page_id = required_str(&params, "page")?;
                let pattern = required_str(&params, "pattern")?;
                self.page(&page_id)?
                    .1
                    .routes
                    .borrow_mut()
                    .retain(|rule| rule.pattern != pattern);
                Ok(json!({}))
            }
            "page.unrouteAll" => {
                let page_id = required_str(&params, "page")?;
                self.page(&page_id)?.1.routes.borrow_mut().clear();
                Ok(json!({}))
            }
            "page.setInputFiles" => {
                let page_id = required_str(&params, "page")?;
                let selector = params
                    .get("selector")
                    .and_then(|v| v.as_str())
                    .unwrap_or("#file")
                    .to_owned();
                let files = params
                    .get("files")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let mut paths: Vec<std::path::PathBuf> = Vec::new();
                for value in &files {
                    let raw = value.as_str().ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "setInputFiles requires path strings",
                        )
                    })?;
                    let path = confine_worker_path(Path::new(raw))?;
                    std::fs::read(&path).map_err(|error| {
                        io::Error::new(
                            error.kind(),
                            format!("setInputFiles cannot read {}: {error}", path.display()),
                        )
                    })?;
                    paths.push(path);
                }
                self.page(&page_id)?.1.file_paths.replace(paths);
                self.assign_pending_files(&page_id, &selector)
            }
            "page.waitForRequest" => {
                let page_id = required_str(&params, "page")?;
                let needle = params
                    .get("needle")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_owned();
                let (webview, delegate) = self.page(&page_id)?.clone();
                let hit = self.wait_for_recorded(
                    &webview,
                    call_timeout(&params),
                    "timeout: waitForRequest",
                    || {
                        delegate
                            .requests
                            .borrow()
                            .iter()
                            .any(|rec| recorded_url_contains(rec, &needle))
                    },
                    || {
                        delegate
                            .requests
                            .borrow()
                            .iter()
                            .find(|rec| recorded_url_contains(rec, &needle))
                            .cloned()
                    },
                )?;
                Ok(json!({ "request": crate::daemon::redact_json(hit) }))
            }
            "page.waitForResponse" => {
                let page_id = required_str(&params, "page")?;
                let needle = params
                    .get("needle")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_owned();
                let (webview, delegate) = self.page(&page_id)?.clone();
                let hit = self.wait_for_recorded(
                    &webview,
                    call_timeout(&params),
                    "timeout: waitForResponse",
                    || {
                        delegate
                            .last_responses
                            .borrow()
                            .iter()
                            .any(|rec| recorded_url_contains(rec, &needle))
                    },
                    || {
                        delegate
                            .last_responses
                            .borrow()
                            .iter()
                            .find(|rec| recorded_url_contains(rec, &needle))
                            .cloned()
                    },
                )?;
                Ok(json!({ "response": hit }))
            }
            "page.waitForDownload" => {
                let page_id = required_str(&params, "page")?;
                let (webview, delegate) = self.page(&page_id)?.clone();
                let hit = self.wait_for_recorded(
                    &webview,
                    call_timeout(&params),
                    "timeout: waitForEvent download",
                    || !delegate.downloads.borrow().is_empty(),
                    || delegate.downloads.borrow().first().cloned(),
                )?;
                Ok(json!({ "download": hit }))
            }
            "page.waitForFileChooser" => {
                let page_id = required_str(&params, "page")?;
                let (webview, delegate) = self.page(&page_id)?.clone();
                let hit = self.wait_for_recorded(
                    &webview,
                    call_timeout(&params),
                    "timeout: waitForEvent filechooser",
                    || !delegate.last_file_choosers.borrow().is_empty(),
                    || {
                        let mut choosers = delegate.last_file_choosers.borrow_mut();
                        if choosers.is_empty() {
                            None
                        } else {
                            Some(choosers.remove(0))
                        }
                    },
                )?;
                Ok(json!({ "chooser": hit }))
            }
            "page.networkBaseline" => {
                let page_id = required_str(&params, "page")?;
                let delegate = &self.page(&page_id)?.1;
                let responses = delegate.last_responses.borrow();
                let finished: HashSet<&str> = responses.snapshot()?.iter()
                    .filter_map(|row| row.get("requestId").and_then(|id| id.as_str())).collect();
                let seen = delegate.requests.borrow().snapshot()?.iter().map(|row| {
                    let id = row.get("requestId").and_then(|id| id.as_str()).unwrap_or("");
                    let failed = row.get("failure").is_some_and(|failure| !failure.is_null());
                    json!({ "id": id, "failed": failed, "finished": finished.contains(id) })
                }).collect::<Vec<_>>();
                Ok(json!({ "seen": seen }))
            }
            "page.requests" => {
                let page_id = required_str(&params, "page")?;
                let delegate = &self.page(&page_id)?.1;
                let retained = delegate.requests.borrow().len();
                let dropped = delegate.dropped_requests.get();
                if params.get("documents_only").and_then(|value| value.as_bool()) == Some(true) {
                    // The log is that of every page before as well.
                    let requests = delegate.requests.borrow();
                    let documents = requests.snapshot()?.iter().filter(|row| row["main_frame"] == true);
                    let documents: Vec<_> = documents
                        .map(|row| json!({ "url": row["url"], "main_frame": true }))
                        .collect();
                    return Ok(json!({ "requests": crate::daemon::redact_json(json!(documents)) }));
                }
                Ok(json!({
                    "requests": crate::daemon::redact_json(json!(delegate.requests.borrow().snapshot()?)),
                    "retention": network_retention_metadata(retained, dropped)
                }))
            }
            // What the document at this address was answered with. A script may
            // ask for the same address and be refused.
            "page.statusOf" => {
                let page_id = required_str(&params, "page")?;
                let url = required_str(&params, "url")?;
                let address = |url: &str| url.split('#').next().unwrap_or_default().to_owned();
                let wanted = address(&url);
                let delegate = &self.page(&page_id)?.1;
                let requests = delegate.requests.borrow();
                let document = requests.snapshot()?.iter().rev().find(|row| {
                    row["main_frame"] == true
                        && row["url"].as_str().is_some_and(|url| address(url) == wanted)
                });
                let responses = delegate.last_responses.borrow();
                let status = document.and_then(|document| {
                    let mut answers = responses.snapshot().ok()?.iter().rev();
                    answers.find(|row| row["requestId"] == document["requestId"])?["status"].as_u64()
                });
                Ok(json!({ "status": status }))
            }
            "page.responses" => {
                let page_id = required_str(&params, "page")?;
                let delegate = &self.page(&page_id)?.1;
                let responses = delegate.last_responses.borrow().snapshot()?.to_vec();
                let retained = responses.len();
                let dropped = delegate.dropped_responses.get();
                Ok(json!({
                    "responses": responses,
                    "retention": network_retention_metadata(retained, dropped)
                }))
            }
            "page.downloads" => {
                let page_id = required_str(&params, "page")?;
                Ok(json!({ "downloads": self.page(&page_id)?.1.downloads.borrow().snapshot()? }))
            }
            "page.saveDownload" => {
                let page_id = required_str(&params, "page")?;
                let url = required_str(&params, "url")?;
                let path = required_str(&params, "path")?;
                if let Some(id) = params.get("downloadId").and_then(|value| value.as_str()) {
                    let delegate = &self.page(&page_id)?.1;
                    let files = delegate.download_files.borrow();
                    let download = files.get(id).ok_or_else(|| io::Error::other("no matching download"))?;
                    if let Some(failure) = download.failure.clone() {
                        drop(files);
                        if params.get("release").and_then(|value| value.as_bool()) == Some(true) {
                            delegate.download_files.borrow_mut().remove(id);
                            delegate.downloads.borrow_mut().remove(id);
                        }
                        return Err(io::Error::other(failure));
                    }
                    let source = download.path.as_ref().ok_or_else(|| io::Error::other("download has no file"))?.canonicalize()?;
                    let dest = confine_worker_path(Path::new(&path))?;
                    if let Some(parent) = dest.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                        std::fs::create_dir_all(parent)?;
                    }
                    let bytes = if source == dest { std::fs::metadata(&source)?.len() }
                        else { std::fs::copy(&source, &dest)? };
                    drop(files);
                    // Handed over for good: its room in the session is free again.
                    if params.get("release").and_then(|value| value.as_bool()) == Some(true) {
                        delegate.download_files.borrow_mut().remove(id);
                        delegate.downloads.borrow_mut().remove(id);
                    }
                    return Ok(json!({ "ok": true, "bytes": bytes }));
                }
                let body_b64 = {
                    let downloads = self.page(&page_id)?.1.downloads.borrow();
                    downloads
                        .iter()
                        .rev()
                        .find(|row| {
                            row.get("url").and_then(|value| value.as_str()) == Some(url.as_str())
                        })
                        .and_then(|row| {
                            row.get("bodyBase64")
                                .and_then(|value| value.as_str())
                                .map(str::to_owned)
                        })
                        .ok_or_else(|| io::Error::other("no matching download body"))?
                };
                let bytes = base64_decode(&body_b64)?;
                let path = confine_worker_path(Path::new(&path))?;
                if let Some(parent) = path.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent)?;
                    }
                }
                std::fs::write(&path, &bytes)?;
                let written = std::fs::read(&path)?;
                if written != bytes {
                    return Err(io::Error::other("saveDownload readback mismatch"));
                }
                Ok(json!({
                    "ok": true,
                    "bytes": written.len(),
                    "hex": hex_encode(&written),
                }))
            }
            "page.popups" => {
                let page_id = required_str(&params, "page")?;
                let taken: Vec<(WebView, WebViewId, Rc<Delegate>)> = {
                    let delegate = &self.page(&page_id)?.1;
                    delegate.popups.borrow_mut().drain(..).collect()
                };
                let mut pages = Vec::new();
                for (webview, parent, delegate) in taken {
                    let opener = self
                        .pages
                        .iter()
                        .find_map(|(id, slot)| match slot {
                            PageSlot::Live {
                                pair: (existing, _),
                                ..
                            } if existing.id() == parent => Some(id.clone()),
                            _ => None,
                        })
                        .unwrap_or_else(|| page_id.clone());
                    let (context_id, browser_id, bundle) = match self.pages.get(&opener) {
                        Some(PageSlot::Live {
                            context_id,
                            browser_id,
                            bundle,
                            ..
                        }) => (context_id.clone(), browser_id.clone(), bundle.clone()),
                        _ => match self.pages.get(&page_id) {
                            Some(PageSlot::Live {
                                context_id,
                                browser_id,
                                bundle,
                                ..
                            }) => (context_id.clone(), browser_id.clone(), bundle.clone()),
                            _ => (None, None, None),
                        },
                    };
                    let id = self.alloc_id("page");

                    if let Some(bundle) = bundle.as_ref() {
                        debug_assert!(Rc::ptr_eq(
                            &delegate.rendering_context,
                            &bundle.rendering_context
                        ));
                    }
                    delegate.opener_id.replace(Some(opener.clone()));
                    self.pages.insert(
                        id.clone(),
                        PageSlot::live(webview, delegate, bundle, context_id, browser_id),
                    );
                    pages.push(json!({ "page": id, "opener": opener, "generation": 1 }));
                }
                Ok(json!({ "pages": pages }))
            }
            "page.opener" => {
                let page_id = required_str(&params, "page")?;
                Ok(json!({
                    "page": self.page(&page_id)?.1.opener_id.borrow().clone()
                }))
            }
            "page.frames" => {
                let page_id = required_str(&params, "page")?;
                let (webview, _) = self.page(&page_id)?.clone();
                let value = self.evaluate(
                    webview,
                    r#"JSON.stringify(Array.from(document.querySelectorAll("iframe")).map(function(frame, index) {
  return { id: String(index), name: frame.name || "", url: frame.src || "" };
}))"#,
                )?;
                let frames = match value {
                    JSValue::String(text) => {
                        serde_json::from_str::<serde_json::Value>(&text).unwrap_or(json!([]))
                    }
                    other => jsvalue_to_json(other),
                };
                Ok(json!({ "frames": frames }))
            }
            "page.frameIsDetached" => {
                let page_id = required_str(&params, "page")?;
                let index = params.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                let (webview, _) = self.page(&page_id)?.clone();
                let source = format!(
                    "(function(index) {{ return !document.querySelectorAll('iframe')[index]; }})({index})"
                );
                let detached = match self.evaluate(webview, &source)? {
                    JSValue::Boolean(value) => value,
                    other => matches!(other, JSValue::String(text) if text == "true"),
                };
                Ok(json!({ "detached": detached }))
            }
            "page.frameGoto" => {
                let page_id = required_str(&params, "page")?;
                let index = params.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                let url = required_str(&params, "url")?;
                if let UrlDecision::Deny { reason } =
                    decide_url(self.profile_for_page(&page_id)?, &url)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("policy_denied: {reason}"),
                    ));
                }
                let (webview, _) = self.page(&page_id)?.clone();
                let source = format!(
                    "(function(index, url) {{ var frame = document.querySelectorAll('iframe')[index]; if (!frame) throw new Error('no frame'); try {{ frame.contentWindow.location.replace(url); }} catch (e) {{ frame.src = url; }} return String(url); }})({index}, {})",
                    serde_json::to_string(&url).map_err(io::Error::other)?
                );
                let assigned = match self.evaluate(webview.clone(), &source)? {
                    JSValue::String(text) => text,
                    _ => url.clone(),
                };
                let ready_script = format!(
                    "(function(index, want) {{ var frame = document.querySelectorAll('iframe')[index]; if (!frame) return false; try {{ var loc = String(frame.contentWindow.location.href || ''); var doc = frame.contentDocument; return loc.indexOf(want) !== -1 && doc && (doc.readyState === 'complete' || doc.readyState === 'interactive'); }} catch (e) {{ return false; }} }})({index}, {})",
                    serde_json::to_string(&url).map_err(io::Error::other)?
                );
                let deadline = Instant::now() + call_timeout(&params);
                loop {
                    if self.parent_dead() {
                        return Err(Self::parent_gone());
                    }
                    let ready = match self.evaluate(webview.clone(), &ready_script) {
                        Ok(JSValue::Boolean(value)) => value,
                        Ok(JSValue::String(text)) => text == "true",
                        Ok(_) => false,
                        Err(_) => false,
                    };
                    if ready {
                        break;
                    }
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "timed out waiting for frame navigation",
                        ));
                    }
                    self.spin_all_event_loops();
                    thread::sleep(Duration::from_millis(1));
                }
                Ok(json!({ "url": assigned }))
            }
            "page.frameEvaluate" => {
                let page_id = required_str(&params, "page")?;
                let index = params.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                let source = required_str(&params, "source")?;
                let (webview, _) = self.page(&page_id)?.clone();
                let script = format!(
                    "(function(index, source) {{ var frame = document.querySelectorAll('iframe')[index]; if (!frame) throw new Error('no frame'); return frame.contentWindow.eval(source); }})({index}, {})",
                    serde_json::to_string(&source).map_err(io::Error::other)?
                );
                evaluate_serialized(self.evaluate(webview, &script)?)
            }
            "page.goBack" => {
                let page_id = required_str(&params, "page")?;
                let (webview, delegate) = self.page(&page_id)?.clone();
                let ok = webview.can_go_back();
                if ok {
                    delegate.history_receipt.borrow_mut().begin(webview.go_back(1));
                    let loading = webview.clone();
                    let loaded = self.spin_until_loaded(&loading, call_timeout(&params), || {
                        delegate.history_receipt.borrow().is_complete()
                    });
                    delegate.history_receipt.borrow_mut().clear();
                    if !loaded? {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "history traversal timed out"));
                    }
                    webview.paint();
                    self.spin_all_event_loops();
                }
                Ok(json!({
                    "ok": ok,
                    "url": webview.url().map(|url| url.to_string()).unwrap_or_default()
                }))
            }
            "page.goForward" => {
                let page_id = required_str(&params, "page")?;
                let (webview, delegate) = self.page(&page_id)?.clone();
                let ok = webview.can_go_forward();
                if ok {
                    delegate.history_receipt.borrow_mut().begin(webview.go_forward(1));
                    let loading = webview.clone();
                    let loaded = self.spin_until_loaded(&loading, call_timeout(&params), || {
                        delegate.history_receipt.borrow().is_complete()
                    });
                    delegate.history_receipt.borrow_mut().clear();
                    if !loaded? {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "history traversal timed out"));
                    }
                    webview.paint();
                    self.spin_all_event_loops();
                }
                Ok(json!({
                    "ok": ok,
                    "url": webview.url().map(|url| url.to_string()).unwrap_or_default()
                }))
            }
            "page.addCookies" => {
                let page_id = required_str(&params, "page")?;
                let cookies = params.get("cookies").cloned().unwrap_or(json!([]));
                let (webview, _) = self.page(&page_id)?.clone();
                let script = format!(
                    "(function(cookies) {{ cookies.forEach(function(c) {{ var parts = [c.name + '=' + c.value]; if (c.path) parts.push('path=' + c.path); if (c.domain) parts.push('domain=' + c.domain); if (c.secure) parts.push('Secure'); if (c.sameSite) parts.push('SameSite=' + c.sameSite); document.cookie = parts.join(';'); }}); return true; }})({})",
                    cookies
                );
                let _ = self.evaluate(webview, &script);
                Ok(json!({}))
            }
            "page.cookies" => {
                let page_id = required_str(&params, "page")?;
                let (webview, _) = self.page(&page_id)?.clone();
                match self.evaluate(webview, "document.cookie")? {
                    JSValue::String(cookie) => Ok(json!({ "cookie": cookie })),
                    _ => Ok(json!({ "cookie": "" })),
                }
            }
            "page.clearCookies" => {
                let page_id = required_str(&params, "page")?;
                let (webview, _) = self.page(&page_id)?.clone();
                let _ = self.evaluate(
                    webview,
                    r#"(function() { document.cookie.split(';').forEach(function(part) { var name = part.split('=')[0].trim(); if (name) document.cookie = name + '=;expires=Thu, 01 Jan 1970 00:00:00 GMT;path=/'; }); return document.cookie; })()"#,
                );
                Ok(json!({}))
            }
            "page.tracing" => {
                let page_id = required_str(&params, "page")?;
                let delegate = &self.page(&page_id)?.1;
                Ok(crate::daemon::redact_json(json!({
                    "requests": delegate.requests.borrow().clone(),
                    "downloads": delegate.downloads.borrow().clone(),
                    "file_paths": delegate
                        .file_paths
                        .borrow()
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>(),
                })))
            }
            "page.addInitScript" => {
                let page_id = required_str(&params, "page")?;
                let source = required_str(&params, "source")?;
                self.page(&page_id)?
                    .1
                    .init_scripts
                    .borrow_mut()
                    .push(source);
                Ok(json!({}))
            }
            "page.setViewportSize" => {
                let page_id = required_str(&params, "page")?;
                let width = params
                    .get("width")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0)
                    .max(1) as u32;
                let height = params
                    .get("height")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0)
                    .max(1) as u32;
                let (webview, delegate) = self.page(&page_id)?.clone();
                webview.resize(PhysicalSize { width, height });
                *delegate.viewport.borrow_mut() = (width, height);
                self.spin_all_event_loops();
                Ok(json!({ "width": width, "height": height }))
            }
            "page.viewportSize" => {
                let page_id = required_str(&params, "page")?;
                let (width, height) = *self.page(&page_id)?.1.viewport.borrow();
                Ok(json!({ "width": width, "height": height }))
            }
            "page.mouse.click" => {
                let page_id = required_str(&params, "page")?;
                let x = params.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let y = params.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let (webview, delegate) = self.page(&page_id)?.clone();
                self.present_exclusively(&webview);
                click_at(&webview, &delegate, x, y, 0.0, 0.0, || {
                    self.spin_all_event_loops()
                })?;
                self.spin_all_event_loops();
                Ok(json!({}))
            }
            "page.mouse.move" => {
                let page_id = required_str(&params, "page")?;
                let x = params.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let y = params.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let (webview, delegate) = self.page(&page_id)?.clone();
                self.present_exclusively(&webview);
                let point = WebViewPoint::Device(DevicePoint::new(x as f32, y as f32));
                dispatch_input_and_wait(
                    &webview,
                    &delegate,
                    || InputEvent::MouseMove(MouseMoveEvent::new(point)),
                    &mut || self.spin_all_event_loops(),
                )?;
                Ok(json!({}))
            }
            "page.mouse.down" => {
                let page_id = required_str(&params, "page")?;
                let x = params.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let y = params.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let (webview, delegate) = self.page(&page_id)?.clone();
                self.present_exclusively(&webview);
                let point = WebViewPoint::Device(DevicePoint::new(x as f32, y as f32));
                dispatch_input_and_wait(
                    &webview,
                    &delegate,
                    || {
                        InputEvent::MouseButton(MouseButtonEvent::new(
                            MouseButtonAction::Down,
                            MouseButton::Left,
                            point,
                        ))
                    },
                    &mut || self.spin_all_event_loops(),
                )?;
                Ok(json!({}))
            }
            "page.mouse.wheel" => {
                let page_id = required_str(&params, "page")?;
                let x = params.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let y = params.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let delta_x = params.get("deltaX").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let delta_y = params.get("deltaY").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let (webview, delegate) = self.page(&page_id)?.clone();
                self.present_exclusively(&webview);
                let probe = format!(
                    "{}-{}",
                    std::process::id(),
                    WHEEL_PROBE_SEQ.fetch_add(1, Ordering::Relaxed)
                );
                let encoded_probe = serde_json::to_string(&probe).expect("wheel probe serializes");
                self.evaluate(
                    webview.clone(),
                    &format!(
                        "(function() {{ var node = document.elementFromPoint({x}, {y}); if (!node) return false; var token = {encoded_probe}; var attr = 'data-greppy-wheel-probe'; var pending = 'pending:' + token; node.setAttribute(attr, pending); var mark = function() {{ if (node.getAttribute(attr) === pending) node.setAttribute(attr, 'seen:' + token); node.removeEventListener('wheel', mark, true); }}; node.addEventListener('wheel', mark, true); return true; }})()"
                    ),
                )?;
                let point = WebViewPoint::Device(DevicePoint::new(x as f32, y as f32));
                dispatch_input_and_wait(
                    &webview,
                    &delegate,
                    || {
                        InputEvent::Wheel(WheelEvent::new(
                            WheelDelta {
                                x: delta_x,
                                y: delta_y,
                                z: 0.0,
                                mode: WheelMode::DeltaPixel,
                            },
                            point,
                        ))
                    },
                    &mut || self.spin_all_event_loops(),
                )?;
                let dispatch = match self.evaluate(
                    webview,
                    &format!(
                        "(function() {{ var token = {encoded_probe}; var attr = 'data-greppy-wheel-probe'; var node = document.querySelector('[' + attr + '=\"pending:' + token + '\"],[' + attr + '=\"seen:' + token + '\"]'); if (!node) return 'document-changed'; var state = node.getAttribute(attr); if (state === 'seen:' + token) {{ node.removeAttribute(attr); return 'native'; }} node.dispatchEvent(new WheelEvent('wheel', {{ bubbles: true, cancelable: true, deltaX: {delta_x}, deltaY: {delta_y}, deltaMode: 0, clientX: {x}, clientY: {y} }})); node.removeAttribute(attr); return 'dom-fallback'; }})()"
                    ),
                ) {
                    Ok(JSValue::String(dispatch)) => dispatch,
                    Err(_) => "document-changed".to_owned(),
                    Ok(_) => "unknown".to_owned(),
                };
                Ok(json!({ "dispatch": dispatch }))
            }
            "page.mouse.up" => {
                let page_id = required_str(&params, "page")?;
                let x = params.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let y = params.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let (webview, delegate) = self.page(&page_id)?.clone();
                self.present_exclusively(&webview);
                let point = WebViewPoint::Device(DevicePoint::new(x as f32, y as f32));
                dispatch_input_and_wait(
                    &webview,
                    &delegate,
                    || {
                        InputEvent::MouseButton(MouseButtonEvent::new(
                            MouseButtonAction::Up,
                            MouseButton::Left,
                            point,
                        ))
                    },
                    &mut || self.spin_all_event_loops(),
                )?;
                Ok(json!({}))
            }
            other => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsupported_playwright_operation: {other}"),
            )),
        }
        })();
        // IDs are never reused. Missing IDs already reject as object_disposed;
        // keeping one tombstone per historical object only grows daemon memory.
        if matches!(
            method,
            "page.close" | "session.closePage" | "context.close" | "browser.close"
        ) {
            self.pages
                .retain(|_, life| matches!(life, PageSlot::Live { .. }));
            self.contexts
                .retain(|_, life| matches!(life, ObjectLife::Live { .. }));
            self.browsers
                .retain(|_, life| matches!(life, ObjectLife::Live { .. }));
        }
        if let Some(error) = self.renderer_error.borrow_mut().take() {
            return Err(io::Error::other(error));
        }
        result
    }

    /// Make `target` the only visible webview before delivering synthetic
    /// input or reading the framebuffer. All live webviews share one
    /// rendering context and every page ever opened stays shown; input
    /// delivery then hits whichever stale webview the internal order offers
    /// and the event dies silently in a dead document (finding 034: the CLI
    /// verb loop lost 8 of 12 clicks to orphaned sessions, non-monotonically;
    /// closing the orphans made it 12/12).
    fn present_exclusively(&self, target: &WebView) {
        for other in self.live_webviews() {
            if other.id() != target.id() {
                other.hide();
            }
        }
        target.show();
        target.focus();
        // hide/show travel through the constellation asynchronously; without
        // a spin the hit test can still see the old visibility and route the
        // very next input into a hidden webview (2 of 12 clicks still died).
        self.spin_all_event_loops();
    }

    /// The file that came in place of a page and is not shown yet. The daemon
    /// has it read and then calls `page.showFile`.
    fn unread_file(&self, page_id: &str) -> io::Result<Option<serde_json::Value>> {
        let (webview, delegate) = self.page(page_id)?.clone();
        // The document stands as soon as the first bytes of the file are here.
        let arriving = || {
            let current = delegate.current_main_frame_request.borrow();
            let fetch = current.as_deref().and_then(|id| id.split(':').next());
            delegate.awaited_answers.borrow().iter().any(|(known, _)| Some(known.as_str()) == fetch)
        };
        if delegate.download_files.borrow().is_empty() && !arriving() {
            return Ok(None);
        }
        let is_placeholder = "!!document.body && document.body.children.length === 1 && \
             /^(Unknown content type \\(.*\\)\\.|This file is still arriving.*)$/.test(document.body.textContent.trim())";
        if !matches!(self.evaluate(webview.clone(), is_placeholder)?, JSValue::Boolean(true)) {
            return Ok(None);
        }
        let wake = self.wake_for_webview(&webview);
        if !self.spin_until_on(&wake, FILE_ARRIVAL, || !arriving())? {
            self.evaluate(
                webview,
                "document.body.children[0].textContent = 'This file is still arriving; \
                 it is large or its server is slow. Read this page again to see it.'; true",
            )?;
            return Ok(None);
        }
        let current = delegate.current_main_frame_request.borrow().clone();
        let url = webview.url().map(|url| url.to_string());
        let row = delegate
            .downloads
            .borrow()
            .iter()
            .rev()
            .find(|row| {
                row["requestId"].as_str().is_some_and(|id| current.as_deref() == Some(id))
                    || row["url"].as_str().is_some_and(|at| url.as_deref() == Some(at))
            })
            .cloned();
        let Some(row) = row else { return Ok(None) };
        let id = row["requestId"].as_str().unwrap_or_default().to_owned();
        if delegate.shown_files.borrow().contains(&id) {
            return Ok(None);
        }
        let path = delegate
            .download_files
            .borrow()
            .get(&id)
            .and_then(|download| download.path.clone());
        Ok(Some(json!({
            "id": id,
            "name": row["suggestedFilename"].as_str().unwrap_or("download"),
            "path": path,
            "failure": row["failure"],
        })))
    }

    /// Puts what can be read of a file in place of the empty document that
    /// the engine makes for it.
    fn show_file(&self, page_id: &str, params: &serde_json::Value) -> io::Result<()> {
        let (webview, delegate) = self.page(page_id)?.clone();
        let id = required_str(params, "id")?;
        let name = required_str(params, "name")?;
        let shown: crate::files::Shown =
            serde_json::from_value(params["shown"].clone()).map_err(io::Error::other)?;
        delegate.shown_files.borrow_mut().insert(id);
        // Built aside and put in at once: the engine lays out and draws a
        // document after every call, with all the pages it has by then.
        let start = format!(
            "document.title = {}; window.greppyFile = document.createDocumentFragment(); \
             greppyFile.appendChild(document.createElement('p')).textContent = {}; true",
            js_text(&name)?,
            js_text(&shown.note)?
        );
        self.evaluate(webview.clone(), &start)?;
        let numbered = shown.pages.len() > 1;
        for (index, page) in shown.pages.iter().enumerate() {
            let heading = match shown.headings.get(index) {
                Some(heading) => heading.clone(),
                None if numbered => format!("Page {}", index + 1),
                None => String::new(),
            };
            let heading = if heading.is_empty() {
                heading
            } else {
                format!(
                    "greppyFile.appendChild(document.createElement('h2')).textContent = {};",
                    js_text(&heading)?
                )
            };
            let add = format!(
                "{heading} var part = greppyFile.appendChild(document.createElement('div')); \
                 part.style.whiteSpace = 'pre-wrap'; part.textContent = {}; true",
                js_text(page)?
            );
            self.evaluate(webview.clone(), &add)?;
        }
        self.evaluate(webview, "document.body.replaceChildren(greppyFile); delete window.greppyFile; true")?;
        Ok(())
    }

    fn dispatch_locator_click(
        &mut self,
        params: &serde_json::Value,
        resolved: &ResolvedNode,
    ) -> io::Result<(String, Option<u64>)> {
        let page_id = required_str(params, "page")?;
        let (webview, delegate) = self.page(&page_id)?.clone();
        let action_started = Instant::now();
        let navigation_epoch_before = delegate.main_frame_navigation_epoch.get();
        let navigation_intent_before = delegate.navigation_intent_generation.get();
        let document_generation_before = delegate.document_generation.get();
        let direct = absent_patience(params).is_some();
        if direct {
            // Windows that opened by themselves are not the answer to this click.
            delegate.popups.borrow_mut().clear();
        }
        let probe = format!(
            "{}-{}",
            std::process::id(),
            CLICK_PROBE_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let encoded_probe = serde_json::to_string(&probe).expect("click probe serializes");
        let opens_window = self.locator_eval(
            params,
            &format!(
                "var node = nodes[0]; var token = {encoded_probe}; var attr = 'data-greppy-click-probe'; var pending = 'pending:' + token; node.setAttribute(attr, pending); var mark = function() {{ if (node.getAttribute(attr) === pending) node.setAttribute(attr, 'seen:' + token); node.removeEventListener('click', mark, true); }}; node.addEventListener('click', mark, true); var link = node.closest('a[target],area[target]'); return !!link && !/^(_self|_top|_parent|)$/i.test(link.target)"
            ),
        )?;
        self.present_exclusively(&webview);
        click_at(
            &webview,
            &delegate,
            resolved.x,
            resolved.y,
            resolved.width,
            resolved.height,
            || self.spin_all_event_loops(),
        )?;
        self.spin_all_event_loops();
        let dispatch = match self.locator_eval(
            params,
            &format!(
                "var node = nodes[0]; var token = {encoded_probe}; var attr = 'data-greppy-click-probe'; var state = node.getAttribute(attr); if (state === 'seen:' + token) {{ node.removeAttribute(attr); return 'native'; }} if (state === 'pending:' + token) {{ node.click(); node.removeAttribute(attr); return 'dom-fallback'; }} return 'document-changed'"
            ),
        ) {
            Ok(JSValue::String(dispatch)) => dispatch,
            // A successful click may navigate or replace its own node,
            // making the old locator intentionally unresolvable. Never issue
            // a second click in that case.
            Err(_) => "document-changed".to_owned(),
            Ok(_) => "unknown".to_owned(),
        };
        if let Some((generation, url, denied)) = delegate
            .pending_navigation_intent
            .borrow()
            .clone()
            .filter(|(generation, _, _)| *generation != navigation_intent_before)
            .filter(|_| delegate.main_frame_navigation_epoch.get() == navigation_epoch_before)
        {
            let epoch = delegate.main_frame_navigation_epoch.get().wrapping_add(1);
            delegate.main_frame_navigation_epoch.set(epoch);
            let request_id = format!("navigation-intent:{generation}");
            delegate
                .current_main_frame_request
                .replace(Some(request_id.clone()));
            delegate.promoted_navigation_url.replace(Some(url.clone()));
            delegate.navigation_failure.replace(None);
            if let Some(reason) = denied {
                delegate.record_main_frame_failure(&request_id, &url, &reason, "policy_denied");
            }
        }
        if direct && matches!(opens_window, JSValue::Boolean(true)) {
            let wake = self.wake_for_webview(&webview);
            self.spin_until_on(&wake, Duration::from_secs(2), || {
                !delegate.popups.borrow().is_empty()
            })?;
        }
        let navigation_epoch_after = delegate.main_frame_navigation_epoch.get();
        let navigation_epoch =
            (navigation_epoch_after != navigation_epoch_before).then_some(navigation_epoch_after);
        if let Some(expected_epoch) = navigation_epoch {
            let remaining = call_timeout(params).saturating_sub(action_started.elapsed());
            if !self.spin_until_loaded_until(
                &webview,
                remaining,
                WaitUntil::Load,
                || {
                    let failure = delegate.navigation_failure.borrow();
                    navigation_failure_belongs_to_epoch(failure.as_ref(), expected_epoch)
                },
                || {
                    delegate.document_generation.get() != document_generation_before
                        && delegate.main_frame_navigation_epoch.get() == expected_epoch
                },
            )? {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for click navigation",
                ));
            }
        }
        if let Some(selector) = params
            .get("selector")
            .and_then(|value| value.get("value"))
            .and_then(|value| value.as_str())
        {
            let _ = self.assign_pending_files(&page_id, selector);
        }
        Ok((dispatch, navigation_epoch))
    }

    fn locator_checked_state(&self, params: &serde_json::Value) -> io::Result<bool> {
        match self.locator_eval(
            params,
            "var node = nodes[0]; if (typeof node.checked !== 'boolean') throw new Error('check requires a checkbox or radio input'); return node.checked",
        )? {
            JSValue::Boolean(value) => Ok(value),
            other => Err(io::Error::other(format!(
                "check state returned an unexpected value: {other:?}"
            ))),
        }
    }

    fn resolve_actionable(&self, params: &serde_json::Value) -> io::Result<ResolvedNode> {
        let deadline = Instant::now() + call_timeout(params);
        let page_id = required_str(params, "page")?;
        let selector = params
            .get("selector")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let (webview, _) = self.page(&page_id)?.clone();
        self.present_exclusively(&webview);
        let script = resolve_script(&selector);
        let mut last = String::from("failed_check=unobserved");
        let mut stable: Option<ResolvedNode> = None;
        let mut stable_since: Option<Instant> = None;
        let mut off_page_since: Option<Instant> = None;
        let mut covered_since: Option<Instant> = None;
        let mut absent_since: Option<Instant> = None;
        let absent_patience = absent_patience(params);
        let timeout_err = |last: &str| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                crate::locator_diagnostics::actionability_timeout_message(last),
            )
        };
        loop {
            if self.parent_dead() {
                return Err(Self::parent_gone());
            }
            if Instant::now() >= deadline {
                return Err(timeout_err(&last));
            }
            let sampled = match self.evaluate_before_deadline(webview.clone(), &script, deadline) {
                Ok(value) => value,
                Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                    return Err(timeout_err(&last));
                }
                Err(error) => return Err(error),
            };
            match sampled {
                JSValue::Object(values) => {
                    if bool_field(&values, "staleRef").unwrap_or(false) {
                        return Err(io::Error::other(
                            "STALE_REF: observed node no longer belongs to the active document",
                        ));
                    }
                    let count = number_field(&values, "count")? as usize;
                    let width = number_field(&values, "width").unwrap_or(0.0);
                    let height = number_field(&values, "height").unwrap_or(0.0);
                    let disabled = bool_field(&values, "disabled").unwrap_or(false);
                    let readonly = bool_field(&values, "readonly").unwrap_or(false);
                    let visible =
                        bool_field(&values, "visible").unwrap_or(width > 0.0 && height > 0.0);
                    let hit = bool_field(&values, "hit").unwrap_or(visible);
                    let need_editable = params
                        .get("editable")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false);
                    let offset_left = number_field(&values, "offsetLeft").unwrap_or(0.0);
                    let offset_top = number_field(&values, "offsetTop").unwrap_or(0.0);
                    let failed_check = crate::locator_diagnostics::observed_actionability_check(
                        count,
                        visible,
                        hit,
                        disabled,
                        need_editable && readonly,
                    );
                    last = format!(
                        "failed_check={failed_check}; count={count} width={width} height={height} offsetLeft={offset_left} offsetTop={offset_top} disabled={disabled} readonly={readonly} visible={visible} hit={hit}"
                    );
                    if count == 0 {
                        let since = *absent_since.get_or_insert_with(Instant::now);
                        if absent_patience.is_some_and(|patience| since.elapsed() >= patience) {
                            return Err(timeout_err(&last));
                        }
                    } else {
                        absent_since = None;
                    }
                    if bool_field(&values, "offPage").unwrap_or(false) {
                        // A menu that is just sliding in gets time to arrive.
                        let since = *off_page_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= Duration::from_secs(2) {
                            return Err(io::Error::other(
                                "the element lies outside the page, as in a closed menu, and cannot be reached; open that menu first, or run `greppy web observe` and use the visible element with the same name",
                            ));
                        }
                    } else {
                        off_page_since = None;
                    }
                    match values.get("coveredBy") {
                        Some(JSValue::String(cover)) if !cover.is_empty() => {
                            let offers = match values.get("coverControls") {
                                Some(JSValue::String(offers)) => offers.as_str(),
                                _ => "",
                            };
                            // Fades and loading veils end by themselves; what
                            // offers buttons waits for an answer.
                            let patience = if offers.is_empty() { 5 } else { 1 };
                            let since = *covered_since.get_or_insert_with(Instant::now);
                            if since.elapsed() >= Duration::from_secs(patience) {
                                let first = if offers.is_empty() {
                                    "close or use that first".to_owned()
                                } else {
                                    format!("answer that first (it offers: {offers})")
                                };
                                return Err(io::Error::other(format!(
                                    "{}{cover}; {first}, or use the key, which nothing covers: `greppy web press TARGET Enter`",
                                    crate::locator_diagnostics::COVERED,
                                )));
                            }
                        }
                        _ => covered_since = None,
                    }
                    if count == 1 && visible && hit && !disabled && (!need_editable || !readonly) {
                        let node = ResolvedNode {
                            x: number_field(&values, "x")?,
                            y: number_field(&values, "y")?,
                            width,
                            height,
                            offset_left,
                            offset_top,
                        };
                        if let Some(prev) = &stable {
                            if (prev.x - node.x).abs() < 1.0
                                && (prev.y - node.y).abs() < 1.0
                                && (prev.width - node.width).abs() < 1.0
                                && (prev.height - node.height).abs() < 1.0
                                && (prev.offset_left - node.offset_left).abs() < 1.0
                                && (prev.offset_top - node.offset_top).abs() < 1.0
                            {
                                if stable_since.is_some_and(|since| {
                                    since.elapsed() >= Duration::from_millis(32)
                                }) {
                                    self.settle_pump_tokens(&webview);
                                    if Instant::now() >= deadline {
                                        return Err(timeout_err(&last));
                                    }
                                    return Ok(node);
                                }
                            } else {
                                stable_since = Some(Instant::now());
                            }
                        } else {
                            stable_since = Some(Instant::now());
                        }
                        stable = Some(node);
                    } else {
                        stable = None;
                        stable_since = None;
                        if count > 1 {
                            return Err(io::Error::other(format!(
                                "strict mode: selector matched {count} nodes"
                            )));
                        }
                    }
                }
                _ => {
                    stable = None;
                    stable_since = None;
                    last = String::from("failed_check=unobserved; invalid DOM resolver response");
                }
            }
            if Instant::now() >= deadline {
                return Err(timeout_err(&last));
            }
            if !self.pump_servo(&webview, Duration::from_millis(16), deadline) {
                if Instant::now() >= deadline {
                    return Err(timeout_err(&last));
                }
                // One missed pump is not a dead event loop: an 80ms evaluate
                // window can close while the script thread is merely busy,
                // and the very next attempt succeeds (the first fill after a
                // fresh page failed exactly this way while a retry took
                // 295ms). Keep trying until the caller's deadline; only note
                // the stall for the eventual timeout message.
                last = format!("event_loop_slow; {last}");
                continue;
            }
        }
    }

    /// Screenshot after the page's rendering is COMPLETE — the opt-in behind
    /// `renderComplete`. Drives Servo's readiness machine, which waits for
    /// the load event, every image, and every web font before capturing.
    /// This is the right tool when the agent wants "how does it look
    /// finished"; the default [`Self::screenshot_png`] answers "how does it
    /// look now" and never blocks on a page that keeps streaming assets.
    fn screenshot_png_render_complete(
        &self,
        webview: &WebView,
        rendering_context: &Rc<dyn RenderingContext>,
        wake: &WakeFlag,
        clip: Option<(u32, u32, u32, u32)>,
    ) -> io::Result<Vec<u8>> {
        rendering_context.make_current().map_err(|error| {
            io::Error::other(format!("renderer make_current failed: {error:?}"))
        })?;
        webview.paint();
        rendering_context.present();
        let saved = Rc::new(RefCell::new(None));
        let callback = Rc::clone(&saved);
        webview.take_screenshot(None, move |result| {
            *callback.borrow_mut() = Some(result);
        });
        let pending = Rc::clone(&saved);
        if !self.spin_until_on(wake, ACTION_TIMEOUT, move || pending.borrow().is_some())? {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for complete rendering; retry without renderComplete for an instant screenshot",
            ));
        }
        let image = saved
            .borrow_mut()
            .take()
            .expect("screenshot completed")
            .map_err(|error| io::Error::other(format!("screenshot failed: {error:?}")))?;
        encode_screenshot_png(image, clip)
    }

    fn screenshot_png(
        &self,
        webview: &WebView,
        rendering_context: &Rc<dyn RenderingContext>,
        clip: Option<(u32, u32, u32, u32)>,
    ) -> io::Result<Vec<u8>> {
        // An agent's screenshot means "what does the page look like NOW".
        // Servo's WebView::take_screenshot answers a different question -
        // "what does the page look like once it is finished" - because its
        // readiness machine waits for load, every image, and every web font
        // (reftest semantics). On a page that keeps streaming assets that
        // moment never comes and the agent gets a timeout instead of a
        // picture; Chromium happily screenshots mid-load. So paint and read
        // the framebuffer directly.
        //
        // Read BEFORE present: read_to_image reads the back buffer, which
        // holds the freshly painted frame until present swaps it away. The
        // present afterwards keeps the swap chain producing frames so
        // locator actionability never sees `stable` (event_loop_stalled).
        rendering_context.make_current().map_err(|error| {
            io::Error::other(format!("renderer make_current failed: {error:?}"))
        })?;
        webview.paint();
        let size = rendering_context.size2d();
        let rect = servo::DeviceIntRect::from_size(servo::DeviceIntSize::new(
            size.width as i32,
            size.height as i32,
        ));
        // `read_to_image` returns None only when nothing has rendered yet
        // (a page that has not produced its first frame). Give that first
        // frame a short window instead of the old 30s readiness wait.
        let mut image = rendering_context.read_to_image(rect);
        rendering_context.present();
        if image.is_none() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while image.is_none() && Instant::now() < deadline {
                self.spin_all_event_loops();
                rendering_context.make_current().map_err(|error| {
                    io::Error::other(format!("renderer make_current failed: {error:?}"))
                })?;
                webview.paint();
                image = rendering_context.read_to_image(rect);
                rendering_context.present();
            }
        }
        let image = image.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out capturing screenshot: no frame rendered",
            )
        })?;
        encode_screenshot_png(image, clip)
    }
}

fn encode_screenshot_png(
    image: RgbaImage,
    clip: Option<(u32, u32, u32, u32)>,
) -> io::Result<Vec<u8>> {
    let image = match clip {
        Some((x, y, w, h)) => crop_rgba(&image, x, y, w, h),
        None => image,
    };
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, image.width(), image.height());
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|error| io::Error::other(format!("png header: {error}")))?;
        writer
            .write_image_data(image.as_raw())
            .map_err(|error| io::Error::other(format!("png data: {error}")))?;
    }
    Ok(out)
}

fn crop_rgba(image: &RgbaImage, x: u32, y: u32, width: u32, height: u32) -> RgbaImage {
    let src_w = image.width();
    let src_h = image.height();
    let x = x.min(src_w.saturating_sub(1));
    let y = y.min(src_h.saturating_sub(1));
    let width = width.min(src_w.saturating_sub(x)).max(1);
    let height = height.min(src_h.saturating_sub(y)).max(1);
    let src = image.as_raw();
    let mut out = vec![0_u8; (width * height * 4) as usize];
    for row in 0..height {
        let src_off = (((y + row) * src_w + x) * 4) as usize;
        let dst_off = (row * width * 4) as usize;
        let span = (width * 4) as usize;
        out[dst_off..dst_off + span].copy_from_slice(&src[src_off..src_off + span]);
    }
    RgbaImage::from_raw(width, height, out).unwrap_or_else(|| image.clone())
}

struct ResolvedNode {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    offset_left: f64,
    offset_top: f64,
}

/// The answer of the `eval` wrapper on a page whose policy forbids `eval`.
fn eval_is_forbidden(answer: &JSValue) -> bool {
    let JSValue::Array(parts) = answer else {
        return false;
    };
    matches!(parts.get(1), Some(JSValue::Object(error))
        if matches!(error.get("name"), Some(JSValue::String(name)) if name == "EvalError"))
}

fn resolve_script(selector: &serde_json::Value) -> String {
    format!(
        "(function(selector) {{ {SELECTOR_RUNTIME}
          {OFF_PAGE_JS}
          function greppyStyleHidden(el) {{
            var n = el;
            while (n && n.nodeType === 1) {{
              var style = getComputedStyle(n);
              if (style && (style.display === 'none' || style.visibility === 'hidden' || style.visibility === 'collapse')) {{
                return true;
              }}
              n = greppyAbove(n);
            }}
            return false;
          }}
          // What a click in the middle of `rect` meets: the element itself, or
          // whatever lies on it in its own document or on the frame around it.
          function greppyMeets(el, rect) {{
            var x = rect.x + rect.width / 2, y = rect.y + rect.height / 2;
            for (;;) {{
              var top = greppyElementAt(el.ownerDocument || document, x, y);
              if (!top || !greppyHolds(el, top)) return top;
              var view = (el.ownerDocument || document).defaultView;
              var frame = null;
              try {{ frame = view && view !== window ? view.frameElement : null; }} catch (_) {{}}
              if (!frame) return el;
              var box = frame.getBoundingClientRect();
              x += box.left + frame.clientLeft;
              y += box.top + frame.clientTop;
              rect = null;
              var inner = greppyElementAt(frame.ownerDocument, x, y);
              if (inner !== frame) return inner;
              if (frame.ownerDocument === document) return el;
              el = frame;
            }}
          }}
          function greppyHitTarget(el, rect) {{
            if (rect.width <= 0 || rect.height <= 0) return false;
            return greppyMeets(el, rect) === el;
          }}
          function greppyCover(el, rect) {{
            var top = greppyMeets(el, rect);
            return !top || greppyHolds(top, el) ? null : top;
          }}
          // The bar or dialog the covering element belongs to, if it stays
          // where it is while the page scrolls.
          function greppyFixedPart(cover) {{
            for (var n = cover; n && n.nodeType === 1; n = greppyAbove(n)) {{
              var position = getComputedStyle(n).position;
              if (position === 'fixed' || position === 'sticky') return n;
            }}
            return null;
          }}
          function greppyCoverText(cover) {{
            var clean = function(text) {{ return String(text || '').replace(/[ \\t\\n]+/g, ' ').trim(); }};
            var words = clean(greppyText(cover)).slice(0, 60);
            return cover.tagName.toLowerCase() + (cover.id ? '#' + cover.id : '') + (words ? ' (' + words + ')' : '');
          }}
          // What the covering bar or dialog offers to press. One that offers
          // something waits for an answer and does not go away by itself.
          function greppyCoverControls(cover) {{
            var names = [];
            var box = greppyFixedPart(cover) || cover;
            var found = greppyDeepAll(box, 'button,a[href],input[type=button],input[type=submit],[role=button]');
            for (var i = 0; i < found.length && names.length < 4; i++) {{
              var bounds = found[i].getBoundingClientRect();
              var name = String(found[i].innerText || found[i].value || found[i].getAttribute('aria-label') || '').replace(/[ \\t\\n]+/g, ' ').trim().slice(0, 40);
              if (name && bounds.width > 0 && bounds.height > 0 && names.indexOf(name) < 0) names.push(name);
            }}
            return names;
          }}
          // Bring the element out from under a fixed bar: into the middle of
          // the larger strip the bar leaves free.
          function greppyUncover(el, rect) {{
            var cover = greppyCover(el, rect);
            var fixed = cover && greppyFixedPart(cover);
            if (!fixed || greppyHolds(fixed, el)) return;
            var view = (el.ownerDocument || document).defaultView || window;
            var bar = fixed.getBoundingClientRect();
            var above = bar.top;
            var below = view.innerHeight - bar.bottom;
            if (Math.max(above, below) < Math.min(rect.height, 24)) return;
            var middle = above >= below ? above / 2 : bar.bottom + below / 2;
            view.scrollBy(0, rect.y + rect.height / 2 - middle);
          }}
          function greppyActionRect(el) {{
            var bounds = el.getBoundingClientRect();
            var doc = el.ownerDocument || document;
            var view = doc.defaultView || window;
            var rects = el.getClientRects();
            for (var i = 0; i < rects.length; i++) {{
              var r = rects[i];
              var left = Math.max(0, r.left);
              var top = Math.max(0, r.top);
              var right = Math.min(view.innerWidth, r.right);
              var bottom = Math.min(view.innerHeight, r.bottom);
              var candidate = {{ x: left, y: top, width: right - left, height: bottom - top }};
              if (greppyHitTarget(el, candidate)) return candidate;
              // Something small may lie on the centre only.
              for (var part = 0; part < 2 && candidate.width >= 24 && candidate.height > 0; part++) {{
                var half = {{ x: left + part * candidate.width / 2, y: top, width: candidate.width / 2, height: candidate.height }};
                if (greppyHitTarget(el, half)) return half;
              }}
            }}
            return bounds;
          }}
          if (selector.snapshot != null &&
              (!document.documentElement ||
               document.documentElement.getAttribute('data-greppy-ref-snapshot') !== selector.snapshot)) {{
            return {{ staleRef: true, count: 0 }};
          }}
          const nodes = greppyResolveOne(selector);
          if (!greppyObservedRefMatches(selector, nodes)) {{
            return {{ staleRef: true, count: nodes.length }};
          }}
          if (nodes.length !== 1) {{
            return {{ count: nodes.length, x: 0, y: 0, width: 0, height: 0, disabled: false, readonly: false, visible: false, hit: false }};
          }}
          const el = nodes[0];
          void document.body.offsetHeight;
          var rect = greppyActionRect(el);
          var hidden = greppyStyleHidden(el);
          var hit = greppyHitTarget(el, rect);
          if (!hidden && (!hit || rect.width <= 0 || rect.height <= 0) && el.scrollIntoView) {{
            el.scrollIntoView({{ block: 'nearest', inline: 'nearest' }});
            for (var up = greppyAbove(el); up; up = greppyAbove(up)) {{
              if (/^I?FRAME$/.test(up.tagName)) up.scrollIntoView({{ block: 'nearest', inline: 'nearest' }});
            }}
            void document.body.offsetHeight;
            rect = greppyActionRect(el);
            hidden = greppyStyleHidden(el);
            hit = greppyHitTarget(el, rect);
            if (!hidden && !hit && rect.width > 0 && rect.height > 0) {{
              greppyUncover(el, rect);
              rect = greppyActionRect(el);
              hit = greppyHitTarget(el, rect);
            }}
          }}
          var visible = !hidden && rect.width > 0 && rect.height > 0;
          var cover = !hit && visible ? greppyCover(el, rect) : null;
          var frameAt = greppyFrameOffset(el);
          return {{
            count: 1,
            x: rect.x + frameAt.x,
            y: rect.y + frameAt.y,
            width: rect.width,
            height: rect.height,
            offsetLeft: el.offsetLeft,
            offsetTop: el.offsetTop,
            disabled: !!(el.disabled || el.getAttribute('aria-disabled') === 'true'),
            readonly: !!(el.readOnly || el.getAttribute('readonly') != null || el.getAttribute('aria-readonly') === 'true'),
            visible: visible,
            hit: !!(hit && visible),
            offPage: !hit && greppyOffPage(el),
            coveredBy: cover ? greppyCoverText(cover) : '',
            coverControls: cover ? greppyCoverControls(cover).join(', ') : ''
          }};
        }})({selector})"
    )
}

fn inner_text_script(selector: &serde_json::Value) -> String {
    format!(
        "(function(selector) {{ {SELECTOR_RUNTIME}
          const nodes = greppyResolveOne(selector);
          if (nodes.length !== 1) throw new Error('strict mode: expected 1 node, got ' + nodes.length);
          return greppyText(nodes[0]);
        }})({selector})"
    )
}

fn fill_script(selector: &serde_json::Value, value: &str) -> String {
    let value = serde_json::to_string(value).expect("string JSON");
    format!(
        "(function(selector, value) {{ {SELECTOR_RUNTIME} {FIELD_RUNTIME}
          const nodes = greppyResolveOne(selector);
          if (nodes.length !== 1) throw new Error('strict mode: expected 1 node, got ' + nodes.length);
          return greppyFill(nodes[0], value);
        }})({selector}, {value})"
    )
}

/// Per-navigation phase timing, printed to stderr when `GREPPY_WEB_TRACE_NAV`
/// is set. Off by default: this exists to attribute the fixed per-navigation
/// overhead (finding 020) to a phase — url-settled, HeadParsed, Complete —
/// not to run in production.
struct NavTrace {
    started: Option<Instant>,
    settled_ms: Option<u128>,
    head_parsed_ms: Option<u128>,
    complete_ms: Option<u128>,
}

impl NavTrace {
    fn enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| std::env::var_os("GREPPY_WEB_TRACE_NAV").is_some())
    }

    fn begin() -> Self {
        Self {
            started: Self::enabled().then(Instant::now),
            settled_ms: None,
            head_parsed_ms: None,
            complete_ms: None,
        }
    }

    fn note(&mut self, webview: &WebView, url_settled: &mut impl FnMut() -> bool) {
        let Some(started) = self.started else { return };
        let elapsed = started.elapsed().as_millis();
        if self.settled_ms.is_none() && url_settled() {
            self.settled_ms = Some(elapsed);
        }
        match webview.load_status() {
            LoadStatus::HeadParsed if self.head_parsed_ms.is_none() => {
                self.head_parsed_ms = Some(elapsed);
            }
            LoadStatus::Complete if self.complete_ms.is_none() => {
                self.complete_ms = Some(elapsed);
            }
            _ => {}
        }
    }

    fn finish(&mut self, webview: &WebView) {
        let Some(started) = self.started else { return };
        if crate::supervisor::phase_trace_enabled() {
            eprintln!("web-runtime: nav-trace settled_ms={:?} head_parsed_ms={:?} complete_ms={:?} commit_ms={} url={:?}",
            self.settled_ms,
            self.head_parsed_ms,
            self.complete_ms,
            started.elapsed().as_millis(),
            webview.url().map(|u| u.to_string()),
        );
        }
    }

    fn timeout(&self, webview: &WebView) {
        if self.started.is_some() {
            eprintln!(
                "web-runtime: nav-event phase=wait-timeout load_status={:?} url={:?}",
                webview.load_status(),
                webview.url().map(|url| url.to_string())
            );
        }
    }
}

/// Engine preferences for a content worker reachable only through `proxy_uri`.
///
/// Servo ships several DOM features switched off by preference. Leaving
/// `IntersectionObserver` off is not a neutral default here: every modern
/// framework touches it during hydration, and the resulting `ReferenceError`
/// takes the whole page down rather than degrading one feature.
fn engine_preferences(proxy_uri: &str) -> Preferences {
    let mut preferences = Preferences::default();
    preferences.network_http_proxy_uri = proxy_uri.to_owned();
    preferences.network_https_proxy_uri = proxy_uri.to_owned();
    preferences.network_http_no_proxy = String::new();
    preferences.network_enforce_tls_enabled = false;
    preferences.dom_intersection_observer_enabled = true;
    // `document.fonts` is there without it, and `document.fonts.load()` threw.
    preferences.dom_fontface_enabled = true;
    // Servo 0.5.0 reaches rsa 0.10.0-rc.18 for RSA-OAEP private-key
    // decryption (RUSTSEC-2023-0071). There is no fixed rsa release on this
    // dependency line. Fail closed by removing SubtleCrypto from page script
    // until Servo ships a constant-time backend; getRandomValues/randomUUID
    // remain available on `crypto`.
    preferences.dom_crypto_subtle_enabled = false;
    if let Some(threads) =
        crate::limits::style_threads_for_host(crate::limits::effective_cpu_count())
    {
        // Stylo treats layout.threads <= 1 as "no StyleThread pool": style
        // runs on the script thread. A dedicated StyleThread would be 2 and
        // would only contend for the one core.
        preferences.layout_threads = threads;
    }
    // Every page kept for "back" stays alive as a whole, 50 MB and more of it.
    // Servo keeps 20; the last few are enough, an older one loads again.
    preferences.session_history_max_length = 2;
    if let Some(ram) = crate::limits::effective_ram_bytes() {
        apply_ram_budget(&mut preferences, ram);
    }
    preferences
}

/// What this process has computed so far.
fn own_cpu_time() -> Duration {
    #[cfg(unix)]
    {
        let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: `time` is a valid place for the answer.
        if unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut time) } == 0 {
            return Duration::new(time.tv_sec as u64, time.tv_nsec as u32);
        }
    }
    Duration::ZERO
}

/// `js.mem.max` is mebibytes. Servo accepts 1..4096 (4096 is exclusive) and
/// multiplies by 1024*1024 for JSGC_MAX_BYTES. Session history 0 closes the
/// previous document pipeline on the next navigation instead of retaining it.
fn apply_ram_budget(preferences: &mut Preferences, ram: u64) {
    let shape = crate::limits::host_shape(ram);
    preferences.js_mem_max = shape.js_heap_mib;
    if shape.sequential {
        preferences.session_history_max_length = 0;
    }
}

fn hover_at(
    webview: &WebView,
    delegate: &Delegate,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    spin: &mut impl FnMut(),
) -> io::Result<()> {
    let point = WebViewPoint::Device(DevicePoint::new(
        (x + width / 2.0) as f32,
        (y + height / 2.0) as f32,
    ));
    dispatch_input_and_wait(
        webview,
        delegate,
        || InputEvent::MouseMove(MouseMoveEvent::new(point)),
        spin,
    )
}

fn tap_at(
    webview: &WebView,
    delegate: &Delegate,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    mut spin: impl FnMut(),
) -> io::Result<()> {
    let point = WebViewPoint::Device(DevicePoint::new(
        (x + width / 2.0) as f32,
        (y + height / 2.0) as f32,
    ));
    let id = TouchId(1);
    dispatch_input_and_wait(
        webview,
        delegate,
        || {
            InputEvent::Touch(TouchEvent::new(
                TouchEventType::Down,
                id,
                point,
                TouchPointerType::Touch,
            ))
        },
        &mut spin,
    )?;
    dispatch_input_and_wait(
        webview,
        delegate,
        || {
            InputEvent::Touch(TouchEvent::new(
                TouchEventType::Up,
                id,
                point,
                TouchPointerType::Touch,
            ))
        },
        &mut spin,
    )
}

/// A page that is just being built takes no input yet and refuses it at once;
/// it is asked again until the time is up.
fn dispatch_input_and_wait(
    webview: &WebView,
    delegate: &Delegate,
    make_event: impl Fn() -> InputEvent,
    spin: &mut impl FnMut(),
) -> io::Result<()> {
    let end = Instant::now() + Duration::from_secs(4);
    let mut pause = Duration::from_millis(1);
    while Instant::now() < end {
        let event_id = webview.notify_input_event(make_event());
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            spin();
            if let Some(result) = delegate.input_receipts.borrow_mut().remove(&event_id) {
                if !result.contains(InputEventResult::DispatchFailed) {
                    return Ok(());
                }
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::yield_now();
        }
        webview.paint();
        let next = Instant::now() + pause;
        pause = (pause * 2).min(Duration::from_millis(50));
        loop {
            spin();
            if Instant::now() >= next {
                break;
            }
            std::thread::yield_now();
        }
    }
    Err(io::Error::other(
        "input delivery failed: the page did not take the event within 4 seconds",
    ))
}

/// Synthesize a left click at the centre of a box.
///
/// `spin` must drive the engine's event loop; it is called between the move,
/// the press and the release. Delivering all three in one batch leaves the
/// hit test unresolved and no `click` event reaches the DOM at all — a
/// document-level capture listener sees nothing, while `hover` alone works.
/// The drag path already spins between press and release for the same reason.
fn click_at(
    webview: &WebView,
    delegate: &Delegate,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    mut spin: impl FnMut(),
) -> io::Result<()> {
    hover_at(webview, delegate, x, y, width, height, &mut spin)?;
    let point = WebViewPoint::Device(DevicePoint::new(
        (x + width / 2.0) as f32,
        (y + height / 2.0) as f32,
    ));
    dispatch_input_and_wait(
        webview,
        delegate,
        || {
            InputEvent::MouseButton(MouseButtonEvent::new(
                MouseButtonAction::Down,
                MouseButton::Left,
                point,
            ))
        },
        &mut spin,
    )?;
    dispatch_input_and_wait(
        webview,
        delegate,
        || {
            InputEvent::MouseButton(MouseButtonEvent::new(
                MouseButtonAction::Up,
                MouseButton::Left,
                point,
            ))
        },
        &mut spin,
    )
}

/// Follows one navigation from its request to its document. The page shown
/// before may load documents of its own meanwhile, for example because it
/// reloads itself; those are no answer.
struct AwaitedDocument {
    /// The address asked for and those it was redirected to.
    addresses: Vec<Url>,
    requested: bool,
    arrived: bool,
}

impl AwaitedDocument {
    fn new(address: Url) -> Self {
        Self {
            addresses: vec![address],
            requested: false,
            arrived: false,
        }
    }

    /// The engine numbers every step of a redirect as a new request.
    fn request(&mut self, redirect: bool, url: &Url) {
        if redirect && self.requested {
            self.addresses.push(url.clone());
        }
        self.requested |= !redirect && self.is_at(url);
    }

    fn shown(&mut self, url: &Url) {
        self.arrived |= self.requested && self.is_at(url);
    }

    fn is_at(&self, url: &Url) -> bool {
        self.addresses.iter().any(|own| same_resource(own, url))
    }
}

/// One address up to its fragment and an upgrade to HTTPS.
fn same_resource(one: &Url, other: &Url) -> bool {
    one.host() == other.host()
        && one.path().trim_end_matches('/') == other.path().trim_end_matches('/')
        && one.query() == other.query()
}

fn urls_match(current: &Url, expected: &Url) -> bool {
    current.scheme() == expected.scheme()
        && current.host() == expected.host()
        && current.port_or_known_default() == expected.port_or_known_default()
        && current.path().trim_end_matches('/') == expected.path().trim_end_matches('/')
}

fn navigation_failure_belongs_to_epoch(
    failure: Option<&serde_json::Value>,
    expected_epoch: u64,
) -> bool {
    failure
        .and_then(|value| value.get("navigationEpoch"))
        .and_then(serde_json::Value::as_u64)
        == Some(expected_epoch)
}

fn navigation_failure_matches_after(
    failure: &serde_json::Value,
    kind: &str,
    current_epoch: u64,
    baseline_epoch: u64,
) -> bool {
    current_epoch > baseline_epoch
        && failure.get("kind").and_then(serde_json::Value::as_str) == Some(kind)
        && navigation_failure_belongs_to_epoch(Some(failure), current_epoch)
}

/// The hosts of this site that refused what the scripts of the page asked for,
/// with the status each gave last. That one is not signed in is no refusal.
fn refused_content(
    requests: &[serde_json::Value],
    responses: &[serde_json::Value],
    page: Option<&str>,
) -> Option<String> {
    let site = |url: &str| {
        let url = url::Url::parse(url).ok()?;
        let host = url.host_str()?.to_owned();
        let labels: Vec<&str> = host.rsplit('.').collect();
        // co.uk and its like are no site of their own.
        let its = if labels.len() > 2 && labels[0].len() == 2 && labels[1].len() <= 3 { 3 } else { 2 };
        let site = labels[..its.min(labels.len())].join(".");
        Some((site, host))
    };
    let (own, _) = site(page?)?;
    let from = requests
        .iter()
        .rposition(|row| row["main_frame"] == true && row["redirect"] != true)
        .unwrap_or(0);
    let mut refused: Vec<(String, u64)> = Vec::new();
    for row in requests[from..].iter().filter(|row| row["by_script"] == true) {
        let Some((its, host)) = row["url"].as_str().and_then(site) else {
            continue;
        };
        if its != own {
            continue;
        }
        let status = match row.pointer("/failure/errorText").and_then(|text| text.as_str()) {
            Some(text) => text
                .split_once("the server answered ")
                .and_then(|(_, status)| status.parse().ok()),
            None => response_for_request(responses, row["requestId"].as_str())
                .and_then(|response| response["status"].as_u64()),
        };
        if let Some(status @ (403 | 429 | 500..=599)) = status {
            match refused.iter_mut().find(|(known, _)| *known == host) {
                Some((_, last)) => *last = status,
                None => refused.push((host, status)),
            }
        }
    }
    let named: Vec<String> = refused
        .iter()
        .map(|(host, status)| format!("{host} ({status})"))
        .collect();
    (!named.is_empty()).then(|| named.join(", "))
}

fn response_for_request<'a>(
    responses: &'a [serde_json::Value],
    request_id: Option<&str>,
) -> Option<&'a serde_json::Value> {
    let request_id = request_id?;
    responses
        .iter()
        .rev()
        .find(|row| row.get("requestId").and_then(serde_json::Value::as_str) == Some(request_id))
}

fn required_str(params: &serde_json::Value, key: &str) -> io::Result<String> {
    params
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("engine call missing string field {key}"),
            )
        })
}

fn number_field(values: &HashMap<String, JSValue>, key: &str) -> io::Result<f64> {
    match values.get(key) {
        Some(JSValue::Number(value)) => Ok(*value),
        other => Err(io::Error::other(format!(
            "expected number {key}, got {other:?}"
        ))),
    }
}

fn bool_field(values: &HashMap<String, JSValue>, key: &str) -> io::Result<bool> {
    match values.get(key) {
        Some(JSValue::Boolean(value)) => Ok(*value),
        other => Err(io::Error::other(format!(
            "expected bool {key}, got {other:?}"
        ))),
    }
}

fn jsvalue_to_json(value: JSValue) -> serde_json::Value {
    match value {
        JSValue::Undefined | JSValue::Null => serde_json::Value::Null,
        JSValue::Boolean(value) => serde_json::Value::Bool(value),
        JSValue::Number(value) => serde_json::Number::from_f64(value)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        JSValue::String(value) => serde_json::Value::String(value),
        JSValue::Array(values) => {
            serde_json::Value::Array(values.into_iter().map(jsvalue_to_json).collect())
        }
        JSValue::Object(values) => serde_json::Value::Object(
            values
                .into_iter()
                .map(|(key, value)| (key, jsvalue_to_json(value)))
                .collect(),
        ),
        JSValue::Element(value)
        | JSValue::ShadowRoot(value)
        | JSValue::Frame(value)
        | JSValue::Window(value) => serde_json::Value::String(value),
    }
}

fn jsvalue_is_truthy(value: &JSValue) -> bool {
    match value {
        JSValue::Undefined | JSValue::Null => false,
        JSValue::Boolean(value) => *value,
        JSValue::Number(value) => *value != 0.0 && !value.is_nan(),
        JSValue::String(value) => !value.is_empty(),
        JSValue::Array(_)
        | JSValue::Object(_)
        | JSValue::Element(_)
        | JSValue::ShadowRoot(_)
        | JSValue::Frame(_)
        | JSValue::Window(_) => true,
    }
}
fn evaluate_serialized(value: JSValue) -> io::Result<serde_json::Value> {
    Ok(json!({ "serialized": serialize_jsvalue(value)? }))
}

/// waitForFunction must keep JSON values (including `{answer:42}`) and still
/// return a truthy stand-in for host objects. `page.evaluate` of an Element
/// stays undefined; a wait predicate that returned a node is not `undefined`.
fn serialize_wait_value(value: JSValue) -> io::Result<serde_json::Value> {
    match value {
        JSValue::Element(_) | JSValue::ShadowRoot(_) | JSValue::Frame(_) | JSValue::Window(_) => {
            Ok(json!({ "serialized": { "o": [] } }))
        }
        other => evaluate_serialized(other),
    }
}

fn serialize_jsvalue(value: JSValue) -> io::Result<serde_json::Value> {
    match value {
        JSValue::Undefined => Ok(json!({ "v": "undefined" })),
        JSValue::Null => Ok(json!({ "v": "null" })),
        JSValue::Boolean(value) => Ok(json!({ "b": value })),
        JSValue::Number(value) => {
            if value.is_nan() {
                Ok(json!({ "v": "NaN" }))
            } else if value.is_infinite() {
                Ok(json!({
                    "v": if value.is_sign_positive() {
                        "Infinity"
                    } else {
                        "-Infinity"
                    }
                }))
            } else if value == 0.0 && value.is_sign_negative() {
                Ok(json!({ "v": "-0" }))
            } else {
                Ok(json!({ "n": value }))
            }
        }
        JSValue::String(value) => Ok(json!({ "s": value })),
        JSValue::Array(values) => {
            let mut encoded = Vec::with_capacity(values.len());
            for item in values {
                encoded.push(serialize_jsvalue(item)?);
            }
            Ok(json!({ "a": encoded }))
        }
        JSValue::Object(values) => {
            let mut encoded = Vec::with_capacity(values.len());
            for (key, item) in values {
                encoded.push(json!({ "k": key, "v": serialize_jsvalue(item)? }));
            }
            Ok(json!({ "o": encoded }))
        }
        JSValue::Element(_) | JSValue::ShadowRoot(_) | JSValue::Frame(_) | JSValue::Window(_) => {
            Ok(json!({ "v": "undefined" }))
        }
    }
}

#[cfg(test)]
mod serialize_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn text_transfer_requires_daemon_capability_and_owned_destination() {
        let root = PathBuf::from("/daemon-owned/transfers");
        let owned = root.join("ab".repeat(32));
        assert!(authorize_text_transfer(&owned, "secret", "secret", &root).is_ok());

        let forged_capability = authorize_text_transfer(&owned, "forged", "secret", &root)
            .expect_err("controller capability must not authorize transfer");
        assert_eq!(forged_capability.kind(), io::ErrorKind::PermissionDenied);

        let arbitrary = PathBuf::from("/attacker-selected").join("cd".repeat(32));
        let forged_destination = authorize_text_transfer(&arbitrary, "secret", "secret", &root)
            .expect_err("daemon capability must stay confined to its owned root");
        assert_eq!(forged_destination.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn click_navigation_epoch_survives_redirect_request_id_changes() {
        let aborted = json!({
            "requestId": "different-fetch-uuid:2",
            "navigationEpoch": 7,
            "url": "http://example.test/end",
            "errorText": "net::ERR_FAILED",
        });
        assert!(
            navigation_failure_belongs_to_epoch(Some(&aborted), 7),
            "terminal failure must settle an aborted navigation without a document commit"
        );
        assert!(!navigation_failure_belongs_to_epoch(Some(&aborted), 6));
    }

    #[test]
    fn stale_completion_before_new_navigation_epoch_cannot_abort_goto() {
        let prior_completion = json!({
            "requestId": "prior:0",
            "navigationEpoch": 11,
            "kind": "no_document",
        });
        assert!(!navigation_failure_matches_after(
            &prior_completion,
            "no_document",
            11,
            11,
        ));

        let current_completion = json!({
            "requestId": "current:0",
            "navigationEpoch": 12,
            "kind": "no_document",
        });
        assert!(navigation_failure_matches_after(
            &current_completion,
            "no_document",
            12,
            11,
        ));
        assert!(!navigation_failure_matches_after(
            &prior_completion,
            "no_document",
            12,
            11,
        ));
    }

    #[test]
    fn a_navigation_arrives_with_the_document_of_its_own_request() {
        let url = |text: &str| Url::parse(text).unwrap();
        let mut awaited = AwaitedDocument::new(url("http://a.example/next?q=1#part"));
        // The page before moves on by itself.
        awaited.request(false, &url("http://a.example/before?again"));
        awaited.request(true, &url("http://a.example/elsewhere"));
        awaited.shown(&url("http://a.example/before?again"));
        awaited.shown(&url("http://a.example/elsewhere"));
        assert!(!awaited.arrived);
        // Upgraded to HTTPS, then led to another address.
        awaited.request(false, &url("https://a.example/next?q=1"));
        awaited.request(true, &url("https://b.example/answer"));
        awaited.shown(&url("http://a.example/next?q=2"));
        assert!(!awaited.arrived);
        awaited.shown(&url("https://b.example/answer"));
        assert!(awaited.arrived);
    }

    #[test]
    fn current_request_identity_beats_stale_same_url_response() {
        let responses = vec![
            json!({"requestId":"old:0","url":"http://example.test/same","failure":{"errorText":"stale"}}),
            json!({"requestId":"current:0","url":"http://example.test/same","status":200}),
        ];
        let current = response_for_request(&responses, Some("current:0")).unwrap();
        assert_eq!(current["status"], 200);
        assert!(current.get("failure").is_none());
        assert!(response_for_request(&responses, Some("missing:0")).is_none());
    }

    #[test]
    fn terminal_response_merge_is_order_independent_and_keeps_failure_details() {
        let streamed = json!({
            "requestId": "fetch:0", "status": 200, "statusText": "OK",
            "headers": { "content-type": "text/plain" },
            "bodyBytes": 7, "byteLength": 7,
            "failure": { "errorText": "body reset" }
        });
        let generic = json!({
            "requestId": "fetch:0", "statusText": "", "headers": {},
            "bodyBytes": 0, "byteLength": 0,
            "failure": { "errorText": "network error" }
        });
        let mut first = streamed.clone();
        merge_terminal_response(&mut first, generic.clone());
        let mut second = generic;
        merge_terminal_response(&mut second, streamed);
        assert_eq!(first, second);
        assert_eq!(first["status"], 200);
        assert_eq!(first["byteLength"], 7);
        assert_eq!(first["headers"]["content-type"], "text/plain");
        assert!(first["failure"]["errorText"].is_string());
    }

    #[test]
    fn bounded_network_retention_reports_dropped_and_retained_counts() {
        let mut records = RetainedRecords::new(2, 1024);
        for value in [json!(1), json!(2), json!(3)] {
            records.push(value);
        }
        assert_eq!(records.snapshot().unwrap(), &[json!(2), json!(3)]);
        assert_eq!(records.dropped(), 1);
        records.push(json!(4));
        assert_eq!(records.snapshot().unwrap(), &[json!(3), json!(4)]);
        assert_eq!(records.dropped(), 2);
        assert_eq!(
            network_retention_metadata(records.len(), records.dropped()),
            json!({
                "limit": MAX_NETWORK_RECORDS_PER_PAGE,
                "retained": 2,
                "dropped": 2,
                "complete": false,
            })
        );
    }

    #[test]
    fn serialize_jsvalue_keeps_undefined_and_non_finite_distinct() {
        assert_eq!(
            serialize_jsvalue(JSValue::Undefined).unwrap(),
            json!({ "v": "undefined" })
        );
        assert_eq!(
            serialize_jsvalue(JSValue::Null).unwrap(),
            json!({ "v": "null" })
        );
        assert_eq!(
            serialize_jsvalue(JSValue::Number(f64::NAN)).unwrap(),
            json!({ "v": "NaN" })
        );
        assert_eq!(
            serialize_jsvalue(JSValue::Number(f64::INFINITY)).unwrap(),
            json!({ "v": "Infinity" })
        );
        assert_eq!(
            serialize_jsvalue(JSValue::Number(f64::NEG_INFINITY)).unwrap(),
            json!({ "v": "-Infinity" })
        );
        assert_eq!(
            serialize_jsvalue(JSValue::Number(-0.0)).unwrap(),
            json!({ "v": "-0" })
        );
        assert_eq!(
            serialize_jsvalue(JSValue::Boolean(true)).unwrap(),
            json!({ "b": true })
        );
        assert_eq!(
            serialize_jsvalue(JSValue::Number(42.0)).unwrap(),
            json!({ "n": 42.0 })
        );
        assert_eq!(
            serialize_jsvalue(JSValue::Element("node".into())).unwrap(),
            json!({ "v": "undefined" })
        );
        assert_eq!(
            serialize_wait_value(JSValue::Element("node".into())).unwrap(),
            json!({ "serialized": { "o": [] } })
        );
        assert_eq!(
            serialize_wait_value(JSValue::Object(
                [("answer".into(), JSValue::Number(42.0))]
                    .into_iter()
                    .collect()
            ))
            .unwrap()["serialized"]["o"][0]["k"],
            json!("answer")
        );
    }

    #[test]
    fn engine_enables_required_dom_features_and_pins_the_proxy() {
        let preferences = engine_preferences("http://127.0.0.1:4242");
        // Off by default in Servo; every modern framework dies without it.
        assert!(preferences.dom_intersection_observer_enabled);
        assert_eq!(preferences.network_http_proxy_uri, "http://127.0.0.1:4242");
        assert_eq!(preferences.network_https_proxy_uri, "http://127.0.0.1:4242");
        assert!(preferences.network_http_no_proxy.is_empty());
        assert!(
            !preferences.dom_crypto_subtle_enabled,
            "Servo's vulnerable RSA-OAEP implementation must not be script-reachable"
        );
        if crate::limits::effective_cpu_count() <= 1 {
            assert_eq!(
                preferences.layout_threads, 1,
                "layout.threads=1 keeps style on the script thread; Stylo spawns no StyleThread"
            );
        } else {
            assert_eq!(preferences.layout_threads, 3);
        }
        assert!(
            (0..=2).contains(&preferences.session_history_max_length),
            "pages left behind must not pile up in memory"
        );
        let mut tightened = Preferences::default();
        apply_ram_budget(&mut tightened, 1 << 30);
        assert!((1..4096).contains(&tightened.js_mem_max));
        assert_eq!(tightened.session_history_max_length, 0);
    }

    #[test]
    fn wait_until_keeps_navigation_milestones_distinct() {
        assert_eq!(
            WaitUntil::from_params(&json!({ "waitUntil": "load" })).unwrap(),
            WaitUntil::Load
        );
        assert_eq!(
            WaitUntil::from_params(&json!({ "waitUntil": "domcontentloaded" })).unwrap(),
            WaitUntil::DomContentLoaded
        );
        assert!(WaitUntil::from_params(&json!({ "waitUntil": "commit" })).is_err());
    }

    #[test]
    fn object_disposed_error_names_the_kind() {
        let err = object_disposed("Page");
        assert!(
            err.to_string()
                .contains("object_disposed: Page has been closed"),
            "{err}"
        );
    }

    #[test]
    fn reject_generation_compares_wanted_against_stored() {
        assert!(reject_generation("Page", 1, Some(1), true).is_ok());
        assert!(reject_generation("Page", 1, None, true).is_ok());
        let stale = reject_generation("Page", 1, Some(9), true).unwrap_err();
        assert!(
            stale
                .to_string()
                .contains("object_disposed: Page has been closed (generation 1)"),
            "{stale}"
        );
        let disposed = reject_generation("BrowserContext", 4, Some(4), false).unwrap_err();
        assert!(
            disposed
                .to_string()
                .contains("object_disposed: BrowserContext has been closed (generation 4)"),
            "{disposed}"
        );
        let disposed_mismatch = reject_generation("Browser", 2, Some(8), false).unwrap_err();
        assert!(
            disposed_mismatch
                .to_string()
                .contains("object_disposed: Browser has been closed (generation 2)"),
            "{disposed_mismatch}"
        );
    }

    #[test]
    fn pump_tokens_are_distinct_monotonic_nonces() {
        let nonce = Cell::new(1);
        let first = alloc_pump_token(&nonce);
        let second = alloc_pump_token(&nonce);
        let third = alloc_pump_token(&nonce);
        assert_eq!(first, "__greppyPump1");
        assert_eq!(second, "__greppyPump2");
        assert_eq!(third, "__greppyPump3");
        assert_ne!(first, second);
        assert_ne!(second, third);
        let nonce = Cell::new(1);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..10_000 {
            assert!(seen.insert(alloc_pump_token(&nonce)), "pump token repeated");
        }
    }

    #[test]
    fn pump_token_ledger_reclaims_after_repeated_timeout_cycles() {
        let nonce = Cell::new(1);
        let pending = RefCell::new(Vec::new());
        for cycle in 0..50 {
            let token = track_pump_token(&pending, &nonce);
            assert!(
                token.starts_with("__greppyPump"),
                "cycle {cycle} token {token}"
            );
        }
        assert_eq!(
            pending.borrow().len(),
            50,
            "timeouts must stay tracked until reclaim"
        );
        reclaim_all_tracked_tokens(&pending);
        assert!(
            pending.borrow().is_empty(),
            "recovery reclaim must drop the entire pending set"
        );
        let recovered = track_pump_token(&pending, &nonce);
        assert_eq!(
            pending.borrow().as_slice(),
            std::slice::from_ref(&recovered)
        );
        reclaim_tracked_token(&pending, &recovered);
        assert!(pending.borrow().is_empty());
        let later = track_pump_token(&pending, &nonce);
        assert_ne!(later, recovered);
    }

    #[test]
    fn jsvalue_is_truthy_matches_wait_for_function_contract() {
        assert!(!jsvalue_is_truthy(&JSValue::Undefined));
        assert!(!jsvalue_is_truthy(&JSValue::Null));
        assert!(!jsvalue_is_truthy(&JSValue::Boolean(false)));
        assert!(jsvalue_is_truthy(&JSValue::Boolean(true)));
        assert!(!jsvalue_is_truthy(&JSValue::Number(0.0)));
        assert!(jsvalue_is_truthy(&JSValue::Number(1.0)));
        assert!(!jsvalue_is_truthy(&JSValue::String(String::new())));
        assert!(jsvalue_is_truthy(&JSValue::String("ok".into())));
        assert!(jsvalue_is_truthy(&JSValue::Object(Default::default())));
    }

    #[test]
    fn completion_retrieval_rejects_navigation_without_repeating_the_read() {
        let generation = Cell::new(1);
        let reads = Cell::new(0);
        let old = take_wait_completion_in_document(&generation, 1, || {
            reads.set(reads.get() + 1);
            generation.set(2);
            Ok(Some("old-document completion"))
        })
        .unwrap();
        assert_eq!(old, None);
        assert_eq!(reads.get(), 1);
        let stale = take_wait_completion_in_document(&generation, 1, || {
            reads.set(reads.get() + 1);
            Ok(Some("must not read new document with old nonce"))
        })
        .unwrap();
        assert_eq!(stale, None);
        assert_eq!(reads.get(), 1);
        let current =
            take_wait_completion_in_document(&generation, 2, || Ok(Some("new document"))).unwrap();
        assert_eq!(current, Some("new document"));
    }

    #[test]
    fn consumed_completion_timeout_is_not_retried_or_hidden_by_navigation() {
        let generation = Cell::new(1);
        let reads = Cell::new(0);
        let result = take_wait_completion_in_document::<()>(&generation, 1, || {
            reads.set(reads.get() + 1);
            generation.set(2);
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "consumed slot callback expired",
            ))
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn parse_wait_done_signal_requires_crypto_nonce_and_status() {
        let nonce = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            parse_wait_done_signal(&format!("__greppyWaitDone:{nonce}:ok")),
            Some((nonce, "ok"))
        );
        assert_eq!(
            parse_wait_done_signal(&format!("__greppyWaitDone:{nonce}:timeout")),
            Some((nonce, "timeout"))
        );
        assert_eq!(
            parse_wait_done_signal(&format!("__greppyWaitDone:{nonce}:error")),
            Some((nonce, "error"))
        );
        assert_eq!(parse_wait_done_signal("__greppyWait:__greppyWait3"), None);
        assert_eq!(parse_wait_done_signal("__greppyWaitDone:"), None);
        assert_eq!(parse_wait_done_signal("__greppyWaitDone:token:ok"), None);
        assert_eq!(
            parse_wait_done_signal(&format!("__greppyWaitDone:{nonce}:ok:extra")),
            None
        );
        assert_eq!(
            parse_wait_done_signal("__greppyWaitDone:0123456789ABCDEF0123456789ABCDEF:ok"),
            None
        );
        assert_eq!(
            parse_wait_done_signal(&format!("__greppyWaitDone:{nonce}:ready")),
            None
        );
    }

    #[test]
    fn wait_notices_keep_the_first_signal_for_a_nonce() {
        let a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let notices = RefCell::new(HashMap::<String, String>::new());
        for text in [
            format!("__greppyWaitDone:{a}:ok"),
            format!("__greppyWaitDone:{a}:timeout"),
            format!("__greppyWaitDone:{b}:timeout"),
        ] {
            if let Some((token, status)) = parse_wait_done_signal(&text) {
                notices
                    .borrow_mut()
                    .entry(token.to_owned())
                    .or_insert_with(|| status.to_owned());
            }
        }
        assert_eq!(notices.borrow().get(a).map(String::as_str), Some("ok"));
        assert_eq!(notices.borrow().get(b).map(String::as_str), Some("timeout"));
    }

    #[test]
    fn frames_run_during_a_call_and_stop_shortly_after_it() {
        let last = LastCall(Mutex::new(CallState::None));
        let now = Instant::now();
        assert!(last.wants_frames(now), "a new worker paints");
        last.set(CallState::Running);
        assert!(last.wants_frames(now + Duration::from_secs(60)));
        last.set(CallState::EndedAt(now));
        assert!(last.wants_frames(now + Duration::from_secs(1)));
        assert!(!last.wants_frames(now + Duration::from_secs(10)));
    }

    #[test]
    fn wait_for_recorded_concurrent_producer_does_not_drop_consumed_chooser() {
        // Load-bearing: a producer records+wakes after the waiter's first empty
        // take() and before poll_wake_step. Using take() as the wake predicate
        // (`take().is_some()`) would pop the chooser and drop it on Ready.
        let wake = WakeFlag::new();
        let queue = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let (arm_producer, wait_arm) = mpsc::channel::<()>();
        let (inserted, wait_inserted) = mpsc::channel::<()>();
        let producer_queue = Arc::clone(&queue);
        let producer_wake = wake.clone();
        let producer = std::thread::spawn(move || {
            wait_arm.recv().expect("arm");
            producer_queue
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(json!({ "multiple": false, "id": "chooser-1" }));
            producer_wake.wake();
            inserted.send(()).expect("inserted");
        });
        let takes = AtomicUsize::new(0);
        let wait_queue = Arc::clone(&queue);
        let result = wait_for_recorded_loop(
            &wake,
            Duration::from_secs(2),
            "timeout: waitForEvent filechooser",
            || Ok(()),
            |_| false,
            || {},
            || {
                !wait_queue
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .is_empty()
            },
            || {
                let n = takes.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    arm_producer.send(()).expect("arm producer");
                    wait_inserted.recv().expect("chooser recorded");
                    return None;
                }
                let mut choosers = wait_queue.lock().unwrap_or_else(|error| error.into_inner());
                if choosers.is_empty() {
                    None
                } else {
                    Some(choosers.remove(0))
                }
            },
        );
        producer.join().expect("producer");
        let hit = result.expect("chooser must be delivered, not dropped in the wake predicate");
        assert_eq!(hit["id"], json!("chooser-1"));
        assert!(
            queue
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty(),
            "chooser must be consumed once"
        );
        assert!(
            takes.load(Ordering::SeqCst) >= 2,
            "first take is the empty miss; later take consumes"
        );
    }

    #[test]
    fn alloc_wait_nonce_is_32_lowercase_hex_and_unique() {
        let first = alloc_wait_nonce().unwrap();
        let second = alloc_wait_nonce().unwrap();
        assert_eq!(first.len(), 32);
        assert_eq!(second.len(), 32);
        assert!(first
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')));
        assert_ne!(first, second);
    }

    #[test]
    fn animation_frame_budget_caps_condvar_wait_at_16ms() {
        assert_eq!(
            animation_frame_budget(Duration::from_secs(30)),
            Duration::from_millis(16)
        );
        assert_eq!(
            animation_frame_budget(Duration::from_millis(5)),
            Duration::from_millis(5)
        );
        assert_eq!(animation_frame_budget(Duration::ZERO), Duration::ZERO);
        let wake = WakeFlag::new();
        let last = wake.generation();
        let t0 = Instant::now();
        assert!(!wake.wait_for_generation(last, animation_frame_budget(Duration::from_secs(5))));
        let elapsed = t0.elapsed();
        assert!(elapsed >= Duration::from_millis(10), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(80), "{elapsed:?}");
        assert_eq!(wake.generation(), last);
        assert_eq!(
            poll_wake_step(
                &wake,
                || false,
                animation_frame_budget(Duration::from_secs(1))
            ),
            WakePoll::TimedOut
        );
    }

    #[test]
    fn call_timeout_accepts_v8_f64_and_integer() {
        assert_eq!(
            call_timeout(&serde_json::json!({ "timeout": 250 })),
            Duration::from_millis(250)
        );
        let timeout =
            serde_json::Value::Number(serde_json::Number::from_f64(250.0).expect("finite"));
        assert_eq!(
            timeout.as_u64(),
            None,
            "precondition: V8 f64 250.0 is not as_u64"
        );
        assert_eq!(
            call_timeout(&serde_json::json!({ "timeout": timeout })),
            Duration::from_millis(250)
        );
        assert_eq!(
            call_timeout(&serde_json::json!({ "timeout": 0 })),
            Duration::from_millis(20)
        );
        assert_eq!(
            call_timeout(&serde_json::json!({ "timeout": "nope" })),
            ACTION_TIMEOUT
        );
    }

    #[test]
    fn wake_flag_blocks_on_condvar_until_generation_changes() {
        let wake = WakeFlag::new();
        let last = wake.generation();
        let waker = wake.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            waker.wake();
        });
        let started = Instant::now();
        assert!(wake.wait_for_generation(last, Duration::from_secs(1)));
        thread.join().unwrap();
        assert!(wake.generation() != last);
        assert!(started.elapsed() < Duration::from_millis(400));
        let current = wake.generation();
        let t0 = Instant::now();
        assert!(!wake.wait_for_generation(current, Duration::from_millis(40)));
        assert!(t0.elapsed() >= Duration::from_millis(20));
        assert!(wake.take_pending());
        assert!(!wake.take_pending());
    }

    #[test]
    fn poll_wake_does_not_lose_a_wake_that_arrives_during_predicate() {
        let wake = WakeFlag::new();
        let start = wake.generation();
        match poll_wake_step(
            &wake,
            || {
                wake.wake();
                false
            },
            Duration::from_millis(80),
        ) {
            WakePoll::NeedSpin { from, to } => {
                assert_eq!(from, start, "baseline must be the pre-predicate generation");
                assert_ne!(to, start, "wake during predicate must be visible");
            }
            other => panic!("lost wakeup: {other:?}"),
        }
    }

    #[test]
    fn poll_wake_timeout_without_wake_is_not_need_spin() {
        let wake = WakeFlag::new();
        let start = wake.generation();
        let t0 = Instant::now();
        assert_eq!(
            poll_wake_step(&wake, || false, Duration::from_millis(40)),
            WakePoll::TimedOut
        );
        assert_eq!(
            wake.generation(),
            start,
            "timeout without wake must not bump generation (no spin)"
        );
        assert!(t0.elapsed() >= Duration::from_millis(20));
        assert!(t0.elapsed() < Duration::from_millis(400));
    }

    #[test]
    fn wait_for_generation_sees_wakes_that_already_happened() {
        let wake = WakeFlag::new();
        let last = wake.generation();
        wake.wake();
        wake.wake();
        assert!(
            wake.wait_for_generation(last, Duration::ZERO),
            "already-advanced generation must not wait"
        );
        assert_eq!(wake.generation(), last.wrapping_add(2));
    }

    #[test]
    fn poll_wake_sees_multiple_wakes_during_predicate_as_one_need_spin() {
        let wake = WakeFlag::new();
        let start = wake.generation();
        match poll_wake_step(
            &wake,
            || {
                wake.wake();
                wake.wake();
                false
            },
            Duration::ZERO,
        ) {
            WakePoll::NeedSpin { from, to } => {
                assert_eq!(from, start);
                assert_eq!(to, start.wrapping_add(2));
            }
            other => panic!("multiple wakes must be NeedSpin, got {other:?}"),
        }
    }

    #[test]
    fn poll_wake_spurious_notify_without_generation_times_out() {
        let wake = WakeFlag::new();
        let start = wake.generation();
        let waker = wake.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            waker.notify_without_generation();
        });
        assert_eq!(
            poll_wake_step(&wake, || false, Duration::from_millis(50)),
            WakePoll::TimedOut
        );
        thread.join().unwrap();
        assert_eq!(wake.generation(), start);
    }

    #[test]
    fn poll_wake_ready_predicate_does_not_wait() {
        let wake = WakeFlag::new();
        let start = Instant::now();
        assert_eq!(
            poll_wake_step(&wake, || true, Duration::from_secs(5)),
            WakePoll::Ready
        );
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn poll_wake_deadline_rechecks_predicate_without_treating_it_as_spin() {
        let wake = WakeFlag::new();
        let start = wake.generation();
        let mut calls = 0;
        assert_eq!(
            poll_wake_step(
                &wake,
                || {
                    calls += 1;
                    calls > 1
                },
                Duration::from_millis(25),
            ),
            WakePoll::Ready
        );
        assert_eq!(calls, 2, "deadline must recheck predicate without a wake");
        assert_eq!(wake.generation(), start);
    }

    #[test]
    fn oversized_screenshot_engine_result_uses_sidecar_file() {
        let small = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
        let small_value = screenshot_engine_result(&small).expect("small screenshot");
        assert!(
            small_value
                .get("png_base64")
                .and_then(|v| v.as_str())
                .is_some(),
            "small PNG must stay inline: {small_value:?}"
        );
        assert!(small_value.get("png_path").is_none());
        let mut small_frame = Vec::new();
        write_message(
            &mut small_frame,
            &Message::engine_result(1, true, small_value, None),
        )
        .expect("small screenshot must fit the worker frame");

        let large = vec![0xA5; MAX_FRAME_BYTES * 7 / 8];
        let large_inline = json!({
            "png_base64": base64_encode(&large),
            "byte_count": large.len(),
        });
        assert!(
            engine_result_frame_len(&large_inline) > MAX_FRAME_BYTES,
            "its base64 must exceed the worker frame"
        );
        let mut too_big = Vec::new();
        let inline_err = write_message(
            &mut too_big,
            &Message::engine_result(1, true, large_inline, None),
        )
        .expect_err("inline oversized PNG must be refused");
        assert!(inline_err.to_string().contains("exceeds"), "{inline_err}");

        let large_value = screenshot_engine_result(&large).expect("large screenshot");
        let path = large_value
            .get("png_path")
            .and_then(|v| v.as_str())
            .expect("sidecar path")
            .to_owned();
        assert!(
            large_value.get("png_base64").is_none(),
            "oversized PNG must not ride the frame as base64: {large_value:?}"
        );
        assert_eq!(std::fs::read(&path).expect("sidecar bytes"), large);
        let mut large_frame = Vec::new();
        write_message(
            &mut large_frame,
            &Message::engine_result(1, true, large_value, None),
        )
        .expect("sidecar screenshot must fit the worker frame");
        let _ = std::fs::remove_file(&path);
    }
}

const OBSERVE_JS: &str = r#"(function(snapshot, first, last, query, includeHtml, expectedSnapshot) {
  __GREPPY_DEEP_DOM__
  __GREPPY_OFF_PAGE__
  __GREPPY_NATIVE_LABEL_TEXT__
  __GREPPY_SELECT_CHOICES__
  __GREPPY_WORKING_SCOPE__
  __GREPPY_OBSERVATION_SCOPE__
  const visible = function(node) {
    const style = getComputedStyle(node);
    const rect = node.getBoundingClientRect();
    return style.display !== 'none' && style.visibility !== 'hidden' && rect.width > 0 && rect.height > 0;
  };
  // Resolve syntax before changing the document's reference registry.
  const selectedScope = query == null ? null : greppyObservationScope(
    document, query, (__GREPPY_QUERY_RESOLVER__)(query), visible, 20);
  const inScope = function(node) { return !selectedScope || selectedScope.includes(node); };
  const refAttr = 'data-greppy-ref';
  const snapshotAttr = 'data-greppy-ref-snapshot';
  const referenceAttributes = [];
  let registry = null;
  if (snapshot != null) {
    registry = (__GREPPY_REF_REGISTRY__)(document, window.__greppyObservedRefs, snapshot, first, last, expectedSnapshot);
    window.__greppyObservedRefs = registry;
    snapshot = registry.snapshot;
    if (document.documentElement && document.documentElement.getAttribute(snapshotAttr) !== snapshot) {
      document.documentElement.setAttribute(snapshotAttr, snapshot);
    }
  }
  const candidates = snapshot == null ? [] : Array.from(greppyDeepAll(document,
    'a[href],button,input,select,textarea,summary,[role="button"],[role="link"],[role="checkbox"],[role="radio"],[role="switch"],[role="option"],[role="tab"],[role="combobox"],[role="textbox"],[contenteditable="true"]'
  )).filter(function(node) { return inScope(node) && visible(node) && !greppyOffPage(node); });
  const scopePlan = snapshot == null || selectedScope ? null : greppyWorkingScopePlan(document, visible);
  // Container/focus refs share the exact same bounded document allocation.
  // Reserve space before capping controls; do not invent unallocated refs.
  const capped = candidates.slice(0, __GREPPY_REF_LIMIT__ - (scopePlan ? scopePlan.extraNodes.length : 0));
  const compact = function(value) { return String(value || '').replace(/\s+/g, ' ').trim(); };
  const knownLabels = new Map();
  const accessibleName = function(node, tag, type) {
    const labelledBy = (node.getAttribute('aria-labelledby') || '').trim().split(/\s+/).filter(Boolean);
    const labels = labelledBy.map(function(id) { return document.getElementById(id); }).filter(Boolean);
    if (labels.length) {
      return { name: compact(labels.map(function(label) { return label.textContent || ''; }).join(' ')), source: 'aria-labelledby' };
    }
    const aria = compact(node.getAttribute('aria-label'));
    if (aria) return { name: aria, source: 'aria-label' };
    const nativeLabels = greppyNativeLabels(node, knownLabels);
    if (nativeLabels.length) return { name: compact(nativeLabels.map(function(label) { return greppyNativeLabelText(label, node); }).join(' ')), source: 'label' };
    if (tag !== 'input' && tag !== 'select' && tag !== 'textarea') {
      const text = compact(node.innerText || node.textContent);
      if (text) return { name: text, source: 'contents' };
    }
    if (tag === 'input' && ['button', 'submit', 'reset'].includes(type)) {
      return { name: compact(node.value || (type === 'submit' ? 'Submit' : type === 'reset' ? 'Reset' : '')), source: 'value' };
    }
    const title = compact(node.getAttribute('title'));
    if (title) return { name: title, source: 'title' };
    return { name: null, source: null };
  };
  const implicitRole = function(node, tag, type) {
    if (tag === 'a' && node.hasAttribute('href')) return 'link';
    if (tag === 'button' || tag === 'summary') return 'button';
    if (tag === 'select') return node.multiple || node.size > 1 ? 'listbox' : 'combobox';
    if (tag === 'textarea') return 'textbox';
    if (tag === 'input') {
      if (['checkbox', 'radio'].includes(type)) return type;
      if (['button', 'submit', 'reset', 'image'].includes(type)) return 'button';
      if (type === 'number') return 'spinbutton';
      if (type === 'range') return 'slider';
      if (type === 'search') return 'searchbox';
      if (['text', 'email', 'tel', 'url'].includes(type)) return 'textbox';
    }
    return null;
  };
  const ariaBoolean = function(node, attribute) {
    const value = node.getAttribute(attribute);
    return value === 'true' ? true : value === 'false' ? false : null;
  };
  const actionables = capped.map(function(node) {
    const ref = registry.refFor(node);
    referenceAttributes.push([node, snapshot + ':' + ref]);
    const tag = node.tagName.toLowerCase();
    const type = tag === 'input' || tag === 'button' ? node.type : null;
    const autocomplete = (node.getAttribute('autocomplete') || '').toLowerCase().split(/\s+/);
    // Credential and file values must never enter either the new value field or the legacy text fallback.
    const sensitive = type === 'password' || type === 'file' || autocomplete.some(function(token) {
      return ['current-password', 'new-password', 'one-time-code', 'cc-number', 'cc-csc'].includes(token);
    });
    const shown = tag === 'select'
      ? Array.from(node.selectedOptions || []).map(option => option.label).join(', ')
      : node.innerText || node.textContent || node.value;
    const text = sensitive ? '' : ((shown || '') + '').trim().slice(0, 160);
    const name = accessibleName(node, tag, type);
    const hasValue = tag === 'input' || tag === 'select' || tag === 'textarea';
    const rawValue = hasValue && !sensitive ? String(node.value || '') : null;
    const checkable = tag === 'input' && (type === 'checkbox' || type === 'radio');
    const ariaChecked = node.getAttribute('aria-checked');
    const selectedOptions = tag === 'select' && !sensitive ? Array.from(node.options).filter(function(option) { return option.selected; }) : null;
    const selectChoices = sensitive ? null : greppySelectChoicesSnapshot(node);
    const ariaInvalid = node.getAttribute('aria-invalid');
    const actionable = {
      ref: '@' + ref,
      tag: tag,
      role: node.getAttribute('role') || implicitRole(node, tag, type),
      name: name.name === null ? null : name.name.slice(0, 160),
      name_source: name.source,
      name_truncated: name.name !== null && name.name.length > 160,
      text: text,
      href: node.href || null,
      disabled: !!(node.disabled || node.matches(':disabled') || node.getAttribute('aria-disabled') === 'true'),
      type: type,
      value: rawValue === null ? null : rawValue.slice(0, 160),
      value_redacted: sensitive,
      value_truncated: rawValue !== null && rawValue.length > 160,
      checked: checkable ? (node.indeterminate ? 'mixed' : !!node.checked) : (ariaChecked === 'mixed' ? 'mixed' : ariaBoolean(node, 'aria-checked')),
      selected: ariaBoolean(node, 'aria-selected'),
      selected_options: selectedOptions === null ? null : selectedOptions.slice(0, 20).map(function(option) {
        return { value: String(option.value).slice(0, 160), label: compact(option.label).slice(0, 160) };
      }),
      selected_options_truncated: selectedOptions !== null && (selectedOptions.length > 20 || selectedOptions.some(function(option) { return String(option.value).length > 160 || String(option.label).length > 160; })),
      expanded: ariaBoolean(node, 'aria-expanded'),
      invalid: (ariaInvalid !== null && ariaInvalid !== 'false') || (node.validity && !node.validity.valid) ? true : (node.validity || ariaInvalid !== null ? false : null)
    };
    if (selectChoices !== null) actionable.select_choices = selectChoices;
    return actionable;
  });
  const describe = function(node) {
    const ref = registry.refFor(node);
    referenceAttributes.push([node, snapshot + ':' + ref]);
    const tag = node.tagName.toLowerCase();
    const type = tag === 'input' || tag === 'button' ? node.type : null;
    const name = accessibleName(node, tag, type);
    return { ref: '@' + ref, tag: tag,
      role: node.getAttribute('role') || (tag === 'dialog' ? 'dialog' : tag === 'form' ? 'form' : implicitRole(node, tag, type)),
      name: name.name === null ? null : name.name.slice(0, 160),
      name_source: name.source, name_truncated: name.name !== null && name.name.length > 160 };
  };
  const text = selectedScope ? selectedScope.roots.map(greppyText).join('\n') : (document.body ? greppyText(document.body) : '');
  const headingNodes = greppyDeepAll(document, 'h1,h2,h3,h4');
  const linkNodes = greppyDeepAll(document, 'a[href]');
  // Frames of other sites stay closed to the page; their address opens them.
  const frames = selectedScope ? [] : Array.from(document.querySelectorAll('iframe[src]')).filter(function(node) {
    return !greppyInside(node) && /^https?:/.test(node.src) && visible(node) && node.clientWidth >= 100 && node.clientHeight >= 50;
  }).slice(0, 5).map(function(node) {
    return { src: node.src, title: compact(node.title || node.name).slice(0, 80) };
  });
  const scopedHeadings = selectedScope ? selectedScope.collect(headingNodes, 20) : null;
  const scopedLinks = selectedScope ? selectedScope.collect(linkNodes, 20) : null;
  const tree = {
    url: document.URL,
    title: document.title,
    text: text.slice(0, 8000),
    headings: (scopedHeadings ? scopedHeadings.nodes : headingNodes).map(function(h) {
      return (h.innerText || '').trim();
    }).filter(Boolean).slice(0, 20),
    links: (scopedLinks ? scopedLinks.nodes : linkNodes).slice(0, 20).map(function(a) {
      return { href: a.href, text: ((a.innerText || '').trim()).slice(0, 80) };
    }),
    actionable_schema: 'greppy.web.actionable.v2',
    working_scope: scopePlan ? greppyWorkingScopeSnapshot(scopePlan, candidates, capped, actionables, describe) : null,
    ref_snapshot: snapshot,
    actionables: actionables,
    frames: frames,
    ref_count: actionables.length,
    refs_truncated: candidates.length > capped.length
  };
  // Tag references after every layout-dependent read. Mutating an attribute
  // before each control's innerText otherwise forces a whole-page layout
  // per control on large grids. The identity registry is already complete.
  for (const [node, value] of referenceAttributes) {
    if (node.getAttribute(refAttr) !== value) node.setAttribute(refAttr, value);
  }
  if (selectedScope) {
    tree.observation_scope = selectedScope.metadata;
    tree.observation_scope.text_truncated = text.length > 8000;
    tree.observation_scope.headings_truncated = scopedHeadings.truncated;
    tree.observation_scope.links_truncated = scopedLinks.truncated;
    if (includeHtml) tree.scoped_html = selectedScope.roots.map(__GREPPY_NODE_HTML__).join('\n');
  }
  return JSON.stringify(tree);
})(__GREPPY_SNAPSHOT__, __GREPPY_REF_FIRST__, __GREPPY_REF_LAST__, __GREPPY_QUERY__, __GREPPY_INCLUDE_HTML__, __GREPPY_EXPECTED_SNAPSHOT__)"#;

fn observe_script(
    snapshot: Option<&str>,
    first: u64,
    last: u64,
    query: Option<&str>,
    include_html: bool,
    expected_snapshot: Option<&str>,
) -> String {
    let encoded = serde_json::to_string(&snapshot).expect("snapshot token serializes");
    OBSERVE_JS
        .replace(
            "__GREPPY_NATIVE_LABEL_TEXT__",
            include_str!("native-label-text.js"),
        )
        .replace(
            "__GREPPY_SELECT_CHOICES__",
            greppy_web_client::SELECT_CHOICES_JS,
        )
        .replace(
            "__GREPPY_WORKING_SCOPE__",
            include_str!("observed-working-scope.js"),
        )
        .replace(
            "__GREPPY_OBSERVATION_SCOPE__",
            include_str!("observation-scope.js"),
        )
        .replace(
            "__GREPPY_QUERY_RESOLVER__",
            greppy_web_client::NODE_QUERY_RESOLVER_JS,
        )
        .replace("__GREPPY_OFF_PAGE__", OFF_PAGE_JS)
        .replace("__GREPPY_DEEP_DOM__", greppy_web_client::DEEP_DOM_JS)
        .replace(
            "__GREPPY_REF_REGISTRY__",
            include_str!("observed-ref-registry.js"),
        )
        .replace(
            "__GREPPY_REF_LIMIT__",
            &crate::observed_refs::OBSERVED_REF_LIMIT.to_string(),
        )
        .replace("__GREPPY_NODE_HTML__", greppy_web_client::NODE_HTML_JS)
        .replace("__GREPPY_REF_FIRST__", &first.to_string())
        .replace("__GREPPY_REF_LAST__", &last.to_string())
        .replace("__GREPPY_SNAPSHOT__", &encoded)
        .replace(
            "__GREPPY_EXPECTED_SNAPSHOT__",
            &serde_json::to_string(&expected_snapshot).expect("expected snapshot serializes"),
        )
        .replace(
            "__GREPPY_INCLUDE_HTML__",
            if include_html { "true" } else { "false" },
        )
        .replace(
            "__GREPPY_QUERY__",
            &serde_json::to_string(&query).expect("query serializes"),
        )
}

static CLICK_PROBE_SEQ: AtomicU64 = AtomicU64::new(1);
static WHEEL_PROBE_SEQ: AtomicU64 = AtomicU64::new(1);
static SCREENSHOT_SIDECAR_SEQ: AtomicU64 = AtomicU64::new(1);

fn engine_result_frame_len(result: &serde_json::Value) -> usize {
    serde_json::to_vec(&Message::engine_result(0, true, result.clone(), None))
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

fn write_screenshot_sidecar(png: &[u8]) -> io::Result<PathBuf> {
    let seq = SCREENSHOT_SIDECAR_SEQ.fetch_add(1, Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("greppy-web-shot-{}-{seq}.png", std::process::id()));
    let confined = confine_worker_path(&path)?;
    std::fs::write(&confined, png)?;
    Ok(confined)
}

fn screenshot_engine_result(png: &[u8]) -> io::Result<serde_json::Value> {
    let inline = json!({
        "png_base64": base64_encode(png),
        "byte_count": png.len(),
    });
    if engine_result_frame_len(&inline) <= MAX_FRAME_BYTES {
        return Ok(inline);
    }
    let path = write_screenshot_sidecar(png)?;
    Ok(json!({
        "png_path": path.to_string_lossy(),
        "byte_count": png.len(),
    }))
}

fn base64_encode(bytes: &[u8]) -> String {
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

fn base64_decode(input: &str) -> io::Result<Vec<u8>> {
    fn sextet(byte: u8) -> io::Result<u32> {
        match byte {
            b'A'..=b'Z' => Ok(u32::from(byte - b'A')),
            b'a'..=b'z' => Ok(u32::from(byte - b'a') + 26),
            b'0'..=b'9' => Ok(u32::from(byte - b'0') + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid base64 body",
            )),
        }
    }
    let chars: Vec<u8> = input
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    if chars.len() % 4 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid base64 length",
        ));
    }
    let mut out = Vec::with_capacity(chars.len() / 4 * 3);
    for chunk in chars.chunks(4) {
        let pad = chunk.iter().filter(|byte| **byte == b'=').count();
        let a = sextet(chunk[0])?;
        let b = sextet(chunk[1])?;
        let c = if chunk[2] == b'=' {
            0
        } else {
            sextet(chunk[2])?
        };
        let d = if chunk[3] == b'=' {
            0
        } else {
            sextet(chunk[3])?
        };
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn is_parent_eof(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
    )
}

// Startup-only diagnostics deliberately avoid the per-operation tracing path:
// a failed handshake needs a last-known phase, not an unbounded event log.
fn explain_dns_failure(error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.contains("connect")
        || lower.contains("dns")
        || lower.contains("name or service not known")
        || lower.contains("temporary failure in name resolution")
    {
        format!(
            "{error}; DNS did not resolve. On Ubuntu, /etc/resolv.conf is a symlink to /run/systemd/resolve and the worker sandbox must be allowed to read that target. If lookup falls back to 127.0.0.1:53, the file was not readable"
        )
    } else {
        error.to_owned()
    }
}

fn trace_startup(stage: &str) {
    if std::env::var_os("GREPPY_WEB_TRACE_STARTUP").is_some() {
        eprintln!(
            "web-runtime: startup worker=content pid={} stage={stage}",
            std::process::id()
        );
    }
}

struct PendingRecordedWait {
    request_id: u64,
    method: String,
    after: u64,
    params: serde_json::Value,
    deadline: Instant,
    _reservation: crate::retained_records::RecordReservation,
}

pub fn run() -> io::Result<()> {
    trace_startup("authenticate");
    let capability = require_worker_auth(std::env::args_os().skip(1))?;
    trace_startup("sandbox");
    crate::supervisor::apply_worker_sandbox(
        &std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("/")),
        &std::env::temp_dir(),
        std::env::var_os(PERSISTENT_PROFILE_ROOT_ENV)
            .as_deref()
            .map(std::path::Path::new),
    )?;
    trace_startup("protocol-channel");
    let (mut protocol_in, mut protocol_out) = crate::worker::take_protocol_channel()?;
    let parent_alive = Arc::new(AtomicBool::new(true));
    count_lost_script_threads();
    let mut engine = ContentEngine::new(Arc::clone(&parent_alive), capability.clone())?;
    trace_startup("read-hello");
    match read_message(&mut protocol_in)? {
        Message::Hello {
            worker: WorkerKind::Content,
            capability: hello_capability,
            ..
        } if hello_capability == capability => {}
        unexpected => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("content worker expected Hello, received {unexpected:?}"),
            ));
        }
    }
    write_message(&mut protocol_out, &Message::ready(WorkerKind::Content))?;
    trace_startup("ready-sent");

    let (tx, rx) = mpsc::channel();
    let parent_for_reader = Arc::clone(&parent_alive);
    thread::Builder::new()
        .name("web-content-protocol-reader".to_owned())
        .spawn(move || {
            let mut stdin = protocol_in;
            loop {
                match read_message(&mut stdin) {
                    Ok(message) => {
                        if tx.send(Ok(message)).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        parent_for_reader.store(false, Ordering::Relaxed);
                        let _ = tx.send(Err(error));
                        return;
                    }
                }
            }
        })
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("failed to spawn content protocol reader: {error}"),
            )
        })?;

    let mut recorded_waiters: Vec<PendingRecordedWait> = Vec::new();
    loop {
        if engine.parent_dead() {
            return Ok(());
        }
        // A wait must not occupy the same protocol loop as the click that
        // produces its event. Keep request metadata and a budget reservation,
        // without retaining a WebView or delegate.
        let mut write_error = None;
        recorded_waiters.retain(|waiter| {
            let PendingRecordedWait { request_id, method, params, deadline, after, .. } = waiter;
            let result = (|| -> io::Result<Option<serde_json::Value>> {
                engine.reject_stale_objects(method, params)?;
                let page = required_str(params, "page")?;
                let delegate = &engine.page(&page)?.1;
                let needle = params.get("needle").and_then(|value| value.as_str()).unwrap_or("");
                let (result, timeout_label) = match method.as_str() {
                    "page.waitForRequest" => (
                        delegate.requests.borrow().first_after(*after, |row| recorded_url_contains(row, needle))?
                            .cloned().map(|row| json!({ "request": crate::daemon::redact_json(row) })),
                        "timeout: waitForRequest"),
                    "page.waitForResponse" => (
                        delegate.last_responses.borrow().first_after(*after, |row| recorded_url_contains(row, needle))?
                            .cloned().map(|row| json!({ "response": row })),
                        "timeout: waitForResponse"),
                    "page.waitForDownload" => (
                        delegate.downloads.borrow().first_after(*after, |_| true)?.cloned().map(|row| json!({ "download": row })),
                        "timeout: waitForEvent download"),
                    "page.waitForFileChooser" => {
                        let mut choosers = delegate.last_file_choosers.borrow_mut();
                        (if choosers.is_empty() { None } else { Some(json!({ "chooser": choosers.remove(0) })) },
                            "timeout: waitForEvent filechooser")
                    }
                    _ => unreachable!("only recorded event waits are registered"),
                };
                if result.is_some() { return Ok(result); }
                if Instant::now() >= *deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, timeout_label));
                }
                Ok(None)
            })();
            let reply = match result {
                Ok(None) => return true,
                Ok(Some(value)) => Message::engine_result(*request_id, true, value, None),
                Err(error) => Message::engine_result(*request_id, false, serde_json::Value::Null, Some(error.to_string())),
            };
            if let Err(error) = write_message(&mut protocol_out, &reply) { write_error = Some(error); }
            false
        });
        if let Some(error) = write_error { return Err(error); }
        // Protocol first. Spinning Servo before recv starved engine calls when
        // browser.close left a wake bit with no pages and spin_event_loop
        // blocked; the supervisor then sat in session.setProfile until the
        // client Unix read deadline expired as EAGAIN.
        let wait = if engine.pages.is_empty() {
            Duration::from_millis(200)
        } else if engine.wake.take_pending() {
            Duration::ZERO
        } else {
            Duration::from_millis(10)
        };
        match rx.recv_timeout(wait) {
            Ok(Ok(Message::EngineCall {
                request_id,
                method,
                params,
                ..
            })) => {
                if matches!(method.as_str(), "page.waitForRequest" | "page.waitForResponse" | "page.waitForDownload" | "page.waitForFileChooser") {
                    let reservation = (|| {
                        engine.reject_stale_objects(&method, &params)?;
                        let page = required_str(&params, "page")?;
                        let delegate = &engine.page(&page)?.1;
                        let after = match method.as_str() {
                            "page.waitForRequest" => delegate.requests.borrow().event_cursor(),
                            "page.waitForResponse" => delegate.last_responses.borrow().event_cursor(),
                            "page.waitForDownload" => delegate.downloads.borrow().event_cursor(),
                            _ => 0,
                        };
                        RecordBudget::hold_value(&delegate.record_budget, &params,
                            std::mem::size_of::<PendingRecordedWait>().saturating_add(method.len()))
                            .map(|reservation| (reservation, after))
                    })();
                    match reservation {
                        Ok((reservation, after)) => recorded_waiters.push(PendingRecordedWait {
                            request_id, deadline: Instant::now() + call_timeout(&params),
                            params, method, after, _reservation: reservation,
                        }),
                        Err(error) => write_message(&mut protocol_out,
                            &Message::engine_result(request_id, false, serde_json::Value::Null, Some(error.to_string())))?,
                    }
                    continue;
                }
                let call_started = NavTrace::enabled().then(|| {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis();
                    if crate::supervisor::phase_trace_enabled() {
                        if crate::supervisor::phase_trace_enabled() {
                            eprintln!("web-runtime: call-trace recv method={method} at_ms={now}");
                        }
                    }
                    Instant::now()
                });
                LAST_CALL.set(CallState::Running);
                let unseen = shows_no_frame(&method);
                if !unseen && servo::rests_between_renderings() {
                    servo::rest_between_renderings(None);
                    if method == "page.screenshot" {
                        engine.catch_up_with_frames(&params);
                    }
                }
                servo::rest_between_renderings(unseen.then(Instant::now));
                let reply = match engine.handle(&method, params) {
                    Ok(result) => Message::engine_result(request_id, true, result, None),
                    Err(error) => Message::engine_result(
                        request_id,
                        false,
                        serde_json::Value::Null,
                        Some(error.to_string()),
                    ),
                };
                LAST_CALL.set(CallState::EndedAt(Instant::now()));
                let pause = if unseen { Duration::ZERO } else { UNSEEN_AFTER_CALL };
                servo::rest_between_renderings(Some(Instant::now() + pause));
                if let Some(started) = call_started {
                    if crate::supervisor::phase_trace_enabled() {
                        eprintln!(
                            "web-runtime: call-trace method={method} handle_ms={}",
                            started.elapsed().as_millis()
                        );
                    }
                }
                engine.wake.wake();
                if let Err(error) = write_message(&mut protocol_out, &reply) {
                    if crate::supervisor::phase_trace_enabled() {
                        if crate::supervisor::phase_trace_enabled() {
                            eprintln!("web-runtime: engine result write failed: {error}");
                        }
                    }
                    let fallback = Message::engine_result(
                        request_id,
                        false,
                        serde_json::Value::Null,
                        Some(error.to_string()),
                    );
                    write_message(&mut protocol_out, &fallback)?;
                }
            }
            Ok(Ok(Message::Shutdown { .. })) => {
                drop(engine);
                write_message(
                    &mut protocol_out,
                    &Message::shutdown_ack(WorkerKind::Content),
                )?;
                return Ok(());
            }
            Ok(Ok(unexpected)) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("content worker received {unexpected:?}"),
                ));
            }
            Ok(Err(error)) if is_parent_eof(&error) => return Ok(()),
            Ok(Err(error)) => return Err(error),
            Err(RecvTimeoutError::Timeout) => {
                if !engine.pages.is_empty() {
                    let started = Instant::now();
                    // Every session's pages live in a bundle of their own. They
                    // go on loading while nobody asks.
                    engine.spin_all_event_loops();
                    let elapsed = started.elapsed();
                    if elapsed >= Duration::from_millis(200) {
                        if crate::supervisor::phase_trace_enabled() {
                            eprintln!(
                                "web-runtime: phase content-spin elapsed_ms={} pages={}",
                                elapsed.as_millis(),
                                engine.pages.len()
                            );
                        }
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

/// The navigation milestone a caller waits for. `networkidle` and `commit`
/// map onto the two we can actually observe: idle behaves like a full load,
/// commit like a parsed document.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WaitUntil {
    Load,
    DomContentLoaded,
}

impl WaitUntil {
    fn from_params(params: &serde_json::Value) -> io::Result<Self> {
        match params.get("waitUntil").and_then(|value| value.as_str()) {
            Some("domcontentloaded") => Ok(Self::DomContentLoaded),
            None | Some("load") => Ok(Self::Load),
            Some(value) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsupported waitUntil value `{value}`"),
            )),
        }
    }
}
