//! Blocking Anthropic Messages client for a localhost gateway.
//!
//! Speaks HTTP or HTTPS to a CLIProxyAPI-style proxy, default
//! base `http://127.0.0.1:8317`. Streaming is assembled into a single
//! assistant [`Message`] plus stop reason and usage.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;

use crate::model_profile::{from_catalog_entry, refusal, ModelProfile, ModelProfiles, Refusal};
use crate::protocol::{ContentPart, Message, ModelRequest, Role, StopReason, StreamEvent, Usage};
use crate::wire::{to_messages_request_body_with_limit, SseItem, SseParser};

#[cfg(test)]
#[path = "client_cancel_tests.rs"]
mod cancel_tests;

#[cfg(test)]
#[path = "client_http_error_tests.rs"]
mod http_error_tests;

/// Default hard cap on total SSE body bytes (64 MiB).
pub const DEFAULT_STREAM_BYTE_CAP: usize = 64 * 1024 * 1024;
/// Default hard cap on completed SSE records (every parsed `event:`/`data:`
/// record, whether or not it emits a model event — pings, silent starts, and
/// unknown types count).
pub const DEFAULT_STREAM_EVENT_CAP: usize = 100_000;

/// Result of a completed streaming turn.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnResult {
    pub message: Message,
    pub stop_reason: StopReason,
    pub usage: Usage,
}

/// Errors from [`Client::stream_turn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// Transport / connect / IO failure.
    Transport(String),
    /// Non-success HTTP status from the gateway.
    Http { status: u16, body: String },
    /// Stream ended with an error event or malformed payload.
    Stream(String),
    /// Could not assemble a coherent assistant message from the stream.
    Incomplete(String),
    /// The caller cancelled the request, including a blocked HTTP read.
    Cancelled,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Transport(m) => write!(f, "transport error: {m}"),
            ClientError::Http { status, body } => {
                write!(f, "HTTP {status}: {body}")
            }
            ClientError::Stream(m) => write!(f, "stream error: {m}"),
            ClientError::Incomplete(m) => write!(f, "incomplete turn: {m}"),
            ClientError::Cancelled => write!(f, "turn cancelled"),
        }
    }
}

impl std::error::Error for ClientError {}

impl ClientError {
    /// The provider refused the prompt because it does not fit the window.
    pub(crate) fn is_context_overflow(&self) -> bool {
        matches!(self, Self::Http { status, body }
            if matches!(refusal(*status, body, 0), Some(Refusal::ContextOverflow { .. })))
    }
}

/// An absent local gateway refuses the connection at once; a present one may
/// sit behind a tunnel or VPN and need well over 2 s to list its models, so
/// only the connect is bounded tightly.
const GATEWAY_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const GATEWAY_RESPONSE_TIMEOUT: Duration = Duration::from_secs(15);

/// Errors from [`Client::probe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    /// Could not connect to the gateway at all.
    Unreachable(String),
    /// The gateway may be there, but the model list did not arrive in time.
    TimedOut(String),
    /// Connected but response was non-2xx or unreadable.
    BadResponse(String),
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProbeError::Unreachable(m) => write!(f, "gateway unreachable: {m}"),
            ProbeError::TimedOut(m) => write!(f, "gateway too slow: {m}"),
            ProbeError::BadResponse(m) => write!(f, "bad probe response: {m}"),
        }
    }
}

impl std::error::Error for ProbeError {}

/// How much a model thinks before it answers, sent as `output_config.effort`.
/// Which levels exist depends on the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

impl std::str::FromStr for Effort {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        [Self::Low, Self::Medium, Self::High, Self::Xhigh, Self::Max]
            .into_iter()
            .find(|level| level.as_str().eq_ignore_ascii_case(text.trim()))
            .ok_or_else(|| format!("{text:?} is not one of low, medium, high, xhigh, max"))
    }
}

/// Blocking client for a single model against a localhost Messages gateway.
#[derive(Clone)]
pub struct Client {
    base_url: String,
    model: String,
    api_key: Option<String>,
    effort: Option<Effort>,
    /// Injectable stream byte cap (tests use a small value).
    stream_byte_cap: usize,
    /// Injectable stream event cap (tests use a small value).
    stream_event_cap: usize,
    /// Limits from the gateway's model list, fetched once per model.
    advertised: std::sync::Arc<std::sync::Mutex<BTreeMap<String, ModelProfile>>>,
    /// Limits the provider named when it refused a request.
    learned: std::sync::Arc<std::sync::Mutex<ModelProfiles>>,
}

// Manual impl: the api key must never reach logs or error output.
impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("stream_byte_cap", &self.stream_byte_cap)
            .field("stream_event_cap", &self.stream_event_cap)
            .finish()
    }
}

impl Client {
    /// Create a client.
    ///
    /// `base_url` trailing slashes are stripped. The model name is stored for
    /// convenience; callers may still override it via [`ModelRequest::model`].
    pub fn new(base_url: &str, model: &str) -> Self {
        Self {
            base_url: normalize_base_url(base_url),
            model: model.to_string(),
            api_key: None,
            effort: None,
            stream_byte_cap: DEFAULT_STREAM_BYTE_CAP,
            stream_event_cap: DEFAULT_STREAM_EVENT_CAP,
            advertised: Default::default(),
            learned: Default::default(),
        }
    }

    /// Attach a gateway API key, sent as both `x-api-key` and
    /// `Authorization: Bearer` on every request (gateways accept either).
    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        let key = key.into();
        self.api_key = if key.is_empty() { None } else { Some(key) };
        self
    }

    /// Ask for this effort on every request. `None` leaves it to the provider.
    pub fn with_effort(mut self, effort: Option<Effort>) -> Self {
        self.effort = effort;
        self
    }

    /// Override the SSE stream byte / event caps (tests).
    pub fn with_stream_caps(mut self, byte_cap: usize, event_cap: usize) -> Self {
        self.stream_byte_cap = byte_cap;
        self.stream_event_cap = event_cap;
        self
    }

    /// Apply the configured auth headers, if any, to a request.
    fn authed(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(key) => req.header("x-api-key", key).bearer_auth(key),
            None => req,
        }
    }

    /// Base URL after trailing-slash normalization.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Default model name configured at construction.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// URL used by [`Client::probe`] (`GET {base}/v1/models`).
    pub fn models_url(&self) -> String {
        format!("{}/v1/models", self.base_url)
    }

    /// URL used by [`Client::stream_turn`] (`POST {base}/v1/messages`).
    pub fn messages_url(&self) -> String {
        format!("{}/v1/messages", self.base_url)
    }
    /// Keep learned model limits in this file across runs.
    pub fn with_profiles(mut self, path: std::path::PathBuf) -> Self {
        self.learned = std::sync::Arc::new(std::sync::Mutex::new(ModelProfiles::open(path)));
        self
    }

    /// Everything known about `model` at this endpoint; see [`crate::model_profile`].
    pub fn profile(&self, model: &str) -> ModelProfile {
        let learned = self
            .learned
            .lock()
            .map(|profiles| profiles.get(&self.base_url, model))
            .unwrap_or_default();
        let known = self
            .advertised
            .lock()
            .ok()
            .and_then(|profiles| profiles.get(model).copied());
        let advertised = known.unwrap_or_else(|| {
            let profile = self
                .models_body(Duration::from_secs(2))
                .ok()
                .map(|data| advertised_profile(&data, model))
                .unwrap_or_default();
            if let Ok(mut profiles) = self.advertised.lock() {
                profiles.insert(model.to_owned(), profile);
            }
            profile
        });
        learned.or(advertised).or(ModelProfile {
            max_output_tokens: registered_output_limit(model),
            context_window: None,
        })
    }

    /// The response limit for this request: the caller's, or the model's.
    fn output_limit(&self, req: &ModelRequest) -> u64 {
        if req.max_tokens != u64::MAX {
            return req.max_tokens;
        }
        self.profile(&req.model).output_tokens()
    }

    /// Take over what a refusal says about the model. Returns the response
    /// limit to try next, or `None` when the error is not about it.
    fn learn_from(&self, model: &str, error: &ClientError, sent: u64) -> Option<u64> {
        let ClientError::Http { status, body } = error else {
            return None;
        };
        let (news, next) = match refusal(*status, body, sent)? {
            Refusal::OutputLimit { profile, stated } => {
                let next = profile.max_output_tokens;
                (
                    if stated {
                        profile
                    } else {
                        ModelProfile::default()
                    },
                    next,
                )
            }
            Refusal::ContextOverflow { window } => (
                ModelProfile {
                    max_output_tokens: None,
                    context_window: window,
                },
                None,
            ),
        };
        if news != ModelProfile::default() {
            if let Ok(mut profiles) = self.learned.lock() {
                if let Err(error) = profiles.learn(&self.base_url, model, news) {
                    eprintln!("greppy: model limits not saved: {error}");
                }
            }
        }
        next
    }

    /// List model ids advertised by `GET {base}/v1/models`.
    ///
    /// Unknown JSON shapes return an empty list rather than failing; the
    /// interactive UI then falls back to the currently selected model.
    pub fn list_models(&self) -> Result<Vec<String>, ProbeError> {
        self.models_body(GATEWAY_RESPONSE_TIMEOUT)
            .map(|body| parse_model_ids(&body))
    }

    /// Probe the gateway: `GET {base}/v1/models` (2 s to connect, 15 s to answer).
    ///
    /// Distinguishes connect failures ([`ProbeError::Unreachable`]) and late
    /// answers ([`ProbeError::TimedOut`]) from non-2xx / garbage
    /// ([`ProbeError::BadResponse`]).
    pub fn probe(&self) -> Result<(), ProbeError> {
        self.models_body(GATEWAY_RESPONSE_TIMEOUT).map(|_| ())
    }

    /// Models and synchronous turns use the same fallible HTTP transport as
    /// interruptible turns. In particular, reading an already-buffered error
    /// body must not panic while resetting a pooled socket's timeouts.
    fn models_body(&self, timeout: Duration) -> Result<String, ProbeError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| {
                ProbeError::Unreachable(format!("create model HTTP runtime: {error}"))
            })?;
        let started = std::time::Instant::now();
        runtime.block_on(async {
            let client = reqwest::Client::builder()
                .connect_timeout(GATEWAY_CONNECT_TIMEOUT)
                .timeout(timeout)
                .build()
                .map_err(|error| {
                    ProbeError::Unreachable(format!("create model HTTP client: {error}"))
                })?;
            let response = self
                .authed(client.get(self.models_url()))
                .send()
                .await
                .map_err(|error| {
                    if error.is_timeout() {
                        ProbeError::TimedOut(with_causes(&error))
                    } else {
                        ProbeError::Unreachable(with_causes(&error))
                    }
                })?;
            let status = response.status();
            let body = response_text(response).await;
            if !status.is_success() {
                let body =
                    body.unwrap_or_else(|error| format!("response body unavailable: {error}"));
                return Err(ProbeError::BadResponse(format!(
                    "HTTP {}: {}",
                    status.as_u16(),
                    truncate(&body, 200)
                )));
            }
            body.map_err(|error| {
                let message = format!("read HTTP {} models response: {error}", status.as_u16());
                if started.elapsed() >= timeout {
                    ProbeError::TimedOut(message)
                } else {
                    ProbeError::BadResponse(message)
                }
            })
        })
    }

    /// Stream one model turn, invoking `on_event` for every parsed event.
    ///
    /// Assembles text blocks (concatenated), tool-use arguments (JSON
    /// fragments joined and parsed at block end), thinking blocks, stop
    /// reason, and usage into a [`TurnResult`].
    pub fn stream_turn(
        &self,
        req: &ModelRequest,
        on_event: &mut dyn FnMut(StreamEvent),
    ) -> Result<TurnResult, ClientError> {
        self.stream_turn_interruptible(req, on_event, &AtomicBool::new(false))
    }

    /// Stream a turn with cancellation during connect, headers, and body reads.
    /// Dropping the request-local async transport closes the active response;
    /// no detached blocking reader or model worker remains after cancellation.
    pub fn stream_turn_interruptible(
        &self,
        req: &ModelRequest,
        on_event: &mut dyn FnMut(StreamEvent),
        cancel: &AtomicBool,
    ) -> Result<TurnResult, ClientError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(ClientError::Cancelled);
        }
        // Model-limit discovery may itself need a request-local runtime. Resolve
        // it before entering the streaming runtime, never by nesting block_on.
        let mut limit = self.output_limit(req);
        // A refused response limit names the right one: twice at most, first a
        // cautious value, then the stated one.
        for _ in 0..2 {
            let result = self.stream_limited(req, limit, on_event, cancel);
            match result
                .as_ref()
                .err()
                .and_then(|error| self.learn_from(&req.model, error, limit))
            {
                Some(next) => limit = next,
                None => return result,
            }
        }
        self.stream_limited(req, limit, on_event, cancel)
    }

    fn stream_limited(
        &self,
        req: &ModelRequest,
        limit: u64,
        on_event: &mut dyn FnMut(StreamEvent),
        cancel: &AtomicBool,
    ) -> Result<TurnResult, ClientError> {
        let mut body =
            to_messages_request_body_with_limit(req, limit).map_err(ClientError::Transport)?;
        if let Some(effort) = self.effort {
            body["output_config"] = serde_json::json!({ "effort": effort.as_str() });
        }
        let body = serde_json::to_string(&body)
            .map_err(|error| ClientError::Transport(format!("serialize model request: {error}")))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| {
                ClientError::Transport(format!("create async model runtime: {error}"))
            })?;
        let _runtime_guard = runtime.enter();
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(600))
            .build()
            .map_err(|error| {
                ClientError::Transport(format!("create model HTTP client: {error}"))
            })?;
        let request = self
            .authed(client.post(self.messages_url()))
            .header("Content-Type", "application/json")
            .header("Accept", "text/event-stream")
            .body(body);
        let response = interruptible_wait(&runtime, cancel, request.send())?
            .map_err(|error| ClientError::Transport(format!("send model request: {error}")))?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = interruptible_wait(&runtime, cancel, response_text(response))?
                .unwrap_or_else(|error| format!("response body unavailable: {error}"));
            return Err(ClientError::Http { status, body });
        }
        let mut reader = InterruptibleReader {
            runtime: &runtime,
            cancel,
            response,
            pending: Vec::new(),
            offset: 0,
        };
        let result = self.consume_sse(&mut reader, on_event);
        if cancel.load(Ordering::Relaxed) {
            Err(ClientError::Cancelled)
        } else {
            result
        }
    }

    /// Parse an SSE body from any `Read` (production HTTP body or test fixture).
    ///
    /// Buffers raw bytes, splits on `\n`, UTF-8-decodes only complete lines
    /// (so multi-byte characters that straddle a read boundary are safe),
    /// and enforces stream byte / event caps.
    pub(crate) fn consume_sse(
        &self,
        reader: &mut dyn Read,
        on_event: &mut dyn FnMut(StreamEvent),
    ) -> Result<TurnResult, ClientError> {
        let mut parser = SseParser::new();
        let mut assembler = TurnAssembler::new();
        let mut byte_buf: Vec<u8> = Vec::new();
        let mut total_bytes: usize = 0;
        let mut total_events: usize = 0;
        let mut read_buf = [0u8; 4096];

        loop {
            let n = match reader.read(&mut read_buf) {
                Ok(n) => n,
                // The answer is there; how the connection ends says nothing.
                Err(_) if assembler.stopped && byte_buf.is_empty() => 0,
                Err(e) => return Err(ClientError::Transport(format!("read model response: {e}"))),
            };
            if n == 0 {
                break;
            }
            total_bytes = total_bytes.saturating_add(n);
            if total_bytes > self.stream_byte_cap {
                return Err(ClientError::Stream(format!(
                    "stream cap exceeded: more than {} bytes",
                    self.stream_byte_cap
                )));
            }
            byte_buf.extend_from_slice(&read_buf[..n]);

            // Split on '\n'; leave a trailing partial line in byte_buf.
            while let Some(nl) = byte_buf.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = byte_buf.drain(..=nl).collect();
                // Drop the trailing '\n'.
                let line_bytes = &line_bytes[..line_bytes.len() - 1];
                let line = std::str::from_utf8(line_bytes)
                    .map_err(|e| ClientError::Stream(format!("invalid utf-8 in SSE line: {e}")))?;
                for item in parser.feed_line(line) {
                    total_events = total_events.saturating_add(1);
                    if total_events > self.stream_event_cap {
                        return Err(ClientError::Stream(format!(
                            "stream cap exceeded: more than {} events",
                            self.stream_event_cap
                        )));
                    }
                    handle_sse_item(item, &mut assembler, on_event)?;
                }
            }
        }

        // Trailing partial line (no final newline).
        if !byte_buf.is_empty() {
            let line = std::str::from_utf8(&byte_buf)
                .map_err(|e| ClientError::Stream(format!("invalid utf-8 in SSE line: {e}")))?;
            for item in parser.feed_line(line) {
                total_events = total_events.saturating_add(1);
                if total_events > self.stream_event_cap {
                    return Err(ClientError::Stream(format!(
                        "stream cap exceeded: more than {} events",
                        self.stream_event_cap
                    )));
                }
                handle_sse_item(item, &mut assembler, on_event)?;
            }
            byte_buf.clear();
        }

        for item in parser.finish() {
            total_events = total_events.saturating_add(1);
            if total_events > self.stream_event_cap {
                return Err(ClientError::Stream(format!(
                    "stream cap exceeded: more than {} events",
                    self.stream_event_cap
                )));
            }
            handle_sse_item(item, &mut assembler, on_event)?;
        }

        assembler.finish()
    }
}

// Keep the existing 10 MiB non-stream body bound without relying on a
// synchronous library's infallible conversion of a buffered socket response.
async fn response_text(mut response: reqwest::Response) -> Result<String, String> {
    const BODY_CAP: usize = 10 * 1024 * 1024;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if body.len().saturating_add(chunk.len()) > BODY_CAP {
            return Err(format!("response body exceeds {BODY_CAP} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|error| format!("invalid UTF-8 response body: {error}"))
}

fn interruptible_wait<T>(
    runtime: &tokio::runtime::Runtime,
    cancel: &AtomicBool,
    future: impl Future<Output = T>,
) -> Result<T, ClientError> {
    runtime.block_on(async {
        tokio::select! {
            biased;
            _ = async {
                loop {
                    if cancel.load(Ordering::Relaxed) { break; }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            } => Err(ClientError::Cancelled),
            result = future => Ok(result),
        }
    })
}

struct InterruptibleReader<'a> {
    runtime: &'a tokio::runtime::Runtime,
    cancel: &'a AtomicBool,
    response: reqwest::Response,
    pending: Vec<u8>,
    offset: usize,
}

impl Read for InterruptibleReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.cancel.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "turn cancelled",
            ));
        }
        while self.offset == self.pending.len() {
            let chunk = interruptible_wait(self.runtime, self.cancel, self.response.chunk())
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::Interrupted, error))?
                .map_err(std::io::Error::other)?;
            let Some(chunk) = chunk else {
                return Ok(0);
            };
            self.pending = chunk.to_vec();
            self.offset = 0;
        }
        let count = buffer.len().min(self.pending.len() - self.offset);
        buffer[..count].copy_from_slice(&self.pending[self.offset..self.offset + count]);
        self.offset += count;
        Ok(count)
    }
}

fn handle_sse_item(
    item: SseItem,
    assembler: &mut TurnAssembler,
    on_event: &mut dyn FnMut(StreamEvent),
) -> Result<(), ClientError> {
    match item {
        SseItem::Event(ev) => {
            assembler.observe(&ev)?;
            on_event(ev);
            Ok(())
        }
        SseItem::MessageStop => assembler.observe_message_stop(),
        // Counted toward the event cap by the caller; nothing to assemble.
        SseItem::Ignored => Ok(()),
        SseItem::Malformed { event_type, detail } => Err(ClientError::Stream(format!(
            "malformed {event_type} event: {detail}"
        ))),
    }
}

/// Strip trailing `/` characters from a base URL.
pub(crate) fn normalize_base_url(base: &str) -> String {
    base.trim().trim_end_matches('/').to_string()
}

pub(crate) fn parse_model_ids(body: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    let push_id = |ids: &mut Vec<String>, raw: &Value| {
        if let Some(id) = raw.as_str() {
            if !id.is_empty() && !ids.iter().any(|existing| existing == id) {
                ids.push(id.to_string());
            }
        } else if let Some(id) = raw.get("id").and_then(Value::as_str) {
            if !id.is_empty() && !ids.iter().any(|existing| existing == id) {
                ids.push(id.to_string());
            }
        }
    };
    if let Some(arr) = value.get("data").and_then(Value::as_array) {
        for item in arr {
            push_id(&mut ids, item);
        }
    } else if let Some(arr) = value.get("models").and_then(Value::as_array) {
        for item in arr {
            push_id(&mut ids, item);
        }
    } else if let Some(arr) = value.as_array() {
        for item in arr {
            push_id(&mut ids, item);
        }
    }
    ids
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    // Back off to a char boundary so we never panic on multibyte UTF-8.
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Limits of the exact advertised model.
fn advertised_profile(data: &str, model: &str) -> ModelProfile {
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        return ModelProfile::default();
    };
    let Some(models) = value
        .get("data")
        .or_else(|| value.get("models"))
        .and_then(Value::as_array)
    else {
        return ModelProfile::default();
    };
    let lookup = |id: &str| {
        models
            .iter()
            .find(|m| m.get("id").and_then(Value::as_str) == Some(id))
            .map(from_catalog_entry)
            .unwrap_or_default()
    };
    lookup(model).or(lookup(capability_model_id(model)))
}

/// Recognize only gateway thinking grammar for capability lookup; never rewrite the wire ID.
/// https://github.com/router-for-me/CLIProxyAPI/blob/585f97deac9aa57c700301221fb1a7085e1827cc/internal/thinking/suffix.go
fn capability_model_id(model: &str) -> &str {
    let Some((base, suffix)) = model.strip_suffix(')').and_then(|m| m.rsplit_once('(')) else {
        return model;
    };
    let level = suffix.to_ascii_lowercase();
    let valid = matches!(
        level.as_str(),
        "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "none" | "auto" | "-1"
    ) || suffix.parse::<i64>().is_ok_and(|n| n >= 0);
    if valid && !base.is_empty() {
        base
    } else {
        model
    }
}

/// Exact model IDs from the gateway's primary registry, not context-size guesses.
/// https://github.com/router-for-me/CLIProxyAPI/blob/585f97deac9aa57c700301221fb1a7085e1827cc/internal/registry/models/models.json
fn registered_output_limit(model: &str) -> Option<u64> {
    match capability_model_id(model) {
        "kimi-k3.1-pro" | "kimi-k3.1-pro-highspeed" => Some(65536),
        "grok-4.7" | "grok-4.7-build-fast" => Some(500000),
        _ => None,
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::*;

    fn request(model: &str, max_tokens: u64) -> ModelRequest {
        ModelRequest {
            model: model.into(),
            system: None,
            messages: vec![],
            tools: vec![],
            tool_choice: crate::protocol::ToolChoice::Auto,
            max_tokens,
        }
    }

    /// The limit sent for `model` when the catalog states `advertised`.
    fn limit(client: &Client, model: &str, advertised: Option<u64>) -> u64 {
        client.advertised.lock().unwrap().insert(
            model.into(),
            ModelProfile {
                max_output_tokens: advertised,
                context_window: None,
            },
        );
        client.output_limit(&request(model, u64::MAX))
    }

    #[test]
    fn output_limit_comes_from_metadata_registry_or_default() {
        let client = Client::new("http://127.0.0.1:1", "kimi-k3.1-pro");
        assert_eq!(limit(&client, "kimi-k3.1-pro", None), 65536);
        assert_eq!(limit(&client, "kimi-k3.1-pro", Some(16000)), 16000);
        assert_eq!(limit(&client, "unregistered", None), 32_000);
        assert_eq!(client.output_limit(&request("unregistered", 1234)), 1234);
        assert_eq!(registered_output_limit("kimi-k3.1-pro-extra"), None);
    }

    #[test]
    fn output_limit_understands_the_gateway_reasoning_suffix() {
        let client = Client::new("http://127.0.0.1:1", "kimi-k3.1-pro(high)");
        for suffix in [
            "high", "HIGH", "4096", "08192", "+1", "0", "-1", "none", "auto",
        ] {
            let model = format!("kimi-k3.1-pro({suffix})");
            assert_eq!(limit(&client, &model, None), 65536, "{model}");
        }
        for unknown in [
            "kimi-k3.1-pro-extra(high)",
            "kimi-k3.1-pro(unknown)",
            "kimi-k3.1-pro(high)extra",
            "unknown-model(high)",
            "kimi-k3.1-pro(9223372036854775808)",
            "kimi-k3.1-pro(１２３)",
            "kimi-k3.1-pro(١٢٣)",
        ] {
            assert_eq!(limit(&client, unknown, None), 32_000, "{unknown}");
        }
        let model = "kimi-k3.1-pro(high)";
        let metadata = r#"{"data":[{"id":"kimi-k3.1-pro","max_completion_tokens":11111},{"id":"kimi-k3.1-pro(high)","max_completion_tokens":22222}]}"#;
        assert_eq!(output(metadata, model), Some(22222));
        let base_only = r#"{"data":[{"id":"kimi-k3.1-pro","max_completion_tokens":11111}]}"#;
        assert_eq!(output(base_only, model), Some(11111));
    }

    fn output(metadata: &str, model: &str) -> Option<u64> {
        advertised_profile(metadata, model).max_output_tokens
    }

    #[test]
    fn only_exact_advertised_limits_are_used() {
        let metadata = r#"{"data":[{"id":"m","context_length":100000,"max_output_tokens":16000},{"id":"other","max_output_tokens":64000}]}"#;
        assert_eq!(output(metadata, "m"), Some(16000));
        assert_eq!(output(metadata, "missing"), None);
        assert_eq!(
            output(r#"{"data":[{"id":"m","context_length":100000}]}"#, "m"),
            None
        );
    }
    #[test]
    fn assembler_preserves_real_signature() {
        let mut assembler = TurnAssembler::new();
        assembler
            .observe(&StreamEvent::Started { model: "m".into() })
            .unwrap();
        assembler
            .observe(&StreamEvent::ThinkingDelta {
                text: "reason".into(),
            })
            .unwrap();
        assembler
            .observe(&StreamEvent::ThinkingSignatureDelta {
                signature: "sig".into(),
            })
            .unwrap();
        assembler
            .observe(&StreamEvent::BlockFinished { index: 0 })
            .unwrap();
        assembler
            .observe(&StreamEvent::Finished {
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            })
            .unwrap();
        let result = assembler.finish().unwrap();
        assert_eq!(
            result.message.content[0],
            ContentPart::SignedThinking {
                text: "reason".into(),
                signature: "sig".into()
            }
        );
    }
}

/// Currently-open content block while streaming.
#[derive(Debug)]
enum OpenBlock {
    None,
    Text {
        index: usize,
        text: String,
    },
    Thinking {
        index: usize,
        text: String,
        signature: String,
    },
}

#[derive(Debug)]
struct OpenTool {
    id: String,
    name: String,
    args_json: String,
}

/// Accumulates stream events into a final assistant message.
///
/// Text/thinking blocks are sequential; tool-use blocks can overlap by index.
/// Each tool accumulates its own arguments until its explicit stop. The
/// assembler refuses to silently flush half-finished blocks. Requires a seen
/// `message_start` and a terminal stop (`message_delta` with stop_reason, or
/// `message_stop`).
#[derive(Debug)]
struct TurnAssembler {
    open: OpenBlock,
    open_tools: BTreeMap<usize, OpenTool>,
    /// Completed parts as `(index, part)`.
    parts: Vec<(usize, ContentPart)>,
    stop_reason: Option<StopReason>,
    usage: Usage,
    seen_message_start: bool,
    seen_terminal: bool,
    /// After `message_stop`, which ends the stream.
    stopped: bool,
    /// Index of the next text/thinking block opened by a delta (silent starts
    /// do not carry an index into the assembler; we track via BlockFinished).
    next_soft_index: usize,
}

impl TurnAssembler {
    fn new() -> Self {
        Self {
            open: OpenBlock::None,
            open_tools: BTreeMap::new(),
            parts: Vec::new(),
            stop_reason: None,
            usage: Usage::default(),
            seen_message_start: false,
            seen_terminal: false,
            stopped: false,
            next_soft_index: 0,
        }
    }

    fn observe(&mut self, ev: &StreamEvent) -> Result<(), ClientError> {
        if self.seen_terminal {
            return Err(ClientError::Stream("event after terminal stop".to_string()));
        }
        match ev {
            StreamEvent::Started { .. } => {
                if self.seen_message_start {
                    return Err(ClientError::Stream("duplicate message_start".to_string()));
                }
                self.seen_message_start = true;
                Ok(())
            }
            StreamEvent::TextDelta { text } => {
                if text.is_empty() {
                    return Ok(());
                }
                self.append_text(text)
            }
            StreamEvent::ThinkingDelta { text } => {
                if text.is_empty() {
                    return Ok(());
                }
                self.append_thinking(text)
            }
            StreamEvent::ThinkingSignatureDelta { signature } => {
                if matches!(self.open, OpenBlock::None) {
                    self.append_thinking("")?;
                }
                match &mut self.open {
                    OpenBlock::Thinking { signature: acc, .. } => {
                        acc.push_str(signature);
                        Ok(())
                    }
                    _ => Err(ClientError::Stream(
                        "signature outside thinking block".into(),
                    )),
                }
            }
            StreamEvent::ToolCallStarted { index, id, name } => {
                if !matches!(self.open, OpenBlock::None) {
                    return Err(ClientError::Stream(
                        "tool_use start while a content block is open".to_string(),
                    ));
                }
                if self.open_tools.contains_key(index)
                    || self.parts.iter().any(|(seen, _)| seen == index)
                {
                    return Err(ClientError::Stream(format!(
                        "duplicate tool block index: {index}"
                    )));
                }
                self.open_tools.insert(
                    *index,
                    OpenTool {
                        id: id.clone(),
                        name: name.clone(),
                        args_json: String::new(),
                    },
                );
                // Soft indices track the highest seen block index + 1.
                self.next_soft_index = self.next_soft_index.max(index.saturating_add(1));
                Ok(())
            }
            StreamEvent::ToolCallArgumentsDelta {
                index,
                json_fragment,
            } => match self.open_tools.get_mut(index) {
                Some(tool) => {
                    tool.args_json.push_str(json_fragment);
                    Ok(())
                }
                None => Err(ClientError::Stream(format!(
                    "tool argument delta without an open tool block at index {index}"
                ))),
            },
            StreamEvent::BlockFinished { index } => self.flush_open(*index),
            StreamEvent::Finished { stop_reason, usage } => {
                if !matches!(self.open, OpenBlock::None) || !self.open_tools.is_empty() {
                    return Err(ClientError::Stream(
                        "terminal event while a content block is open".to_string(),
                    ));
                }
                self.stop_reason = Some(stop_reason.clone());
                self.usage = *usage;
                self.seen_terminal = true;
                Ok(())
            }
            StreamEvent::Error { message } => Err(ClientError::Stream(message.clone())),
        }
    }

    fn observe_message_stop(&mut self) -> Result<(), ClientError> {
        if !matches!(self.open, OpenBlock::None) || !self.open_tools.is_empty() {
            return Err(ClientError::Stream(
                "terminal event while a content block is open".to_string(),
            ));
        }
        self.stopped = true;
        self.seen_terminal = true;
        Ok(())
    }

    fn append_text(&mut self, text: &str) -> Result<(), ClientError> {
        if !self.open_tools.is_empty() {
            return Err(ClientError::Stream(
                "text delta while tool blocks are open".into(),
            ));
        }
        match &mut self.open {
            OpenBlock::Text { text: acc, .. } => {
                acc.push_str(text);
                Ok(())
            }
            OpenBlock::None => {
                let index = self.next_soft_index;
                self.open = OpenBlock::Text {
                    index,
                    text: text.to_string(),
                };
                Ok(())
            }
            _ => Err(ClientError::Stream(
                "text delta while a non-text content block is open".to_string(),
            )),
        }
    }

    fn append_thinking(&mut self, text: &str) -> Result<(), ClientError> {
        if !self.open_tools.is_empty() {
            return Err(ClientError::Stream(
                "thinking delta while tool blocks are open".into(),
            ));
        }
        match &mut self.open {
            OpenBlock::Thinking { text: acc, .. } => {
                acc.push_str(text);
                Ok(())
            }
            OpenBlock::None => {
                let index = self.next_soft_index;
                self.open = OpenBlock::Thinking {
                    index,
                    text: text.to_string(),
                    signature: String::new(),
                };
                Ok(())
            }
            _ => Err(ClientError::Stream(
                "thinking delta while a non-thinking content block is open".to_string(),
            )),
        }
    }

    fn flush_open(&mut self, index: usize) -> Result<(), ClientError> {
        if let Some(tool) = self.open_tools.remove(&index) {
            self.parts.push((
                index,
                ContentPart::ToolCall {
                    id: tool.id,
                    name: tool.name,
                    arguments: parse_arguments(&tool.args_json),
                },
            ));
            self.next_soft_index = self.next_soft_index.max(index.saturating_add(1));
            return Ok(());
        }
        if !self.open_tools.is_empty() || self.parts.iter().any(|(seen, _)| *seen == index) {
            return Err(ClientError::Stream(format!(
                "block stop without an open block at index {index}"
            )));
        }
        match std::mem::replace(&mut self.open, OpenBlock::None) {
            OpenBlock::None => {
                // Silent text/thinking start may produce a BlockFinished with
                // no deltas; treat as an empty text part so indices stay coherent.
                self.parts.push((
                    index,
                    ContentPart::Text {
                        text: String::new(),
                    },
                ));
                self.next_soft_index = self.next_soft_index.max(index.saturating_add(1));
                Ok(())
            }
            OpenBlock::Text {
                index: open_idx,
                text,
            } => {
                if open_idx != index && !text.is_empty() {
                    // Soft-opened text used next_soft_index; accept the stop's index.
                }
                self.parts.push((index, ContentPart::Text { text }));
                self.next_soft_index = self.next_soft_index.max(index.saturating_add(1));
                Ok(())
            }
            OpenBlock::Thinking {
                index: open_idx,
                text,
                signature,
            } => {
                let _ = open_idx;
                let part = if signature.is_empty() {
                    ContentPart::Thinking { text }
                } else {
                    ContentPart::SignedThinking { text, signature }
                };
                self.parts.push((index, part));
                self.next_soft_index = self.next_soft_index.max(index.saturating_add(1));
                Ok(())
            }
        }
    }

    fn finish(mut self) -> Result<TurnResult, ClientError> {
        // Never silently flush a half-finished block (especially tool_use): an
        // unfinished tool call must not finalize a turn.
        if !matches!(self.open, OpenBlock::None) || !self.open_tools.is_empty() {
            return Err(ClientError::Stream(
                "stream ended with an open content block".to_string(),
            ));
        }

        if !self.seen_message_start {
            return Err(ClientError::Incomplete("missing message_start".to_string()));
        }
        if !self.seen_terminal {
            return Err(ClientError::Incomplete(
                "missing terminal stop (message_delta/message_stop)".to_string(),
            ));
        }

        self.parts.sort_by_key(|(i, _)| *i);
        let content: Vec<ContentPart> = self.parts.into_iter().map(|(_, p)| p).collect();

        // message_delta supplies the real stop_reason; message_stop alone is still
        // a valid terminal (no fabrication of "missing_stop_reason").
        let stop_reason = self
            .stop_reason
            .unwrap_or(StopReason::Other("message_stop".to_string()));

        Ok(TurnResult {
            message: Message {
                role: Role::Assistant,
                content,
            },
            stop_reason,
            usage: self.usage,
        })
    }
}

fn parse_arguments(raw: &str) -> Value {
    if raw.is_empty() {
        return Value::Object(serde_json::Map::new());
    }
    let parsed = serde_json::from_str(raw)
        .or_else(|_| serde_json::from_str(&escape_controls(raw)))
        .unwrap_or_else(|_| Value::String(raw.to_string()));
    // Some models encode the object once more, as a string.
    match &parsed {
        Value::String(text) => match serde_json::from_str(text) {
            Ok(inner @ Value::Object(_)) => inner,
            _ => parsed,
        },
        _ => parsed,
    }
}

/// Line breaks and tabs that stand unescaped in the strings of a JSON text.
fn escape_controls(raw: &str) -> String {
    let mut text = String::with_capacity(raw.len() + 16);
    let (mut quoted, mut escaped) = (false, false);
    for c in raw.chars() {
        if quoted && c.is_ascii_control() {
            text.push_str(&format!("\\u{:04x}", c as u32));
            escaped = false;
            continue;
        }
        if c == '"' && !escaped {
            quoted = !quoted;
        }
        escaped = quoted && c == '\\' && !escaped;
        text.push(c);
    }
    text
}

/// An HTTP error names only the address; why it failed is in its causes.
fn with_causes(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        text.push_str(&format!(": {error}"));
        cause = error.source();
    }
    text
}

/// Map a probe/transport classification for tests without opening sockets.
pub fn classify_probe_transport_error(msg: &str) -> ProbeError {
    ProbeError::Unreachable(msg.to_string())
}

/// Map a non-2xx probe status into [`ProbeError::BadResponse`].
pub fn classify_probe_http_status(status: u16, body: &str) -> ProbeError {
    ProbeError::BadResponse(format!("HTTP {status}: {}", truncate(body, 200)))
}

/// Drive the SSE consumer over an in-memory body (tests).
#[cfg(test)]
pub(crate) fn consume_sse_for_test(
    body: &[u8],
    byte_cap: usize,
    event_cap: usize,
) -> Result<(TurnResult, Vec<StreamEvent>), ClientError> {
    let client = Client::new("http://127.0.0.1:9", "test").with_stream_caps(byte_cap, event_cap);
    let mut events = Vec::new();
    let mut cursor = std::io::Cursor::new(body);
    let turn = client.consume_sse(&mut cursor, &mut |ev| events.push(ev))?;
    Ok((turn, events))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::map_stop_reason;

    #[test]
    fn consume_truncated_parallel_tools_never_finalizes_unstopped_calls() {
        let fixture = include_str!("../tests/fixtures/glm-parallel-tools.sse");
        // Preserve the captured wire bytes even when Git checks out CRLF.
        let newline = if fixture.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };

        for (stop_index, expected_stops) in [(2, vec![]), (3, vec![2])] {
            let marker = format!(
                "event: content_block_stop{newline}data: {{\"type\":\"content_block_stop\",\"index\":{stop_index}}}"
            );
            let (truncated, _) = fixture.split_once(&marker).expect("captured stop marker");
            let mut events = Vec::new();
            let mut reader = std::io::Cursor::new(truncated.as_bytes());
            let error = Client::new("http://127.0.0.1:9", "test")
                .consume_sse(&mut reader, &mut |event| events.push(event))
                .expect_err("EOF with one or both concurrent tools open must fail");
            assert!(
                matches!(error, ClientError::Stream(ref message)
                if message.contains("open content block")),
                "{error:?}"
            );
            let starts: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    StreamEvent::ToolCallStarted { index, .. } => Some(*index),
                    _ => None,
                })
                .collect();
            let stops: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    StreamEvent::BlockFinished { index } if *index >= 2 => Some(*index),
                    _ => None,
                })
                .collect();
            assert_eq!(starts, vec![2, 3]);
            assert_eq!(stops, expected_stops);
            assert!(!events
                .iter()
                .any(|event| matches!(event, StreamEvent::Finished { .. })));
        }
    }

    /// What the model said is not asked for again because of how the
    /// connection ended.
    #[test]
    fn an_answer_that_is_complete_survives_a_broken_connection() {
        struct Broken<'a>(&'a [u8]);
        impl Read for Broken<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                match self.0.read(buffer) {
                    Ok(0) => Err(std::io::Error::other("connection reset")),
                    read => read,
                }
            }
        }
        let fixture = include_str!("../tests/fixtures/glm-parallel-tools.sse");
        let read = |body: &str| {
            Client::new("http://127.0.0.1:9", "test")
                .consume_sse(&mut Broken(body.as_bytes()), &mut |_| {})
        };
        let whole = consume_sse_for_test(fixture.as_bytes(), fixture.len(), 1000).unwrap();
        assert_eq!(read(fixture).unwrap(), whole.0);
        let (before_stop, _) = fixture.split_once("event: message_stop").unwrap();
        let (within, _) = fixture.split_once("event: content_block_stop").unwrap();
        for part in [before_stop, within] {
            assert!(matches!(read(part), Err(ClientError::Transport(_))));
        }
    }

    #[test]
    fn consume_parallel_tool_events_after_terminal_are_stream_errors() {
        let fixture = include_str!("../tests/fixtures/glm-parallel-tools.sse");
        // Preserve the captured wire bytes even when Git checks out CRLF.
        let newline = if fixture.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };

        let (before_message_stop, _) = fixture
            .split_once(&format!("event: message_stop{newline}"))
            .expect("captured terminal trailer");
        let late_events = [
            (
                "content_block_start",
                serde_json::json!({"type":"content_block_start","index":4,"content_block":{"type":"tool_use","id":"late","name":"greppy","input":{}}}),
            ),
            (
                "content_block_delta",
                serde_json::json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
            ),
            (
                "content_block_stop",
                serde_json::json!({"type":"content_block_stop","index":3}),
            ),
        ];
        for (prefix, expected) in [
            (before_message_stop, "event after terminal stop"),
            (fixture, "event after stream stopped"),
        ] {
            for (name, data) in &late_events {
                let body = format!("{prefix}event: {name}\ndata: {data}\n\n");
                let error = consume_sse_for_test(body.as_bytes(), body.len(), 1000)
                    .expect_err("late tool event must not reopen a completed turn");
                assert!(
                    matches!(error, ClientError::Stream(ref message)
                    if message.contains(expected)),
                    "{name}: {error:?}"
                );
            }
        }
    }

    #[test]
    fn consume_captured_parallel_tool_response_preserves_both_calls() {
        let fixture = include_bytes!("../tests/fixtures/glm-parallel-tools.sse");
        let (turn, events) = consume_sse_for_test(fixture, fixture.len(), 1000)
            .expect("captured concurrent tool-use blocks assemble");
        assert_eq!(turn.stop_reason, StopReason::ToolUse);
        let calls: Vec<_> = turn
            .message
            .content
            .into_iter()
            .filter(|part| matches!(part, ContentPart::ToolCall { .. }))
            .collect();
        assert_eq!(
            calls,
            vec![
                ContentPart::ToolCall {
                    id: "call_5fa6967629d34f238f6ff6f9".into(),
                    name: "greppy".into(),
                    arguments: serde_json::json!({"args": ["where-am-i"]}),
                },
                ContentPart::ToolCall {
                    id: "call_bbec7d7ef9a548ad9a9e75a8".into(),
                    name: "greppy".into(),
                    arguments: serde_json::json!({"args": ["web", "session", "create", "--profile", "project", "--json"]}),
                },
            ]
        );
        let indices: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ToolCallStarted { index, .. } => Some(*index),
                _ => None,
            })
            .collect();
        assert_eq!(indices, vec![2, 3]);
        assert_eq!(turn.usage.input_tokens, 2577);
        assert_eq!(turn.usage.output_tokens, 192);
    }

    #[test]
    fn assembler_parallel_tools_require_each_stop_and_keep_index_order() {
        let mut assembler = TurnAssembler::new();
        assembler
            .observe(&StreamEvent::Started { model: "m".into() })
            .unwrap();
        for index in [2, 3] {
            assembler
                .observe(&StreamEvent::ToolCallStarted {
                    index,
                    id: format!("t{index}"),
                    name: "g".into(),
                })
                .unwrap();
        }
        assert!(assembler
            .observe(&StreamEvent::ToolCallStarted {
                index: 2,
                id: "duplicate".into(),
                name: "g".into(),
            })
            .is_err());
        assert!(assembler
            .observe(&StreamEvent::ToolCallArgumentsDelta {
                index: 4,
                json_fragment: "{}".into(),
            })
            .is_err());
        for (index, fragment) in [(3, "{\"b\":"), (2, "{\"a\":1}"), (3, "2}")] {
            assembler
                .observe(&StreamEvent::ToolCallArgumentsDelta {
                    index,
                    json_fragment: fragment.into(),
                })
                .unwrap();
        }
        assembler
            .observe(&StreamEvent::BlockFinished { index: 3 })
            .unwrap();
        assert!(assembler
            .observe(&StreamEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
            })
            .is_err());
        assert!(assembler.observe_message_stop().is_err());
        assert!(assembler
            .observe(&StreamEvent::BlockFinished { index: 3 })
            .is_err());
        assembler
            .observe(&StreamEvent::BlockFinished { index: 2 })
            .unwrap();
        assembler
            .observe(&StreamEvent::Finished {
                stop_reason: StopReason::ToolUse,
                usage: Usage::default(),
            })
            .unwrap();
        let turn = assembler.finish().unwrap();
        assert_eq!(
            turn.message.content,
            vec![
                ContentPart::ToolCall {
                    id: "t2".into(),
                    name: "g".into(),
                    arguments: serde_json::json!({"a": 1}),
                },
                ContentPart::ToolCall {
                    id: "t3".into(),
                    name: "g".into(),
                    arguments: serde_json::json!({"b": 2}),
                },
            ]
        );

        let mut unfinished = TurnAssembler::new();
        unfinished
            .observe(&StreamEvent::Started { model: "m".into() })
            .unwrap();
        unfinished
            .observe(&StreamEvent::ToolCallStarted {
                index: 0,
                id: "open".into(),
                name: "g".into(),
            })
            .unwrap();
        assert!(unfinished.finish().is_err());
    }

    #[test]
    fn normalize_base_url_strips_trailing_slashes() {
        assert_eq!(
            normalize_base_url("http://127.0.0.1:8317/"),
            "http://127.0.0.1:8317"
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:8317///"),
            "http://127.0.0.1:8317"
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:8317"),
            "http://127.0.0.1:8317"
        );
    }

    #[test]
    fn client_urls() {
        let c = Client::new("http://127.0.0.1:8317/", "claude-sonnet-4-20250514");
        assert_eq!(c.base_url(), "http://127.0.0.1:8317");
        assert_eq!(c.models_url(), "http://127.0.0.1:8317/v1/models");
        assert_eq!(c.messages_url(), "http://127.0.0.1:8317/v1/messages");
        assert_eq!(c.model(), "claude-sonnet-4-20250514");
    }

    #[test]
    fn parse_model_ids_accepts_openai_and_anthropic_shapes() {
        assert_eq!(
            parse_model_ids(r#"{"data":[{"id":"test"},{"id":"other"}]}"#),
            vec!["test".to_string(), "other".to_string()]
        );
        assert_eq!(
            parse_model_ids(r#"{"models":["alpha",{"id":"beta"}]}"#),
            vec!["alpha".to_string(), "beta".to_string()]
        );
        assert_eq!(parse_model_ids("not json"), Vec::<String>::new());
        assert_eq!(parse_model_ids("{}"), Vec::<String>::new());
    }

    #[test]
    fn probe_error_mapping() {
        let u = classify_probe_transport_error("Connection refused");
        assert!(matches!(u, ProbeError::Unreachable(_)));
        assert!(u.to_string().contains("unreachable"));

        let b = classify_probe_http_status(503, "nope");
        assert!(matches!(b, ProbeError::BadResponse(_)));
        assert!(b.to_string().contains("503"));
    }

    const HAPPY_PATH_SSE: &str = "\
event: message_start
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_01\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-20250514\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":100,\"output_tokens\":1}}}

event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"I'll list \"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"the files.\"}}

event: content_block_stop
data: {\"type\":\"content_block_stop\",\"index\":0}

event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01\",\"name\":\"bash\",\"input\":{}}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\"\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\": \\\"ls\\\"}\"}}

event: content_block_stop
data: {\"type\":\"content_block_stop\",\"index\":1}

event: message_delta
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":42}}

event: message_stop
data: {\"type\":\"message_stop\"}

";

    #[test]
    fn assemble_turn_from_happy_path_events() {
        let (turn, _) = consume_sse_for_test(
            HAPPY_PATH_SSE.as_bytes(),
            DEFAULT_STREAM_BYTE_CAP,
            DEFAULT_STREAM_EVENT_CAP,
        )
        .expect("assemble");
        assert_eq!(turn.stop_reason, StopReason::ToolUse);
        assert_eq!(turn.usage.output_tokens, 42);
        assert_eq!(turn.usage.input_tokens, 100);
        assert_eq!(turn.message.role, Role::Assistant);
        assert_eq!(turn.message.content.len(), 2);
        match &turn.message.content[0] {
            ContentPart::Text { text } => assert_eq!(text, "I'll list the files."),
            other => panic!("expected text, got {other:?}"),
        }
        match &turn.message.content[1] {
            ContentPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id, "toolu_01");
                assert_eq!(name, "bash");
                assert_eq!(arguments, &serde_json::json!({"command": "ls"}));
            }
            other => panic!("expected tool call, got {other:?}"),
        }
    }

    #[test]
    fn garbage_json_on_recognized_event_is_stream_error() {
        let body = b"event: message_start\ndata: {not-json\n\n";
        let err = consume_sse_for_test(body, DEFAULT_STREAM_BYTE_CAP, DEFAULT_STREAM_EVENT_CAP)
            .expect_err("must fail");
        assert!(matches!(err, ClientError::Stream(_)), "got {err:?}");
        assert!(err.to_string().contains("malformed") || err.to_string().contains("message_start"));
    }

    #[test]
    fn truncated_stream_is_incomplete() {
        // message_start only — no terminal stop.
        let body = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"model\":\"m\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n",
            "\n",
        );
        let err = consume_sse_for_test(
            body.as_bytes(),
            DEFAULT_STREAM_BYTE_CAP,
            DEFAULT_STREAM_EVENT_CAP,
        )
        .expect_err("must be incomplete");
        assert!(matches!(err, ClientError::Incomplete(_)), "got {err:?}");
        assert!(err.to_string().contains("terminal") || err.to_string().contains("missing"));
    }

    #[test]
    fn missing_message_start_is_stream_error() {
        // State machine rejects content before message_start as a stream error
        // (not a successful Incomplete after the fact).
        let body = concat!(
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n",
            "\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n",
            "\n",
        );
        let err = consume_sse_for_test(
            body.as_bytes(),
            DEFAULT_STREAM_BYTE_CAP,
            DEFAULT_STREAM_EVENT_CAP,
        )
        .expect_err("must be stream error");
        assert!(matches!(err, ClientError::Stream(_)), "got {err:?}");
    }

    #[test]
    fn empty_stream_is_incomplete_missing_start() {
        let err = consume_sse_for_test(b"", DEFAULT_STREAM_BYTE_CAP, DEFAULT_STREAM_EVENT_CAP)
            .expect_err("must be incomplete");
        assert!(matches!(err, ClientError::Incomplete(_)), "got {err:?}");
        assert!(err.to_string().contains("message_start"));
    }

    #[test]
    fn stream_byte_cap_exceeded() {
        // Build a stream larger than a tiny cap.
        let mut body = String::from(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"m\"}}\n\n",
        );
        for _ in 0..50 {
            body.push_str(
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"xxxxxxxx\"}}\n\n",
            );
        }
        let err = consume_sse_for_test(body.as_bytes(), 200, DEFAULT_STREAM_EVENT_CAP)
            .expect_err("must hit byte cap");
        match err {
            ClientError::Stream(m) => {
                assert!(m.contains("stream cap exceeded"), "msg={m}");
                assert!(m.contains("bytes"), "msg={m}");
            }
            other => panic!("expected Stream, got {other:?}"),
        }
    }

    #[test]
    fn stream_event_cap_exceeded() {
        let mut body = String::from(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"m\"}}\n\n",
        );
        // Open a block so content_block_delta is legal under the state machine.
        body.push_str(
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        );
        for _ in 0..20 {
            body.push_str(
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"x\"}}\n\n",
            );
        }
        let err = consume_sse_for_test(body.as_bytes(), DEFAULT_STREAM_BYTE_CAP, 5)
            .expect_err("must hit event cap");
        match err {
            ClientError::Stream(m) => {
                assert!(m.contains("stream cap exceeded"), "msg={m}");
                assert!(m.contains("events"), "msg={m}");
            }
            other => panic!("expected Stream, got {other:?}"),
        }
    }

    #[test]
    fn stream_event_cap_counts_ping_flood() {
        // Pings do not emit StreamEvents but must still count toward the cap.
        let mut body = String::from(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"m\"}}\n\n",
        );
        for _ in 0..20 {
            body.push_str("event: ping\ndata: {}\n\n");
        }
        let err = consume_sse_for_test(body.as_bytes(), DEFAULT_STREAM_BYTE_CAP, 5)
            .expect_err("must hit event cap on pings");
        match err {
            ClientError::Stream(m) => {
                assert!(m.contains("stream cap exceeded"), "msg={m}");
                assert!(m.contains("events"), "msg={m}");
            }
            other => panic!("expected Stream, got {other:?}"),
        }
    }

    #[test]
    fn stream_event_cap_counts_unknown_event_flood() {
        // Unknown event types are ignored for protocol but still count.
        let mut body = String::from(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"m\"}}\n\n",
        );
        for _ in 0..20 {
            body.push_str("event: something_novel\ndata: {\"foo\":1}\n\n");
        }
        let err = consume_sse_for_test(body.as_bytes(), DEFAULT_STREAM_BYTE_CAP, 5)
            .expect_err("must hit event cap on unknown events");
        match err {
            ClientError::Stream(m) => {
                assert!(m.contains("stream cap exceeded"), "msg={m}");
                assert!(m.contains("events"), "msg={m}");
            }
            other => panic!("expected Stream, got {other:?}"),
        }
    }

    #[test]
    fn truncated_open_block_is_stream_error_not_silent_flush() {
        let body = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"model\":\"m\"}}\n",
            "\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"bash\",\"input\":{}}}\n",
            "\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"c\"}}\n",
            "\n",
            // Stream ends mid-block — no stop, no terminal.
        );
        let err = consume_sse_for_test(
            body.as_bytes(),
            DEFAULT_STREAM_BYTE_CAP,
            DEFAULT_STREAM_EVENT_CAP,
        )
        .expect_err("must not silently finalize open tool block");
        // Either Incomplete (no terminal) or Stream (open block) is correct;
        // silent success is not.
        assert!(
            matches!(err, ClientError::Stream(_) | ClientError::Incomplete(_)),
            "got {err:?}"
        );
        assert!(!matches!(err, ClientError::Transport(_)), "got {err:?}");
    }

    #[test]
    fn multibyte_utf8_at_every_byte_split_is_stable() {
        // Multibyte text that straddles many read boundaries.
        let text = "héllo wörld → ✓";
        let escaped = text; // already valid JSON string content
        let body = format!(
            "event: message_start\n\
data: {{\"type\":\"message_start\",\"message\":{{\"model\":\"m\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":0}}}}}}\n\
\n\
event: content_block_start\n\
data: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\
\n\
event: content_block_delta\n\
data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{escaped}\"}}}}\n\
\n\
event: content_block_stop\n\
data: {{\"type\":\"content_block_stop\",\"index\":0}}\n\
\n\
event: message_delta\n\
data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\",\"stop_sequence\":null}},\"usage\":{{\"output_tokens\":3}}}}\n\
\n\
event: message_stop\n\
data: {{\"type\":\"message_stop\"}}\n\
\n"
        );
        let bytes = body.as_bytes();

        let (baseline_turn, baseline_events) =
            consume_sse_for_test(bytes, DEFAULT_STREAM_BYTE_CAP, DEFAULT_STREAM_EVENT_CAP)
                .expect("baseline");
        match &baseline_turn.message.content[0] {
            ContentPart::Text { text: t } => assert_eq!(t, text),
            other => panic!("expected text, got {other:?}"),
        }

        // Chunking reader: deliver the body in fixed-size chunks of every
        // size 1..16, and also at every mid-body split for size 1.
        for chunk_size in 1..=16 {
            struct Chunked<'a> {
                data: &'a [u8],
                chunk: usize,
            }
            impl Read for Chunked<'_> {
                fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                    if self.data.is_empty() {
                        return Ok(0);
                    }
                    let n = self.chunk.min(self.data.len()).min(buf.len());
                    buf[..n].copy_from_slice(&self.data[..n]);
                    self.data = &self.data[n..];
                    Ok(n)
                }
            }
            let client = Client::new("http://127.0.0.1:9", "test")
                .with_stream_caps(DEFAULT_STREAM_BYTE_CAP, DEFAULT_STREAM_EVENT_CAP);
            let mut events = Vec::new();
            let mut reader = Chunked {
                data: bytes,
                chunk: chunk_size,
            };
            let turn = client
                .consume_sse(&mut reader, &mut |ev| events.push(ev))
                .unwrap_or_else(|e| panic!("chunk_size={chunk_size}: {e}"));
            assert_eq!(turn, baseline_turn, "chunk_size={chunk_size}");
            assert_eq!(events, baseline_events, "chunk_size={chunk_size}");
        }
    }

    #[test]
    fn truncate_backs_off_char_boundary() {
        // "é" is two bytes (0xC3 0xA9). Cutting at 1 would panic without backoff.
        let s = "héllo";
        // max=2 lands inside 'é' (bytes: h=1, é=2..3).
        // "h" is byte 0; "é" is bytes 1..2 (0-indexed: h at 0, é at 1-2).
        assert_eq!(s.as_bytes()[0], b'h');
        // Cut at 2: inside é → back off to 1 → "h".
        assert_eq!(truncate(s, 2), "h");
        // Cut at 3: on boundary after é → "hé".
        assert_eq!(truncate(s, 3), "hé");
        // Cut past end.
        assert_eq!(truncate(s, 100), "héllo");
    }

    #[test]
    fn arguments_with_small_mistakes_are_read() {
        use serde_json::json;
        let expected = json!({ "args": ["write", "a \"b\"\n\tc"] });
        for raw in [
            r#"{"args":["write","a \"b\"\n\tc"]}"#.to_string(),
            "{\n\"args\":[\"write\",\"a \\\"b\\\"\n\tc\"]}".to_string(),
            json!(expected.to_string()).to_string(),
        ] {
            assert_eq!(parse_arguments(&raw), expected, "{raw}");
        }
        let cut = r#"{"args":["web","https://www.ndr.de/a"#;
        assert_eq!(parse_arguments(cut), json!(cut));
    }

    #[test]
    fn map_stop_reasons() {
        assert_eq!(map_stop_reason("end_turn"), StopReason::EndTurn);
        assert_eq!(map_stop_reason("tool_use"), StopReason::ToolUse);
        assert_eq!(map_stop_reason("max_tokens"), StopReason::MaxTokens);
        assert_eq!(
            map_stop_reason("refusal"),
            StopReason::Other("refusal".to_string())
        );
    }

    #[test]
    fn invalid_utf8_complete_line_is_stream_error() {
        // Build a complete line with invalid UTF-8 bytes.
        let mut body = Vec::new();
        body.extend_from_slice(b"event: message_start\n");
        body.extend_from_slice(b"data: ");
        body.extend_from_slice(&[0xff, 0xff, 0xff]);
        body.extend_from_slice(b"\n\n");
        let err = consume_sse_for_test(&body, DEFAULT_STREAM_BYTE_CAP, DEFAULT_STREAM_EVENT_CAP)
            .expect_err("must fail");
        assert!(matches!(err, ClientError::Stream(_)), "got {err:?}");
        assert!(err.to_string().contains("utf-8") || err.to_string().contains("utf8"));
    }
}
