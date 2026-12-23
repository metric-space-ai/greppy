//! `greppy web` CLI wiring. Does not require JavaScript engines.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
#[test]
fn runtime_stop_reports_observed_state_without_weakening_ownership() {
    use greppy::{generate_attach_token, give_child_attach_token};
    use greppy_web_client::{Request, RuntimeStatusProbe, StatusProbeError};
    use std::os::unix::process::CommandExt;

    // The Native driver supplies its exact just-built image. A random cached
    // optional binary must not silently select this physical contract.
    let Some(runtime) = std::env::var_os("GREPPY_WEB_RUNTIME")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_file())
    else {
        eprintln!("skipping physical stop proof: explicit native runtime is not provided");
        return;
    };
    let run_id = format!(
        "run_stop_receipt_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    fn control(
        runtime: &std::path::Path,
        run_id: &str,
        action: &str,
        capability: Option<&str>,
    ) -> (i32, serde_json::Value) {
        let mut command = Command::new(bin());
        command
            .args(["web", "runtime", action, "--json"])
            .env("GREPPY_RUN_ID", run_id)
            .env("GREPPY_WEB_RUNTIME", runtime)
            .env_remove("GREPPY_WEB_ATTACH")
            .env_remove("GREPPY_WEB_RUNTIME_DIST")
            .env_remove("GREPPY_WEB_FIXTURE_URL")
            .stdin(Stdio::null());
        let hold = capability.map(|token| give_child_attach_token(&mut command, token).unwrap());
        let output = command.output().expect("public runtime control");
        drop(hold);
        let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
            panic!(
                "invalid {action} JSON: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (output.status.code().unwrap_or(1), value)
    }
    // Ask the public CLI for its endpoint: its identity also includes the
    // resolved repository root, not just the run ID and runtime image.
    let (code, initial) = control(&runtime, &run_id, "status", None);
    assert_eq!(code, 0, "endpoint discovery failed: {initial}");
    assert_eq!(initial["status"], "ok");
    assert_eq!(initial["result"]["running"], false);
    assert_eq!(initial["result"]["run_id"], run_id);
    let socket = std::path::PathBuf::from(
        initial["result"]["socket"]
            .as_str()
            .expect("public status must name its socket"),
    );
    assert!(
        !socket.exists(),
        "new private runtime endpoint already exists"
    );
    let token = generate_attach_token().expect("private test capability");
    let mut command = Command::new(&runtime);
    command
        .args(["--socket", socket.to_str().unwrap(), "--run-id", &run_id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .process_group(0);
    let hold = give_child_attach_token(&mut command, &token).expect("official attach provider");
    let child = command.spawn().expect("owned actual native supervisor");
    drop(hold);

    struct OwnedRuntime {
        child: std::process::Child,
        socket: std::path::PathBuf,
        run_id: String,
        token: String,
    }
    impl Drop for OwnedRuntime {
        fn drop(&mut self) {
            // Only this test's captured process group and in-memory capability.
            let mut request = Request::new(&self.run_id, "web.shutdown", serde_json::json!({}));
            request.capability = self.token.clone();
            let _ = greppy_web_client::unix_request(&self.socket, &request, Duration::from_secs(3));
            let until = Instant::now() + Duration::from_secs(5);
            while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            if matches!(self.child.try_wait(), Ok(None)) {
                let pid = self.child.id() as i32;
                // A still-unreaped direct child cannot have its PID reused.
                if unsafe { libc::getpgid(pid) } == pid {
                    unsafe {
                        libc::kill(-pid, libc::SIGTERM);
                    }
                } else {
                    let _ = self.child.kill();
                }
                let until = Instant::now() + Duration::from_secs(1);
                while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if matches!(self.child.try_wait(), Ok(None)) {
                    if unsafe { libc::getpgid(pid) } == pid {
                        unsafe {
                            libc::kill(-pid, libc::SIGKILL);
                        }
                    } else {
                        let _ = self.child.kill();
                    }
                    let _ = self.child.wait();
                }
            }
        }
    }
    let mut owned = OwnedRuntime {
        child,
        socket,
        run_id,
        token,
    };
    wait_unix_socket(&owned.socket, &mut owned.child, Duration::from_secs(60));
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        match greppy_web_client::probe_runtime_status(&owned.socket, &owned.run_id, &owned.token) {
            Ok(RuntimeStatusProbe::Ready(_)) => break,
            Ok(RuntimeStatusProbe::Starting)
            | Err(StatusProbeError::Starting)
            | Err(StatusProbeError::NotRunning) => {
                assert!(
                    Instant::now() < until,
                    "owned native runtime never became ready"
                );
                assert!(
                    matches!(owned.child.try_wait(), Ok(None)),
                    "owned native supervisor exited"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            other => panic!("owned native status failed: {other:?}"),
        }
    }
    let (code, live) = control(&runtime, &owned.run_id, "status", None);
    assert_eq!(code, 0, "public live status failed: {live}");
    assert_eq!(
        live["result"]["running"], true,
        "public CLI missed fixture: {live}"
    );
    assert_eq!(live["result"]["owned"], false);
    assert_eq!(live["result"]["run_id"], owned.run_id);
    assert_eq!(live["result"]["socket"], owned.socket.to_str().unwrap());
    let stop = |capability: Option<&str>| control(&runtime, &owned.run_id, "stop", capability);
    let (code, refused) = stop(None);
    assert_ne!(
        code, 0,
        "unowned live runtime stop must not report success: {refused}"
    );
    assert_eq!(refused["status"], "error");
    assert_eq!(refused["error"]["code"], "runtime_stop_unconfirmed");
    assert_eq!(refused["result"]["running"], true);
    assert_eq!(refused["result"]["owned"], false);
    assert_eq!(refused["result"]["stopped"], false);
    assert_eq!(refused["result"]["stop_requested"], false);
    assert_eq!(refused["result"]["socket"], owned.socket.to_str().unwrap());
    assert!(
        std::os::unix::net::UnixStream::connect(&owned.socket).is_ok(),
        "unauthenticated stop changed the owner runtime"
    );
    let (code, stopped) = stop(Some(&owned.token));
    assert_eq!(code, 0, "authenticated stop failed: {stopped}");
    assert_eq!(stopped["status"], "ok");
    assert_eq!(stopped["result"]["running"], false);
    assert_eq!(stopped["result"]["stopped"], true);
    assert_eq!(stopped["result"]["stop_requested"], true);
    assert!(
        std::os::unix::net::UnixStream::connect(&owned.socket).is_err(),
        "stop receipt preceded actual socket closure"
    );
    let (code, repeated) = stop(None);
    assert_eq!(code, 0, "already-stopped must be idempotent: {repeated}");
    assert_eq!(repeated["result"]["stopped"], true);
    assert_eq!(repeated["result"]["stop_requested"], false);
    println!("RUNTIME_STOP_REAL_CONTROL_PASSED");
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_greppy")
}

fn run(args: &[&str]) -> (i32, String, String) {
    let output = Command::new(bin())
        .args(args)
        .env_remove("GREPPY_WEB_RUNTIME")
        .env_remove("GREPPY_WEB_RUNTIME_DIST")
        .env_remove("GREPPY_WEB_FIXTURE_URL")
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("greppy web");
    (
        output.status.code().unwrap_or(1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn inspect_ref_validates_syntax_before_runtime_start() {
    for reference in ["@0", "@invalid"] {
        let (code, stdout, stderr) = run(&[
            "web",
            "inspect",
            reference,
            "--session",
            "wrs_unstarted",
            "--tab",
            "tab_unstarted",
            "--json",
        ]);
        assert_eq!(code, 30, "stdout={stdout} stderr={stderr}");
        let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(value["error"]["code"], "QUERY_SYNTAX");
        assert_eq!(value["error"]["retryable"], false);
        assert!(value["error"]["message"].as_str().unwrap().contains("ref"));
        assert!(!stdout.contains("engine_error"));
        assert!(!stdout.contains("SyntaxError"));
    }
    let (code, stdout, stderr) = run(&["web", "inspect", "--help"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("accepts @N"), "{stdout}");
}

#[test]
fn session_create_help_explains_both_profiles_without_relaxing_policy() {
    let (code, stdout, stderr) = run(&["web", "session", "create", "--help"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("research: public web"), "{stdout}");
    assert!(
        stdout.contains("project: public web plus loopback"),
        "{stdout}"
    );
    assert!(
        stdout.contains("LAN and cloud metadata remain blocked"),
        "{stdout}"
    );
}

#[test]
fn action_expect_help_distinguishes_query_type_from_shell_quoting() {
    for action in ["select", "check", "click", "fill"] {
        let (code, stdout, stderr) = run(&["web", action, "--help"]);
        assert_eq!(code, 0, "{action}: {stdout}\n{stderr}");
        assert!(stderr.is_empty(), "{stderr}");
        let stdout = stdout.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(stdout.contains("Bare QUERY is CSS"), "{stdout}");
        assert!(stdout.contains("text=Saved"), "{stdout}");
        assert!(stdout.contains("text~/Saved/i"), "{stdout}");
        assert!(
            stdout.contains("quotes alone do not change query type"),
            "{stdout}"
        );
        assert!(stdout.contains("not visibility"), "{stdout}");
    }
}

#[test]
fn session_new_alias_has_the_same_help_as_create_without_starting_runtime() {
    let alias = run(&["web", "session", "new", "--profile", "project", "--help"]);
    let canonical = run(&["web", "session", "create", "--profile", "project", "--help"]);
    assert_eq!(alias.0, 0, "stdout={} stderr={}", alias.1, alias.2);
    assert_eq!(alias, canonical, "alias and canonical help must agree");
    assert!(
        alias.1.contains("project: public web plus loopback"),
        "{}",
        alias.1
    );
    assert!(!alias.1.contains("runtime_unavailable"), "{}", alias.1);
}

#[test]
fn chain_session_position_refusal_names_per_step_recovery() {
    let (code, stdout, stderr) = run(&[
        "web",
        "do",
        "--explain",
        "--session",
        "STUDY",
        "click",
        "@1",
        "::",
        "observe",
    ]);
    assert_eq!(code, 30, "stdout={stdout} stderr={stderr}");
    let text = format!("{stdout}{stderr}");
    assert!(text.contains("after each step's command"), "{text}");
    assert!(
        text.contains("click @1 --session SID :: observe --session SID"),
        "{text}"
    );
    let (code, stdout, stderr) = run(&[
        "web",
        "do",
        "--explain",
        "click",
        "@1",
        "--session",
        "STUDY",
        "::",
        "observe",
        "--session",
        "STUDY",
    ]);
    assert_eq!(code, 0, "stdout={stdout} stderr={stderr}");
    assert!(stdout.contains("STUDY"), "{stdout}");
}

#[test]
fn web_is_not_grep_passthrough() {
    let (code, stdout, stderr) = run(&["web", "status", "--json"]);
    assert_ne!(code, 2, "web must not be unknown clap usage: {stderr}");
    assert!(
        stdout.contains("runtime_unavailable")
            || stdout.contains("experimental")
            || stdout.contains("greppy.web-runtime.v1"),
        "stdout={stdout} stderr={stderr}"
    );
}

#[test]
fn web_status_json_is_unavailable_without_runtime_bins() {
    let (code, stdout, _stderr) = run(&["web", "status", "--json"]);
    assert_eq!(code, 31, "stdout={stdout}");
    assert!(
        stdout.contains("\"schema\":\"greppy.web-runtime.v1\"")
            || stdout.contains("greppy.web-runtime.v1")
    );
    assert!(stdout.contains("runtime_unavailable") || stdout.contains("error"));
    #[cfg(target_os = "windows")]
    assert!(
        stdout.contains("web tool is not available on Windows in 0.4.0"),
        "stdout={stdout}"
    );
}

#[test]
fn web_runtime_is_a_subcommand() {
    let (code, stdout, stderr) = run(&["web", "--help"]);
    assert_eq!(code, 0, "stderr={stderr}");
    assert!(
        stdout.contains("runtime"),
        "web --help must list runtime, stdout={stdout}"
    );
}

#[test]
fn web_runtime_status_does_not_spawn_and_reports_not_running() {
    let dist = tempfile::Builder::new()
        .prefix("web-status-")
        .tempdir()
        .unwrap();
    std::fs::create_dir_all(dist.path().join("bin")).unwrap();
    std::fs::write(
        dist.path().join(".greppy-web-runtime-dist"),
        "greppy.web-runtime.package.v1\n",
    )
    .unwrap();
    let dummy = dist.path().join("bin/web-runtime");
    std::fs::write(
        &dummy,
        "#!/bin/sh\necho started > \"$(dirname \"$0\")/started\"\nexit 1\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dummy, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let started = Instant::now();
    let output = Command::new(bin())
        .args(["web", "runtime", "status", "--json"])
        .env_remove("GREPPY_WEB_RUNTIME")
        .env_remove("GREPPY_WEB_FIXTURE_URL")
        .env("GREPPY_WEB_RUNTIME_DIST", dist.path())
        .env("GREPPY_STORE_DIR", dist.path().join("store"))
        .env(
            "GREPPY_RUN_ID",
            format!("status-no-spawn-{}", std::process::id()),
        )
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("runtime status against installed dummy");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "runtime status must not spawn the engine, elapsed={:?}",
        started.elapsed()
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={stdout} stderr={stderr}"
    );
    let result: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(result["result"]["running"], false);
    assert_eq!(result["result"]["owned"], false);
    assert!(
        !dist.path().join("bin/started").exists(),
        "status executed the engine"
    );
    assert!(stdout.contains("greppy.web-runtime.v1"));
}

#[test]
fn web_artifact_and_result_are_subcommands() {
    let (code, stdout, stderr) = run(&["web", "--help"]);
    assert_eq!(code, 0, "stderr={stderr}");
    assert!(stdout.contains("artifact"), "stdout={stdout}");
    assert!(stdout.contains("result"), "stdout={stdout}");
}

#[test]
fn web_artifact_list_requires_session() {
    let (code, stdout, _stderr) = run(&["web", "artifact", "list", "--json"]);
    assert_eq!(code, 30, "stdout={stdout}");
    assert!(stdout.contains("session"));
}

#[test]
fn web_artifact_show_path_export_are_listed() {
    let (code, stdout, stderr) = run(&["web", "artifact", "--help"]);
    assert_eq!(code, 0, "stderr={stderr}");
    for verb in ["list", "show", "path", "export"] {
        assert!(stdout.contains(verb), "missing {verb} in {stdout}");
    }
}

#[test]
fn web_artifact_show_requires_session() {
    let (code, stdout, _stderr) = run(&["web", "artifact", "show", "abc", "--json"]);
    assert_eq!(code, 30, "stdout={stdout}");
    assert!(stdout.contains("session"));
}

#[test]
fn web_artifact_path_requires_session() {
    let (code, stdout, _stderr) = run(&["web", "artifact", "path", "abc", "--json"]);
    assert_eq!(code, 30, "stdout={stdout}");
    assert!(stdout.contains("session"));
}

#[test]
fn web_artifact_export_requires_session() {
    let (code, stdout, _stderr) = run(&["web", "artifact", "export", "abc", "--to", "/tmp/x"]);
    assert_eq!(code, 30, "stdout={stdout}");
    assert!(stdout.contains("session"));
}

#[test]
fn web_artifact_export_rejects_json() {
    let (code, stdout, _stderr) = run(&[
        "web",
        "artifact",
        "export",
        "abc",
        "--to",
        "/tmp/x",
        "--session",
        "wrs_1",
        "--json",
    ]);
    assert_eq!(code, 30, "stdout={stdout}");
    assert!(stdout.contains("raw bytes") || stdout.contains("--json"));
}

#[test]
fn web_result_next_requires_session() {
    let (code, stdout, _stderr) = run(&["web", "result", "next", "offset=3", "--json"]);
    assert_eq!(code, 30, "stdout={stdout}");
    assert!(stdout.contains("session"));
}

#[test]
fn web_goto_back_forward_reload_open_are_listed() {
    let (code, stdout, stderr) = run(&["web", "--help"]);
    assert_eq!(code, 0, "stderr={stderr}");
    for verb in ["goto", "back", "forward", "reload", "open"] {
        assert!(stdout.contains(verb), "missing {verb} in {stdout}");
    }
    assert!(
        !stdout.contains("web nav"),
        "navigation must stay flat, stdout={stdout}"
    );
}

#[test]
fn web_goto_requires_session() {
    let (code, stdout, _stderr) = run(&["web", "goto", "http://example.com/", "--json"]);
    assert_eq!(code, 30, "stdout={stdout}");
    assert!(stdout.contains("session"));
}

#[test]
fn web_act_verbs_are_listed_flat() {
    let (code, stdout, stderr) = run(&["web", "--help"]);
    assert_eq!(code, 0, "stderr={stderr}");
    for verb in [
        "click", "fill", "type", "clear", "select", "check", "uncheck", "press", "hover", "scroll",
        "upload",
    ] {
        assert!(stdout.contains(verb), "missing {verb} in {stdout}");
    }
    assert!(
        !stdout.contains("web act"),
        "actions must stay flat, stdout={stdout}"
    );
}

#[test]
fn web_click_requires_session() {
    let (code, stdout, _stderr) = run(&["web", "click", "css=button", "--json"]);
    assert_eq!(code, 30, "stdout={stdout}");
    assert!(stdout.contains("session"));
}

#[test]
fn web_fill_requires_session() {
    let (code, stdout, _stderr) = run(&["web", "fill", "css=input", "x", "--json"]);
    assert_eq!(code, 30, "stdout={stdout}");
    assert!(stdout.contains("session"));
}

#[test]
fn web_click_rejects_unknown_target_syntax() {
    let (code, stdout, _stderr) = run(&["web", "click", "@button", "--session", "wrs_1", "--json"]);
    assert_eq!(code, 30, "stdout={stdout}");
    assert!(stdout.contains("QUERY_SYNTAX"), "{stdout}");
}

#[test]
fn web_run_requires_session() {
    let (code, stdout, _stderr) = run(&["web", "run", "--script-file", "x.js", "--json"]);
    assert_eq!(code, 30, "stdout={stdout}");
    assert!(stdout.contains("session"));
}

#[test]
fn web_observe_requires_session() {
    let (code, stdout, _stderr) = run(&["web", "observe", "--json"]);
    assert_eq!(code, 30, "stdout={stdout}");
    assert!(stdout.contains("session"));
}

#[test]
fn web_search_requires_query() {
    let (code, stdout, _stderr) = run(&["web", "search", "--json"]);
    assert_eq!(code, 30, "stdout={stdout}");
    assert!(stdout.contains("query"));
}

#[test]
fn web_read_without_an_address_needs_an_open_page() {
    let (code, stdout, _stderr) = run(&["web", "read", "--json"]);
    assert_eq!(code, 30, "stdout={stdout}");
    assert!(
        stdout.contains("NO_SESSION") && stdout.contains("web open URL"),
        "{stdout}"
    );
}

#[test]
fn web_research_requires_query() {
    let (code, stdout, _stderr) = run(&["web", "research", "--json"]);
    assert_eq!(code, 30, "stdout={stdout}");
    assert!(stdout.contains("query"));
}

#[test]
fn web_search_without_session_attempts_runtime_bootstrap() {
    let (code, stdout, _stderr) = run(&["web", "search", "--query", "greppy", "--json"]);
    assert_eq!(code, 31, "stdout={stdout}");
    let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(value["error"]["code"], "runtime_unavailable");
    assert!(value["error"]["next_action"]
        .as_str()
        .unwrap()
        .contains("install"));
}

#[test]
fn web_read_without_session_attempts_runtime_bootstrap() {
    let (code, stdout, _stderr) = run(&["web", "read", "--url", "https://example.com", "--json"]);
    assert_eq!(code, 31, "stdout={stdout}");
    let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(value["error"]["code"], "runtime_unavailable");
    assert!(value["error"]["next_action"]
        .as_str()
        .unwrap()
        .contains("install"));
}

#[test]
fn web_research_without_session_attempts_runtime_bootstrap() {
    let (code, stdout, _stderr) = run(&["web", "research", "--query", "greppy", "--json"]);
    assert_eq!(code, 31, "stdout={stdout}");
    let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(value["error"]["code"], "runtime_unavailable");
    assert!(value["error"]["next_action"]
        .as_str()
        .unwrap()
        .contains("install"));
}

#[test]
fn web_search_accepts_fixture_url_and_search_endpoint_flags() {
    let (code, stdout, stderr) = run(&[
        "web",
        "search",
        "--query",
        "greppy",
        "--session",
        "wrs_1",
        "--fixture-url",
        "http://127.0.0.1:9/search.html",
        "--search-endpoint",
        "http://127.0.0.1:9/search",
        "--json",
    ]);
    assert_ne!(
        code, 2,
        "must not be unknown clap usage: stdout={stdout} stderr={stderr}"
    );
    assert!(
        !stderr.contains("panicked") && !stdout.contains("panicked"),
        "stdout={stdout} stderr={stderr}"
    );
}

#[test]
fn web_search_limit_does_not_panic() {
    let (code, stdout, stderr) = run(&[
        "web",
        "search",
        "--query",
        "greppy",
        "--session",
        "wrs_1",
        "--limit",
        "3",
        "--json",
    ]);
    assert_ne!(
        code, 101,
        "web search --limit must not panic from clap type clash: stdout={stdout} stderr={stderr}"
    );
    assert!(
        !stderr.contains("panicked") && !stdout.contains("panicked"),
        "web search --limit panicked: stdout={stdout} stderr={stderr}"
    );
    assert_ne!(
        code, 2,
        "web search --limit must parse: stdout={stdout} stderr={stderr}"
    );
}

#[test]
fn web_search_result_limit_is_parsed() {
    let (code, stdout, stderr) = run(&[
        "web",
        "search",
        "--query",
        "greppy",
        "--session",
        "wrs_1",
        "--result-limit",
        "3",
        "--json",
    ]);
    assert_ne!(
        code, 2,
        "web search --result-limit must be a recognised flag: stdout={stdout} stderr={stderr}"
    );
    assert!(
        !stderr.contains("panicked") && !stdout.contains("panicked"),
        "stdout={stdout} stderr={stderr}"
    );
}

#[test]
fn web_fixture_url_env_is_not_a_production_path() {
    let output = Command::new(bin())
        .args(["web", "status", "--json"])
        .env_remove("GREPPY_WEB_RUNTIME")
        .env_remove("GREPPY_WEB_RUNTIME_DIST")
        .env("GREPPY_WEB_FIXTURE_URL", "http://127.0.0.1:9/search.html")
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("greppy web status fixture env");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(
        output.status.code().unwrap_or(1),
        30,
        "stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("GREPPY_WEB_FIXTURE_URL") || stderr.contains("GREPPY_WEB_FIXTURE_URL"),
        "stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("not a production path") || stderr.contains("not a production path"),
        "must fail-closed rather than silently forward env, stdout={stdout} stderr={stderr}"
    );
}

#[test]
fn web_status_resolves_packaged_dist_env() {
    let runtime_root = tempfile::Builder::new()
        .prefix("g-diag-")
        .tempdir_in(if cfg!(unix) {
            std::path::Path::new("/tmp")
        } else {
            std::path::Path::new(".")
        })
        .unwrap();
    let pid = std::process::id();
    let dist = std::env::temp_dir().join(format!("greppy-web-dist-cli-{pid}"));
    let _ = std::fs::remove_dir_all(&dist);
    std::fs::create_dir_all(dist.join("bin")).unwrap();
    std::fs::write(
        dist.join(".greppy-web-runtime-dist"),
        "greppy.web-runtime.package.v1\n",
    )
    .unwrap();
    let dummy = dist.join("bin").join("web-runtime");
    std::fs::write(
        &dummy,
        "#!/bin/sh\necho 'fixture worker initialization failed' >&2\nexit 1\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&dummy).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&dummy, perms).unwrap();
    }
    let mut child = Command::new(bin())
        .args(["web", "status", "--json"])
        .env_remove("GREPPY_WEB_RUNTIME")
        .env_remove("GREPPY_WEB_FIXTURE_URL")
        .env("GREPPY_WEB_RUNTIME_DIST", &dist)
        .env("GREPPY_RUNTIME_DIR", runtime_root.path())
        .env_remove("GREPPY_WEB_RUNTIME_DIR")
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("greppy web status dist");
    let mut stdout_pipe = child.stdout.take().expect("stdout");
    let mut stderr_pipe = child.stderr.take().expect("stderr");
    let deadline = Instant::now() + Duration::from_secs(8);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir_all(&dist);
                panic!(
                    "web status against dummy dist exceeded 8s; dummy must exit without blocking on worker capability FD"
                );
            }
            Err(error) => panic!("wait dummy dist status: {error}"),
        }
    };
    let mut stdout_buf = Vec::new();
    let mut stderr_buf = Vec::new();
    stdout_pipe.read_to_end(&mut stdout_buf).ok();
    stderr_pipe.read_to_end(&mut stderr_buf).ok();
    let stdout = String::from_utf8_lossy(&stdout_buf).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_buf).into_owned();
    let _ = std::fs::remove_dir_all(&dist);
    #[cfg(unix)]
    {
        let dummy_path = dummy.display().to_string();
        let leaked = Command::new("ps")
            .args(["-ax", "-o", "args="])
            .output()
            .ok()
            .map(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line.contains(&dummy_path) && !line.contains("ps "))
            })
            .unwrap_or(false);
        assert!(
            !leaked,
            "failed dummy web-runtime must be reaped, not left as PPID 1"
        );
    }
    assert_ne!(
        status.code().unwrap_or(1),
        2,
        "web must not be unknown clap usage: {stderr}"
    );
    assert!(
        !stdout.contains("web-runtime distributable is not installed"),
        "GREPPY_WEB_RUNTIME_DIST must resolve the stamped dist, stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("runtime_unavailable")
            || stdout.contains("failed to spawn")
            || stdout.contains("did not create")
            || stdout.contains("greppy.web-runtime.v1"),
        "expected a spawn/runtime failure against the dummy dist, stdout={stdout} stderr={stderr}"
    );
    #[cfg(unix)]
    {
        assert!(stdout.contains("startup stderr retained at"), "{stdout}");
        // The reason itself, not only where to look for it.
        assert!(
            stdout.contains("did not create its socket: fixture worker initialization failed"),
            "{stdout}"
        );
        assert!(stdout.contains("exit status: 1"), "{stdout}");
        let logs: Vec<_> = std::fs::read_dir(runtime_root.path())
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("web-startup-")
            })
            .collect();
        assert_eq!(logs.len(), 1, "failed startup needs one inspectable log");
        assert!(std::fs::read_to_string(logs[0].path())
            .unwrap()
            .contains("fixture worker initialization failed"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            logs[0].metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn web_doctor_json_does_not_spawn_runtime() {
    let pid = std::process::id();
    let dist = std::env::temp_dir().join(format!("greppy-web-dist-doctor-{pid}"));
    let store = std::env::temp_dir().join(format!("greppy-web-store-doctor-{pid}"));
    let _ = std::fs::remove_dir_all(&dist);
    let _ = std::fs::remove_dir_all(&store);
    std::fs::create_dir_all(dist.join("bin")).unwrap();
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(
        dist.join(".greppy-web-runtime-dist"),
        "greppy.web-runtime.package.v1\n",
    )
    .unwrap();
    let dummy = dist.join("bin").join("web-runtime");
    std::fs::write(&dummy, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&dummy).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&dummy, perms).unwrap();
    }
    let started = Instant::now();
    let output = Command::new(bin())
        .args(["web", "doctor", "--json"])
        .env_remove("GREPPY_WEB_RUNTIME")
        .env_remove("GREPPY_WEB_FIXTURE_URL")
        .env("GREPPY_WEB_RUNTIME_DIST", &dist)
        .env("GREPPY_STORE_DIR", &store)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("greppy web doctor dist");
    let elapsed = started.elapsed();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let dummy_path = dummy.display().to_string();
    let _ = std::fs::remove_dir_all(&dist);
    let _ = std::fs::remove_dir_all(&store);
    assert!(
        elapsed < Duration::from_secs(30),
        "doctor hung instead of returning handshake facts, elapsed={elapsed:?} stdout={stdout} stderr={stderr}"
    );
    assert_eq!(
        output.status.code().unwrap_or(1),
        0,
        "doctor against dummy dist must succeed without exec, stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("\"protocol_version\"") || stdout.contains("greppy.web-runtime.v1"),
        "doctor must report handshake schema, stdout={stdout}"
    );
    use sha2::Digest as _;
    let expected_image = format!("sha256:{:x}", sha2::Sha256::digest(b"#!/bin/sh\nexit 1\n"));
    let result: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        result["result"]["runtime_build_id"], expected_image,
        "doctor must report the actual executable content image, stdout={stdout}"
    );
    assert!(
        !stdout.contains("process_health") && !stdout.contains("controller_alive"),
        "doctor must not report live workers, stdout={stdout}"
    );
    #[cfg(unix)]
    {
        let leaked = Command::new("ps")
            .args(["-ax", "-o", "args="])
            .output()
            .ok()
            .map(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line.contains(&dummy_path) && !line.contains("ps "))
            })
            .unwrap_or(false);
        assert!(
            !leaked,
            "doctor must not spawn the dummy web-runtime executable"
        );
    }
}

#[cfg(unix)]
fn locate_web_runtime() -> Option<std::path::PathBuf> {
    if let Ok(path) = std::env::var("GREPPY_WEB_RUNTIME") {
        let path = std::path::PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let greppy = std::path::PathBuf::from(bin());
    if let Some(dir) = greppy.parent() {
        let sibling = dir.join("web-runtime");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let candidates = [
        manifest.join("../web-runtime/runtime/target/debug/web-runtime"),
        manifest.join("../web-runtime/target/debug/web-runtime"),
        manifest.join("../../target/debug/web-runtime"),
        manifest.join("../web-runtime/runtime/target/release/web-runtime"),
    ];
    candidates.into_iter().find(|candidate| candidate.is_file())
}

#[cfg(unix)]
fn wait_unix_socket(path: &std::path::Path, child: &mut std::process::Child, budget: Duration) {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            return;
        }
        match child.try_wait() {
            Ok(Some(status)) => panic!(
                "supervisor exited {status} before socket {} accepted",
                path.display()
            ),
            Ok(None) | Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    panic!(
        "supervisor socket {} was not accepting within {budget:?}",
        path.display()
    );
}

#[cfg(unix)]
fn greppy_web_status(
    run_id: &str,
    runtime: &std::path::Path,
    token: Option<&str>,
) -> (i32, String, String) {
    use greppy::give_child_attach_token;
    let mut cmd = Command::new(bin());
    cmd.args(["web", "status", "--json"])
        .env("GREPPY_RUN_ID", run_id)
        .env("GREPPY_WEB_RUNTIME", runtime)
        .env_remove("GREPPY_WEB_ATTACH")
        .env_remove("GREPPY_WEB_FIXTURE_URL")
        .env_remove("GREPPY_WEB_RUNTIME_DIST")
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null());
    let hold = token
        .map(|token| give_child_attach_token(&mut cmd, token).expect("inherit attach token fd"));
    let output = cmd.output().expect("greppy web status child");
    drop(hold);
    (
        output.status.code().unwrap_or(1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// A failing assertion must not leave the runtime behind: it holds the output
/// of the test open, and whoever reads that waits for ever.
#[cfg(unix)]
struct KilledOnDrop(std::process::Child);

#[cfg(unix)]
impl Drop for KilledOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
#[test]
fn parent_owned_attach_authorizes_separate_cli_children_and_denies_others() {
    use greppy::{generate_attach_token, give_child_attach_token};
    use greppy_web_client::Request;
    use serde_json::json;
    use std::os::unix::process::CommandExt;

    let Some(runtime) = locate_web_runtime() else {
        eprintln!("skipping attach CLI proof: optional web-runtime binary is not built");
        return;
    };
    let run_id = format!(
        "run_attachcli_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let token =
        generate_attach_token().expect("urandom must fail-closed, not yield zeros silently");
    assert!(token.len() >= 16, "token={token}");
    assert_ne!(
        token,
        "0".repeat(token.len()),
        "entropy must not be silent zeros"
    );
    // The commands name the socket after the run, the checkout and the image, so
    // ask them: a runtime anywhere else is one they never talk to.
    let output = Command::new(bin())
        .args(["web", "runtime", "status", "--json"])
        .env("GREPPY_RUN_ID", &run_id)
        .env("GREPPY_WEB_RUNTIME", &runtime)
        .env_remove("GREPPY_WEB_RUNTIME_DIST")
        .stdin(Stdio::null())
        .output()
        .expect("greppy web runtime status");
    let status: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("runtime status JSON");
    assert_eq!(status["result"]["running"], false, "{status}");
    let socket = std::path::PathBuf::from(
        status["result"]["socket"]
            .as_str()
            .expect("runtime socket path"),
    );
    let _ = std::fs::remove_file(&socket);

    let mut supervisor = Command::new(&runtime);
    supervisor
        .arg("--socket")
        .arg(&socket)
        .arg("--run-id")
        .arg(&run_id)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .process_group(0);
    let pass = give_child_attach_token(&mut supervisor, &token).expect("supervisor attach fd");
    let mut supervisor_child = KilledOnDrop(supervisor.spawn().expect("spawn supervisor"));
    drop(pass);
    wait_unix_socket(&socket, &mut supervisor_child.0, Duration::from_secs(60));

    let (code, stdout, stderr) = greppy_web_status(&run_id, &runtime, Some(&token));
    assert_eq!(
        code, 0,
        "authorized child 1 must attach via inherited fd, stdout={stdout} stderr={stderr}"
    );
    assert!(
        !stdout.contains("GREPPY_WEB_ATTACH") && !stderr.contains("GREPPY_WEB_ATTACH"),
        "capability must not travel through env, stdout={stdout} stderr={stderr}"
    );

    let (code, stdout, stderr) = greppy_web_status(&run_id, &runtime, Some(&token));
    assert_eq!(
        code, 0,
        "authorized child 2 is a separate process and must reuse the parent token via fd, stdout={stdout} stderr={stderr}"
    );

    let (code, stdout, stderr) = greppy_web_status(&run_id, &runtime, None);
    assert_ne!(
        code, 0,
        "missing fd must fail-closed, stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("session_not_owned") || stderr.contains("session_not_owned"),
        "missing attach must be session_not_owned, stdout={stdout} stderr={stderr}"
    );

    let wrong = "00".repeat(16);
    let (code, stdout, stderr) = greppy_web_status(&run_id, &runtime, Some(&wrong));
    assert_ne!(
        code, 0,
        "wrong token must fail-closed, stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("session_not_owned") || stderr.contains("session_not_owned"),
        "wrong attach must be session_not_owned, stdout={stdout} stderr={stderr}"
    );

    let mut missing = Request::new(&run_id, "web.status", json!({}));
    missing.capability = String::new();
    let denied = greppy_web_client::unix_request(&socket, &missing, Duration::from_secs(5))
        .expect("endpoint-only connect");
    assert_eq!(denied.status, "error", "{denied:?}");
    assert_eq!(
        denied.error.as_ref().map(|error| error.code.as_str()),
        Some("session_not_owned"),
        "{denied:?}"
    );

    let mut shutdown = Request::new(&run_id, "web.shutdown", json!({}));
    shutdown.capability = token;
    let stopped = greppy_web_client::unix_request(&socket, &shutdown, Duration::from_secs(5))
        .expect("authorized shutdown");
    assert_eq!(stopped.status, "ok", "{stopped:?}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match supervisor_child.0.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) if Instant::now() >= deadline => {
                let _ = supervisor_child.0.try_wait();
                panic!("supervisor did not exit after web.shutdown; do not treat kill as success");
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// A site that builds every page from its path.
#[cfg(unix)]
fn serve_pages(page: impl Fn(&str) -> String + Send + 'static) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let site = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut request = [0u8; 4096];
            let read = stream.read(&mut request).unwrap_or(0);
            let line = String::from_utf8_lossy(&request[..read]).into_owned();
            let body = page(line.split_whitespace().nth(1).unwrap_or("/"));
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    site
}

/// A long page used to end in mid-sentence after 4,096 characters, with no word
/// that more was there or how to get it.
#[cfg(unix)]
#[test]
fn a_long_page_is_read_to_its_end_page_by_page() {
    let Some(runtime) = locate_web_runtime() else {
        eprintln!("skipping long page proof: optional web-runtime binary is not built");
        return;
    };
    let entry =
        |number: usize| format!("Entry {number}: Zusammenschlu\u{00df} der Firma Nr. {number}");
    let site = serve_pages(move |_| {
        let rows: String = (0..600).map(|n| format!("<p>{}</p>", entry(n))).collect();
        format!("<meta charset=utf-8><title>Long</title>{rows}")
    });
    let checkout = tempfile::tempdir().unwrap();
    let web = |args: &[&str]| {
        let output = Command::new(bin())
            .arg("web")
            .args(args)
            .current_dir(checkout.path())
            .env("GREPPY_RUN_ID", format!("run_long_{}", std::process::id()))
            .env("GREPPY_WEB_RUNTIME", &runtime)
            .env_remove("GREPPY_WEB_RUNTIME_DIST")
            .env_remove("GREPPY_WEB_SESSION")
            .env_remove("GREPPY_WEB_VIEW")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(output.status.success(), "{args:?}: {text}");
        text
    };
    let mut page = web(&["read", &site]);
    let mut lines = Vec::new();
    let mut pages = 1;
    loop {
        assert!(page.len() <= 8192, "{}", page.len());
        lines.extend(
            page.lines()
                .filter(|line| line.starts_with("Entry "))
                .map(str::to_owned),
        );
        let Some((_, next)) = page.split_once("bytes remain; next: greppy web result next ") else {
            break;
        };
        let words: Vec<_> = next
            .split_whitespace()
            .map(|w| w.trim_matches('\''))
            .collect();
        page = web(&[&["result", "next"], &words[..]].concat());
        pages += 1;
        assert!(pages < 20, "no end");
    }
    web(&["runtime", "stop"]);
    assert!(pages > 2, "{pages}");
    assert_eq!(lines, (0..600).map(entry).collect::<Vec<_>>());
}

/// Several commands of one turn start the browser together, in a checkout that
/// still remembers the session of an earlier run. Some used to end with
/// `session_not_found` or `session_not_owned`.
#[cfg(unix)]
#[test]
fn commands_that_start_the_browser_together_all_get_their_page() {
    let Some(runtime) = locate_web_runtime() else {
        eprintln!("skipping parallel start proof: optional web-runtime binary is not built");
        return;
    };
    let site = serve_pages(|path| format!("<p>Answer of {path}</p>"));
    let checkout = tempfile::tempdir().unwrap();
    let web = |run: &str, args: &[&str]| {
        let mut command = Command::new(bin());
        command
            .arg("web")
            .args(args)
            .current_dir(checkout.path())
            .env("GREPPY_RUN_ID", run)
            .env("GREPPY_WEB_RUNTIME", &runtime)
            .env_remove("GREPPY_WEB_RUNTIME_DIST")
            .env_remove("GREPPY_WEB_SESSION")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    };
    let runs: Vec<_> = (0..4)
        .map(|round| format!("run_together_{}_{round}", std::process::id()))
        .collect();
    let mut wrong = Vec::new();
    for run in &runs {
        let started: Vec<_> = (0..4)
            .map(|page| {
                let url = format!("{site}/{run}/{page}");
                (
                    page,
                    web(run, &["read", &url]).spawn().expect("greppy web read"),
                )
            })
            .collect();
        for (page, child) in started {
            let output = child.wait_with_output().unwrap();
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            if !output.status.success() || !text.contains(&format!("Answer of /{run}/{page}")) {
                wrong.push(format!("{run}/{page}: {:?} {text}", output.status));
            }
        }
    }
    for run in &runs {
        let _ = web(run, &["runtime", "stop"]).output();
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[cfg(unix)]
fn unrelated_child_must_not_see_token(token: &str) -> (i32, String, String) {
    let output = Command::new("/usr/bin/perl")
        .arg("-e")
        .arg(
            r#"
use Fcntl;
my $token = $ARGV[0];
for my $fd (3 .. 64) {
    my $flags = fcntl($fd, F_GETFD, 0);
    next unless defined $flags;
    if ($fd == 4) {
        print "FD4_OPEN\n";
        exit 3;
    }
    my $buf = "";
    sysseek($fd, 0, 0);
    sysread($fd, $buf, 256);
    if (index($buf, $token) >= 0) {
        print "TOKEN_ON_FD_${fd}\n";
        exit 2;
    }
}
exit 0;
"#,
        )
        .arg(token)
        .stdin(Stdio::null())
        .output()
        .expect("unrelated child");
    (
        output.status.code().unwrap_or(1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[cfg(unix)]
#[test]
fn concurrent_unrelated_children_do_not_inherit_attach_token_fd() {
    use greppy::{generate_attach_token, give_child_attach_token};
    use std::thread;

    let token = generate_attach_token().expect("urandom");
    let mut holder = Command::new("/usr/bin/true");
    holder
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let pass = give_child_attach_token(&mut holder, &token).expect("atomic cloexec token fd");

    let mut joins = Vec::new();
    for _ in 0..12 {
        let token = token.clone();
        joins.push(thread::spawn(move || {
            unrelated_child_must_not_see_token(&token)
        }));
    }
    for join in joins {
        let (code, stdout, stderr) = join.join().expect("thread");
        assert_eq!(
            code, 0,
            "unrelated child inherited attach fd/token stdout={stdout} stderr={stderr}"
        );
        assert!(
            !stdout.contains(&token) && !stderr.contains(&token),
            "token leaked to unrelated child stdout={stdout} stderr={stderr}"
        );
        assert!(
            !stdout.contains("FD4_OPEN") && !stdout.contains("TOKEN_ON_FD_"),
            "attach fd leaked stdout={stdout} stderr={stderr}"
        );
    }

    let mut authorized = Command::new("/usr/bin/perl");
    authorized
        .arg("-e")
        .arg("my $buf=''; open(F,q{<&=},4) or die $!; sysread(F,$b,256); print $b;")
        .stdin(Stdio::null());
    let auth_pass = give_child_attach_token(&mut authorized, &token).expect("authorized fd");
    let output = authorized.output().expect("authorized child");
    drop(auth_pass);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&token),
        "authorized child must read token from fd 4, stdout={stdout:?}"
    );
    drop(pass);
    drop(holder);
}

#[cfg(unix)]
fn serve_scope_pages() -> String {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind scope pages");
    let address = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buffer = [0_u8; 2048];
            let n = stream.read(&mut buffer).unwrap_or(0);
            let req = String::from_utf8_lossy(&buffer[..n]);
            let body = if req.contains("GET /001/") {
                "<!DOCTYPE html><html><head><title>001</title></head><body><h1>Seite-001</h1></body></html>"
            } else {
                "<!DOCTYPE html><html><head><title>fx</title></head><body><h1>Kopf</h1></body></html>"
            };
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(body.as_bytes());
        }
    });
    format!("http://{address}")
}

#[cfg(unix)]
fn run_scoped(
    workspace: &std::path::Path,
    runtime: &std::path::Path,
    run_id: &str,
    args: &[&str],
) -> (i32, String, String) {
    let output = Command::new(bin())
        .arg("--root")
        .arg(workspace)
        .args(args)
        .current_dir(workspace)
        .env("GREPPY_RUN_ID", run_id)
        .env("GREPPY_WEB_RUNTIME", runtime)
        .env_remove("GREPPY_WEB_SESSION")
        .env_remove("GREPPY_WEB_TAB")
        .env_remove("GREPPY_WEB_AGENT")
        .env_remove("GREPPY_WEB_ATTACH")
        .env_remove("GREPPY_WEB_FIXTURE_URL")
        .env_remove("GREPPY_WEB_RUNTIME_DIST")
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("greppy web scoped");
    (
        output.status.code().unwrap_or(1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[cfg(unix)]
#[test]
fn web_open_observe_goto_observe_share_session_without_flag() {
    let Some(runtime) = locate_web_runtime() else {
        eprintln!("skipping scoped web proof: optional web-runtime binary is not built");
        return;
    };
    let run_id = format!(
        "run_scope_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let workspace = std::env::temp_dir().join(format!("greppy-web-scope-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).expect("workspace");
    let base = serve_scope_pages();
    let fx = format!("{base}/_fx/index.html");
    let page = format!("{base}/001/index.html");

    let (code, stdout, stderr) = run_scoped(
        &workspace,
        &runtime,
        &run_id,
        &["web", "open", &fx, "--json"],
    );
    if code != 0 {
        let _ = run_scoped(
            &workspace,
            &runtime,
            &run_id,
            &["web", "runtime", "stop", "--json"],
        );
        let _ = std::fs::remove_dir_all(&workspace);
        panic!("open failed code={code} stdout={stdout} stderr={stderr}");
    }
    let current = workspace.join(".greppy/web/current.json");
    assert!(
        current.is_file(),
        "open must write current.json at {}",
        current.display()
    );

    let (code, stdout, stderr) =
        run_scoped(&workspace, &runtime, &run_id, &["web", "observe", "--json"]);
    if code != 0 || !stdout.contains("Kopf") {
        let _ = run_scoped(
            &workspace,
            &runtime,
            &run_id,
            &["web", "runtime", "stop", "--json"],
        );
        let _ = std::fs::remove_dir_all(&workspace);
        panic!("observe after open must show Kopf without --session code={code} stdout={stdout} stderr={stderr}");
    }

    let (code, stdout, stderr) = run_scoped(
        &workspace,
        &runtime,
        &run_id,
        &["web", "goto", &page, "--json"],
    );
    if code != 0 {
        let _ = run_scoped(
            &workspace,
            &runtime,
            &run_id,
            &["web", "runtime", "stop", "--json"],
        );
        let _ = std::fs::remove_dir_all(&workspace);
        panic!("goto without --session failed code={code} stdout={stdout} stderr={stderr}");
    }

    let (code, stdout, stderr) =
        run_scoped(&workspace, &runtime, &run_id, &["web", "observe", "--json"]);
    let _ = run_scoped(
        &workspace,
        &runtime,
        &run_id,
        &["web", "runtime", "stop", "--json"],
    );
    let _ = std::fs::remove_dir_all(&workspace);
    assert_eq!(
        code, 0,
        "second observe failed stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("Seite-001"),
        "observe after goto must show the new page, stdout={stdout}"
    );
}

#[test]
fn web_goto_without_scope_is_no_session() {
    let (code, stdout, _stderr) = run(&["web", "goto", "http://example.com/", "--json"]);
    assert_eq!(code, 30, "stdout={stdout}");
    assert!(
        stdout.contains("NO_SESSION") || stdout.contains("session"),
        "stdout={stdout}"
    );
}

#[cfg(unix)]
#[test]
fn artifact_backed_read_guides_lossless_export_without_repeating_request() {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let Some(runtime) = locate_web_runtime() else {
        eprintln!("skipping artifact recovery CLI proof: optional web-runtime binary is not built");
        return;
    };
    struct Cleanup<'a> {
        workspace: std::path::PathBuf,
        runtime: &'a std::path::Path,
        run_id: String,
        session: Option<String>,
        server: Option<std::thread::JoinHandle<()>>,
        address: std::net::SocketAddr,
    }
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            if let Some(session) = &self.session {
                let _ = run_scoped(
                    &self.workspace,
                    self.runtime,
                    &self.run_id,
                    &["web", "session", "close", session, "--json"],
                );
            }
            let _ = run_scoped(
                &self.workspace,
                self.runtime,
                &self.run_id,
                &["web", "runtime", "stop", "--json"],
            );
            let _ = std::net::TcpStream::connect(self.address);
            if let Some(server) = self.server.take() {
                let _ = server.join();
            }
            let _ = std::fs::remove_dir_all(&self.workspace);
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let server_reads = Arc::clone(&reads);
    let server = std::thread::spawn(move || {
        for stream in listener.incoming().take(2) {
            let Ok(mut stream) = stream else { continue };
            let mut request = [0_u8; 2048];
            let length = stream.read(&mut request).unwrap_or(0);
            let large = String::from_utf8_lossy(&request[..length]).contains("GET /large ");
            let body = if large {
                server_reads.fetch_add(1, Ordering::SeqCst);
                format!(
                    "<html><body>{}IMMUTABLE_TAIL</body></html>",
                    "artifact body ".repeat(100_000)
                )
            } else {
                break;
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(), body
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });

    let run_id = format!("run_artifact_recovery_{}", std::process::id());
    let workspace = std::env::temp_dir().join(&run_id);
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).unwrap();
    let mut cleanup = Cleanup {
        workspace: workspace.clone(),
        runtime: &runtime,
        run_id: run_id.clone(),
        session: None,
        server: Some(server),
        address,
    };
    let large = format!("http://{address}/large");
    let (code, stdout, stderr) = run_scoped(
        &workspace,
        &runtime,
        &run_id,
        &["web", "session", "create", "--profile", "project", "--json"],
    );
    assert_eq!(code, 0, "session create failed: {stdout} {stderr}");
    let session_receipt: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let session = session_receipt["result"]["session_id"]
        .as_str()
        .expect("created project session")
        .to_owned();
    cleanup.session = Some(session.clone());

    let (code, output, stderr) = run_scoped(
        &workspace,
        &runtime,
        &run_id,
        &["web", "read", "--url", &large, "--session", &session],
    );
    assert_eq!(code, 0, "read failed: {stderr}");
    let digest = output
        .split_once("greppy web artifact export '")
        .and_then(|(_, tail)| tail.split_once('\''))
        .map(|(value, _)| value)
        .expect("exact artifact export guidance");
    let guided_session = output
        .split_once(" --session '")
        .and_then(|(_, tail)| tail.split_once('\''))
        .map(|(value, _)| value)
        .expect("guidance session");
    assert_eq!(
        guided_session, &session,
        "guidance must retain the owning session"
    );
    assert!(
        output.contains("saved locally; no repeat request"),
        "{output}"
    );

    let exported = workspace.canonicalize().unwrap().join("full-response.txt");
    let (code, stdout, stderr) = run_scoped(
        &workspace,
        &runtime,
        &run_id,
        &[
            "web",
            "artifact",
            "export",
            digest,
            "--session",
            guided_session,
            "--to",
            exported.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "export failed stdout={stdout} stderr={stderr}");
    let bytes = std::fs::read(&exported).unwrap();
    let expected = format!("{}IMMUTABLE_TAIL", "artifact body ".repeat(100_000));
    assert!(
        expected.len() > 1024 * 1024,
        "fixture must cross the engine frame limit"
    );
    assert_eq!(bytes, expected.as_bytes(), "artifact is rendered page text");
    assert!(bytes.ends_with(b"IMMUTABLE_TAIL"));
    assert_eq!(digest, format!("{:x}", Sha256::digest(&bytes)));
    assert_eq!(
        reads.load(Ordering::SeqCst),
        1,
        "export repeated the HTTP read"
    );
}
