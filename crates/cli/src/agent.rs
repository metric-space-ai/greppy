//! `greppy agent` / `greppy -p` — interactive and one-shot coding agents over
//! an isolated git worktree.
//!
//! Intercepted in [`crate::run_os`] before grep-passthrough routing so that
//! ordinary `greppy -R …` / pattern invocations remain byte-exact real-grep.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Parser;
use greppy_agent::BuiltinPromptMode;
use greppy_agent::{
    run_agent_loop_with_history, sandbox as agent_sandbox, AgentConfig, AgentWorkspace, Client,
    Effort, GreppyEnv, LoopEvent, LoopStop, OutputTokenLimit, ProbeError, RunOutcome, SandboxError,
    SandboxMode, StopReason, StreamEvent, Usage, WorkspaceError,
};

use crate::agent_control::{socket_path_for, ControlServer};
use crate::agent_tui::{
    bounded_pair, messages_from_protocol, new_session_id, protocol_from_persisted, redact_json,
    SessionCommand, SessionEvent, SessionRecord, SessionStore, TuiConfig,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// Exit: success (clean, proposal, or applied).
pub const EXIT_OK: u8 = 0;
/// Exit: bad usage / missing model / gateway unreachable.
pub const EXIT_USAGE: u8 = 2;
/// Exit: agent loop / transport / workspace failure.
pub const EXIT_AGENT: u8 = 3;
/// Exit: `--apply` cherry-pick conflict.
pub const EXIT_CONFLICT: u8 = 4;
/// Exit: the agent stopped before completing its response; proposals remain available.
pub const EXIT_INCOMPLETE: u8 = 5;
/// Exit: user cancelled interactive startup.
pub const EXIT_CANCELLED: u8 = 130;

#[cfg(test)]
#[path = "agent_output_limit_tests.rs"]
mod output_limit_tests;

const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:8317";
const DEFAULT_MAX_TURNS: usize = 0;
const TOOL_LINE_MAX: usize = 120;

/// Response metadata belongs to one selected model, including reasoning suffixes.
fn select_session_model(config: &mut AgentConfig, model: String) {
    if config.model != model {
        config.max_tokens = u64::MAX;
    }
    config.model = model;
}

const LONG_HELP: &str = "\
Coding agent with interactive and one-shot modes. Uses an isolated workspace;
a healthy portable Chunk-CoW provider accelerates it when available. Without
an activated provider, ordinary private directories provide the same agent
workflow. Each task gets its own worktree and branch under the store
(`--isolated`, the default), including when the current directory is not a
Git repository: a scratch repository is created first, then one worktree per
task. The worktree is removed when the task finishes unless `--keep-worktree`.
FSKit activation is optional. The immutable baseline includes the pinned
commit plus visible staged, unstaged and untracked state;
ignored files are excluded. It delivers a baseline-bound proposal ref
(refs/greppy/agent/<run_id>); inspect it with `git show` or apply it with
`greppy agent apply REF`. The agent has exactly one tool — `greppy` — covering
search/navigate/read/edit; commands run through that tool as
`bash-smart -- CMD`. The tool is write-confined to the worktree, a per-run
scratch dir (TMPDIR), the worktree's greppy store + lock namespace, and
~/.cargo/{registry,git}; reads and network stay open. Pass --no-sandbox
(or GREPPY_NO_SANDBOX=1) to disable. Repositories with submodules are not
supported yet (the agent worktree cannot reset them safely).

Localhost contract: greppy -p talks to an Anthropic-Messages-compatible
gateway at GREPPY_ENDPOINT (default http://127.0.0.1:8317). Plain HTTP and
https addresses work. The standard is CLIProxyAPI, which translates all major
chat formats/providers to that wire. GREPPY_MODEL / --model is the model id
passed through unchanged. If the gateway requires an API key (CLIProxyAPI
usually does), set GREPPY_API_KEY; it is sent as x-api-key and
Authorization: Bearer. There is no key flag on purpose — keys do not belong
on the command line.

Context limits: history is checkpointed once it reaches about 256 KiB. For a
model whose real window is larger, set its limits in agent-settings.json
(greppy agent /setup writes it; macOS ~/Library/Application Support/greppy,
Linux ~/.config/greppy, or GREPPY_CONFIG_DIR), keyed by the exact model id:
  \"models\": {\"M\": {\"context_window\": 1000000, \"compact_at_tokens\": 800000}}
The checkpoint then starts when the prompt size the gateway reports reaches
compact_at_tokens (default 80 % of context_window).

MCP servers added with `greppy mcp add` are available to every run.

Leading `-p` is reserved for the agent; to grep for the literal pattern `-p`,
use `greppy -e -p …` (or place `-p` later in the invocation).

Usage:
  greppy agent [\"INITIAL TASK\"]
  greppy agent stdio [--model M] [--endpoint URL] [--append-system-prompt TEXT]
  greppy -p \"TASK\" [--model M] [--endpoint URL] [--max-turns N]
                   [--deadline-secs N] [--apply] [--diff] [--keep-worktree]
                   [--isolated] [--no-sandbox] [--skip-selfcheck]
                   [--continue | --resume ID] [--json]
                   [--enable web|desktop] [--deliver JSON|FILE] [--on RUN_ID]
                   [--append-system-prompt TEXT]
  greppy -p --help
  greppy delivery list | show ID | accept ID | reject ID | export ID

Flags:
  --model M           Model for this run. Omit it to use the configured model,
                      the last one that worked, or the only one offered
  --endpoint URL      Gateway base URL (env GREPPY_ENDPOINT, else
                      http://127.0.0.1:8317)
  --max-output-tokens N
                      Verified finite positive per-response limit for --model
                      at this endpoint; also accepted by agent serve/stdio.
                      Omit it: greppy asks the provider and learns the limit
                      from its answer. Model/endpoint changes discard this value;
                      it is not persisted, a context size, or a turn budget.
  --effort LEVEL      How much the model thinks: low, medium, high, xhigh or max
                      (env GREPPY_EFFORT, or \"effort\" in agent-settings.json).
                      Omit it: the provider decides
  --max-turns N       Optional cap on action turns, followed by one tool-free
                      report turn (unlimited by default)
  --deadline-secs N   Wall-clock budget in seconds (env GREPPY_DEADLINE_SECS);
                      the loop stops between turns; tool calls already issued
                      run for at most 30 s past the deadline
  --apply             Apply only the Agent delta to the exact captured baseline;
                      the existing Git index remains byte-identical
  --diff              Print the full proposal patch after the stat
  --keep-worktree     Preserve the isolated workspace and private delta
  --isolated          One worktree and branch per task (default; required)
  --no-sandbox        Disable write-confinement (env GREPPY_NO_SANDBOX=1)
  --skip-selfcheck    Skip the startup capability self-check (env GREPPY_SKIP_SELFCHECK=1)
  --json              Stream newline-delimited JSON events on stdout (`greppy -p` only)
  --deliver JSON|FILE What the run has to hand in; greppy checks it:
                      {\"files\": [{\"path\": \"result.json\", \"schema\": \"result.schema.json\"}],
                       \"check\": \"python3 check.py\", \"attempts\": 3}
                      A failed check goes back to the agent, up to `attempts`
                      times in all; then the run ends as partial or blocked (exit 5)
  --on RUN_ID         Go on from what an earlier run handed in
  --enable CAP        Include web and/or desktop manuals from the first turn
                      (`--enable web`, `--enable desktop`, or `--enable web,desktop`)
  --append-system-prompt TEXT
                      Put the caller's instructions into the system prompt,
                      behind greppy's own signed prompt (also for agent stdio)

Interactive keys and commands (`greppy agent`):
  Enter               Send the prompt
  Shift/Alt+Enter     Insert a newline (when the terminal reports it)
  PageUp/PageDown     Scroll by a viewport page
  Mouse wheel         Scroll the transcript (Shift+drag still selects)
  End                 Resume follow-tail
  Tab / Shift+Tab     Completions and overlay choices
  Esc                 Close overlay, then completions
  Ctrl+C              Cancel a run at a safe tool boundary; idle exit;
                      twice to exit after the current non-interruptible tool
  /setup              Configure gateway, model, language, storage, sandbox,
                      acceleration, self-check, and workspace backend
  /help /clear /model /endpoint /usage /tools /copy /sessions /name /compact
  /exit /quit /q      Finish, restore the terminal, publish the proposal

Session flags:
  --continue          Restore this project's most recent session
  --resume ID         Restore a specific session id
                      (`greppy -p` and `greppy agent`)

Exit codes:
  0  ok (clean, proposal saved, or applied)
  2  no gateway / bad usage / missing model / unsupported repository
  3  agent or loop error (unsaved workspace retained for up to 24 hours)
  4  --apply refused (dirty target) or cherry-pick conflict (ref still available)
  5  incomplete (explicit turn limit or deadline reached; proposal saved)
";

/// Parsed `greppy -p` arguments (everything after the leading `-p` token).
#[derive(Debug, Clone, Parser, PartialEq, Eq)]
#[command(
    name = "greppy -p",
    override_help = LONG_HELP,
    disable_version_flag = true
)]
pub struct AgentArgs {
    /// The task for the agent.
    #[arg(value_name = "TASK")]
    pub task: Option<String>,

    /// Model id (required in one-shot mode; interactive mode can configure it).
    #[arg(long, env = "GREPPY_MODEL")]
    pub model: Option<String>,

    /// Anthropic-Messages gateway base URL.
    #[arg(long, env = "GREPPY_ENDPOINT", default_value = DEFAULT_ENDPOINT)]
    pub endpoint: String,

    /// Caller-verified finite positive response limit for this model and endpoint.
    #[arg(long, value_name = "N", requires = "model")]
    pub max_output_tokens: Option<OutputTokenLimit>,

    /// How much the model thinks: low, medium, high, xhigh or max. Also a
    /// setting (`effort`). Without either, the provider decides.
    #[arg(long, env = "GREPPY_EFFORT", value_name = "LEVEL")]
    pub effort: Option<Effort>,

    /// Maximum assistant turns.
    #[arg(long, default_value_t = DEFAULT_MAX_TURNS, value_name = "N")]
    pub max_turns: usize,

    /// Wall-clock budget in seconds (stops the loop between turns only).
    ///
    /// Also set by env `GREPPY_DEADLINE_SECS`.
    #[arg(long, env = "GREPPY_DEADLINE_SECS", value_name = "N")]
    pub deadline_secs: Option<u64>,

    /// Cherry-pick the proposal into the current checkout (staged).
    #[arg(long)]
    pub apply: bool,

    /// Print the full proposal patch after the stat.
    #[arg(long)]
    pub diff: bool,

    /// Preserve the portable namespace and private delta after a successful run.
    #[arg(long)]
    pub keep_worktree: bool,

    /// Give this task its own worktree and branch. This is the default.
    /// `--isolated=false` is rejected: parallel tasks must not share a checkout.
    #[arg(
        long,
        default_value_t = true,
        num_args = 0..=1,
        default_missing_value = "true",
        require_equals = true,
    )]
    pub isolated: bool,

    /// Disable shared immutable Base Store reuse for this run and build a
    /// complete private index. Intended for diagnostics and safe fallback.
    #[arg(long)]
    pub private_store: bool,

    /// Disable the write-confinement sandbox for tool subprocesses.
    ///
    /// Also set by env `GREPPY_NO_SANDBOX=1` (Boolish: 1/true/yes/y/on).
    #[arg(
        long,
        env = "GREPPY_NO_SANDBOX",
        value_parser = clap::builder::BoolishValueParser::new(),
        default_value_t = false,
        num_args = 0..=1,
        default_missing_value = "true",
        require_equals = true,
    )]
    pub no_sandbox: bool,

    /// Skip the startup capability self-check (index answers + worktree writable).
    ///
    /// Also set by env `GREPPY_SKIP_SELFCHECK=1` (Boolish: 1/true/yes/y/on).
    /// Deliberate bypass only — a failed self-check means the agent would
    /// silently degrade to a shell-only fallback.
    #[arg(
        long,
        env = "GREPPY_SKIP_SELFCHECK",
        value_parser = clap::builder::BoolishValueParser::new(),
        default_value_t = false,
        num_args = 0..=1,
        default_missing_value = "true",
        require_equals = true,
    )]
    pub skip_selfcheck: bool,

    /// Restore this project's most recent session.
    #[arg(long = "continue")]
    pub continue_session: bool,

    /// Restore a specific session by id.
    #[arg(long, value_name = "SESSION_ID", conflicts_with = "continue_session")]
    pub resume: Option<String>,

    /// Stream newline-delimited JSON events on stdout (`greppy -p` only).
    #[arg(long)]
    pub json: bool,

    /// What the run has to hand in: files, their JSON Schemas and a command that
    /// must succeed. JSON, or the path of a file that holds it.
    #[arg(long, value_name = "JSON|FILE")]
    pub deliver: Option<String>,

    /// Go on from what an earlier run handed in.
    #[arg(long, value_name = "RUN_ID", conflicts_with_all = ["continue_session", "resume"])]
    pub on: Option<String>,

    /// Include a capability manual from the first turn.
    ///
    /// Repeat the flag, or pass a comma-separated list: `--enable web,desktop`.
    /// Without it, the built-in agent sees only the short hint and desktop
    /// commands stay refused until `greppy capabilities enable`.
    #[arg(long, value_name = "web|desktop")]
    pub enable: Vec<String>,

    /// Instructions of the caller, placed in the system prompt behind greppy's
    /// own (not in the task). An embedding harness passes its rules here.
    #[arg(long, value_name = "TEXT")]
    pub append_system_prompt: Option<String>,
}

#[derive(Debug, Clone, Parser)]
#[command(name = "greppy agent serve", disable_version_flag = true)]
struct ServeArgs {
    /// Optional first task, queued after setup.
    #[arg(value_name = "TASK")]
    task: Option<String>,
    #[arg(long, env = "GREPPY_MODEL")]
    model: Option<String>,
    #[arg(long, env = "GREPPY_ENDPOINT", default_value = DEFAULT_ENDPOINT)]
    endpoint: String,
    /// Caller-verified response limit; discarded on model/endpoint changes.
    #[arg(long, value_name = "N", requires = "model")]
    max_output_tokens: Option<OutputTokenLimit>,
    /// How much the model thinks: low, medium, high, xhigh or max. Also a
    /// setting (`effort`). Without either, the provider decides.
    #[arg(long, env = "GREPPY_EFFORT", value_name = "LEVEL")]
    effort: Option<Effort>,
    #[arg(long = "continue")]
    continue_session: bool,
    #[arg(long, value_name = "SESSION_ID", conflicts_with = "continue_session")]
    resume: Option<String>,
    #[arg(long, value_name = "N")]
    idle_timeout_secs: Option<u64>,
    #[arg(long, default_value_t = DEFAULT_MAX_TURNS, hide = true)]
    max_turns: usize,
    #[arg(long, hide = true)]
    private_store: bool,
    #[arg(
        long,
        env = "GREPPY_NO_SANDBOX",
        value_parser = clap::builder::BoolishValueParser::new(),
        default_value_t = false,
        num_args = 0..=1,
        default_missing_value = "true",
        require_equals = true,
    )]
    no_sandbox: bool,
    #[arg(
        long,
        env = "GREPPY_SKIP_SELFCHECK",
        value_parser = clap::builder::BoolishValueParser::new(),
        default_value_t = false,
        num_args = 0..=1,
        default_missing_value = "true",
        require_equals = true,
    )]
    skip_selfcheck: bool,
    /// Include a capability manual from the first turn (`web`, `desktop`, or both).
    #[arg(long, value_name = "web|desktop")]
    enable: Vec<String>,
    /// Instructions of the caller, placed in the system prompt behind greppy's own.
    #[arg(long, value_name = "TEXT")]
    append_system_prompt: Option<String>,
}

/// Data root and logical project used by the agent session store for `repo_root`.
///
/// Matches `run_agent`: `GREPPY_STORE_DIR` via [`greppy_core::cache::data_root`]
/// and the same logical project identity, ignoring a stale
/// `GREPPY_PROJECT_IDENTITY` so worktree cache names cannot leak in.
pub fn agent_session_store_identity(repo_root: &Path) -> (PathBuf, String) {
    let data_root = greppy_core::cache::data_root();
    let logical_project = greppy_core::workspace::project_identity_from_workspace(repo_root);
    (data_root, logical_project)
}

/// True when argv (after greppy-owned globals) starts with `-p`.
pub fn is_agent_p_invocation(argv: &[std::ffi::OsString]) -> bool {
    let rest = super::grep_passthrough_args(argv);
    rest.first().is_some_and(|t| t == "-p")
}

/// True when argv (after greppy-owned globals) starts with `agent`.
pub fn is_agent_tui_invocation(argv: &[std::ffi::OsString]) -> bool {
    let rest = super::grep_passthrough_args(argv);
    rest.first().is_some_and(|token| token == "agent")
}

/// Parse and run `greppy -p …`. Caller must have verified [`is_agent_p_invocation`].
pub fn run_agent_p(argv: &[std::ffi::OsString]) -> u8 {
    run_agent_invocation(argv, false)
}

/// Parse and run `greppy agent …` in the full-screen interactive UI.
pub fn run_agent_tui(argv: &[std::ffi::OsString]) -> u8 {
    if std::env::var_os(greppy_agent::AGENT_RUN_ENV).is_some() {
        eprintln!("greppy agent: refusing a nested agent run; carry out the task directly");
        return EXIT_USAGE;
    }
    let rest = super::grep_passthrough_args(argv);
    if rest.get(1).is_some_and(|token| token == "stdio") {
        return crate::agent_acp::run(rest);
    }
    if rest.get(1).is_some_and(|token| token == "serve") {
        return run_agent_serve_invocation(rest);
    }
    run_agent_invocation(argv, true)
}

fn run_agent_serve_invocation(rest: &[std::ffi::OsString]) -> u8 {
    let mut argv = vec![std::ffi::OsString::from("greppy agent serve")];
    argv.extend(rest.iter().skip(2).cloned());
    let mut serve = match ServeArgs::try_parse_from(argv) {
        Ok(args) => args,
        Err(error) => {
            use clap::error::ErrorKind;
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                let _ = error.print();
                return EXIT_OK;
            }
            let _ = error.print();
            return EXIT_USAGE;
        }
    };
    #[cfg(not(unix))]
    {
        let _ = serve;
        eprintln!("greppy agent serve: Unix domain sockets are unsupported on this platform");
        EXIT_USAGE
    }
    #[cfg(unix)]
    {
        if let Some(resume) = serve.resume.as_deref() {
            serve.resume = Some(crate::agent_sessions::session_id_from_ref(resume).to_string());
        }
        if serve
            .model
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            eprintln!("error: --model is required (or set GREPPY_MODEL)");
            return EXIT_USAGE;
        }
        let args = AgentArgs {
            task: serve.task,
            model: serve.model,
            endpoint: serve.endpoint,
            max_output_tokens: serve.max_output_tokens,
            effort: serve.effort,
            max_turns: serve.max_turns,
            deadline_secs: None,
            apply: false,
            diff: false,
            keep_worktree: false,
            isolated: true,
            private_store: serve.private_store,
            no_sandbox: serve.no_sandbox,
            skip_selfcheck: serve.skip_selfcheck,
            continue_session: serve.continue_session,
            resume: serve.resume,
            json: true,
            deliver: None,
            on: None,
            enable: serve.enable,
            append_system_prompt: serve.append_system_prompt,
        };
        run_agent(
            args,
            false,
            true,
            serve.idle_timeout_secs,
            None,
            crate::agent_tui::AgentSettings::default(),
        )
    }
}

fn run_agent_invocation(argv: &[std::ffi::OsString], interactive: bool) -> u8 {
    // Set for every tool subprocess of a running agent: refuse nesting on
    // every path (plain greppy argv and bash-smart).
    if std::env::var_os(greppy_agent::AGENT_RUN_ENV).is_some() {
        eprintln!(
            "greppy -p: refusing a nested agent run — you are already inside an \
             agent; carry out the task directly."
        );
        return EXIT_USAGE;
    }
    let rest = super::grep_passthrough_args(argv);
    debug_assert!(rest
        .first()
        .is_some_and(|token| { token == if interactive { "agent" } else { "-p" } }));
    let after_p: Vec<std::ffi::OsString> = rest.iter().skip(1).cloned().collect();

    // Build a synthetic argv for clap: program name + flags/task after -p.
    let mut clap_argv: Vec<std::ffi::OsString> = Vec::with_capacity(after_p.len() + 1);
    clap_argv.push(std::ffi::OsString::from(if interactive {
        "greppy agent"
    } else {
        "greppy -p"
    }));
    clap_argv.extend(after_p.iter().cloned());

    let mut args = match AgentArgs::try_parse_from(&clap_argv) {
        Ok(a) => a,
        Err(e) => {
            use clap::error::ErrorKind;
            if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) {
                let _ = e.print();
                return EXIT_OK;
            }
            // Missing required clap bits: print short usage pointer.
            let msg = e.to_string();
            let first = msg.lines().next().unwrap_or("invalid arguments");
            eprintln!("{first}");
            eprintln!("usage: greppy -p \"TASK\" [--model M] …  (details: greppy -p --help)");
            return EXIT_USAGE;
        }
    };

    // `--resume` takes either a bare id or a `greppy://sessions/<id>` handle.
    if let Some(resume) = args.resume.as_deref() {
        args.resume = Some(crate::agent_sessions::session_id_from_ref(resume).to_string());
    }

    let mut settings = crate::agent_tui::AgentSettings::default();
    if interactive {
        settings = crate::agent_tui::AgentSettings::load();
        apply_interactive_settings(&mut args, &after_p, &settings);
    } else if args.model.is_none() {
        let named = has_long_option(&after_p, "--endpoint")
            || std::env::var_os("GREPPY_ENDPOINT").is_some();
        match choose_model(
            &crate::agent_tui::AgentSettings::load(),
            named.then_some(args.endpoint.as_str()),
            |endpoint| gateway_client(endpoint, "").list_models().ok(),
        ) {
            Ok((route, reason)) => {
                eprintln!("model: {} at {} ({reason})", route.model, route.endpoint);
                args.model = Some(route.model);
                args.endpoint = route.endpoint;
            }
            Err(message) => {
                eprintln!("{message}");
                return EXIT_USAGE;
            }
        }
    }

    if let Err(code) = validate_args(&args, interactive) {
        return code;
    }
    if interactive && !crate::agent_tui::tty_suitable() {
        return crate::agent_tui::refuse_nontty();
    }

    let bootstrap = if interactive {
        match crate::agent_tui::BootstrapScreen::enter() {
            Ok(screen) => Some(screen),
            Err(error) => {
                eprintln!("greppy agent: cannot initialize startup screen: {error}");
                return EXIT_AGENT;
            }
        }
    } else {
        None
    };

    let used = args
        .model
        .clone()
        .map(|model| crate::agent_tui::ModelRoute {
            endpoint: args.endpoint.trim().to_owned(),
            model: model.trim().to_owned(),
        });
    let code = run_agent(args, interactive, false, None, bootstrap, settings);
    if code == EXIT_OK && !interactive {
        let mut settings = crate::agent_tui::AgentSettings::load();
        if used.is_some() && settings.last_used != used {
            settings.last_used = used;
            if let Err(error) = settings.save() {
                eprintln!("greppy: model choice not saved: {error}");
            }
        }
    }
    code
}

/// Model and gateway for a `greppy -p` without `--model`: the configured one,
/// else the last one that worked, else the only one the gateway offers.
/// `endpoint` is the gateway the caller named, if any.
fn choose_model(
    settings: &crate::agent_tui::AgentSettings,
    endpoint: Option<&str>,
    offered: impl Fn(&str) -> Option<Vec<String>>,
) -> Result<(crate::agent_tui::ModelRoute, &'static str), String> {
    use crate::agent_tui::ModelRoute;
    let at_named = |route: &ModelRoute| endpoint.is_none_or(|named| named == route.endpoint);
    let saved_endpoint = settings
        .endpoint
        .as_deref()
        .filter(|e| !e.trim().is_empty());
    if let Some(model) = settings.model.as_deref().filter(|m| !m.trim().is_empty()) {
        let route = ModelRoute {
            endpoint: saved_endpoint
                .or(endpoint)
                .unwrap_or(DEFAULT_ENDPOINT)
                .into(),
            model: model.into(),
        };
        if at_named(&route) {
            return Ok((route, "configured"));
        }
    }
    if let Some(route) = settings.last_used.clone().filter(at_named) {
        return Ok((route, "used last"));
    }
    let endpoint = endpoint.or(saved_endpoint).unwrap_or(DEFAULT_ENDPOINT);
    let next = "Choose one with --model NAME; greppy remembers it.";
    match offered(endpoint) {
        Some(mut models) if models.len() == 1 => Ok((
            ModelRoute {
                endpoint: endpoint.into(),
                model: models.remove(0),
            },
            "the only one offered",
        )),
        Some(models) if !models.is_empty() => Err(format!(
            "greppy -p: no model chosen yet. {endpoint} offers:\n  {}\n{next}",
            models.join("\n  ")
        )),
        _ => Err(format!(
            "greppy -p: no model chosen yet, and {endpoint} does not list its models.\n\
             {next} Another gateway: --endpoint URL; a key: GREPPY_API_KEY."
        )),
    }
}

/// Client for one route, with the key from the environment and the model
/// limits greppy has learned so far.
fn gateway_client(endpoint: &str, model: &str) -> Client {
    let key = std::env::var("GREPPY_API_KEY").ok();
    client_for_endpoint(endpoint, model, key.as_deref())
}

fn has_long_option(argv: &[std::ffi::OsString], name: &str) -> bool {
    argv.iter().any(|value| {
        let value = value.to_string_lossy();
        value == name || value.starts_with(&format!("{name}="))
    })
}

fn apply_interactive_settings(
    args: &mut AgentArgs,
    argv: &[std::ffi::OsString],
    settings: &crate::agent_tui::AgentSettings,
) {
    if args.model.is_none() {
        args.model = settings.model.clone();
    }
    if !has_long_option(argv, "--endpoint") && std::env::var_os("GREPPY_ENDPOINT").is_none() {
        if let Some(endpoint) = settings
            .endpoint
            .as_ref()
            .filter(|value| !value.trim().is_empty())
        {
            if args.endpoint != *endpoint {
                args.max_output_tokens = None;
            }
            args.endpoint = endpoint.clone();
        }
    }
    if !has_long_option(argv, "--private-store") {
        args.private_store |= settings.private_store;
    }
    if !has_long_option(argv, "--no-sandbox") && std::env::var_os("GREPPY_NO_SANDBOX").is_none() {
        args.no_sandbox = settings.no_sandbox;
    }
    if !has_long_option(argv, "--skip-selfcheck")
        && std::env::var_os("GREPPY_SKIP_SELFCHECK").is_none()
    {
        args.skip_selfcheck = settings.skip_selfcheck;
    }
    if std::env::var_os("GREPPY_DEVICE").is_none()
        && std::env::var_os("GREPPY_NO_GPU").is_none()
        && settings.acceleration == "cpu"
    {
        // This runs before workspace/index threads are created.
        unsafe { std::env::set_var("GREPPY_NO_GPU", "1") };
    }
}

fn validate_args(args: &AgentArgs, interactive: bool) -> Result<(), u8> {
    if let Some(id) = args.resume.as_deref() {
        if !SessionStore::is_valid_id(id) {
            eprintln!("error: invalid session id: {id}");
            return Err(EXIT_USAGE);
        }
    }
    if args.json && interactive {
        eprintln!("error: --json is only valid with `greppy -p`");
        return Err(EXIT_USAGE);
    }
    if interactive && (args.deliver.is_some() || args.on.is_some()) {
        eprintln!("error: --deliver and --on are only valid with `greppy -p`");
        return Err(EXIT_USAGE);
    }
    let task = args.task.as_deref().map(str::trim).unwrap_or("");
    if !interactive && task.is_empty() {
        eprintln!("error: missing TASK");
        eprintln!("usage: greppy -p \"TASK\" [--model M] …  (details: greppy -p --help)");
        return Err(EXIT_USAGE);
    }
    let model = args.model.as_deref().map(str::trim).unwrap_or("");
    if model.is_empty() && !interactive {
        eprintln!("error: --model is required (or set GREPPY_MODEL)");
        eprintln!("details: greppy -p --help");
        return Err(EXIT_USAGE);
    }
    Ok(())
}

fn resolve_headless_session_record(
    store: &SessionStore,
    project: &str,
    model: &str,
    run_id: &str,
    continue_session: bool,
    resume: Option<&str>,
) -> Result<(SessionRecord, bool), (u8, String)> {
    if let Some(id) = resume {
        match store.load(id) {
            Ok(record) => Ok((record, true)),
            Err(error) => Err((
                EXIT_USAGE,
                format!("greppy -p: cannot resume session {id}: {error}"),
            )),
        }
    } else if continue_session {
        match store.latest() {
            Ok(Some(record)) => Ok((record, true)),
            Ok(None) => Err((
                EXIT_USAGE,
                "greppy -p: no previous session for this project".to_string(),
            )),
            Err(error) => Err((
                EXIT_USAGE,
                format!("greppy -p: cannot resume session: {error}"),
            )),
        }
    } else {
        let mut record = SessionRecord::new(
            new_session_id(),
            project.to_string(),
            model.to_string(),
            run_id.to_string(),
        );
        record.source = "headless".to_string();
        Ok((record, false))
    }
}

fn run_agent(
    args: AgentArgs,
    interactive: bool,
    serve: bool,
    idle_timeout_secs: Option<u64>,
    mut bootstrap: Option<crate::agent_tui::BootstrapScreen>,
    settings: crate::agent_tui::AgentSettings,
) -> u8 {
    if !args.isolated {
        eprintln!(
            "greppy -p: each task uses its own worktree (--isolated is the default and cannot be turned off)"
        );
        return EXIT_USAGE;
    }
    choose_effort(args.effort);
    let task = args.task.as_deref().unwrap_or("").trim().to_string();
    let mut model = args.model.as_deref().unwrap_or("").trim().to_string();
    let endpoint = args.endpoint.trim().to_string();

    let cwd = match std::env::current_dir() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("greppy -p: cannot resolve current directory: {e}");
            return EXIT_AGENT;
        }
    };
    let one_shot = !interactive && !serve;
    let start_folder = cwd.clone();
    let mut ending = crate::delivery::Ending::default();
    let cwd = match greppy_agent::ensure_agent_repository(&cwd) {
        Ok((path, scratch)) => {
            ending.folder = scratch.then(|| start_folder.clone());
            if scratch {
                let label = if interactive {
                    "greppy agent"
                } else {
                    "greppy -p"
                };
                eprintln!(
                    "{label}: current directory is not a Git repository; using scratch workspace {}",
                    path.display()
                );
            }
            path
        }
        Err(error) => {
            eprintln!("greppy -p: cannot prepare a workspace outside a Git repository: {error}");
            return EXIT_AGENT;
        }
    };
    // Read before the run: what the agent does cannot change what is expected.
    if let Some(source) = args.deliver.as_deref() {
        let root = crate::delivery::repository_root(&cwd);
        match crate::delivery::Contract::read(source, &[&start_folder, &root]) {
            Ok(contract) => ending.contract = Some(contract),
            Err(error) => {
                eprintln!("greppy -p: --deliver: {error}");
                return EXIT_USAGE;
            }
        }
    }
    let earlier = match args.on.as_deref().map(crate::delivery::load).transpose() {
        Ok(earlier) => earlier,
        Err(error) => {
            eprintln!("greppy -p: --on: {error}");
            return EXIT_USAGE;
        }
    };
    let shared_data_root = greppy_core::cache::data_root();
    ending.data_root = shared_data_root.clone();
    // Capture operator TMPDIR before replacing it with per-workspace scratch.
    // Expand IDs must survive the mandatory deletion of that workspace.
    let output_storage = std::env::temp_dir().join("greppy-agent-output");
    let deadline_total = args.deadline_secs.map(Duration::from_secs);
    let deadline = deadline_total.map(|total| Instant::now() + total);

    // Stable and disposable agent worktrees have cache/run-id basenames that
    // are unrelated to the source repository. Pin one logical project name so
    // Base and Delta rows resolve identically in every worktree.
    std::env::remove_var(greppy_core::PROJECT_IDENTITY_ENV);
    let logical_project = greppy_core::project_identity(&cwd);
    std::env::set_var(greppy_core::PROJECT_IDENTITY_ENV, &logical_project);

    // Refuse unsupported repositories (e.g. tracked submodules) BEFORE any
    // worktree is created and BEFORE contacting the gateway.
    let run_id = make_run_id();
    let _runtime_dir_cleanup = AgentRuntimeDirCleanup::new(&run_id);
    let mut json = args.json.then(crate::agent_json::JsonEmitter::new);
    let mut json_session = crate::agent_json::JsonSession {
        session_id: String::new(),
        run_id: run_id.clone(),
        project: logical_project.clone(),
        worktree: String::new(),
        branch: git_branch(&cwd),
        model: model.clone(),
        endpoint: endpoint.clone(),
        sandbox: "disabled".to_string(),
        resumed: false,
        delivery: None,
    };
    let session_store = SessionStore::new(&shared_data_root, &logical_project);
    let mut headless_session = if interactive {
        None
    } else {
        match resolve_headless_session_record(
            &session_store,
            &logical_project,
            &model,
            &run_id,
            args.continue_session,
            args.resume.as_deref(),
        ) {
            Ok((record, resumed)) => {
                eprintln!("session: {}", record.id);
                json_session.session_id = record.id.clone();
                json_session.resumed = resumed;
                let mut record = record;
                if serve && !resumed {
                    record.source = "serve".to_string();
                }
                Some((record, resumed))
            }
            Err((code, message)) => {
                eprintln!("{message}");
                json_session.session_id = args.resume.clone().unwrap_or_default();
                json_session.resumed = args.continue_session || args.resume.is_some();
                return crate::agent_json::emit_error_result_opt(
                    json.as_mut(),
                    &json_session,
                    code,
                    &message,
                );
            }
        }
    };
    let workspace = match AgentWorkspace::create(&cwd, &run_id) {
        Ok(ws) => ws,
        Err(WorkspaceError::Unsupported(reason)) => {
            // Stable user-facing message for the submodule case; fall back to
            // the typed reason for any future Unsupported variants.
            let message = if reason.contains("gitmodules") || reason.contains("submodule") {
                "greppy -p does not support repositories with submodules yet — \
                     the agent worktree cannot reset them safely. Run the task \
                     without -p, or remove the submodule from the working branch."
                    .to_string()
            } else {
                format!("greppy -p: unsupported repository: {reason}")
            };
            eprintln!("{message}");
            return crate::agent_json::emit_error_result_opt(
                json.as_mut(),
                &json_session,
                EXIT_USAGE,
                &message,
            );
        }
        Err(WorkspaceError::AdapterUnavailable(reason)) => {
            let message = format!("greppy -p: cannot prepare an isolated workspace: {reason}");
            eprintln!("{message}");
            return crate::agent_json::emit_error_result_opt(
                json.as_mut(),
                &json_session,
                EXIT_USAGE,
                &message,
            );
        }
        Err(e @ WorkspaceError::Tampered { .. }) => {
            // Create/reuse-reset can surface Tampered when an existing stable
            // tree fails identity during a path that re-raises rather than
            // discards; keep the consistent exit-3 shape.
            report_tampered(&e, None);
            return crate::agent_json::emit_error_result_opt(
                json.as_mut(),
                &json_session,
                EXIT_AGENT,
                &e.to_string(),
            );
        }
        Err(e) => {
            let message = format!("greppy -p: workspace create failed: {e}");
            eprintln!("{message}");
            return crate::agent_json::emit_error_result_opt(
                json.as_mut(),
                &json_session,
                EXIT_AGENT,
                &message,
            );
        }
    };
    let resume_record = if interactive && (args.continue_session || args.resume.is_some()) {
        match resolve_headless_session_record(
            &session_store,
            &logical_project,
            &model,
            &run_id,
            args.continue_session,
            args.resume.as_deref(),
        ) {
            Ok((record, _)) => Some(record),
            Err((code, message)) => {
                let _ = workspace.cleanup();
                // The TUI has no JSON stream: leave the bootstrap screen first so
                // the reason is printed on the restored terminal, in TUI words.
                drop(bootstrap.take());
                let message = match message.strip_prefix("greppy -p: ") {
                    Some("no previous session for this project") => {
                        "greppy agent: no previous interactive session for this project".to_string()
                    }
                    Some(rest) => format!("greppy agent: {rest}"),
                    None => message,
                };
                eprintln!("{message}");
                return crate::agent_json::emit_error_result_opt(
                    json.as_mut(),
                    &json_session,
                    code,
                    &message,
                );
            }
        }
    } else {
        headless_session
            .as_ref()
            .filter(|(_, resumed)| *resumed)
            .map(|(record, _)| record.clone())
    };
    if let Some(record) = resume_record {
        if !record.proposal_ref.is_empty() {
            if let Err(error) = workspace.restore_proposal(&record.proposal_ref) {
                let message = format!("greppy agent: cannot restore prior proposal: {error}");
                eprintln!("{message}");
                let _ = workspace.cleanup();
                return crate::agent_json::emit_error_result_opt(
                    json.as_mut(),
                    &json_session,
                    EXIT_AGENT,
                    &message,
                );
            }
        }
    }
    json_session.worktree = workspace.worktree_path().display().to_string();
    json_session.branch = workspace.task_branch();
    if let Some(earlier) = &earlier {
        let ref_name = earlier["ref"].as_str().unwrap_or_default();
        if let Err(error) = workspace.restore_proposal(ref_name) {
            let message = format!(
                "greppy -p: cannot go on from {}: the repository is not as it was when \
                 that run started ({error})",
                args.on.as_deref().unwrap_or_default()
            );
            eprintln!("{message}");
            let _ = workspace.cleanup();
            return crate::agent_json::emit_error_result_opt(
                json.as_mut(),
                &json_session,
                EXIT_USAGE,
                &message,
            );
        }
    }
    if bootstrap
        .as_ref()
        .is_some_and(crate::agent_tui::BootstrapScreen::cancelled)
    {
        if let Err(error) = workspace.cleanup() {
            eprintln!("greppy agent: cancelled workspace cleanup failed: {error}");
            return EXIT_AGENT;
        }
        return EXIT_CANCELLED;
    }
    if let Some(screen) = bootstrap.as_mut() {
        screen.advance(1, "Preparing persistent data store");
    }

    let mut client = gateway_client(&endpoint, &model);
    if !interactive && !serve {
        match client.probe() {
            Ok(()) => {}
            // The model is named, so its list is not needed. If the gateway is
            // gone after all, the first request says so after its retries.
            Err(ProbeError::TimedOut(detail)) => eprintln!(
                "greppy -p: {endpoint} has not listed its models in time; \
                 continuing with {model}. Cause: {detail}"
            ),
            Err(ProbeError::Unreachable(detail)) => {
                let message = format!(
                    "greppy -p needs a local model gateway and found none at {endpoint}.\n\
                 Cause: {detail}\n\
                 Start one (standard: CLIProxyAPI on 127.0.0.1:8317) or set\n\
                 GREPPY_ENDPOINT / --endpoint. Details: greppy -p --help"
                );
                eprintln!("{message}");
                keep_worktree_on_error(&workspace);
                return fail_run(
                    &workspace,
                    json.as_mut(),
                    &mut json_session,
                    &mut ending,
                    one_shot,
                    EXIT_USAGE,
                    &message,
                );
            }
            Err(ProbeError::BadResponse(detail)) => {
                let message = format!(
                    "greppy -p reached {endpoint}, but the gateway rejected the probe:\n\
                 {detail}\n\
                 If it requires an API key, set GREPPY_API_KEY. Details: greppy -p --help"
                );
                eprintln!("{message}");
                keep_worktree_on_error(&workspace);
                return fail_run(
                    &workspace,
                    json.as_mut(),
                    &mut json_session,
                    &mut ending,
                    one_shot,
                    EXIT_USAGE,
                    &message,
                );
            }
        }
    } else if model.is_empty() {
        model = "auto".into();
        json_session.model = model.clone();
        client = gateway_client(&endpoint, &model);
    }

    // Isolate greppy's on-disk store for this agent run into a dedicated data
    // root (not the operator's global greppy data). Prewarm + tool children
    // share it via GREPPY_STORE_DIR; the sandbox grants only this tree, not
    // the platform-wide Application Support / XDG data path.
    let agent_data = workspace.agent_data_root();
    if let Err(e) = std::fs::create_dir_all(&agent_data) {
        let message = format!("greppy -p: cannot create agent data root: {e}");
        eprintln!("{message}");
        keep_worktree_on_error(&workspace);
        return fail_run(
            &workspace,
            json.as_mut(),
            &mut json_session,
            &mut ending,
            one_shot,
            EXIT_AGENT,
            &message,
        );
    }

    // A graphics card embeds a repository in moments and the run waits for it.
    // A processor takes minutes to hours: there the run starts with the graph,
    // and the meanings follow while the model is answering.
    let embeds_later = (!interactive).then(crate::embeds_on_processor).flatten();
    let prepared_base = if args.private_store {
        crate::store_cow::configure_private_environment("explicit --private-store");
        if !interactive {
            eprintln!("store mode: private (--private-store)");
        }
        None
    } else if interactive {
        match crate::store_cow::try_reuse_base_store(&workspace, &shared_data_root) {
            Ok(Some(prepared)) => Some(prepared),
            Ok(None) => {
                crate::store_cow::configure_private_environment(
                    "shared Base not ready; using persistent interactive index",
                );
                None
            }
            Err(error) => {
                crate::store_cow::configure_private_environment(&error.to_string());
                None
            }
        }
    } else {
        match crate::store_cow::prepare_base_store(
            &workspace,
            &shared_data_root,
            crate::EmbeddingCliArgs {
                device: None,
                no_gpu: false,
            },
            embeds_later.is_some(),
            deadline,
            None,
        ) {
            Ok(prepared) => {
                if !interactive {
                    eprintln!(
                        "store mode: overlay (Base {}, {})",
                        &prepared.identity_hash[..12],
                        if prepared.reused {
                            "reused"
                        } else {
                            "published"
                        }
                    );
                }
                Some(prepared)
            }
            Err(error) => {
                let deadline_reached = deadline.is_some_and(|limit| Instant::now() >= limit);
                let (exit, message) = if deadline_reached {
                    (
                        EXIT_INCOMPLETE,
                        format!(
                            "greppy -p: deadline reached while waiting for shared Base ({error})"
                        ),
                    )
                } else {
                    (
                        EXIT_AGENT,
                        format!(
                            "greppy -p: shared Base unavailable ({error}) — agent start aborted before the first model call"
                        ),
                    )
                };
                eprintln!("{message}");
                let exit = fail_run(
                    &workspace,
                    json.as_mut(),
                    &mut json_session,
                    &mut ending,
                    one_shot,
                    exit,
                    &message,
                );
                if args.keep_worktree {
                    keep_worktree_on_error(&workspace);
                } else if let Err(cleanup_error) = workspace.cleanup() {
                    eprintln!(
                        "greppy -p: failed to clean the aborted portable workspace: {cleanup_error}"
                    );
                }
                return exit;
            }
        }
    };
    if bootstrap
        .as_ref()
        .is_some_and(crate::agent_tui::BootstrapScreen::cancelled)
    {
        if let Err(error) = workspace.cleanup() {
            eprintln!("greppy agent: cancelled workspace cleanup failed: {error}");
            return EXIT_AGENT;
        }
        return EXIT_CANCELLED;
    }
    if let Some(screen) = bootstrap.as_mut() {
        screen.advance(2, "Starting background services");
    }
    // The graph belongs to the run, the models and embeddings to everybody:
    // a run used to unpack 260 MB of its own and embed the repository again.
    std::env::set_var(
        greppy_core::cache::ENV_SHARED_INFERENCE_ROOT,
        greppy_core::cache::shared_inference_root(),
    );
    std::env::set_var("GREPPY_STORE_DIR", &agent_data);
    if let Some(prepared) = &prepared_base {
        crate::store_cow::configure_overlay_environment(prepared, workspace.base_commit());
    }

    // Headless runs still prewarm synchronously. Interactive runs launch and
    // monitor the same index job only after the full TUI is visible.
    if !interactive {
        ensure_semantic_index(workspace.worktree_path(), args.json, embeds_later.is_none());
    }
    if bootstrap
        .as_ref()
        .is_some_and(crate::agent_tui::BootstrapScreen::cancelled)
    {
        if let Err(error) = workspace.cleanup() {
            eprintln!("greppy agent: cancelled workspace cleanup failed: {error}");
            return EXIT_AGENT;
        }
        return EXIT_CANCELLED;
    }
    if let Some(screen) = bootstrap.as_mut() {
        screen.advance(3, "Checking execution environment");
    }

    // Per-run scratch (TMPDIR for tool children). Outside the stable-worktree
    // parent and lock sibling so those stay non-writable to tools.
    let scratch_dir = workspace.agent_scratch_root();
    if let Err(e) = std::fs::create_dir_all(&scratch_dir) {
        let message = format!("greppy -p: cannot create agent scratch dir: {e}");
        eprintln!("{message}");
        keep_worktree_on_error(&workspace);
        return fail_run(
            &workspace,
            json.as_mut(),
            &mut json_session,
            &mut ending,
            one_shot,
            EXIT_AGENT,
            &message,
        );
    }

    let sandbox_mode = match resolve_sandbox_mode(
        &args,
        workspace.worktree_path(),
        workspace.linked_git_dir(),
        &run_id,
        &scratch_dir,
        &agent_data,
    ) {
        Ok(mode) => mode,
        Err(code) => {
            keep_worktree_on_error(&workspace);
            return fail_run(
                &workspace,
                json.as_mut(),
                &mut json_session,
                &mut ending,
                one_shot,
                code,
                "greppy -p: sandbox setup failed",
            );
        }
    };
    json_session.sandbox = match &sandbox_mode {
        SandboxMode::Off => "disabled",
        SandboxMode::Enforce(_) => "confined",
    }
    .to_string();

    // Point tool children at the per-run scratch (also used by temp-file APIs
    // that honour TMPDIR). Set for the remainder of this process so every
    // sandboxed spawn inherits it without re-plumbing Command env.
    std::env::set_var("TMPDIR", &scratch_dir);
    // Some platforms also honour TMP/TEMP.
    std::env::set_var("TMP", &scratch_dir);
    std::env::set_var("TEMP", &scratch_dir);
    // The model and the project's own scripts call `git` too.
    if let Err(error) = greppy_git::offer_to_children(&scratch_dir.join("bin")) {
        eprintln!("greppy -p: commands of this run find no git: {error}");
    }

    let capabilities = match greppy_agent::CapabilitySet::parse_list(&args.enable) {
        Ok(capabilities) => capabilities,
        Err(error) => {
            eprintln!("greppy -p: {error}");
            return EXIT_USAGE;
        }
    };

    let mut env = match GreppyEnv::new(workspace.worktree_path().to_path_buf()) {
        Ok(env) => env
            .with_deadline(deadline)
            .with_output_owner(cwd.clone())
            .with_output_storage(output_storage)
            .with_sandbox(sandbox_mode.clone())
            .with_capabilities(capabilities)
            .with_mcp(std::sync::Arc::new(greppy_agent::mcp::McpHub::from_file(
                &crate::mcp::config_path(),
                Default::default(),
                workspace.worktree_path(),
            )))
            .with_context_status(
                workspace.run_id().to_owned(),
                crate::context_status::agent_notice,
            ),
        Err(e) => {
            let message = format!("greppy -p: cannot build greppy env: {e}");
            eprintln!("{message}");
            keep_worktree_on_error(&workspace);
            return fail_run(
                &workspace,
                json.as_mut(),
                &mut json_session,
                &mut ending,
                one_shot,
                EXIT_AGENT,
                &message,
            );
        }
    };
    let watch = ending.contract.as_ref();
    if let Some(look) = watch.and_then(|contract| contract.watch(workspace.worktree_path())) {
        env.set_work_hook(look);
    }
    if let Some(screen) = bootstrap.as_mut() {
        screen.advance(4, "Opening interactive session");
    }

    // Capability self-check: fail loudly before the model loop rather than
    // silently degrading to a shell-only agent when index or sandbox is broken.
    if !interactive && !args.skip_selfcheck {
        match env.startup_self_check() {
            Ok(ok) => {
                if ok.legitimate_empty_index {
                    eprintln!("self-check ok — healthy empty index, worktree writable");
                } else if ok.unrecognized_census_shape {
                    eprintln!(
                        "self-check ok — index answers (census shape unrecognized), worktree writable"
                    );
                } else {
                    eprintln!("self-check ok — index answers, worktree writable");
                }
            }
            Err(err) => {
                let message = err.diagnostic();
                eprintln!("{message}");
                keep_worktree_on_error(&workspace);
                return fail_run(
                    &workspace,
                    json.as_mut(),
                    &mut json_session,
                    &mut ending,
                    one_shot,
                    EXIT_AGENT,
                    &message,
                );
            }
        }
    }

    // Not before the self-check, which wants an index at rest.
    let embedding_job = embeds_later
        .and_then(|cfg| crate::spawn_agent_background_embed(workspace.worktree_path(), &cfg))
        .map(JobOfThisRun);

    let _ = greppy_agent::greppy_env::BEFORE_GREPPY_CALL.set(crate::start_embed_daemon_for);

    let prompt_mode = if serve {
        BuiltinPromptMode::Serve
    } else if interactive {
        BuiltinPromptMode::Interactive
    } else {
        BuiltinPromptMode::OneShot
    };
    let mut config = AgentConfig {
        max_turns: args.max_turns,
        context_summary: headless_session
            .as_ref()
            .and_then(|(record, _)| record.context_summary.clone()),
        system: Some(greppy_agent::system_prompt_with_appended(
            prompt_mode,
            capabilities,
            args.append_system_prompt.as_deref(),
        )),
        model: model.clone(),
        deadline,
        deadline_total,
        // Model limits apply to `greppy -p` too; the rest of the interactive
        // settings does not.
        compact_at_tokens: if interactive {
            settings.compaction_thresholds()
        } else {
            crate::agent_tui::AgentSettings::load().compaction_thresholds()
        },
        ..AgentConfig::default()
    }
    .with_max_tokens(
        args.max_output_tokens
            .map_or(u64::MAX, OutputTokenLimit::get),
    );
    #[cfg(unix)]
    let _headless_signals = if !interactive && !serve {
        let cancel = Arc::new(AtomicBool::new(false));
        config.cancel = Some(Arc::clone(&cancel));
        Some(headless_signals::Guard::install(cancel))
    } else {
        None
    };
    #[cfg(not(unix))]
    let _headless_signals = if !interactive && !serve {
        config.cancel = Some(Arc::new(AtomicBool::new(false)));
        Some(())
    } else {
        None
    };

    let repository = cwd
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("repository")
        .to_string();
    let session = if interactive {
        // Gateway discovery belongs to the visible setup phase in the worker;
        // never block before entering the alternate-screen UI.
        let models = (model != "auto")
            .then(|| model.clone())
            .into_iter()
            .collect();
        run_interactive_session(
            client,
            env,
            config.clone(),
            task.clone(),
            bootstrap.take(),
            InteractiveLaunch {
                model,
                repository,
                branch: workspace.task_branch(),
                worktree: workspace.worktree_path().display().to_string(),
                sandbox: sandbox_label(&sandbox_mode),
                run_id: workspace.run_id().to_string(),
                data_root: shared_data_root.clone(),
                project: logical_project.clone(),
                continue_session: args.continue_session,
                resume: args.resume.clone(),
                known_models: models,
                endpoint: endpoint.clone(),
                settings,
            },
        )
    } else {
        // The one-shot path needs the same browser wiring as the interactive
        // one: without a parent-owned attach token on fd 4, every `greppy web`
        // tool call dies with "requires a parent-owned attach token". The
        // interactive session sets this up; headless did not, so `greppy -p`
        // could never drive a browser even once it knew the verbs.
        //
        // One deliberate difference: a failure here is NOT fatal. A coding task
        // that never touches the web must not die because a browser token could
        // not be claimed — the agent still gets a clear error if it tries.
        std::env::set_var("GREPPY_RUN_ID", workspace.run_id());
        // Point parent and tool children at this run's own runtime directory --
        // the one the sandbox grants. Without it they fall back to the shared
        // /tmp/greppy-daemon-<uid>, which the child may not write.
        // Do not override GREPPY_RUNTIME_DIR: that would also split inference
        // endpoints and model-owner locks for every agent on this machine.
        std::env::set_var(
            "GREPPY_WEB_RUNTIME_DIR",
            agent_runtime_dir(workspace.run_id()),
        );
        match crate::web_attach::claim_persistent_parent() {
            Ok(_) => {
                let _ = greppy_agent::greppy_env::PREPARE_ATTACH_FD
                    .set(crate::web_attach::inherit_attach_for_agent);
                // The web-only attach hook starts the runtime lazily in this parent.
            }
            Err(error) => {
                eprintln!("greppy: browser unavailable to the agent (no attach token: {error})");
            }
        }
        // A one-shot run must not leave a runtime behind: a long-lived one
        // degrades until navigation stops working.
        struct ShutdownWebOnDrop;
        impl Drop for ShutdownWebOnDrop {
            fn drop(&mut self) {
                crate::web::shutdown_agent_runtimes();
            }
        }
        let _shutdown_web = ShutdownWebOnDrop;
        let (mut record, resumed) = match headless_session.take() {
            Some(session) => session,
            None => {
                let message = "greppy -p: internal error: headless session was not resolved";
                eprintln!("{message}");
                keep_worktree_on_error(&workspace);
                return fail_run(
                    &workspace,
                    json.as_mut(),
                    &mut json_session,
                    &mut ending,
                    one_shot,
                    EXIT_AGENT,
                    message,
                );
            }
        };
        record.worktree = workspace.worktree_path().display().to_string();
        record.branch = workspace.task_branch();
        json_session.worktree = record.worktree.clone();
        json_session.branch = record.branch.clone();
        json_session.model = model.clone();
        if serve {
            #[cfg(unix)]
            {
                let Some(emitter) = json.as_mut() else {
                    return EXIT_AGENT;
                };
                crate::agent_serve::run(
                    client,
                    env,
                    config.clone(),
                    &session_store,
                    record,
                    resumed,
                    emitter,
                    crate::agent_serve::ServeLaunch {
                        task: &task,
                        endpoint: &endpoint,
                        model: &model,
                        sandbox: &json_session.sandbox,
                        idle_timeout_secs,
                        json_session: &json_session,
                        workspace: &workspace,
                    },
                )
                .map(|session| (session, false))
            }
            #[cfg(not(unix))]
            {
                Err("greppy agent serve is not available on Windows in 0.4.0".to_string())
            }
        } else {
            let mut prompt = task.clone();
            loop {
                ending.attempts += 1;
                let session = run_headless_session(
                    &mut client,
                    &mut env,
                    &config,
                    &prompt,
                    &session_store,
                    &mut record,
                    resumed || ending.attempts > 1,
                    &model,
                    json.as_mut(),
                    &json_session,
                );
                let (Ok(done), Some(contract)) = (&session, &ending.contract) else {
                    break session.map(|session| (session, false));
                };
                ending.checks = verify_delivery(contract, &workspace, &mut env);
                let may_go_on = done.error.is_none()
                    && done.last_stop == Some(LoopStop::EndTurn)
                    && !run_was_cancelled(done.last_stop.as_ref(), config.cancel.as_ref())
                    && deadline.is_none_or(|limit| Instant::now() < limit);
                if crate::delivery::all_ok(&ending.checks)
                    || ending.attempts >= contract.attempts
                    || !may_go_on
                {
                    break session.map(|session| (session, false));
                }
                // The checks go to the agent as the next message of its session.
                match session_store.load(&record.id) {
                    Ok(saved) => record = saved,
                    Err(error) => {
                        eprintln!("greppy -p: cannot go on after a failed check: {error}");
                        break session.map(|session| (session, false));
                    }
                }
                prompt = crate::delivery::feedback(&ending.checks);
                eprintln!("{prompt}");
            }
        }
    };
    let (mut session, interactive_cancelled) = match session {
        Ok(session) => session,
        Err(error) => {
            let message = format!(
                "greppy {}: agent error: {error}",
                if interactive { "agent" } else { "-p" }
            );
            eprintln!("{message}");
            keep_worktree_on_error(&workspace);
            return fail_run(
                &workspace,
                json.as_mut(),
                &mut json_session,
                &mut ending,
                one_shot,
                EXIT_AGENT,
                &message,
            );
        }
    };
    if interactive_cancelled {
        session.last_stop = Some(LoopStop::Cancelled);
    }
    if run_was_cancelled(session.last_stop.as_ref(), config.cancel.as_ref()) {
        session.last_stop = Some(LoopStop::Cancelled);
    }

    eprintln!(
        "tokens: in {} out {} (cache read {}, write {}) over {} turns",
        session.usage.input_tokens,
        session.usage.output_tokens,
        session.usage.cache_read_input_tokens,
        session.usage.cache_creation_input_tokens,
        session.turns
    );
    report_stop(
        session.last_stop.as_ref(),
        &args,
        &config,
        &mut io::stderr().lock(),
    );

    let commit_message = proposal_answer_message(&session.final_answer);
    let json_mode = json.is_some();
    // Before the folders of the run go: the job would create its own again.
    drop(embedding_job);
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    if one_shot && ending.reason.is_none() {
        ending.reason = unfinished(&session, &config);
    }
    let finished = if one_shot {
        crate::delivery::hand_in(&workspace, &commit_message, &ending).map(|(outcome, delivery)| {
            json_session.delivery = Some(delivery);
            outcome
        })
    } else {
        workspace.finish(&commit_message)
    };
    let outcome = match finished {
        Ok(o) => o,
        Err(e @ WorkspaceError::Tampered { .. }) => {
            report_tampered_to(&e, Some(workspace.worktree_path()), &mut stderr);
            // Tree is already kept by the error path; do not call cleanup.
            drop(workspace);
            return crate::agent_json::emit_error_result_opt(
                json.as_mut(),
                &json_session,
                EXIT_AGENT,
                &e.to_string(),
            );
        }
        Err(e) => {
            let message = format!("greppy -p: finish failed: {e}");
            let _ = writeln!(stderr, "{message}");
            keep_worktree_on_error(&workspace);
            return crate::agent_json::emit_error_result_opt(
                json.as_mut(),
                &json_session,
                EXIT_AGENT,
                &message,
            );
        }
    };

    if !session.session_id.is_empty() {
        let store = SessionStore::new(&shared_data_root, &logical_project);
        let proposal_ref = match &outcome {
            RunOutcome::Clean => "",
            RunOutcome::Proposal { ref_name, .. } => ref_name.as_str(),
        };
        if let Err(error) = store.append_worktree(
            &session.session_id,
            &workspace.worktree_path().display().to_string(),
            proposal_ref,
        ) {
            let _ = writeln!(
                stderr,
                "greppy {}: session save failed: {error}",
                if interactive { "agent" } else { "-p" }
            );
        }
    }

    let mut cancelled = run_was_cancelled(session.last_stop.as_ref(), config.cancel.as_ref());
    let (mut exit, _) =
        result_exit_and_status(cancelled, session.last_stop.as_ref(), EXIT_OK, "clean");
    if session.error.is_some() {
        exit = EXIT_AGENT;
    }
    let handed_in = |name: &str| {
        json_session
            .delivery
            .as_ref()
            .and_then(|delivery| delivery[name].as_str())
            .map(str::to_owned)
    };
    if exit == EXIT_OK && handed_in("status").is_some_and(|status| status != "done") {
        exit = EXIT_INCOMPLETE;
    }
    let mut result_status = "clean";
    let mut proposal_ref = None;
    let mut commit_id = None;
    let mut stat_text = None;
    let mut patch_text = None;
    let mut applied = false;
    let mut apply_error = None;
    match outcome {
        RunOutcome::Clean => {
            if !json_mode {
                let _ = writeln!(stdout, "no changes proposed.");
            }
        }
        // Only the answer: the commit carries it, and there is nothing to apply.
        RunOutcome::Proposal {
            commit,
            ref_name,
            stat,
            ..
        } if stat.is_empty() => {
            proposal_ref = Some(ref_name);
            commit_id = Some(commit);
            if !json_mode {
                let _ = writeln!(stdout, "no changes proposed.");
            }
        }
        RunOutcome::Proposal {
            commit,
            ref_name,
            patch,
            stat,
        } => {
            result_status = "proposal";
            proposal_ref = Some(ref_name.clone());
            commit_id = Some(commit.clone());
            stat_text = Some(stat.clone());
            if args.diff {
                patch_text = Some(patch.clone());
            }
            if !json_mode {
                let _ = writeln!(stdout);
                let _ = write!(stdout, "{stat}");
                if !stat.ends_with('\n') {
                    let _ = writeln!(stdout);
                }
            }
            let binary_files = stat.lines().filter(|l| l.contains("| Bin")).count();
            if binary_files > 0 {
                let _ = writeln!(
                    stderr,
                    "note: proposal contains {binary_files} binary file(s), likely build \
                     artifacts from verification — is the repo's .gitignore complete?"
                );
            }
            if !json_mode {
                let _ = writeln!(stdout, "proposal saved: {ref_name}");
                let _ = writeln!(stdout, "inspect: git show {ref_name}");
                let _ = writeln!(stdout, "apply:   greppy agent apply {ref_name}");
            }

            if args.diff && !json_mode {
                let _ = write!(stdout, "{patch}");
                if !patch.ends_with('\n') {
                    let _ = writeln!(stdout);
                }
            }

            if args.apply
                && exit == EXIT_OK
                && !run_was_cancelled(session.last_stop.as_ref(), config.cancel.as_ref())
            {
                match workspace.apply_to(workspace.repo_root(), &commit) {
                    Ok(()) => {
                        applied = true;
                        if !json_mode {
                            let _ = writeln!(stdout, "applied to working tree (index preserved).");
                        }
                    }
                    Err(WorkspaceError::DirtyTarget { ref_name, .. }) => {
                        let message = format!(
                            "target checkout has uncommitted changes — commit or stash first; \
                             the proposal remains at {ref_name}"
                        );
                        let _ = writeln!(stderr, "{message}");
                        apply_error = Some(message);
                        exit = EXIT_CONFLICT;
                    }
                    Err(WorkspaceError::Conflict { ref_name, detail }) => {
                        let message = format!(
                            "greppy -p: apply conflict: {detail}\n\
                             resolve from {ref_name}:\n\
                             inspect: git show {ref_name}\n\
                             apply:   greppy agent apply {ref_name}"
                        );
                        let _ = writeln!(stderr, "{message}");
                        apply_error = Some(message);
                        exit = EXIT_CONFLICT;
                    }
                    Err(e) => {
                        let message = format!("greppy -p: apply failed: {e}");
                        let _ = writeln!(stderr, "{message}");
                        if args.keep_worktree {
                            keep_worktree_on_error(&workspace);
                        } else if let Err(error) = workspace.cleanup() {
                            eprintln!("greppy agent: proposal cleanup failed: {error}");
                        }
                        drop(stdout);
                        return crate::agent_json::emit_error_result_opt(
                            json.as_mut(),
                            &json_session,
                            EXIT_AGENT,
                            &message,
                        );
                    }
                }
            }
        }
    }

    if let (false, Some(id), Some(status)) = (json_mode, handed_in("id"), handed_in("status")) {
        let reason = handed_in("reason").map_or_else(String::new, |reason| format!(" — {reason}"));
        let _ = writeln!(stdout, "delivery {id}: {status}{reason}");
        let _ = writeln!(stdout, "details: greppy delivery show {id}");
    }

    cancelled = run_was_cancelled(session.last_stop.as_ref(), config.cancel.as_ref());
    (exit, _) = result_exit_and_status(cancelled, session.last_stop.as_ref(), exit, result_status);
    if !args.keep_worktree {
        let wt_path = workspace.worktree_path().to_path_buf();
        if let Err(e) = workspace.cleanup() {
            // Any cleanup failure is a non-zero exit — a successful run
            // whose cleanup fails is not a success.
            let code = map_cleanup_error(&e, Some(&wt_path), &mut stderr);
            drop(stdout);
            drop(stderr);
            return crate::agent_json::emit_error_result_opt(
                json.as_mut(),
                &json_session,
                code,
                &e.to_string(),
            );
        }
    } else {
        let path = workspace.worktree_path().display().to_string();
        if let Err(error) = workspace.keep() {
            let message = format!("greppy -p: cannot preserve workspace: {error}");
            let _ = writeln!(stderr, "{message}");
            drop(stdout);
            drop(stderr);
            return crate::agent_json::emit_error_result_opt(
                json.as_mut(),
                &json_session,
                EXIT_AGENT,
                &message,
            );
        }
        let _ = writeln!(
            stderr,
            "worktree kept (expires in 24 hours; next agent startup reaps it): {path}"
        );
        drop(workspace);
    }

    drop(stdout);
    drop(stderr);
    cancelled = run_was_cancelled(session.last_stop.as_ref(), config.cancel.as_ref());
    let (exit, status) =
        result_exit_and_status(cancelled, session.last_stop.as_ref(), exit, result_status);
    let (exit, status) = if session.error.is_some() {
        (EXIT_AGENT, "error")
    } else {
        (exit, status)
    };
    #[cfg(unix)]
    if let Some(server) = session.control_server.as_mut() {
        server.broadcast(&serde_json::json!({
            "type": "result", "status": status, "exit_code": exit,
            "session_id": session.session_id, "run_id": run_id,
            "proposal_ref": proposal_ref, "commit": commit_id,
            "final_answer": session.final_answer,
        }));
        let _ = server.poll();
    }
    if let Some(emitter) = json.as_mut() {
        emitter.session(&json_session);
        emitter.result(&crate::agent_json::JsonResult {
            status,
            exit_code: exit,
            session_id: json_session.session_id.clone(),
            run_id: json_session.run_id.clone(),
            stop: if cancelled {
                "cancelled".to_string()
            } else {
                session
                    .last_stop
                    .as_ref()
                    .map(stop_label)
                    .unwrap_or("")
                    .to_string()
            },
            turns: session.turns,
            usage: session.usage,
            proposal_ref,
            commit: commit_id,
            stat: stat_text,
            patch: patch_text,
            applied,
            apply_error,
            final_answer: session.final_answer,
            delivery: json_session
                .delivery
                .clone()
                .unwrap_or(serde_json::Value::Null),
        });
    }

    exit
}

#[derive(Default)]
pub(crate) struct SessionSummary {
    pub(crate) usage: Usage,
    pub(crate) turns: u64,
    pub(crate) last_stop: Option<LoopStop>,
    pub(crate) session_id: String,
    pub(crate) final_answer: String,
    pub(crate) error: Option<String>,
    #[cfg(unix)]
    pub(crate) control_server: Option<ControlServer>,
}

fn proposal_answer_message(answer: &str) -> String {
    let answer = answer.trim();
    if answer.is_empty() {
        return "Agent proposal (response incomplete)".to_string();
    }
    // Models often open with a status sentence and give the PR title further
    // down as "Title: ..." (often in Markdown). The subject must be that title;
    // the rest of the answer stays the description.
    match explicit_title(answer) {
        Some((0, title)) => {
            let rest = answer.split_once('\n').map_or("", |(_, rest)| rest.trim());
            if rest.is_empty() {
                title
            } else {
                format!("{title}\n\n{rest}")
            }
        }
        Some((_, title)) => format!("{title}\n\n{answer}"),
        None => answer.to_string(),
    }
}

/// The PR title of an answer and its line index: an explicit `Title:` line, or
/// else the line right before the first `Status:` line, as the prompt's
/// final-answer format asks ("a one-line title; Status: ...").
fn explicit_title(answer: &str) -> Option<(usize, String)> {
    fn plain(line: &str) -> String {
        let line = line.replace("**", "").replace("__", "");
        line.trim()
            .trim_start_matches(['#', '>', '-', ' '])
            .trim()
            .trim_matches(['*', '_', '`'])
            .trim()
            .to_string()
    }
    let lines: Vec<&str> = answer.lines().collect();
    let explicit = lines.iter().enumerate().find_map(|(index, line)| {
        let plain = plain(line);
        let rest = plain
            .strip_prefix("Title:")
            .or_else(|| plain.strip_prefix("title:"))?;
        let title = rest.trim().trim_matches(['*', '_', '`', ' ']).trim();
        (!title.is_empty()).then(|| (index, title.to_string()))
    });
    explicit.or_else(|| {
        let status = lines
            .iter()
            .position(|line| plain(line).starts_with("Status:"))?;
        lines[..status]
            .iter()
            .enumerate()
            .rev()
            .map(|(index, line)| (index, plain(line)))
            .find(|(_, line)| !line.is_empty() && line.chars().any(char::is_alphanumeric))
    })
}

pub(crate) struct SessionWorkerParts {
    pub(crate) client: Client,
    pub(crate) env: GreppyEnv,
    pub(crate) config: AgentConfig,
    pub(crate) endpoint: String,
    pub(crate) store: SessionStore,
    pub(crate) record: SessionRecord,
    pub(crate) prompt_source: Option<String>,
    pub(crate) start_paused: bool,
}

pub(crate) struct SessionWorkerHandle {
    pub(crate) commands: mpsc::Sender<SessionCommand>,
    pub(crate) intake: crate::agent_tui::EventIntake,
    pub(crate) join: thread::JoinHandle<Result<SessionSummary, String>>,
    #[allow(dead_code)]
    pub(crate) session_id: String,
    pub(crate) store: SessionStore,
    pub(crate) record: SessionRecord,
    pub(crate) bridge: crate::agent_tui::EventBridge,
    start: Option<mpsc::SyncSender<()>>,
}

#[cfg(unix)]
mod headless_signals {
    use super::*;
    use std::sync::atomic::{AtomicPtr, AtomicUsize};

    static SIGNALS: AtomicUsize = AtomicUsize::new(0);
    static CANCEL: AtomicPtr<AtomicBool> = AtomicPtr::new(std::ptr::null_mut());

    extern "C" fn record_signal(_: libc::c_int) {
        let ptr = CANCEL.load(Ordering::SeqCst);
        if !ptr.is_null() {
            unsafe {
                (*ptr).store(true, Ordering::Relaxed);
            }
        }
        let prior = SIGNALS.fetch_add(1, Ordering::SeqCst);
        if prior > 0 {
            unsafe { libc::_exit(130) };
        }
    }

    pub(super) struct Guard {
        previous_int: libc::sighandler_t,
        previous_term: libc::sighandler_t,
        _cancel: Arc<AtomicBool>,
    }

    impl Guard {
        pub(super) fn install(cancel: Arc<AtomicBool>) -> Self {
            SIGNALS.store(0, Ordering::SeqCst);
            CANCEL.store(Arc::as_ptr(&cancel) as *mut AtomicBool, Ordering::SeqCst);
            let handler = record_signal as *const () as libc::sighandler_t;
            let previous_int = unsafe { libc::signal(libc::SIGINT, handler) };
            let previous_term = unsafe { libc::signal(libc::SIGTERM, handler) };
            Self {
                previous_int,
                previous_term,
                _cancel: cancel,
            }
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            CANCEL.store(std::ptr::null_mut(), Ordering::SeqCst);
            unsafe {
                libc::signal(libc::SIGINT, self.previous_int);
                libc::signal(libc::SIGTERM, self.previous_term);
            }
        }
    }
}

fn run_was_cancelled(stop: Option<&LoopStop>, cancel: Option<&Arc<AtomicBool>>) -> bool {
    matches!(stop, Some(LoopStop::Cancelled))
        || cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

fn result_exit_and_status(
    cancelled: bool,
    stop: Option<&LoopStop>,
    exit: u8,
    ok_status: &'static str,
) -> (u8, &'static str) {
    if cancelled || exit == EXIT_CANCELLED {
        (EXIT_CANCELLED, "cancelled")
    } else if exit == EXIT_OK {
        if matches!(
            stop,
            Some(LoopStop::MaxTurns | LoopStop::MaxTokens | LoopStop::Deadline | LoopStop::Stuck)
        ) {
            (EXIT_INCOMPLETE, "incomplete")
        } else {
            (exit, ok_status)
        }
    } else if exit == EXIT_INCOMPLETE {
        (EXIT_INCOMPLETE, "incomplete")
    } else {
        (exit, "error")
    }
}

fn persist_session(stderr: &mut impl Write, op: io::Result<()>) {
    if let Err(error) = op {
        let _ = writeln!(stderr, "greppy -p: session save failed: {error}");
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Session entry point carries separate borrowed runtime and persistence state"
)]
fn run_headless_session(
    client: &mut Client,
    env: &mut GreppyEnv,
    config: &AgentConfig,
    task: &str,
    store: &SessionStore,
    record: &mut SessionRecord,
    resumed: bool,
    model: &str,
    mut json: Option<&mut crate::agent_json::JsonEmitter>,
    json_session: &crate::agent_json::JsonSession,
) -> Result<SessionSummary, String> {
    env.set_context_scope(&record.id);
    if resumed {
        if record.model != model {
            if let Err(error) = store.set_model(&record.id, model) {
                eprintln!("greppy -p: session save failed: {error}");
            }
            record.model = model.to_string();
        }
    } else if let Err(error) = store.create(record) {
        if error.kind() != io::ErrorKind::AlreadyExists {
            eprintln!("greppy -p: session save failed: {error}");
        }
    }

    let history = protocol_from_persisted(&record.messages);
    let previous_message_count = history.len();
    let mut summary = SessionSummary {
        usage: record.usage,
        turns: record.turns,
        last_stop: None,
        session_id: record.id.clone(),
        final_answer: String::new(),
        error: None,
        #[cfg(unix)]
        control_server: None,
    };
    if let Err(error) = store.append_turn_start(&record.id, "headless", task) {
        eprintln!("greppy -p: session save failed: {error}");
    }
    if let Some(emitter) = json.as_mut() {
        emitter.session(json_session);
    }

    let json_mode = json.is_some();
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let mut tool_line_open = false;
    let mut prompt_turns = 0u64;
    let mut prompt_usage = Usage::default();
    let mut tool_started = std::collections::HashMap::<String, Instant>::new();
    let mut checkpoint_error: Option<String> = None;
    let result = run_agent_loop_with_history(client, env, config, &history, task, &mut |event| {
        if let LoopEvent::TurnComplete { usage, .. } = &event {
            prompt_turns = prompt_turns.saturating_add(1);
            add_usage(&mut prompt_usage, usage);
        }
        match &event {
            LoopEvent::ContextCompacted {
                archive,
                messages,
                summary,
            } => {
                // The compacted window replaces the in-memory history; without a
                // durable checkpoint a resume would continue from fiction. Stop at
                // the next safe boundary and fail the run instead of logging on.
                if let Err(error) = store.append_context_checkpoint(
                    &record.id,
                    &messages_from_protocol(archive),
                    &messages_from_protocol(messages),
                    Some(summary),
                ) {
                    if let Some(flag) = config.cancel.as_ref() {
                        flag.store(true, Ordering::Relaxed);
                    }
                    checkpoint_error.get_or_insert(error.to_string());
                }
            }
            LoopEvent::Stream(StreamEvent::TextDelta { text }) => {
                if let Some(emitter) = json.as_mut() {
                    emitter.text(text);
                }
            }
            LoopEvent::ToolStart {
                call_id,
                name,
                arguments,
            } => {
                tool_started.insert(call_id.clone(), Instant::now());
                let tool_summary = format_tool_start(name, arguments);
                persist_session(
                    &mut stderr,
                    store.append_tool_start(&record.id, call_id, name, &tool_summary),
                );
                if let Some(emitter) = json.as_mut() {
                    emitter.tool_start(call_id, name, &tool_summary);
                }
            }
            LoopEvent::ToolFinish {
                call_id, outcome, ..
            } => {
                let elapsed_ms = tool_started
                    .remove(call_id)
                    .map(|started| started.elapsed().as_millis() as u64)
                    .unwrap_or(0);
                persist_session(
                    &mut stderr,
                    store.append_tool_finish(
                        &record.id,
                        call_id,
                        outcome.is_error,
                        elapsed_ms,
                        &outcome.content,
                    ),
                );
                if let Some(emitter) = json.as_mut() {
                    emitter.tool_finish(call_id, outcome.is_error, elapsed_ms, &outcome.content);
                }
            }
            LoopEvent::TurnComplete {
                stop_reason, usage, ..
            } => {
                if let Some(emitter) = json.as_mut() {
                    emitter.turn_complete(&stop_reason_label(stop_reason), usage);
                }
            }
            _ => {}
        }
        handle_loop_event(
            event,
            &mut stdout,
            &mut stderr,
            &mut tool_line_open,
            json_mode,
        );
    });

    if let Some(error) = checkpoint_error {
        if tool_line_open {
            let _ = writeln!(stderr);
        }
        let message = format!("context checkpoint save failed: {error}");
        persist_session(&mut stderr, store.append_turn_error(&record.id, &message));
        return Err(message);
    }

    match result {
        Ok(result) => {
            if tool_line_open {
                let _ = writeln!(stderr);
            }
            if !json_mode && !result.final_text.is_empty() && !result.final_text.ends_with('\n') {
                let _ = writeln!(stdout);
            }
            let _ = stdout.flush();

            if result.context_summary.is_some() {
                persist_session(
                    &mut stderr,
                    store.append_context_checkpoint(
                        &record.id,
                        &[],
                        &messages_from_protocol(&result.messages),
                        result.context_summary.as_deref(),
                    ),
                );
            } else {
                let new_messages = messages_from_protocol(
                    &result.messages[previous_message_count.min(result.messages.len())..],
                );
                persist_session(
                    &mut stderr,
                    store.append_messages(&record.id, &new_messages),
                );
            }
            add_usage(&mut summary.usage, &result.usage);
            summary.turns = summary.turns.saturating_add(prompt_turns);
            persist_session(
                &mut stderr,
                store.append_usage(
                    &record.id,
                    &summary.usage,
                    summary.turns,
                    stop_label(&result.stop),
                ),
            );
            persist_session(
                &mut stderr,
                store.append_turn_done(
                    &record.id,
                    stop_label(&result.stop),
                    prompt_turns,
                    &result.usage,
                ),
            );
            summary.final_answer = result.final_text;
            summary.last_stop = Some(result.stop);
            Ok(summary)
        }
        Err(error) => {
            let message = error.to_string();
            // What was used until then was used.
            add_usage(&mut summary.usage, &prompt_usage);
            summary.turns = summary.turns.saturating_add(prompt_turns);
            persist_session(
                &mut stderr,
                store.append_usage(&record.id, &summary.usage, summary.turns, "error"),
            );
            persist_session(&mut stderr, store.append_turn_error(&record.id, &message));
            if config
                .cancel
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
            {
                summary.last_stop = Some(LoopStop::Cancelled);
                Ok(summary)
            } else {
                eprintln!("greppy -p: agent error: {message}");
                // The common finish path saves edits, keeps the error exit,
                // and refuses automatic application of a failed proposal.
                summary.error = Some(message);
                Ok(summary)
            }
        }
    }
}

pub(crate) fn spawn_session_worker(
    parts: SessionWorkerParts,
) -> Result<SessionWorkerHandle, String> {
    let SessionWorkerParts {
        mut client,
        mut env,
        mut config,
        endpoint: mut current_endpoint,
        store,
        record,
        prompt_source,
        start_paused,
    } = parts;
    let cancel = config
        .cancel
        .clone()
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    config.cancel = Some(Arc::clone(&cancel));
    config.context_summary = record.context_summary.clone();
    let history = protocol_from_persisted(&record.messages);
    let restored_usage = record.usage;
    let restored_turns = record.turns;
    let (command_tx, command_rx) = mpsc::channel();
    let (bridge, intake) = bounded_pair();
    let worker_bridge = bridge.clone();
    let store_for_worker = store.clone();
    let record_for_handle = record.clone();
    let session_id_for_handle = record.id.clone();
    let mut session_id = record.id;
    let gateway_api_key = std::env::var("GREPPY_API_KEY").ok();
    let (start, wait_for_start) = if start_paused {
        let (tx, rx) = mpsc::sync_channel(0);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    let join = thread::Builder::new()
        .name("greppy-agent-session".to_string())
        .spawn(move || {
            if let Some(wait) = wait_for_start {
                let _ = wait.recv();
            }
            let mut history = history;
            let mut summary = SessionSummary {
                usage: restored_usage,
                turns: restored_turns,
                last_stop: None,
                session_id: session_id.clone(),
                final_answer: String::new(),
                error: None,
                #[cfg(unix)]
                control_server: None,
            };
            if cancel.load(Ordering::Relaxed) {
                return Ok(summary);
            }
            worker_bridge.send_setup_progress(SessionEvent::SetupProgress {
                phase: "Connecting model gateway".into(),
                detail: None,
                unit: "steps".into(),
                completed: 0,
                total: 0,
                rate_milli_per_second: None,
                eta_seconds: None,
                elapsed_seconds: 0,
            });
            let gateway_ready = match client.list_models() {
                Ok(models) if !models.is_empty() => {
                    if config.model == "auto" {
                        select_session_model(&mut config, models[0].clone());
                        if let Err(error) = store_for_worker.set_model(&session_id, &config.model) {
                            worker_bridge.send_discrete(SessionEvent::Warning(format!(
                                "session save failed: {error}"
                            )));
                        }
                        client = client_for_endpoint(
                            &current_endpoint,
                            &config.model,
                            gateway_api_key.as_deref(),
                        );
                    }
                    worker_bridge.send_discrete(SessionEvent::Configuration {
                        endpoint: current_endpoint.clone(),
                        model: config.model.clone(),
                        models,
                    });
                    true
                }
                Ok(_) => {
                    worker_bridge.send_discrete(SessionEvent::GatewayRequired(
                        "The gateway reports no available models. Enter another gateway URL below."
                            .into(),
                    ));
                    false
                }
                Err(_) => {
                    worker_bridge.send_discrete(SessionEvent::GatewayRequired(
                        "No model gateway detected. Enter its URL below.".into(),
                    ));
                    false
                }
            };
            if gateway_ready {
                worker_bridge.send_discrete(SessionEvent::SetupReady);
            }
            let mut tool_started = std::collections::HashMap::<String, Instant>::new();
            while let Ok(command) = command_rx.recv() {
                let (command, remote_source) = match command {
                    SessionCommand::RemotePrompt { text, source } => {
                        (SessionCommand::Prompt(text), Some(source))
                    }
                    command => (command, None),
                };
                match command {
                    SessionCommand::RemotePrompt { .. } => unreachable!("remote prompt normalized"),
                    SessionCommand::Quit => break,
                    SessionCommand::Cancel => {
                        cancel.store(true, Ordering::Relaxed);
                    }
                    SessionCommand::SetModel(model) => {
                        select_session_model(&mut config, model.clone());
                        if let Err(error) = store_for_worker.set_model(&session_id, &model) {
                            worker_bridge.send_discrete(SessionEvent::Warning(format!(
                                "session save failed: {error}"
                            )));
                        }
                    }
                    SessionCommand::SetEndpoint(endpoint) => {
                        let candidate = client_for_endpoint(
                            &endpoint,
                            &config.model,
                            gateway_api_key.as_deref(),
                        );
                        match candidate.list_models() {
                            Ok(models) if !models.is_empty() => {
                                if current_endpoint != endpoint {
                                    config.max_tokens = u64::MAX;
                                }
                                current_endpoint = endpoint;
                                if config.model == "auto"
                                    || !models.iter().any(|model| model == &config.model)
                                {
                                    select_session_model(&mut config, models[0].clone());
                                }
                                client = client_for_endpoint(
                                    &current_endpoint,
                                    &config.model,
                                    gateway_api_key.as_deref(),
                                );
                                worker_bridge.send_discrete(SessionEvent::Configuration {
                                    endpoint: current_endpoint.clone(),
                                    model: config.model.clone(),
                                    models,
                                });
                                worker_bridge.send_discrete(SessionEvent::SetupReady);
                            }
                            Ok(_) => worker_bridge.send_discrete(SessionEvent::EndpointRejected {
                                endpoint,
                                message: "The gateway reports no available models. Enter another gateway URL below."
                                    .into(),
                            }),
                            Err(_) => worker_bridge.send_discrete(SessionEvent::EndpointRejected {
                                endpoint,
                                message: "That gateway is unreachable. Check the URL and GREPPY_API_KEY, then try again."
                                    .into(),
                            }),
                        }
                    }
                    SessionCommand::Resume(next_session_id) => {
                        match store_for_worker.load(&next_session_id) {
                            // The TUI refuses this too; never load a history
                            // whose saved proposal is absent from this workspace.
                            Ok(next) if next.id != session_id && !next.proposal_ref.is_empty() => {
                                worker_bridge.send_discrete(SessionEvent::Error(format!(
                                    "cannot resume session {next_session_id} live: its proposal is not in this workspace"
                                )));
                            }
                            Ok(next) => {
                                history = protocol_from_persisted(&next.messages);
                                config.context_summary = next.context_summary;
                                summary.usage = next.usage;
                                summary.turns = next.turns;
                                summary.last_stop = None;
                                // A resumed session has no caller-verified route metadata.
                                config.max_tokens = u64::MAX;
                                select_session_model(&mut config, next.model);
                                session_id = next.id;
                                summary.session_id = session_id.clone();
                                cancel.store(false, Ordering::Relaxed);
                            }
                            Err(error) => {
                                worker_bridge.send_discrete(SessionEvent::Error(format!(
                                    "cannot resume session {next_session_id}: {error}"
                                )));
                            }
                        }
                    }
                    SessionCommand::Compact => {
                        let archive = history.clone();
                        let mut system = config.system.clone();
                        greppy_agent::context::restore_summary(&mut system, config.context_summary.as_deref());
                        let template = greppy_agent::ModelRequest {
                            model: config.model.clone(), system: system.clone(), messages: Vec::new(),
                            tools: Vec::new(), tool_choice: greppy_agent::ToolChoice::None,
                            max_tokens: config.max_tokens,
                        };
                        match greppy_agent::context::compact_with_model(
                            &mut client, &mut history, &mut system, &template, 0) {
                            Ok(Some(usage)) => {
                                let context_summary = greppy_agent::context::saved_summary(system.as_deref());
                                let compacted = messages_from_protocol(&history);
                                if let Err(error) = store_for_worker.append_context_checkpoint(
                                    &session_id, &messages_from_protocol(&archive), &compacted, context_summary) {
                                    history = archive;
                                    worker_bridge.send_discrete(SessionEvent::Warning(format!("context checkpoint save failed: {error}")));
                                } else {
                                    config.context_summary = context_summary.map(str::to_owned);
                                    add_usage(&mut summary.usage, &usage);
                                    worker_bridge.send_discrete(SessionEvent::Compacted { messages: compacted });
                                }
                            }
                            Ok(None) => worker_bridge.send_discrete(SessionEvent::Warning("No complete earlier exchange to compact.".into())),
                            Err(error) => worker_bridge.send_discrete(SessionEvent::Warning(format!("context compaction failed; original history retained: {error}"))),
                        }
                    }
                    SessionCommand::Prompt(prompt) => {
                        let mut prompt_turns = 0u64;
                        let previous_message_count = history.len();
                        if let Some(source) = remote_source.as_deref().or(prompt_source.as_deref()) {
                            if let Err(error) = store_for_worker.append_turn_start(
                                &session_id,
                                source,
                                &prompt,
                            ) {
                                worker_bridge.send_discrete(SessionEvent::Warning(format!(
                                    "session save failed: {error}"
                                )));
                            }
                        }
                        let result = run_agent_loop_with_history(
                            &mut client,
                            &mut env,
                            &config,
                            &history,
                            &prompt,
                            &mut |event| {
                                if matches!(event, LoopEvent::TurnComplete { .. }) {
                                    prompt_turns = prompt_turns.saturating_add(1);
                                }
                                match event {
                                    LoopEvent::ContextCompacted { archive, messages, summary } => {
                                        if let Err(error) = store_for_worker.append_context_checkpoint(
                                            &session_id, &messages_from_protocol(&archive),
                                            &messages_from_protocol(&messages), Some(&summary)) {
                                            worker_bridge.send_discrete(SessionEvent::Warning(format!("context checkpoint save failed: {error}")));
                                            cancel.store(true, Ordering::Relaxed);
                                        }
                                    }
                                    LoopEvent::Stream(StreamEvent::TextDelta { text }) => {
                                        worker_bridge.send_text(&text);
                                    }
                                    LoopEvent::Stream(StreamEvent::ThinkingDelta { text }) => {
                                        worker_bridge.send_thinking(&text);
                                    }
                                    LoopEvent::ToolStart {
                                        call_id,
                                        name,
                                        arguments,
                                    } => {
                                        tool_started.insert(call_id.clone(), Instant::now());
                                        let summary =
                                            format_tool_start(&name, &redact_json(&arguments));
                                        if let Err(error) = store_for_worker.append_tool_start(
                                            &session_id,
                                            &call_id,
                                            &name,
                                            &summary,
                                        ) {
                                            worker_bridge.send_discrete(SessionEvent::Warning(format!(
                                                "session save failed: {error}"
                                            )));
                                        }
                                        worker_bridge.send_discrete(SessionEvent::ToolStart {
                                            id: call_id,
                                            summary,
                                        });
                                    }
                                    LoopEvent::ToolFinish {
                                        call_id, outcome, ..
                                    } => {
                                        let elapsed_ms = tool_started
                                            .remove(&call_id)
                                            .map(|started| started.elapsed().as_millis() as u64)
                                            .unwrap_or(0);
                                        if let Err(error) = store_for_worker.append_tool_finish(
                                            &session_id,
                                            &call_id,
                                            outcome.is_error,
                                            elapsed_ms,
                                            &outcome.content,
                                        ) {
                                            worker_bridge.send_discrete(SessionEvent::Warning(format!(
                                                "session save failed: {error}"
                                            )));
                                        }
                                        worker_bridge.send_discrete(SessionEvent::ToolFinish {
                                            id: call_id,
                                            failed: outcome.is_error,
                                            elapsed_ms,
                                            preview: truncate_chars(&outcome.content, 400),
                                        });
                                    }
                                    LoopEvent::Stream(_) | LoopEvent::TurnComplete { .. } => {}
                                }
                            },
                        );

                        match result {
                            Ok(result) => {
                                config.context_summary = result.context_summary;
                                summary.final_answer = result.final_text;
                                history = result.messages;
                                add_usage(&mut summary.usage, &result.usage);
                                summary.turns = summary.turns.saturating_add(prompt_turns);
                                summary.last_stop = Some(result.stop.clone());
                                let persisted = messages_from_protocol(&history);
                                let new_messages = messages_from_protocol(
                                    &history[previous_message_count.min(history.len())..],
                                );
                                let save = if config.context_summary.is_some() {
                                    store_for_worker.append_context_checkpoint(&session_id, &[], &persisted,
                                        config.context_summary.as_deref())
                                } else {
                                    store_for_worker.append_messages(&session_id, &new_messages)
                                };
                                if let Err(error) = save
                                {
                                    worker_bridge.send_discrete(SessionEvent::Warning(format!(
                                        "session save failed: {error}"
                                    )));
                                }
                                if let Err(error) = store_for_worker.append_usage(
                                    &session_id,
                                    &summary.usage,
                                    summary.turns,
                                    stop_label(&result.stop),
                                ) {
                                    worker_bridge.send_discrete(SessionEvent::Warning(format!(
                                        "session save failed: {error}"
                                    )));
                                }
                                if let Err(error) = store_for_worker.append_turn_done(
                                    &session_id,
                                    stop_label(&result.stop),
                                    prompt_turns,
                                    &result.usage,
                                ) {
                                    worker_bridge.send_discrete(SessionEvent::Warning(format!(
                                        "session save failed: {error}"
                                    )));
                                }
                                worker_bridge.send_discrete(SessionEvent::Done {
                                    input_tokens: result.usage.input_tokens,
                                    output_tokens: result.usage.output_tokens,
                                    cache_read: result.usage.cache_read_input_tokens,
                                    cache_write: result.usage.cache_creation_input_tokens,
                                    turns: prompt_turns,
                                    stop: stop_label(&result.stop).to_string(),
                                    messages: persisted,
                                });
                            }
                            Err(error) => {
                                let message = error.to_string();
                                if let Err(persist_error) =
                                    store_for_worker.append_turn_error(&session_id, &message)
                                {
                                    worker_bridge.send_discrete(SessionEvent::Warning(format!(
                                        "session save failed: {persist_error}"
                                    )));
                                }
                                worker_bridge.send_discrete(SessionEvent::Error(message.clone()));
                                return Err(message);
                            }
                        }
                    }
                }
            }
            Ok(summary)
        })
        .map_err(|error| format!("cannot start session worker: {error}"))?;

    Ok(SessionWorkerHandle {
        commands: command_tx,
        intake,
        join,
        session_id: session_id_for_handle,
        store,
        record: record_for_handle,
        bridge,
        start,
    })
}

struct InteractiveLaunch {
    model: String,
    endpoint: String,
    repository: String,
    branch: String,
    worktree: String,
    sandbox: String,
    run_id: String,
    data_root: PathBuf,
    project: String,
    continue_session: bool,
    resume: Option<String>,
    known_models: Vec<String>,
    settings: crate::agent_tui::AgentSettings,
}

fn run_interactive_session(
    client: Client,
    env: GreppyEnv,
    mut config: AgentConfig,
    initial_task: String,
    bootstrap: Option<crate::agent_tui::BootstrapScreen>,
    launch: InteractiveLaunch,
) -> Result<(SessionSummary, bool), String> {
    let mut env = env;
    let store = SessionStore::new(&launch.data_root, &launch.project);
    let mut record = if let Some(id) = launch.resume.as_deref() {
        store
            .load(id)
            .map_err(|error| format!("cannot resume session {id}: {error}"))?
    } else if launch.continue_session {
        store
            .latest()
            .map_err(|error| format!("cannot continue session: {error}"))?
            .ok_or_else(|| "no previous interactive session for this project".to_string())?
    } else {
        let mut record = SessionRecord::new(
            new_session_id(),
            launch.project.clone(),
            launch.model.clone(),
            launch.run_id.clone(),
        );
        record.source = "interactive".to_string();
        record
    };
    env.set_context_scope(&record.id);
    record.model = launch.model.clone();
    record.run_id = launch.run_id.clone();
    // Same run_id for every greppy web subprocess in this interactive session
    // so the supervisor socket and sessions persist across tool calls.
    std::env::set_var("GREPPY_RUN_ID", &launch.run_id);
    crate::web_attach::claim_persistent_parent()
        .map_err(|error| format!("failed to create parent-owned web attach token: {error}"))?;
    let _ = greppy_agent::greppy_env::PREPARE_ATTACH_FD
        .set(crate::web_attach::inherit_attach_for_agent);
    struct ShutdownWebOnDrop;
    impl Drop for ShutdownWebOnDrop {
        fn drop(&mut self) {
            crate::web::shutdown_agent_runtimes();
        }
    }
    let _shutdown_web = ShutdownWebOnDrop;
    record.worktree = launch.worktree.clone();
    record.branch = launch.branch.clone();
    if let Err(error) = store.create(&record) {
        if error.kind() != io::ErrorKind::AlreadyExists {
            eprintln!("greppy agent: session save failed: {error}");
        }
    }
    let control_path = socket_path_for(&store, &record.id);
    let (control, control_warning) = match ControlServer::bind(&control_path) {
        Ok(server) => (Some(server), None),
        Err(error) => (None, Some(format!("remote control unavailable: {error}"))),
    };

    let cancel = Arc::new(AtomicBool::new(false));
    config.cancel = Some(Arc::clone(&cancel));
    select_session_model(&mut config, launch.model.clone());
    let ui_cancel = Arc::clone(&cancel);
    let startup_worktree = PathBuf::from(&launch.worktree);
    // Gateway/model discovery also runs in the visible setup phase, even when
    // the index is already warm.
    let initializing = true;
    let mut handle = spawn_session_worker(SessionWorkerParts {
        client,
        env,
        config,
        endpoint: launch.endpoint.clone(),
        store,
        record,
        prompt_source: Some("interactive".to_string()),
        start_paused: true,
    })?;

    let index_monitor_cancel = Arc::new(AtomicBool::new(false));
    let monitor_bridge = handle.bridge.clone();
    let monitor_cancel = Arc::clone(&index_monitor_cancel);
    let index_monitor = Some(
        thread::Builder::new()
            .name("greppy-agent-index-monitor".to_string())
            .spawn(move || {
                let ready = if let Some(job) = start_semantic_index(&startup_worktree) {
                    match monitor_index_startup(
                        job,
                        &startup_worktree,
                        &monitor_bridge,
                        &monitor_cancel,
                    ) {
                        Ok(ready) => ready,
                        Err(error) => {
                            monitor_bridge.send_discrete(SessionEvent::Warning(format!(
                                "Index monitoring failed: {error}"
                            )));
                            false
                        }
                    }
                } else {
                    true
                };
                if ready || std::env::var_os("GREPPY_TEST_SKIP_INFERENCE").is_some() {
                    monitor_bridge.send_discrete(SessionEvent::BackgroundReady);
                } else if !monitor_cancel.load(Ordering::Relaxed) {
                    monitor_bridge.send_discrete(SessionEvent::SetupBlocked(
                        "The repository's one-time code analysis did not complete. Retry the index before running the agent."
                            .into(),
                    ));
                }
            })
            .map_err(|error| format!("cannot start index monitor: {error}"))?,
    );
    if let Some(start) = handle.start.take() {
        let _ = start.send(());
    }

    let SessionWorkerHandle {
        commands: command_tx,
        intake,
        join: worker,
        store,
        record,
        ..
    } = handle;

    let mut initial_prompts = Vec::new();
    if !initial_task.trim().is_empty() {
        initial_prompts.push(initial_task);
    }
    let mut initial_draft = String::new();
    // Keep bootstrap cleanup ownership through every fallible session setup
    // operation. Transfer only when TerminalGuard is about to adopt the same
    // terminal; any earlier return still restores raw mode and the alt screen.
    if let Some(screen) = bootstrap {
        let handoff = screen.handoff();
        initial_prompts.extend(handoff.queued);
        initial_draft = handoff.draft;
    }
    let ui_result = crate::agent_tui::run(
        TuiConfig {
            model: launch.model,
            endpoint: launch.endpoint,
            repository: launch.repository,
            branch: launch.branch,
            worktree: launch.worktree,
            sandbox: launch.sandbox,
            known_models: launch.known_models,
            cancel: ui_cancel,
            initializing,
            settings: launch.settings,
        },
        record,
        store,
        initial_prompts,
        initial_draft,
        command_tx.clone(),
        intake,
        control,
        control_warning,
    );
    let _ = command_tx.send(SessionCommand::Quit);
    index_monitor_cancel.store(true, Ordering::Relaxed);
    let worker_result = worker
        .join()
        .map_err(|_| "session worker panicked".to_string())?;
    if let Some(index_monitor) = index_monitor {
        // `/exit` must restore the terminal immediately. A cold-start indexer
        // can be inside model inference or database publication and may not
        // observe cancellation promptly, so only join work that is already
        // complete; dropping the handle detaches the background cleanup.
        if index_monitor.is_finished() {
            let _ = index_monitor.join();
        }
    }
    let ui_outcome = ui_result.map_err(|error| format!("terminal UI failed: {error}"))?;
    let summary = worker_result?;
    Ok((summary, ui_outcome.cancelled || ui_outcome.force_exit))
}

fn git_branch(path: &Path) -> String {
    let output = greppy_git::command()
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .stdin(std::process::Stdio::null())
        .output();
    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        _ => "detached".to_string(),
    }
}

fn sandbox_label(mode: &SandboxMode) -> String {
    match mode {
        SandboxMode::Off => "sandbox off".to_string(),
        SandboxMode::Enforce(_) => {
            if cfg!(target_os = "macos") {
                "sandbox seatbelt".to_string()
            } else if cfg!(target_os = "linux") {
                "sandbox landlock".to_string()
            } else {
                "sandbox on".to_string()
            }
        }
    }
}

fn add_usage(total: &mut Usage, next: &Usage) {
    total.input_tokens = total.input_tokens.saturating_add(next.input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(next.output_tokens);
    total.cache_read_input_tokens = total
        .cache_read_input_tokens
        .saturating_add(next.cache_read_input_tokens);
    total.cache_creation_input_tokens = total
        .cache_creation_input_tokens
        .saturating_add(next.cache_creation_input_tokens);
}

fn stop_label(stop: &LoopStop) -> &'static str {
    match stop {
        LoopStop::EndTurn => "ready",
        LoopStop::MaxTokens => "token limit reached",
        LoopStop::MaxTurns => "turn limit reached",
        LoopStop::Stuck => "stopped after repeated tool failures",
        LoopStop::Deadline => "deadline reached",
        LoopStop::Cancelled => "cancelled",
    }
}

fn report_stop(
    stop: Option<&LoopStop>,
    args: &AgentArgs,
    config: &AgentConfig,
    stderr: &mut impl Write,
) {
    match stop {
        Some(LoopStop::MaxTurns) => {
            let _ = writeln!(
                stderr,
                "stopped: turn limit reached ({}) — the result may be incomplete",
                args.max_turns
            );
        }
        Some(LoopStop::Stuck) => {
            let n = config.consecutive_failure_stop;
            let _ = writeln!(
                stderr,
                "stopped: {n} consecutive tool failures — the agent could not make progress"
            );
        }
        Some(LoopStop::Deadline) => {
            let secs = args.deadline_secs.unwrap_or(0);
            let _ = writeln!(
                stderr,
                "stopped: wall-clock deadline reached ({secs}s) — the result may be incomplete"
            );
        }
        Some(LoopStop::Cancelled) => {
            let _ = writeln!(stderr, "stopped: cancelled by user");
        }
        Some(LoopStop::EndTurn | LoopStop::MaxTokens) | None => {}
    }
}

fn stop_reason_label(reason: &StopReason) -> String {
    match reason {
        StopReason::EndTurn => "end_turn".to_string(),
        StopReason::ToolUse => "tool_use".to_string(),
        StopReason::MaxTokens => "max_tokens".to_string(),
        StopReason::Other(other) => other.clone(),
    }
}

fn handle_loop_event(
    event: LoopEvent,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
    tool_line_open: &mut bool,
    json_mode: bool,
) {
    match event {
        LoopEvent::Stream(StreamEvent::TextDelta { text }) => {
            if json_mode {
                return;
            }
            let _ = write!(stdout, "{text}");
            let _ = stdout.flush();
        }
        LoopEvent::Stream(StreamEvent::ThinkingDelta { .. }) => {
            // Thinking is not printed.
        }
        LoopEvent::Stream(_) => {}
        LoopEvent::ToolStart {
            name, arguments, ..
        } => {
            if *tool_line_open {
                let _ = writeln!(stderr);
            }
            let line = format_tool_start(&name, &arguments);
            let _ = write!(stderr, "{line}");
            let _ = stderr.flush();
            *tool_line_open = true;
        }
        LoopEvent::ToolFinish { outcome, .. } => {
            if *tool_line_open {
                if outcome.is_error {
                    let _ = writeln!(stderr, " ✗");
                } else {
                    let _ = writeln!(stderr);
                }
                *tool_line_open = false;
            }
        }
        LoopEvent::TurnComplete { .. } | LoopEvent::ContextCompacted { .. } => {}
    }
}

fn format_tool_start(name: &str, arguments: &serde_json::Value) -> String {
    // Tool arguments are model-controlled and are written directly into a
    // terminal transcript. Keep the useful first line while dropping escape
    // and other control characters before the outer line cap is applied.
    fn clip(text: &str, max: usize) -> String {
        let text = text.trim();
        let first_line = text.lines().next().unwrap_or("").trim_end();
        let mut out: String = first_line
            .chars()
            .filter(|ch| !ch.is_control() || *ch == '\t')
            .take(max)
            .collect();
        if first_line.chars().count() > max || text.lines().count() > 1 {
            out.push('…');
        }
        out
    }

    fn nonblank_field<'a>(arguments: &'a serde_json::Value, field: &str) -> Option<&'a str> {
        arguments
            .get(field)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.trim().is_empty())
    }

    // The production surface currently has exactly one tool. Preserve its
    // argv-oriented summary (which is also the most useful command/path/
    // pattern summary) while redacting values for headless callers too.
    let redacted = redact_json(arguments);
    let body = match name {
        "greppy" => {
            let joined = redacted
                .get("args")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            let joined = if joined.is_empty() {
                redacted
                    .get("batch")
                    .and_then(|v| v.as_array())
                    .map(|cmds| {
                        cmds.iter()
                            .map(|cmd| {
                                cmd.as_array()
                                    .map(|a| {
                                        a.iter()
                                            .filter_map(|v| v.as_str())
                                            .collect::<Vec<_>>()
                                            .join(" ")
                                    })
                                    .unwrap_or_default()
                            })
                            .collect::<Vec<_>>()
                            .join(" ; ")
                    })
                    .map(|list| format!("batch: {list}"))
                    .unwrap_or_default()
            } else {
                joined
            };
            format!("→ greppy {}", clip(&joined, TOOL_LINE_MAX))
        }
        other => {
            // Keep meaningful invocation fields readable if an extension or
            // future caller supplies a tool-shaped object; raw JSON remains a
            // safe last resort for malformed/opaque arguments.
            let summary = nonblank_field(&redacted, "command")
                .map(str::to_string)
                .or_else(|| {
                    nonblank_field(&redacted, "pattern").map(|pattern| {
                        nonblank_field(&redacted, "path").map_or_else(
                            || pattern.to_string(),
                            |path| format!("{pattern} in {path}"),
                        )
                    })
                })
                .or_else(|| nonblank_field(&redacted, "path").map(str::to_string));
            let summary = summary.unwrap_or_else(|| redacted.to_string());
            format!("→ {other} {}", clip(&summary, TOOL_LINE_MAX))
        }
    };
    truncate_chars(&body, TOOL_LINE_MAX)
}

/// End a run that failed after its workspace was made: what is there is handed
/// in with the reason, so the caller never has to look for it.
fn fail_run(
    workspace: &AgentWorkspace,
    json: Option<&mut crate::agent_json::JsonEmitter>,
    json_session: &mut crate::agent_json::JsonSession,
    ending: &mut crate::delivery::Ending,
    one_shot: bool,
    code: u8,
    message: &str,
) -> u8 {
    if one_shot {
        ending.reason = Some(message.to_owned());
        let answer = format!("Run stopped\n\n{message}");
        match crate::delivery::hand_in(workspace, &answer, ending) {
            Ok((_, delivery)) => json_session.delivery = Some(delivery),
            Err(error) => eprintln!("greppy -p: nothing could be handed in: {error}"),
        }
    }
    crate::agent_json::emit_error_result_opt(json, json_session, code, message)
}

/// Why the agent did not get to the end of its answer, if it did not.
fn unfinished(session: &SessionSummary, config: &AgentConfig) -> Option<String> {
    if let Some(error) = &session.error {
        return Some(format!("agent error: {error}"));
    }
    if run_was_cancelled(session.last_stop.as_ref(), config.cancel.as_ref()) {
        return Some("cancelled".into());
    }
    match session.last_stop.as_ref()? {
        LoopStop::EndTurn => None,
        LoopStop::Deadline => Some("the time limit was reached".into()),
        LoopStop::MaxTurns => Some("the turn limit was reached".into()),
        other => Some(stop_label(other).to_owned()),
    }
}

/// Check the work against the caller's contract. The check command runs like a
/// command of the agent: in the worktree, in the same sandbox.
fn verify_delivery(
    contract: &crate::delivery::Contract,
    workspace: &AgentWorkspace,
    env: &mut GreppyEnv,
) -> Vec<crate::delivery::Check> {
    let worktree = workspace.worktree_path();
    let changes = match workspace.pending_changes() {
        Ok(changes) => changes,
        Err(error) => return vec![crate::delivery::Check::unreadable(&error.to_string())],
    };
    let baseline_files = |path: &str| {
        let listed = greppy_git::command()
            .args(["--literal-pathspecs", "ls-tree", "-r", "-z"])
            .args(["--full-tree", "--name-only"])
            .arg(workspace.baseline_view_commit())
            .args(["--", path])
            .current_dir(worktree)
            .stderr(std::process::Stdio::null())
            .output();
        let listed = listed.map(|listed| listed.stdout).unwrap_or_default();
        let names = listed.split(|byte| *byte == 0);
        names
            .filter(|name| !name.is_empty())
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .collect()
    };
    contract.verify(worktree, &changes, &baseline_files, &mut |command| {
        let usual = env.set_bash_timeout(contract.check_timeout);
        let call = serde_json::json!({"args": ["bash-smart", "--", command]});
        let result = greppy_agent::ExecutionEnv::call_tool(env, "greppy", &call);
        env.set_bash_timeout(usual);
        crate::delivery::CommandResult::from_tool(&result.content, result.is_error)
    })
}

fn keep_worktree_on_error(workspace: &AgentWorkspace) {
    if let Err(error) = workspace.keep() {
        eprintln!("greppy -p: could not mark failed workspace as kept: {error}");
    }
    eprintln!(
        "worktree kept for debugging (expires in 24 hours; next agent startup reaps it): {}",
        workspace.worktree_path().display()
    );
}

/// Consistent Tampered diagnostic: name the **worktree directory** (not a
/// nested `.git` control file) and state that it was kept for inspection.
/// Used by create/reuse-reset, finish, and cleanup paths so exit 3 always has
/// the same shape.
fn report_tampered(err: &WorkspaceError, worktree: Option<&Path>) {
    let mut stderr = io::stderr().lock();
    report_tampered_to(err, worktree, &mut stderr);
}

fn report_tampered_to(err: &WorkspaceError, worktree: Option<&Path>, stderr: &mut impl Write) {
    let kept = match (worktree, err) {
        (Some(wt), _) => wt.to_path_buf(),
        (None, WorkspaceError::Tampered { path, .. }) => {
            // Prefer the worktree directory when the error path is its `.git`.
            if path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n == ".git")
            {
                path.parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| path.clone())
            } else {
                path.clone()
            }
        }
        (None, _) => PathBuf::from("<unknown>"),
    };
    let _ = writeln!(
        stderr,
        "greppy -p: {err}\n\
         worktree kept for inspection: {}",
        kept.display()
    );
}

/// Map a cleanup failure to an exit code.
///
/// **Any** cleanup failure is a non-zero exit: a successful run whose cleanup
/// fails is not a success.
///
/// - [`WorkspaceError::Tampered`] → [`EXIT_AGENT`] (3); message names the
///   worktree directory and states the tree was kept for inspection.
/// - other errors (stable reset/clean, temp removal, …) → [`EXIT_AGENT`] (3);
///   message names the failure and the worktree path that was kept.
fn map_cleanup_error(err: &WorkspaceError, worktree: Option<&Path>, stderr: &mut impl Write) -> u8 {
    match err {
        WorkspaceError::Tampered { .. } => {
            report_tampered_to(err, worktree, stderr);
            EXIT_AGENT
        }
        other => {
            let kept = worktree
                .map(|wt| wt.to_path_buf())
                .unwrap_or_else(|| PathBuf::from("<unknown>"));
            let _ = writeln!(
                stderr,
                "greppy -p: worktree cleanup failed: {other}\n\
                 worktree kept: {}",
                kept.display()
            );
            EXIT_AGENT
        }
    }
}

fn make_run_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("agent-{}-{nanos}-{seq}", std::process::id())
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Resolve the sandbox mode for a `-p` run.
///
/// `--no-sandbox` / `GREPPY_NO_SANDBOX` → `Off` (one stderr line).
/// Otherwise prepare the run's narrow writable roots **exactly once**
/// ([`agent_sandbox::resolve_enforce_spec`]: create + full-path symlink
/// validation + canonicalize) and probe the platform backend. The resulting
/// `Enforce` spec carries those fixed canonical roots for the whole agent run;
/// per-tool `apply` never re-resolves them.
///
/// `Unsupported` (Linux without Landlock ABI ≥ V2) warns once and falls back
/// to `Off`; any other error aborts with [`EXIT_AGENT`].
fn resolve_sandbox_mode(
    args: &AgentArgs,
    worktree_path: &Path,
    git_dir: &Path,
    run_id: &str,
    scratch_dir: &Path,
    agent_data: &Path,
) -> Result<SandboxMode, u8> {
    if args.no_sandbox {
        eprintln!("sandbox disabled");
        return Ok(SandboxMode::Off);
    }
    let raw = writable_roots_for(worktree_path, git_dir, run_id, scratch_dir, agent_data);
    match agent_sandbox::resolve_enforce_spec(&raw) {
        Ok(mode) => Ok(mode),
        Err(SandboxError::Unsupported) => {
            eprintln!(
                "greppy -p: sandbox unsupported on this kernel/platform — continuing unsandboxed"
            );
            Ok(SandboxMode::Off)
        }
        Err(e) => {
            eprintln!("greppy -p: sandbox setup failed: {e}");
            Err(EXIT_AGENT)
        }
    }
}

/// Per-run directory for this agent's browser runtime socket.
///
/// The web runtime needs a Unix socket, and `ensure_private_dir` **writes**
/// (`set_permissions`) even when the directory already exists — so a sandboxed
/// tool child cannot use the operator's shared `/tmp/greppy-daemon-<uid>`.
///
/// Giving the run its own directory beats widening the sandbox onto the shared
/// one: the agent's browser can then never touch the sockets of the operator's
/// other greppy daemons, and the grant dies with the run.
///
/// Must stay short. Browser `RuntimeScope` only honours `GREPPY_WEB_RUNTIME_DIR`
/// as a socket directory when it is <= 32 bytes, because a Unix socket path is
/// capped near 104 bytes — which is exactly why the default is under `/tmp`
/// and not the long macOS temp root.
pub(crate) fn agent_runtime_dir(run_id: &str) -> std::path::PathBuf {
    greppy_agent::greppy_env::agent_runtime_dir(run_id)
}

/// Removes this invocation's browser-runtime directory with its page views.
///
/// The web shutdown guard is scoped inside the one-shot session and therefore
/// runs before this outer guard.  `remove_dir` deliberately refuses a
/// non-empty directory: an unexpected socket/file or a hash collision must be
/// preserved for diagnosis rather than recursively deleting another process's
/// state.
struct AgentRuntimeDirCleanup {
    path: std::path::PathBuf,
}

impl AgentRuntimeDirCleanup {
    fn new(run_id: &str) -> Self {
        Self {
            path: agent_runtime_dir(run_id),
        }
    }
}

impl Drop for AgentRuntimeDirCleanup {
    fn drop(&mut self) {
        // This run's own page views; nobody reads them after it has ended.
        let _ = std::fs::remove_dir_all(self.path.join("view-snapshots"));
        match std::fs::remove_dir(&self.path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => eprintln!(
                "greppy: preserved non-empty or unavailable agent runtime directory {}: {error}",
                self.path.display()
            ),
        }
    }
}

/// Writable roots for a sandboxed `-p` tool subprocess.
///
/// Deliberately narrow — each entry has a one-line reason. Do **not** re-add
/// the platform cache, global temp root, the operator's greppy data root, or
/// whole Cargo home: those defeat per-worktree isolation and the stable-tree lock.
fn writable_roots_for(
    worktree_path: &Path,
    git_dir: &Path,
    run_id: &str,
    scratch_dir: &Path,
    agent_data: &Path,
) -> Vec<std::path::PathBuf> {
    let mut roots = Vec::with_capacity(5);

    // Worktree: agent proposal edits and worktree-local builds land here.
    roots.push(worktree_path.to_path_buf());

    // Private Git control namespace: index, refs, locks and new objects are a
    // second WorkspaceCore CoW namespace. Normal Git commands must be able to
    // update it without granting the provider mount parent or another Agent's
    // Git state.
    roots.push(git_dir.to_path_buf());

    // Scratch: per-run temp only (TMPDIR points here). Never the global temp root.
    roots.push(scratch_dir.to_path_buf());

    // Isolated greppy data root for this agent worktree (GREPPY_STORE_DIR).
    // Contains the worktree's store, locks/, and trash/ under one tree that is
    // not the operator's global Application Support / XDG greppy data. Index-
    // backed commands call ensure_workspace_store which also touches locks +
    // trash under data_root — granting this isolated root covers them without
    // opening every other workspace index. Lease files live under
    // `<agent_data>/locks/`; the sandbox only grants directories (Seatbelt
    // subpath / Landlock PathBeneath), so locks/ cannot be narrowed to a single
    // lease file without a file-level grant API.
    roots.push(agent_data.to_path_buf());

    // Confined tool children use CARGO_HOME=<run scratch>/cargo and
    // CARGO_TARGET_DIR=<run scratch>/target (prepare_tool_cache_env). Those
    // paths are already below scratch_dir. Do not create or grant the unused
    // operator caches: existing storage symlinks are not writable run roots.

    // This run's own browser-runtime socket directory. Narrow on purpose: NOT
    // the shared /tmp/greppy-daemon-<uid>, so the agent cannot reach the
    // sockets of the operator's other greppy daemons. Without it the tool child
    // dies with "cannot allocate web-runtime socket", because ensure_private_dir
    // calls set_permissions even on an existing directory.
    let runtime_dir = agent_runtime_dir(run_id);
    if std::fs::create_dir_all(&runtime_dir).is_ok() {
        // 0700 up front so the child's own ensure_private_dir finds what it
        // wants and the socket is never group/world reachable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    roots.push(runtime_dir);

    // Stable-worktree PARENT and the sibling lock file must stay outside every
    // tool-writable root (worktree path itself is root 1; its parent is not).
    roots
}

/// Ensure the worktree's greppy index is usable before the first agent turn.
///
/// Skips quietly when `doctor --json` already reports `embedding_complete:
/// true` (warm tree). Otherwise prints one cold-tree line, runs
/// `<current_exe> index` (incremental) with credential scrub and no sandbox,
/// then re-checks doctor. Failure warns with the consequence and continues —
/// the agent can still work via name/text search while embeddings catch up.
/// Without `with_embeddings` they are the task of a later job.
fn ensure_semantic_index(worktree_path: &Path, json_mode: bool, with_embeddings: bool) {
    if with_embeddings && doctor_reports_embedding_complete(worktree_path) {
        return;
    }

    let Ok(bin) = std::env::current_exe() else {
        eprintln!(
            "greppy -p: cannot resolve current binary to prewarm index — \
             semantic search may report building until index finishes"
        );
        return;
    };

    eprintln!("indexing the agent worktree (first run for this repository)…");

    let mut cmd = Command::new(&bin);
    cmd.arg("index")
        .current_dir(worktree_path)
        .stdin(std::process::Stdio::null());
    if json_mode {
        cmd.stdout(std::process::Stdio::piped());
    }
    scrub_credential_env(&mut cmd);

    let status = if json_mode {
        match cmd.spawn() {
            Ok(mut child) => {
                if let Some(mut stdout) = child.stdout.take() {
                    let mut stderr = io::stderr();
                    let _ = io::copy(&mut stdout, &mut stderr);
                }
                child.wait()
            }
            Err(error) => Err(error),
        }
    } else {
        cmd.status()
    };

    match status {
        Ok(status) if status.success() => {
            if with_embeddings && !doctor_reports_embedding_complete(worktree_path) {
                eprintln!(
                    "greppy -p: index finished but doctor reports not complete — continuing; \
                     semantic search may report building until the index finishes"
                );
            }
        }
        Ok(status) => {
            eprintln!(
                "greppy -p: index prewarm exited {status} — continuing; \
                 semantic search may report building until the index finishes"
            );
        }
        Err(e) => {
            eprintln!(
                "greppy -p: index prewarm failed to start ({e}) — continuing; \
                 semantic search may report building until the index finishes"
            );
        }
    }
}

/// Start the existing index command as its normal observable background job.
/// The interactive worker monitors the same JSON record used by `index status`
/// and renders it in the TUI; no indexing or embedding logic is duplicated.
fn start_semantic_index(worktree_path: &Path) -> Option<crate::BackgroundJobLaunch> {
    if doctor_reports_embedding_complete(worktree_path) {
        return None;
    }
    let root = worktree_path.to_string_lossy().into_owned();
    crate::spawn_agent_background_index(Some(&root), "agent-startup")
}

static EFFORT: std::sync::OnceLock<Effort> = std::sync::OnceLock::new();

/// Remember `--effort` for every client of this process.
pub(crate) fn choose_effort(effort: Option<Effort>) {
    if let Some(effort) = effort {
        let _ = EFFORT.set(effort);
    }
}

/// `--effort` or `GREPPY_EFFORT`, else the setting, else nothing is sent.
fn configured_effort() -> Option<Effort> {
    static SETTING: std::sync::OnceLock<Option<Effort>> = std::sync::OnceLock::new();
    EFFORT.get().copied().or_else(|| {
        *SETTING.get_or_init(|| {
            let text = crate::agent_tui::AgentSettings::load().effort?;
            text.parse()
                .map_err(|error| eprintln!("greppy: effort in agent-settings.json: {error}"))
                .ok()
        })
    })
}

pub(crate) fn client_for_endpoint(endpoint: &str, model: &str, api_key: Option<&str>) -> Client {
    let client = Client::new(endpoint, model)
        .with_profiles(crate::agent_tui::model_profiles_path())
        .with_effort(configured_effort());
    match api_key {
        Some(key) => client.with_api_key(key),
        None => client,
    }
}

fn monitor_index_startup(
    launch: crate::BackgroundJobLaunch,
    worktree_path: &Path,
    bridge: &crate::agent_tui::EventBridge,
    cancel: &AtomicBool,
) -> Result<bool, String> {
    monitor_index_startup_with_health(
        launch,
        worktree_path,
        bridge,
        cancel,
        doctor_reports_embedding_complete,
    )
}

fn monitor_index_startup_with_health(
    mut launch: crate::BackgroundJobLaunch,
    worktree_path: &Path,
    bridge: &crate::agent_tui::EventBridge,
    cancel: &AtomicBool,
    health: impl FnOnce(&Path) -> bool,
) -> Result<bool, String> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            let owned = matches!(&launch, crate::BackgroundJobLaunch::Owned { .. });
            cancel_background_job(launch);
            bridge.send_discrete(SessionEvent::Warning(
                if owned {
                    "Index monitoring cancelled; automatic indexing stops when no other waiter remains."
                } else {
                    "Startup monitoring stopped; the shared index job continues."
                }
                .into(),
            ));
            return Ok(false);
        }

        if let Some(job) = crate::read_background_job(launch.path()) {
            let state = job
                .get("state")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("starting");
            if state == "failed" {
                let detail = job
                    .get("last_error")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown error");
                bridge.send_discrete(SessionEvent::Warning(format!("Indexing failed: {detail}")));
                reap_owned_background_job(&mut launch);
                return Ok(false);
            }
            let completed = job
                .get("completed_spans")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .unwrap_or(0);
            let total = job
                .get("total_spans")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .unwrap_or(0);
            let backend = job
                .get("backend")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let embedding_phase = match backend {
                "metal" => "Generating embeddings (Metal GPU)",
                "cuda" => "Generating embeddings (CUDA GPU)",
                "cpu" => "Generating embeddings (CPU)",
                _ => "Generating embeddings",
            };
            let phase = match state {
                "analyzing" => "Analyzing source code",
                "storing" | "indexing" => "Writing code index",
                "loading_model" => "Loading embedding model",
                "embedding" => embedding_phase,
                "refreshing" | "starting" => "Preparing code index",
                _ => "Preparing workspace",
            };
            let show_counters = matches!(state, "analyzing" | "embedding");
            let rate_milli_per_second = show_counters
                .then(|| {
                    job.get("rate_milli_spans_per_second")
                        .and_then(serde_json::Value::as_u64)
                })
                .flatten();
            let eta_seconds = show_counters
                .then(|| job.get("eta_seconds").and_then(serde_json::Value::as_u64))
                .flatten();
            let detail = job
                .get("current_detail")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            bridge.send_setup_progress(SessionEvent::BackgroundProgress {
                phase: phase.into(),
                detail,
                unit: if state == "embedding" {
                    "spans".into()
                } else if state == "analyzing" {
                    "files".into()
                } else {
                    "items".into()
                },
                completed: if show_counters { completed } else { 0 },
                total: if show_counters { total } else { 0 },
                rate_milli_per_second,
                eta_seconds,
            });
        } else if !index_startup_job_is_running(&mut launch) {
            // A removed journal is the terminal publication, not a reason to
            // launch a full doctor process on every UI polling tick. Wait for
            // the owned child (or attached writer) to finish, then prove the
            // published snapshot once. Incomplete production indexes remain
            // blocked; test-only inference skips are handled by the caller.
            let ready = health(worktree_path);
            reap_owned_background_job(&mut launch);
            if !ready && std::env::var_os("GREPPY_TEST_SKIP_INFERENCE").is_none() {
                bridge.send_discrete(SessionEvent::Warning(
                    "The index job ended before embeddings were complete.".into(),
                ));
            }
            return Ok(ready);
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// A background job that ends with the run. What it has embedded so far is in
/// the shared cache, the store it was writing belongs to the run.
struct JobOfThisRun(crate::BackgroundJobLaunch);

impl Drop for JobOfThisRun {
    fn drop(&mut self) {
        if let crate::BackgroundJobLaunch::Owned { child, .. } = &mut self.0 {
            // The job leads its own process group, admission wrapper included.
            #[cfg(unix)]
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn cancel_background_job(launch: crate::BackgroundJobLaunch) {
    if let crate::BackgroundJobLaunch::Owned {
        mut child,
        path,
        demand,
    } = launch
    {
        if demand.is_none() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(path);
            return;
        }
        drop(demand);
        let _ = std::thread::Builder::new()
            .name("greppy-agent-index-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            });
    }
}

fn reap_owned_background_job(launch: &mut crate::BackgroundJobLaunch) {
    if let crate::BackgroundJobLaunch::Owned { child, .. } = launch {
        let _ = child.wait();
    }
}

fn index_startup_job_is_running(launch: &mut crate::BackgroundJobLaunch) -> bool {
    match launch {
        crate::BackgroundJobLaunch::Owned { child, .. } => {
            matches!(child.try_wait(), Ok(None) | Err(_))
        }
        crate::BackgroundJobLaunch::Attached { root, .. } => {
            crate::background_job_writer_active(root)
        }
    }
}

/// Cheap completeness signal: `doctor --json` → `embedding_complete == true`.
///
/// Any spawn/parse failure means "not known complete" so the caller runs index.
fn doctor_reports_embedding_complete(worktree_path: &Path) -> bool {
    let Ok(bin) = std::env::current_exe() else {
        return false;
    };
    let mut cmd = Command::new(bin);
    cmd.arg("doctor")
        .arg("--json")
        .current_dir(worktree_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    scrub_credential_env(&mut cmd);
    let Ok(output) = cmd.output() else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return false;
    };
    value
        .get("embedding_complete")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// Credential env vars stripped from agent-spawned greppy subprocesses
/// (prewarm index / doctor). Mirrors the greppy-agent tool blocklist so
/// API keys held by the agent process never leak into children.
const CREDENTIAL_ENV_BLOCKLIST: &[&str] = &[
    "GREPPY_API_KEY",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "XAI_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "SSH_AUTH_SOCK",
];

pub(crate) fn scrub_credential_env(cmd: &mut Command) {
    for key in CREDENTIAL_ENV_BLOCKLIST {
        cmd.env_remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique(tag: &str) -> PathBuf {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "greppy-agent-cli-{tag}-{}-{}-{}",
            std::process::id(),
            seq,
            nanos
        ))
    }

    fn parse(args: &[&str]) -> Result<AgentArgs, clap::error::Error> {
        let mut full: Vec<OsString> = vec![OsString::from("greppy -p")];
        full.extend(args.iter().map(OsString::from));
        AgentArgs::try_parse_from(full)
    }

    #[test]
    fn interactive_settings_supply_flag_free_startup_defaults() {
        let mut args = parse(&[]).expect("parse");
        let settings = crate::agent_tui::AgentSettings {
            endpoint: Some("http://127.0.0.1:18318".into()),
            model: Some("configured-model".into()),
            private_store: true,
            no_sandbox: true,
            skip_selfcheck: true,
            ..crate::agent_tui::AgentSettings::default()
        };
        apply_interactive_settings(&mut args, &[], &settings);
        assert_eq!(args.endpoint, "http://127.0.0.1:18318");
        assert_eq!(args.model.as_deref(), Some("configured-model"));
        assert!(args.private_store);
        assert!(args.no_sandbox);
        assert!(args.skip_selfcheck);
    }

    #[test]
    fn parse_task_model_endpoint_max_turns_flags() {
        let a = parse(&[
            "fix the bug",
            "--model",
            "claude-test",
            "--endpoint",
            "http://127.0.0.1:9999",
            "--max-turns",
            "7",
            "--deadline-secs",
            "1800",
            "--apply",
            "--diff",
            "--keep-worktree",
        ])
        .expect("parse");
        assert_eq!(a.task.as_deref(), Some("fix the bug"));
        assert_eq!(a.model.as_deref(), Some("claude-test"));
        assert_eq!(a.endpoint, "http://127.0.0.1:9999");
        assert_eq!(a.max_turns, 7);
        assert_eq!(a.deadline_secs, Some(1800));
        assert!(a.apply);
        assert!(a.diff);
        assert!(a.keep_worktree);
        assert!(!a.no_sandbox);
    }

    /// Serializes the tests that mutate `GREPPY_DEADLINE_SECS`.
    ///
    #[test]
    fn parse_defaults() {
        // Clear env influence for this unit test by passing model explicitly.
        // Also clear GREPPY_DEADLINE_SECS so env cannot inject a default.
        let _serialized = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("GREPPY_DEADLINE_SECS");
        std::env::remove_var("GREPPY_DEADLINE_SECS");
        let a = parse(&["do it", "--model", "m"]).expect("parse");
        assert_eq!(a.task.as_deref(), Some("do it"));
        assert_eq!(a.endpoint, DEFAULT_ENDPOINT);
        assert_eq!(a.max_turns, DEFAULT_MAX_TURNS);
        assert_eq!(a.deadline_secs, None);
        assert!(!a.apply);
        assert!(!a.diff);
        assert!(!a.keep_worktree);
        assert!(a.isolated);
        assert!(!a.no_sandbox);
        let shared = parse(&["do it", "--model", "m", "--isolated=false"]).expect("parse");
        assert!(!shared.isolated);
        let flag = parse(&["do it", "--model", "m", "--isolated"]).expect("parse");
        assert!(flag.isolated);
        let first = make_run_id();
        let second = make_run_id();
        assert_ne!(first, second);
        assert!(first.starts_with("agent-"));
        assert!(first.len() <= 128);
        match prev {
            Some(v) => std::env::set_var("GREPPY_DEADLINE_SECS", v),
            None => std::env::remove_var("GREPPY_DEADLINE_SECS"),
        }
    }

    #[test]
    fn parse_deadline_secs_flag() {
        let _serialized = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("GREPPY_DEADLINE_SECS");
        std::env::remove_var("GREPPY_DEADLINE_SECS");
        let a = parse(&["do it", "--model", "m", "--deadline-secs", "42"]).expect("parse");
        assert_eq!(a.deadline_secs, Some(42));
        match prev {
            Some(v) => std::env::set_var("GREPPY_DEADLINE_SECS", v),
            None => std::env::remove_var("GREPPY_DEADLINE_SECS"),
        }
    }

    #[test]
    fn parse_deadline_secs_from_env() {
        let _serialized = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("GREPPY_DEADLINE_SECS");
        std::env::set_var("GREPPY_DEADLINE_SECS", "99");
        let a = parse(&["do it", "--model", "m"]).expect("parse");
        assert_eq!(a.deadline_secs, Some(99));
        match prev {
            Some(v) => std::env::set_var("GREPPY_DEADLINE_SECS", v),
            None => std::env::remove_var("GREPPY_DEADLINE_SECS"),
        }
    }

    #[test]
    fn removed_workspace_backend_and_fresh_flags_are_rejected() {
        assert!(parse(&["do it", "--model", "m", "--fresh"]).is_err());
        assert!(parse(&["do it", "--model", "m", "--workspace-backend", "native",]).is_err());
    }

    #[test]
    fn parse_no_sandbox_flag() {
        let a = parse(&["do it", "--model", "m", "--no-sandbox"]).expect("parse");
        assert!(a.no_sandbox);
    }

    #[test]
    fn parse_skip_selfcheck_flag() {
        let a = parse(&["do it", "--model", "m", "--skip-selfcheck"]).expect("parse");
        assert!(a.skip_selfcheck);
        let b = parse(&["do it", "--model", "m"]).expect("parse");
        assert!(!b.skip_selfcheck);
    }

    #[test]
    fn validate_missing_task_errors() {
        let a = parse(&["--model", "m"]).expect("parse allows absent task");
        assert!(a.task.is_none());
        assert_eq!(validate_args(&a, false), Err(EXIT_USAGE));
        assert_eq!(validate_args(&a, true), Ok(()));
    }

    #[test]
    fn validate_missing_model_errors() {
        // Build args without relying on env: construct struct directly.
        let a = AgentArgs {
            deliver: None,
            on: None,
            task: Some("hi".into()),
            model: None,
            endpoint: DEFAULT_ENDPOINT.into(),
            max_output_tokens: None,
            effort: None,
            max_turns: 40,
            deadline_secs: None,
            apply: false,
            diff: false,
            keep_worktree: false,
            isolated: true,
            private_store: false,
            no_sandbox: false,
            skip_selfcheck: false,
            continue_session: false,
            resume: None,
            json: false,
            enable: Vec::new(),
            append_system_prompt: None,
        };
        assert_eq!(validate_args(&a, false), Err(EXIT_USAGE));
    }

    #[test]
    fn validate_empty_task_errors() {
        let a = AgentArgs {
            deliver: None,
            on: None,
            task: Some("   ".into()),
            model: Some("m".into()),
            endpoint: DEFAULT_ENDPOINT.into(),
            max_output_tokens: None,
            effort: None,
            max_turns: 40,
            deadline_secs: None,
            apply: false,
            diff: false,
            keep_worktree: false,
            isolated: true,
            private_store: false,
            no_sandbox: false,
            skip_selfcheck: false,
            continue_session: false,
            resume: None,
            json: false,
            enable: Vec::new(),
            append_system_prompt: None,
        };
        assert_eq!(validate_args(&a, false), Err(EXIT_USAGE));
    }

    #[test]
    fn help_text_covers_contract_and_exit_codes() {
        // Assert on the RENDERED clap help so override_help is what users see.
        use clap::CommandFactory;
        let help = AgentArgs::command().render_long_help().to_string();
        assert!(help.contains("127.0.0.1:8317"), "help={help}");
        assert!(help.contains("CLIProxyAPI"), "help={help}");
        assert!(help.contains("GREPPY_API_KEY"), "help={help}");
        assert!(help.contains("Exit codes"), "help={help}");
        assert!(help.contains("0  ok"), "help={help}");
        assert!(help.contains("2  no gateway"), "help={help}");
        assert!(help.contains("3  agent"), "help={help}");
        assert!(
            help.contains("4  --apply") || help.contains("4  "),
            "help={help}"
        );
        // Contract text exactly once: no duplicated "Usage:" section from clap.
        let usage_count = help.matches("Usage:").count();
        assert_eq!(
            usage_count, 1,
            "Usage: must appear exactly once; got {usage_count} in:\n{help}"
        );
        // F9: -p collision escape hatch.
        assert!(
            help.contains("greppy -e -p") || help.contains("leading `-p`"),
            "help missing -p escape hatch: {help}"
        );
        // Write-confinement honesty: roots listed, network open, --no-sandbox.
        assert!(
            help.contains("write-confined") || help.contains("write-confinement"),
            "help must describe write-confinement: {help}"
        );
        assert!(
            help.contains("--no-sandbox") || help.contains("no-sandbox"),
            "help must mention --no-sandbox: {help}"
        );
        assert!(
            help.contains("--skip-selfcheck") || help.contains("skip-selfcheck"),
            "help must mention --skip-selfcheck: {help}"
        );
        assert!(
            help.contains("ignored files are excluded"),
            "help must document ignored-file exclusion: {help}"
        );
        assert!(help.contains("/model"), "help must mention /model: {help}");
        assert!(
            help.contains("--continue"),
            "help must mention --continue: {help}"
        );
        assert!(
            help.contains("--resume"),
            "help must mention --resume: {help}"
        );
        assert!(help.contains("--json"), "help must mention --json: {help}");
        assert!(
            help.contains("ignored build caches") || help.contains("ignored files"),
            "help must document ignored-cache default: {help}"
        );
        assert!(!help.contains("--workspace-backend"), "help={help}");
        assert!(!help.contains("--fresh"), "help={help}");
        assert!(
            help.contains("network") || help.contains("reads and network"),
            "help must note network stays open: {help}"
        );
        // Single-tool surface + bash-smart.
        assert!(
            help.contains("exactly one tool") || help.contains("one tool"),
            "help must describe the single greppy tool surface: {help}"
        );
        assert!(
            help.contains("bash-smart"),
            "help must mention bash-smart: {help}"
        );
        assert!(
            help.contains("Plain HTTP and\nhttps addresses work"),
            "help must state which addresses work: {help}"
        );
        // Wall-clock deadline: flag + between-turns semantics.
        assert!(
            help.contains("--deadline-secs") || help.contains("deadline-secs"),
            "help must mention --deadline-secs: {help}"
        );
        assert!(
            help.contains("between turns") || help.contains("never cut in half"),
            "help must state deadline stops between turns: {help}"
        );
    }

    #[test]
    fn cancelled_loop_maps_to_exit_130() {
        assert_eq!(
            result_exit_and_status(true, None, EXIT_OK, "clean"),
            (EXIT_CANCELLED, "cancelled")
        );
        assert_eq!(
            result_exit_and_status(false, None, EXIT_CANCELLED, "clean"),
            (EXIT_CANCELLED, "cancelled")
        );
        assert_eq!(
            result_exit_and_status(false, Some(&LoopStop::EndTurn), EXIT_OK, "proposal"),
            (EXIT_OK, "proposal")
        );
        for stop in [
            LoopStop::MaxTurns,
            LoopStop::MaxTokens,
            LoopStop::Deadline,
            LoopStop::Stuck,
        ] {
            assert_eq!(
                result_exit_and_status(false, Some(&stop), EXIT_OK, "proposal"),
                (EXIT_INCOMPLETE, "incomplete"),
                "{stop:?}"
            );
        }
        assert_eq!(
            result_exit_and_status(false, Some(&LoopStop::MaxTurns), EXIT_AGENT, "proposal"),
            (EXIT_AGENT, "error")
        );
        assert_eq!(
            result_exit_and_status(
                false,
                Some(&LoopStop::MaxTurns),
                EXIT_INCOMPLETE,
                "proposal"
            ),
            (EXIT_INCOMPLETE, "incomplete")
        );
        assert_eq!(
            result_exit_and_status(true, Some(&LoopStop::MaxTurns), EXIT_INCOMPLETE, "proposal"),
            (EXIT_CANCELLED, "cancelled")
        );
        let flag = Arc::new(AtomicBool::new(false));
        assert!(!run_was_cancelled(Some(&LoopStop::EndTurn), Some(&flag)));
        flag.store(true, Ordering::SeqCst);
        assert!(run_was_cancelled(Some(&LoopStop::EndTurn), Some(&flag)));
        assert!(run_was_cancelled(Some(&LoopStop::Cancelled), None));
        assert!(!run_was_cancelled(Some(&LoopStop::EndTurn), None));
    }

    #[test]
    fn deadline_stop_line_shape() {
        // Mirror the exact stderr shape printed on LoopStop::Deadline.
        let secs: u64 = 1800;
        let line = format!(
            "stopped: wall-clock deadline reached ({secs}s) — the result may be incomplete"
        );
        assert!(line.contains("stopped: wall-clock deadline reached (1800s)"));
        assert!(line.contains("the result may be incomplete"));
    }

    /// The operator cache is a read-only input, not a run-owned writable root.
    /// Deliberately exercise a valid storage link, a retargeted link and a
    /// dangling cache link without changing HOME or touching real user caches.
    #[cfg(unix)]
    #[test]
    fn toolchain_cache_roots_preserve_operator_links_and_refuse_run_escape() {
        use std::os::unix::fs::symlink;
        let _env_guard = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(fixture.path()).unwrap();
        let cargo = base.join("operator-cargo");
        let cache = base.join("storage-cache");
        let outside = base.join("ungranted");
        for directory in [&cargo, &cache, &outside] {
            fs::create_dir(directory).unwrap();
        }
        fs::write(cache.join("retained"), b"original-cache").unwrap();
        symlink(&cache, cargo.join("registry")).unwrap();
        let missing = base.join("missing-cache-volume");
        symlink(&missing, cargo.join("git")).unwrap();
        struct CargoEnv(Option<OsString>);
        impl Drop for CargoEnv {
            fn drop(&mut self) {
                match &self.0 {
                    Some(value) => std::env::set_var("CARGO_HOME", value),
                    None => std::env::remove_var("CARGO_HOME"),
                }
            }
        }
        let previous = CargoEnv(std::env::var_os("CARGO_HOME"));
        std::env::set_var("CARGO_HOME", &cargo);
        let operator_home = std::env::var_os("HOME");
        let wt = base.join("worktree");
        let git = base.join("git-state");
        let scratch = base.join("scratch");
        let data = base.join("agent-data");
        let run = base.file_name().unwrap().to_string_lossy();
        let _runtime_cleanup = AgentRuntimeDirCleanup::new(&run);
        let raw = writable_roots_for(&wt, &git, &run, &scratch, &data);
        let roots = agent_sandbox::prepare_writable_roots(&raw)
            .expect("operator cache links must not block private scratch setup");
        assert_eq!(raw.len(), 5, "only run-owned roots may be granted");
        assert!(!roots
            .iter()
            .any(|root| cargo.starts_with(root) || cache.starts_with(root)));
        assert_eq!(fs::read_link(cargo.join("registry")).unwrap(), cache);
        assert_eq!(fs::read_link(cargo.join("git")).unwrap(), missing);
        assert!(
            !missing.exists(),
            "must not create through a dangling operator link"
        );
        assert_eq!(fs::read(cache.join("retained")).unwrap(), b"original-cache");
        // Retargeting the ungranted alias cannot authorize its new destination.
        fs::remove_file(cargo.join("registry")).unwrap();
        symlink(&outside, cargo.join("registry")).unwrap();
        let next = writable_roots_for(&wt, &git, &run, &scratch, &data);
        assert_eq!(agent_sandbox::prepare_writable_roots(&next).unwrap(), roots);
        assert!(!roots.iter().any(|root| outside.starts_with(root)));
        // A symlink supplied as an actual run root is still rejected before any
        // missing child is created outside. No general canonicalize bypass.
        symlink(&outside, scratch.join("escape")).unwrap();
        let forbidden = scratch.join("escape/new-child");
        let error = agent_sandbox::prepare_writable_roots(&[forbidden]).unwrap_err();
        assert!(error.to_string().contains("symlink component"), "{error}");
        assert!(!outside.join("new-child").exists());
        assert_eq!(std::env::var_os("HOME"), operator_home);
        drop(previous);
    }

    #[test]
    fn writable_roots_are_narrow_no_global_shared_state() {
        let _env_guard = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let wt = unique("roots-wt");
        fs::create_dir_all(&wt).unwrap();
        let git_dir = unique("roots-git-state");
        fs::create_dir_all(&git_dir).unwrap();
        let run_id = "run-roots-test";
        let scratch = unique("roots-scratch");
        fs::create_dir_all(&scratch).unwrap();
        let agent_data = unique("roots-agent-data");
        fs::create_dir_all(&agent_data).unwrap();
        // Point data_root() at the isolated agent data for this test process
        // so any cache helpers agree with writable_roots_for.
        let prev_store = std::env::var_os("GREPPY_STORE_DIR");
        std::env::set_var("GREPPY_STORE_DIR", &agent_data);

        let roots = writable_roots_for(&wt, &git_dir, run_id, &scratch, &agent_data);

        // Worktree + scratch + isolated agent data present.
        assert!(
            roots.iter().any(|r| r == &wt),
            "worktree missing: {roots:?}"
        );
        assert!(
            roots.iter().any(|r| r == &git_dir),
            "private Git CoW namespace missing: {roots:?}"
        );
        assert!(
            roots.iter().any(|r| r == &scratch),
            "scratch missing: {roots:?}"
        );
        assert!(
            roots.iter().any(|r| r == &agent_data),
            "agent data root missing: {roots:?}"
        );

        // No global temp / platform cache / whole cargo home.
        let global_temp = std::env::temp_dir();
        assert!(
            !roots.iter().any(|r| r == &global_temp),
            "global temp must not be a root: {roots:?}"
        );
        // Every root has a run-specific owner; operator package caches are
        // absent because confined child cache writes already live in scratch.
        assert_eq!(roots.len(), 5, "unexpected writable root: {roots:?}");
        assert!(
            !roots.iter().any(|r| {
                let s = r.to_string_lossy();
                (s.ends_with("Caches") || s.ends_with(".cache"))
                    && !s.contains("greppy-agent-data")
                    && !s.contains("greppy-agent-scratch")
            }),
            "platform cache must not be a root: {roots:?}"
        );

        // Under the isolated agent data, store + locks live beneath agent_data.
        let store = greppy_core::cache::workspace_store_dir(&wt);
        assert!(
            store.starts_with(&agent_data),
            "store {store:?} must live under agent data {agent_data:?}"
        );
        let locks = greppy_core::cache::locks_root();
        assert!(
            locks.starts_with(&agent_data),
            "locks {locks:?} must live under agent data {agent_data:?}"
        );

        match prev_store {
            Some(v) => std::env::set_var("GREPPY_STORE_DIR", v),
            None => std::env::remove_var("GREPPY_STORE_DIR"),
        }
        let _ = fs::remove_dir_all(&wt);
        let _ = fs::remove_dir_all(&git_dir);
        let _ = fs::remove_dir_all(&scratch);
        let _ = fs::remove_dir_all(&agent_data);
    }

    #[test]
    fn agent_runtime_cleanup_removes_only_its_empty_directory() {
        let run_id = format!(
            "runtime-cleanup-{}-{}",
            std::process::id(),
            unique("runtime-cleanup").display()
        );
        let runtime_dir = agent_runtime_dir(&run_id);
        fs::create_dir_all(&runtime_dir).unwrap();
        drop(AgentRuntimeDirCleanup::new(&run_id));
        assert!(!runtime_dir.exists());

        fs::create_dir_all(runtime_dir.join("view-snapshots")).unwrap();
        fs::write(runtime_dir.join("view-snapshots/page"), b"view").unwrap();
        drop(AgentRuntimeDirCleanup::new(&run_id));
        assert!(!runtime_dir.exists(), "page views stay behind");

        fs::create_dir_all(&runtime_dir).unwrap();
        fs::write(runtime_dir.join("unexpected-owner"), b"preserve").unwrap();
        drop(AgentRuntimeDirCleanup::new(&run_id));
        assert!(runtime_dir.join("unexpected-owner").is_file());
        fs::remove_dir_all(runtime_dir).unwrap();
    }

    #[test]
    fn resolve_sandbox_mode_no_sandbox_is_off() {
        let a = AgentArgs {
            deliver: None,
            on: None,
            task: Some("t".into()),
            model: Some("m".into()),
            endpoint: DEFAULT_ENDPOINT.into(),
            max_output_tokens: None,
            effort: None,
            max_turns: 40,
            deadline_secs: None,
            apply: false,
            diff: false,
            keep_worktree: false,
            isolated: true,
            private_store: false,
            no_sandbox: true,
            skip_selfcheck: false,
            continue_session: false,
            resume: None,
            json: false,
            enable: Vec::new(),
            append_system_prompt: None,
        };
        let wt = unique("sb-off");
        fs::create_dir_all(&wt).unwrap();
        let git_dir = unique("sb-off-git-state");
        fs::create_dir_all(&git_dir).unwrap();
        let run_id = wt.file_name().unwrap().to_string_lossy().into_owned();
        let scratch = unique("sb-off-scratch");
        fs::create_dir_all(&scratch).unwrap();
        let agent_data = unique("sb-off-agent-data");
        fs::create_dir_all(&agent_data).unwrap();
        let mode =
            resolve_sandbox_mode(&a, &wt, &git_dir, &run_id, &scratch, &agent_data).expect("ok");
        assert!(matches!(mode, SandboxMode::Off));
        let _ = fs::remove_dir_all(&wt);
        let _ = fs::remove_dir_all(&git_dir);
        let _ = fs::remove_dir_all(&scratch);
        let _ = fs::remove_dir_all(&agent_data);
    }

    #[test]
    fn resolve_sandbox_mode_default_is_enforce() {
        let a = AgentArgs {
            deliver: None,
            on: None,
            task: Some("t".into()),
            model: Some("m".into()),
            endpoint: DEFAULT_ENDPOINT.into(),
            max_output_tokens: None,
            effort: None,
            max_turns: 40,
            deadline_secs: None,
            apply: false,
            diff: false,
            keep_worktree: false,
            isolated: true,
            private_store: false,
            no_sandbox: false,
            skip_selfcheck: false,
            continue_session: false,
            resume: None,
            json: false,
            enable: Vec::new(),
            append_system_prompt: None,
        };
        let wt = unique("sb-on");
        fs::create_dir_all(&wt).unwrap();
        let git_dir = unique("sb-on-git-state");
        fs::create_dir_all(&git_dir).unwrap();
        let run_id = wt.file_name().unwrap().to_string_lossy().into_owned();
        let scratch = unique("sb-on-scratch");
        fs::create_dir_all(&scratch).unwrap();
        let agent_data = unique("sb-on-agent-data");
        fs::create_dir_all(&agent_data).unwrap();
        let mode =
            resolve_sandbox_mode(&a, &wt, &git_dir, &run_id, &scratch, &agent_data).expect("ok");
        match mode {
            SandboxMode::Enforce(spec) => {
                assert!(!spec.writable_roots.is_empty());
                // Roots are pre-resolved (canonical); match via canonicalize.
                let wt_canon = fs::canonicalize(&wt).unwrap();
                assert!(
                    spec.writable_roots.iter().any(|r| r == &wt_canon),
                    "worktree missing from resolved roots: {:?} (want {wt_canon:?})",
                    spec.writable_roots
                );
                let git_canon = fs::canonicalize(&git_dir).unwrap();
                assert!(
                    spec.writable_roots.iter().any(|r| r == &git_canon),
                    "private Git namespace missing from resolved roots: {:?}",
                    spec.writable_roots
                );
                // Every root must be absolute (resolve-once invariant).
                assert!(spec.writable_roots.iter().all(|r| r.is_absolute()));
                // Isolated agent data is present; the operator global data root is not
                // (unless GREPPY_STORE_DIR was already overridden to match — compare
                // against the default-looking Application Support / XDG path only when
                // it differs from agent_data).
                let agent_data_canon = fs::canonicalize(&agent_data).unwrap();
                assert!(
                    spec.writable_roots.iter().any(|r| r == &agent_data_canon),
                    "agent data missing from resolved roots: {:?}",
                    spec.writable_roots
                );
            }
            SandboxMode::Off => {
                // Only acceptable if preflight reported Unsupported (non-mac/linux).
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                panic!("expected Enforce on macOS/Linux");
            }
        }
        let _ = fs::remove_dir_all(&wt);
        let _ = fs::remove_dir_all(&git_dir);
        let _ = fs::remove_dir_all(&scratch);
        let _ = fs::remove_dir_all(&agent_data);
    }

    #[test]
    fn is_agent_p_detection() {
        let mk = |parts: &[&str]| -> Vec<OsString> {
            parts.iter().map(|s| OsString::from(*s)).collect()
        };
        assert!(is_agent_p_invocation(&mk(&["greppy", "-p", "task"])));
        assert!(is_agent_p_invocation(&mk(&["greppy", "-p", "--help"])));
        assert!(is_agent_p_invocation(&mk(&[
            "greppy", "--root", "/tmp", "-p", "task"
        ])));
        assert!(!is_agent_p_invocation(&mk(&["greppy", "-R", "foo", "."])));
        assert!(!is_agent_p_invocation(&mk(&["greppy", "who-calls", "x"])));
        assert!(!is_agent_p_invocation(&mk(&["greppy", "pattern"])));
        // F9: `-e -p` is a grep passthrough spelling, not the agent.
        assert!(!is_agent_p_invocation(&mk(&["greppy", "-e", "-p", "X"])));
        assert!(!is_agent_p_invocation(&mk(&["greppy", "foo", "-p"])));
        assert!(is_agent_tui_invocation(&mk(&["greppy", "agent"])));
        assert!(is_agent_tui_invocation(&mk(&[
            "greppy", "--root", "/tmp", "agent"
        ])));
        assert!(!is_agent_tui_invocation(&mk(&["greppy", "agent.rs"])));
    }

    #[test]
    fn format_tool_start_truncates() {
        let long = "x".repeat(200);
        let args = serde_json::json!({"args": ["bash-smart", "--", "echo", long]});
        let line = format_tool_start("greppy", &args);
        assert!(line.starts_with("→ greppy "));
        assert!(line.chars().count() <= TOOL_LINE_MAX);
        assert!(line.ends_with('…'));
    }

    #[test]
    fn format_greppy_tool_line() {
        let args = serde_json::json!({"args": ["who-calls", "foo"]});
        assert_eq!(format_tool_start("greppy", &args), "→ greppy who-calls foo");
    }

    #[test]
    fn format_tool_start_drops_terminal_controls() {
        let args = serde_json::json!({
            "args": ["bash-smart", "--", "echo", "\u{1b}[31mred\u{7f}"]
        });
        let line = format_tool_start("greppy", &args);
        assert!(!line.contains('\u{1b}'));
        assert!(!line.contains('\u{7f}'));
        assert!(line.contains("[31mred"), "line={line}");
    }

    #[test]
    fn format_tool_start_prefers_meaningful_fields_to_raw_json() {
        assert_eq!(
            format_tool_start(
                "extension-tool",
                &serde_json::json!({"pattern": "TODO", "path": "src"})
            ),
            "→ extension-tool TODO in src"
        );
        assert_eq!(
            format_tool_start(
                "extension-tool",
                &serde_json::json!({"command": "cargo test", "path": "ignored"})
            ),
            "→ extension-tool cargo test"
        );
    }

    #[test]
    fn store_cleanup_skipped_under_agent_run_env() {
        let _env_guard = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os(greppy_agent::AGENT_RUN_ENV);
        std::env::set_var(greppy_agent::AGENT_RUN_ENV, "1");
        // Must return immediately — no GC under GREPPY_AGENT_RUN (WP21).
        crate::maybe_run_store_cleanup(None);
        match prev {
            Some(v) => std::env::set_var(greppy_agent::AGENT_RUN_ENV, v),
            None => std::env::remove_var(greppy_agent::AGENT_RUN_ENV),
        }
    }

    #[test]
    fn cleanup_tampered_maps_to_exit_agent_and_names_path() {
        // Error path is the worktree directory itself.
        let path = PathBuf::from("/tmp/greppy-agent-wt-inspect");
        let err = WorkspaceError::Tampered {
            path: path.clone(),
            detail: "pointer mismatch".into(),
        };
        let mut stderr = Vec::new();
        let code = map_cleanup_error(&err, None, &mut stderr);
        assert_eq!(code, EXIT_AGENT);
        let msg = String::from_utf8_lossy(&stderr);
        assert!(msg.contains("worktree kept for inspection"), "msg={msg}");
        assert!(
            msg.contains(path.to_string_lossy().as_ref()),
            "msg must name the worktree path: {msg}"
        );
        assert!(
            msg.contains("untrustworthy") || msg.contains("pointer mismatch"),
            "msg={msg}"
        );
    }

    #[test]
    fn cleanup_tampered_names_worktree_when_error_path_is_dot_git() {
        // Common identity-failure path is `<worktree>/.git`; diagnostic must
        // still name the worktree directory, not the control file.
        let wt = PathBuf::from("/tmp/greppy-agent-wt-inspect");
        let git_file = wt.join(".git");
        let err = WorkspaceError::Tampered {
            path: git_file,
            detail: "pointer mismatch".into(),
        };
        let mut stderr = Vec::new();
        let code = map_cleanup_error(&err, None, &mut stderr);
        assert_eq!(code, EXIT_AGENT);
        let msg = String::from_utf8_lossy(&stderr);
        assert!(msg.contains("worktree kept for inspection"), "msg={msg}");
        assert!(
            msg.contains(wt.to_string_lossy().as_ref()),
            "msg must name the worktree directory (not only .git): {msg}"
        );
        // The "kept for inspection" line should end with the worktree, not `.git`.
        let kept_line = msg
            .lines()
            .find(|l| l.contains("worktree kept for inspection"))
            .expect("kept line");
        assert!(
            !kept_line.trim_end().ends_with(".git"),
            "kept path must be the worktree dir, got: {kept_line}"
        );
    }

    #[test]
    fn report_tampered_with_explicit_worktree_is_consistent() {
        // Finish / create paths pass the known worktree directory explicitly.
        let wt = PathBuf::from("/tmp/greppy-agent-finish-wt");
        let err = WorkspaceError::Tampered {
            path: wt.join(".git"),
            detail: "rewritten pointer".into(),
        };
        let mut stderr = Vec::new();
        report_tampered_to(&err, Some(&wt), &mut stderr);
        let msg = String::from_utf8_lossy(&stderr);
        assert!(msg.contains("worktree kept for inspection"), "msg={msg}");
        assert!(
            msg.contains(wt.to_string_lossy().as_ref()),
            "msg must name explicit worktree: {msg}"
        );
        assert!(
            msg.contains("untrustworthy") || msg.contains("rewritten"),
            "msg={msg}"
        );
    }

    #[test]
    fn report_tampered_create_path_shape() {
        // Create/reuse-reset path: no separate worktree arg beyond the error.
        let wt = PathBuf::from("/tmp/greppy-agent-create-wt");
        let err = WorkspaceError::Tampered {
            path: wt.clone(),
            detail: "registration mismatch".into(),
        };
        let mut stderr = Vec::new();
        report_tampered_to(&err, None, &mut stderr);
        let msg = String::from_utf8_lossy(&stderr);
        assert!(msg.starts_with("greppy -p: "), "msg={msg}");
        assert!(msg.contains("worktree kept for inspection"), "msg={msg}");
        assert!(
            msg.contains(wt.to_string_lossy().as_ref()),
            "msg must name worktree: {msg}"
        );
    }

    #[test]
    fn cleanup_non_tampered_forces_nonzero_exit() {
        // Any cleanup failure (reset/clean/remove) is a non-zero exit; a
        // successful run whose cleanup fails is not a success.
        let wt = PathBuf::from("/tmp/greppy-agent-cleanup-fail-wt");
        let err = WorkspaceError::GitFailed {
            command: "git worktree remove".into(),
            stderr: "boom".into(),
            status: Some(128),
        };
        let mut stderr = Vec::new();
        let code = map_cleanup_error(&err, Some(&wt), &mut stderr);
        assert_eq!(
            code, EXIT_AGENT,
            "non-Tampered cleanup failure must force exit 3"
        );
        let msg = String::from_utf8_lossy(&stderr);
        assert!(msg.contains("worktree cleanup failed"), "msg={msg}");
        assert!(
            msg.contains(wt.to_string_lossy().as_ref()),
            "msg must name the worktree path: {msg}"
        );
        assert!(msg.contains("worktree kept"), "msg={msg}");
    }

    #[test]
    fn cleanup_non_tampered_without_worktree_arg_still_exits_nonzero() {
        let err = WorkspaceError::GitFailed {
            command: "git clean".into(),
            stderr: "permission denied".into(),
            status: Some(1),
        };
        let mut stderr = Vec::new();
        let code = map_cleanup_error(&err, None, &mut stderr);
        assert_eq!(code, EXIT_AGENT);
        let msg = String::from_utf8_lossy(&stderr);
        assert!(msg.contains("worktree cleanup failed"), "msg={msg}");
        assert!(msg.contains("worktree kept"), "msg={msg}");
    }

    #[test]
    fn parse_continue_and_resume_flags() {
        let a = parse(&["--model", "m", "--continue"]).expect("parse");
        assert!(a.continue_session);
        assert!(a.task.is_none());
        let b = parse(&["--model", "m", "--resume", "sess-1"]).expect("parse");
        assert_eq!(b.resume.as_deref(), Some("sess-1"));
        assert!(parse(&["--model", "m", "--continue", "--resume", "x"]).is_err());
        let headless = parse(&["task", "--model", "m", "--continue"]).expect("parse");
        assert_eq!(validate_args(&headless, false), Ok(()));
        assert_eq!(validate_args(&headless, true), Ok(()));
        let resumed = parse(&["task", "--model", "m", "--resume", "sess-1"]).expect("parse");
        assert_eq!(validate_args(&resumed, false), Ok(()));
        let invalid = parse(&["task", "--model", "m", "--resume", "../x"]).expect("parse");
        assert_eq!(validate_args(&invalid, false), Err(EXIT_USAGE));
        assert_eq!(validate_args(&invalid, true), Err(EXIT_USAGE));
        let json = parse(&["task", "--model", "m", "--json"]).expect("parse");
        assert!(json.json);
        assert_eq!(validate_args(&json, false), Ok(()));
        assert_eq!(validate_args(&json, true), Err(EXIT_USAGE));
    }

    #[test]
    fn resolve_headless_session_errors_are_usage() {
        let root = unique("headless-session");
        let _ = fs::create_dir_all(&root);
        let store = SessionStore::new(&root, "demo");
        let missing = resolve_headless_session_record(
            &store,
            "demo",
            "m",
            "run",
            false,
            Some("does-not-exist"),
        )
        .unwrap_err();
        assert_eq!(missing.0, EXIT_USAGE);
        assert!(
            missing
                .1
                .starts_with("greppy -p: cannot resume session does-not-exist:"),
            "{}",
            missing.1
        );
        let none =
            resolve_headless_session_record(&store, "demo", "m", "run", true, None).unwrap_err();
        assert_eq!(none.0, EXIT_USAGE);
        assert_eq!(none.1, "greppy -p: no previous session for this project");
        let (fresh, resumed) =
            resolve_headless_session_record(&store, "demo", "m", "run", false, None).unwrap();
        assert!(!resumed);
        assert_eq!(fresh.source, "headless");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn interactive_agent_needs_neither_task_nor_model_flags() {
        let args = parse(&[]).expect("parse flagless interactive invocation");
        assert_eq!(validate_args(&args, true), Ok(()));
        assert_eq!(validate_args(&args, false), Err(EXIT_USAGE));
    }

    #[test]
    fn finished_index_without_journal_checks_health_once_and_refuses_incomplete_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut child = Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn completed indexer");
        assert!(child.wait().expect("finish indexer").success());
        let launch = crate::BackgroundJobLaunch::Owned {
            child,
            path: dir.path().join("removed-index-job.json"),
            demand: None,
        };
        let (bridge, _intake) = crate::agent_tui::bounded_pair();
        let cancel = AtomicBool::new(false);
        let checks = std::cell::Cell::new(0);
        let ready = monitor_index_startup_with_health(launch, dir.path(), &bridge, &cancel, |_| {
            checks.set(checks.get() + 1);
            false
        })
        .expect("terminal monitor");
        assert_eq!(checks.get(), 1, "one proof after terminal publication");
        assert!(
            !ready,
            "index exit 0 alone cannot prove embedding completeness"
        );
    }

    #[test]
    fn cancelling_attached_index_job_never_touches_foreign_job_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("foreign-index-job.json");
        fs::write(&path, "{}\n").expect("write job marker");
        let launch = crate::BackgroundJobLaunch::Attached {
            path: path.clone(),
            root: dir.path().to_path_buf(),
            _demand: None,
        };

        cancel_background_job(launch);

        assert!(path.exists(), "attached job belongs to another process");
    }

    #[test]
    fn cancelling_owned_index_job_reaps_child_and_removes_its_job_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("owned-index-job.json");
        fs::write(&path, "{}\n").expect("write job marker");
        let child = std::process::Command::new("sh")
            .args(["-c", "sleep 30"])
            .spawn()
            .expect("spawn child");
        let launch = crate::BackgroundJobLaunch::Owned {
            child,
            path: path.clone(),
            demand: None,
        };

        cancel_background_job(launch);

        assert!(!path.exists());
    }

    #[test]
    fn proposal_message_uses_final_answer_title_and_body() {
        assert_eq!(
            proposal_answer_message("Repair lifecycle\n\nPreserve operator dirt."),
            "Repair lifecycle\n\nPreserve operator dirt."
        );
        assert_eq!(
            proposal_answer_message(""),
            "Agent proposal (response incomplete)"
        );
        let answer = "All 4 tests pass. The task is complete.\n\n---\n\n**Title:** Fix clamp to return upper bound for values above the range\n\n**Status:** done";
        assert_eq!(
            proposal_answer_message(answer),
            format!("Fix clamp to return upper bound for values above the range\n\n{answer}")
        );
        assert_eq!(
            proposal_answer_message("## Title: Fix clamp\n\nStatus: done"),
            "Fix clamp\n\nStatus: done"
        );
        let answer = "All four calls ran. The fix is in.\n\n**Fix the clamp upper-bound bug**\n\nStatus: done\n\n- mathlib/ranges.py:6";
        assert_eq!(
            proposal_answer_message(answer),
            format!("Fix the clamp upper-bound bug\n\n{answer}")
        );
        assert_eq!(
            proposal_answer_message("Fix clamp\n\nStatus: done"),
            "Fix clamp\n\nStatus: done"
        );
        assert_eq!(parse(&["task", "--model", "m"]).unwrap().max_turns, 0);
        assert!(!LONG_HELP.contains("default 40"));
    }

    #[test]
    fn long_help_mentions_submodule_limitation() {
        assert!(
            LONG_HELP.contains("submodule"),
            "LONG_HELP must state the submodule limitation"
        );
    }
}
