//! JSON-RPC over Streamable HTTP and over the stdio of a child process.
//!
//! A request is sent once. Nothing here sends one again: whether a lost
//! answer may be asked for again depends on the method, and only the caller
//! knows that.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Largest answer read from a server.
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(50);

/// Why a request has no result. The variants differ in what is known about
/// the server's side, because that decides whether a call may be repeated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The server did not get the request, or refused it before acting on it.
    NotRun(String),
    /// The credentials were missing or refused.
    Credentials(String),
    /// The HTTP session ended; the request was refused for that reason.
    SessionEnded,
    /// The request went out and no answer came back.
    Unknown(String),
    /// The server answered with a JSON-RPC error.
    Rpc { code: i64, message: String },
}

pub struct Limits<'a> {
    pub deadline: Instant,
    pub cancel: &'a AtomicBool,
}

impl Limits<'_> {
    fn stopped(&self) -> Option<&'static str> {
        if self.cancel.load(Ordering::Relaxed) {
            Some("the run was cancelled")
        } else if Instant::now() >= self.deadline {
            Some("the time limit was reached")
        } else {
            None
        }
    }
}

pub enum Link {
    Http(Box<HttpLink>),
    Stdio(StdioLink),
}

impl Link {
    pub fn request(
        &mut self,
        method: &str,
        params: Value,
        limits: &Limits<'_>,
    ) -> Result<Value, Failure> {
        match self {
            Self::Http(link) => link.request(method, params, limits),
            Self::Stdio(link) => link.request(method, params, limits),
        }
    }

    pub fn notify(&mut self, method: &str, limits: &Limits<'_>) -> Result<(), Failure> {
        let message = json!({"jsonrpc": "2.0", "method": method});
        match self {
            Self::Http(link) => link.post_only(&message, limits),
            Self::Stdio(link) => link.send(&message),
        }
    }

    pub fn set_protocol_version(&mut self, version: &str) {
        if let Self::Http(link) = self {
            link.protocol_version = Some(version.to_owned());
        }
    }
}

/// The answer to a request the server sends to us.
fn answer_server_request(message: &Value) -> Option<Value> {
    let id = message.get("id")?;
    let method = message.get("method")?.as_str()?;
    Some(if method == "ping" {
        json!({"jsonrpc": "2.0", "id": id, "result": {}})
    } else {
        json!({"jsonrpc": "2.0", "id": id, "error": {
            "code": -32601, "message": "greppy offers no client features"}})
    })
}

/// The result inside `message` when it answers request `id`.
fn take_answer(message: &mut Value, id: u64) -> Option<Result<Value, Failure>> {
    if message.get("method").is_some() || message.get("id").and_then(Value::as_u64) != Some(id) {
        return None;
    }
    if let Some(error) = message.get("error") {
        return Some(Err(Failure::Rpc {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("no message")
                .to_owned(),
        }));
    }
    Some(Ok(message
        .get_mut("result")
        .map(Value::take)
        .unwrap_or(Value::Null)))
}

pub struct HttpLink {
    runtime: tokio::runtime::Runtime,
    client: reqwest::Client,
    url: reqwest::Url,
    headers: reqwest::header::HeaderMap,
    session: Option<String>,
    protocol_version: Option<String>,
    next_id: u64,
}

impl HttpLink {
    pub fn new(url: &str, headers: &BTreeMap<String, String>) -> Result<Self, String> {
        let mut map = reqwest::header::HeaderMap::new();
        for (name, value) in headers {
            let header = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| format!("invalid header name {name:?}"))?;
            let mut value = reqwest::header::HeaderValue::from_str(value)
                .map_err(|_| format!("the value of header {name} has characters HTTP forbids"))?;
            value.set_sensitive(true);
            map.insert(header, value);
        }
        Ok(Self {
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("cannot start the HTTP runtime: {error}"))?,
            client: reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                // A request on a kept connection can be sent twice when the
                // server closes it at that moment. A call may cost money, so
                // every request gets its own connection.
                .pool_max_idle_per_host(0)
                // A redirect would carry the call and the credentials to an
                // address nobody configured.
                .redirect(reqwest::redirect::Policy::none())
                .user_agent(concat!("greppy/", env!("CARGO_PKG_VERSION")))
                .build()
                .map_err(|error| format!("cannot build the HTTP client: {error}"))?,
            url: reqwest::Url::parse(url).map_err(|error| format!("invalid url: {error}"))?,
            headers: map,
            session: None,
            protocol_version: None,
            next_id: 0,
        })
    }

    fn post(&self, message: &Value) -> reqwest::RequestBuilder {
        let mut request = self
            .client
            .post(self.url.clone())
            .headers(self.headers.clone())
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(message.to_string());
        if let Some(session) = &self.session {
            request = request.header("mcp-session-id", session);
        }
        if let Some(version) = &self.protocol_version {
            request = request.header("mcp-protocol-version", version);
        }
        request
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        limits: &Limits<'_>,
    ) -> Result<Value, Failure> {
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let mut hops = 0;
        loop {
            let exchange = self.runtime.block_on(async {
                tokio::select! {
                    done = self.exchange(&message, id) => done,
                    reason = stopped(limits) => Err(Failure::Unknown(reason.to_owned())),
                }
            });
            match exchange {
                Ok(Exchange::Answer { session, result }) => {
                    if session.is_some() {
                        self.session = session;
                    }
                    return result;
                }
                // `/mcp` and `/mcp/` are the usual pair. Opening a session is
                // free of effects, so it may follow within the same origin.
                Ok(Exchange::Redirect(target)) => {
                    let next = self.url.join(&target).ok();
                    match next {
                        Some(next)
                            if method == "initialize"
                                && hops < 3
                                && next.origin() == self.url.origin() =>
                        {
                            hops += 1;
                            self.url = next;
                        }
                        _ => {
                            return Err(Failure::NotRun(
                                "the server redirects to another address; configure the final URL"
                                    .to_owned(),
                            ))
                        }
                    }
                }
                Err(failure) => return Err(failure),
            }
        }
    }

    async fn exchange(&self, message: &Value, id: u64) -> Result<Exchange, Failure> {
        let mut response = self.post(message).send().await.map_err(send_failure)?;
        let status = response.status();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        if status.is_redirection() {
            return Ok(Exchange::Redirect(header("location").unwrap_or_default()));
        }
        let session = header("mcp-session-id");
        let retry_after = header("retry-after");
        let is_stream =
            header("content-type").is_some_and(|kind| kind.starts_with("text/event-stream"));
        if !status.is_success() {
            let body = read_text(&mut response, 4096).await;
            // Some servers put a JSON-RPC error into an HTTP error.
            let detail = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|body| {
                    let error = body.get("error")?;
                    error
                        .get("message")
                        .or_else(|| body.get("error_description"))
                        .unwrap_or(error)
                        .as_str()
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            let detail = if detail.is_empty() {
                String::new()
            } else {
                format!(": {}", detail.chars().take(300).collect::<String>())
            };
            return Err(match status.as_u16() {
                401 | 403 => Failure::Credentials(format!("HTTP {status}{detail}")),
                404 if self.session.is_some() => Failure::SessionEnded,
                404 | 405 => Failure::NotRun(format!(
                    "HTTP {status}: no Streamable HTTP MCP server at this URL{detail}"
                )),
                429 => Failure::NotRun(format!(
                    "HTTP {status}: the server asks to wait{}{detail}",
                    retry_after.map_or(String::new(), |wait| format!(" {wait} s"))
                )),
                400..=499 => Failure::NotRun(format!("HTTP {status}{detail}")),
                _ => Failure::Unknown(format!("HTTP {status}{detail}")),
            });
        }
        let lost = |error: reqwest::Error| {
            Failure::Unknown(format!("the answer broke off: {}", without_url(error)))
        };
        if !is_stream {
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(lost)? {
                bytes.extend_from_slice(&chunk);
                if bytes.len() > MAX_RESPONSE_BYTES {
                    return Err(too_large());
                }
            }
            let mut answer: Value = serde_json::from_slice(&bytes)
                .map_err(|_| Failure::Unknown("the answer is not JSON".to_owned()))?;
            let result = take_answer(&mut answer, id).unwrap_or_else(|| {
                Err(Failure::Unknown(
                    "the answer does not belong to the request".to_owned(),
                ))
            });
            return Ok(Exchange::Answer { session, result });
        }
        let mut events = EventBuffer::default();
        let mut total = 0;
        while let Some(chunk) = response.chunk().await.map_err(lost)? {
            total += chunk.len();
            if total > MAX_RESPONSE_BYTES {
                return Err(too_large());
            }
            for data in events.push(&chunk) {
                let Ok(mut message) = serde_json::from_slice::<Value>(&data) else {
                    continue;
                };
                if let Some(result) = take_answer(&mut message, id) {
                    return Ok(Exchange::Answer { session, result });
                }
                if let Some(answer) = answer_server_request(&message) {
                    let _ = self.post(&answer).send().await;
                }
            }
        }
        Err(Failure::Unknown(
            "the server closed the connection without an answer".to_owned(),
        ))
    }

    fn post_only(&mut self, message: &Value, limits: &Limits<'_>) -> Result<(), Failure> {
        self.runtime.block_on(async {
            tokio::select! {
                sent = self.post(message).send() => sent.map(|_| ()).map_err(send_failure),
                reason = stopped(limits) => Err(Failure::Unknown(reason.to_owned())),
            }
        })
    }
}

impl Drop for HttpLink {
    /// Tell a server that keeps sessions that this one is over.
    fn drop(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        let request = self
            .client
            .delete(self.url.clone())
            .headers(self.headers.clone())
            .header("mcp-session-id", session)
            .timeout(Duration::from_secs(1));
        // The timer of a request must be created inside the runtime.
        let _ = self.runtime.block_on(async { request.send().await });
    }
}

enum Exchange {
    Answer {
        session: Option<String>,
        result: Result<Value, Failure>,
    },
    Redirect(String),
}

fn too_large() -> Failure {
    Failure::Unknown(format!(
        "the answer is larger than {} MiB",
        MAX_RESPONSE_BYTES / 1024 / 1024
    ))
}

async fn stopped(limits: &Limits<'_>) -> &'static str {
    loop {
        if let Some(reason) = limits.stopped() {
            return reason;
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn read_text(response: &mut reqwest::Response, limit: usize) -> String {
    let mut bytes = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        bytes.extend_from_slice(&chunk);
        if bytes.len() >= limit {
            break;
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The URL can carry a key in its query, so it is left out of every message.
fn without_url(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut text = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        text = cause.to_string();
        source = cause.source();
    }
    text
}

fn send_failure(error: reqwest::Error) -> Failure {
    if error.is_connect() || error.is_builder() {
        Failure::NotRun(format!("cannot connect: {}", without_url(error)))
    } else {
        Failure::Unknown(format!("the connection broke: {}", without_url(error)))
    }
}

/// Splits an event stream into the data of its events.
#[derive(Default)]
struct EventBuffer {
    line: Vec<u8>,
    data: Vec<u8>,
    after_cr: bool,
}

impl EventBuffer {
    fn push(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        let mut done = Vec::new();
        for &byte in chunk {
            if byte == b'\n' && std::mem::take(&mut self.after_cr) {
                continue;
            }
            self.after_cr = byte == b'\r';
            if byte != b'\n' && byte != b'\r' {
                self.line.push(byte);
                continue;
            }
            let line = std::mem::take(&mut self.line);
            if line.is_empty() {
                if !self.data.is_empty() {
                    done.push(std::mem::take(&mut self.data));
                }
            } else if let Some(data) = line.strip_prefix(b"data:") {
                if !self.data.is_empty() {
                    self.data.push(b'\n');
                }
                self.data
                    .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
            }
        }
        done
    }
}

pub struct StdioLink {
    child: Child,
    stdin: Option<ChildStdin>,
    messages: Receiver<Value>,
    stderr: Arc<Mutex<Vec<u8>>>,
    next_id: u64,
}

impl StdioLink {
    pub fn new(
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        remove_env: &[String],
        root: &Path,
    ) -> Result<Self, String> {
        let mut process = Command::new(command);
        process
            .args(args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in remove_env {
            process.env_remove(name);
        }
        process.envs(env);
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut process, 0);
        let mut child = process
            .spawn()
            .map_err(|error| format!("cannot start {command:?}: {error}"))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or("the server has no stdout")?;
        let mut errors = child.stderr.take().ok_or("the server has no stderr")?;
        let (sender, messages) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = Vec::new();
                let limit = MAX_RESPONSE_BYTES as u64 + 1;
                match reader.by_ref().take(limit).read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(read) if read > MAX_RESPONSE_BYTES => break,
                    Ok(_) => {}
                }
                // Some servers print a banner to stdout; it is not a message.
                if let Ok(message) = serde_json::from_slice::<Value>(&line) {
                    if sender.send(message).is_err() {
                        break;
                    }
                }
            }
        });
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let tail = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut chunk = [0u8; 1024];
            while let Ok(read) = errors.read(&mut chunk) {
                if read == 0 {
                    break;
                }
                let mut tail = tail.lock().unwrap_or_else(|error| error.into_inner());
                tail.extend_from_slice(&chunk[..read]);
                let excess = tail.len().saturating_sub(600);
                tail.drain(..excess);
            }
        });
        Ok(Self {
            child,
            stdin,
            messages,
            stderr,
            next_id: 0,
        })
    }

    fn send(&mut self, message: &Value) -> Result<(), Failure> {
        let line = format!("{message}\n");
        let written = match self.stdin.as_mut() {
            Some(stdin) => stdin
                .write_all(line.as_bytes())
                .and_then(|()| stdin.flush()),
            None => Err(std::io::ErrorKind::BrokenPipe.into()),
        };
        // An incomplete line is not a message, so the server cannot act on it.
        written.map_err(|_| Failure::NotRun(self.exit_reason()))
    }

    fn exit_reason(&mut self) -> String {
        // The process can need a moment to be reaped after its pipe closed.
        let mut status = None;
        for _ in 0..10 {
            status = self.child.try_wait().ok().flatten();
            if status.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // What it printed last explains the end, so the reader may finish. It
        // drops its share then; a grandchild can keep the pipe open longer.
        for _ in 0..50 {
            if status.is_none() || Arc::strong_count(&self.stderr) == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let tail = self
            .stderr
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let tail = String::from_utf8_lossy(&tail);
        let ended = status.map_or("the server closed its output".to_owned(), |status| {
            format!("the server process ended ({status})")
        });
        match tail.trim() {
            "" => ended,
            tail => format!("{ended}; it printed: {tail}"),
        }
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        limits: &Limits<'_>,
    ) -> Result<Value, Failure> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        loop {
            match self.messages.recv_timeout(POLL) {
                Ok(mut message) => {
                    if let Some(result) = take_answer(&mut message, id) {
                        return result;
                    }
                    if let Some(answer) = answer_server_request(&message) {
                        let _ = self.send(&answer);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(reason) = limits.stopped() {
                        return Err(Failure::Unknown(reason.to_owned()));
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Failure::Unknown(self.exit_reason()))
                }
            }
        }
    }
}

impl Drop for StdioLink {
    /// Closing stdin asks the server to end. What is left is killed.
    fn drop(&mut self) {
        drop(self.stdin.take());
        for _ in 0..20 {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        crate::greppy_env::kill_child_tree(&mut self.child);
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_survive_any_chunk_boundary() {
        let stream = b": hello\r\nevent: message\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\ndata: 2\n\n";
        for size in 1..stream.len() {
            let mut buffer = EventBuffer::default();
            let events: Vec<_> = stream.chunks(size).flat_map(|c| buffer.push(c)).collect();
            assert_eq!(events, [b"{\"a\":\n1}".to_vec(), b"2".to_vec()], "{size}");
        }
    }
}
