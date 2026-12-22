//! `greppy mcp`, `greppy -p` and ACP against an MCP server of this process.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::Stdio;

use serde_json::{json, Value};

#[path = "support/fake_gateway.rs"]
mod fake_gateway;
use fake_gateway::{first_request, gateway, greppy, serve, text, Log};

const TOKEN: &str = "mcp-integration-token";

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
