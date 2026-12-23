//! Which MCP servers exist and where their credentials come from.
//!
//! The file uses the format other agents use:
//! `{"mcpServers": {"NAME": {"url": …, "headers": {…}} | {"command": …, "args": […], "env": {…}}}}`.
//! Credentials are references, never text: `${NAME}` is an environment
//! variable and `${file:PATH}` is the content of a file. They are resolved
//! when a server is first used, so a missing one costs that server only.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Map, Value};

/// How long one tool may work before its answer is given up.
const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(300);

/// `Debug` is written by hand below: values can be credentials.
#[derive(Clone, PartialEq, Eq)]
pub enum Transport {
    Http {
        url: String,
        headers: BTreeMap<String, String>,
        /// Credentials may travel over unencrypted HTTP to another machine.
        allow_plain_http: bool,
    },
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    },
    /// Listed, but not usable. The text says why and what to do.
    Unusable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    pub transport: Transport,
    pub call_timeout: Duration,
    /// Values came from an ACP client, not from greppy's file: they are taken
    /// as they are and never written anywhere.
    pub from_client: bool,
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Http { .. } => "Http",
            Self::Stdio { .. } => "Stdio",
            Self::Unusable(_) => "Unusable",
        })
    }
}

pub type Servers = BTreeMap<String, ServerConfig>;

fn unusable(reason: impl Into<String>) -> ServerConfig {
    ServerConfig {
        transport: Transport::Unusable(reason.into()),
        call_timeout: DEFAULT_CALL_TIMEOUT,
        from_client: false,
    }
}

/// Read the server file. A missing file means no servers.
pub fn load(path: &Path) -> Result<Servers, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Servers::new()),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    parse(&text).map_err(|error| format!("{}: {error}", path.display()))
}

pub fn parse(text: &str) -> Result<Servers, String> {
    // The serde message names a position, never the content.
    let root: Value =
        serde_json::from_str(text).map_err(|error| format!("is not valid JSON: {error}"))?;
    let Some(servers) = root.get("mcpServers") else {
        return Err("has no \"mcpServers\" object".to_owned());
    };
    let Some(servers) = servers.as_object() else {
        return Err("\"mcpServers\" must be an object".to_owned());
    };
    Ok(servers
        .iter()
        .map(|(name, value)| (name.clone(), parse_server(name, value)))
        .collect())
}

/// One broken entry does not take the other servers away.
fn parse_server(name: &str, value: &Value) -> ServerConfig {
    let call_timeout = value
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .filter(|secs| *secs > 0)
        .map_or(DEFAULT_CALL_TIMEOUT, Duration::from_secs);
    let transport = match (value.get("url"), value.get("command")) {
        (Some(url), None) => (|| {
            let url = url.as_str().ok_or("\"url\" must be a string")?;
            check_url(url)?;
            if value.get("type").and_then(Value::as_str) == Some("sse") {
                return Err(SSE_UNSUPPORTED.to_owned());
            }
            let headers = string_map(value.get("headers"), "headers")?;
            for (header, text) in &headers {
                if is_credential_name(header) && !text.contains("${") {
                    return Err(format!(
                        "header {header} is written into the file; put the value into an \
                         environment variable or a file and refer to it: greppy mcp add {name} \
                         {url} --bearer-env VARIABLE (or --bearer-file PATH)"
                    ));
                }
            }
            Ok(Transport::Http {
                url: url.to_owned(),
                headers,
                allow_plain_http: value.get("allow_plain_http").and_then(Value::as_bool)
                    == Some(true),
            })
        })(),
        (None, Some(command)) => (|| {
            let command = command
                .as_str()
                .filter(|command| !command.is_empty())
                .ok_or("\"command\" must be a non-empty string")?;
            let env = string_map(value.get("env"), "env")?;
            for (variable, text) in &env {
                if is_credential_name(variable) && !text.contains("${") {
                    return Err(format!(
                        "the value of {variable} is written into the file; refer to an \
                         environment variable (\"${{{variable}}}\") or a file \
                         (\"${{file:PATH}}\") instead"
                    ));
                }
            }
            Ok(Transport::Stdio {
                command: command.to_owned(),
                args: string_list(value.get("args"))?,
                env,
            })
        })(),
        _ => Err("needs either \"url\" or \"command\"".to_owned()),
    };
    match transport {
        Ok(transport) => ServerConfig {
            transport,
            call_timeout,
            from_client: false,
        },
        Err(reason) => unusable(reason),
    }
}

const SSE_UNSUPPORTED: &str =
    "uses the retired HTTP+SSE transport; greppy speaks Streamable HTTP and stdio";

/// The `mcpServers` array of an ACP `session/new` or `session/load`.
///
/// A malformed array is the client's mistake and fails the request. A server
/// greppy cannot use stays listed with the reason, and the session starts.
pub fn from_acp(params: &Value, required: bool) -> Result<Servers, String> {
    let items = match params.get("mcpServers") {
        None if required => return Err("mcpServers is required".to_owned()),
        None => return Ok(Servers::new()),
        Some(Value::Array(items)) => items,
        Some(_) => return Err("mcpServers must be an array".to_owned()),
    };
    let mut servers = Servers::new();
    for (index, item) in items.iter().enumerate() {
        let field = |message: &str| format!("mcpServers[{index}]: {message}");
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .ok_or_else(|| field("name is required"))?;
        let transport = match item.get("type").and_then(Value::as_str) {
            Some("sse") => Transport::Unusable(SSE_UNSUPPORTED.to_owned()),
            Some("http") => {
                let url = item
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| field("url is required"))?;
                match check_url(url) {
                    Ok(()) => Transport::Http {
                        url: url.to_owned(),
                        headers: name_value_list(item.get("headers"))
                            .ok_or_else(|| field("headers must be {name, value} objects"))?,
                        allow_plain_http: true,
                    },
                    Err(reason) => Transport::Unusable(reason),
                }
            }
            Some("stdio") | None => Transport::Stdio {
                command: item
                    .get("command")
                    .and_then(Value::as_str)
                    .filter(|command| !command.is_empty())
                    .ok_or_else(|| field("command is required"))?
                    .to_owned(),
                args: string_list(item.get("args")).map_err(|error| field(&error))?,
                env: name_value_list(item.get("env"))
                    .ok_or_else(|| field("env must be {name, value} objects"))?,
            },
            Some(_) => Transport::Unusable("uses a transport greppy does not know".to_owned()),
        };
        servers.insert(
            name.to_owned(),
            ServerConfig {
                transport,
                call_timeout: DEFAULT_CALL_TIMEOUT,
                from_client: true,
            },
        );
    }
    Ok(servers)
}

fn name_value_list(value: Option<&Value>) -> Option<BTreeMap<String, String>> {
    let Some(value) = value else {
        return Some(BTreeMap::new());
    };
    value
        .as_array()?
        .iter()
        .map(|item| {
            Some((
                item.get("name")?.as_str()?.to_owned(),
                item.get("value")?.as_str()?.to_owned(),
            ))
        })
        .collect()
}

fn string_map(value: Option<&Value>, field: &str) -> Result<BTreeMap<String, String>, String> {
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    value
        .as_object()
        .and_then(|map| {
            map.iter()
                .map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                .collect()
        })
        .ok_or_else(|| format!("\"{field}\" must map names to strings"))
}

fn string_list(value: Option<&Value>) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    value
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .ok_or_else(|| "\"args\" must be an array of strings".to_owned())
}

fn check_url(url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|error| format!("invalid url: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("url must start with https:// or http://".to_owned());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("url must not contain a user name or password; use a header".to_owned());
    }
    Ok(())
}

/// Names whose value is a credential by convention.
pub fn is_credential_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "authorization",
        "token",
        "secret",
        "password",
        "passwd",
        "cookie",
    ]
    .iter()
    .any(|word| name.contains(word))
        || name
            .split(['-', '_'])
            .any(|word| matches!(word, "key" | "apikey" | "pat" | "auth"))
}

/// A header or environment value with its references filled in, and every
/// value that must not show up in any output.
#[allow(missing_debug_implementations)] // holds credentials
pub struct Resolved {
    pub text: String,
    pub secrets: Vec<String>,
}

/// Fill in `${NAME}` and `${file:PATH}`. The error names the reference only.
pub fn resolve(text: &str) -> Result<Resolved, String> {
    let mut out = String::new();
    let mut secrets = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after
            .find('}')
            .ok_or_else(|| "a \"${\" reference has no closing brace".to_owned())?;
        let reference = &after[..end];
        let value = if let Some(path) = reference.strip_prefix("file:") {
            let path = expand_home(path);
            std::fs::read_to_string(&path)
                .map_err(|error| {
                    format!(
                        "cannot read the credential file {}: {error}",
                        path.display()
                    )
                })?
                .trim()
                .to_owned()
        } else {
            std::env::var(reference)
                .map_err(|_| format!("the environment variable {reference} is not set"))?
                .trim()
                .to_owned()
        };
        if value.is_empty() {
            return Err(match reference.strip_prefix("file:") {
                Some(path) => format!("the credential file {path} is empty"),
                None => format!("the environment variable {reference} is empty"),
            });
        }
        out.push_str(&value);
        secrets.push(value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(Resolved { text: out, secrets })
}

/// Environment variables a text refers to.
pub fn referenced_variables(text: &str) -> impl Iterator<Item = &str> {
    text.split("${")
        .skip(1)
        .filter_map(|part| part.split_once('}').map(|(name, _)| name))
        .filter(|name| !name.starts_with("file:"))
}

fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(path)
}

/// Where a bearer token comes from.
#[derive(Debug, Clone)]
pub enum Bearer {
    Env(String),
    File(String),
}

/// The entry `greppy mcp add` writes.
pub fn http_entry(url: &str, bearer: Option<&Bearer>) -> Result<Value, String> {
    check_url(url)?;
    let mut entry = json!({ "url": url });
    if let Some(bearer) = bearer {
        let reference = match bearer {
            Bearer::Env(name) => {
                let valid = !name.is_empty()
                    && !name.starts_with(|c: char| c.is_ascii_digit())
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                if !valid {
                    // Do not repeat the text: a token pasted here must not be echoed.
                    return Err(
                        "--bearer-env takes the NAME of an environment variable, not the token"
                            .to_owned(),
                    );
                }
                format!("${{{name}}}")
            }
            Bearer::File(path) => format!("${{file:{path}}}"),
        };
        entry["headers"] = json!({ "Authorization": format!("Bearer {reference}") });
    }
    Ok(entry)
}

pub fn stdio_entry(command: &[String]) -> Result<Value, String> {
    let (program, args) = command
        .split_first()
        .ok_or("name a URL, or a command after --")?;
    Ok(json!({ "command": program, "args": args }))
}

/// Add, replace or (with `None`) remove one entry; everything else in the file
/// stays as it is. Returns whether the name existed before.
pub fn store(path: &Path, name: &str, entry: Option<Value>) -> Result<bool, String> {
    let mut root = match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<Value>(&text)
            .map_err(|error| format!("{} is not valid JSON: {error}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let servers = root
        .as_object_mut()
        .ok_or_else(|| format!("{} does not hold a JSON object", path.display()))?
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| format!("{}: \"mcpServers\" must be an object", path.display()))?;
    let removing = entry.is_none();
    let existed = match entry {
        Some(entry) => servers.insert(name.to_owned(), entry).is_some(),
        None => servers.remove(name).is_some(),
    };
    if removing && !existed {
        return Ok(false);
    }
    let failed = |error: std::io::Error| format!("cannot write {}: {error}", path.display());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(failed)?;
    }
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    let text = serde_json::to_string_pretty(&root).map_err(|error| error.to_string())? + "\n";
    std::fs::write(&temp, text).map_err(failed)?;
    std::fs::rename(&temp, path).map_err(failed)?;
    Ok(existed)
}
