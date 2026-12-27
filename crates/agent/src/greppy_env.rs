//! Production [`ExecutionEnv`](crate::env::ExecutionEnv): one tool over self-invocation.
//!
//! The model sees exactly one tool — `greppy`. It dispatches by spawning the
//! greppy binary as a subprocess with captured stdio (self-invocation). Command
//! execution goes through the same tool as `bash-smart -- CMD`. In production
//! the binary is `std::env::current_exe()`; tests inject a stub via
//! [`GreppyEnv::with_binary`].
//!
//! Capture policy: stdout is read fully, then stderr is appended after stdout
//! (separated by a newline only when both are non-empty). This is deterministic
//! and avoids interleaving races.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::env::{ExecutionEnv, ToolOutcome};
use crate::mcp::{McpHub, MCP_INLINE_BYTES};
use crate::protocol::ToolDefinition;
use crate::sandbox::{self, SandboxMode};

/// No default per-tool timeout: the run deadline is the budget.
pub const DEFAULT_BASH_TIMEOUT: Duration = Duration::MAX;

/// No default per-tool timeout, including verified edits.
pub const DEFAULT_GREPPY_TIMEOUT: Duration = Duration::MAX;

/// Tool calls the model issued before the deadline stopped the loop still run
/// for at most this long past the deadline (owner decision 2026-10-06): edits
/// from the last turn land in the proposal instead of failing after 0 s.
pub const DEFAULT_DEADLINE_GRACE: Duration = Duration::from_secs(30);

/// Default combined stdout+stderr cap (64 KiB).
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 65_536;

/// Installs the parent-owned attach token onto an authorized `greppy web`
/// child via inherited FD 4. Preparation runs in the trusted parent and
/// receives the actual tool argv before the child is spawned. The returned
/// value must be held until after
/// `spawn` so the CLOEXEC pipe end stays open through fork.
type AttachHold = Box<dyn Send>;
type PrepareAttachFd = fn(&mut Command, &[String]) -> io::Result<AttachHold>;
pub static PREPARE_ATTACH_FD: OnceLock<PrepareAttachFd> = OnceLock::new();

/// Told the arguments of every greppy call before it starts. A confined call
/// can use the shared daemons of this machine but not start them; the parent
/// starts what the call is going to need.
pub static BEFORE_GREPPY_CALL: OnceLock<fn(&[String])> = OnceLock::new();

/// Raw namespace input for this agent's browser owner. Retain this path for
/// later CLI lifecycle operations: its text is part of the endpoint identity.
pub fn agent_runtime_dir(run_id: &str) -> PathBuf {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in run_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    // "/tmp/greppy-agent-" + 8 hex = 26 bytes, under the endpoint path cap.
    PathBuf::from(format!("/tmp/greppy-agent-{:08x}", hash as u32))
}

/// Host-provided contextual signal, appended to the captured tool envelope.
/// The subprocess byte streams and its exit status remain unchanged.
pub type ContextStatusHook = fn(&Path, &[String], &str) -> Option<String>;

type LooksAtWork = dyn Fn(&Path) -> Option<WorkNote> + Send + Sync;

/// What is to say about the work after a command.
#[derive(Debug)]
pub struct WorkNote {
    pub text: String,
    /// The caller has all it asked for, and the run can end.
    pub finished: bool,
}

/// Looks at the worktree after a command that may have changed it. What it
/// returns is added to the answer of that command.
#[derive(Clone)]
pub struct WorkHook(Arc<LooksAtWork>);

impl std::fmt::Debug for WorkHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WorkHook")
    }
}

/// Credential / secret env vars stripped from every tool subprocess.
///
/// This is a **blocklist**, not a sandbox: PATH, HOME, and everything else
/// still pass through. Tool children must not inherit API keys or tokens
/// that the agent process itself may hold.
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

/// Production execution environment: single `greppy` tool over self-invocation.
#[derive(Debug, Clone)]
pub struct GreppyEnv {
    greppy_bin: PathBuf,
    root: PathBuf,
    output_owner: PathBuf,
    output_storage: PathBuf,
    bash_timeout: Duration,
    greppy_timeout: Duration,
    max_output_bytes: usize,
    deadline: Option<Instant>,
    deadline_grace: Duration,
    retained_bytes: Arc<AtomicU64>,
    run_scratch: PathBuf,
    sandbox: SandboxMode,
    context_status: Option<(String, ContextStatusHook)>,
    after_work: Option<WorkHook>,
    finished: Arc<AtomicBool>,
    /// When the answer arrived whose calls are running, in Unix milliseconds.
    answered_ms: Option<u128>,
    /// Web and desktop manuals enabled for this run. Shared so `&self` tool
    /// calls (including a batch) can record `capabilities enable`.
    capabilities: Arc<std::sync::atomic::AtomicU8>,
    /// The part of them whose manual is in the system prompt.
    prompted: u8,
    /// MCP servers of this run. The parent talks to them itself.
    mcp: Option<Arc<McpHub>>,
}

impl GreppyEnv {
    /// Build an env that re-invokes the running binary against `root`.
    pub fn new(root: PathBuf) -> io::Result<Self> {
        Self::with_binary(std::env::current_exe()?, root)
    }

    /// Build an env that invokes an injectable binary (tests use a stub script).
    pub fn with_binary(greppy_bin: PathBuf, root: PathBuf) -> io::Result<Self> {
        static RUN_SEQUENCE: AtomicU64 = AtomicU64::new(1);
        let run_scratch = std::env::temp_dir().join(format!(
            "greppy-agent-{}-{}",
            std::process::id(),
            RUN_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(run_scratch.join("home"))?;
        Ok(Self {
            greppy_bin,
            output_owner: root.clone(),
            output_storage: std::env::temp_dir().join("greppy-agent-output"),
            root,
            bash_timeout: DEFAULT_BASH_TIMEOUT,
            greppy_timeout: DEFAULT_GREPPY_TIMEOUT,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            deadline: None,
            deadline_grace: DEFAULT_DEADLINE_GRACE,
            retained_bytes: Arc::new(AtomicU64::new(0)),
            run_scratch,
            sandbox: SandboxMode::Off,
            context_status: None,
            after_work: None,
            finished: Arc::new(AtomicBool::new(false)),
            answered_ms: None,
            capabilities: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            prompted: 0,
            mcp: None,
        })
    }

    /// Override the wall-clock timeout used for `bash-smart` greppy invocations.
    pub fn with_bash_timeout(mut self, timeout: Duration) -> Self {
        self.bash_timeout = timeout;
        self
    }

    /// Change the limit for one command of the caller; returns the old one.
    pub fn set_bash_timeout(&mut self, timeout: Duration) -> Duration {
        std::mem::replace(&mut self.bash_timeout, timeout)
    }

    /// Override the wall-clock timeout used for non-`bash-smart` greppy invocations.
    pub fn with_greppy_timeout(mut self, timeout: Duration) -> Self {
        self.greppy_timeout = timeout;
        self
    }

    /// Bind retained evidence to the durable original checkout, not a disposable worktree.
    pub fn with_output_owner(mut self, owner: PathBuf) -> Self {
        self.output_owner = owner;
        self
    }

    /// Keep recoverable output outside the workspace scratch deleted at finish.
    pub fn with_output_storage(mut self, storage: PathBuf) -> Self {
        self.output_storage = storage;
        self
    }

    /// Bind every subprocess to the run's remaining wall-clock budget plus
    /// [`DEFAULT_DEADLINE_GRACE`].
    pub fn with_deadline(mut self, deadline: Option<Instant>) -> Self {
        self.deadline = deadline;
        self
    }

    /// Override how long past the deadline an already issued tool may run.
    pub fn with_deadline_grace(mut self, grace: Duration) -> Self {
        self.deadline_grace = grace;
        self
    }

    /// Override the combined-output byte cap.
    pub fn with_max_output_bytes(mut self, max_output_bytes: usize) -> Self {
        self.max_output_bytes = max_output_bytes;
        self
    }

    /// Set the write-confinement sandbox applied to every tool subprocess.
    ///
    /// Defaults to [`SandboxMode::Off`] so non-`-p` callers are unchanged.
    /// `greppy -p` enables [`SandboxMode::Enforce`] with the run's writable
    /// roots (worktree, private Git state, per-run scratch and agent data).
    pub fn with_sandbox(mut self, mode: SandboxMode) -> Self {
        self.sandbox = mode;
        self
    }

    /// Manuals included from the first turn (`--enable`), before any tool call.
    pub fn with_capabilities(mut self, caps: crate::prompt::CapabilitySet) -> Self {
        self.prompted |= caps.bits();
        self.capabilities.fetch_or(caps.bits(), Ordering::Relaxed);
        self
    }

    /// Connect the run to MCP servers (`greppy mcp list|describe|call`).
    pub fn with_mcp(mut self, hub: Arc<McpHub>) -> Self {
        self.mcp = Some(hub);
        self
    }

    pub fn capabilities(&self) -> crate::prompt::CapabilitySet {
        crate::prompt::CapabilitySet::from_bits(self.capabilities.load(Ordering::Relaxed))
    }

    /// Attach the host contextual status engine for this agent session.
    pub fn set_work_hook(
        &mut self,
        look: impl Fn(&Path) -> Option<WorkNote> + Send + Sync + 'static,
    ) {
        self.after_work = Some(WorkHook(Arc::new(look)));
    }

    pub fn with_context_status(mut self, scope: String, hook: ContextStatusHook) -> Self {
        self.context_status = Some((scope, hook));
        self
    }

    /// Keep resumed sessions bound to their saved session identity.
    pub fn set_context_scope(&mut self, scope: &str) {
        if let Some((current, _)) = self.context_status.as_mut() {
            *current = scope.to_owned();
        }
    }

    /// Run the startup self-check through this env's production tool path.
    ///
    /// See [`run_startup_self_check`]. Kept as a method so call sites read
    /// naturally next to the env they just built.
    pub fn startup_self_check(&mut self) -> Result<SelfCheckOk, SelfCheckError> {
        run_startup_self_check(self)
    }

    /// Remove the per-run scratch directory of an env used for one command.
    pub fn discard_scratch(self) {
        let _ = std::fs::remove_dir_all(&self.run_scratch);
    }

    /// Repository root this env operates on.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Path to the greppy binary (or test stub) that tools re-invoke.
    pub fn greppy_bin(&self) -> &Path {
        &self.greppy_bin
    }

    /// Current sandbox mode.
    pub fn sandbox(&self) -> &SandboxMode {
        &self.sandbox
    }

    fn greppy_tool_def() -> ToolDefinition {
        ToolDefinition {
            name: "greppy".to_string(),
            description: "Large outputs are retained: use [\"expand\", \"agent-output-ID\", \"--offset\", \"0\"] to retrieve a page (next offsets are printed). Answers every question about this repository (search, navigate, read, edit), reads the public web, and runs commands via bash-smart. Pass argv as an array. Web is available without asking: [\"web\", \"read\", \"https://example.com\"], [\"web\", \"search\", \"QUERY\"], [\"web\", \"research\", \"QUERY\"]. Repository example: [\"who-calls\", \"my_func\"]. Commands: [\"bash-smart\", \"--\", \"cargo\", \"test\"]. bash-smart returns compacted output: verdict line, then errors and warnings.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Argv for the greppy command (subcommand first)."
                    },
                    "batch": {
                        "type": "array",
                        "items": { "type": "array", "items": { "type": "string" } },
                        "description": "Instead of args: argv arrays, at most 16."
                    }
                }
            }),
        }
    }

    fn fold_output(&self, body: String, stdout: &[u8], stderr: &[u8]) -> String {
        self.fold_output_at(self.max_output_bytes, body, stdout, stderr)
    }

    fn fold_output_at(
        &self,
        inline_bytes: usize,
        body: String,
        stdout: &[u8],
        stderr: &[u8],
    ) -> String {
        if inline_bytes == 0 || body.len() <= inline_bytes {
            return body;
        }
        let bytes = body
            .len()
            .saturating_add(stdout.len())
            .saturating_add(stderr.len()) as u64;
        const RUN_RETENTION_BYTES: u64 = 64 * 1024 * 1024;
        if self
            .retained_bytes
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes)
                    .filter(|total| *total <= RUN_RETENTION_BYTES)
            })
            .is_err()
        {
            return body; // Retention budget cannot cause evidence loss.
        }
        static SEQUENCE: AtomicU64 = AtomicU64::new(1);
        let directory = self.output_storage.join(format!(
            "capture-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        static STORE_MUTEX: Mutex<()> = Mutex::new(());
        let _store_guard = STORE_MUTEX.lock().unwrap();
        let storage = directory.parent().unwrap();
        let lease = match acquire_output_storage(storage, bytes) {
            Ok(lease) => lease,
            Err(_) => {
                self.retained_bytes.fetch_sub(bytes, Ordering::Relaxed);
                return body;
            }
        };
        let path = directory.join("manifest.json");
        let owner =
            std::fs::canonicalize(&self.output_owner).unwrap_or_else(|_| self.output_owner.clone());
        let manifest = json!({"owner": owner, "created_at": unix_seconds(),
            "expires_at": unix_seconds().saturating_add(4 * 24 * 60 * 60), "bytes": bytes,
            "raw_stdout": "stdout.bin", "raw_stderr": "stderr.bin", "display": "output.txt",
            "stdout_hash": blake3::hash(stdout).to_hex().to_string(),
            "stderr_hash": blake3::hash(stderr).to_hex().to_string(),
            "display_hash": blake3::hash(body.as_bytes()).to_hex().to_string(),
            "pid": std::process::id(), "purpose": "agent tool evidence"});
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        let retained = (|| -> io::Result<()> {
            std::fs::create_dir(&directory)?;
            std::fs::write(directory.join("stdout.bin"), stdout)?;
            std::fs::write(directory.join("stderr.bin"), stderr)?;
            std::fs::write(directory.join("output.txt"), &body)?;
            std::fs::write(&path, &manifest_bytes)
        })();
        if retained.is_err() {
            self.retained_bytes.fetch_sub(bytes, Ordering::Relaxed);
            let _ = std::fs::remove_dir_all(&directory);
            return body;
        }
        drop(lease);
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        let id = format!(
            "agent-output-{}-{}",
            path.to_string_lossy()
                .as_bytes()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
            blake3::hash(&manifest_bytes).to_hex()
        );
        let mut end = inline_bytes;
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}\n[output retained as {id}; raw stdout/stderr preserved for four days, owner {}; expand with args [\"expand\", \"{id}\", \"--offset\", \"{end}\"]]", &body[..end], owner.display())
    }

    fn expand_output(&self, args: &[String]) -> ToolOutcome {
        let offset = match args {
            [_, _] => 0,
            [_, _, flag, value] if flag == "--offset" => match value.parse::<usize>() {
                Ok(offset) => offset,
                Err(_) => {
                    return ToolOutcome::err("expand offset must be a nonnegative byte offset")
                }
            },
            _ => return ToolOutcome::err("usage: expand agent-output-ID [--offset BYTES]"),
        };
        expand_agent_output(&self.output_owner, &args[1], offset, self.max_output_bytes)
    }

    fn call_greppy(&self, arguments: &Value) -> ToolOutcome {
        let mut args = match parse_string_array(arguments, "args") {
            Ok(args) => args,
            Err(msg) => return ToolOutcome::err(msg),
        };

        if args.first().map(String::as_str) == Some("greppy") {
            args.remove(0);
        }
        if args.first().map(String::as_str) == Some("expand")
            && args
                .get(1)
                .is_some_and(|id| id.starts_with("agent-output-"))
        {
            return self.expand_output(&args);
        }
        if let Some(msg) = greppy_guard(&args) {
            return ToolOutcome::err(msg);
        }
        if let Some(outcome) = self.call_mcp(&args) {
            return outcome;
        }
        // A manual that is already part of the instructions is not sent twice.
        if let Some(name) = capability_enable_name(&args) {
            if self.prompted & capability_bit(name) != 0 {
                return ToolOutcome::ok(format!(
                    "{name} is already enabled; its manual is in your instructions."
                ));
            }
        }
        let desktop_screenshot = args.first().map(String::as_str) == Some("desktop")
            && args.get(1).map(String::as_str) == Some("screenshot");
        // The desktop CLI defaults to human text; images require its stable envelope.
        if desktop_screenshot && !args.iter().any(|arg| arg == "--json") {
            args.push("--json".to_owned());
        }

        let configured_timeout = if args.first().map(String::as_str) == Some("bash-smart") {
            self.bash_timeout
        } else {
            self.greppy_timeout
        };

        let timeout = self
            .deadline
            .map(|deadline| {
                (deadline + self.deadline_grace).saturating_duration_since(Instant::now())
            })
            .or_else(|| (configured_timeout != Duration::MAX).then_some(configured_timeout));
        let mut cmd = Command::new(&self.greppy_bin);
        if let Err(e) = sandbox::apply(&mut cmd, &self.greppy_bin, &args, &self.sandbox) {
            return ToolOutcome::err(format!("sandbox: {e}"));
        }
        cmd.current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        prepare_tool_env(&mut cmd);
        for name in self.mcp.iter().flat_map(|hub| hub.credential_variables()) {
            cmd.env_remove(name);
        }
        // Only a write-confined child needs its caches inside the sandbox roots. Unconfined, the
        // tools keep the user's HOME and package caches (Go modules, Cargo, npm, pip, …) like any
        // shell: redirecting them to an empty scratch forced re-downloads and broke offline builds.
        if matches!(self.sandbox, SandboxMode::Enforce(_)) {
            prepare_tool_cache_env(&mut cmd, &self.run_scratch);
        }
        if let Some((scope, _)) = self.context_status.as_ref() {
            cmd.env("GREPPY_CONTEXT_SCOPE", scope)
                .env("GREPPY_CONTEXT_ENVELOPE", "1");
        }
        if let Some(answered) = self.answered_ms {
            cmd.env("GREPPY_ASKED_MS", answered.to_string());
        }
        let caps = self.capabilities.load(Ordering::Relaxed);
        if caps & crate::prompt::CapabilitySet::WEB != 0 {
            cmd.env("GREPPY_CAPABILITY_WEB", "1");
        }
        if caps & crate::prompt::CapabilitySet::DESKTOP != 0 {
            cmd.env("GREPPY_CAPABILITY_DESKTOP", "1");
        }
        if args.first().map(String::as_str) == Some("desktop") {
            // Upstream traces at debug can include tree text. Keep the child
            // quiet so that text cannot land on stderr and then in the log.
            cmd.env("GREPPY_LOG", "error");
            cmd.env("RUST_LOG", "error");
        }
        if let Some(before) = BEFORE_GREPPY_CALL.get() {
            before(&args);
        }
        // Register attach pre_exec AFTER sandbox::apply so callbacks run
        // sandbox first, then child-local dup2 onto FD 4.
        let attach_hold = if args.first().map(String::as_str) == Some("web") {
            match PREPARE_ATTACH_FD.get() {
                Some(prepare) => match prepare(&mut cmd, &args) {
                    Ok(hold) => Some(hold),
                    Err(error) => {
                        return ToolOutcome::err(format!("web parent preparation: {error}"));
                    }
                },
                None => {
                    return ToolOutcome::err(
                        "greppy web requires a parent-owned attach token on inherited fd 4",
                    );
                }
            }
        } else {
            None
        };

        match run_capture_held(&mut cmd, timeout, attach_hold) {
            Ok(captured) => {
                let actual_success = captured.success && !captured.timed_out;
                let no_match = captured.exit_code == Some(1)
                    && captured.stderr.is_empty()
                    && (captured.stdout.is_empty()
                        || String::from_utf8_lossy(&captured.stdout)
                            .lines()
                            .any(|line| {
                                line == "(no matches)"
                                    || line == "status: no_matches"
                                    || line.starts_with("no matches")
                                    || line.starts_with("message: no matches")
                            }));
                let normal_result = !captured.timed_out
                    && ((no_match
                        && matches!(
                            args.first().map(String::as_str),
                            Some("search" | "search-symbol" | "search-pattern" | "rg")
                        ))
                        || (args.first().map(String::as_str) == Some("bash-smart")
                            && String::from_utf8_lossy(&captured.stdout)
                                .lines()
                                .next()
                                .is_some_and(|line| line.starts_with("FAILED — exit "))));
                let screenshot = if args.first().map(String::as_str) == Some("web")
                    && args.get(1).map(String::as_str) == Some("screenshot")
                {
                    extract_png_base64(&merge_stdio(&captured.stdout, &captured.stderr))
                } else if desktop_screenshot && actual_success {
                    extract_desktop_png_base64(&String::from_utf8_lossy(&captured.stdout))
                } else {
                    None
                };
                let raw_stdout = captured.stdout.clone();
                let raw_stderr = captured.stderr.clone();
                let mut outcome = finalize_outcome(
                    captured,
                    usize::MAX,
                    matches!(args.first().map(String::as_str), Some("search" | "context")),
                );
                if normal_result {
                    outcome.is_error = false;
                }
                if let Some(data) = screenshot {
                    outcome.image_png_base64 = Some(data);
                    outcome.content = "screenshot attached as image for the model".to_owned();
                } else if args.first().map(String::as_str) == Some("desktop") {
                    if desktop_screenshot && actual_success {
                        outcome.is_error = true;
                        outcome.content.push_str(
                            "\ndesktop screenshot returned no usable PNG image in greppy.desktop.v1; \
                             no image was attached and visual verification did not occur",
                        );
                    }
                    outcome.content = crate::prompt::fence_untrusted_desktop(&outcome.content);
                }
                if args.first().map(String::as_str) == Some("desktop") {
                    // Do not keep a second raw copy. The model still sees the
                    // fenced body; session logs strip that fence.
                    let omitted = crate::prompt::omit_untrusted_desktop_for_log(&outcome.content)
                        .into_owned();
                    outcome.content = self.fold_output(
                        std::mem::take(&mut outcome.content),
                        omitted.as_bytes(),
                        b"",
                    );
                } else {
                    outcome.content = self.fold_output(outcome.content, &raw_stdout, &raw_stderr);
                }
                if actual_success {
                    if let Some(name) = capability_enable_name(&args) {
                        self.capabilities
                            .fetch_or(capability_bit(name), Ordering::Relaxed);
                    }
                }
                if !actual_success {
                    // What an earlier call of the same answer completed: the
                    // model has to see this failure first.
                    self.finished.store(false, Ordering::Relaxed);
                }
                let may_change =
                    is_edit_command(&args) || args.first().is_some_and(|it| it == "bash-smart");
                if let Some(WorkHook(look)) = self.after_work.as_ref().filter(|_| may_change) {
                    if let Some(notice) = look(&self.root) {
                        if !outcome.content.is_empty() && !outcome.content.ends_with('\n') {
                            outcome.content.push('\n');
                        }
                        // `write` has named what a JSON file holds.
                        let news = notice.text.lines().filter(|line| {
                            !(line.starts_with("- ")
                                && outcome.content.lines().any(|said| said == *line))
                        });
                        let news = news.collect::<Vec<_>>().join("\n");
                        outcome.content.push_str(&news);
                        self.finished
                            .store(notice.finished && actual_success, Ordering::Relaxed);
                    }
                }
                if actual_success {
                    if let Some((scope, hook)) = self.context_status.as_ref() {
                        if let Some(notice) =
                            hook(&self.root, &args, scope).filter(|notice| notice.len() <= 1024)
                        {
                            if !outcome.content.is_empty() && !outcome.content.ends_with('\n') {
                                outcome.content.push('\n');
                            }
                            outcome.content.push_str(&notice);
                        }
                    }
                }
                outcome
            }
            Err(msg) => ToolOutcome::err(msg),
        }
    }
}

impl GreppyEnv {
    /// `mcp …` runs here: a tool child is confined and has no credentials.
    /// Help goes to the child, which prints it like any other command's.
    fn call_mcp(&self, args: &[String]) -> Option<ToolOutcome> {
        let hub = self.mcp.as_ref()?;
        let (first, rest) = args.split_first()?;
        if first != "mcp" || rest.iter().any(|arg| arg == "--help" || arg == "-h") {
            return None;
        }
        let deadline = self.deadline.map(|deadline| deadline + self.deadline_grace);
        let mut outcome = hub.run(rest, deadline);
        let full = std::mem::take(&mut outcome.content);
        let inline = MCP_INLINE_BYTES.min(self.max_output_bytes);
        let raw = full.clone();
        outcome.content = self.fold_output_at(inline, full, raw.as_bytes(), b"");
        Some(outcome)
    }
}

struct OutputStorageLease(PathBuf);
impl Drop for OutputStorageLease {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// One shared writer and a 64 MiB store cap. Prune only expired owned artifacts;
/// if admission fails, callers return their full evidence instead of losing it.
fn acquire_output_storage(storage: &Path, additional: u64) -> io::Result<OutputStorageLease> {
    std::fs::create_dir_all(storage)?;
    let lock = storage.join("writer.lease");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)?;
    let lease = OutputStorageLease(lock);
    let mut used = 0u64;
    for entry in std::fs::read_dir(storage)? {
        let entry = entry?;
        if !entry.file_name().to_string_lossy().starts_with("capture-")
            || !entry.file_type()?.is_dir()
        {
            continue;
        }
        let directory = entry.path();
        let metadata = std::fs::read(directory.join("manifest.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        if metadata
            .as_ref()
            .and_then(|value| value.get("expires_at"))
            .and_then(Value::as_u64)
            .is_some_and(|expires| expires <= unix_seconds())
        {
            std::fs::remove_dir_all(&directory)?;
            continue;
        }
        for file in std::fs::read_dir(directory)? {
            used = used.saturating_add(file?.metadata()?.len());
        }
    }
    if used.saturating_add(additional).saturating_add(4096) > 64 * 1024 * 1024 {
        return Err(io::Error::other(
            "agent output storage byte budget exhausted",
        ));
    }
    Ok(lease)
}

fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Expand retained tool evidence across GreppyEnv instances and process restarts.
/// IDs name immutable manifests; owner and expiry are checked before reading.
/// Raw stdout/stderr remain beside the manifest without UTF-8 conversion.
pub fn expand_agent_output(root: &Path, id: &str, offset: usize, max_bytes: usize) -> ToolOutcome {
    let Some(encoded) = id.strip_prefix("agent-output-") else {
        return ToolOutcome::err("invalid agent output ID");
    };
    let Some((hex, checksum)) = encoded.rsplit_once('-') else {
        return ToolOutcome::err("invalid agent output ID");
    };
    if hex.is_empty()
        || !hex.len().is_multiple_of(2)
        || hex.len() > 8192
        || !hex.is_ascii()
        || checksum.len() != 64
    {
        return ToolOutcome::err("invalid agent output ID");
    }
    let decoded = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16))
        .collect::<Result<Vec<_>, _>>();
    let path = match decoded.ok().and_then(|bytes| String::from_utf8(bytes).ok()) {
        Some(path) => PathBuf::from(path),
        None => return ToolOutcome::err("invalid agent output ID"),
    };
    if !path.is_absolute()
        || path.file_name().and_then(|name| name.to_str()) != Some("manifest.json")
    {
        return ToolOutcome::err("invalid agent output manifest path");
    }
    let Some(directory) = path.parent() else {
        return ToolOutcome::err("invalid agent output directory");
    };
    if !directory
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with("capture-"))
        || directory
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            != Some("greppy-agent-output")
        || std::fs::canonicalize(&path).ok().as_ref() != Some(&path)
    {
        return ToolOutcome::err("invalid agent output artifact layout or symlink");
    }
    let manifest_bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(_) => {
            return ToolOutcome::err(
                "retained output unavailable; its temporary storage may have expired",
            )
        }
    };
    if blake3::hash(&manifest_bytes).to_hex().as_str() != checksum {
        return ToolOutcome::err(
            "retained output manifest corruption; refusing unverified evidence",
        );
    }
    let manifest: Value = match serde_json::from_slice(&manifest_bytes) {
        Ok(manifest) => manifest,
        Err(_) => return ToolOutcome::err("retained output manifest corruption"),
    };
    let owner = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_owned());
    if manifest.get("owner").and_then(Value::as_str) != owner.to_str() {
        return ToolOutcome::err("retained output belongs to a different repository owner");
    }
    if manifest
        .get("expires_at")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        <= unix_seconds()
    {
        return ToolOutcome::err("retained output expired after four days");
    }
    if manifest
        .get("bytes")
        .and_then(Value::as_u64)
        .unwrap_or(u64::MAX)
        > 64 * 1024 * 1024
    {
        return ToolOutcome::err("retained output exceeds the run byte budget");
    }
    for (file, key) in [
        ("stdout.bin", "stdout_hash"),
        ("stderr.bin", "stderr_hash"),
        ("output.txt", "display_hash"),
    ] {
        let artifact = directory.join(file);
        if std::fs::canonicalize(&artifact).ok().as_ref() != Some(&artifact) {
            return ToolOutcome::err("retained output artifact missing or replaced by a symlink");
        }
        if std::fs::metadata(&artifact)
            .map(|metadata| metadata.len())
            .unwrap_or(u64::MAX)
            > 64 * 1024 * 1024
        {
            return ToolOutcome::err("retained output artifact exceeds the byte budget");
        }
        let bytes = match std::fs::read(&artifact) {
            Ok(bytes) => bytes,
            Err(error) => return ToolOutcome::err(format!("retained output unavailable: {error}")),
        };
        if manifest.get(key).and_then(Value::as_str) != Some(blake3::hash(&bytes).to_hex().as_str())
        {
            return ToolOutcome::err("retained output corruption; refusing unverified evidence");
        }
    }
    let body = match std::fs::read_to_string(directory.join("output.txt")) {
        Ok(body) => body,
        Err(error) => return ToolOutcome::err(format!("retained output unavailable: {error}")),
    };
    if offset > body.len() || !body.is_char_boundary(offset) {
        return ToolOutcome::err("expand offset must be a UTF-8 boundary within the output");
    }
    let mut end = offset
        .saturating_add(max_bytes.clamp(1, DEFAULT_MAX_OUTPUT_BYTES))
        .min(body.len());
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    if end == offset && end < body.len() {
        end += body[offset..].chars().next().unwrap().len_utf8();
    }
    let mut page = body[offset..end].to_owned();
    if end < body.len() {
        page.push_str(&format!(
            "\n[next: args [\"expand\", \"{id}\", \"--offset\", \"{end}\"]]"
        ));
    }
    ToolOutcome::ok(page)
}

/// Prepare a tool subprocess environment: strip credential env vars and mark
/// the process tree as an agent run so `greppy -p` refuses to nest (a nested
/// `greppy -p` could otherwise launch a second agent).
///
/// `env_remove` wins over any prior command-scoped `.env(...)` entries and over
/// process inheritance, so secrets injected for tests (or accidentally set on
/// the `Command`) cannot leak into the child.
fn prepare_tool_env(cmd: &mut Command) {
    scrub_credential_env(cmd);
    cmd.env(crate::AGENT_RUN_ENV, "1");
}

/// Keep tool-created package/build caches within this run's writable scratch.
/// Provider credentials are loaded in the parent, before child HOME changes.
/// Operator cache aliases are not sandbox grants; CARGO_HOME and target writes
/// use the same scratch tree granted by the CLI's writable_roots_for.
fn prepare_tool_cache_env(cmd: &mut Command, scratch: &Path) {
    let home = scratch.join("home");
    if let Some(original_home) = std::env::var_os("HOME") {
        // Toolchains are durable read-only inputs; Cargo's writable cache is isolated.
        cmd.env(
            "RUSTUP_HOME",
            std::env::var_os("RUSTUP_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(original_home).join(".rustup")),
        );
    }
    cmd.env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("TMPDIR", scratch)
        .env("TMP", scratch)
        .env("TEMP", scratch);
    for (variable, directory) in [
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
        ("npm_config_cache", "npm"),
        ("NPM_CONFIG_CACHE", "npm"),
        ("PIP_CACHE_DIR", "pip"),
        ("UV_CACHE_DIR", "uv"),
        ("GOCACHE", "go-build"),
        ("GOPATH", "go"),
        ("GOMODCACHE", "go-mod"),
        ("GRADLE_USER_HOME", "gradle"),
        ("CARGO_HOME", "cargo"),
        ("CARGO_TARGET_DIR", "target"),
        ("CCACHE_DIR", "ccache"),
        ("SCCACHE_DIR", "sccache"),
    ] {
        cmd.env(variable, scratch.join(directory));
    }
    // Desktop state must stay inside the scratch grant. An inherited
    // AGENT_DESKTOP_HOME outside that grant cannot be written under Landlock
    // or Seatbelt, and widening the sandbox to follow it would let a tool
    // write the operator's real home. The default `$HOME/.agent-desktop` would
    // also land in the redirected HOME, which is already under scratch; pinning
    // the variable makes that location explicit and ignores an outside override.
    let desktop_state = agent_desktop_state_dir(scratch);
    let _ = std::fs::create_dir_all(&desktop_state);
    cmd.env("AGENT_DESKTOP_HOME", &desktop_state);
    let maven = format!(
        "{} -Dmaven.repo.local={}",
        std::env::var("MAVEN_OPTS").unwrap_or_default(),
        scratch.join("maven").display()
    );
    cmd.env("MAVEN_OPTS", maven)
        .env("CARGO_BUILD_JOBS", "2")
        .env("RUST_TEST_THREADS", "2")
        .env("CMAKE_BUILD_PARALLEL_LEVEL", "2");
}

/// Desktop state directory for a sandboxed tool child. It is under `scratch`,
/// which is already a writable sandbox root, so Landlock and Seatbelt do not
/// need another grant.
pub fn agent_desktop_state_dir(scratch: &Path) -> PathBuf {
    scratch.join("agent-desktop")
}

/// Credential variables no child process of greppy inherits.
pub(crate) fn credential_variables() -> impl Iterator<Item = String> {
    CREDENTIAL_ENV_BLOCKLIST
        .iter()
        .map(|name| (*name).to_owned())
}

/// Strip credential / secret env vars from a tool `Command`.
fn scrub_credential_env(cmd: &mut Command) {
    for key in CREDENTIAL_ENV_BLOCKLIST {
        cmd.env_remove(key);
    }
}

impl ExecutionEnv for GreppyEnv {
    fn answer_received(&mut self) {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        self.answered_ms = now.ok().map(|time| time.as_millis());
        self.finished.store(false, Ordering::Relaxed);
    }

    fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Relaxed)
    }

    fn tool_definitions(&self) -> Vec<ToolDefinition> {
        vec![Self::greppy_tool_def()]
    }

    fn call_tool(&mut self, name: &str, arguments: &Value) -> ToolOutcome {
        match name {
            "greppy" if arguments.get("batch").is_some() => self.call_batch(arguments),
            "greppy" => self.call_greppy(arguments),
            other => ToolOutcome::unknown_tool(other),
        }
    }
}

/// Most commands one `batch` call may carry.
const BATCH_MAX: usize = 16;

/// Commands that change the worktree: a failed one stops the rest of a batch, so later
/// steps never run against a state the model did not intend.
fn is_edit_command(args: &[String]) -> bool {
    let first = args.iter().map(String::as_str).find(|a| *a != "greppy");
    matches!(
        first,
        Some(
            "replace"
                | "replace-text"
                | "replace-lines"
                | "replace-span"
                | "insert-lines"
                | "delete"
                | "delete-lines"
                | "write"
                | "patch"
                | "rename"
                | "undo"
        )
    )
}

impl GreppyEnv {
    /// Several greppy commands in one tool call, run in order: one model turn (and one
    /// reasoning phase) instead of one per command. Each result carries its own header; a
    /// failed edit stops the batch and names the commands that did not run.
    fn call_batch(&self, arguments: &Value) -> ToolOutcome {
        let Some(items) = arguments.get("batch").and_then(Value::as_array) else {
            return ToolOutcome::err("field batch must be an array of argv arrays");
        };
        if items.is_empty() {
            return ToolOutcome::err("batch is empty: pass at least one argv array");
        }
        if items.len() > BATCH_MAX {
            return ToolOutcome::err(format!(
                "batch carries {} commands; at most {BATCH_MAX} per call",
                items.len()
            ));
        }
        let mut commands = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            match parse_string_array(&json!({ "args": item }), "args") {
                Ok(args) => commands.push(args),
                Err(_) => {
                    return ToolOutcome::err(format!("batch[{i}] must be an array of strings"))
                }
            }
        }
        let total = commands.len();
        let mut content = String::new();
        let mut failed = 0usize;
        let mut image = None;
        for (i, args) in commands.iter().enumerate() {
            let outcome = self.call_greppy(&json!({ "args": args }));
            content.push_str(&format!(
                "## [{}/{total}] greppy {}\n",
                i + 1,
                args.join(" ")
            ));
            content.push_str(outcome.content.trim_end_matches('\n'));
            content.push_str("\n\n");
            if outcome.image_png_base64.is_some() {
                image = outcome.image_png_base64;
            }
            if outcome.is_error {
                failed += 1;
                if is_edit_command(args) && i + 1 < total {
                    content.push_str(&format!(
                        "batch stopped after the failed edit [{}/{total}]; commands {}..{total} did not run\n",
                        i + 1,
                        i + 2
                    ));
                    break;
                }
            }
        }
        let mut outcome = if failed == 0 {
            ToolOutcome::ok(content.trim_end().to_string())
        } else {
            ToolOutcome::err(content.trim_end().to_string())
        };
        outcome.image_png_base64 = image;
        outcome
    }
}

/// Guards checked before spawning the greppy tool. Returns an error message on
/// violation (caller must not spawn).
fn greppy_guard(args: &[String]) -> Option<String> {
    if args.is_empty() {
        return Some("greppy tool requires a non-empty args array".to_string());
    }
    let first = args[0].as_str();
    if first == "-p" || (first == "agent" && !agent_help_invocation(args)) {
        return Some(format!(
            "nested agent runs are not supported (first arg {first:?}) — you are \
             the agent; carry out the task directly with the other greppy commands"
        ));
    }
    // `bash-smart` is the sanctioned command-execution path under the single
    // greppy tool surface — deliberately allowed here.
    // Reject both `--root` and `--root=…` so the model cannot re-root the
    // execution environment via either spelling.
    if args
        .iter()
        .any(|a| a == "--root" || a.starts_with("--root="))
    {
        return Some(
            "greppy tool forbids --root (the execution environment owns the repository root)"
                .to_string(),
        );
    }
    None
}

/// Help-only `agent` shapes that may reach clap without enabling an agent
/// launch or an administrative operation.
pub fn agent_help_invocation(args: &[String]) -> bool {
    let help = |value: &str| matches!(value, "--help" | "-h");
    let command = |value: &str| !value.is_empty() && !value.starts_with('-');
    match args {
        [agent, flag] => agent == "agent" && help(flag),
        [agent, subcommand, flag] => agent == "agent" && command(subcommand) && help(flag),
        [agent, sessions, subcommand, flag] => {
            agent == "agent" && sessions == "sessions" && command(subcommand) && help(flag)
        }
        _ => false,
    }
}

fn parse_string_array(arguments: &Value, field: &str) -> Result<Vec<String>, String> {
    let obj = arguments
        .as_object()
        .ok_or_else(|| format!("tool arguments must be a JSON object (missing {field})"))?;
    let value = obj
        .get(field)
        .ok_or_else(|| format!("missing required field: {field}"))?;
    let arr = value
        .as_array()
        .ok_or_else(|| format!("field {field} must be an array of strings"))?;
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let s = item
            .as_str()
            .ok_or_else(|| format!("field {field}[{i}] must be a string"))?;
        out.push(s.to_string());
    }
    Ok(out)
}

struct Captured {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    success: bool,
    exit_code: Option<i32>,
    timed_out: bool,
    timeout: Option<Duration>,
}

/// Spawn `cmd`, optionally enforcing a wall-clock timeout via try_wait + kill.
/// Stdout and stderr are drained on background threads to avoid pipe-buffer
/// deadlocks.
///
/// On Unix the child is placed in its own process group so a timeout kill
/// reaps grandchildren too (e.g. `sh` + `sleep`); otherwise grandchildren keep
/// the pipes open and the drain threads block until they exit naturally.
#[cfg(test)]
fn run_capture(cmd: &mut Command, timeout: Option<Duration>) -> Result<Captured, String> {
    run_capture_held(cmd, timeout, None)
}

fn run_capture_held(
    cmd: &mut Command,
    timeout: Option<Duration>,
    attach_hold: Option<AttachHold>,
) -> Result<Captured, String> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // New session/process group so killpg can reap the whole tree.
        cmd.process_group(0);
    }

    let start = Instant::now();
    let mut executable_busy_attempts = 0;
    let mut child = loop {
        match cmd.spawn() {
            Ok(child) => break child,
            Err(error)
                if executable_busy(&error)
                    && executable_busy_attempts < EXECUTABLE_BUSY_RETRIES =>
            {
                executable_busy_attempts += 1;
                thread::sleep(EXECUTABLE_BUSY_RETRY_DELAY);
            }
            Err(error) => return Err(format!("failed to spawn greppy binary: {error}")),
        }
    };
    drop(attach_hold);

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "internal error: missing stdout pipe".to_string())?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "internal error: missing stderr pipe".to_string())?;

    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut pipe = stdout_pipe;
        let _ = pipe.read_to_end(&mut buf);
        buf
    });
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut pipe = stderr_pipe;
        let _ = pipe.read_to_end(&mut buf);
        buf
    });

    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if let Some(limit) = timeout {
                    if start.elapsed() >= limit {
                        timed_out = true;
                        kill_child_tree(&mut child);
                        break child
                            .wait()
                            .map_err(|e| format!("wait after kill failed: {e}"))?;
                    }
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(format!("wait for child failed: {e}")),
        }
    };

    let stdout = stdout_handle
        .join()
        .map_err(|_| "stdout drain thread panicked".to_string())?;
    let stderr = stderr_handle
        .join()
        .map_err(|_| "stderr drain thread panicked".to_string())?;

    Ok(Captured {
        stdout,
        stderr,
        success: status.success(),
        exit_code: status.code(),
        timed_out,
        timeout,
    })
}

const EXECUTABLE_BUSY_RETRIES: usize = 10;
const EXECUTABLE_BUSY_RETRY_DELAY: Duration = Duration::from_millis(10);

fn executable_busy(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::ExecutableFileBusy
}

/// Kill the spawned tool process and, on Unix, its process group so shell
/// grandchildren cannot keep stdio pipes open after a timeout.
pub(crate) fn kill_child_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // process_group(0) made the child the leader of a new group with pgid == pid.
        let pid = child.id() as i32;
        if pid > 0 {
            // SAFETY: killpg with the child's own group; best-effort on timeout.
            unsafe {
                libc_kill_pg(pid, 9 /* SIGKILL */);
            }
        }
    }
    let _ = child.kill();
}

/// Thin libc killpg wrapper so we do not take a libc crate dependency.
#[cfg(unix)]
unsafe fn libc_kill_pg(pgid: i32, sig: i32) -> i32 {
    // Declare only what we need; matches POSIX killpg(2).
    unsafe extern "C" {
        fn killpg(pgrp: i32, sig: i32) -> i32;
    }
    unsafe { killpg(pgid, sig) }
}

fn capability_bit(name: &str) -> u8 {
    match name {
        "web" => crate::prompt::CapabilitySet::WEB,
        "desktop" => crate::prompt::CapabilitySet::DESKTOP,
        _ => 0,
    }
}

fn capability_enable_name(args: &[String]) -> Option<&'static str> {
    let mut parts = args
        .iter()
        .map(String::as_str)
        .filter(|arg| *arg != "greppy");
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("capabilities"), Some("enable"), Some("web"), None) => Some("web"),
        (Some("capabilities"), Some("enable"), Some("desktop"), None) => Some("desktop"),
        _ => None,
    }
}

fn extract_desktop_png_base64(stdout: &str) -> Option<String> {
    let value: Value = serde_json::from_str(stdout).ok()?;
    if value.get("schema")?.as_str()? != "greppy.desktop.v1"
        || !value.get("ok")?.as_bool()?
        || value.get("command")?.as_str()? != "screenshot"
        || value.get("truncated").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let data = value.get("data")?;
    if data.get("format")?.as_str()? != "png"
        || data.get("width")?.as_u64()? == 0
        || data.get("height")?.as_u64()? == 0
    {
        return None;
    }
    data.get("png_base64")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn extract_png_base64(stdout: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(stdout).ok()?;
    let result = value.get("result").unwrap_or(&value);
    result
        .get("png_base64")
        .and_then(|value| value.as_str())
        .filter(|data| !data.is_empty())
        .map(str::to_owned)
}

fn finalize_outcome(
    captured: Captured,
    max_output_bytes: usize,
    semantic_query: bool,
) -> ToolOutcome {
    if captured.timed_out {
        let secs = captured.timeout.map(|d| d.as_secs()).unwrap_or_default();
        // Still surface any partial output so the model has context, then the
        // explicit timeout verdict.
        let mut body = merge_stdio(&captured.stdout, &captured.stderr);
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(&format!("timed out after {secs}s"));
        let body = truncate_output(body, max_output_bytes);
        return ToolOutcome::err(body);
    }

    let body = merge_stdio(&captured.stdout, &captured.stderr);
    // Only a semantic query's exit-1 preparation status is pending. Text
    // returned by read/rg/bash-smart, a successful query, or a genuine failure
    // must retain its actual outcome even if it contains this status phrase.
    if semantic_query
        && captured.exit_code == Some(1)
        && is_retryable_semantic_index_building(&body)
        && String::from_utf8_lossy(&captured.stdout)
            .lines()
            .all(|line| line.is_empty() || semantic_preparation_line(line))
        && semantic_preparation_stderr(&captured.stderr)
    {
        let mut msg = body;
        if !msg.is_empty() && !msg.ends_with('\n') {
            msg.push('\n');
        }
        msg.push_str(
            "Pending semantic result: keep this query pending and retry the same command \
             after the reported ETA. If ETA is measuring, obtain an estimate with index status \
             before retrying. Index preparation is reused by that retry.",
        );
        let msg = truncate_output(msg, max_output_bytes);
        return ToolOutcome::ok(msg);
    }

    let body = truncate_output(body, max_output_bytes);
    if captured.success {
        ToolOutcome::ok(body)
    } else {
        ToolOutcome::err(body)
    }
}

/// Stable prefix of the retryable semantic-index status line.
///
/// Must match the format string in `crates/cli/src/inference.rs`
/// (`embedding_progress_text`): numeric span progress or the exact pending
/// validation status, both with the same backend suffix.
#[cfg(test)]
const SEMANTIC_INDEX_BUILDING_PREFIX: &str = "semantic index building —";

/// Recognize a complete CLI status line, not a substring in source or hints.
fn is_retryable_semantic_index_building(body: &str) -> bool {
    body.lines().any(semantic_preparation_line)
}

fn semantic_preparation_line(line: &str) -> bool {
    fn number(text: &str) -> Option<u64> {
        (!text.is_empty() && text.bytes().all(|c| c.is_ascii_digit()))
            .then(|| text.parse().ok())
            .flatten()
    }
    let line = line.strip_prefix("semantic-search: ").unwrap_or(line);
    let Some(rest) = line.strip_prefix("semantic index building — ") else {
        return false;
    };
    let Some((status, backend)) = rest.rsplit_once(" (backend ") else {
        return false;
    };
    let Some(backend) = backend.strip_suffix(')') else {
        return false;
    };
    if backend.is_empty()
        || !backend
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return false;
    }
    if status == "validating spans, pending work and ETA measuring" {
        return true;
    }
    let Some((counts, eta)) = status.split_once(" spans, ETA ") else {
        return false;
    };
    let Some((completed, total)) = counts.split_once('/') else {
        return false;
    };
    let (Some(completed), Some(total)) = (number(completed), number(total)) else {
        return false;
    };
    if completed > total {
        return false;
    }
    if eta == "measuring" {
        return true;
    }
    let Some(eta) = eta.strip_prefix('~') else {
        return false;
    };
    match eta.split(' ').collect::<Vec<_>>().as_slice() {
        [seconds] if seconds.ends_with('s') => {
            number(&seconds[..seconds.len() - 1]).is_some_and(|s| s < 60)
        }
        [minutes] if minutes.ends_with('m') => {
            number(&minutes[..minutes.len() - 1]).is_some_and(|m| m > 0)
        }
        [minutes, seconds] if minutes.ends_with('m') && seconds.ends_with('s') => {
            number(&minutes[..minutes.len() - 1]).is_some_and(|m| m > 0)
                && number(&seconds[..seconds.len() - 1]).is_some_and(|s| s > 0 && s < 60)
        }
        _ => false,
    }
}

/// A pending status must never hide a separate fatal diagnostic.
fn semantic_preparation_stderr(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr).lines().all(|line| {
        line.is_empty()
            || semantic_preparation_line(line)
            || line == "greppy: search still running; no detailed progress is available"
            || line == "greppy: search still running; no detailed progress is available; inspect `greppy index status --json` for index ownership and publication state"
    })
}

/// Deterministic merge: stdout first, then stderr appended (with a separating
/// newline when both are non-empty and stdout does not already end with one).
fn merge_stdio(stdout: &[u8], stderr: &[u8]) -> String {
    let out = String::from_utf8_lossy(stdout);
    let err = String::from_utf8_lossy(stderr);
    if err.is_empty() {
        return out.into_owned();
    }
    if out.is_empty() {
        return err.into_owned();
    }
    let mut body = out.into_owned();
    if !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str(&err);
    body
}

fn truncate_output(body: String, max_output_bytes: usize) -> String {
    if max_output_bytes == 0 {
        return truncation_marker(0);
    }
    if body.len() <= max_output_bytes {
        return body;
    }
    // Cut on a char boundary at or before the cap.
    let mut end = max_output_bytes;
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = body[..end].to_string();
    out.push_str(&truncation_marker(max_output_bytes));
    out
}

fn truncation_marker(max_output_bytes: usize) -> String {
    if max_output_bytes > 0 && max_output_bytes.is_multiple_of(1024) {
        format!("\n[output truncated at {} KiB]", max_output_bytes / 1024)
    } else {
        format!("\n[output truncated at {max_output_bytes} bytes]")
    }
}

/// Cap for self-check diagnostic tool output (chars, not bytes).
const SELFCHECK_OUTPUT_CHARS: usize = 500;

/// Successful startup self-check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfCheckOk {
    /// True when `where-am-i` succeeded but its census line could not be
    /// parsed for a file count. Treated as a pass (never fail on formatting
    /// drift); callers should mention it on the success diagnostic line.
    pub unrecognized_census_shape: bool,
    /// True when the index is healthy and current but the repository has no
    /// indexable files. This is valid for web-only or new-file agent tasks.
    pub legitimate_empty_index: bool,
}

/// Failed startup self-check probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfCheckError {
    /// Human probe name (`where-am-i` or `bash-smart write probe`).
    pub probe: &'static str,
    /// Verbatim tool output (already truncated for display).
    pub output: String,
    /// Most likely operator-actionable cause.
    pub likely_cause: String,
}

impl SelfCheckError {
    /// One multi-line diagnostic suitable for stderr before aborting.
    pub fn diagnostic(&self) -> String {
        format!(
            "greppy -p: self-check failed on `{}`\n\
             output:\n{}\n\
             likely cause: {}",
            self.probe, self.output, self.likely_cause
        )
    }
}

/// Run the agent startup self-check through the production tool path.
///
/// Two probes, both via [`GreppyEnv::call_tool`] with the env's current
/// [`SandboxMode`] (never a raw `Command`):
/// 1. index-backed navigation: `greppy where-am-i` — must succeed. A zero-file
///    census is accepted only when `doctor --json` independently confirms a
///    healthy, current zero-file generation for this exact root. Unrecognized
///    census shape is a pass (formatting drift must not abort).
/// 2. write probe inside the worktree:
///    `bash-smart -- sh -c 'printf ok > .greppy-selfcheck && rm -f .greppy-selfcheck'`.
///
/// On any failure the caller must abort the run (exit 3) and never start the
/// model loop.
pub fn run_startup_self_check(env: &mut GreppyEnv) -> Result<SelfCheckOk, SelfCheckError> {
    // (a) index-backed navigation.
    let where_out = env.call_tool("greppy", &json!({"args": ["where-am-i"]}));
    if where_out.is_error {
        return Err(SelfCheckError {
            probe: "where-am-i",
            output: truncate_chars_for_diag(&where_out.content, SELFCHECK_OUTPUT_CHARS),
            likely_cause: likely_cause_tool_error("where-am-i", &where_out.content),
        });
    }
    let mut unrecognized_census_shape = false;
    let mut legitimate_empty_index = false;
    match parse_where_am_i_file_count(&where_out.content) {
        Some(0) => {
            let doctor_out = env.call_tool("greppy", &json!({"args": ["doctor", "--json"]}));
            let healthy_empty = !doctor_out.is_error
                && serde_json::from_str::<Value>(&doctor_out.content)
                    .ok()
                    .is_some_and(|doctor| {
                        doctor.get("healthy").and_then(Value::as_bool) == Some(true)
                            && doctor.get("project_present").and_then(Value::as_bool) == Some(true)
                            && doctor
                                .get("graph_generation")
                                .and_then(Value::as_u64)
                                .is_some()
                            && doctor.pointer("/stats/files").and_then(Value::as_u64) == Some(0)
                            && doctor
                                .get("root_path")
                                .and_then(Value::as_str)
                                .is_some_and(|root| same_physical_path(Path::new(root), env.root()))
                    });
            if !healthy_empty {
                return Err(SelfCheckError {
                    probe: "doctor --json after empty where-am-i",
                    output: truncate_chars_for_diag(&doctor_out.content, SELFCHECK_OUTPUT_CHARS),
                    likely_cause: "where-am-i reported 0 files, but doctor did not confirm a \
                         healthy current zero-file generation for this worktree — prewarm may \
                         have used an invalid seed, wrong root/store, or blocked data root"
                        .to_string(),
                });
            }
            legitimate_empty_index = true;
        }
        Some(_) => {}
        None => {
            unrecognized_census_shape = true;
        }
    }

    // (b) write probe inside the worktree.
    let write_out = env.call_tool(
        "greppy",
        &json!({
            "args": [
                "bash-smart",
                "--",
                "sh",
                "-c",
                "printf ok > .greppy-selfcheck && rm -f .greppy-selfcheck"
            ]
        }),
    );
    if write_out.is_error || write_out.content.starts_with("FAILED — exit ") {
        return Err(SelfCheckError {
            probe: "bash-smart write probe",
            output: truncate_chars_for_diag(&write_out.content, SELFCHECK_OUTPUT_CHARS),
            likely_cause: likely_cause_tool_error("bash-smart write probe", &write_out.content),
        });
    }

    Ok(SelfCheckOk {
        unrecognized_census_shape,
        legitimate_empty_index,
    })
}

fn same_physical_path(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

/// Parse the hub census file count from `where-am-i` text output.
///
/// Looks for a line mentioning both `files` and `definitions` and extracts
/// the integer immediately before ` files` (commas allowed). Returns
/// `None` when no such shape is recognized — callers treat that as a pass.
pub fn parse_where_am_i_file_count(output: &str) -> Option<u64> {
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Census root lines always mention both words today; require both so
        // inventory lines like "2 files · 30 defs" cannot false-match.
        let lower = line.to_ascii_lowercase();
        if !lower.contains("files") || !lower.contains("definitions") {
            continue;
        }
        if let Some(count) = extract_count_before_files(line) {
            return Some(count);
        }
        // Line has the words but no parseable count — formatting drift.
        return None;
    }
    None
}

/// Extract the integer immediately before the first ` files` token.
fn extract_count_before_files(line: &str) -> Option<u64> {
    // Case-insensitive locate of " files".
    let lower = line.to_ascii_lowercase();
    let idx = lower.find(" files")?;
    let before = &line[..idx];
    // Take the trailing run of digits and thousand-separator commas.
    let token: String = before
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit() || *c == ',')
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if token.is_empty() {
        return None;
    }
    let digits: String = token.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}

fn likely_cause_tool_error(probe: &str, output: &str) -> String {
    if looks_like_permission_failure(output) {
        return "a write the agent needs is outside the sandbox roots — re-run with \
                --no-sandbox to confirm, and report the path"
            .to_string();
    }
    if probe == "where-am-i" {
        "index-backed navigation failed through the sandboxed tool path — check greppy \
         data root permissions and that prewarm succeeded"
            .to_string()
    } else {
        "worktree write probe failed through the sandboxed tool path — re-run with \
         --no-sandbox to confirm, and report the path"
            .to_string()
    }
}

fn looks_like_permission_failure(output: &str) -> bool {
    if output.contains("Operation not permitted")
        || output.contains("EACCES")
        || output.contains("EPERM")
    {
        return true;
    }
    let lower = output.to_ascii_lowercase();
    lower.contains("permission denied") || lower.contains("write-confined")
}

fn truncate_chars_for_diag(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    static STUB_SEQ: AtomicU64 = AtomicU64::new(0);

    /// Write an executable `#!/bin/sh` stub into temp_dir; returns its path.
    fn write_stub(body: &str) -> PathBuf {
        let seq = STUB_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "greppy-env-stub-{}-{}-{}",
            std::process::id(),
            seq,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let temporary = path.with_extension("publishing");
        let script = format!("#!/bin/sh\n{body}\n");
        let mut file = fs::File::create(&temporary).expect("create temporary stub");
        std::io::Write::write_all(&mut file, script.as_bytes()).expect("write temporary stub");
        file.sync_all().expect("sync temporary stub");
        drop(file);
        let mut perms = fs::metadata(&temporary).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&temporary, perms).expect("chmod");
        fs::rename(&temporary, &path).expect("publish stub atomically");
        path
    }

    fn temp_root() -> PathBuf {
        let seq = STUB_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("greppy-env-root-{}-{}", std::process::id(), seq));
        fs::create_dir_all(&path).expect("mkdir root");
        path
    }

    fn env_with_stub(stub_body: &str) -> (GreppyEnv, PathBuf, PathBuf) {
        let bin = write_stub(stub_body);
        let root = temp_root();
        let env = GreppyEnv::with_binary(bin.clone(), root.clone()).expect("env");
        (env, bin, root)
    }

    #[test]
    fn tool_definitions_exactly_one_named_greppy() {
        let (env, _, _) = env_with_stub("exit 0");
        let defs = env.tool_definitions();
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].name, "greppy");

        let greppy_schema = &defs[0].input_schema;
        assert_eq!(greppy_schema["type"], "object");
        assert!(greppy_schema["properties"].get("args").is_some());
        assert!(greppy_schema["properties"].get("batch").is_some());
        assert!(
            defs[0].description.contains("bash-smart"),
            "description must teach bash-smart: {}",
            defs[0].description
        );
        assert!(
            defs[0].description.contains("web"),
            "description must teach web read: {}",
            defs[0].description
        );
        assert!(
            defs[0]
                .description
                .contains("[\"web\", \"read\", \"https://example.com\"]"),
            "description={}",
            defs[0].description
        );
    }

    /// The browser keeps a page whose references the model has yet to see, so
    /// all commands of one answer have to name the same moment.
    #[test]
    fn the_calls_of_one_answer_say_when_it_came() {
        let (mut env, _, _) = env_with_stub("echo \"asked ${GREPPY_ASKED_MS:-never}\"");
        let mut asked = || env.call_tool("greppy", &json!({"args": ["stats"]})).content;
        assert_eq!(asked(), "asked never\n");
        env.answer_received();
        let mut asked = || env.call_tool("greppy", &json!({"args": ["stats"]})).content;
        let first = asked();
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(asked(), first);
        env.answer_received();
        let next = env.call_tool("greppy", &json!({"args": ["stats"]})).content;
        assert!(next > first, "{next} after {first}");
    }

    #[test]
    fn greppy_argv_passthrough_and_capture() {
        // Stub prints argv one-per-line (skip $0).
        let (mut env, _, _) = env_with_stub(
            r#"
for a in "$@"; do
  printf '%s\n' "$a"
done
"#,
        );
        let out = env.call_tool(
            "greppy",
            &json!({"args": ["who-calls", "my_func", "--code"]}),
        );
        assert!(!out.is_error, "content={}", out.content);
        assert_eq!(out.content, "who-calls\nmy_func\n--code\n");
    }

    #[test]
    fn desktop_screenshot_attaches_envelope_image_without_logging_pixels() {
        for explicit_json in [false, true] {
            let (mut env, _, _) = env_with_stub(
                r#"
case " $* " in *" --json "*) ;; *) exit 2 ;; esac
printf '%s\n' '{"schema":"greppy.desktop.v1","ok":true,"command":"screenshot","truncated":false,"data":{"format":"png","width":1,"height":1,"png_base64":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=="}}'
printf 'capture diagnostic\n' >&2
"#,
            );
            // A screenshot exceeds the normal text budget; extraction precedes folding.
            env.max_output_bytes = 64;
            let mut args = vec!["desktop", "screenshot", "--app", "Greppy Desktop Fixture"];
            if explicit_json {
                args.push("--json");
            }
            let out = env.call_tool("greppy", &json!({"args": args}));
            assert!(!out.is_error, "{}", out.content);
            assert_eq!(out.image_png_base64.as_deref(), Some("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=="));
            assert!(!out.content.contains("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=="));
            assert!(out.content.contains("attached as image"));
        }
    }

    #[test]
    fn desktop_screenshot_failure_never_becomes_an_image_success() {
        for (body, exit) in [
            (
                r#"{"schema":"greppy.desktop.v1","ok":false,"command":"screenshot","data":{"format":"png","width":1,"height":1,"png_base64":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=="},"error":{"code":"permission_denied"}}"#,
                40,
            ),
            (
                r#"{"schema":"greppy.desktop.v1","ok":true,"command":"screenshot","data":{"format":"png","width":1,"height":1,"png_base64":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=="}}"#,
                1,
            ),
            (
                r#"{"schema":"greppy.desktop.v1","ok":true,"command":"screenshot","data":{"format":"png","width":1,"height":1}}"#,
                0,
            ),
            (
                r#"{"schema":"greppy.desktop.v1","ok":false,"command":"screenshot","error":{"code":"permission_denied"}}"#,
                0,
            ),
            (
                r#"{"schema":"greppy.desktop.v1","ok":true,"command":"screenshot","truncated":true,"data":{"format":"png","width":1,"height":1,"png_base64":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=="}}"#,
                0,
            ),
        ] {
            let (mut env, _, _) = env_with_stub(&format!("printf '%s\\n' '{body}'\nexit {exit}"));
            let out = env.call_tool("greppy", &json!({"args": ["desktop", "screenshot"]}));
            assert!(out.is_error, "{exit}: {}", out.content);
            assert!(out.image_png_base64.is_none());
            assert!(!out.content.contains("attached as image"));
            let logged = crate::prompt::omit_untrusted_desktop_for_log(&out.content);
            assert!(!logged.contains("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=="));
            if body.contains("permission_denied") {
                assert!(out.content.contains("permission_denied"));
            }
        }
    }

    #[test]
    fn desktop_screenshot_reaches_next_model_request_in_both_modes() {
        use crate::{
            run_agent_loop, AgentConfig, BuiltinPromptMode, ClientError, ContentPart, Message,
            ModelRequest, ModelStream, Role, StopReason, StreamEvent, TurnResult, Usage,
        };
        struct InspectImage(bool);
        impl ModelStream for InspectImage {
            fn stream_turn(
                &mut self,
                request: &ModelRequest,
                _: &mut dyn FnMut(StreamEvent),
            ) -> Result<TurnResult, ClientError> {
                let content = if !self.0 {
                    self.0 = true;
                    vec![ContentPart::ToolCall {
                        id: "capture".into(),
                        name: "greppy".into(),
                        arguments: json!({"args": ["desktop", "screenshot"]}),
                    }]
                } else {
                    assert!(request.messages.iter().flat_map(|m| &m.content).any(|part| {
                        matches!(part, ContentPart::Image { media_type, data }
                            if media_type == "image/png" && data == "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==")
                    }), "the model's next request lost the desktop image");
                    vec![ContentPart::Text {
                        text: "image received".into(),
                    }]
                };
                let stop_reason = if matches!(content[0], ContentPart::ToolCall { .. }) {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                };
                Ok(TurnResult {
                    message: Message {
                        role: Role::Assistant,
                        content,
                    },
                    stop_reason,
                    usage: Usage::default(),
                })
            }
        }
        for mode in [BuiltinPromptMode::OneShot, BuiltinPromptMode::Interactive] {
            let (mut env, _, _) = env_with_stub(
                r#"
printf '%s\n' '{"schema":"greppy.desktop.v1","ok":true,"command":"screenshot","data":{"format":"png","width":1,"height":1,"png_base64":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=="}}'
"#,
            );
            let config = AgentConfig::default()
                .with_model("scripted-contract")
                .with_system(crate::system_prompt_for_mode(mode));
            let result = run_agent_loop(
                &mut InspectImage(false),
                &mut env,
                &config,
                "capture",
                &mut |_| {},
            )
            .unwrap();
            assert_eq!(result.stop, crate::LoopStop::EndTurn);
        }
    }

    #[test]
    fn a_manual_in_the_instructions_is_not_sent_again() {
        let (env, _, _) = env_with_stub("echo MANUAL\n");
        let enable = json!({"args": ["capabilities", "enable", "web"]});
        let mut plain = env;
        assert!(plain
            .call_tool("greppy", &enable)
            .content
            .contains("MANUAL"));
        let mut prompted = plain.with_capabilities(crate::prompt::CapabilitySet::from_bits(1));
        let reply = prompted.call_tool("greppy", &enable);
        assert!(!reply.is_error);
        assert!(!reply.content.contains("MANUAL"), "{}", reply.content);
        assert!(reply.content.contains("already enabled"));
    }

    #[test]
    fn enabling_desktop_unlocks_the_session_without_fencing_the_enable_reply() {
        let (mut env, _, _) = env_with_stub(
            r#"
printf 'cap=%s\n' "${GREPPY_CAPABILITY_DESKTOP:-unset}"
printf '%s\n' "$1"
"#,
        );
        let before = env.call_tool("greppy", &json!({"args": ["desktop", "status"]}));
        assert!(before.content.contains("cap=unset"), "{}", before.content);
        assert!(before.content.contains("UNTRUSTED_DESKTOP_CONTENT"));
        let enable = env.call_tool(
            "greppy",
            &json!({"args": ["capabilities", "enable", "desktop"]}),
        );
        assert!(!enable.is_error, "{}", enable.content);
        assert!(
            !enable.content.contains("UNTRUSTED_DESKTOP_CONTENT"),
            "enable returns greppy instructions, not fenced desktop content: {}",
            enable.content
        );
        assert!(env.capabilities().desktop);
        let again = env.call_tool(
            "greppy",
            &json!({"args": ["capabilities", "enable", "desktop"]}),
        );
        assert!(!again.is_error, "{}", again.content);
        assert!(env.capabilities().desktop);
        let after = env.call_tool("greppy", &json!({"args": ["desktop", "status"]}));
        assert!(after.content.contains("cap=1"), "{}", after.content);
        let logged = crate::prompt::omit_untrusted_desktop_for_log(&after.content);
        assert!(!logged.contains("cap=1"));
        assert!(logged.contains("omitted from log"));
    }

    #[test]
    fn sandboxed_desktop_state_stays_under_the_scratch_grant() {
        let scratch = std::path::Path::new("/tmp/greppy-agent-scratch");
        let state = agent_desktop_state_dir(scratch);
        assert!(state.starts_with(scratch));
        assert_eq!(state.file_name().unwrap(), "agent-desktop");
    }

    #[test]
    fn exit_code_nonzero_maps_to_is_error_preserving_output() {
        let (mut env, _, _) = env_with_stub(
            r#"
printf 'compiler error: boom\n'
exit 2
"#,
        );
        let out = env.call_tool("greppy", &json!({"args": ["build"]}));
        assert!(out.is_error);
        assert!(
            out.content.contains("compiler error: boom"),
            "content={}",
            out.content
        );
    }

    #[test]
    fn guard_empty_argv_does_not_invoke_stub() {
        let sentinel =
            std::env::temp_dir().join(format!("greppy-env-sentinel-empty-{}", std::process::id()));
        let _ = fs::remove_file(&sentinel);
        let stub = format!("touch '{}'\nexit 0\n", sentinel.display());
        let (mut env, _, _) = env_with_stub(&stub);
        let out = env.call_tool("greppy", &json!({"args": []}));
        assert!(out.is_error);
        assert!(out.content.contains("non-empty"), "content={}", out.content);
        assert!(
            !sentinel.exists(),
            "stub must not have been invoked for empty argv"
        );
    }

    #[test]
    fn guard_first_arg_dash_p_does_not_invoke_stub() {
        let sentinel =
            std::env::temp_dir().join(format!("greppy-env-sentinel-dashp-{}", std::process::id()));
        let _ = fs::remove_file(&sentinel);
        let stub = format!("touch '{}'\nexit 0\n", sentinel.display());
        let (mut env, _, _) = env_with_stub(&stub);
        let out = env.call_tool("greppy", &json!({"args": ["-p", "hi"]}));
        assert!(out.is_error);
        assert!(
            out.content.contains("recursive") || out.content.contains("-p"),
            "content={}",
            out.content
        );
        assert!(!sentinel.exists());
    }

    #[test]
    fn guard_first_arg_agent_does_not_invoke_stub() {
        let sentinel =
            std::env::temp_dir().join(format!("greppy-env-sentinel-agent-{}", std::process::id()));
        let _ = fs::remove_file(&sentinel);
        let stub = format!("touch '{}'\nexit 0\n", sentinel.display());
        let (mut env, _, _) = env_with_stub(&stub);
        let out = env.call_tool("greppy", &json!({"args": ["agent", "run"]}));
        assert!(out.is_error);
        assert!(out.content.contains("agent"), "content={}", out.content);
        assert!(!sentinel.exists());
    }

    #[test]
    fn guard_allows_only_bounded_agent_help_shapes() {
        for args in [
            vec!["agent", "--help"],
            vec!["agent", "list", "--help"],
            vec!["agent", "sessions", "--help"],
            vec!["agent", "sessions", "list", "--help"],
        ] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert_eq!(greppy_guard(&args), None, "args={args:?}");
        }

        for args in [
            vec!["agent"],
            vec!["agent", "sessions", "list"],
            vec!["agent", "apply", "refs/greppy/agent/example"],
            vec!["agent", "apply", "refs/greppy/agent/example", "--help"],
            vec!["agent", "--", "--help"],
            vec!["agent", "", "--help"],
            vec!["agent", "-invalid", "--help"],
            vec!["agent", "sessions", "--", "--help"],
            vec!["agent", "sessions", "", "--help"],
            vec!["agent", "sessions", "-invalid", "--help"],
            vec!["agent", "--help", "trailing"],
            vec!["-p", "--help"],
        ] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(greppy_guard(&args).is_some(), "args={args:?}");
        }
    }

    #[test]
    fn leading_greppy_is_stripped_and_guard_still_applies() {
        let (mut env, _, _) = env_with_stub(r#"printf '%s\n' "$1"; exit 0"#);
        let out = env.call_tool("greppy", &json!({"args": ["greppy", "rg", "pattern"]}));
        assert!(!out.is_error);
        assert_eq!(out.content.trim(), "rg");
        let out = env.call_tool("greppy", &json!({"args": ["greppy", "agent", "run"]}));
        assert!(out.is_error);
    }

    #[test]
    fn guard_root_anywhere_does_not_invoke_stub() {
        let sentinel =
            std::env::temp_dir().join(format!("greppy-env-sentinel-root-{}", std::process::id()));
        let _ = fs::remove_file(&sentinel);
        let stub = format!("touch '{}'\nexit 0\n", sentinel.display());
        let (mut env, _, _) = env_with_stub(&stub);
        let out = env.call_tool(
            "greppy",
            &json!({"args": ["who-calls", "foo", "--root", "/tmp"]}),
        );
        assert!(out.is_error);
        assert!(out.content.contains("--root"), "content={}", out.content);
        assert!(!sentinel.exists());
    }

    #[test]
    fn guard_root_equals_form_does_not_invoke_stub() {
        let sentinel = std::env::temp_dir().join(format!(
            "greppy-env-sentinel-root-eq-{}",
            std::process::id()
        ));
        let _ = fs::remove_file(&sentinel);
        let stub = format!("touch '{}'\nexit 0\n", sentinel.display());
        let (mut env, _, _) = env_with_stub(&stub);
        let out = env.call_tool(
            "greppy",
            &json!({"args": ["who-calls", "foo", "--root=/tmp"]}),
        );
        assert!(out.is_error);
        assert!(out.content.contains("--root"), "content={}", out.content);
        assert!(!sentinel.exists());
    }

    #[test]
    fn bash_smart_argv_is_allowed_and_spawns() {
        let sentinel = std::env::temp_dir().join(format!(
            "greppy-env-sentinel-bash-smart-{}",
            std::process::id()
        ));
        let _ = fs::remove_file(&sentinel);
        let stub = format!("touch '{}'\nexit 0\n", sentinel.display());
        let (mut env, _, _) = env_with_stub(&stub);
        let out = env.call_tool(
            "greppy",
            &json!({"args": ["bash-smart", "--", "cargo", "test"]}),
        );
        assert!(!out.is_error, "content={}", out.content);
        assert!(
            sentinel.exists(),
            "bash-smart is the sanctioned path and must spawn the stub"
        );
        let _ = fs::remove_file(&sentinel);
    }

    #[test]
    fn bash_smart_uses_bash_timeout_budget() {
        // sleep 5 under a 1s bash budget → timeout; greppy budget stays long.
        let (env, _, _) = env_with_stub("sleep 5\nexit 0\n");
        let mut env = env
            .with_bash_timeout(Duration::from_secs(1))
            .with_greppy_timeout(Duration::from_secs(30));
        let start = Instant::now();
        let out = env.call_tool(
            "greppy",
            &json!({"args": ["bash-smart", "--", "sleep", "5"]}),
        );
        let elapsed = start.elapsed();
        assert!(out.is_error, "content={}", out.content);
        assert!(
            out.content.contains("timed out after 1s"),
            "content={}",
            out.content
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "elapsed too long: {elapsed:?}"
        );
    }

    #[test]
    fn plain_greppy_uses_greppy_timeout_budget() {
        let (env, _, _) = env_with_stub("sleep 5\nexit 0\n");
        let mut env = env
            .with_greppy_timeout(Duration::from_secs(1))
            .with_bash_timeout(Duration::from_secs(30));
        let start = Instant::now();
        let out = env.call_tool("greppy", &json!({"args": ["hang"]}));
        let elapsed = start.elapsed();
        assert!(out.is_error, "content={}", out.content);
        assert!(
            out.content.contains("timed out after 1s"),
            "content={}",
            out.content
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "elapsed too long: {elapsed:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn executable_busy_spawn_retries_until_atomic_publisher_releases_writer() {
        let bin = write_stub("exit 0");
        let writer = fs::OpenOptions::new()
            .write(true)
            .open(&bin)
            .expect("hold executable open for writing");
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(35));
            drop(writer);
        });
        let mut command = Command::new(&bin);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());

        let captured = run_capture(&mut command, Some(Duration::from_secs(1)))
            .expect("ETXTBSY must be retried after the writer closes");

        releaser.join().expect("writer releaser");
        assert!(captured.success);
        assert!(!captured.timed_out);
    }

    #[test]
    fn retryable_semantic_index_building_is_non_error() {
        // Stub prints the exact greppy status line (emitting site:
        // crates/cli/src/inference.rs::embedding_progress_text) and exits 1.
        let exact = "semantic index building — 3/12 spans, ETA ~9s (backend cuda)\n";
        assert!(
            exact.starts_with(SEMANTIC_INDEX_BUILDING_PREFIX),
            "fixture must use the stable CLI prefix"
        );
        let stub = format!("printf '%s' '{exact}'\nexit 1\n");
        let (mut env, _, _) = env_with_stub(&stub);
        let out = env.call_tool("greppy", &json!({"args": ["search", "retry flow"]}));
        assert!(
            !out.is_error,
            "retryable building status must be non-error; content={}",
            out.content
        );
        assert!(
            out.content.contains(SEMANTIC_INDEX_BUILDING_PREFIX),
            "content={}",
            out.content
        );
        assert!(out.content.contains("Pending semantic result:"));
        assert!(out.content.contains("reported ETA"));
        assert!(!out.content.contains("search-symbol"));
        assert!(!out.content.contains("search-pattern"));
        assert!(
            out.content.to_ascii_lowercase().contains("retry"),
            "must tell the model to retry; content={}",
            out.content
        );
    }

    #[test]
    fn missing_progress_recovery_hint_is_nonfatal_but_other_diagnostics_are_not_hidden() {
        let progress = "greppy: search still running; no detailed progress is available; inspect `greppy index status --json` for index ownership and publication state";
        assert!(semantic_preparation_stderr(progress.as_bytes()));
        assert!(!semantic_preparation_stderr(
            format!("{progress}\nfailed to open index").as_bytes()
        ));
        assert!(!semantic_preparation_stderr(
            format!("{progress} failed").as_bytes()
        ));
    }

    #[test]
    fn semantic_preparation_status_grammar_and_diagnostics() {
        for line in [
            "semantic index building — validating spans, pending work and ETA measuring (backend cuda)",
            "semantic-search: semantic index building — validating spans, pending work and ETA measuring (backend metal)",
            "semantic index building — 0/12 spans, ETA measuring (backend metal)",
            "semantic index building — 3/12 spans, ETA ~9s (backend cuda)",
            "semantic-search: semantic index building — 3/12 spans, ETA ~2m (backend metal)",
            "semantic index building — 3/12 spans, ETA ~86m 23s (backend cuda-q4k)",
        ] {
            assert!(semantic_preparation_line(line), "{line}");
            for stderr in [false, true] {
                let redirect = if stderr { " >&2" } else { "" };
                let (mut env, _, _) =
                    env_with_stub(&format!("printf '%s\n' '{line}'{redirect}\nexit 1"));
                let out = env.call_tool("greppy", &json!({"args": ["search", "target"]}));
                assert!(!out.is_error && out.content.contains("Pending semantic result:"));
            }
        }
        for line in [
            "semantic index building —",
            "source says semantic index building — validating spans, pending work and ETA measuring (backend cuda)",
            "semantic index building — validating spans, pending work and ETA measuring (backend cuda) failed",
            "semantic index building — validating spans, pending work and ETA measuring (backend cuda failed)",
            "semantic index building — validating spans, pending work and ETA measuring (backend )",
            "semantic index building — validating spans, pending work and ETA ~1s (backend cuda)",
            "semantic index building — failed to open index",
            "semantic index building — 3/no spans, ETA ~9s (backend cuda)",
            "semantic index building — 3/12 spans, ETA ~9s (backend cuda) failed",
            "semantic index building — 3/12 spans, ETA ~9s (backend cuda failed)",
            "semantic index building — 3/12 spans, ETA ~2m 90s (backend cuda)",
        ] {
            assert!(!semantic_preparation_line(line), "{line}");
            for stderr in [false, true] {
                let redirect = if stderr { " >&2" } else { "" };
                let (mut env, _, _) =
                    env_with_stub(&format!("printf '%s\n' '{line}'{redirect}\nexit 1"));
                let out = env.call_tool("greppy", &json!({"args": ["search", "target"]}));
                assert!(out.is_error && !out.content.contains("Pending semantic result:"));
            }
        }
    }

    #[test]
    fn semantic_status_text_preserves_success_and_other_tool_failures() {
        let exact = "semantic index building — 3/12 spans, ETA ~9s (backend metal)";
        for (command, exit, expected_error) in [
            ("read-file", 1, true),
            ("bash-smart", 1, true),
            ("search", 0, false),
            ("search", 13, true),
        ] {
            let stub = format!("printf '%s\n' '{exact}'\nexit {exit}\n");
            let (mut env, _, _) = env_with_stub(&stub);
            let out = env.call_tool("greppy", &json!({"args": [command, "target"]}));
            assert_eq!(out.is_error, expected_error, "{command}: {}", out.content);
            assert!(!out.content.contains("Pending semantic result:"));
        }
    }

    #[test]
    fn semantic_status_cannot_hide_a_fatal_diagnostic_or_source_substring() {
        for stub in [
            "printf 'semantic index building — 3/12 spans, ETA ~9s (backend metal)\n'; printf 'greppy: failed to open index\n' >&2; exit 1",
            "printf 'source says semantic index building — 3/12 spans\n'; exit 1",
            "printf 'semantic index building — 3/12 spans, ETA ~9s (backend metal)\nfailed to open index\n'; exit 1",
        ] {
            let (mut env, _, _) = env_with_stub(stub);
            let out = env.call_tool("greppy", &json!({"args": ["search", "target"]}));
            assert!(out.is_error, "{}", out.content);
            assert!(!out.content.contains("Pending semantic result:"));
        }
    }

    #[test]
    fn validation_status_preserves_failures_and_nonsemantic_commands() {
        let line = "semantic index building — validating spans, pending work and ETA measuring (backend cuda)";
        for stub in [
            format!(
                "printf '%s\\n' '{line}'; printf 'greppy: failed to open index\\n' >&2; exit 1"
            ),
            format!("printf '%s\\nfailed to open index\\n' '{line}'; exit 1"),
            format!("printf '%s\\n' 'source says {line}'; exit 1"),
        ] {
            let (mut env, _, _) = env_with_stub(&stub);
            let out = env.call_tool("greppy", &json!({"args": ["search", "target"]}));
            assert!(out.is_error, "{}", out.content);
            assert!(!out.content.contains("Pending semantic result:"));
        }
        for (command, exit, expected_error) in [
            ("read-file", 1, true),
            ("bash-smart", 1, true),
            ("search", 0, false),
            ("search", 13, true),
        ] {
            let stub = format!("printf '%s\\n' '{line}'\nexit {exit}\n");
            let (mut env, _, _) = env_with_stub(&stub);
            let out = env.call_tool("greppy", &json!({"args": [command, "target"]}));
            assert_eq!(out.is_error, expected_error, "{command}: {}", out.content);
            assert!(!out.content.contains("Pending semantic result:"));
        }
    }

    #[test]
    fn errno_text_does_not_invent_sandbox_policy() {
        for errno in ["Operation not permitted", "EACCES", "EPERM"] {
            let (mut env, _, _) = env_with_stub(&format!("printf '%s\\n' '{errno}' >&2\nexit 1"));
            let out = env.call_tool("greppy", &json!({"args": ["read-file", "fixture"]}));
            assert!(out.is_error);
            assert!(out.content.contains(errno));
            assert!(!out.content.contains("write-confined"));
        }
    }

    #[test]
    fn unconfined_child_keeps_user_home_and_caches() {
        let (mut env, _, _) = env_with_stub(
            r#"
printf '%s\n' "${HOME:-unset}" "${GOMODCACHE:-unset}" "${CARGO_HOME:-unset}" "${PIP_CACHE_DIR:-unset}"
"#,
        );
        let out = env.call_tool(
            "greppy",
            &json!({"args": ["bash-smart", "--", "cache-probe"]}),
        );
        assert!(!out.is_error, "{}", out.content);
        for line in out.content.lines() {
            assert!(!Path::new(line).starts_with(&env.run_scratch), "{line}");
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| "unset".into());
        assert_eq!(out.content.lines().next(), Some(home.as_str()));
    }

    #[test]
    fn batch_runs_every_command_in_order_with_headers() {
        let (mut env, _, _) = env_with_stub(r#"printf 'out:%s\n' "$*""#);
        let out = env.call_tool(
            "greppy",
            &json!({"batch": [["search", "brace nesting"], ["read", "a::b", "c::d"]]}),
        );
        assert!(!out.is_error, "{}", out.content);
        let first = out
            .content
            .find("## [1/2] greppy search brace nesting\nout:search brace nesting");
        let second = out
            .content
            .find("## [2/2] greppy read a::b c::d\nout:read a::b c::d");
        assert!(first.is_some() && second.is_some(), "{}", out.content);
        assert!(first < second);
    }

    #[test]
    fn batch_stops_after_a_failed_edit_but_not_after_a_failed_read() {
        let (mut env, _, _) = env_with_stub(
            r#"case "$1" in replace-text) echo "no match" >&2; exit 3;; read) echo "no symbol" >&2; exit 64;; esac
printf 'ran:%s\n' "$1""#,
        );
        let out = env.call_tool(
            "greppy",
            &json!({"batch": [["read", "x"], ["where-am-i"], ["replace-text", "f", "a", "b"], ["bash-smart", "--", "true"]]}),
        );
        assert!(out.is_error);
        assert!(out.content.contains("ran:where-am-i"), "{}", out.content);
        assert!(
            out.content.contains("commands 4..4 did not run"),
            "{}",
            out.content
        );
        assert!(!out.content.contains("ran:bash-smart"), "{}", out.content);
    }

    #[test]
    fn batch_rejects_bad_shapes_and_keeps_guards() {
        let (mut env, _, _) = env_with_stub("printf ok");
        for bad in [
            json!({"batch": []}),
            json!({"batch": "read x"}),
            json!({"batch": [["read"], [1]]}),
        ] {
            assert!(env.call_tool("greppy", &bad).is_error, "{bad}");
        }
        let too_many: Vec<_> = (0..17).map(|_| json!(["where-am-i"])).collect();
        assert!(
            env.call_tool("greppy", &json!({"batch": too_many}))
                .is_error
        );
        let nested = env.call_tool("greppy", &json!({"batch": [["-p", "hi"]]}));
        assert!(
            nested.is_error
                && nested
                    .content
                    .contains("nested agent runs are not supported")
        );
    }

    #[test]
    fn confined_child_home_and_cache_paths_are_inside_run_scratch() {
        // The sandboxed path (`SandboxMode::Enforce`) redirects every writable cache into scratch.
        let scratch = temp_root();
        let mut cmd = Command::new("true");
        prepare_tool_cache_env(&mut cmd, &scratch);
        let envs: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), PathBuf::from(v?))))
            .collect();
        for key in [
            "HOME",
            "TMPDIR",
            "npm_config_cache",
            "PIP_CACHE_DIR",
            "UV_CACHE_DIR",
            "GOCACHE",
            "GOMODCACHE",
            "GRADLE_USER_HOME",
            "CARGO_HOME",
            "CARGO_TARGET_DIR",
        ] {
            assert!(envs[key].starts_with(&scratch), "{key}: {:?}", envs[key]);
        }
        // Execute a tiny real child using these exact environment assignments,
        // rather than proving only the shape of Command::get_envs(). No Cargo,
        // dependency access or model is involved. The CLI regression separately
        // proves the parent grants only this run's scratch, not operator caches.
        #[cfg(unix)]
        {
            let mut child = Command::new("/bin/sh");
            child.arg("-c").arg(
                r#"mkdir -p "$CARGO_HOME/registry" "$CARGO_TARGET_DIR" &&
                   printf cache > "$CARGO_HOME/registry/probe" &&
                   printf build > "$CARGO_TARGET_DIR/probe""#,
            );
            prepare_tool_cache_env(&mut child, &scratch);
            let output = child.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                std::fs::read(envs["CARGO_HOME"].join("registry/probe")).unwrap(),
                b"cache"
            );
            assert_eq!(
                std::fs::read(envs["CARGO_TARGET_DIR"].join("probe")).unwrap(),
                b"build"
            );
        }
        std::fs::remove_dir_all(&scratch).unwrap();
    }

    #[test]
    fn deadline_applies_to_verified_edit() {
        let (env, _, _) = env_with_stub("sleep 5");
        let mut env = env
            .with_deadline(Some(Instant::now() + Duration::from_millis(100)))
            .with_deadline_grace(Duration::ZERO);
        let out = env.call_tool("greppy", &json!({"args": ["patch", "--verify", "diff"]}));
        assert!(out.is_error);
        assert!(out.content.contains("timed out"));
    }

    #[test]
    fn tool_issued_after_the_deadline_runs_within_the_grace() {
        let (env, _, _) = env_with_stub("printf 'edited\\n'");
        let mut env = env.with_deadline(Some(Instant::now()));
        std::thread::sleep(Duration::from_millis(20));
        let out = env.call_tool(
            "greppy",
            &json!({"args": ["replace-text", "a.rs", "x", "y"]}),
        );
        assert!(!out.is_error, "content={}", out.content);
        assert!(out.content.contains("edited"));
    }

    #[test]
    fn ordinary_nonzero_exit_is_not_sandbox_clarified() {
        let (mut env, _, _) = env_with_stub(
            r#"
printf 'error: no such subcommand\n' >&2
exit 2
"#,
        );
        let out = env.call_tool("greppy", &json!({"args": ["nope"]}));
        assert!(out.is_error);
        assert!(
            !out.content.contains("write-confined"),
            "unrelated failures must not get the sandbox rule; content={}",
            out.content
        );
        assert!(
            out.content.contains("no such subcommand"),
            "content={}",
            out.content
        );
    }

    #[test]
    fn agent_run_marker_present_in_tool_subprocesses() {
        // Command-scoped env only — no global set_var (parallel-test safe).
        let (mut env, _, _) =
            env_with_stub(r#"printf 'GREPPY_AGENT_RUN=%s\n' "${GREPPY_AGENT_RUN-}""#);
        let greppy = env.call_tool("greppy", &json!({"args": ["x"]}));
        assert!(!greppy.is_error, "{}", greppy.content);
        assert!(
            greppy.content.contains("GREPPY_AGENT_RUN=1"),
            "{}",
            greppy.content
        );
        // bash-smart path is the same spawn helper — marker must still land.
        let smart = env.call_tool("greppy", &json!({"args": ["bash-smart", "--", "true"]}));
        assert!(
            smart.content.contains("GREPPY_AGENT_RUN=1"),
            "{}",
            smart.content
        );
    }

    #[test]
    fn credential_env_blocklist_stripped_from_tool_subprocesses() {
        // Parallel-safe: no global set_var/remove_var. Inject secrets only as
        // command-scoped `.env(...)` entries, then apply prepare_tool_env and
        // assert env_remove wins (vars absent in the child) while PATH/HOME
        // still inherit.
        let bin = write_stub(
            r#"
printf 'GREPPY_API_KEY=%s\n' "${GREPPY_API_KEY-}"
printf 'ANTHROPIC_API_KEY=%s\n' "${ANTHROPIC_API_KEY-}"
printf 'OPENAI_API_KEY=%s\n' "${OPENAI_API_KEY-}"
printf 'GITHUB_TOKEN=%s\n' "${GITHUB_TOKEN-}"
printf 'PATH_SET=%s\n' "${PATH:+yes}"
printf 'HOME_SET=%s\n' "${HOME:+yes}"
"#,
        );
        let root = temp_root();

        // Build a greppy-tool-shaped Command with secrets set command-locally
        // *before* prepare_tool_env runs — env_remove must win over .env().
        let mut cmd = Command::new(&bin);
        cmd.args(["who-calls", "x"])
            .current_dir(&root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("GREPPY_API_KEY", "sekrit")
            .env("ANTHROPIC_API_KEY", "sekrit")
            .env("OPENAI_API_KEY", "sekrit")
            .env("GITHUB_TOKEN", "sekrit");
        prepare_tool_env(&mut cmd);

        // Command-scoped view: blocklisted keys must be Clear (env_remove),
        // agent-run marker must be set.
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|s| s.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for key in [
            "GREPPY_API_KEY",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GITHUB_TOKEN",
        ] {
            let entry = envs.iter().find(|(k, _)| k == key);
            assert!(
                matches!(entry, Some((_, None))),
                "expected env_remove for {key}, got {entry:?}; all={envs:?}"
            );
        }
        let marker = envs.iter().find(|(k, _)| k == crate::AGENT_RUN_ENV);
        assert_eq!(
            marker.map(|(_, v)| v.as_deref()),
            Some(Some("1")),
            "agent run marker missing; envs={envs:?}"
        );

        // Generous wall-clock margin: under concurrent host load the 5 s budget
        // flaked once in review. Happy path is still near-instant.
        let captured = run_capture(&mut cmd, Some(Duration::from_secs(30))).expect("spawn");
        let body = merge_stdio(&captured.stdout, &captured.stderr);
        assert!(captured.success, "body={body}");
        assert!(body.contains("GREPPY_API_KEY=\n"), "body={body}");
        assert!(body.contains("ANTHROPIC_API_KEY=\n"), "body={body}");
        assert!(body.contains("OPENAI_API_KEY=\n"), "body={body}");
        assert!(body.contains("GITHUB_TOKEN=\n"), "body={body}");
        assert!(
            body.contains("PATH_SET=yes"),
            "PATH must survive; body={body}"
        );
        assert!(
            body.contains("HOME_SET=yes"),
            "HOME must survive; body={body}"
        );

        // Same scrubbing on the bash-tool-shaped Command path.
        let mut bash_cmd = Command::new(&bin);
        bash_cmd
            .args(["bash-smart", "--", "bash", "-lc", "true"])
            .current_dir(&root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("GREPPY_API_KEY", "sekrit")
            .env("ANTHROPIC_API_KEY", "sekrit");
        prepare_tool_env(&mut bash_cmd);
        let bash_envs: Vec<(String, Option<String>)> = bash_cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|s| s.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(
            matches!(
                bash_envs.iter().find(|(k, _)| k == "GREPPY_API_KEY"),
                Some((_, None))
            ),
            "bash path must env_remove GREPPY_API_KEY; envs={bash_envs:?}"
        );
        let bash_cap =
            run_capture(&mut bash_cmd, Some(Duration::from_secs(30))).expect("bash spawn");
        assert!(bash_cap.success, "bash scrub path failed");
    }

    #[test]
    fn greppy_timeout_kills_and_reports() {
        let (env, _, _) = env_with_stub("sleep 5\nexit 0\n");
        let mut env = env.with_greppy_timeout(Duration::from_secs(1));
        let start = Instant::now();
        let out = env.call_tool("greppy", &json!({"args": ["hang"]}));
        let elapsed = start.elapsed();
        assert!(out.is_error, "content={}", out.content);
        assert!(
            out.content.contains("timed out after 1s"),
            "content={}",
            out.content
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "elapsed too long: {elapsed:?}"
        );
    }

    #[test]
    fn bash_smart_argv_passthrough_with_cwd_root() {
        // Record argv and cwd for a bash-smart greppy invocation.
        let record =
            std::env::temp_dir().join(format!("greppy-env-bash-record-{}", std::process::id()));
        let _ = fs::remove_file(&record);
        let stub = format!(
            r#"
printf '%s\n' "$@" > '{record}'
printf 'cwd=' >> '{record}'
pwd >> '{record}'
exit 0
"#,
            record = record.display()
        );
        let (mut env, _, root) = env_with_stub(&stub);
        let out = env.call_tool(
            "greppy",
            &json!({"args": ["bash-smart", "--", "echo", "hi"]}),
        );
        assert!(!out.is_error, "content={}", out.content);

        let recorded = fs::read_to_string(&record).expect("record");
        let lines: Vec<&str> = recorded.lines().collect();
        // argv: bash-smart -- echo hi
        assert!(lines.len() >= 4, "recorded={recorded:?}");
        assert_eq!(lines[0], "bash-smart");
        assert_eq!(lines[1], "--");
        assert_eq!(lines[2], "echo");
        assert_eq!(lines[3], "hi");
        let cwd_line = lines.iter().find(|l| l.starts_with("cwd=")).expect("cwd");
        let cwd = cwd_line.trim_start_matches("cwd=");
        let got = fs::canonicalize(cwd).unwrap_or_else(|_| PathBuf::from(cwd));
        let want = fs::canonicalize(&root).unwrap_or(root);
        assert_eq!(got, want);
    }

    #[test]
    fn folded_output_is_recoverable_in_pages() {
        let (env, _, _) = env_with_stub("printf '%0200d' 0");
        let mut env = env.with_max_output_bytes(64);
        let out = env.call_tool("greppy", &json!({"args": ["x"]}));
        assert!(!out.is_error);
        let id = out
            .content
            .split("output retained as ")
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        let mut recovered = out.content[..64].to_owned();
        let mut env = GreppyEnv::with_binary(env.greppy_bin.clone(), env.root.clone())
            .unwrap()
            .with_max_output_bytes(64);
        for offset in [64, 128, 192] {
            let page = env.call_tool(
                "greppy",
                &json!({"args": ["expand", id, "--offset", offset.to_string()]}),
            );
            assert!(!page.is_error);
            recovered.push_str(page.content.split("\n[next:").next().unwrap());
        }
        assert_eq!(recovered, format!("{:0200}", 0));
    }

    #[test]
    fn persisted_output_checks_owner_and_hash_and_preserves_original_bytes() {
        let (env, _, root) = env_with_stub("exit 0");
        let env = env.with_max_output_bytes(8).with_output_owner(root.clone());
        let rendered = "abcdefghijklmno".to_owned();
        let folded = env.fold_output(rendered.clone(), b"abcdef\xfftail", b"stderr\xfe");
        let id = folded
            .split("output retained as ")
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        assert!(!expand_agent_output(&root, id, 0, 64).is_error);
        let (_, encoded) = id.split_once("agent-output-").unwrap();
        let (hex, _) = encoded.rsplit_once('-').unwrap();
        let bytes = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect::<Vec<_>>();
        let manifest = PathBuf::from(String::from_utf8(bytes).unwrap());
        assert_eq!(
            std::fs::read(manifest.with_file_name("stdout.bin")).unwrap(),
            b"abcdef\xfftail"
        );
        assert_eq!(
            std::fs::read(manifest.with_file_name("stderr.bin")).unwrap(),
            b"stderr\xfe"
        );
        let (other_env, _, other_root) = env_with_stub("exit 0");
        drop(other_env);
        assert!(expand_agent_output(&other_root, id, 0, 64)
            .content
            .contains("different repository"));
        std::fs::write(manifest.with_file_name("output.txt"), "changed").unwrap();
        assert!(expand_agent_output(&root, id, 0, 64)
            .content
            .contains("corruption"));
        assert!(expand_agent_output(&root, "agent-output-é", 0, 64).is_error);
    }

    #[test]
    fn retained_evidence_survives_workspace_and_run_scratch_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let owner = temp.path().join("checkout");
        let worktree = temp.path().join("worktree");
        let scratch = temp.path().join("scratch");
        for path in [&owner, &worktree, &scratch] {
            fs::create_dir_all(path).unwrap();
        }
        let env = GreppyEnv::with_binary(PathBuf::from("/not-executed"), worktree.clone())
            .unwrap()
            .with_output_owner(owner.clone())
            .with_output_storage(temp.path().join("greppy-agent-output"))
            .with_max_output_bytes(8);
        let folded = env.fold_output("verified evidence remains available".into(), b"raw", b"");
        let id = folded
            .split("output retained as ")
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        fs::remove_dir_all(worktree).unwrap();
        fs::remove_dir_all(scratch).unwrap();
        assert_eq!(
            expand_agent_output(&owner, id, 0, 128).content,
            "verified evidence remains available"
        );
    }

    #[test]
    fn no_match_and_failed_target_are_normal_results() {
        let (mut env, _, _) = env_with_stub("printf '(no matches)\\n'\nexit 1");
        assert!(
            !env.call_tool("greppy", &json!({"args": ["search-pattern", "absent"]}))
                .is_error
        );
        // The real search-symbol no-match report names the definition, not "no matches".
        let (mut env, _, _) = env_with_stub(
            "printf 'status: no_matches\\nscope: indexed definitions in the repository\\nmessage: no definition named `absent`\\n'\nexit 1",
        );
        assert!(
            !env.call_tool("greppy", &json!({"args": ["search-symbol", "absent"]}))
                .is_error
        );
        let (mut env, _, _) = env_with_stub(
            "printf 'FAILED — exit 101: 1 error\\nEPERM in failing test log\\n'\nexit 101",
        );
        let out = env.call_tool(
            "greppy",
            &json!({"args": ["bash-smart", "--", "cargo", "test"]}),
        );
        assert!(!out.is_error);
        assert!(out.content.contains("EPERM"));
        assert!(!out.content.contains("write-confined"));
    }

    #[test]
    fn unknown_tool_is_error() {
        let (mut env, _, _) = env_with_stub("exit 0");
        let out = env.call_tool("nope", &json!({}));
        assert!(out.is_error);
        assert_eq!(out.content, "unknown tool: nope");
    }

    #[test]
    fn stderr_appended_after_stdout() {
        let (mut env, _, _) = env_with_stub(
            r#"
printf 'OUT\n'
printf 'ERR\n' >&2
exit 0
"#,
        );
        let out = env.call_tool("greppy", &json!({"args": ["x"]}));
        assert!(!out.is_error, "content={}", out.content);
        assert_eq!(out.content, "OUT\nERR\n");
    }

    #[test]
    fn with_sandbox_defaults_to_off_and_is_settable() {
        let (env, _, _) = env_with_stub("exit 0");
        assert!(matches!(env.sandbox(), SandboxMode::Off));
        let roots = crate::sandbox::prepare_writable_roots(&[std::env::temp_dir()])
            .expect("prepare temp root");
        let spec =
            crate::sandbox::SandboxSpec::from_prepared_roots(roots).expect("open prepared roots");
        let env = env.with_sandbox(SandboxMode::Enforce(spec));
        assert!(matches!(env.sandbox(), SandboxMode::Enforce(_)));
    }

    #[test]
    fn parse_where_am_i_file_count_reads_census() {
        let out = "/tmp/repo — rust, 12 files, 34 definitions\n\nsrc/ — 3 files · 10 defs\n";
        assert_eq!(parse_where_am_i_file_count(out), Some(12));
        let empty = "/tmp/repo — 0 files, 0 definitions\n";
        assert_eq!(parse_where_am_i_file_count(empty), Some(0));
        let commas = "/tmp/repo — 1,234 files, 5,678 definitions\n";
        assert_eq!(parse_where_am_i_file_count(commas), Some(1234));
        let drift = "orientation complete; nothing looks like a census\n";
        assert_eq!(parse_where_am_i_file_count(drift), None);
        // Inventory-only lines without "definitions" must not match.
        let inv = "src/ — 2 files · 30 defs — hub\n";
        assert_eq!(parse_where_am_i_file_count(inv), None);
    }

    #[test]
    fn self_check_passes_on_healthy_stub() {
        // where-am-i → non-empty census; bash-smart → success (any exit 0).
        let (mut env, _, _) = env_with_stub(
            r#"
if [ "$1" = "where-am-i" ]; then
  printf '/tmp/fixture — rust, 3 files, 7 definitions\n'
  exit 0
fi
if [ "$1" = "bash-smart" ]; then
  printf 'ok — exit 0\n'
  exit 0
fi
printf 'unexpected argv: %s\n' "$*" >&2
exit 2
"#,
        );
        let ok = run_startup_self_check(&mut env).expect("self-check must pass");
        assert!(!ok.unrecognized_census_shape);
        assert!(!ok.legitimate_empty_index);
    }

    #[test]
    fn self_check_fails_on_tool_error() {
        let (mut env, _, _) = env_with_stub(
            r#"
printf 'Operation not permitted: locks/\n' >&2
exit 1
"#,
        );
        let err = run_startup_self_check(&mut env).expect_err("must fail");
        assert_eq!(err.probe, "where-am-i");
        assert!(
            err.likely_cause.contains("--no-sandbox"),
            "permission failure must point at --no-sandbox; cause={}",
            err.likely_cause
        );
        assert!(
            err.output.contains("Operation not permitted"),
            "output={}",
            err.output
        );
        let diag = err.diagnostic();
        assert!(diag.contains("self-check failed"), "diag={diag}");
        assert!(diag.contains("where-am-i"), "diag={diag}");
    }

    #[test]
    fn self_check_empty_index_is_failure_when_doctor_is_unhealthy() {
        let (mut env, _, _) = env_with_stub(
            r#"
if [ "$1" = "where-am-i" ]; then
  printf '/tmp/fixture — 0 files, 0 definitions\n'
  exit 0
fi
if [ "$1" = "doctor" ]; then
  printf '{"healthy":false,"project_present":true,"graph_generation":1,"stats":{"files":0},"root_path":"/tmp/fixture"}\n'
  exit 0
fi
printf 'ok\n'
exit 0
"#,
        );
        let err = run_startup_self_check(&mut env).expect_err("empty index must fail");
        assert_eq!(err.probe, "doctor --json after empty where-am-i");
        assert!(
            err.likely_cause.contains("0 files") || err.likely_cause.contains("empty"),
            "cause={}",
            err.likely_cause
        );
        assert!(err.output.contains("healthy"), "output={}", err.output);
    }

    #[test]
    fn self_check_accepts_doctor_verified_empty_index_for_exact_root() {
        let root = temp_root();
        let root_json = serde_json::to_string(root.to_str().unwrap()).unwrap();
        let script = format!(
            r#"
if [ "$1" = "where-am-i" ]; then
  printf '/tmp/fixture — 0 files, 0 definitions\n'
  exit 0
fi
if [ "$1" = "doctor" ]; then
  printf '{{"healthy":true,"project_present":true,"graph_generation":1,"stats":{{"files":0}},"root_path":%s}}\n' '{root_json}'
  exit 0
fi
if [ "$1" = "bash-smart" ]; then exit 0; fi
exit 2
"#
        );
        let bin = write_stub(&script);
        let mut env = GreppyEnv::with_binary(bin, root).expect("env");
        let ok = run_startup_self_check(&mut env).expect("healthy empty index must pass");
        assert!(ok.legitimate_empty_index);
        assert!(!ok.unrecognized_census_shape);
    }

    #[test]
    fn self_check_unrecognized_shape_passes() {
        let (mut env, _, _) = env_with_stub(
            r#"
if [ "$1" = "where-am-i" ]; then
  printf 'repo orientation complete (shape drifted)\n'
  exit 0
fi
if [ "$1" = "bash-smart" ]; then
  printf 'ok — exit 0\n'
  exit 0
fi
exit 0
"#,
        );
        let ok = run_startup_self_check(&mut env).expect("unrecognized shape must pass");
        assert!(
            ok.unrecognized_census_shape,
            "must flag unrecognized census shape"
        );
        assert!(!ok.legitimate_empty_index);
    }

    #[test]
    fn self_check_write_probe_failure_aborts() {
        let (mut env, _, _) = env_with_stub(
            r#"
if [ "$1" = "where-am-i" ]; then
  printf '/tmp/fixture — 2 files, 4 definitions\n'
  exit 0
fi
printf 'touch: .greppy-selfcheck: Permission denied (EACCES)\n' >&2
exit 1
"#,
        );
        let err = run_startup_self_check(&mut env).expect_err("write probe must fail");
        assert_eq!(err.probe, "bash-smart write probe");
        assert!(
            err.likely_cause.contains("--no-sandbox") || err.likely_cause.contains("sandbox"),
            "cause={}",
            err.likely_cause
        );
    }

    #[cfg(target_os = "macos")]
    mod sandbox_integration {
        use super::*;
        use crate::sandbox::SandboxSpec;
        use std::path::Path;

        /// Stub that, for the bash-smart argv shape (`bash-smart -- bash -lc CMD`
        /// or `bash-smart -- CMD…`), execs the real shell so sandbox write checks
        /// exercise genuine syscalls.
        fn real_bash_stub_body() -> &'static str {
            r#"
if [ "$1" = "bash-smart" ]; then
  shift
  if [ "$1" = "--" ]; then shift; fi
  exec "$@"
fi
printf 'ok\n'
exit 0
"#
        }

        fn sandbox_exec_available() -> bool {
            Path::new("/usr/bin/sandbox-exec").exists()
        }

        #[test]
        fn enforce_write_inside_worktree_succeeds() {
            if !sandbox_exec_available() {
                return;
            }
            let root = temp_root();
            let bin = write_stub(real_bash_stub_body());
            let roots = crate::sandbox::prepare_writable_roots(std::slice::from_ref(&root))
                .expect("prepare roots");
            let spec = SandboxSpec::from_prepared_roots(roots).expect("open prepared roots");
            let mut env = GreppyEnv::with_binary(bin, root.clone())
                .unwrap()
                .with_sandbox(SandboxMode::Enforce(spec));
            let marker = root.join("inside-ok.txt");
            let _ = fs::remove_file(&marker);
            let out = env.call_tool(
                "greppy",
                &json!({"args": ["bash-smart", "--", "bash", "-lc", format!("touch '{}'", marker.display())]}),
            );
            assert!(!out.is_error, "content={}", out.content);
            assert!(marker.exists(), "inside write must create the file");
            let _ = fs::remove_file(&marker);
            let _ = fs::remove_dir_all(&root);
        }

        #[test]
        fn enforce_write_outside_home_is_denied() {
            if !sandbox_exec_available() {
                return;
            }
            let root = temp_root();
            let bin = write_stub(real_bash_stub_body());
            let roots = crate::sandbox::prepare_writable_roots(std::slice::from_ref(&root))
                .expect("prepare roots");
            let spec = SandboxSpec::from_prepared_roots(roots).expect("open prepared roots");
            let mut env = GreppyEnv::with_binary(bin, root.clone())
                .unwrap()
                .with_sandbox(SandboxMode::Enforce(spec));

            let home = std::env::var_os("HOME").expect("HOME");
            let escape = PathBuf::from(&home).join(format!(
                ".greppy-sandbox-escape-proof-env-{}-{}",
                std::process::id(),
                STUB_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_file(&escape);
            let out = env.call_tool(
                "greppy",
                &json!({"args": ["bash-smart", "--", "bash", "-lc", format!("touch '{}'", escape.display())]}),
            );
            assert!(
                out.is_error,
                "outside write must be an error; content={}",
                out.content
            );
            assert!(
                !escape.exists(),
                "escape file must not exist after sandboxed touch"
            );
            let _ = fs::remove_file(&escape);
            let _ = fs::remove_dir_all(&root);
        }

        #[test]
        fn enforce_git_commit_inside_worktree_succeeds() {
            if !sandbox_exec_available() {
                return;
            }
            let root = temp_root();
            // Fixture worktree with an initial commit ready for a second one.
            let init = greppy_git::command()
                .args(["init"])
                .current_dir(&root)
                .output()
                .expect("git init");
            assert!(init.status.success(), "git init");
            fs::write(root.join("file.txt"), b"hello\n").unwrap();
            let add = greppy_git::command()
                .args(["add", "file.txt"])
                .current_dir(&root)
                .output()
                .expect("git add");
            assert!(add.status.success(), "git add");
            // First commit outside the sandbox (setup).
            let c1 = greppy_git::command()
                .args([
                    "-c",
                    "user.email=t@t.com",
                    "-c",
                    "user.name=t",
                    "commit",
                    "-m",
                    "init",
                ])
                .current_dir(&root)
                .output()
                .expect("git commit setup");
            assert!(
                c1.status.success(),
                "setup commit: {}",
                String::from_utf8_lossy(&c1.stderr)
            );

            fs::write(root.join("file.txt"), b"hello\nworld\n").unwrap();
            let bin = write_stub(real_bash_stub_body());
            let roots =
                crate::sandbox::prepare_writable_roots(&[root.clone(), std::env::temp_dir()])
                    .expect("prepare roots");
            let spec = SandboxSpec::from_prepared_roots(roots).expect("open prepared roots");
            let mut env = GreppyEnv::with_binary(bin, root.clone())
                .unwrap()
                .with_sandbox(SandboxMode::Enforce(spec));
            let out = env.call_tool(
                "greppy",
                &json!({
                    "args": [
                        "bash-smart",
                        "--",
                        "bash",
                        "-lc",
                        "git -c user.email=t@t.com -c user.name=t commit -am second"
                    ]
                }),
            );
            assert!(!out.is_error, "git commit under sandbox: {}", out.content);
            let _ = fs::remove_dir_all(&root);
        }

        #[test]
        fn off_mode_outside_write_succeeds() {
            // Proves the test harness can distinguish Enforce from Off: the
            // same outside touch that Enforce blocks must succeed with Off.
            let root = temp_root();
            let bin = write_stub(real_bash_stub_body());
            let mut env = GreppyEnv::with_binary(bin, root.clone())
                .unwrap()
                .with_sandbox(SandboxMode::Off);

            let home = std::env::var_os("HOME").expect("HOME");
            let probe = PathBuf::from(&home).join(format!(
                ".greppy-sandbox-off-probe-{}-{}",
                std::process::id(),
                STUB_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_file(&probe);
            let out = env.call_tool(
                "greppy",
                &json!({"args": ["bash-smart", "--", "bash", "-lc", format!("touch '{}'", probe.display())]}),
            );
            assert!(!out.is_error, "Off-mode outside write: {}", out.content);
            assert!(probe.exists(), "Off mode must allow the outside touch");
            let _ = fs::remove_file(&probe);
            let _ = fs::remove_dir_all(&root);
        }

        /// S4 permanent regression (reviewer-verified escape): with only the
        /// worktree + canonical `temp_dir()` roots allowed, a write under
        /// `$TMPDIR/../C/…` must be DENIED. The removed blanket
        /// `/private/var/folders` rule is what previously permitted this.
        #[test]
        fn enforce_tmpdir_sibling_c_escape_denied() {
            if !sandbox_exec_available() {
                return;
            }
            let root = temp_root();
            let tmp = std::env::temp_dir();
            let bin = write_stub(real_bash_stub_body());
            let roots = crate::sandbox::prepare_writable_roots(&[root.clone(), tmp.clone()])
                .expect("prepare roots");
            let spec = SandboxSpec::from_prepared_roots(roots).expect("open prepared roots");
            let mut env = GreppyEnv::with_binary(bin, root.clone())
                .unwrap()
                .with_sandbox(SandboxMode::Enforce(spec));

            let probe_dir = tmp.join("..").join("C");
            let _ = fs::create_dir_all(&probe_dir);
            let probe = probe_dir.join(format!(
                "greppy-sandbox-escape-c-env-{}-{}",
                std::process::id(),
                STUB_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_file(&probe);
            let out = env.call_tool(
                "greppy",
                &json!({"args": ["bash-smart", "--", "bash", "-lc", format!("touch '{}'", probe.display())]}),
            );
            assert!(
                out.is_error,
                "TMPDIR/../C escape must be an error; content={}",
                out.content
            );
            assert!(
                !probe.exists(),
                "escape probe must not exist after sandboxed touch: {}",
                probe.display()
            );
            // Defensive cleanup.
            let _ = fs::remove_file(&probe);
            let _ = fs::remove_dir_all(&root);
        }

        /// S4(f) / device plumbing: shell redirection to `/dev/null` must work
        /// under Enforce (explicit `/dev/null` allow, not via a broad /dev rule).
        #[test]
        fn enforce_dev_null_redirect_ok() {
            if !sandbox_exec_available() {
                return;
            }
            let root = temp_root();
            let bin = write_stub(real_bash_stub_body());
            let roots =
                crate::sandbox::prepare_writable_roots(&[root.clone(), std::env::temp_dir()])
                    .expect("prepare roots");
            let spec = SandboxSpec::from_prepared_roots(roots).expect("open prepared roots");
            let mut env = GreppyEnv::with_binary(bin, root.clone())
                .unwrap()
                .with_sandbox(SandboxMode::Enforce(spec));
            let out = env.call_tool(
                "greppy",
                &json!({"args": ["bash-smart", "--", "bash", "-lc", "echo x >/dev/null"]}),
            );
            assert!(
                !out.is_error,
                "echo x >/dev/null under sandbox: {}",
                out.content
            );
            let _ = fs::remove_dir_all(&root);
        }
    }
}
