//! What `greppy -p` hands in, against a scripted model on loopback.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

/// One answer of the model.
#[derive(Clone)]
enum Say {
    /// Call greppy with these arguments.
    Do(Vec<String>),
    /// Two calls in one answer.
    Both(Vec<String>, Vec<String>),
    Text(&'static str),
    /// Close the connection without an answer.
    Fail,
}

fn write(path: &str, text: &str) -> Say {
    Say::Do(["write", path, text].map(str::to_owned).to_vec())
}

/// Answers in turn, the last one again and again; keeps what it was sent.
fn model(script: Vec<Say>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut first, mut length) = (String::new(), 0);
            let _ = reader.read_line(&mut first);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) <= 2 {
                    break;
                }
                if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            let _ = reader.read_exact(&mut body);
            let (kind, body) = if first.starts_with("GET /v1/models") {
                let list = json!({"data": [{"id": "test", "max_completion_tokens": 1024}]});
                ("application/json", list.to_string())
            } else {
                let mut seen = seen.lock().unwrap();
                let say = script[seen.len().min(script.len() - 1)].clone();
                seen.push(String::from_utf8(body).unwrap());
                match say {
                    Say::Fail => continue,
                    say => ("text/event-stream", events(&say, seen.len())),
                }
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (endpoint, requests)
}

fn events(say: &Say, number: usize) -> String {
    let call = |args: &Vec<String>| {
        (
            json!({"type": "tool_use", "name": "greppy", "input": {}}),
            json!({"type": "input_json_delta", "partial_json": json!({"args": args}).to_string()}),
        )
    };
    let (blocks, stop) = match say {
        Say::Do(args) => (vec![call(args)], "tool_use"),
        Say::Both(first, second) => (vec![call(first), call(second)], "tool_use"),
        Say::Text(text) => (
            vec![(
                json!({"type": "text", "text": ""}),
                json!({"type": "text_delta", "text": text}),
            )],
            "end_turn",
        ),
        Say::Fail => unreachable!(),
    };
    let mut events = vec![json!({"type": "message_start", "message": {"id": "m",
        "type": "message", "role": "assistant", "model": "test", "content": [],
        "usage": {"input_tokens": 1, "output_tokens": 1}}})];
    for (index, (mut block, delta)) in blocks.into_iter().enumerate() {
        if block["type"] == "tool_use" {
            block["id"] = json!(format!("call_{number}_{index}"));
        }
        events.extend([
            json!({"type": "content_block_start", "index": index, "content_block": block}),
            json!({"type": "content_block_delta", "index": index, "delta": delta}),
            json!({"type": "content_block_stop", "index": index}),
        ]);
    }
    events.extend([
        json!({"type": "message_delta", "delta": {"stop_reason": stop},
            "usage": {"output_tokens": 3}}),
        json!({"type": "message_stop"}),
    ]);
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

struct Desk {
    root: tempfile::TempDir,
    folder: PathBuf,
}

impl Desk {
    /// A folder to start in, as a repository with one commit or without one.
    fn new(repository: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().canonicalize().unwrap().join("work");
        std::fs::create_dir(&folder).unwrap();
        let desk = Self { root, folder };
        if repository {
            std::fs::write(desk.folder.join("hello.txt"), "hello\n").unwrap();
            std::fs::write(
                desk.folder.join("check.sh"),
                "grep -q good result.json && exit 0\necho the result is not good; exit 7\n",
            )
            .unwrap();
            desk.git(&desk.folder, &["init", "-q", "-b", "main"]);
            desk.git(&desk.folder, &["add", "."]);
            desk.git(&desk.folder, &["commit", "-q", "-m", "initial"]);
        }
        desk
    }

    fn git(&self, folder: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.org"])
            .args(args)
            .current_dir(folder)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn greppy(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_greppy"))
            .args(args)
            .current_dir(&self.folder)
            .env("GREPPY_STORE_DIR", self.root.path().join("store"))
            .env("GREPPY_CONFIG_DIR", self.root.path().join("config"))
            .env("GREPPY_WORKSPACE_DIR", self.root.path().join("workspace"))
            .env("GREPPY_TEST_SKIP_INFERENCE", "1")
            .env_remove("GREPPY_MODEL")
            .env_remove("GREPPY_ENDPOINT")
            .env_remove("GREPPY_EFFORT")
            .output()
            .unwrap()
    }

    /// Run a task; gives the exit code and the `result` event.
    fn run(&self, endpoint: &str, more: &[&str]) -> (i32, Value) {
        let (code, result) = self.result(endpoint, more);
        (code, result["delivery"].clone())
    }

    fn result(&self, endpoint: &str, more: &[&str]) -> (i32, Value) {
        let mut args = vec!["-p", "do it", "--json", "--model", "test", "--endpoint"];
        args.extend([endpoint, "--private-store", "--skip-selfcheck"]);
        args.extend(more);
        let output = self.greppy(&args);
        let stdout = String::from_utf8(output.stdout).unwrap();
        let result: Value = stdout
            .lines()
            .last()
            .and_then(|line| serde_json::from_str(line).ok())
            .unwrap_or_else(|| panic!("{stdout}\n{}", String::from_utf8_lossy(&output.stderr)));
        assert_eq!(result["type"], "result", "{stdout}");
        (output.status.code().unwrap(), result)
    }

    fn delivery(&self, args: &[&str]) -> Output {
        self.greppy(&[&["delivery"], args].concat())
    }
}

const CONTRACT: &str = r#"{"files": [{"path": "result.json",
    "schema": {"type": "object", "required": ["grade"]}}], "check": "sh check.sh"}"#;

#[test]
fn an_answer_without_changes_is_a_commit_too() {
    let desk = Desk::new(true);
    let (endpoint, _) = model(vec![Say::Text("It is 42\nStatus: done")]);
    let (code, delivery) = desk.run(&endpoint, &[]);
    assert_eq!((code, &delivery["status"]), (0, &json!("done")));
    assert_eq!(delivery["files"], json!([]));
    assert_eq!(
        delivery["base"],
        desk.git(&desk.folder, &["rev-parse", "HEAD"])
    );
    let ref_name = delivery["ref"].as_str().unwrap();
    let message = desk.git(&desk.folder, &["show", "-s", "--format=%B", ref_name]);
    assert!(message.starts_with("It is 42"), "{message}");
    assert_eq!(
        desk.git(&desk.folder, &["rev-parse", ref_name]),
        delivery["commit"]
    );
    let changed = desk.git(
        &desk.folder,
        &["show", "--format=", "--name-only", ref_name],
    );
    assert_eq!(changed, "");

    // There is nothing to restore, so a changed folder is no obstacle.
    std::fs::write(desk.folder.join("hello.txt"), "changed\n").unwrap();
    let id = delivery["id"].as_str().unwrap();
    for go_on in [vec!["--on", id], vec!["--continue"]] {
        let (code, next) = desk.run(&endpoint, &go_on);
        assert_eq!((code, &next["status"]), (0, &json!("done")), "{next:#}");
    }
    let accepted = desk.delivery(&["accept", id]);
    assert!(accepted.status.success(), "{accepted:?}");
}

#[test]
fn a_red_check_goes_back_to_the_agent_until_it_is_green() {
    let desk = Desk::new(true);
    let (endpoint, requests) = model(vec![
        write("result.json", r#"{"rade": "bad"}"#),
        Say::Text("Result\nStatus: done"),
        write("result.json", r#"{"grade": "bad"}"#),
        Say::Text("Result\nStatus: done"),
        write("result.json", r#"{"grade": "good"}"#),
        Say::Text("Result\nStatus: done"),
    ]);
    let (code, delivery) = desk.run(&endpoint, &["--deliver", CONTRACT]);
    assert_eq!(
        (code, &delivery["status"]),
        (0, &json!("done")),
        "{delivery:#}"
    );
    assert_eq!(delivery["attempts"], 3);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 6);
    assert!(
        requests[2].contains(r#"schema result.json: $: \"grade\" is missing"#)
            || requests[2].contains("is missing")
    );
    assert!(requests[4].contains("the result is not good"));
    let checks: Vec<_> = delivery["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|check| (check["kind"].as_str().unwrap(), check["ok"] == true))
        .collect();
    assert_eq!(
        checks,
        [
            ("exists", true),
            ("schema", true),
            ("scope", true),
            ("command", true)
        ]
    );
    let file = &delivery["files"][0];
    assert_eq!(
        (&file["path"], &file["change"], &file["required"]),
        (&json!("result.json"), &json!("added"), &json!(true))
    );
    assert_eq!(file["bytes"], 17);
}

/// Of 18 runs 17 wrote a script that counted what was in the file they had just
/// written, although greppy checks it.
#[test]
fn a_written_file_is_answered_with_what_its_schema_says() {
    let desk = Desk::new(true);
    let shell = |line: &str| Say::Do(["bash-smart", "--", line].map(str::to_owned).to_vec());
    let good = r#"{"grade": 1, "fields": [{"field": "phone", "value": "1"},
        {"field": "town", "value": "1"}], "contacts": []}"#;
    let (endpoint, requests) = model(vec![
        shell("true"),
        write("result.json", r#"{"fields": []}"#),
        write("result.json", good),
        write("other.txt", "beside it"),
        Say::Text("Done\nStatus: done"),
    ]);
    desk.run(&endpoint, &["--deliver", CONTRACT]);
    let requests = requests.lock().unwrap();
    let last = |request: &String| {
        let request: Value = serde_json::from_str(request).unwrap();
        request["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .to_string()
    };
    let answers: Vec<String> = requests[1..5].iter().map(last).collect();
    assert!(!answers[0].contains("result.json"), "{}", answers[0]);
    let red = "result.json does not match its schema";
    assert!(
        answers[1].contains(red) && answers[1].contains("grade"),
        "{}",
        answers[1]
    );
    for part in [
        "result.json is valid JSON and matches its schema",
        "- fields: 2 (phone, town)",
        "- contacts: 0",
    ] {
        assert!(answers[2].contains(part), "{part}: {}", answers[2]);
    }
    assert!(!answers[3].contains("matches its schema"), "{}", answers[3]);
}

#[test]
fn the_last_file_to_hand_in_is_named_as_the_last() {
    let desk = Desk::new(true);
    let (endpoint, requests) = model(vec![
        write("result.json", r#"{"grade": 1}"#),
        write("note.txt", "why"),
        write("result.json", r#"{"grade": 2}"#),
        Say::Text("Done\nStatus: done"),
    ]);
    let contract = r#"{"files": [{"path": "result.json", "schema": {"required": ["grade"]}},
        "note.txt"]}"#;
    let (code, _) = desk.run(&endpoint, &["--deliver", contract]);
    assert_eq!(code, 0);
    let requests = requests.lock().unwrap();
    let whole = "every file to hand in is there";
    let told: Vec<bool> = requests[1..4].iter().map(|it| it.contains(whole)).collect();
    assert_eq!(told, [false, true, true]);
}

#[test]
fn a_run_can_end_with_its_last_file() {
    let desk = Desk::new(true);
    let contract = r#"{"files": [{"path": "result.json", "schema": {"required": ["grade"]}},
        "note.txt"], "check": "grep -q 2 result.json", "ends_when_complete": true}"#;
    let (endpoint, requests) = model(vec![
        write("result.json", r#"{"other": 1}"#),
        write("result.json", r#"{"grade": 1}"#),
        write("note.txt", "why"),
        // All are there, and the check says no: the run goes on.
        write("result.json", r#"{"grade": 1, "and": 1}"#),
        write("result.json", r#"{"grade": 2}"#),
        Say::Text("never asked for\nStatus: done"),
    ]);
    let (code, delivery) = desk.run(&endpoint, &["--deliver", contract]);
    assert_eq!(
        (code, &delivery["status"]),
        (0, &json!("done")),
        "{delivery:#}"
    );
    assert_eq!(delivery["attempts"], 3);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests[4].contains("Delivery checks failed"));
}

/// A folder can be what is missing last, and a command that failed does not
/// end the run, even when it has written what was asked for.
#[test]
fn a_run_ends_with_a_folder_and_not_with_a_failure() {
    let desk = Desk::new(true);
    let contract = r#"{"files": [{"path": "result.json", "schema": {"required": ["grade"]}},
        "notes/"], "ends_when_complete": true}"#;
    let shell = |line: &str| Say::Do(["bash-smart", "--", line].map(str::to_owned).to_vec());
    let (endpoint, requests) = model(vec![
        write("result.json", r#"{"grade": 1}"#),
        shell("mkdir notes notes/more"),
        shell("echo why > notes/more/why.txt; exit 3"),
        write("result.json", r#"{"grade": 2}"#),
        Say::Text("never asked for\nStatus: done"),
    ]);
    let (code, delivery) = desk.run(&endpoint, &["--deliver", contract]);
    assert_eq!(
        (code, &delivery["status"]),
        (0, &json!("done")),
        "{delivery:#}"
    );
    assert_eq!(requests.lock().unwrap().len(), 4);

    // The same in one call: the write completes all, the command after it fails.
    let desk = Desk::new(true);
    let contract_of_one = r#"{"files": [{"path": "result.json", "schema": {"required": ["grade"]}}],
        "ends_when_complete": true}"#;
    let (endpoint, requests) = model(vec![
        Say::Both(
            ["write", "result.json", r#"{"grade": 1}"#]
                .map(str::to_owned)
                .to_vec(),
            ["bash-smart", "--", "exit 3"].map(str::to_owned).to_vec(),
        ),
        Say::Text("seen\nStatus: done"),
    ]);
    let (code, _) = desk.run(&endpoint, &["--deliver", contract_of_one]);
    assert_eq!(code, 0);
    assert_eq!(requests.lock().unwrap().len(), 2);

    let desk = Desk::new(true);
    let (endpoint, requests) = model(vec![
        write("result.json", r#"{"grade": 1}"#),
        write("notes/why.txt", "why"),
        Say::Text("never asked for\nStatus: done"),
    ]);
    let (code, _) = desk.run(&endpoint, &["--deliver", contract]);
    assert_eq!(code, 0);
    assert_eq!(requests.lock().unwrap().len(), 2);
}

/// A check that succeeds may have spoilt the file it looked at.
#[test]
fn what_the_check_leaves_behind_is_what_counts() {
    let desk = Desk::new(true);
    let (endpoint, _) = model(vec![
        write("result.json", r#"{"grade": "good"}"#),
        Say::Text("Status: done"),
    ]);
    let contract = r#"{"files": [{"path": "result.json", "schema": {"required": ["grade"]}}],
        "check": "echo {} > result.json", "attempts": 1}"#;
    let (code, delivery) = desk.run(&endpoint, &["--deliver", contract]);
    assert_eq!(
        (code, &delivery["status"]),
        (5, &json!("partial")),
        "{delivery:#}"
    );
}

/// The check may give the file its final name.
#[test]
fn a_file_that_the_check_renames_is_handed_in() {
    let desk = Desk::new(true);
    let (endpoint, _) = model(vec![
        write("out/draft.json", "{}"),
        Say::Text("Status: done"),
    ]);
    let contract = r#"{"files": ["out/"], "attempts": 1,
        "check": "mv out/draft.json out/result.json"}"#;
    let (code, delivery) = desk.run(&endpoint, &["--deliver", contract]);
    assert_eq!(
        (code, &delivery["status"]),
        (0, &json!("done")),
        "{delivery:#}"
    );
    assert_eq!(delivery["files"][0]["path"], "out/result.json");
}

/// What Git leaves out fills no folder, though there was one before.
#[test]
fn an_emptied_folder_is_not_handed_in() {
    let desk = Desk::new(true);
    std::fs::create_dir(desk.folder.join("notes")).unwrap();
    std::fs::write(desk.folder.join("notes/old.txt"), "old").unwrap();
    std::fs::write(desk.folder.join(".gitignore"), "*.log\n").unwrap();
    desk.git(&desk.folder, &["add", "-A"]);
    desk.git(&desk.folder, &["commit", "-q", "-m", "notes"]);
    let contract = r#"{"files": ["result.json", "notes/"], "attempts": 1}"#;
    let shell = |line: &str| Say::Do(["bash-smart", "--", line].map(str::to_owned).to_vec());
    let result = || write("result.json", r#"{"grade": 1}"#);

    let empty = shell("rm notes/old.txt; echo x > notes/debug.log");
    let (endpoint, _) = model(vec![empty, result(), Say::Text("Status: done")]);
    let (code, delivery) = desk.run(&endpoint, &["--deliver", contract]);
    assert_eq!(
        (code, &delivery["status"]),
        (5, &json!("partial")),
        "{delivery:#}"
    );

    // Left as it was, it is there.
    let (endpoint, _) = model(vec![result(), Say::Text("Status: done")]);
    let (code, delivery) = desk.run(&endpoint, &["--deliver", contract]);
    assert_eq!(
        (code, &delivery["status"]),
        (0, &json!("done")),
        "{delivery:#}"
    );
}

#[test]
fn what_stays_red_ends_as_partial_with_its_reason() {
    let desk = Desk::new(true);
    let (endpoint, requests) = model(vec![
        write("result.json", r#"{"grade": "bad"}"#),
        Say::Text("Result\nStatus: done"),
    ]);
    let (code, delivery) = desk.run(&endpoint, &["--deliver", CONTRACT]);
    assert_eq!(
        (code, &delivery["status"]),
        (5, &json!("partial")),
        "{delivery:#}"
    );
    assert_eq!(delivery["attempts"], 3);
    assert_eq!(requests.lock().unwrap().len(), 4);
    let reason = delivery["reason"].as_str().unwrap();
    assert!(
        reason.starts_with("command sh check.sh (exit 7)"),
        "{reason}"
    );
    assert_eq!(delivery["checks"][3]["exit_code"], 7);
    assert!(delivery["commit"].is_string());
}

#[test]
fn the_agent_cannot_change_what_is_expected() {
    let desk = Desk::new(true);
    let schema = r#"{"type": "object", "required": ["grade"]}"#;
    std::fs::write(desk.folder.join("schema.json"), schema).unwrap();
    let contract = r#"{"files": [{"path": "result.json", "schema": "schema.json"}],
        "check": "sh check.sh", "attempts": 1}"#;
    std::fs::write(desk.folder.join("contract.json"), contract).unwrap();
    let (endpoint, _) = model(vec![
        write("result.json", "{}"),
        write("schema.json", "{}"),
        write("check.sh", "exit 0"),
        Say::Text("Result\nStatus: done"),
    ]);
    let (code, delivery) = desk.run(&endpoint, &["--deliver", "contract.json"]);
    assert_eq!((code, &delivery["status"]), (5, &json!("partial")));
    let failed: Vec<_> = delivery["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|check| check["ok"] == false)
        .map(|check| check["kind"].as_str().unwrap())
        .collect();
    assert_eq!(failed, ["schema", "scope", "command"]);
    let outside = delivery["checks"][2]["output"].as_str().unwrap();
    assert!(
        outside.contains("check.sh") && outside.contains("schema.json"),
        "{outside}"
    );
}

#[test]
fn a_run_that_breaks_off_still_hands_in() {
    let desk = Desk::new(true);
    // The model fails after the first file.
    let (endpoint, _) = model(vec![write("a.txt", "a"), Say::Fail]);
    let (code, result) = desk.result(&endpoint, &["--deadline-secs", "30"]);
    assert_eq!(code, 3);
    // What the turn before the failure used is counted.
    assert_eq!(result["turns"], 1, "{result:#}");
    assert_eq!(result["usage"]["output"], 3, "{result:#}");
    let delivery = &result["delivery"];
    assert_eq!(delivery["status"], "partial", "{delivery:#}");
    assert_eq!(delivery["files"][0]["path"], "a.txt");
    assert!(!delivery["reason"].as_str().unwrap().is_empty());

    // There is no model at all.
    let (code, delivery) = desk.run("http://127.0.0.1:9", &[]);
    assert_eq!((code, &delivery["status"]), (2, &json!("blocked")));
    assert!(delivery["commit"].is_string(), "{delivery:#}");
    assert!(delivery["reason"].as_str().unwrap().contains("gateway"));
}

#[test]
fn another_machine_takes_the_result_as_a_bundle() {
    let desk = Desk::new(true);
    let (endpoint, _) = model(vec![write("a.txt", "a"), Say::Text("Add a\nStatus: done")]);
    let (_, delivery) = desk.run(&endpoint, &[]);
    let id = delivery["id"].as_str().unwrap();
    // The other machine has the start commit only.
    let other = desk.root.path().join("other");
    let from = desk.folder.to_str().unwrap();
    desk.git(
        desk.root.path(),
        &[
            "clone",
            "-q",
            "--single-branch",
            from,
            other.to_str().unwrap(),
        ],
    );
    let bundle = desk.delivery(&["export", &id[..id.len() - 2]]);
    assert!(bundle.status.success(), "{bundle:?}");
    assert_eq!(delivery["bundle"]["bytes"], bundle.stdout.len());
    let file = desk.root.path().join("run.bundle");
    std::fs::write(&file, &bundle.stdout).unwrap();
    let ref_name = delivery["ref"].as_str().unwrap();
    desk.git(
        &other,
        &[
            "fetch",
            "-q",
            file.to_str().unwrap(),
            &format!("{ref_name}:result"),
        ],
    );
    assert_eq!(
        desk.git(&other, &["rev-parse", "result"]),
        delivery["commit"]
    );
    assert_eq!(desk.git(&other, &["show", "result:a.txt"]), "a");
}

#[test]
fn accept_reject_and_rework() {
    let desk = Desk::new(true);
    let (endpoint, _) = model(vec![write("a.txt", "a"), Say::Text("Add a\nStatus: done")]);
    let (_, first) = desk.run(&endpoint, &[]);
    let first = first["id"].as_str().unwrap();
    // Rework starts from the first result and holds both changes.
    let (endpoint, _) = model(vec![write("b.txt", "b"), Say::Text("Add b\nStatus: done")]);
    let (code, second) = desk.run(&endpoint, &["--on", first]);
    assert_eq!(code, 0, "{second:#}");
    let paths: Vec<_> = second["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["a.txt", "b.txt"]);
    let second = second["id"].as_str().unwrap();

    let listed = String::from_utf8(desk.delivery(&["list"]).stdout).unwrap();
    assert!(
        listed.lines().count() == 2 && listed.contains("Add b"),
        "{listed}"
    );
    let shown = String::from_utf8(desk.delivery(&["show", first, "--diff"]).stdout).unwrap();
    assert!(
        shown.contains("added    a.txt  1 bytes") && shown.contains("+a"),
        "{shown}"
    );

    assert!(desk.delivery(&["reject", first]).status.success());
    assert!(!desk.delivery(&["show", first]).status.success());
    let refs = desk.git(
        &desk.folder,
        &["for-each-ref", "--format=%(refname)", "refs/greppy/agent"],
    );
    assert_eq!(refs, format!("refs/greppy/agent/{second}"));

    let accepted = desk.delivery(&["accept", second]);
    assert!(accepted.status.success(), "{accepted:?}");
    assert_eq!(
        std::fs::read_to_string(desk.folder.join("b.txt")).unwrap(),
        "b"
    );
    assert!(desk.folder.join("a.txt").is_file());
    let listed = String::from_utf8(desk.delivery(&["list"]).stdout).unwrap();
    assert!(listed.contains("accepted"), "{listed}");
}

#[test]
fn research_without_a_repository_is_handed_in_the_same_way() {
    let desk = Desk::new(false);
    let contract = r#"{"files": [{"path": "out/result.json", "schema": {"type": "object"}}]}"#;
    let (endpoint, _) = model(vec![
        write("out/result.json", "{}"),
        Say::Text("Found it\nStatus: done"),
    ]);
    let (code, delivery) = desk.run(&endpoint, &["--deliver", contract]);
    assert_eq!(
        (code, &delivery["status"]),
        (0, &json!("done")),
        "{delivery:#}"
    );
    assert_eq!(delivery["managed"], true);
    let id = delivery["id"].as_str().unwrap();

    // The bundle is complete: nobody else has the repository greppy made.
    let file = desk.root.path().join("run.bundle");
    let export = desk.delivery(&["export", id, "-o", file.to_str().unwrap()]);
    assert!(export.status.success(), "{export:?}");
    let other = desk.root.path().join("other");
    std::fs::create_dir(&other).unwrap();
    desk.git(&other, &["init", "-q"]);
    let ref_name = delivery["ref"].as_str().unwrap();
    desk.git(
        &other,
        &[
            "fetch",
            "-q",
            file.to_str().unwrap(),
            &format!("{ref_name}:result"),
        ],
    );
    assert_eq!(desk.git(&other, &["show", "result:out/result.json"]), "{}");

    // Accepting puts the files where the run was started, never over others.
    std::fs::create_dir(desk.folder.join("out")).unwrap();
    std::fs::write(desk.folder.join("out/result.json"), "mine").unwrap();
    assert_eq!(desk.delivery(&["accept", id]).status.code(), Some(4));
    std::fs::remove_file(desk.folder.join("out/result.json")).unwrap();
    assert!(desk.delivery(&["accept", id]).status.success());
    assert_eq!(
        std::fs::read_to_string(desk.folder.join("out/result.json")).unwrap(),
        "{}"
    );
}

#[test]
fn a_wrong_contract_ends_the_run_before_it_starts() {
    let desk = Desk::new(true);
    let (endpoint, requests) = model(vec![Say::Text("no")]);
    let wrong = [
        (
            r#"{"files": [{"path": "a", "schema": "none.json"}]}"#,
            "none.json",
        ),
        (r#"{"files": ["a"], "ends_when_complete": true}"#, "schema"),
    ];
    for (contract, why) in wrong {
        let output = desk.greppy(&[
            "-p",
            "do it",
            "--model",
            "test",
            "--endpoint",
            &endpoint,
            "--deliver",
            contract,
        ]);
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains(why));
    }
    assert!(requests.lock().unwrap().is_empty());
}

/// Embedding a repository on a processor takes minutes to hours. The first
/// request must not wait for it: the index is published without embeddings.
#[cfg(all(target_os = "linux", not(feature = "cuda")))]
#[test]
fn a_run_on_a_processor_does_not_wait_for_embeddings() {
    let desk = Desk::new(true);
    let (endpoint, requests) = model(vec![Say::Text("done")]);
    let output = desk.greppy(&[
        "-p",
        "do it",
        "--model",
        "test",
        "--skip-selfcheck",
        "--endpoint",
        &endpoint,
    ]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(requests.lock().unwrap().len(), 1);
    let bases = desk.root.path().join("store/agent-base-stores");
    let mut folders = vec![bases];
    let mut graphs = Vec::new();
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else if path.ends_with("graph.db") {
                graphs.push(std::fs::read(path).unwrap());
            }
        }
    }
    // The job that embeds in the background is gone, and so are its files.
    let left = std::fs::read_dir(desk.root.path().join("workspace/agent-data"))
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(left, 0, "{stderr}");
    let note = b"store_cow.embedding_deferred.v1:";
    assert_eq!(graphs.len(), 1, "{stderr}");
    assert!(graphs[0].windows(note.len()).any(|bytes| bytes == note));
}
