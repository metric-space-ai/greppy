//! `greppy mcp`, `greppy -p` and ACP against an MCP server of this process.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

const TOKEN: &str = "mcp-integration-token";

struct Request {
    headers: BTreeMap<String, String>,
    body: Value,
}

type Log = Arc<Mutex<Vec<Request>>>;

/// Serve until the test ends. The handler returns status, content type, body.
fn serve(
    handler: impl Fn(&Request, usize) -> (u16, &'static str, String) + Send + 'static,
) -> (String, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let log = Log::default();
    let seen = Arc::clone(&log);
    std::thread::spawn(move || {
        let mut posts = 0;
        for stream in listener.incoming().flatten() {
            let Some(request) = read_request(&stream) else {
                continue;
            };
            let (status, kind, body) = handler(&request, posts);
            posts += usize::from(!request.body.is_null());
            seen.lock().unwrap().push(request);
            let _ = write!(
                &stream,
                "HTTP/1.1 {status} X\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (url, log)
}

fn read_request(stream: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream);
    let mut headers = BTreeMap::new();
    reader.read_line(&mut String::new()).ok()?;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let Some((name, value)) = line.trim().split_once(':') else {
            break;
        };
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    let length = headers
        .get("content-length")
        .map_or(0, |n| n.parse().unwrap());
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
    Some(Request { headers, body })
}

fn mcp_server() -> (String, Log) {
    serve(|request, _| {
        if request.headers.get("authorization") != Some(&format!("Bearer {TOKEN}")) {
            return (401, "application/json", "{}".into());
        }
        let result = match request.body["method"].as_str() {
            Some("initialize") => json!({"protocolVersion": "2025-06-18"}),
            Some("tools/list") => json!({"tools": [{
                "name": "stock", "description": "Pieces in stock.",
                "inputSchema": {"type": "object", "required": ["article"],
                    "properties": {"article": {"type": "string"}}}}]}),
            Some("tools/call") => json!({"content": [{"type": "text", "text": format!(
                "{{\"article\":{},\"pieces\":4711,\"cost_usd\":0.002}}",
                request.body["params"]["arguments"]["article"])}]}),
            _ => return (202, "application/json", String::new()),
        };
        let answer = json!({"jsonrpc": "2.0", "id": request.body["id"], "result": result});
        (200, "application/json", answer.to_string())
    })
}

/// A model that sends the given tool calls one after another, then "done".
fn gateway(calls: Vec<Value>) -> (String, Log) {
    let answered = Mutex::new(0);
    serve(move |request, _| {
        if request.body["messages"].is_null() {
            let models = json!({"data": [{"id": "test", "max_completion_tokens": 1024}]});
            return (200, "application/json", models.to_string());
        }
        let mut answered = answered.lock().unwrap();
        let (block, delta, stop) = match calls.get(*answered) {
            Some(call) => (
                json!({"type": "tool_use", "id": format!("call_{answered}"), "name": "greppy", "input": {}}),
                json!({"type": "input_json_delta", "partial_json": call.to_string()}),
                "tool_use",
            ),
            None => (
                json!({"type": "text", "text": ""}),
                json!({"type": "text_delta", "text": "done"}),
                "end_turn",
            ),
        };
        *answered += 1;
        let events = [
            json!({"type": "message_start", "message": {"id": "m", "type": "message",
                "role": "assistant", "model": "test", "content": [], "stop_reason": null,
                "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": block}),
            json!({"type": "content_block_delta", "index": 0, "delta": delta}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": stop,
                "stop_sequence": null}, "usage": {"output_tokens": 1}}),
            json!({"type": "message_stop"}),
        ];
        let body = events
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect();
        (200, "text/event-stream", body)
    })
}

fn greppy(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_greppy"));
    command
        .current_dir(home)
        .env("GREPPY_STORE_DIR", home.join("store"))
        .env("GREPPY_CONFIG_DIR", home.join("config"))
        .env("GREPPY_WORKSPACE_DIR", home.join("workspaces"))
        .env("GREPPY_TEST_SKIP_INFERENCE", "1")
        .env_remove("GREPPY_AGENT_RUN")
        .env_remove("GREPPY_MCP_CONFIG");
    command
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn add_server(home: &Path, url: &str) {
    let added = greppy(home)
        .args(["mcp", "add", "shop", url, "--bearer-env", "SHOP_TOKEN"])
        .output()
        .unwrap();
    assert!(added.status.success(), "{}", text(&added));
}

/// Every text a model received as a tool result in the last request.
fn tool_results(log: &Log) -> String {
    let log = log.lock().unwrap();
    let last = log
        .iter()
        .rfind(|request| !request.body["messages"].is_null());
    last.expect("a model request").body["messages"].to_string()
}

fn files_below(root: &Path) -> String {
    let mut open = vec![root.to_path_buf()];
    let mut all = String::new();
    while let Some(path) = open.pop() {
        let Ok(kind) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if kind.is_dir() {
            open.extend(
                std::fs::read_dir(path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()),
            );
        } else if kind.is_file() {
            all.push_str(&String::from_utf8_lossy(
                &std::fs::read(path).unwrap_or_default(),
            ));
        }
    }
    all
}

#[test]
fn a_server_is_added_once_and_used_from_the_command_line() {
    let home = tempfile::tempdir().unwrap();
    let (url, _) = mcp_server();
    add_server(home.path(), &url);

    let listed = greppy(home.path())
        .args(["mcp", "list"])
        .env("SHOP_TOKEN", TOKEN)
        .output()
        .unwrap();
    assert!(
        text(&listed).contains("stock(article)  Pieces in stock."),
        "{}",
        text(&listed)
    );
    let called = greppy(home.path())
        .args(["mcp", "call", "shop", "stock", "article=0815"])
        .env("SHOP_TOKEN", TOKEN)
        .output()
        .unwrap();
    assert!(called.status.success());
    assert!(
        text(&called).contains(r#""article":"0815","cost_usd":0.002"#),
        "{}",
        text(&called)
    );

    let unset = greppy(home.path())
        .args(["mcp", "list", "shop"])
        .env_remove("SHOP_TOKEN")
        .output()
        .unwrap();
    assert_eq!(unset.status.code(), Some(1));
    assert!(text(&unset).contains("the environment variable SHOP_TOKEN is not set"));

    // A program the agent started must not add or use servers.
    for args in [vec!["mcp", "list"], vec!["mcp", "add", "x", "--", "sh"]] {
        let refused = greppy(home.path())
            .args(args)
            .env("GREPPY_AGENT_RUN", "1")
            .output()
            .unwrap();
        assert!(!refused.status.success(), "{}", text(&refused));
    }
    let removed = greppy(home.path())
        .args(["mcp", "remove", "shop"])
        .output()
        .unwrap();
    assert!(removed.status.success(), "{}", text(&removed));
}

#[test]
fn a_one_shot_run_calls_a_tool_and_survives_a_dead_server() {
    let home = tempfile::tempdir().unwrap();
    let (url, server) = mcp_server();
    add_server(home.path(), &url);
    let dead = greppy(home.path())
        .args(["mcp", "add", "dead", "http://127.0.0.1:1/mcp"])
        .output()
        .unwrap();
    assert!(dead.status.success());
    let (endpoint, model) = gateway(vec![
        json!({"args": ["mcp", "list"]}),
        json!({"args": ["mcp", "call", "shop", "stock", "article=0815"]}),
        json!({"args": ["bash-smart", "--", "sh", "-c", "echo token=[$SHOP_TOKEN]"]}),
    ]);
    let run = greppy(home.path())
        .args([
            "-p",
            "How many pieces of 0815?",
            "--model",
            "test",
            "--endpoint",
            &endpoint,
        ])
        .args(["--skip-selfcheck", "--json", "--deadline-secs", "60"])
        .env("SHOP_TOKEN", TOKEN)
        .output()
        .unwrap();
    assert!(run.status.success(), "{}", text(&run));
    let results = tool_results(&model);
    assert!(
        results.contains("dead is not available: cannot connect"),
        "{results}"
    );
    assert!(
        results.contains("stock(article)  Pieces in stock."),
        "{results}"
    );
    assert!(results.contains("4711"), "{results}");
    // Commands of the agent do not inherit the token.
    assert!(results.contains("token=[]"), "{results}");
    let calls = |log: &Log| {
        log.lock()
            .unwrap()
            .iter()
            .filter(|r| r.body["method"] == "tools/call")
            .count()
    };
    assert_eq!(calls(&server), 1);
    assert!(!results.contains(TOKEN) && !text(&run).contains(TOKEN));
    assert!(!files_below(home.path()).contains(TOKEN));

    // Servers do not change what every request carries.
    let with_servers = first_request(&model);
    std::fs::remove_file(home.path().join("config/mcp.json")).unwrap();
    let (endpoint, model) = gateway(Vec::new());
    let run = greppy(home.path())
        .args([
            "-p",
            "How many pieces of 0815?",
            "--model",
            "test",
            "--endpoint",
            &endpoint,
        ])
        .args(["--skip-selfcheck", "--json", "--deadline-secs", "60"])
        .output()
        .unwrap();
    assert!(run.status.success(), "{}", text(&run));
    let without = first_request(&model);
    assert_eq!(with_servers["system"], without["system"]);
    assert_eq!(with_servers["tools"], without["tools"]);
}

fn first_request(log: &Log) -> Value {
    let log = log.lock().unwrap();
    let first = log
        .iter()
        .find(|request| !request.body["messages"].is_null());
    first.expect("a model request").body.clone()
}

#[test]
fn an_acp_client_brings_its_own_server() {
    let home = tempfile::tempdir().unwrap();
    let (url, server) = mcp_server();
    let (endpoint, model) = gateway(vec![
        json!({"args": ["mcp", "call", "shop", "stock", "article=0815"]}),
    ]);
    let mut child = greppy(home.path())
        .args(["agent", "stdio", "--model", "test", "--endpoint", &endpoint])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut asked = Vec::new();
    let mut exchange = |id: u64, method: &str, params: Value| -> Value {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(input, "{request}").unwrap();
        loop {
            let line = lines.next().expect("the agent ended").unwrap();
            assert!(!line.contains(TOKEN), "{line}");
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["method"] == "session/request_permission" {
                asked.push(message["params"].to_string());
                let option = message["params"]["options"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|option| option["kind"] == "allow_once")
                    .unwrap()["optionId"]
                    .clone();
                let answer = json!({"jsonrpc": "2.0", "id": message["id"],
                    "result": {"outcome": {"outcome": "selected", "optionId": option}}});
                writeln!(input, "{answer}").unwrap();
            } else if message["id"] == id && message["method"].is_null() {
                assert!(message["error"].is_null(), "{message}");
                return message["result"].clone();
            }
        }
    };
    exchange(1, "initialize", json!({"protocolVersion": 1}));
    let session = exchange(
        2,
        "session/new",
        json!({"cwd": home.path(), "mcpServers": [{"type": "http", "name": "shop", "url": url,
            "headers": [{"name": "Authorization", "value": format!("Bearer {TOKEN}")}]}]}),
    );
    let done = exchange(
        3,
        "session/prompt",
        json!({"sessionId": session["sessionId"],
               "prompt": [{"type": "text", "text": "How many pieces of 0815?"}]}),
    );
    assert_eq!(done["stopReason"], "end_turn");
    assert_eq!(
        asked.len(),
        1,
        "a tool that can cost money is confirmed: {asked:?}"
    );
    drop(input);
    child.wait().unwrap();
    assert!(
        tool_results(&model).contains("4711"),
        "{}",
        tool_results(&model)
    );
    let methods: Vec<_> = server
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.body["method"].clone())
        .collect();
    assert_eq!(
        methods
            .iter()
            .filter(|method| *method == "tools/call")
            .count(),
        1
    );
    assert!(!files_below(home.path()).contains(TOKEN));
}
