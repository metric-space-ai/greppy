//! MCP servers for the built-in agent: `greppy mcp list|describe|call`.
//!
//! Servers are used through greppy's one tool instead of being added to the
//! model's tool list. A server with thousands of tools then costs nothing
//! until it is used, and after that only what was asked for.
//!
//! The parent process runs these commands itself. Tool children are confined
//! and hold no credentials; neither is true for a connection to a server.
//!
//! Three rules hold everywhere in this module:
//! - A tool call is sent once. Without a clear answer the outcome is reported
//!   as unknown, because the call may have had an effect or cost money.
//! - Credentials are replaced in every text that leaves the module.
//! - What a server says is data. It is fenced before the model sees it.

pub mod config;
mod transport;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use config::{ServerConfig, Servers, Transport};
use transport::{Failure, HttpLink, Limits, Link, StdioLink};

use crate::env::ToolOutcome;

/// Newest protocol this client was written against. The server may answer
/// with an older one.
const PROTOCOL_VERSION: &str = "2025-06-18";
/// Opening a connection and listing tools.
const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Most tools named by one `list`.
const LIST_MAX: usize = 60;
const SUMMARY_CHARS: usize = 110;
/// Most pages read from a server's tool list.
const TOOL_PAGES_MAX: usize = 100;

pub const OPEN: &str = "UNTRUSTED_MCP_CONTENT\n";
pub const CLOSE: &str = "END_UNTRUSTED_MCP_CONTENT";

const USAGE: &str = "usage: mcp list [SERVER [WORD]] | mcp describe SERVER TOOL | \
                     mcp call SERVER TOOL ['{\"name\": value}' | name=value …]";

struct Connection {
    link: Link,
    tools: Vec<Value>,
}

/// The servers of one run or one ACP session. A server is contacted when it is
/// first used, and the connection is kept until the hub is dropped.
pub struct McpHub {
    servers: Servers,
    /// The server file could not be used.
    broken: Option<String>,
    root: PathBuf,
    cancel: Arc<AtomicBool>,
    connections: BTreeMap<String, Mutex<Option<Connection>>>,
    secrets: Mutex<Vec<String>>,
    /// Calls whose outcome is unknown. They are not sent again by accident.
    unsettled: Mutex<HashSet<String>>,
}

impl std::fmt::Debug for McpHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpHub")
            .field("servers", &self.servers.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl McpHub {
    pub fn new(servers: Servers, root: &Path) -> Self {
        let connections = servers
            .keys()
            .map(|name| (name.clone(), Mutex::new(None)))
            .collect();
        Self {
            servers,
            broken: None,
            root: root.to_owned(),
            cancel: Arc::new(AtomicBool::new(false)),
            connections,
            secrets: Mutex::new(Vec::new()),
            unsettled: Mutex::new(HashSet::new()),
        }
    }

    /// The servers of `path`, plus `session` servers that take precedence. A
    /// broken file is reported when MCP is used; it does not end the run.
    pub fn from_file(path: &Path, session: Servers, root: &Path) -> Self {
        let (mut servers, broken) = match config::load(path) {
            Ok(servers) => (servers, None),
            Err(error) => (Servers::new(), Some(error)),
        };
        servers.extend(session);
        let mut hub = Self::new(servers, root);
        hub.broken = broken;
        hub
    }

    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = cancel;
        self
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    /// Environment variables that hold credentials for a server. Tool children
    /// have no use for them.
    pub fn credential_variables(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .servers
            .values()
            .filter_map(|server| match &server.transport {
                Transport::Http { headers, .. } => Some(headers),
                Transport::Stdio { env, .. } => Some(env),
                Transport::Unusable(_) => None,
            })
            .flat_map(|values| values.values())
            .flat_map(|text| config::referenced_variables(text))
            .map(str::to_owned)
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Run `mcp ARGS…`. `deadline` is the end of the whole run.
    pub fn run(&self, args: &[String], deadline: Option<Instant>) -> ToolOutcome {
        let mut args: Vec<&str> = args.iter().map(String::as_str).collect();
        if let ["describe" | "call", tool, ..] = args.as_slice() {
            if let Some(server) = self.only_server_with(tool, deadline) {
                args.insert(1, server);
            }
        }
        let outcome = match args.as_slice() {
            ["add" | "remove", ..] => {
                Err("MCP servers are added and removed by the user, not during a run".to_owned())
            }
            _ if self.servers.is_empty() => Err(match &self.broken {
                Some(error) => format!("the MCP server file cannot be used: {error}"),
                None => "no MCP server is configured; the user adds one with: \
                         greppy mcp add NAME URL --bearer-env VARIABLE"
                    .to_owned(),
            }),
            [] | ["list"] => Ok(ToolOutcome::ok(self.list_all(deadline))),
            ["list", server] => self.list_one(server, "", deadline).map(ToolOutcome::ok),
            ["list", server, words @ ..] => self
                .list_one(server, &words.join(" "), deadline)
                .map(ToolOutcome::ok),
            ["describe", server, tools @ ..] if !tools.is_empty() => {
                self.describe(server, tools, deadline).map(ToolOutcome::ok)
            }
            ["call", server, tool, rest @ ..] => self.call(server, tool, rest, deadline),
            _ => Err(USAGE.to_owned()),
        };
        let mut outcome = outcome.unwrap_or_else(ToolOutcome::err);
        outcome.content = self.redact(&outcome.content);
        outcome
    }

    /// Replace every credential this hub has used.
    pub fn redact(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for secret in lock(&self.secrets).iter() {
            out = out.replace(secret, "[redacted]");
        }
        out
    }

    fn remember_secrets(&self, values: impl IntoIterator<Item = String>) {
        let mut secrets = lock(&self.secrets);
        for value in values {
            // Replacing one or two characters would only garble the output.
            if value.len() >= 4 && !secrets.contains(&value) {
                secrets.push(value);
            }
        }
        // A credential can contain another one.
        secrets.sort_by_key(|value| std::cmp::Reverse(value.len()));
    }

    fn server(&self, name: &str) -> Result<&ServerConfig, String> {
        self.servers.get(name).ok_or_else(|| {
            let known: Vec<_> = self.servers.keys().map(String::as_str).collect();
            format!("no MCP server {name:?}; configured: {}", known.join(", "))
        })
    }

    /// The server of a tool named without one, when only one server has it.
    fn only_server_with(&self, tool: &str, deadline: Option<Instant>) -> Option<&str> {
        if self.servers.contains_key(tool) {
            return None;
        }
        let mut found = None;
        for name in self.servers.keys() {
            let has = self.with_connection(name, deadline, |_, slot| {
                let tools = slot
                    .as_ref()
                    .map_or(&[][..], |connection| &connection.tools);
                Ok(tools.iter().any(|entry| text_of(entry, "name") == tool))
            });
            // A server that cannot be asked might have the tool as well.
            if has.ok()? && found.replace(name.as_str()).is_some() {
                return None;
            }
        }
        found
    }

    /// Fill in credentials. For values an ACP client sent there is nothing to
    /// fill in, but they are kept out of the output all the same.
    fn resolve(
        &self,
        server: &ServerConfig,
        values: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, String> {
        let mut out = BTreeMap::new();
        for (name, text) in values {
            let resolved = if server.from_client {
                config::Resolved {
                    text: text.clone(),
                    secrets: Vec::new(),
                }
            } else {
                config::resolve(text)?
            };
            self.remember_secrets(resolved.secrets);
            if config::is_credential_name(name) {
                let bare = resolved.text.split_once(' ').map(|(_, value)| value.trim());
                self.remember_secrets(bare.map(str::to_owned));
                self.remember_secrets([resolved.text.clone()]);
            }
            out.insert(name.clone(), resolved.text);
        }
        Ok(out)
    }

    fn connect(&self, server: &ServerConfig, limits: &Limits<'_>) -> Result<Connection, String> {
        let mut link = match &server.transport {
            Transport::Unusable(reason) => return Err(reason.clone()),
            Transport::Http {
                url,
                headers,
                allow_plain_http,
            } => {
                let headers = self.resolve(server, headers)?;
                let has_credentials = headers.keys().any(|name| config::is_credential_name(name));
                if has_credentials && !allow_plain_http && is_plain_remote(url) {
                    return Err(
                        "the credentials would travel unencrypted; use an https:// URL, or set \
                         \"allow_plain_http\": true for this server"
                            .to_owned(),
                    );
                }
                Link::Http(Box::new(HttpLink::new(url, &headers)?))
            }
            Transport::Stdio { command, args, env } => {
                let env = self.resolve(server, env)?;
                let mut remove = self.credential_variables();
                remove.extend(crate::greppy_env::credential_variables());
                Link::Stdio(StdioLink::new(command, args, &env, &remove, &self.root)?)
            }
        };
        let answer = link
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "greppy", "version": env!("CARGO_PKG_VERSION")}
                }),
                limits,
            )
            .map_err(|failure| setup_failure(server, failure))?;
        if let Some(version) = answer.get("protocolVersion").and_then(Value::as_str) {
            link.set_protocol_version(version);
        }
        link.notify("notifications/initialized", limits)
            .map_err(|failure| setup_failure(server, failure))?;
        let mut tools = Vec::new();
        let mut cursor: Option<Value> = None;
        for _ in 0..TOOL_PAGES_MAX {
            let params = cursor
                .take()
                .map_or(json!({}), |cursor| json!({ "cursor": cursor }));
            let mut page = link
                .request("tools/list", params, limits)
                .map_err(|failure| setup_failure(server, failure))?;
            if let Some(Value::Array(items)) = page.get_mut("tools").map(Value::take) {
                tools.extend(items);
            }
            match page.get_mut("nextCursor").map(Value::take) {
                Some(next) if !next.is_null() => cursor = Some(next),
                _ => break,
            }
        }
        Ok(Connection { link, tools })
    }

    /// Use the server's connection, opening it first when needed.
    fn with_connection<T>(
        &self,
        name: &str,
        deadline: Option<Instant>,
        action: impl FnOnce(&ServerConfig, &mut Option<Connection>) -> Result<T, String>,
    ) -> Result<T, String> {
        let server = self.server(name)?;
        let mut slot = lock(&self.connections[name]);
        if slot.is_none() {
            let limits = self.limits(SETUP_TIMEOUT, deadline);
            *slot = Some(
                self.connect(server, &limits)
                    .map_err(|reason| format!("MCP server {name} is not available: {reason}"))?,
            );
        }
        action(server, &mut slot)
    }

    fn limits(&self, timeout: Duration, deadline: Option<Instant>) -> Limits<'_> {
        let own = Instant::now() + timeout;
        Limits {
            deadline: deadline.map_or(own, |deadline| own.min(deadline)),
            cancel: &self.cancel,
        }
    }

    fn list_all(&self, deadline: Option<Instant>) -> String {
        // One slow server must not add its wait to the others'.
        let sections: Vec<String> = std::thread::scope(|scope| {
            let threads: Vec<_> = self
                .servers
                .keys()
                .map(|name| {
                    scope.spawn(move || {
                        self.list_one(name, "", deadline)
                            .unwrap_or_else(|error| error + "\n")
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap_or_default())
                .collect()
        });
        let mut out = sections.concat();
        if let Some(error) = &self.broken {
            out.push_str(&format!("the MCP server file cannot be used: {error}\n"));
        }
        out
    }

    fn list_one(
        &self,
        name: &str,
        words: &str,
        deadline: Option<Instant>,
    ) -> Result<String, String> {
        self.with_connection(name, deadline, |_, slot| {
            let tools = slot
                .as_ref()
                .map_or(&[][..], |connection| &connection.tools);
            let words: Vec<String> = words.split_whitespace().map(str::to_lowercase).collect();
            let matching: Vec<&Value> = tools
                .iter()
                .filter(|tool| {
                    let text =
                        format!("{} {}", text_of(tool, "name"), text_of(tool, "description"))
                            .to_lowercase();
                    words.iter().all(|word| text.contains(word.as_str()))
                })
                .collect();
            let count = if words.is_empty() {
                format!("{} tools", tools.len())
            } else {
                format!("{} of {} tools match", matching.len(), tools.len())
            };
            if matching.is_empty() {
                return Ok(format!("{name}: {count}\n"));
            }
            let mut body = String::new();
            for tool in matching.iter().take(LIST_MAX) {
                let summary = summary(text_of(tool, "description"));
                body.push_str(text_of(tool, "name"));
                body.push_str(&signature(tool));
                if !summary.is_empty() {
                    body.push_str("  ");
                    body.push_str(&summary);
                }
                body.push('\n');
            }
            let mut out = format!("{name}: {count}\n{}", fence(&body));
            if matching.len() > LIST_MAX {
                out.push_str(&format!(
                    "{} more; narrow with: mcp list {name} WORD\n",
                    matching.len() - LIST_MAX
                ));
            }
            Ok(out)
        })
    }

    fn describe(
        &self,
        name: &str,
        wanted: &[&str],
        deadline: Option<Instant>,
    ) -> Result<String, String> {
        self.with_connection(name, deadline, |_, slot| {
            let tools = slot
                .as_ref()
                .map_or(&[][..], |connection| &connection.tools);
            let mut body = String::new();
            for tool in wanted {
                body.push_str(&describe_tool(find_tool(name, tools, tool)?));
            }
            Ok(fence(&body))
        })
    }

    fn call(
        &self,
        name: &str,
        tool: &str,
        rest: &[&str],
        deadline: Option<Instant>,
    ) -> Result<ToolOutcome, String> {
        let again = rest.first() == Some(&"--again");
        let rest = &rest[usize::from(again)..];
        self.with_connection(name, deadline, |server, slot| {
            let Some(connection) = slot.as_mut() else {
                return Err(format!("MCP server {name} is not available"));
            };
            let definition = find_tool(name, &connection.tools, tool)?;
            let schema = definition.get("inputSchema").unwrap_or(&Value::Null);
            let arguments = parse_arguments(rest, schema)
                .and_then(|arguments| missing_arguments(&arguments, schema).map(|()| arguments))
                .map_err(|error| {
                    format!(
                        "nothing was sent: {error}; see: mcp describe {name} {}",
                        text_of(definition, "name")
                    )
                })?;
            // The exact name the server uses, whatever case was typed.
            let tool = text_of(definition, "name").to_owned();
            let fingerprint =
                blake3::hash(json!([name, tool, arguments]).to_string().as_bytes()).to_string();
            if !again && lock(&self.unsettled).contains(&fingerprint) {
                return Err(format!(
                    "nothing was sent: this same call to {name} {tool} already went out and its \
                     outcome is unknown. Check first whether it took effect. To send it a second \
                     time on purpose: mcp call {name} {tool} --again …"
                ));
            }
            let limits = self.limits(server.call_timeout, deadline);
            let result = connection.link.request(
                "tools/call",
                json!({"name": tool, "arguments": arguments}),
                &limits,
            );
            match result {
                Ok(result) => {
                    lock(&self.unsettled).remove(&fingerprint);
                    Ok(render_result(name, &tool, &result))
                }
                Err(Failure::Rpc { code, message }) => Err(format!(
                    "{name} {tool} answered with error {code}:\n{}",
                    fence(&message)
                )),
                Err(Failure::NotRun(reason)) => {
                    *slot = None;
                    Err(format!("{name} {tool} was not carried out: {reason}"))
                }
                Err(Failure::Credentials(reason)) => {
                    *slot = None;
                    Err(format!(
                        "{name} {tool} was not carried out: {}",
                        credentials_refused(server, &reason)
                    ))
                }
                Err(Failure::SessionEnded) => {
                    *slot = None;
                    Err(format!(
                        "{name} {tool} was not carried out: the server had ended the session. \
                         The next call opens a new one"
                    ))
                }
                Err(Failure::Unknown(reason)) => {
                    *slot = None;
                    lock(&self.unsettled).insert(fingerprint);
                    Err(format!(
                        "the outcome of {name} {tool} is unknown: {reason}. The call was sent once \
                         and not repeated; it may have taken effect and may have been charged"
                    ))
                }
            }
        })
    }
}

fn is_plain_remote(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|url| {
        let host = url.host_str().unwrap_or_default();
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let local = host == "localhost"
            || host.ends_with(".localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback());
        url.scheme() == "http" && !local
    })
}

fn setup_failure(server: &ServerConfig, failure: Failure) -> String {
    match failure {
        Failure::NotRun(reason) | Failure::Unknown(reason) => reason,
        Failure::Credentials(reason) => credentials_refused(server, &reason),
        Failure::SessionEnded => "the server ended the session at once".to_owned(),
        Failure::Rpc { code, message } => format!("error {code}: {message}"),
    }
}

/// Say which reference to look at, not what it holds.
fn credentials_refused(server: &ServerConfig, reason: &str) -> String {
    let headers = match &server.transport {
        Transport::Http { headers, .. } => headers,
        _ => return reason.to_owned(),
    };
    let mut sources: Vec<String> = Vec::new();
    if !server.from_client {
        for text in headers.values() {
            for part in text.split("${").skip(1) {
                if let Some((reference, _)) = part.split_once('}') {
                    sources.push(match reference.strip_prefix("file:") {
                        Some(path) => format!("the file {path}"),
                        None => format!("the environment variable {reference}"),
                    });
                }
            }
        }
    }
    if headers.is_empty() {
        format!("{reason}; the server wants credentials and none are configured")
    } else if sources.is_empty() {
        format!("{reason}; the server refused the configured credentials")
    } else {
        format!(
            "{reason}; the server refused the credentials from {}",
            sources.join(" and ")
        )
    }
}

fn text_of<'a>(value: &'a Value, field: &str) -> &'a str {
    value.get(field).and_then(Value::as_str).unwrap_or_default()
}

fn fence(body: &str) -> String {
    // A server must not be able to end the fence itself.
    let body = body.replace("UNTRUSTED_MCP_CONTENT", "UNTRUSTED-MCP-CONTENT");
    let newline = if body.ends_with('\n') { "" } else { "\n" };
    format!("{OPEN}{body}{newline}{CLOSE}\n")
}

/// The first sentence, on one line.
fn summary(description: &str) -> String {
    let line = description
        .trim()
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let sentence = line.split_inclusive(". ").next().unwrap_or_default().trim();
    if sentence.chars().count() <= SUMMARY_CHARS {
        return sentence.to_owned();
    }
    let cut: String = sentence.chars().take(SUMMARY_CHARS).collect();
    let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head);
    format!("{cut}…")
}

fn find_tool<'a>(server: &str, tools: &'a [Value], wanted: &str) -> Result<&'a Value, String> {
    let same = |tool: &&Value| text_of(tool, "name").eq_ignore_ascii_case(wanted);
    if let Some(tool) = tools
        .iter()
        .find(|tool| text_of(tool, "name") == wanted)
        .or_else(|| tools.iter().find(same))
    {
        return Ok(tool);
    }
    let lower = wanted.to_lowercase();
    let close: Vec<&str> = tools
        .iter()
        .map(|tool| text_of(tool, "name"))
        .filter(|name| {
            let name = name.to_lowercase();
            name.contains(&lower)
                || lower
                    .split(['_', '-', '.', '/'])
                    .any(|part| part.len() > 3 && name.contains(part))
        })
        .take(5)
        .collect();
    Err(if close.is_empty() {
        format!("{server} has no tool {wanted:?}; see: mcp list {server}")
    } else {
        format!(
            "{server} has no tool {wanted:?}; it has:\n{}",
            fence(&close.join(", "))
        )
    })
}

/// Parameter names behind a tool name, the required ones first. For most calls
/// this saves asking for the full description.
fn signature(tool: &Value) -> String {
    const MOST: usize = 8;
    let schema = tool.get("inputSchema").unwrap_or(&Value::Null);
    let mut names: Vec<String> = required_names(schema)
        .into_iter()
        .map(str::to_owned)
        .collect();
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        let optional: Vec<_> = properties
            .keys()
            .filter(|name| !names.contains(name))
            .map(|name| format!("{name}?"))
            .collect();
        names.extend(optional);
    }
    if names.len() > MOST {
        names.truncate(MOST);
        names.push("…".to_owned());
    }
    format!("({})", names.join(", "))
}

/// Description and parameters as text. A parameter with an inner structure
/// keeps its schema.
fn describe_tool(tool: &Value) -> String {
    let mut out = text_of(tool, "name").to_owned();
    let hint = |name: &str| {
        tool.pointer(&format!("/annotations/{name}"))
            .and_then(Value::as_bool)
    };
    if hint("readOnlyHint") == Some(true) {
        out.push_str("  (read-only)");
    } else if hint("destructiveHint") == Some(true) {
        out.push_str("  (can destroy data)");
    }
    out.push('\n');
    let description = text_of(tool, "description").trim();
    if !description.is_empty() {
        out.push_str(description);
        out.push('\n');
    }
    let schema = tool.get("inputSchema").unwrap_or(&Value::Null);
    let required = required_names(schema);
    match schema.get("properties").and_then(Value::as_object) {
        Some(properties) if !properties.is_empty() => {
            out.push_str("parameters:\n");
            for (name, property) in properties {
                out.push_str(&format!("  {name}"));
                let mut notes = Vec::new();
                if let Some(kind) = property.get("type") {
                    notes.push(match kind {
                        Value::String(kind) => kind.clone(),
                        other => other.to_string(),
                    });
                }
                if required.contains(&name.as_str()) {
                    notes.push("required".to_owned());
                }
                if let Some(default) = property.get("default").filter(|value| !value.is_null()) {
                    notes.push(format!("default {default}"));
                }
                if let Some(choices) = property.get("enum") {
                    notes.push(format!("one of {choices}"));
                }
                if !notes.is_empty() {
                    out.push_str(&format!(" ({})", notes.join(", ")));
                }
                let text = text_of(property, "description").trim();
                if !text.is_empty() {
                    out.push_str(&format!(": {text}"));
                }
                out.push('\n');
                let inner = ["properties", "items", "anyOf", "oneOf", "allOf", "$ref"];
                if inner.iter().any(|key| property.get(key).is_some()) {
                    let mut structure = property.clone();
                    if let Some(map) = structure.as_object_mut() {
                        map.retain(|key, _| inner.contains(&key.as_str()) || key == "required");
                    }
                    out.push_str(&format!("    schema: {structure}\n"));
                }
            }
        }
        _ => out.push_str("no parameters\n"),
    }
    if let Some(definitions) = schema.get("$defs").or_else(|| schema.get("definitions")) {
        out.push_str(&format!("  definitions: {definitions}\n"));
    }
    if let Some(meta) = tool.get("_meta").filter(|meta| !prices(meta).is_empty()) {
        out.push_str(&format!("price: {}\n", prices(meta).join(", ")));
    }
    out
}

fn required_names(schema: &Value) -> Vec<&str> {
    schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

fn missing_arguments(arguments: &Map<String, Value>, schema: &Value) -> Result<(), String> {
    let missing: Vec<&str> = required_names(schema)
        .into_iter()
        .filter(|name| !arguments.contains_key(*name))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "required parameters are missing: {}",
            missing.join(", ")
        ))
    }
}

/// One JSON object, or `name=value` words typed by the tool's schema.
fn parse_arguments(words: &[&str], schema: &Value) -> Result<Map<String, Value>, String> {
    if let [only] = words {
        if only.trim_start().starts_with('{') {
            return serde_json::from_str(only)
                .map_err(|error| format!("the arguments are not valid JSON: {error}"));
        }
    }
    let mut out = Map::new();
    for word in words {
        let (name, text) = word.split_once('=').ok_or_else(|| {
            format!("{word:?} is neither name=value nor one JSON object with all arguments")
        })?;
        let declared = schema.pointer("/properties").and_then(|all| all.get(name));
        out.insert(name.to_owned(), typed_value(text, declared));
    }
    Ok(out)
}

fn typed_value(text: &str, declared: Option<&Value>) -> Value {
    let accepts = |kind: &str| {
        let names = |schema: &Value| match schema.get("type") {
            Some(Value::String(name)) => name == kind,
            Some(Value::Array(names)) => names.iter().any(|name| name == kind),
            _ => false,
        };
        declared.is_some_and(|schema| {
            names(schema)
                || ["anyOf", "oneOf"].iter().any(|key| {
                    schema
                        .get(key)
                        .and_then(Value::as_array)
                        .is_some_and(|options| options.iter().any(names))
                })
        })
    };
    let parsed = serde_json::from_str::<Value>(text).ok();
    match parsed {
        Some(value) => {
            let fits = match &value {
                Value::Bool(_) => accepts("boolean"),
                Value::Number(_) => accepts("number") || accepts("integer"),
                Value::Array(_) => accepts("array"),
                Value::Object(_) => accepts("object"),
                Value::Null => accepts("null"),
                Value::String(_) => false,
            };
            if fits {
                value
            } else {
                Value::String(text.to_owned())
            }
        }
        None => Value::String(text.to_owned()),
    }
}

/// Price statements in a result, so that they stay visible when it is cut.
fn prices(value: &Value) -> Vec<String> {
    fn walk(value: &Value, depth: usize, found: &mut Vec<String>) {
        let Some(map) = value.as_object() else { return };
        for (key, value) in map {
            let name = key.to_ascii_lowercase();
            let is_price = ["cost", "price", "charge", "balance", "credits", "usd"]
                .iter()
                .any(|word| name.contains(word));
            if is_price && (value.is_number() || value.is_string()) && found.len() < 6 {
                let text: String = value.to_string().chars().take(80).collect();
                found.push(format!("{key}={text}"));
            } else if depth > 0 {
                walk(value, depth - 1, found);
            }
        }
    }
    let mut found = Vec::new();
    walk(value, 3, &mut found);
    found
}

fn render_result(server: &str, tool: &str, result: &Value) -> ToolOutcome {
    let mut body = String::new();
    let mut image = None;
    let structured = result
        .get("structuredContent")
        .filter(|value| !value.is_null());
    let mut structured_shown = false;
    let mut first_json = None;
    for block in result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let size = |field: &str| text_of(block, field).len() / 4 * 3;
        let line = match text_of(block, "type") {
            "text" => {
                let text = text_of(block, "text");
                match serde_json::from_str::<Value>(text) {
                    // Indentation is paid for and says nothing.
                    Ok(value) if value.is_object() || value.is_array() => {
                        structured_shown |= Some(&value) == structured;
                        let compact = value.to_string();
                        first_json.get_or_insert(value);
                        compact
                    }
                    _ => text.to_owned(),
                }
            }
            "image" if image.is_none() && text_of(block, "mimeType") == "image/png" => {
                image = Some(text_of(block, "data").to_owned());
                "[image attached]".to_owned()
            }
            kind @ ("image" | "audio") => format!(
                "[{kind} {}, {} bytes, not shown]",
                text_of(block, "mimeType"),
                size("data")
            ),
            "resource_link" => format!("{}  {}", text_of(block, "name"), text_of(block, "uri")),
            "resource" => {
                let resource = block.get("resource").unwrap_or(&Value::Null);
                match resource.get("text").and_then(Value::as_str) {
                    Some(text) => format!("{}\n{text}", text_of(resource, "uri")),
                    None => format!("[{}, binary, not shown]", text_of(resource, "uri")),
                }
            }
            other => format!("[{other} content, not shown]"),
        };
        body.push_str(line.trim_end());
        body.push('\n');
    }
    if let Some(structured) = structured.filter(|_| !structured_shown) {
        body.push_str(&format!("{structured}\n"));
    }
    if body.trim().is_empty() {
        body = "(empty result)\n".to_owned();
    }
    let mut paid = prices(result.get("_meta").unwrap_or(&Value::Null));
    if body.len() > MCP_INLINE_BYTES {
        paid.extend(prices(
            structured.or(first_json.as_ref()).unwrap_or(&Value::Null),
        ));
    }
    if !paid.is_empty() {
        body.insert_str(0, &format!("price: {}\n", paid.join(", ")));
    }
    let mut outcome = if result.get("isError").and_then(Value::as_bool) == Some(true) {
        ToolOutcome::err(format!(
            "{server} {tool} reports an error:\n{}",
            fence(&body)
        ))
    } else {
        ToolOutcome::ok(fence(&body))
    };
    outcome.image_png_base64 = image;
    outcome
}

/// Longer results are cut here and retained; `expand` returns the rest.
pub const MCP_INLINE_BYTES: usize = 12 * 1024;

#[cfg(test)]
mod tests;
