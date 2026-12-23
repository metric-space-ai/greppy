//! HTTP servers of the test process and a `greppy` with its own home.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

pub struct Request {
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}

pub type Log = Arc<Mutex<Vec<Request>>>;

/// Serve until the test ends. The handler returns status, content type, body.
pub fn serve(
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

/// A model that sends the given tool calls one after another, then "done".
pub fn gateway(calls: Vec<Value>) -> (String, Log) {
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

pub fn greppy(home: &Path) -> Command {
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

pub fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

pub fn first_request(log: &Log) -> Value {
    let log = log.lock().unwrap();
    let first = log
        .iter()
        .find(|request| !request.body["messages"].is_null());
    first.expect("a model request").body.clone()
}
