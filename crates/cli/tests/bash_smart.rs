//! End-to-end coverage for the training-free bash-smart delivery contract.
//!
//! These tests require the feature that provides the verb. They exercise the
//! actual CLI, including subprocesses, signal forwarding and raw-log recovery;
//! fixture inference is disabled because the delivery contract is mechanical.

#![cfg(all(unix, feature = "bash-smart"))]

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_greppy")
}

struct Workspace {
    repo: PathBuf,
    store: PathBuf,
    base: PathBuf,
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn fresh_workspace(tag: &str) -> Workspace {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let base = std::env::temp_dir().join(format!(
        "greppy-cli-bash-smart-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("repo");
    let store = base.join("store");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    Workspace { repo, store, base }
}

fn command(workspace: &Workspace) -> Command {
    let mut command = Command::new(bin());
    command
        .current_dir(&workspace.repo)
        .env("GREPPY_STORE_DIR", &workspace.store)
        .env("GREPPY_TEST_SKIP_INFERENCE", "1");
    command
}

fn run(workspace: &Workspace, args: &[&str]) -> Output {
    command(workspace).args(args).output().expect("run greppy")
}

/// greppy started by its path, with no greppy installed: a script it runs used
/// to end with `greppy: not found`.
#[cfg(unix)]
#[test]
fn a_command_can_call_greppy_where_none_is_installed() {
    let workspace = fresh_workspace("self-call");
    let tools = std::env::join_paths(["/usr/bin", "/bin"]).unwrap();
    for args in [
        &["bash-smart", "--", "greppy --version | cat"][..],
        &["bash-smart", "--", "sh", "-c", "greppy --version"][..],
    ] {
        let output = command(&workspace)
            .env("PATH", &tools)
            .args(args)
            .output()
            .unwrap();
        let shown = text(&output.stdout);
        assert!(output.status.success(), "{shown}{}", text(&output.stderr));
        assert!(shown.contains(env!("CARGO_PKG_VERSION")), "{shown}");
    }
    // A PATH the caller sets stays as it was given.
    let output = command(&workspace)
        .env("PATH", &tools)
        .args(["bash-smart", "--", "PATH=/usr/bin:/bin", "sh", "-c"])
        .arg("test \"$PATH\" = /usr/bin:/bin")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stdout));
}

#[test]
fn node_error_codes_and_process_warnings_reach_the_cli_verdict() {
    let workspace = fresh_workspace("node-diagnostics");
    let cases = [
        (
            "Error [ERR_MODULE_NOT_FOUND]: Cannot find package playwright-core\n    at packageResolve (node:internal/modules/esm/resolve:1:2)\n",
            "1",
            "FAILED — exit 1: 1 error, 0 warnings",
        ),
        (
            "(node:42) [MODULE_TYPELESS_PACKAGE_JSON] Warning: first\n(node:43) [MODULE_TYPELESS_PACKAGE_JSON] Warning: second\n(node:44) [MODULE_TYPELESS_PACKAGE_JSON] Warning: third\n(node:45) [MODULE_TYPELESS_PACKAGE_JSON] Warning: fourth\n",
            "0",
            "ok — exit 0, 4 warnings",
        ),
    ];
    for (payload, exit, verdict) in cases {
        let script = format!("printf '%s' \"$1\" >&2; exit {exit}");
        let output = run(
            &workspace,
            &[
                "bash-smart",
                "--",
                "sh",
                "-c",
                &script,
                "node-diagnostic-fixture",
                payload,
            ],
        );
        assert_eq!(output.status.code(), Some(exit.parse::<i32>().unwrap()));
        let shown = text(&output.stdout);
        assert!(shown.starts_with(verdict), "{shown}");
        assert_eq!(output.stderr, payload.as_bytes(), "child stderr changed");
    }
}

// Replays use the exact saved diagnostic bytes, not a new target project build.
fn saved_ansi_oxc_replay(tag: &str, payload: &str, exit: i32, verdict: &str) {
    let workspace = fresh_workspace(tag);
    for folded in [false, true] {
        let bytes = if folded {
            format!(
                "{}{payload}{}",
                "ordinary progress\n".repeat(100),
                "ordinary tail\n".repeat(100)
            )
        } else {
            payload.to_string()
        };
        for stream in ["stdout", "stderr"] {
            let redirect = if stream == "stderr" { " >&2" } else { "" };
            let script = format!("printf '%s' \"$1\"{redirect}; exit {exit}");
            let output = run(
                &workspace,
                &[
                    "bash-smart",
                    "--",
                    "sh",
                    "-c",
                    &script,
                    "saved-diagnostic-replay",
                    &bytes,
                ],
            );
            assert_eq!(
                output.status.code(),
                Some(exit),
                "saved diagnostic child exit changed"
            );
            let shown = text(&output.stdout);
            assert!(
                shown.starts_with(verdict),
                "{tag} diagnostic verdict regression: {shown}"
            );
            if stream == "stderr" && !folded {
                assert_eq!(
                    output.stderr,
                    bytes.as_bytes(),
                    "saved diagnostic stderr bytes changed"
                );
            } else if !folded {
                assert_eq!(
                    shown,
                    format!("{verdict}\n{bytes}"),
                    "short stdout replay bytes changed"
                );
            }
            if folded {
                for line in payload.lines() {
                    assert!(
                        shown.contains(line),
                        "saved diagnostic block or recap missing: {shown}"
                    );
                }
                assert!(
                    shown.lines().count() < 100,
                    "ordinary output wall was not compacted"
                );
            }
        }
    }
}

#[test]
fn ansi_oxc_saved_ansi_error_reaches_verdict_and_compact_block() {
    saved_ansi_oxc_replay(
        "ansi-error",
        "\x1b[31mError\x1b[39m: Test timed out in 60000ms.\n",
        1,
        "FAILED — exit 1: 1 error, 0 warnings",
    );
}

#[test]
fn ansi_oxc_saved_synthetic_oxc_recap_reaches_verdict_and_compact_block() {
    // The Oxc-shaped warning replay is explicitly synthetic, not a project run.
    saved_ansi_oxc_replay("oxc-warning", "\x1b[33m⚠ eslint(no-unused-vars)\x1b[0m: fixture warning\nFound 0 errors and 1058 warnings in 3920 files (7.5s, 2 threads)\n", 0,
        "ok — exit 0, 1058 warnings");
}

#[test]
fn rust_error_field_source_keeps_regex_output_and_child_exit_status() {
    let workspace = fresh_workspace("rust-error-field-source");
    let source = "error: ClaudeErrorDetail {\n";
    let folded = format!(
        "{}{source}{}",
        "ordinary output\n".repeat(100),
        "ordinary tail\n".repeat(100)
    );
    for (payload, lifted) in [(source, false), (folded.as_str(), true)] {
        for exit in [0, 7] {
            let script = format!("printf '%s' \"$1\"; exit {exit}");
            let output = run(
                &workspace,
                &[
                    "bash-smart",
                    "-e",
                    "^error:",
                    "--",
                    "sh",
                    "-c",
                    &script,
                    "rust-field-fixture",
                    payload,
                ],
            );
            assert_eq!(output.status.code(), Some(exit));
            let shown = text(&output.stdout);
            let verdict = if exit == 0 {
                "ok — exit 0\n"
            } else {
                "FAILED — exit 7: 0 errors, 0 warnings\n"
            };
            assert!(shown.starts_with(verdict), "{shown}");
            assert!(
                shown.contains(source),
                "source-review bytes missing: {shown}"
            );
            if lifted {
                assert!(
                    shown.contains("101  error: ClaudeErrorDetail {"),
                    "regex lift missing from folded output: {shown}"
                );
            } else {
                assert_eq!(shown, format!("{verdict}{source}"));
            }
        }
    }
    let output = run(
        &workspace,
        &[
            "bash-smart",
            "--",
            "printf",
            "%s\\n",
            "error: compiler failed",
        ],
    );
    assert_eq!(output.status.code(), Some(0));
    assert!(text(&output.stdout).starts_with("ok — exit 0, 1 error"));
}

#[test]
fn cold_unavailable_daemon_does_not_materialize_embedded_model() {
    let workspace = fresh_workspace("cold-no-daemon");
    let fixture = workspace.repo.join("failed-output.txt");
    let output_lines = (0..128)
        .map(|i| {
            let name = (0..4)
                .map(|place| char::from(b'a' + ((i / 26usize.pow(place)) % 26) as u8))
                .collect::<String>();
            format!("fn source_{name}() {{ error.next_action(); }}\n")
        })
        .collect::<String>();
    std::fs::write(&fixture, output_lines).unwrap();
    let output = Command::new(bin())
        .current_dir(&workspace.repo)
        .env("GREPPY_STORE_DIR", &workspace.store)
        .env("GREPPY_SHARED_INFERENCE_ROOT", &workspace.store)
        .env_remove("GREPPY_TEST_SKIP_INFERENCE")
        .args([
            "bash-smart",
            "--",
            "sh",
            "-c",
            "cat \"$1\"; exit 1",
            "failed-log-fixture",
            fixture.to_str().expect("UTF-8 fixture path"),
        ])
        .output()
        .expect("run greppy");

    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stdout).starts_with("FAILED — exit 1"));
    assert!(
        !workspace.store.join("models").exists(),
        "daemon readiness probing must not extract embedded model assets"
    );
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn expand_id(stdout: &str) -> &str {
    let marker = "greppy expand ";
    let rest = stdout
        .split(marker)
        .nth(1)
        .unwrap_or_else(|| panic!("missing expand command in:\n{stdout}"));
    rest.split_whitespace().next().unwrap()
}

#[test]
fn expand_global_window_is_deterministic_and_owns_truthful_continuation_metadata() {
    let workspace = fresh_workspace("expand-window");
    let raw = run(
        &workspace,
        &[
            "bash-smart",
            "--",
            "sh",
            "-c",
            "for i in $(seq 1300); do echo line $i; done",
        ],
    );
    assert_eq!(raw.status.code(), Some(0));
    let id = expand_id(&text(&raw.stdout)).to_string();
    let expand = || {
        command(&workspace)
            .args([
                "--offset",
                "20",
                "--limit",
                "200",
                "--max-bytes",
                "30000",
                "expand",
                &id,
                "--json",
            ])
            .output()
            .unwrap()
    };

    let first = expand();
    let replay = expand();
    assert_eq!(first.status.code(), Some(0), "{}", text(&first.stderr));
    let page: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    let replay_page: serde_json::Value = serde_json::from_slice(&replay.stdout).unwrap();
    for key in [
        "stream",
        "content_sha256",
        "start_line",
        "end_line",
        "requested_offset",
        "skipped_lines",
        "raw_bytes",
        "raw_line_hex",
    ] {
        assert_eq!(page[key], replay_page[key], "unstable replay field {key}");
    }
    assert_eq!(page["requested_offset"], 20);
    assert_eq!(page["skipped_lines"], 20);
    assert!(page["raw_line_hex"].as_array().unwrap().len() <= 200);
    assert!(page.get("truncated").is_none(), "{page}");
    assert!(page.get("total").is_none(), "{page}");
    assert!(page["next"]["id"].as_str().is_some(), "{page}");
    let retry = page["next"]["command"].as_str().unwrap();
    assert!(
        retry.contains("--json")
            && retry.contains("--limit 200")
            && retry.contains("--max-bytes 30000"),
        "continuation must retain its output contract: {retry}"
    );
    assert_eq!(page["next"]["line"], page["end_line"].as_u64().unwrap() + 1);
    assert!(first.stdout.len() <= 30_000, "{}", first.stdout.len());

    for budget in ["3000", "4096"] {
        let bounded = command(&workspace)
            .args(["expand", &id, "--json", "--max-bytes", budget])
            .output()
            .unwrap();
        assert_eq!(bounded.status.code(), Some(0), "{}", text(&bounded.stderr));
        assert!(
            bounded.stdout.len() <= budget.parse::<usize>().unwrap(),
            "budget={budget}, actual={}",
            bounded.stdout.len()
        );
        let bounded: serde_json::Value = serde_json::from_slice(&bounded.stdout).unwrap();
        assert!(bounded["raw_line_hex"]
            .as_array()
            .is_some_and(|lines| !lines.is_empty()));
        assert!(bounded["next"]["id"].as_str().is_some());
    }

    let follow = |next: &serde_json::Value| {
        command(&workspace)
            .args(["expand", next["id"].as_str().unwrap(), "--json"])
            .output()
            .unwrap()
    };
    let next_a = follow(&page["next"]);
    let next_b = follow(&replay_page["next"]);
    assert_eq!(next_a.status.code(), Some(0), "{}", text(&next_a.stderr));
    assert_eq!(next_b.status.code(), Some(0), "{}", text(&next_b.stderr));
    let next_a: serde_json::Value = serde_json::from_slice(&next_a.stdout).unwrap();
    let next_b: serde_json::Value = serde_json::from_slice(&next_b.stdout).unwrap();
    assert_eq!(next_a["start_line"], page["next"]["line"]);
    assert_eq!(next_b["start_line"], replay_page["next"]["line"]);
    assert_eq!(next_a["end_line"], next_b["end_line"]);
    assert_eq!(next_a["raw_line_hex"], next_b["raw_line_hex"]);

    let too_small = command(&workspace)
        .args(["expand", &id, "--json", "--max-bytes", "100"])
        .output()
        .unwrap();
    assert_eq!(too_small.status.code(), Some(64));
    assert!(too_small.stdout.is_empty(), "{}", text(&too_small.stdout));
    assert!(text(&too_small.stderr).contains("2048-byte JSON metadata minimum"));
    assert!(!text(&too_small.stderr).contains("total: 0"));
    std::fs::remove_dir_all(&workspace.base).unwrap();
}

#[test]
fn raw_output_continuations_and_missing_handles_never_prepare_a_code_index() {
    let workspace = fresh_workspace("expand-no-index");
    let marker = workspace.base.join("gate-was-called");
    let gate = workspace.base.join("deny-heavy.py");
    std::fs::write(&gate, format!("import pathlib, sys\npathlib.Path({:?}).write_text('called')\nprint('Capacity gate: expand fixture denied', file=sys.stderr)\nsys.exit(75)\n", marker.to_str().unwrap())).unwrap();
    let raw = run(
        &workspace,
        &[
            "bash-smart",
            "--",
            "sh",
            "-c",
            "for i in $(seq 1300); do echo line $i; done",
        ],
    );
    assert_eq!(raw.status.code(), Some(0));
    let mut id = expand_id(&text(&raw.stdout)).to_string();
    std::fs::write(workspace.repo.join("source.rs"), "fn changed() {}\n").unwrap();
    let mut lines = Vec::new();
    let mut pages = 0;
    loop {
        let output = command(&workspace)
            .args(["expand", &id, "--json"])
            .env("GREPPY_AUTO_REINDEX", "1")
            .env("GREPPY_HEAVY_GATE", &gate)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
        let page: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(page["kind"], "bash-smart");
        for raw in page["raw_line_hex"].as_array().unwrap() {
            let hex = raw.as_str().unwrap();
            let bytes: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect();
            lines.push(String::from_utf8(bytes).unwrap());
        }
        pages += 1;
        match page["next"]["id"].as_str() {
            Some(next) => {
                assert_ne!(next, id);
                id = next.to_string();
            }
            None => {
                assert_eq!(
                    page["exhausted"], true,
                    "the final nonempty page must declare completion"
                );
                break;
            }
        }
        assert!(pages < 10, "continuation did not advance");
    }
    assert!(pages >= 3);
    assert_eq!(
        lines.concat(),
        (22..=1270)
            .map(|i| format!("line {i}\n"))
            .collect::<String>()
    );
    for json in [false, true] {
        let mut cmd = command(&workspace);
        cmd.args(["expand", "0000000000000000"])
            .env("GREPPY_AUTO_REINDEX", "1")
            .env("GREPPY_HEAVY_GATE", &gate);
        if json {
            cmd.args(["--json", "--max-bytes", "128"]);
        }
        let output = cmd.output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{}", text(&output.stderr));
        if json {
            let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(value["status"], "expand_handle_not_found");
            assert!(value["next"]["command"]
                .as_str()
                .unwrap()
                .contains("--root ORIGINAL_PROJECT"));
            assert!(value["store_path"]
                .as_str()
                .unwrap()
                .contains(workspace.store.to_str().unwrap()));
            assert!(value.get("total_exact").is_none() && value.get("results").is_none());
        } else {
            assert!(text(&output.stdout).contains("--root ORIGINAL_PROJECT"));
        }
    }
    assert!(
        !marker.exists(),
        "saved logs and missing handles must never invoke indexing admission"
    );
}

#[test]
fn javascript_exception_headers_preserve_exit_count_and_stream_bytes() {
    for class in [
        "SyntaxError",
        "TypeError",
        "ReferenceError",
        "RangeError",
        "URIError",
        "EvalError",
        "AggregateError",
        "InternalError",
    ] {
        for stream in ["stdout", "stderr"] {
            let workspace = fresh_workspace("javascript-exception");
            let diagnostic = format!("{class}: diagnostic probe\n    at fixture.js:1:7\n");
            let redirect = if stream == "stderr" { " >&2" } else { "" };
            let script = format!("printf '%s' '{diagnostic}'{redirect}; exit 1");
            let output = run(&workspace, &["bash-smart", "--", "sh", "-c", &script]);
            assert_eq!(output.status.code(), Some(1));
            let verdict = "FAILED — exit 1: 1 error, 0 warnings\n";
            if stream == "stdout" {
                assert_eq!(text(&output.stdout), format!("{verdict}{diagnostic}"));
                assert!(output.stderr.is_empty());
            } else {
                assert_eq!(text(&output.stdout), verdict);
                assert_eq!(output.stderr, diagnostic.as_bytes());
            }
        }
    }
}

#[test]
fn oversized_single_line_keeps_failure_and_exact_raw_log_recovery() {
    for stream in ["stdout", "stderr"] {
        let workspace = fresh_workspace(&format!("long-line-{stream}"));
        let script = format!(
            "{{ printf 'data:text/javascript;base64,'; head -c 160000 /dev/zero | tr '\\000' A; printf ':1:7\\nError: long-line-probe\\n'; }} {}; exit 1",
            if stream == "stderr" { ">&2" } else { "" },
        );
        let output = run(&workspace, &["bash-smart", "--", "sh", "-c", &script]);
        assert_eq!(output.status.code(), Some(1));
        assert!(
            output.stdout.len() + output.stderr.len() < 12_000,
            "one long line bypassed the preview bound: stdout={} stderr={}",
            output.stdout.len(),
            output.stderr.len()
        );
        let rendered = format!("{}{}", text(&output.stdout), text(&output.stderr));
        assert!(rendered.contains("Error: long-line-probe"));
        assert!(rendered.contains("bytes omitted; full line in raw log"));
        let path_json = rendered
            .split("raw log ")
            .nth(1)
            .unwrap()
            .split("; read with greppy read-file")
            .next()
            .unwrap();
        let path: String = serde_json::from_str(path_json).unwrap();
        let expected = format!(
            "data:text/javascript;base64,{}:1:7\nError: long-line-probe\n",
            "A".repeat(160_000)
        );
        assert_eq!(std::fs::read(path).unwrap(), expected.as_bytes());
    }
}

#[test]
fn output_over_head_cap_preserves_child_exit_and_raw_log() {
    let workspace = fresh_workspace("over-head-cap");
    let output = run(
        &workspace,
        &[
            "bash-smart",
            "--",
            "sh",
            "-c",
            "head -c 33554433 /dev/zero | tr '\\000' x; exit 7",
        ],
    );
    assert_eq!(output.status.code(), Some(7));
    let stdout = text(&output.stdout);
    assert!(stdout.starts_with("FAILED — exit 7: 0 errors, 0 warnings\n"));
    assert!(output.stdout.len() < 12_000);
    let path_json = stdout
        .split("raw log ")
        .nth(1)
        .unwrap()
        .split("; read with greppy read-file")
        .next()
        .unwrap();
    let path: String = serde_json::from_str(path_json).unwrap();
    let raw = std::fs::read(path).unwrap();
    assert_eq!(raw.len(), 33_554_433);
    assert!(raw.iter().all(|byte| *byte == b'x'));
}

#[test]
fn short_output_follows_verdict_and_exit_code_passes_through() {
    let workspace = fresh_workspace("short");
    let output = run(
        &workspace,
        &[
            "bash-smart",
            "--",
            "sh",
            "-c",
            "printf 'out\\n'; printf 'err\\n' >&2; exit 3",
        ],
    );

    assert_eq!(output.status.code(), Some(3));
    assert_eq!(
        output.stdout,
        b"FAILED \xe2\x80\x94 exit 3: 0 errors, 0 warnings\nout\n"
    );
    assert_eq!(output.stderr, b"err\n");
}

#[test]
fn short_regex_matches_are_printed_once_with_original_stream_bytes() {
    let workspace = fresh_workspace("short-regex-once");
    for count in [1, 10] {
        for redirect in ["", " >&2"] {
            let script = format!(
                "i=0; while [ \"$i\" -lt {count} ]; do printf '{{\"trial\":\"x\"}}\\r\\n'{redirect}; i=$((i+1)); done"
            );
            let output = run(
                &workspace,
                &["bash-smart", "-e", "\"trial\"", "--", "sh", "-c", &script],
            );
            assert_eq!(output.status.code(), Some(0));
            let expected = "{\"trial\":\"x\"}\r\n".repeat(count);
            let mut stdout = b"ok \xe2\x80\x94 exit 0\n".to_vec();
            if redirect.is_empty() {
                stdout.extend_from_slice(expected.as_bytes());
                assert!(output.stderr.is_empty());
            } else {
                assert_eq!(output.stderr, expected.as_bytes());
            }
            assert_eq!(output.stdout, stdout);
        }
    }
}

#[test]
fn silent_long_running_child_emits_bounded_liveness_heartbeats() {
    let workspace = fresh_workspace("heartbeat");
    let output = command(&workspace)
        .env("GREPPY_BASH_SMART_HEARTBEAT_MS", "25")
        .args([
            "bash-smart",
            "--",
            "sh",
            "-c",
            "printf 'Blocking waiting for file lock on package cache\\n' >&2; sleep 0.12",
        ])
        .output()
        .expect("run greppy heartbeat fixture");
    let stderr = text(&output.stderr);

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, b"ok \xe2\x80\x94 exit 0\n");
    assert!(
        stderr.contains("bash-smart: still waiting for the command")
            && stderr.contains("pid=")
            && stderr
                .contains("latest child output: Blocking waiting for file lock on package cache"),
        "stderr={stderr:?}"
    );
}

#[test]
fn node_zero_failure_summary_preserves_bytes_and_child_status() {
    let workspace = fresh_workspace("node-zero-failures");
    let summary = "SUMMARY {\"success\":true,\"failed\":0}\npass 60\nfail 0\n";
    for exit in [0, 7] {
        for redirect in ["", " >&2"] {
            let script = format!("printf '%s' '{summary}'{redirect}; exit {exit}");
            let output = run(
                &workspace,
                &[
                    "bash-smart",
                    "-e",
                    "^fail |SUMMARY",
                    "--",
                    "sh",
                    "-c",
                    &script,
                ],
            );
            assert_eq!(output.status.code(), Some(exit));
            let verdict = if exit == 0 {
                "ok — exit 0\n"
            } else {
                "FAILED — exit 7: 0 errors, 0 warnings\n"
            };
            if redirect.is_empty() {
                assert_eq!(text(&output.stdout), format!("{verdict}{summary}"));
                assert!(output.stderr.is_empty());
            } else {
                assert_eq!(text(&output.stdout), verdict);
                assert_eq!(output.stderr, summary.as_bytes());
            }
        }
    }
}

#[test]
fn aapt_xml_tree_preserves_bytes_and_child_status_without_false_errors() {
    let workspace = fresh_workspace("aapt-xml");
    let xml = "E: manifest (line=1)\n  A: package=example\n  E: uses-sdk (line=2)\n";
    for exit in [0, 7] {
        for redirect in ["", " >&2"] {
            let script = format!("printf '%s' '{xml}'{redirect}; exit {exit}");
            let output = run(&workspace, &["bash-smart", "--", "sh", "-c", &script]);
            assert_eq!(output.status.code(), Some(exit));
            let verdict = if exit == 0 {
                "ok — exit 0\n"
            } else {
                "FAILED — exit 7: 0 errors, 0 warnings\n"
            };
            if redirect.is_empty() {
                assert_eq!(text(&output.stdout), format!("{verdict}{xml}"));
                assert!(output.stderr.is_empty());
            } else {
                assert_eq!(text(&output.stdout), verdict);
                assert_eq!(output.stderr, xml.as_bytes());
            }
        }
    }
    let failed = format!("printf '%s' '{xml}E: failed to load resource\n'; exit 7");
    let output = run(&workspace, &["bash-smart", "--", "sh", "-c", &failed]);
    assert_eq!(output.status.code(), Some(7));
    assert!(text(&output.stdout).starts_with("FAILED — exit 7: 1 error, 0 warnings\n"));
    assert!(text(&output.stdout).contains("E: failed to load resource"));
}

#[test]
fn node_assertion_error_counts_and_keeps_the_original_failure() {
    let workspace = fresh_workspace("node-assertion-error");
    let diagnostic =
        "AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:\n\n1 !== 2\n";
    for redirect in ["", " >&2"] {
        let script = format!("printf '%s' '{diagnostic}'{redirect}; exit 1");
        let output = run(&workspace, &["bash-smart", "--", "sh", "-c", &script]);
        assert_eq!(output.status.code(), Some(1));
        let verdict = "FAILED — exit 1: 1 error, 0 warnings\n";
        if redirect.is_empty() {
            assert_eq!(text(&output.stdout), format!("{verdict}{diagnostic}"));
            assert!(output.stderr.is_empty());
        } else {
            assert_eq!(text(&output.stdout), verdict);
            assert_eq!(output.stderr, diagnostic.as_bytes());
        }
    }
}

#[test]
fn eslint_stylish_locations_count_and_preserve_child_streams() {
    let workspace = fresh_workspace("eslint-stylish");
    let cases = [
        ("\n/project/e2e/mcp-crm-flow.mjs\n  148:49  error  Unsafe usage of ThrowStatement  no-unsafe-finally\n\n✖ 1 problem (1 error, 0 warnings)\n", 1, "FAILED — exit 1: 1 error, 0 warnings\n"),
        ("\n/project/probe.mjs\n  2:1  warning  Unused variable  no-unused-vars\n\n✖ 1 problem (0 errors, 1 warning)\n", 0, "ok — exit 0, 1 warning\n"),
        ("\n/project/probe.mjs\n  2:1  error  Unsafe finally  no-unsafe-finally\n  3:2  warning  Unused variable  no-unused-vars\n  4:1  error  Undefined name  no-undef\n\n✖ 3 problems (2 errors, 1 warning)\n", 1, "FAILED — exit 1: 2 errors, 1 warning\n"),
        ("148:49 error_count: 7\n148:49 warning_count: 8\n148:x error prose\n", 0, "ok — exit 0\n"),
    ];
    for (diagnostic, exit, verdict) in cases {
        for redirect in ["", " >&2"] {
            let script = format!("printf '%s' '{diagnostic}'{redirect}; exit {exit}");
            let output = run(&workspace, &["bash-smart", "--", "sh", "-c", &script]);
            assert_eq!(output.status.code(), Some(exit));
            if redirect.is_empty() {
                assert_eq!(text(&output.stdout), format!("{verdict}{diagnostic}"));
                assert!(output.stderr.is_empty());
            } else {
                assert_eq!(text(&output.stdout), verdict);
                assert_eq!(output.stderr, diagnostic.as_bytes());
            }
        }
    }
}

#[test]
fn lint_help_error_prose_preserves_bytes_and_child_status() {
    let workspace = fresh_workspace("lint-help-error-prose");
    let help = "Usage: vp lint [OPTIONS]\n  --max-warnings <COUNT>\n      error status if there are too many warning-level rule violations in\n      the checked files\n";
    for exit in [0, 7] {
        for redirect in ["", " >&2"] {
            let script = format!("printf '%s' '{help}'{redirect}; exit {exit}");
            let output = run(&workspace, &["bash-smart", "--", "sh", "-c", &script]);
            assert_eq!(output.status.code(), Some(exit));
            let verdict = if exit == 0 {
                "ok — exit 0\n"
            } else {
                "FAILED — exit 7: 0 errors, 0 warnings\n"
            };
            if redirect.is_empty() {
                assert_eq!(text(&output.stdout), format!("{verdict}{help}"));
                assert!(output.stderr.is_empty());
            } else {
                assert_eq!(text(&output.stdout), verdict);
                assert_eq!(output.stderr, help.as_bytes());
            }
        }
    }
}

#[test]
fn global_compiler_error_codes_are_lifted_from_long_output() {
    let workspace = fresh_workspace("global-compiler-error-codes");
    let errors = "error TS18003: No inputs were found in config file\nerror MSB1009: Project file does not exist.\n";
    let log = format!(
        "{}{errors}{}",
        "ordinary output\n".repeat(100),
        "ordinary tail\n".repeat(100)
    );
    for redirect in ["", " >&2"] {
        let script = format!("printf '%s' '{log}'{redirect}; exit 2");
        let output = run(&workspace, &["bash-smart", "--", "sh", "-c", &script]);
        assert_eq!(output.status.code(), Some(2));
        assert!(text(&output.stdout).starts_with("FAILED — exit 2: 2 errors, 0 warnings\n"));
        // Long-output diagnostic prefixes are emitted on stdout for both
        // origins; original stream bytes remain in the recovery payload.
        let diagnostics = text(&output.stdout);
        assert!(diagnostics.contains("error TS18003: No inputs were found in config file"));
        assert!(diagnostics.contains("error MSB1009: Project file does not exist."));
    }
}

#[test]
fn typescript_diagnostic_counts_one_error_and_preserves_exit_and_bytes() {
    let workspace = fresh_workspace("typescript-diagnostic");
    for redirect in ["", " >&2"] {
        let script = format!(
            "printf '%s\\n' 'example.ts(1,1): error TS2322: Type string is not assignable to type number.'{redirect}; exit 1"
        );
        let output = run(&workspace, &["bash-smart", "--", "sh", "-c", &script]);
        assert_eq!(output.status.code(), Some(1));
        let stdout = text(&output.stdout);
        assert!(
            stdout.starts_with("FAILED — exit 1: 1 error, 0 warnings\n"),
            "stdout={stdout}; stderr={}",
            text(&output.stderr)
        );
        let diagnostic =
            "example.ts(1,1): error TS2322: Type string is not assignable to type number.";
        let raw_stream = if redirect.is_empty() {
            &output.stdout
        } else {
            &output.stderr
        };
        assert!(text(raw_stream).lines().any(|line| line == diagnostic));
    }
}

#[test]
fn linter_rule_diagnostics_count_and_preserve_child_exit_and_stream_bytes() {
    let workspace = fresh_workspace("linter-rule-diagnostics");
    let diagnostics = concat!(
        "apps/server/src/workjet/sync/WorkjetSyncIpc.test.ts:2:1: error t3code(namespace-node-imports): Import node:net as a namespace named NodeNet.\n",
        "apps/server/src/workjet/sync/WorkjetSyncIpc.ts:3:1: error t3code(namespace-node-imports): Import node:fs as a namespace named NodeFs.\n",
        "apps/server/src/workjet/sync/WorkjetSyncIpc.ts:4:1: error t3code(namespace-node-imports): Import node:path as a namespace named NodePath.\n",
        "apps/server/src/workjet/sync/WorkjetSyncIpc.test.ts:5:1: error t3code(namespace-node-imports): Import node:os as a namespace named NodeOs.\n",
        "apps/server/src/workjet/sync/WorkjetSyncIpc.test.ts:6:1: error t3code(namespace-node-imports): Import node:test as a namespace named NodeTest.\n",
        "apps/server/src/workjet/sync/WorkjetSyncIpc.ts:9:3: error t3code(no-global-process-runtime): Use the node:process import.\n",
        "C:\\project files\\source.ts:12:4: warning eslint(no-unused-vars): Unused variable.\n",
        "example.ts:12:4: error_count: 7\n",
        "example.ts:x:y: error t3code(rule): Invalid location is not a diagnostic.\n",
        "example.ts:12:4: error mentioned in documentation: Not a rule identifier.\n",
    );
    for redirect in ["", " >&2"] {
        let script = format!("printf '%s' '{diagnostics}'{redirect}; exit 1");
        let output = run(&workspace, &["bash-smart", "--", "sh", "-c", &script]);
        assert_eq!(output.status.code(), Some(1));
        let verdict = "FAILED — exit 1: 6 errors, 1 warning\n";
        if redirect.is_empty() {
            assert_eq!(text(&output.stdout), format!("{verdict}{diagnostics}"));
            assert!(output.stderr.is_empty());
        } else {
            assert_eq!(text(&output.stdout), verdict);
            assert_eq!(output.stderr, diagnostics.as_bytes());
        }
    }
}

#[test]
fn lld_diagnostic_headers_preserve_child_exit_counts_and_bytes() {
    let workspace = fresh_workspace("lld-diagnostics");
    let cases = [
        (
            "ld.lld: error: undefined symbol: diagnostic_test\n",
            1,
            "FAILED — exit 1: 1 error, 0 warnings\n",
        ),
        (
            "ld.lld-14: error: undefined symbol: diagnostic_test\n",
            1,
            "FAILED — exit 1: 1 error, 0 warnings\n",
        ),
        (
            "ld.lld: warning: unused entry symbol\n",
            0,
            "ok — exit 0, 1 warning\n",
        ),
        (
            "ld.lld-14: warning: unused entry symbol\n",
            0,
            "ok — exit 0, 1 warning\n",
        ),
        (
            "ld.lld-14x: error: prose lookalike\n",
            1,
            "FAILED — exit 1: 0 errors, 0 warnings\n",
        ),
        (
            "ld.lld-: error: prose lookalike\n",
            1,
            "FAILED — exit 1: 0 errors, 0 warnings\n",
        ),
        (
            "ld.lld-14: error budget was exceeded\n",
            1,
            "FAILED — exit 1: 0 errors, 0 warnings\n",
        ),
    ];
    for (payload, exit, verdict) in cases {
        let script = format!("printf '%s' \"$1\" >&2; exit {exit}");
        let output = run(
            &workspace,
            &[
                "bash-smart",
                "--",
                "sh",
                "-c",
                &script,
                "lld-fixture",
                payload,
            ],
        );
        assert_eq!(output.status.code(), Some(exit), "child exit changed");
        assert_eq!(output.stdout, verdict.as_bytes(), "LLD verdict changed");
        assert_eq!(
            output.stderr,
            payload.as_bytes(),
            "raw child stderr changed"
        );
    }
}

#[test]
fn lld_diagnostic_blocks_survive_folded_output() {
    let workspace = fresh_workspace("lld-folded-expansion");
    let diagnostic =
        "ld.lld-14: error: undefined symbol: diagnostic_test\n    referenced by fixture.o\n";
    let payload = format!(
        "{}{diagnostic}{}",
        "ordinary progress\n".repeat(100),
        "ordinary progress\n".repeat(100)
    );
    let output = run(
        &workspace,
        &[
            "bash-smart",
            "--",
            "sh",
            "-c",
            "printf '%s' \"$1\" >&2; exit 1",
            "lld-folded-fixture",
            &payload,
        ],
    );
    assert_eq!(output.status.code(), Some(1), "child exit changed");
    let shown = text(&output.stdout);
    assert!(
        shown.starts_with("FAILED — exit 1: 1 error, 0 warnings\n"),
        "{shown}"
    );
    for line in diagnostic.lines() {
        assert!(shown.contains(line), "LLD raw block lost: {shown}");
    }
    let folded_stderr = text(&output.stderr);
    assert!(
        shown.lines().count() + folded_stderr.lines().count() < 100,
        "ordinary output wall was not compacted"
    );
    let expanded = run(&workspace, &["expand", expand_id(&folded_stderr)]);
    assert_eq!(
        expanded.status.code(),
        Some(0),
        "{}",
        text(&expanded.stderr)
    );
    assert!(expanded.stderr.is_empty());
    let expected_raw = format!(
        "{}{diagnostic}{}",
        "ordinary progress\n".repeat(79),
        "ordinary progress\n".repeat(39)
    );
    assert_eq!(
        expanded.stdout,
        expected_raw.as_bytes(),
        "focused LLD raw expansion changed"
    );
}

#[test]
fn compiler_diagnostic_counts_preserve_child_exit_and_raw_bytes() {
    let workspace = fresh_workspace("compiler-diagnostic");
    let diagnostics = "/example/header.h:41:8: error: #error \"incompatible headers\"\n/example/main.c:9: warning: unused variable\n";
    for redirect in ["", " >&2"] {
        let script = format!("printf '%s' '{diagnostics}'{redirect}; exit 2");
        let output = run(&workspace, &["bash-smart", "--", "sh", "-c", &script]);
        assert_eq!(output.status.code(), Some(2));
        let stdout = text(&output.stdout);
        assert!(
            stdout.starts_with("FAILED — exit 2: 1 error, 1 warning\n"),
            "stdout={stdout}; stderr={}",
            text(&output.stderr)
        );
        let raw_stream = if redirect.is_empty() {
            &output.stdout
        } else {
            &output.stderr
        };
        assert!(raw_stream.ends_with(diagnostics.as_bytes()));
        let combined = format!("{}{}", text(&output.stdout), text(&output.stderr));
        assert_eq!(
            combined.matches("#error \"incompatible headers\"").count(),
            1
        );
        assert_eq!(combined.matches("warning: unused variable").count(), 1);
    }
}

#[test]
fn cmake_diagnostic_verdict_preserves_child_exit_and_stream_bytes() {
    let workspace = fresh_workspace("cmake-diagnostic");
    let diagnostics = concat!(
        "CMake Error in sample/CMakeLists.txt:\n  Imported target includes non-existent path\n\n",
        "CMake Error at CMakeLists.txt:12 (find_package):\n  Missing package\n\n",
        "CMake Error:\n  Configuration failed\n\n",
        "CMake Error at CMakeLists.txt:20 (message):\n  Another failure\n\n",
        "CMake Warning:\n  Manually-specified variables were not used\n",
    );
    for redirect in ["", " >&2"] {
        let script = format!("printf '%s' '{diagnostics}'{redirect}; exit 1");
        let output = run(&workspace, &["bash-smart", "--", "sh", "-c", &script]);
        assert_eq!(output.status.code(), Some(1));
        let verdict = "FAILED — exit 1: 4 errors, 1 warning\n";
        if redirect.is_empty() {
            assert_eq!(text(&output.stdout), format!("{verdict}{diagnostics}"));
            assert!(output.stderr.is_empty());
        } else {
            assert_eq!(text(&output.stdout), verdict);
            assert_eq!(output.stderr, diagnostics.as_bytes());
        }
    }
}

#[test]
fn child_flags_after_delimiter_pass_through_unchanged() {
    let workspace = fresh_workspace("child-flag");
    let output = run(
        &workspace,
        &[
            "bash-smart",
            "--",
            "sh",
            "-c",
            "printf '%s\\n' \"$1\"",
            "child",
            "--target",
        ],
    );

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, b"ok \xe2\x80\x94 exit 0\n--target\n");
    assert!(output.stderr.is_empty());
}

#[test]
fn leading_environment_assignments_are_applied_to_the_child() {
    let workspace = fresh_workspace("leading-assignment");
    let output = run(
        &workspace,
        &[
            "bash-smart",
            "--",
            "GREPPY_BASH_SMART_ASSIGNMENT=works",
            "sh",
            "-c",
            "printf '%s\\n' \"$GREPPY_BASH_SMART_ASSIGNMENT\"",
        ],
    );

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, b"ok \xe2\x80\x94 exit 0\nworks\n");
    assert!(output.stderr.is_empty());
}

#[test]
fn unquoted_shell_syntax_is_rejected_with_actionable_guidance() {
    let workspace = fresh_workspace("unquoted-shell");
    let output = run(
        &workspace,
        &["bash-smart", "--", "cd", "repo", "&&", "printf", "ok"],
    );
    let stderr = text(&output.stderr);

    assert_eq!(output.status.code(), Some(64));
    assert!(
        stderr.contains("received unquoted shell syntax"),
        "stderr={stderr}"
    );
    assert!(
        stderr.contains("complete shell expression"),
        "stderr={stderr}"
    );
}

#[test]
fn quoted_pipeline_uses_pipefail_exit_status() {
    let workspace = fresh_workspace("pipeline-pipefail");
    let output = run(
        &workspace,
        &["bash-smart", "--", "sh -c 'exit 9' | tail -n 1"],
    );

    assert_eq!(output.status.code(), Some(9));
    assert!(
        output.stdout.starts_with(b"FAILED \xe2\x80\x94 exit 9"),
        "stdout={}",
        text(&output.stdout)
    );
}

#[test]
fn expansion_survives_completed_command_temp_cleanup() {
    let workspace = fresh_workspace("retention");
    let scratch = workspace.base.join("command-tmp");
    std::fs::create_dir_all(&scratch).unwrap();
    let output = command(&workspace)
        .env("TMPDIR", &scratch)
        .args([
            "bash-smart",
            "--",
            "sh",
            "-c",
            "for i in $(seq 200); do echo line $i; done",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    let shown = text(&output.stdout);
    let id = expand_id(&shown);
    std::fs::remove_dir_all(&scratch).unwrap();
    let expanded = run(&workspace, &["expand", id]);
    assert!(expanded.status.success(), "{}", text(&expanded.stdout));
    let expected = (22..=170)
        .map(|line| format!("line {line}\n"))
        .collect::<String>();
    assert_eq!(expanded.stdout, expected.as_bytes());
}

#[test]
fn long_output_has_head_gap_tail_and_expandable_raw_middle() {
    let workspace = fresh_workspace("long");
    let output = run(
        &workspace,
        &[
            "bash-smart",
            "--",
            "sh",
            "-c",
            "for i in $(seq 200); do echo line $i; done",
        ],
    );
    let stdout = text(&output.stdout);
    let stderr = text(&output.stderr);

    assert_eq!(output.status.code(), Some(0), "stderr={stderr}");
    assert!(stderr.is_empty(), "{stderr}");

    let id = expand_id(&stdout);
    let expected = std::iter::once("ok — exit 0\n".to_string())
        .chain((1..=21).map(|line| format!("line {line}\n")))
        .chain(std::iter::once(format!(
            "… lines 22-170 (149 collapsed `line …` repeats) — greppy expand {id}\n"
        )))
        .chain((171..=200).map(|line| format!("line {line}\n")))
        .collect::<String>();
    assert_eq!(stdout, expected);
    assert_eq!(
        stdout.lines().filter(|line| line.starts_with('…')).count(),
        1,
        "{stdout}"
    );

    let expanded = run(&workspace, &["expand", id]);
    assert_eq!(expanded.status.code(), Some(0));
    assert!(expanded.stderr.is_empty(), "{}", text(&expanded.stderr));
    let expected_expanded = (22..=170)
        .map(|line| format!("line {line}\n"))
        .collect::<String>();
    assert_eq!(expanded.stdout, expected_expanded.as_bytes());
    assert_eq!(text(&expanded.stdout).lines().count(), 149);

    // Handles are scoped to the source repository even when the store base is
    // shared. A root mistake must offer recovery without claiming expiry.
    let wrong_root = fresh_workspace("expand-wrong-root");
    let missing = command(&workspace)
        .current_dir(&wrong_root.repo)
        .args(["expand", id])
        .output()
        .expect("expand from another root");
    assert_eq!(missing.status.code(), Some(1));
    assert!(text(&missing.stdout).contains("--root ORIGINAL_PROJECT"));
    let recovered = command(&workspace)
        .current_dir(&wrong_root.repo)
        .args([
            "expand",
            id,
            "--root",
            workspace.repo.to_str().expect("UTF-8 root"),
        ])
        .output()
        .expect("recover expand with original root");
    assert_eq!(recovered.status.code(), Some(0));
    assert_eq!(recovered.stdout, expected_expanded.as_bytes());
}

#[test]
fn repeated_middle_is_collapsed_arithmetically() {
    let workspace = fresh_workspace("collapse");
    let output = run(
        &workspace,
        &["bash-smart", "--", "sh", "-c", "yes hello | head -300"],
    );
    let stdout = text(&output.stdout);

    assert_eq!(output.status.code(), Some(0));
    assert!(output.stderr.is_empty(), "{}", text(&output.stderr));

    let id = expand_id(&stdout);
    let expected = format!(
        "ok — exit 0\n{}… lines 22-270 (249 collapsed `hello` repeats) — greppy expand {id}\n{}",
        "hello\n".repeat(21),
        "hello\n".repeat(30)
    );
    assert_eq!(stdout, expected);
    assert_eq!(
        stdout.lines().filter(|line| line.starts_with('…')).count(),
        1,
        "{stdout}"
    );

    let expanded = run(&workspace, &["expand", id]);
    assert_eq!(expanded.status.code(), Some(0));
    assert!(expanded.stderr.is_empty(), "{}", text(&expanded.stderr));
    assert_eq!(expanded.stdout, "hello\n".repeat(249).as_bytes());
    assert_eq!(text(&expanded.stdout).lines().count(), 249);
}

#[test]
fn disjoint_array_values_have_gap_markers_before_each_retained_jump() {
    let workspace = fresh_workspace("array-provenance");
    let mut raw = "head\n".repeat(20);
    for (label, base) in [("first", 100), ("second", 200), ("third", 300)] {
        raw.push_str(&format!("  \"{label}\": [\n"));
        for n in 1..=10 {
            raw.push_str(&format!("    0.{:018},\n", base + n));
        }
        raw.push_str("  ],\n");
    }
    raw.push_str(&"tail\n".repeat(30));
    let output = run(&workspace, &["bash-smart", "--", "printf", "%s", &raw]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = text(&output.stdout);
    let first = stdout
        .find("0.000000000000000101,")
        .expect("first representative");
    let second = stdout
        .find("0.000000000000000201,")
        .expect("second representative");
    let third = stdout
        .find("0.000000000000000301,")
        .expect("third representative");
    assert!(first < second && second < third, "{stdout}");
    assert!(
        stdout[first..second].contains("… lines "),
        "first and second arrays were stitched: {stdout}"
    );
    assert!(
        stdout[second..third].contains("… lines "),
        "second and third arrays were stitched: {stdout}"
    );
    let expanded = run(&workspace, &["expand", expand_id(&stdout)]);
    assert_eq!(expanded.status.code(), Some(0));
    let expected = raw
        .lines()
        .enumerate()
        .filter(|(i, _)| (20..56).contains(i) && ![21, 33, 45].contains(i))
        .map(|(_, line)| format!("{line}\n"))
        .collect::<String>();
    assert_eq!(expanded.stdout, expected.as_bytes());
}

#[test]
fn signal_forwards_to_child_group_and_keeps_expandable_partial_output() {
    let workspace = fresh_workspace("signal");
    let _ = command(&workspace)
        .args(["bash-smart", "--", "true"])
        .output()
        .expect("warmup bash-smart");

    let child_pid_path = workspace.base.join("child.pid");
    // Creation of a redirected file precedes its write. Publish the complete
    // PID by same-directory rename so exists() cannot expose an empty receipt.
    // Pass the path as argv, including when TMPDIR contains spaces.
    let script = "set -eu; printf '%s\\n' \"$$\" > \"$1.tmp\"; mv \"$1.tmp\" \"$1\"; \
        i=1; while [ $i -le 100000 ]; do echo line $i; i=$((i + 1)); sleep 0.01; done";
    let greppy = command(&workspace)
        .args(["bash-smart", "--", "sh", "-c", script, "greppy-signal-test"])
        .arg(&child_pid_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn signal bash-smart");

    let deadline = Instant::now() + Duration::from_secs(30);
    while !child_pid_path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let child_pid = std::fs::read_to_string(&child_pid_path)
        .expect("child pid file")
        .trim()
        .parse::<i32>()
        .expect("numeric child pid");
    std::thread::sleep(Duration::from_millis(150));
    // From the signal on: how long a busy machine takes to start the two
    // processes says nothing about how fast the signal ends them.
    let signalled = Instant::now();
    assert_eq!(unsafe { libc::kill(greppy.id() as i32, libc::SIGINT) }, 0);

    let output = greppy
        .wait_with_output()
        .expect("wait for signal bash-smart");
    let stdout = text(&output.stdout);
    let stderr = text(&output.stderr);
    let took = signalled.elapsed();
    assert!(took < Duration::from_secs(2), "{took:?} {stderr}");
    assert_eq!(output.status.code(), Some(130), "stderr={stderr}");
    assert_eq!(
        stdout.lines().next(),
        Some("FAILED — exit 130: 0 errors, 0 warnings (SIGINT)")
    );
    assert!(stdout.contains("line 1\n"), "{stdout}");
    let id = expand_id(&stdout);
    assert!(
        stderr.contains("bash-smart: interrupted by signal 2; partial output stored as"),
        "{stderr}"
    );

    let expanded = run(&workspace, &["expand", id]);
    assert_eq!(expanded.status.code(), Some(0));
    assert!(text(&expanded.stdout).contains("line "));

    let deadline = Instant::now() + Duration::from_secs(1);
    while unsafe { libc::kill(-child_pid, 0) } == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        unsafe { libc::kill(-child_pid, 0) },
        -1,
        "child process group {child_pid} survived"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

#[test]
fn timeout_kills_descendants_and_marks_partial_unterminated_output() {
    let workspace = fresh_workspace("timeout");
    // Warm the store first, unmeasured: a cold first run pays ~12s of
    // initialization, which would drown the kill-promptness measurement.
    let _ = command(&workspace)
        .args(["bash-smart", "--", "true"])
        .output()
        .expect("warmup bash-smart");
    let started = Instant::now();
    let output = command(&workspace)
        .env("GREPPY_BASH_SMART_TIMEOUT_MS", "5000")
        .args(["bash-smart", "--", "sh", "-c", "printf partial; sleep 30"])
        .output()
        .expect("run timed bash-smart");
    let stdout = text(&output.stdout);
    let stderr = text(&output.stderr);

    // The contract: the 5s timeout preempts the child's 30s sleep after the
    // shell has had enough time to publish its unterminated partial output. The
    // budget covers process startup and store open too. The embedded-asset
    // binary can take many seconds to page in on a loaded host; 25s still
    // proves preemption because an un-killed child sleeps for 30s after that
    // same startup cost.
    assert!(
        started.elapsed() < Duration::from_secs(25),
        "kill took {:?} — the timeout did not preempt the child's sleep",
        started.elapsed()
    );
    assert_eq!(output.status.code(), Some(137), "stderr={stderr}");
    assert!(
        stdout.starts_with("FAILED — exit 137: 0 errors, 0 warnings (timeout)\npartial\n"),
        "{stdout}"
    );
    assert!(stdout.contains("greppy expand "), "{stdout}");
    assert!(
        stderr.contains("bash-smart: partial output ends with an unterminated line\n"),
        "{stderr}"
    );
    assert!(
        stderr.contains("bash-smart: timed out after 5000 ms;"),
        "{stderr}"
    );
}

#[test]
fn active_index_writer_never_blocks_command_execution() {
    let workspace = fresh_workspace("writer-independent");
    std::fs::write(workspace.repo.join("lib.rs"), "pub fn marker() {}\n").unwrap();
    let ready = workspace.base.join("index-writer-ready");
    let mut index = command(&workspace)
        .env("GREPPY_TEST_INDEX_FAILPOINT", "after-temp-before-publish")
        .env("GREPPY_TEST_INDEX_FAILPOINT_READY", &ready)
        .env("GREPPY_TEST_INDEX_FAILPOINT_HOLD_MS", "120000")
        .args(["index", "."])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn held index writer");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready.exists() {
        if let Some(status) = index.try_wait().expect("poll held index writer") {
            panic!("index writer exited before its hold point: {status}");
        }
        assert!(Instant::now() < deadline, "index writer never became ready");
        std::thread::sleep(Duration::from_millis(25));
    }

    let started = Instant::now();
    let output = run(
        &workspace,
        &["bash-smart", "--", "sh", "-c", "printf ran > command-ran"],
    );
    let elapsed = started.elapsed();
    let long_output = run(
        &workspace,
        &[
            "bash-smart",
            "--",
            "sh",
            "-c",
            "i=0; while [ $i -lt 500 ]; do printf 'test case_%s ... ok\\n' \"$i\"; printf 'detail case_%s\\n' \"$i\" >&2; i=$((i+1)); done",
        ],
    );
    let _ = index.kill();
    let _ = index.wait();

    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr={}",
        text(&output.stderr)
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "bash-smart waited on the graph writer for {elapsed:?}"
    );
    assert_eq!(
        std::fs::read(workspace.repo.join("command-ran")).unwrap(),
        b"ran"
    );
    assert!(
        text(&output.stderr)
            .contains("index writer active; command execution continues without expansion storage"),
        "stderr={}",
        text(&output.stderr)
    );
    assert_eq!(long_output.status.code(), Some(0), "{long_output:?}");
    for (bytes, expected) in [
        (
            &long_output.stdout,
            (0..500)
                .map(|i| format!("test case_{i} ... ok\n"))
                .collect::<String>(),
        ),
        (
            &long_output.stderr,
            (0..500)
                .map(|i| format!("detail case_{i}\n"))
                .collect::<String>(),
        ),
    ] {
        let rendered = text(bytes);
        assert!(
            rendered.lines().count() < 100,
            "uncompressed output: {rendered}"
        );
        assert!(
            !rendered.contains("greppy expand "),
            "invented pack ID: {rendered}"
        );
        let path_json = rendered
            .split("raw log ")
            .nth(1)
            .and_then(|s| s.split("; read with greppy read-file").next())
            .unwrap_or_else(|| panic!("missing raw-log recovery: {rendered}"));
        let path: String = serde_json::from_str(path_json).expect("quoted spool path");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    }
}

#[test]
fn timeout_reaps_pipe_holding_descendant_after_leader_exits_successfully() {
    let workspace = fresh_workspace("exited-leader-timeout");
    let _ = run(&workspace, &["bash-smart", "--", "true"]);
    let started = Instant::now();
    let output = command(&workspace)
        .env("GREPPY_BASH_SMART_TIMEOUT_MS", "1000")
        .args(["bash-smart", "--", "python3", "-c",
            "import subprocess;p=subprocess.Popen(['sleep','30']);open('owned-child.pid','w').write(str(p.pid))"])
        .output().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "output drain ignored deadline"
    );
    assert_eq!(output.status.code(), Some(137), "{}", text(&output.stderr));
    assert!(text(&output.stdout).starts_with("FAILED — exit 137:"));
    assert!(text(&output.stderr).contains("timed out after 1000 ms"));
    let pid: i32 = std::fs::read_to_string(workspace.repo.join("owned-child.pid"))
        .unwrap()
        .parse()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while unsafe { libc::kill(pid, 0) } == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_ne!(
        unsafe { libc::kill(pid, 0) },
        0,
        "output-holding descendant survived"
    );
}

fn retained_artifacts(root: &std::path::Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name.contains('-') && (name.ends_with(".stdout") || name.ends_with(".stderr")) {
                found.push(path);
            }
        }
    }
    found
}

#[test]
fn short_verbatim_output_is_not_retained() {
    let workspace = fresh_workspace("short-no-retain");
    let output = run(
        &workspace,
        &["bash-smart", "--", "sh", "-c", "printf 'hi\\n'"],
    );
    let stdout = text(&output.stdout);
    assert!(stdout.contains("hi"), "{stdout}");
    assert!(!stdout.contains("greppy expand "), "{stdout}");
    assert!(
        retained_artifacts(&workspace.store).is_empty(),
        "verbatim short runs must not publish expand captures"
    );
}

#[test]
fn empty_stdout_does_not_print_a_partial_output_line() {
    let workspace = fresh_workspace("empty-stdout");
    let output = run(
        &workspace,
        &[
            "bash-smart",
            "--",
            "sh",
            "-c",
            "i=0; while [ $i -lt 100 ]; do printf 'err %s\\n' \"$i\" >&2; i=$((i+1)); done",
        ],
    );
    let stdout = text(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    assert!(stdout.starts_with("ok — exit 0"), "{stdout}");
    assert!(!stdout.contains("partial output"), "{stdout}");
    assert!(!stdout.contains("greppy expand "), "{stdout}");
}

#[test]
fn retention_failure_prints_one_stderr_notice() {
    let workspace = fresh_workspace("retain-notice");
    let output = command(&workspace)
        .env("GREPPY_TEST_RETAINED_QUOTA_BYTES", "1")
        .env("GREPPY_TEST_RETAINED_MAX_FILES", "8")
        .args([
            "bash-smart",
            "--",
            "sh",
            "-c",
            "i=0; while [ $i -lt 50 ]; do printf 'out %s\\n' \"$i\"; printf 'err %s\\n' \"$i\" >&2; i=$((i+1)); done",
        ])
        .output()
        .expect("run greppy");
    let stdout = text(&output.stdout);
    let stderr = text(&output.stderr);
    let notice = "greppy: output not retained (";
    assert_eq!(stderr.matches(notice).count(), 1, "{stderr}");
    assert!(
        stderr.contains("); expand ids unavailable for this run"),
        "{stderr}"
    );
    assert!(!stdout.contains("greppy expand "), "{stdout}");
    assert!(!stderr.contains("greppy expand "), "{stderr}");
    assert!(stdout.contains("raw log "), "{stdout}");
}
