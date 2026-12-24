//! `greppy` CLI — the unified subcommand dispatcher.
//!
//! Subcommand surface:
//! - grep-compatible passthrough — delegates ordinary invocations to real grep.
//! - `index`        — index a repo.
//! - `search-graph` — graph search.
//! - `who-calls` / `callees` / `impact` / `brief` — graph navigation.
//! - `semantic-search` (`semantic`) — meaning-based code search.
//! - `search-code` / `search-symbols` — current-source and indexed symbol search.
//! - `trial`        — isolated own-project baseline/Greppy observation.
//! - `install`      — agent installer      (out of scope)
//! - `uninstall`    — agent uninstaller    (out of scope)
//! - `update`       — explains the signed-release installation policy
//! - `config`       — runtime config       (out of scope)
//!
//! Out-of-scope lifecycle subcommands print a structured error and exit
//! with a documented non-zero code (EX_UNAVAILABLE = 69).

#[cfg(all(feature = "ci-test-assets", not(debug_assertions)))]
compile_error!("ci-test-assets is forbidden outside debug/test builds");

/// Process environment is global to the test binary. Every unit test that
/// mutates it must hold this one crate-wide lock for its full set/use/restore
/// sequence so tests in different modules cannot race each other.
#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod build_policy;

/// A build that requests CUDA or Metal must contain the compiled backend.
/// Plain `cargo build --release` requests neither and is the CPU product, as
/// is `--features cpu` (and the older name `--features cpu-only`).
#[cfg(all(any(feature = "cuda", feature = "metal"), not(feature = "cpu")))]
const _: () = assert!(
    greppy_embed_native::HAS_GPU_BACKEND && greppy_qwen35_native::HAS_GPU_BACKEND,
    "this build requests CUDA or Metal, but the compiled backend is missing. \
     Install nvcc (Linux) or the Metal toolchain (macOS), or build the CPU release \
     with --features cpu. A plain cargo build --release without those features is CPU."
);

// Route this module's stdout through one optional collector. Query commands
// activate it for --max-bytes/--offset, and whole-file reads also activate a
// conservative default budget; grep passthrough bytes remain untouched.
macro_rules! print {
    ($($arg:tt)*) => {{
        crate::output_write(format_args!($($arg)*), false);
    }};
}

macro_rules! println {
    () => {{
        crate::output_write(format_args!(""), true);
    }};
    ($($arg:tt)*) => {{
        crate::output_write(format_args!($($arg)*), true);
    }};
}

mod capabilities;
mod cli_surface;
mod delivery;
mod desktop;
mod go_interfaces;
mod help;
mod json_schema;
mod mcp;
mod self_update;
mod web;
mod web_attach;
pub use cli_surface::*;
pub use web::{web_runtime_socket, NavCommand, ResultsCommand, SessionsCommand, WebCommand};
pub use web_attach::{generate_attach_token, give_child_attach_token};
mod nav;
use nav::*;
mod inference;
use inference::*;
mod context_status;
mod freshness;
mod index_admission;
mod isolate;
mod query_progress;
mod sibling_seed;
mod source_text;
mod spellings;
use freshness::*;
mod emit;
use emit::*;
mod resolving;
use resolving::*;
mod vcs;
use vcs::*;
mod edit;
use edit::*;
mod member_rename;
mod open_reads;
mod overloads;
mod search;
use search::*;
mod read;
use read::*;
mod plus;
mod possible;
use plus::*;
mod indexing;
use indexing::*;
mod passthrough;
use passthrough::*;
#[cfg(feature = "bash-smart")]
mod bash_smart;
mod context;
mod workspace_setup;
use context::*;
mod agent;
mod agent_acp;
mod agent_clients;
#[cfg(unix)]
#[path = "agent_control.rs"]
pub mod agent_control;
#[cfg(not(unix))]
#[path = "agent_control_stub.rs"]
pub mod agent_control;
#[cfg(unix)]
#[path = "agent_serve.rs"]
mod agent_serve;
#[cfg(not(unix))]
#[path = "agent_serve_stub.rs"]
mod agent_serve;
pub use agent::agent_session_store_identity;
mod agent_json;
mod agent_sessions;
mod agent_tui;
mod store_cow;

use clap::{Parser, Subcommand};
use greppy_core::error::{Error, Result};
use greppy_core::workspace as workspace_locator;

#[cfg(any(unix, windows))]
mod embed_daemon;
#[cfg(any(unix, windows))]
mod inference_daemon;
#[cfg(any(unix, windows))]
mod summarize_daemon;
mod trial;

fn output_write(arguments: std::fmt::Arguments<'_>, newline: bool) {
    use std::io::Write as _;

    let text = arguments.to_string();
    let captured = OUTPUT_CAPTURE.with(|capture| {
        let mut capture = capture.borrow_mut();
        let Some(bytes) = capture.as_mut() else {
            return false;
        };
        bytes.extend_from_slice(text.as_bytes());
        if newline {
            bytes.push(b'\n');
        }
        true
    });
    if !captured {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(text.as_bytes());
        if newline {
            let _ = stdout.write_all(b"\n");
        }
    }
}

/// Exit code for subcommands that are recognised but not yet implemented
/// in the current phase. EX_UNAVAILABLE (69) is the standard BSD sysexits
/// value.
pub const EXIT_NOT_IMPLEMENTED: u8 = 69;

/// Exit code for argument / request errors.
pub const EXIT_USAGE: u8 = 64;

/// Exit code for IO failures.
pub const EXIT_IO: u8 = 73;

/// Exit code for "temporary failure, retry later". Used when the
/// greppy write lock is held by another writer so callers (and
/// agents) can distinguish a transient lock contention from a real
/// IO error. EX_TEMPFAIL (75) is the BSD sysexits value.
pub const EXIT_TEMPFAIL: u8 = 75;

const DEFAULT_EMBEDDINGGEMMA_MODEL_ID: &str = "google/embeddinggemma-300m";
const ENV_DEVICE: &str = "GREPPY_DEVICE";
const ENV_NO_GPU: &str = "GREPPY_NO_GPU";
const ENV_EMBED_CUDA_DEVICE: &str = "EMBED_NATIVE_CUDA_DEVICE";
const ENV_QWEN_CUDA_DEVICE: &str = "GREPPY_QWEN35_CUDA_DEVICE";
const ENV_VECTOR_EXACT_CANDIDATE_LIMIT: &str = "GREPPY_VECTOR_EXACT_CANDIDATE_LIMIT";
const ENV_PROVIDER_POLICY: &str = "GREPPY_PROVIDER_POLICY";
const ENV_DISCOVER_INCLUDE: &str = "GREPPY_DISCOVER_INCLUDE";
const ENV_DISCOVER_EXCLUDE: &str = "GREPPY_DISCOVER_EXCLUDE";
const ENV_EXPAND_TTL_SECS: &str = "GREPPY_EXPAND_TTL_SECS";
const ENV_LAZY_EMBED_MIN_SPANS: &str = "GREPPY_LAZY_EMBED_MIN_SPANS";
const ENV_STRUCTURAL_FIRST_USE: &str = "GREPPY_STRUCTURAL_FIRST_USE";
/// Set by `greppy index` without `--with-embeddings` for itself and the index
/// runs it starts: build the graph, configure no inference.
pub(crate) const ENV_INDEX_GRAPH_ONLY: &str = "GREPPY_INDEX_GRAPH_ONLY";

/// Whether this index run builds the graph without embeddings: asked for by
/// the index command, or the automatic first index of a navigation command.
pub(crate) fn index_builds_graph_only() -> bool {
    std::env::var_os(ENV_STRUCTURAL_FIRST_USE).is_some()
        || std::env::var_os(ENV_INDEX_GRAPH_ONLY).is_some()
}
const BACKGROUND_JOB_SCHEMA_VERSION: &str = "greppy.background-job.v2";
const AUTOMATIC_INDEX_MAX_WORKERS: usize = 2;
const DEFAULT_LAZY_EMBED_CPU_SPANS: usize = 1_000;
const DEFAULT_LAZY_EMBED_GPU_SPANS: usize = 5_000;
/// Bound the source sent to the summary daemon. Cache keys continue to use the
/// complete source span, so this only bounds inference cost and request
/// latency; it does not weaken cache invalidation or Base completeness.
const SUMMARY_INFERENCE_SOURCE_MAX_BYTES: usize = 8 * 1024;
#[cfg(debug_assertions)]
const ENV_TEST_INDEX_FAILPOINT: &str = "GREPPY_TEST_INDEX_FAILPOINT";
#[cfg(debug_assertions)]
const ENV_TEST_INDEX_FAILPOINT_READY: &str = "GREPPY_TEST_INDEX_FAILPOINT_READY";
#[cfg(debug_assertions)]
const ENV_TEST_INDEX_FAILPOINT_HOLD_MS: &str = "GREPPY_TEST_INDEX_FAILPOINT_HOLD_MS";
/// Test-only synchronisation point: while set, the held publication resumes
/// as soon as this file exists instead of after a guessed duration. HOLD_MS
/// then only bounds a test that never releases.
#[cfg(debug_assertions)]
const ENV_TEST_INDEX_FAILPOINT_RELEASE: &str = "GREPPY_TEST_INDEX_FAILPOINT_RELEASE";
const ENV_DELEGATED_BACKGROUND_JOB: &str = "GREPPY_DELEGATED_BACKGROUND_JOB";
#[cfg(all(
    not(feature = "ci-test-assets"),
    any(debug_assertions, feature = "store-cow-release-perf")
))]
const ENV_TEST_SKIP_INFERENCE: &str = "GREPPY_TEST_SKIP_INFERENCE";
#[cfg(any(
    feature = "ci-test-assets",
    debug_assertions,
    feature = "store-cow-release-perf"
))]
const ENV_TEST_FORCE_EMBED_COMPLETION: &str = "GREPPY_TEST_FORCE_EMBED_COMPLETION";
/// Test-only failpoint: simulate an unavailable embedding backend so tests
/// can pin the degraded-index contract (graph publishes, embeddings retry
/// in the background) without a real inference failure.
#[cfg(debug_assertions)]
const ENV_TEST_EMBED_UNAVAILABLE: &str = "GREPPY_TEST_EMBED_UNAVAILABLE";
/// Test-only failpoint for the agent-facing missing-asset fallback. Unlike
/// `GREPPY_TEST_EMBED_UNAVAILABLE`, this fails model configuration before any
/// inference attempt, matching an embedded asset that could not be extracted.
#[cfg(debug_assertions)]
const ENV_TEST_EMBED_ASSET_MISSING: &str = "GREPPY_TEST_EMBED_ASSET_MISSING";

#[cfg(feature = "ci-test-assets")]
fn test_inference_skipped() -> bool {
    true
}

#[cfg(all(
    not(feature = "ci-test-assets"),
    any(debug_assertions, feature = "store-cow-release-perf")
))]
fn test_inference_skipped() -> bool {
    std::env::var_os(ENV_TEST_SKIP_INFERENCE).is_some()
}

#[cfg(all(
    not(debug_assertions),
    not(feature = "ci-test-assets"),
    not(feature = "store-cow-release-perf")
))]
fn test_inference_skipped() -> bool {
    false
}

#[cfg(any(
    feature = "ci-test-assets",
    debug_assertions,
    feature = "store-cow-release-perf"
))]
fn test_embedding_completion_forced() -> bool {
    test_inference_skipped() && std::env::var_os(ENV_TEST_FORCE_EMBED_COMPLETION).is_some()
}

#[cfg(all(
    not(feature = "ci-test-assets"),
    not(debug_assertions),
    not(feature = "store-cow-release-perf")
))]
fn test_embedding_completion_forced() -> bool {
    false
}

#[derive(Clone, Default)]
struct CliInferenceOverride {
    device: Option<String>,
    no_gpu: bool,
}

thread_local! {
    static CLI_INFERENCE_OVERRIDE: std::cell::RefCell<CliInferenceOverride> =
        std::cell::RefCell::new(CliInferenceOverride::default());
    static CLI_RESULT_LIMIT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static CLI_RESULT_OFFSET: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CLI_MAX_BYTES: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static CLI_INVOCATION: std::cell::RefCell<Vec<std::ffi::OsString>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static CLI_JSON_OUTPUT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static OUTPUT_CAPTURE: std::cell::RefCell<Option<Vec<u8>>> =
        const { std::cell::RefCell::new(None) };
    static OUTPUT_OWNED_BY_COMMAND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static NAV_TEXT_WINDOW: std::cell::RefCell<Option<NavTextWindow>> =
        const { std::cell::RefCell::new(None) };
}

fn set_cli_inference_override(device: Option<String>, no_gpu: bool) {
    CLI_INFERENCE_OVERRIDE.with(|value| {
        *value.borrow_mut() = CliInferenceOverride { device, no_gpu };
    });
}

fn cli_inference_override() -> CliInferenceOverride {
    CLI_INFERENCE_OVERRIDE.with(|value| value.borrow().clone())
}

fn set_cli_result_window(limit: Option<usize>, offset: usize) {
    CLI_RESULT_LIMIT.with(|value| value.set(limit));
    CLI_RESULT_OFFSET.with(|value| value.set(offset));
}

fn set_cli_max_bytes(max_bytes: Option<usize>) {
    CLI_MAX_BYTES.with(|value| value.set(max_bytes));
}

fn set_cli_json_output(enabled: bool) {
    CLI_JSON_OUTPUT.with(|value| value.set(enabled));
}

fn cli_json_output() -> bool {
    CLI_JSON_OUTPUT.with(std::cell::Cell::get)
}

fn cli_result_offset() -> usize {
    CLI_RESULT_OFFSET.with(std::cell::Cell::get)
}

fn cli_result_limit(default: usize) -> usize {
    CLI_RESULT_LIMIT
        .with(|value| value.get())
        .unwrap_or(default)
        .saturating_add(cli_result_offset())
}

fn cli_result_limit_unless_all(default: usize, all: bool) -> usize {
    // --all lifts the implicit display cap, never an explicit user budget.
    if let Some(limit) = CLI_RESULT_LIMIT.with(std::cell::Cell::get) {
        return limit.saturating_add(cli_result_offset());
    }
    if all {
        usize::MAX
    } else {
        cli_result_limit(default)
    }
}

#[derive(Debug, Clone, Copy)]
struct EmbeddingCliArgs<'a> {
    device: Option<&'a str>,
    no_gpu: bool,
}

fn discover_overrides_from_env() -> Result<greppy_discover::WalkOverrides> {
    let mut overrides = greppy_discover::WalkOverrides::empty();
    overrides.includes = env_pattern_list(ENV_DISCOVER_INCLUDE)?;
    overrides.excludes = env_pattern_list(ENV_DISCOVER_EXCLUDE)?;
    Ok(overrides)
}

fn env_pattern_list(name: &str) -> Result<Vec<String>> {
    let raw = match std::env::var(name) {
        Ok(raw) => raw,
        Err(std::env::VarError::NotPresent) => return Ok(Vec::new()),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(Error::Config(format!("{name} must be valid UTF-8")));
        }
    };
    Ok(raw
        .split(['\n', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EmbeddingModelConfig {
    model_id: String,
    source: EmbeddingModelSource,
    max_length: Option<usize>,
    device: greppy_embed_native::DevicePreference,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EmbeddingModelSource {
    Gguf {
        gguf: std::path::PathBuf,
        tokenizer: std::path::PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QwenSummaryConfig {
    model_id: String,
    gguf: std::path::PathBuf,
    tokenizer: std::path::PathBuf,
    device: greppy_qwen35_native::DevicePreference,
}

#[derive(Debug, Subcommand)]
pub enum CacheCommand {
    /// Show managed stores, models, quotas, locks, and unmanaged paths.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Run the TTL/LRU garbage collector immediately.
    Gc {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    /// Remove the selected worktree store and repository-wide shared agent Bases.
    ///
    /// --root also selects shared agent Bases used by linked worktrees of the
    /// same repository. --all selects every verified cache object. Locked
    /// stores are retained and reported; --yes is required.
    Clear {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum AgentCommand {
    /// Apply a persisted proposal to its exact captured dirty baseline.
    Apply {
        /// Proposal ref under refs/greppy/agent/.
        ref_name: String,
    },
    /// Read persisted agent sessions without starting the TUI.
    Sessions {
        #[command(subcommand)]
        command: agent_sessions::AgentSessionsCommand,
    },
    /// Describe a live hosted session.
    Status {
        /// Session id or unique prefix.
        id: String,
        /// Emit the describe result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Queue a prompt on a live hosted session.
    Send {
        /// Session id or unique prefix.
        id: String,
        /// Prompt text, or `-` to read stdin.
        text: String,
        /// Wait for this prompt's turn to finish and stream events.
        #[arg(long)]
        wait: bool,
        /// Emit JSON (queued result, or one event object per line with `--wait`).
        #[arg(long)]
        json: bool,
        /// Prompt source label recorded on the turn.
        #[arg(long, default_value = "remote")]
        source: String,
    },
    /// Stream events from a live hosted session.
    Attach {
        /// Session id or unique prefix.
        id: String,
        /// Emit one JSON event object per line.
        #[arg(long)]
        json: bool,
        /// Replay recent session log lines before live events.
        #[arg(long)]
        since_start: bool,
    },
    /// Request cancellation of the in-flight turn.
    Interrupt {
        /// Session id or unique prefix.
        id: String,
        /// Emit the interrupt result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Ask a live hosted session to exit.
    Quit {
        /// Session id or unique prefix.
        id: String,
        /// Emit the quit result as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum WorkspaceCommand {
    /// Install and activate the bundled platform adapter.
    Setup,
    /// Verify provider identity, recovery and mounted filesystem semantics.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Show active workspaces, storage and provider state.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Remove only unreferenced chunks and fully recovered orphan workspaces.
    Gc,
}

/// The trained edit operations. Clap exposes each variant as a top-level verb;
/// this enum is only the small internal dispatch envelope shared by them.
#[derive(Debug)]
pub enum EditCommand {
    Replace {
        symbol: String,
        new: Option<String>,
        body: bool,
        dry_run: bool,
        verify: bool,
    },
    ReplaceText {
        file: String,
        old: String,
        new: Option<String>,
        expect: Option<usize>,
        regex: bool,
        dry_run: bool,
        verify: bool,
        allow_syntax_errors: bool,
    },
    ReplaceLines {
        file: String,
        lines: String,
        new: Option<String>,
        dry_run: bool,
        verify: bool,
        allow_syntax_errors: bool,
    },
    ReplaceSpan {
        handle: String,
        new: Option<String>,
        dry_run: bool,
        verify: bool,
    },
    Write {
        path: String,
        new: Option<String>,
        dry_run: bool,
        verify: bool,
        allow_syntax_errors: bool,
    },
    Delete {
        symbol: String,
        dry_run: bool,
        verify: bool,
    },
    DeleteLines {
        file: String,
        lines: String,
        dry_run: bool,
        verify: bool,
        allow_syntax_errors: bool,
    },
    InsertLines {
        file: String,
        line: usize,
        new: Option<String>,
        dry_run: bool,
        verify: bool,
        allow_syntax_errors: bool,
    },
    Rename {
        symbol: String,
        name: String,
        dry_run: bool,
        verify: bool,
    },
    Undo {
        id: Option<String>,
        dry_run: bool,
        verify: bool,
    },
    Patch {
        diff: Option<String>,
        dry_run: bool,
        verify: bool,
        allow_syntax_errors: bool,
    },
}

impl Cli {
    pub fn parse() -> Self {
        <Self as Parser>::parse()
    }
}

/// The set of recognised `greppy` subcommand names. Used by the
/// pre-clap argv router ([`run_os`]) to decide whether an invocation is
/// a structured subcommand (safe to hand to clap, which requires UTF-8
/// argv) or a bare `grep` passthrough (which must forward arbitrary
/// bytes, including non-UTF-8 patterns/paths, to real grep).
const SUBCOMMANDS: &[&str] = &[
    "grep",
    "agent",
    "index",
    "where-am-i",
    "prompt",
    "cache",
    "agent",
    "workspace",
    "web",
    "desktop",
    "capabilities",
    "mcp",
    "delivery",
    "trial",
    "stats",
    "diagnostics",
    "doctor",
    "search-graph",
    "trace",
    "impact",
    "brief",
    #[cfg(feature = "bash-smart")]
    "bash-smart",
    "expand",
    "read",
    "read-smart",
    "read-file",
    "replace",
    "replace-text",
    "replace-lines",
    "replace-span",
    "write",
    "delete",
    "delete-lines",
    "insert-lines",
    "rename",
    "undo",
    "patch",
    "who-calls",
    "callees",
    "fan-in",
    "fan-out",
    "graph-locate",
    "isolate",
    "path",
    "search",
    "search-symbol",
    "search-pattern",
    "plus",
    "context",
    "install",
    "uninstall",
    "update",
    "upgrade",
    "config",
    "embed-daemon",
    "summarize-daemon",
];

/// Names removed from the edit surface are reserved forever: none may fall
/// through to real grep and become a pattern by accident.
const DEAD_EDIT_VERBS: &[&str] = &[
    "edit",
    "insert",
    "move",
    "remove",
    "change-signature",
    "data",
    "apply",
    "recover",
    "ensure-import",
    "ensure-argument",
    "ensure-method",
    "ensure-annotation",
    "text-cas",
    "regex-cas",
    "replace-body",
    "patch-span",
    "insert-after",
    "insert-before",
    "remove-if-present",
];

const DEAD_EDIT_FLAGS: &[&str] = &[
    "--content",
    "--content-file",
    "--old",
    "--old-file",
    "--new-file",
    "--pattern",
    "--target",
    "--source-file",
    "--patch-file",
    "--plan",
    "--spec",
    "--report",
    "--module",
    "--annotation",
    "--arg",
    "--value-json",
    "--call",
];

/// An argv that names a removed command or flag is a Greppy invocation whose
/// vocabulary is no longer valid. Refuse it before passthrough routing.
fn unknown_verb_refusal(argv: &[std::ffi::OsString]) -> Option<String> {
    let rest = grep_passthrough_args(argv);
    let verb = rest.first()?.to_str()?;
    if matches!(
        verb,
        "find-usages"
            | "references"
            | "map"
            | "outline"
            | "changes"
            | "verify"
            | "semantic-search"
            | "semantic"
            | "search-symbols"
            | "search-code"
    ) || DEAD_EDIT_VERBS.contains(&verb)
        || verb.starts_with("ensure-")
    {
        return Some(format!("error: unrecognized subcommand '{verb}'"));
    }
    // An explicit ripgrep token owns every following option. In particular,
    // `--json` is a valid ripgrep output flag as well as a Greppy navigation
    // flag; diagnosing it here prevented `greppy rg --json ...` from ever
    // reaching the byte-exact passthrough dispatcher.
    if matches!(verb, "rg" | "ripgrep") {
        return None;
    }
    if let Some(flag) = rest
        .iter()
        .skip(1)
        .take_while(|token| *token != "--")
        .find_map(|token| {
            let token = token.to_str()?;
            DEAD_EDIT_FLAGS
                .iter()
                .find(|flag| token == **flag || token.starts_with(&format!("{flag}=")))
                .copied()
        })
    {
        return Some(format!("error: unrecognized argument '{flag}'"));
    }
    if verb.starts_with('-') || SUBCOMMANDS.contains(&verb) {
        return None;
    }
    // A search pattern that happens to sit within two edits of a command name
    // is still a search pattern, and the prompt promises `greppy PATTERN
    // [FILE]` stays grep byte for byte -- `greppy greppy FILE` used to be
    // refused while real grep printed the matching line. A MISTYPED subcommand
    // does not carry a file operand, so an existing path behind the token is
    // what tells the two apart: with one, this is grep; without one, the typo
    // hint is still the useful answer.
    let has_file_operand = rest
        .iter()
        .skip(1)
        .any(|token| std::path::Path::new(token).exists());
    if let Some(command) = SUBCOMMANDS
        .iter()
        .copied()
        .filter(|_| !has_file_operand)
        .filter(|command| levenshtein(verb, command) <= 2)
        .min_by_key(|command| levenshtein(verb, command))
    {
        // A piped grep pattern can resemble a command too (e.g. `research`).
        // Use the existing non-consuming producer grace, not a zero-time
        // readiness check that would race a delayed pipeline producer.
        if greppy_only_flag(&rest[1..]).is_none() && passthrough::stdin_supplies_grep_pattern(rest)
        {
            return None;
        }
        return Some(format!(
            "status: invalid_invocation\ncommand: `{verb}`\nmessage: unknown greppy command; nothing was passed to grep\nnext: did you mean `greppy {command} ...`?"
        ));
    }
    greppy_only_flag(&rest[1..])?;
    Some(format!(
        "unrecognized command `{verb}`\nusage: greppy <command> --help  (commands: index, trial, who-calls, callees, \
         impact, brief, search, search-symbol, search-pattern, path, read, replace, patch)"
    ))
}

/// Top-level entry point that captures argv as `OsString` BEFORE clap
/// consumes it.
///
/// `greppy -R pat $'f\xff'` must behave like grep, not
/// produce a clap rc=2 usage error. clap requires every argv element to
/// be valid UTF-8, so we cannot let it parse a grep passthrough that
/// carries a non-UTF-8 pattern or path. We therefore inspect `args_os`
/// directly: if the invocation is NOT a recognised structured
/// subcommand (and is not a help/version request), we treat it as a
/// `grep` passthrough and forward the original `OsString` argv to real
/// grep byte-for-byte. All recognised subcommands still flow through
/// clap unchanged.
pub fn startup_trace(phase: &str) {
    if std::env::var_os("GREPPY_STARTUP_TRACE").is_none() {
        return;
    }
    use std::sync::OnceLock;
    use std::time::Instant;
    static T0: OnceLock<Instant> = OnceLock::new();
    let t0 = T0.get_or_init(Instant::now);
    eprintln!(
        "startup-trace +{:.3}ms {phase}",
        t0.elapsed().as_secs_f64() * 1000.0
    );
}

/// Private contract used by the immutable Base builder to bind its staging
/// index process to the builder's lifetime.
pub const ENV_BASE_BUILD_OWNER_STDIN: &str = "GREPPY_INTERNAL_BASE_BUILD_OWNER_STDIN";

fn watch_base_build_owner(mut owner: impl std::io::Read, owner_lost: impl FnOnce()) {
    let mut byte = [0_u8; 1];
    loop {
        match owner.read(&mut byte) {
            Ok(0) => {
                owner_lost();
                return;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                owner_lost();
                return;
            }
            Ok(_) => {}
        }
    }
}

/// Installs the lifetime guard for a nested immutable Base staging index.
///
/// The parent holds the write side of stdin until the nested index exits. If
/// the parent disappears, EOF stops this process before it can keep indexing a
/// staging database that no surviving process can publish. The marker is
/// removed before CLI dispatch so model daemons spawned by this process do not
/// inherit the internal ownership contract.
pub fn install_base_build_owner_watchdog() {
    let marker = std::env::var_os(ENV_BASE_BUILD_OWNER_STDIN);
    if marker.is_none() {
        return;
    }
    std::env::remove_var(ENV_BASE_BUILD_OWNER_STDIN);
    if let Err(error) = std::thread::Builder::new()
        .name("greppy-base-build-owner".into())
        .spawn(|| {
            watch_base_build_owner(std::io::stdin(), || std::process::exit(73));
        })
    {
        eprintln!("greppy: cannot install immutable Base owner guard: {error}");
        std::process::exit(73);
    }
}

#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn base_build_owner_watchdog_descendant_probe() -> Option<u8> {
    std::env::var_os("GREPPY_TEST_BASE_OWNER_DESCENDANT_PROBE")
        .map(|_| u8::from(std::env::var_os(ENV_BASE_BUILD_OWNER_STDIN).is_some()))
}

#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn run_base_build_owner_watchdog_test_harness() -> Option<u8> {
    let hold_ms = std::env::var("GREPPY_TEST_BASE_OWNER_HOLD_MS")
        .ok()?
        .parse::<u64>()
        .ok()?;
    let descendant = std::process::Command::new(std::env::current_exe().ok()?)
        .env("GREPPY_TEST_BASE_OWNER_DESCENDANT_PROBE", "1")
        .env_remove("GREPPY_TEST_BASE_OWNER_HOLD_MS")
        .env_remove("GREPPY_TEST_BASE_OWNER_READY")
        .status()
        .ok()?;
    if !descendant.success() {
        return Some(74);
    }
    if let Some(ready) = std::env::var_os("GREPPY_TEST_BASE_OWNER_READY") {
        if std::fs::write(ready, format!("{}\n", std::process::id())).is_err() {
            return Some(74);
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(hold_ms));
    Some(0)
}

pub fn run_os(argv: Vec<std::ffi::OsString>) -> u8 {
    startup_trace("run_os.enter");
    // Hidden Landlock launcher (Linux only): the agent sandbox rewrites tool
    // spawns as `<exe> __agent-sandbox-landlock <spec> -- <real argv…>`. Intercept
    // before every other route — including grep-name argv0 and `-p` — so this
    // undocumented internal mode never collides with user-facing CLI surface.
    // The launcher itself refuses to run unless GREPPY_AGENT_RUN is set.
    #[cfg(target_os = "linux")]
    {
        if argv
            .get(1)
            .is_some_and(|t| t == greppy_agent::sandbox::LANDLOCK_LAUNCHER_ARG)
        {
            return greppy_agent::sandbox::run_landlock_launcher(&argv);
        }
    }

    // greppy's own Git, for machines without one: `greppy __git …`, or through
    // the `git` link an agent run offers to the programs it starts.
    let called_git = argv
        .first()
        .map(std::path::Path::new)
        .and_then(|program| program.file_stem())
        .is_some_and(|name| name == "git");
    if called_git {
        return greppy_git::run(argv.into_iter().skip(1)).clamp(0, 255) as u8;
    }
    if argv
        .get(1)
        .is_some_and(|word| word == greppy_git::BUILTIN_ARG)
    {
        return greppy_git::run(argv.into_iter().skip(2)).clamp(0, 255) as u8;
    }

    // Invoked THROUGH a grep/rg filesystem name (symlink or shim to the
    // greppy binary): the caller wanted that tool, verbatim — argv[1..]
    // must never be parsed as greppy subcommands (`rg index .` is a
    // ripgrep search for "index", not `greppy index`). Route the whole
    // tail straight into the passthrough with the matching placeholder.
    let argv0_base = argv
        .first()
        .map(std::path::Path::new)
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if matches!(
        argv0_base,
        "rg" | "ripgrep" | "grep" | "egrep" | "fgrep" | "rgrep"
    ) {
        let mut full: Vec<std::ffi::OsString> = Vec::with_capacity(argv.len() + 1);
        full.push(std::ffi::OsString::from("greppy"));
        full.push(std::ffi::OsString::from(argv0_base));
        full.extend_from_slice(&argv[1..]);
        return match dispatch_grep_os(&full) {
            Ok(code) => code.clamp(0, 255) as u8,
            Err(Error::Invalid(msg)) => {
                // Agent-facing terminal errors go to STDOUT: trace forensics
                // (2026-07-17) showed agents piping `2>/dev/null` and seeing
                // "(no output)" where the refusal explained the retry. Exit
                // code still signals failure to scripts.
                println!("{msg}");
                EXIT_USAGE
            }
            Err(other) => {
                println!("{other}");
                EXIT_IO
            }
        };
    }
    let argv = match take_max_ram_flag(argv) {
        Ok((argv, Some(raw))) => {
            std::env::set_var("GREPPY_MAX_RAM", raw);
            argv
        }
        Ok((argv, None)) => argv,
        Err(message) => {
            println!("{message}");
            return EXIT_USAGE;
        }
    };
    let argv = normalize_global_output_flags(argv);
    CLI_INVOCATION.with(|invocation| *invocation.borrow_mut() = argv.clone());
    // `greppy -p` and `greppy agent` are structured agent invocations. Intercept before
    // unknown-verb / grep-passthrough so `-p` never becomes a real-grep
    // pattern, and so grep flags like `-p` (Perl regex on GNU grep) still
    // work for non-leading positions via ordinary passthrough.
    if agent::is_agent_p_invocation(&argv) {
        return agent::run_agent_p(&argv);
    }
    let agent_help_in_agent_run =
        std::env::var_os(greppy_agent::AGENT_RUN_ENV).is_some() && agent_help_invocation(&argv);
    if agent::is_agent_tui_invocation(&argv)
        && !is_agent_admin_invocation(&argv)
        && !agent_help_in_agent_run
    {
        return agent::run_agent_tui(&argv);
    }
    if let Some(message) = unknown_verb_refusal(&argv) {
        println!("{message}");
        return EXIT_USAGE;
    }
    if is_grep_passthrough(&argv) {
        // argv[0] is the binary name; the rest are grep args. Build a
        // synthetic argv for the shared runner whose argv[0] is a
        // placeholder and argv[1..] are the user's (possibly non-UTF-8)
        // arguments. Greppy-owned global options are consumed before the
        // remaining arguments are forwarded verbatim.
        let mut full: Vec<std::ffi::OsString> = Vec::with_capacity(argv.len());
        full.push(std::ffi::OsString::from("greppy"));
        let rest = grep_passthrough_args(&argv);
        // Command discovery skips leading globals, but the child still needs
        // their root. Preserve it byte-for-byte until dispatch consumes it;
        // other leading globals retain their existing passthrough behavior.
        let mut prefix = argv[1..argv.len() - rest.len()].iter();
        while let Some(arg) = prefix.next() {
            if arg == "--root" {
                full.push(arg.clone());
                if let Some(value) = prefix.next() {
                    full.push(value.clone());
                }
            } else if arg.as_encoded_bytes().starts_with(b"--root=") {
                full.push(arg.clone());
            } else if matches!(
                arg.to_str(),
                Some("--device" | "--limit" | "--max" | "--max-bytes" | "--offset")
            ) {
                prefix.next();
            }
        }
        full.extend_from_slice(rest);
        return match dispatch_grep_os(&full) {
            Ok(code) => code.clamp(0, 255) as u8,
            Err(Error::Invalid(msg)) => {
                // Agent-facing terminal errors go to STDOUT: trace forensics
                // (2026-07-17) showed agents piping `2>/dev/null` and seeing
                // "(no output)" where the refusal explained the retry. Exit
                // code still signals failure to scripts.
                println!("{msg}");
                EXIT_USAGE
            }
            Err(other) => {
                println!("{other}");
                EXIT_IO
            }
        };
    }
    // Structured subcommand (or help/version): clap can parse it. Any
    // non-UTF-8 here is a genuine usage error for a structured command.
    // P3: a failed agent call must TEACH the correct retry in the same
    // output — one short error line plus the affected subcommand's usage,
    // never a multi-KB dump. Explicit --help/--version keep clap's output.
    startup_trace("run_os.clap_begin");
    let cli = match <Cli as Parser>::try_parse_from(argv.iter()) {
        Ok(cli) => {
            startup_trace("run_os.clap_ok");
            cli
        }
        Err(e) => {
            use clap::error::ErrorKind;
            if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) {
                if !help::print(&argv) {
                    let _ = e.print();
                }
                return 0;
            }
            let msg = e.to_string();
            let first = msg.lines().next().unwrap_or("invalid arguments");
            let sub = grep_passthrough_args(&argv)
                .first()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            // Browser commands may mutate a session or navigate a page. Never
            // guess away a rejected selector, flag or positional argument and
            // dispatch a different operation against the current session.
            if sub == "web" {
                if let Some(meant) = web::plain::argv_as_meant(&argv)
                    .filter(|meant| <Cli as Parser>::try_parse_from(meant.iter()).is_ok())
                {
                    return run_os(meant);
                }
                if let Some(stray) = first
                    .strip_prefix("error: unexpected argument '")
                    .and_then(|rest| rest.split('\'').next())
                {
                    if sub == "web"
                        && grep_passthrough_args(&argv)
                            .get(1)
                            .and_then(|arg| arg.to_str())
                            == Some("observe")
                        && !stray.starts_with('-')
                    {
                        println!(
                            "`web observe` accepts one optional QUERY; quote a selector containing spaces. \
                             No observation was run. Use `greppy web observe QUERY` for matching visible \
                             regions, or omit QUERY for the unfiltered page."
                        );
                    } else if sub == "web"
                        && grep_passthrough_args(&argv)
                            .get(1)
                            .and_then(|arg| arg.to_str())
                            == Some("wait")
                        && !stray.starts_with('-')
                    {
                        println!(
                            "`web wait` takes one QUERY or --url/--title; `text WORD` is two arguments. \
                             No wait was run. Use `greppy web wait 'text=WORD'` for exact text, \
                             `greppy web wait 'text~/WORD/i'` for partial text, or \
                             `greppy web wait --url '~/PATTERN/'` for a URL."
                        );
                    }
                }
                let missing = missing_arguments(&msg).join(", ");
                let refused = format!("{} {missing}", first.trim_start_matches("error: "));
                println!("invalid web arguments: {}", refused.trim_end());
                if let Some(usage) = msg
                    .lines()
                    .find(|line| line.trim_start().starts_with("Usage:"))
                {
                    println!("{}", usage.trim());
                }
                println!("no web operation was performed");
                return 64;
            }
            if sub == "expand"
                && unknown_flag_name(first)
                    .as_deref()
                    .is_some_and(|flag| matches!(flag, "--lines" | "--line"))
            {
                println!(
                    "`expand` prints a prepared evidence page; it does not accept a line range. \
                     Run `greppy expand ID --json` and follow `next.command` when another page exists. \
                     To read a source-file range instead, use `greppy read-file PATH --lines A:B`."
                );
                println!("usage: greppy expand ID [--json] [--root DIR]");
                return 64;
            }
            // read-file can open multiple files and return large payloads.
            // Dropping an unknown option can turn its value into another path
            // and read the preceding file without the requested bound.
            if sub == "read-file" {
                if let Some(unknown) = unknown_flag_name(first) {
                    println!("invalid read-file option `{unknown}`; no files were read");
                    if matches!(unknown.as_str(), "--head" | "--tail") {
                        println!(
                            "`--head` and `--tail` select symbol source with `greppy read SYMBOL`. For file lines, use `greppy read-file PATH --lines A:B`."
                        );
                    }
                    println!(
                        "usage: greppy read-file PATH [PATH …] [--lines A:B|--outline|--all] [--json]"
                    );
                    return 64;
                }
            }
            // A literal-search flag must never turn into a semantic query by
            // being dropped: that returns plausible but unrelated definitions.
            if sub == "search" && unknown_flag_name(first).as_deref() == Some("--fixed") {
                println!(
                    "`--fixed` requests literal text: use `greppy search-pattern TEXT --fixed` with the same text and path/root filters; no semantic search was performed"
                );
                return 64;
            }
            if let Some((reduced, stray)) = argv_without_stray_positional(
                &argv,
                first,
                // clap prints the real usage line in its own message, which
                // covers every command; the hand-written table does not.
                subcommand_usage(sub).or_else(|| {
                    msg.lines()
                        .find(|line| line.trim_start().starts_with("Usage:"))
                        .map(str::trim)
                }),
            ) {
                println!("note: `{sub}` takes no argument; ignoring `{stray}`");
                return run_os(reduced);
            }
            // A guessed flag is recoverable: drop it, say so, and answer the
            // question. Printing clap's `error:` line first would still read
            // as a failure to the agent, so the recovery happens before any
            // refusal is written.
            // ...but only when the flag was invented. A near-miss of a real
            // flag is a typo whose intent is known, and dropping it answers a
            // different question in silence: `--jsoon` dropped means a caller
            // who asked for JSON is handed text. A flag the subcommand does
            // list, yet clap rejects, was retired there -- also a refusal.
            // Both fall through to the usage path below, which names the
            // corrected invocation.
            let flag_kind = classify_unknown_flag(&argv, sub, first);
            if !matches!(
                flag_kind,
                Some(UnknownFlagKind::TypoOf) | Some(UnknownFlagKind::RetiredHere)
            ) {
                if let Some(reduced) = argv_without_unknown_flag(&argv, first) {
                    if let Some(unknown) = unknown_flag_name(first) {
                        // A bare "ignoring" line was overlooked in the v3
                        // bench; naming the real options makes the next
                        // call correct instead of repeating the guess.
                        println!(
                            "note: ignoring unknown option `{unknown}`: `{sub}` has no such option; answered without it"
                        );
                        if let Some(usage) = subcommand_usage(sub) {
                            println!("usage: {usage}");
                        }
                    }
                    return run_os(reduced);
                }
            }
            if let Some((reduced, stray)) = argv_with_stray_path_as_filter(&argv, first) {
                println!("note: `{stray}` is a path; using it as `--path {stray}`");
                return run_os(reduced);
            }
            // Refused because it narrows: name the spelling that does the job,
            // so the refusal still tells the caller exactly what to type.
            if let Some(unknown) = unknown_flag_name(first) {
                if let Some((_, spelling)) = NARROWING_GUESSES
                    .iter()
                    .find(|(guess, _)| *guess == unknown)
                {
                    println!("`{unknown}` narrows the result; this is spelled `{spelling}`");
                }
            }
            // STDOUT, not stderr: agents habitually append `2>/dev/null`,
            // and a usage lesson they never see teaches nothing (P3).
            if first.contains("required arguments were not provided") {
                let missing = missing_arguments(&msg);
                if missing.is_empty() {
                    println!("missing a required argument for `{sub}`");
                } else {
                    println!("missing for `{sub}`: {}", missing.join(", "));
                }
            } else if let Some(rest) = first.strip_prefix("error: invalid value ") {
                // clap already names the value and the slot it does not fit;
                // only the `error:` opening turns a usable hint into what an
                // agent reads as a dead end. The usage line follows below.
                println!("invalid value {rest}");
            } else if let Some(stray) = first
                .strip_prefix("error: unexpected argument '")
                .and_then(|rest| rest.split('\'').next())
            {
                // The usage line below already shows the shape that works;
                // leading with `error:` only tells the agent it failed.
                if sub == "path" && stray == "--code" {
                    println!(
                        "`path` prints the bounded call-site chain and does not accept `--code`; \
                         run it without `--code`, then use `greppy read SYMBOL` for a returned \
                         definition body"
                    );
                } else {
                    println!("`{stray}` does not fit `{sub}`");
                }
            } else {
                println!("{first}");
            }
            // clap reports a bundled short-flag mistake by its first letter
            // (`-gamma` becomes `-g`), which does not name what the caller
            // wrote. Print the argument verbatim so the refusal is actionable.
            if let Some(raw) = unabbreviated_invalid_argument(&argv, first) {
                println!(
                    "`{raw}` is not a flag, and a positional argument is a symbol name, never a \
                     path — the path filter is `--path`"
                );
            }
            // Skip greppy-owned global flags when picking the usage line:
            // agents habitually write `greppy --root . read ...`, and argv[1]
            // is then "--root", which used to fall through to the generic
            // command list instead of the read usage (trace forensics
            // 2026-07-17: 13/24 calls in one run were flag guesses that the
            // generic list did nothing to correct).

            // `greppy edit text-cas …`: clap can only say the subcommand is
            // unknown. The caller's intent is known exactly, so name the
            // spelling that does the work.
            if let Some(corrected) = closest_valid_invocation(&argv, sub, &msg) {
                println!("{corrected}");
            }
            // clap prints the real usage line for every command; the
            // hand-written table does not know `read-file`, `read-smart` or
            // `bash-smart` and sent them to a generic list that does not even
            // mention them -- a dead end where a usage line belonged.
            let clap_usage = msg
                .lines()
                .find(|line| line.trim_start().starts_with("Usage:"))
                .map(|line| line.trim().trim_start_matches("Usage:").trim());
            let usage = if sub == "web" {
                // Nested session/tab commands need their own grammar, not
                // the top-level browser command list.
                clap_usage.or_else(|| subcommand_usage(sub))
            } else {
                subcommand_usage(sub).or(clap_usage)
            };
            if let Some(usage) = usage {
                println!("usage: {usage}");
            } else {
                println!(
                    "usage: greppy <command> --help  (commands: index, trial, who-calls, callees, \
                     impact, brief, search, search-symbol, search-pattern, \
                     path, index status)"
                );
            }
            return EXIT_USAGE;
        }
    };
    // A delegated Base index must retain its staging independently of the
    // parent before cache maintenance or any writes can begin. Missing/reaped
    // staging is a refusal, never a request to recreate its ownership marker.
    let _base_build_staging_leases =
        match greppy_core::cache::retain_base_build_staging_leases_from_env() {
            Ok(leases) => leases,
            Err(error) => {
                eprintln!(
                    "greppy: cannot retain Base build staging: {error}; retry the Base build from its parent command"
                );
                return 73;
            }
        };
    // Only a successfully parsed command may perform cache maintenance.
    // Help, version and refused usage must not create gc.state/lock files or
    // reclaim unrelated caches while the user is asking how to configure them.
    // Passthrough already returned above. Agent children retain their scoped
    // store permissions; trial and web doctor remain facts-only.
    let skip_gc = is_trial_invocation(&argv)
        || is_web_doctor_invocation(&argv)
        || command_skips_automatic_cache_maintenance(cli.command.as_ref())
        || std::env::var_os(greppy_agent::AGENT_RUN_ENV).is_some();
    startup_trace(if skip_gc {
        "run_os.gc_skipped"
    } else {
        "run_os.gc_begin"
    });
    if !skip_gc {
        maybe_run_store_cleanup(peek_root_arg(&argv).as_deref());
        startup_trace("run_os.gc_end");
    }
    dispatch_to_code(cli)
}

/// clap prints `unexpected argument '-g' found` for `-gamma`, because it reads
/// a leading single dash as bundled short flags. Recover the token the caller
/// actually typed so the refusal names it.
fn unabbreviated_invalid_argument(argv: &[std::ffi::OsString], first_line: &str) -> Option<String> {
    let mut parts = first_line.split('\'');
    parts.next()?;
    let reported = parts.next()?;
    if reported.len() < 2 || !reported.starts_with('-') {
        return None;
    }
    argv.iter()
        .skip(1)
        .map(|token| token.to_string_lossy().into_owned())
        .find(|token| token.starts_with(reported) && token != reported)
}

fn normalize_global_output_flags(mut argv: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let Some(subcommand_index) = argv.iter().enumerate().skip(1).find_map(|(index, token)| {
        token
            .to_str()
            .is_some_and(|token| SUBCOMMANDS.contains(&token))
            .then_some(index)
    }) else {
        return argv;
    };
    let mut moved = Vec::new();
    let mut indexes = (1..subcommand_index)
        .filter(|&index| matches!(argv[index].to_str(), Some("--json" | "--code" | "--all")))
        .collect::<Vec<_>>();
    for index in indexes.drain(..).rev() {
        moved.push(argv.remove(index));
    }
    moved.reverse();
    let Some(new_subcommand_index) = argv.iter().position(|token| {
        token
            .to_str()
            .is_some_and(|token| SUBCOMMANDS.contains(&token))
    }) else {
        return argv;
    };
    for (offset, token) in moved.into_iter().enumerate() {
        argv.insert(new_subcommand_index + 1 + offset, token);
    }
    argv
}

fn levenshtein(left: &str, right: &str) -> usize {
    let mut previous = (0..=right.chars().count()).collect::<Vec<_>>();
    for (left_index, left_char) in left.chars().enumerate() {
        let mut current = vec![left_index + 1];
        for (right_index, right_char) in right.chars().enumerate() {
            current.push(
                (current[right_index] + 1)
                    .min(previous[right_index + 1] + 1)
                    .min(previous[right_index] + usize::from(left_char != right_char)),
            );
        }
        previous = current;
    }
    previous.last().copied().unwrap_or(0)
}

fn shell_quote_cli(value: &str) -> String {
    if value
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || "-._/:".contains(character))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

const SEARCH_KINDS: &[&str] = &[
    "function",
    "method",
    "class",
    "struct",
    "enum",
    "trait",
    "interface",
    "type",
];

/// A guessed domain kind is still evidence about the query, but not about the
/// language-neutral index vocabulary. Dropping only the filter preserves the
/// search while naming exactly what was ignored and how to spell a narrower one.
fn effective_search_kind(kind: Option<String>, json: bool) -> Option<String> {
    let requested = kind?;
    let normalized = requested.to_ascii_lowercase();
    if SEARCH_KINDS.contains(&normalized.as_str()) {
        return Some(normalized);
    }
    let message = format!(
        "note: ignored unknown --kind value `{requested}`; searching without a kind filter. valid values: {}",
        SEARCH_KINDS.join(", ")
    );
    if json {
        eprintln!("{message}");
    } else {
        println!("{message}");
    }
    None
}

/// One-line usage per agent-facing subcommand, printed after a short arg
/// error so the failed call carries the correct retry (P3: every failure
/// costs the agent a turn of thinking plus a tool call).
fn subcommand_usage(sub: &str) -> Option<&'static str> {
    Some(match sub {
        "who-calls" => {
            "greppy who-calls SYMBOL [SYMBOL ...] [--path PATH] [--code] [--json] [--all] [--root DIR]"
        }
        "callees" => {
            "greppy callees SYMBOL [SYMBOL ...] [--path PATH] [--code] [--json] [--all] [--root DIR]"
        }
        "impact" => {
            "greppy impact SYMBOL [--direction incoming|outgoing] [--depth N] [--json] [--root DIR]"
        }
        "brief" => "greppy brief SYMBOL [--path PATH] [--json] [--root DIR]",
        "read" => {
            "greppy read SYMBOL|FILE [--lines A:B] [--head M] [--tail N] [--handle] [--code] [--path PATH] [--root DIR]"
        }
        "replace" => "greppy replace S [NEW] [--body] [--dry-run] [--verify]",
        "replace-text" => {
            "greppy replace-text F OLD [NEW] [--expect N] [--regex] [--dry-run] [--verify]"
        }
        "replace-lines" => "greppy replace-lines F A:B [NEW] [--dry-run] [--verify]",
        "replace-span" => "greppy replace-span H [NEW] [--dry-run] [--verify]",
        "write" => "greppy write PATH [NEW] [--dry-run] [--verify]",
        "delete" => "greppy delete S [--dry-run] [--verify]",
        "delete-lines" => "greppy delete-lines F A:B [--dry-run] [--verify]",
        "insert-lines" => "greppy insert-lines F N [NEW] [--dry-run] [--verify]",
        "rename" => "greppy rename S NAME [--dry-run] [--verify]",
        "undo" => "greppy undo [ID] [--dry-run] [--verify]",
        "patch" => "greppy patch [DIFF] [--dry-run] [--verify]",
        "expand" => "greppy expand ID [--json] [--root DIR]",
        "search" => {
            "greppy search WHAT IT DOES [--kind function|method|class|struct|enum|trait|interface|type] [--code] [--all] [--json] [--root DIR]"
        }
        "context" => "greppy context \"QUERY\" [--root DIR]",
        "search-pattern" => {
            "greppy search-pattern REGEX [--fixed] [-i] [-A N] [-B N] [-C N] [--kind function|method|class|struct|enum|trait|interface|type] [--path PATH] [--code] [--all] [--json] [--root DIR]"
        }
        "search-symbol" => {
            "greppy search-symbol NAME [--kind function|method|class|struct|enum|trait|interface|type] [--code] [--all] [--json] [--root DIR]"
        }
        "path" => "greppy path --from SYMBOL --to SYMBOL [--root DIR]",
        "index" => "greppy index PATH [--device auto|cpu|metal|cuda]",
        "where-am-i" => "greppy where-am-i [--json] [--root DIR]",
        "prompt" => "greppy prompt [--external] [--json]",
        "trial" => {
            "greppy trial --root DIR --question QUESTION --check who-calls --symbol SYMBOL \
             --expect TEXT [--forbid TEXT] --runner pi --provider NAME --model ID"
        }
        "cache" => "greppy cache status|gc|clear [--json|--dry-run|--all --yes] [--root DIR]",
        "web" => {
            "greppy web status|doctor|session|run|observe|screenshot|search|read|research|artifacts [--json]"
        }
        "desktop" => "greppy desktop status|snapshot|click|type|screenshot [--json]",
        "capabilities" => "greppy capabilities enable|show web|desktop",
        "mcp" => "greppy mcp list|describe|call|add|remove",
        "delivery" => "greppy delivery list|show|accept|reject|export [ID]",
        _ => return None,
    })
}

/// Run manifest-verified, cross-process-throttled maintenance under Greppy's
/// data root. Fully best-effort: any failure is swallowed, and the current
/// workspace is excluded in addition to being protected by its lifecycle
/// lease.
///
/// TTL comes from `GREPPY_STORE_TTL_DAYS` (default 14 days; `0` disables only
/// age-based eviction, not the independent quota) — see
/// [`greppy_core::workspace::store_ttl_secs`].
pub fn maybe_run_store_cleanup(root: Option<&str>) {
    // Agent tool children only have write access to their own store + lock
    // namespace (WP21). GC touches trash/ and other workspaces — skip entirely
    // while GREPPY_AGENT_RUN is set (also gated at the run_os call site).
    if std::env::var_os(greppy_agent::AGENT_RUN_ENV).is_some() {
        return;
    }
    let effective = resolve_root(root).ok();
    if greppy_core::cache::maybe_gc(effective.as_deref()).is_ok_and(|report| !report.throttled) {
        cleanup_verified_legacy_trash();
        cleanup_expired_legacy_entries(
            effective.as_deref(),
            greppy_core::cache::GcPolicy::from_env().ttl,
        );
        prune_expired_evidence_packs();
    }
}

fn command_skips_automatic_cache_maintenance(command: Option<&Command>) -> bool {
    match command {
        // These commands do not need a graph. In particular, a missing file
        // must be diagnosed before unrelated cache maintenance can do writes.
        Some(
            Command::Prompt { .. }
            | Command::Mcp { .. }
            | Command::Delivery { .. }
            | Command::ReadFile { .. }
            | Command::Cache { .. }
            | Command::ReplaceText { .. }
            | Command::ReplaceLines { .. }
            | Command::ReplaceSpan { .. }
            | Command::Write { .. }
            | Command::DeleteLines { .. }
            | Command::InsertLines { .. }
            | Command::Patch { .. }
            | Command::Undo { .. },
        ) => true,
        Some(Command::Index { path, .. }) if path.as_deref() == Some("status") => true,
        Some(Command::Expand { id: Some(id), .. }) if id.starts_with("agent-output-") => true,
        #[cfg(feature = "bash-smart")]
        Some(Command::BashSmart { .. }) => true,
        _ => false,
    }
}

#[test]
fn literal_edits_skip_unrelated_startup_maintenance() {
    for args in [
        vec!["greppy", "replace-lines", "note.md", "1:1", "new"],
        vec!["greppy", "replace-text", "note.md", "old", "new"],
        vec!["greppy", "insert-lines", "note.md", "1", "new"],
        vec!["greppy", "delete-lines", "note.md", "1:1"],
        vec!["greppy", "write", "note.md", "new"],
        vec!["greppy", "patch"],
        vec!["greppy", "undo"],
    ] {
        let cli = Cli::try_parse_from(args).unwrap();
        assert!(command_skips_automatic_cache_maintenance(
            cli.command.as_ref()
        ));
    }
    let cli = Cli::try_parse_from(["greppy", "replace", "some_symbol", "new"]).unwrap();
    assert!(!command_skips_automatic_cache_maintenance(
        cli.command.as_ref()
    ));
}

#[test]
fn prompt_export_skips_unrelated_startup_maintenance() {
    for args in [
        vec!["greppy", "prompt"],
        vec!["greppy", "prompt", "--external", "--json"],
    ] {
        let cli = Cli::try_parse_from(args).unwrap();
        assert!(command_skips_automatic_cache_maintenance(
            cli.command.as_ref()
        ));
    }
}

fn prune_expired_evidence_packs_in_existing_store(path: &std::path::Path, now: u64) -> usize {
    // Best-effort housekeeping must never create or migrate a graph, or wait
    // behind a SQLite writer. The lifecycle and writer leases are held by the
    // caller; only expired output records are eligible for this connection.
    let Ok(connection) =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
    else {
        return 0;
    };
    if connection.busy_timeout(std::time::Duration::ZERO).is_err()
        || connection
            .pragma_update(None, "foreign_keys", true)
            .is_err()
    {
        return 0;
    }
    let expired = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM expand_packs WHERE expires_at <= ?1 LIMIT 1)",
        [now as i64],
        |row| row.get::<_, bool>(0),
    );
    if !matches!(expired, Ok(true)) {
        return 0;
    }
    connection
        .execute(
            "DELETE FROM expand_packs WHERE expires_at <= ?1",
            [now as i64],
        )
        .unwrap_or(0)
}

fn prune_expired_evidence_packs() {
    let Ok(status) = greppy_core::cache::cache_status() else {
        return;
    };
    for entry in status
        .entries
        .into_iter()
        .filter(|entry| entry.kind == "workspace" && !entry.locked && !entry.orphaned)
    {
        let Some(root) = entry.workspace_root else {
            continue;
        };
        let Ok(Some(_lifecycle)) = greppy_core::cache::acquire_workspace_lifecycle(
            &root,
            greppy_core::cache::LockMode::Shared,
            true,
        ) else {
            continue;
        };
        let path = entry.path.join("graph.db");
        let Ok(_writer) = greppy_freshness::try_acquire(&path) else {
            continue;
        };
        let _ = prune_expired_evidence_packs_in_existing_store(&path, unix_now_secs_cli());
    }
}

fn dispatch_cache(command: CacheCommand, root: Option<&str>) -> Result<i32> {
    match command {
        CacheCommand::Status { json } => {
            let current = resolve_root(root).ok();
            if let Some(current) = current.as_deref() {
                greppy_core::cache::touch_last_used_dir(&greppy_core::cache::workspace_store_dir(
                    current,
                ));
            }
            let mut status = greppy_core::cache::cache_status()
                .map_err(|error| Error::io("read cache status", error))?;
            let policy = greppy_core::cache::GcPolicy::from_env();
            let legacy = verified_legacy_cache_entries();
            for entry in &legacy {
                status.unmanaged.retain(|path| path != &entry.path);
                status.unmanaged_bytes = status.unmanaged_bytes.saturating_sub(entry.bytes);
                status.managed_bytes = status.managed_bytes.saturating_add(entry.bytes);
                if entry.locked {
                    status.locked_bytes = status.locked_bytes.saturating_add(entry.bytes);
                }
            }
            let mut entries = status
                .entries
                .iter()
                .map(|entry| {
                    let freshness = if entry.orphaned {
                        "cold"
                    } else if entry.kind != "workspace" {
                        "unknown"
                    } else if entry.workspace_root.as_deref() == current.as_deref() {
                        current_cache_freshness(entry.workspace_root.as_deref())
                    } else {
                        "unknown"
                    };
                    serde_json::json!({
                        "kind": entry.kind,
                        "id": entry.id,
                        "path": entry.path,
                        "workspace_root": entry.workspace_root,
                        "bytes": entry.bytes,
                        "last_used_unix_secs": entry.last_used_unix_secs,
                        "locked": entry.locked,
                        "orphaned": entry.orphaned,
                        "freshness": freshness,
                    })
                })
                .collect::<Vec<_>>();
            entries.extend(legacy.iter().map(|entry| {
                serde_json::json!({
                    "kind": "legacy-workspace",
                    "id": greppy_core::workspace::workspace_hash(&entry.root),
                    "path": entry.path,
                    "workspace_root": entry.root,
                    "bytes": entry.bytes,
                    "last_used_unix_secs": entry.last_used_unix_secs,
                    "locked": entry.locked,
                    "orphaned": !entry.root.exists(),
                    "freshness": if entry.root.exists() { "drift" } else { "cold" },
                })
            }));
            let value = serde_json::json!({
                "data_root": status.data_root,
                "managed_bytes": status.managed_bytes,
                "unmanaged_bytes": status.unmanaged_bytes,
                "locked_bytes": status.locked_bytes,
                "quota_bytes": policy.high_water_bytes,
                "low_water_bytes": policy.low_water_bytes,
                "ttl_secs": policy.ttl.as_secs(),
                "entries": entries,
                "unmanaged": status.unmanaged,
            });
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&value).map_err(|error| Error::Invalid(
                        format!("serialize cache status: {error}")
                    ))?
                );
            } else {
                println!("cache root: {}", status.data_root.display());
                println!(
                    "managed: {} bytes; locked: {} bytes; unmanaged: {} bytes; quota: {} bytes",
                    status.managed_bytes,
                    status.locked_bytes,
                    status.unmanaged_bytes,
                    policy.high_water_bytes
                );
                for entry in value["entries"].as_array().into_iter().flatten() {
                    println!(
                        "{} {} {} bytes last_used={} locked={} orphaned={} freshness={}",
                        entry["kind"].as_str().unwrap_or("unknown"),
                        entry["path"].as_str().unwrap_or("?"),
                        entry["bytes"].as_u64().unwrap_or(0),
                        entry["last_used_unix_secs"].as_u64().unwrap_or(0),
                        entry["locked"].as_bool().unwrap_or(false),
                        entry["orphaned"].as_bool().unwrap_or(false),
                        entry["freshness"].as_str().unwrap_or("unknown")
                    );
                }
                for path in &status.unmanaged {
                    println!("unmanaged {}", path.display());
                }
            }
            Ok(0)
        }
        CacheCommand::Gc { dry_run, json } => {
            let current = resolve_root(root).ok();
            let policy = greppy_core::cache::GcPolicy::from_env();
            let mut report = greppy_core::cache::run_gc(&policy, dry_run, current.as_deref())
                .map_err(|error| Error::io("run cache GC", error))?;
            if !dry_run {
                cleanup_verified_legacy_trash();
            }
            let now = unix_now_secs_cli();
            for entry in verified_legacy_cache_entries() {
                if current.as_deref() == Some(entry.root.as_path()) {
                    continue;
                }
                let age = now.saturating_sub(entry.last_used_unix_secs);
                if policy.ttl.is_zero() || age <= policy.ttl.as_secs() {
                    continue;
                }
                report.scanned_bytes = report.scanned_bytes.saturating_add(entry.bytes);
                if entry.locked {
                    report.locked_bytes = report.locked_bytes.saturating_add(entry.bytes);
                    report.skipped_locked.push(entry.path);
                } else if dry_run || remove_verified_legacy_entry(&entry) {
                    report.removed_bytes = report.removed_bytes.saturating_add(entry.bytes);
                    report.removed.push(entry.path);
                }
            }
            print_gc_report(&report, json)?;
            Ok(if report.locked_bytes > 0 {
                EXIT_TEMPFAIL as i32
            } else {
                0
            })
        }
        CacheCommand::Clear { all, yes } => {
            if !yes {
                return Err(Error::Invalid(
                    "cache clear requires --yes; no cache data was removed".into(),
                ));
            }
            if all && root.is_some() {
                return Err(Error::Invalid(
                    "cache clear accepts either --all or --root DIR, not both".into(),
                ));
            }
            let target = if all {
                None
            } else {
                let raw = root.ok_or_else(|| {
                    Error::Invalid("cache clear requires --root DIR or --all".into())
                })?;
                Some(resolve_root(Some(raw))?)
            };
            let mut report = greppy_core::cache::clear_cache(target.as_deref())
                .map_err(|error| Error::io("clear cache", error))?;
            if let Some(root) = target.as_deref() {
                let repository_identity = crate::store_cow::canonical_repository_identity(root)?;
                let base_report = greppy_core::cache::clear_agent_bases(&repository_identity)
                    .map_err(|error| Error::io("clear shared agent Base stores", error))?;
                report.scanned_bytes = report
                    .scanned_bytes
                    .saturating_add(base_report.scanned_bytes);
                report.removed_bytes = report
                    .removed_bytes
                    .saturating_add(base_report.removed_bytes);
                report.locked_bytes = report.locked_bytes.saturating_add(base_report.locked_bytes);
                report.removed.extend(base_report.removed);
                report.skipped_locked.extend(base_report.skipped_locked);
            }
            cleanup_verified_legacy_trash();
            for entry in verified_legacy_cache_entries() {
                if target.as_deref().is_some_and(|root| root != entry.root) {
                    continue;
                }
                report.scanned_bytes = report.scanned_bytes.saturating_add(entry.bytes);
                if entry.locked {
                    report.locked_bytes = report.locked_bytes.saturating_add(entry.bytes);
                    report.skipped_locked.push(entry.path);
                } else if remove_verified_legacy_entry(&entry) {
                    report.removed_bytes = report.removed_bytes.saturating_add(entry.bytes);
                    report.removed.push(entry.path);
                }
            }
            print_gc_report(&report, false)?;
            Ok(if report.locked_bytes > 0 {
                EXIT_TEMPFAIL as i32
            } else {
                0
            })
        }
    }
}

fn current_cache_freshness(root: Option<&std::path::Path>) -> &'static str {
    let Some(root) = root else { return "unknown" };
    let path = workspace_locator::store_path(root);
    let store = match greppy_store::Store::open_with(&path, greppy_store::OpenOptions::read_only())
    {
        Ok(store) => store,
        Err(_) => return "failed",
    };
    let project = workspace_locator::project_identity(root);
    match greppy_freshness::check_files(
        &store,
        root,
        &project,
        std::time::Duration::from_millis(200),
    ) {
        Ok(state) => match state.outcome {
            greppy_freshness::FreshnessOutcome::Fresh => "fresh",
            greppy_freshness::FreshnessOutcome::Stale { .. }
            | greppy_freshness::FreshnessOutcome::RootMismatch => "drift",
            greppy_freshness::FreshnessOutcome::Cold => "cold",
            greppy_freshness::FreshnessOutcome::Unknown { .. } => "unknown",
        },
        Err(_) => "failed",
    }
}

/// Best-effort peek of a leading global `--root <val>` / `--root=<val>`
/// from raw argv, BEFORE clap parses it, so the store-eviction pass can
/// protect the store this invocation is actually about to use. Non-UTF-8
/// or absent values yield `None` (fall back to cwd resolution).
fn peek_root_arg(argv: &[std::ffi::OsString]) -> Option<String> {
    let mut i = 1; // skip argv[0]
    while i < argv.len() {
        let s = argv[i].to_str()?;
        if let Some(v) = s.strip_prefix("--root=") {
            return (!v.is_empty()).then(|| v.to_string());
        }
        if s == "--root" {
            return argv.get(i + 1).and_then(|v| v.to_str()).map(String::from);
        }
        // `--root` may also follow the subcommand (clap global arg); keep
        // scanning the whole argv — values of OTHER flags could false-match
        // only if a flag literally takes the value `--root`, which none do.
        i += 1;
    }
    None
}

/// Trial arms own their complete cache/config namespace. Skip the normal
/// structured-command cache maintenance pass so the parent process cannot
/// touch an ambient Greppy store before those namespaces are installed.
fn first_structured_verb(argv: &[std::ffi::OsString]) -> Option<&std::ffi::OsStr> {
    let mut i = 1;
    while i < argv.len() {
        let token = &argv[i];
        if token == "--root" || token == "--device" {
            i += 2;
            continue;
        }
        let token_lossy = token.to_string_lossy();
        if token_lossy.starts_with("--root=")
            || token_lossy.starts_with("--device=")
            || token == "--no-gpu"
        {
            i += 1;
            continue;
        }
        return Some(token.as_os_str());
    }
    None
}

fn is_trial_invocation(argv: &[std::ffi::OsString]) -> bool {
    first_structured_verb(argv).is_some_and(|verb| verb == "trial")
}

fn is_web_doctor_invocation(argv: &[std::ffi::OsString]) -> bool {
    let mut i = 1;
    let mut seen_web = false;
    while i < argv.len() {
        let token = &argv[i];
        if token == "--root" || token == "--device" {
            i += 2;
            continue;
        }
        let token_lossy = token.to_string_lossy();
        if token_lossy.starts_with("--root=")
            || token_lossy.starts_with("--device=")
            || token == "--no-gpu"
            || token_lossy.starts_with("--")
        {
            i += 1;
            continue;
        }
        if !seen_web {
            if token == "web" {
                seen_web = true;
                i += 1;
                continue;
            }
            return false;
        }
        return token == "doctor";
    }
    false
}

/// Decide whether `argv` (including argv[0]) is a bare `grep`
/// passthrough rather than a recognised structured subcommand.
///
/// We skip a leading global `--root <val>` / `--root=<val>` and top-level
/// help/version requests (which clap handles), then look at the
/// first remaining token:
/// * If it equals a recognised subcommand name → NOT a passthrough.
/// * Otherwise (a flag like `-R`, a pattern, or nothing) → passthrough.
fn is_grep_passthrough(argv: &[std::ffi::OsString]) -> bool {
    let mut i = 1; // skip argv[0]
    while i < argv.len() {
        let tok = &argv[i];
        // Long help/version requests are Greppy commands. Short `-h` is also
        // grep's no-filename flag, so it is Greppy help only when used alone.
        if tok == "--help" || tok == "--version" || tok == "-V" || (tok == "-h" && argv.len() == 2)
        {
            return false;
        }
        // Global `--root` may precede the subcommand; skip it (and its
        // value) so we can inspect the real first token.
        if tok == "--root" {
            i += 2; // skip flag + value
            continue;
        }
        if tok.to_string_lossy().starts_with("--root=") {
            i += 1;
            continue;
        }
        if tok == "--device"
            || tok == "--limit"
            || tok == "--max"
            || tok == "--max-bytes"
            || tok == "--offset"
        {
            i += 2;
            continue;
        }
        let token_lossy = tok.to_string_lossy();
        if token_lossy.starts_with("--device=")
            || token_lossy.starts_with("--limit=")
            || token_lossy.starts_with("--max=")
            || token_lossy.starts_with("--max-bytes=")
            || token_lossy.starts_with("--offset=")
            || tok == "--no-gpu"
            || tok == "--diagnostics"
        {
            i += 1;
            continue;
        }
        // First non-skipped token. If it names a subcommand, defer to
        // clap; otherwise it's a grep passthrough.
        return match tok.to_str() {
            Some(s) => !SUBCOMMANDS.contains(&s),
            // A non-UTF-8 first token can never be a subcommand name, so
            // it is unambiguously a grep passthrough.
            None => true,
        };
    }
    // No tokens at all → not a passthrough (clap prints help).
    false
}

/// `--max-ram` is the whole host, with the same K/M/G suffixes as `GREPPY_MAX_RAM`.
pub fn parse_max_ram_flag(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let (number, shift) = if raw.len() > 1 && raw.ends_with(|ch: char| matches!(ch, 'G' | 'g')) {
        (&raw[..raw.len() - 1], 30u32)
    } else if raw.len() > 1 && raw.ends_with(|ch: char| matches!(ch, 'M' | 'm')) {
        (&raw[..raw.len() - 1], 20u32)
    } else if raw.len() > 1 && raw.ends_with(|ch: char| matches!(ch, 'K' | 'k')) {
        (&raw[..raw.len() - 1], 10u32)
    } else {
        (raw, 0u32)
    };
    let number: u64 = number.trim().parse().ok()?;
    number.checked_shl(shift)
}

pub fn take_max_ram_flag(
    argv: Vec<std::ffi::OsString>,
) -> std::result::Result<(Vec<std::ffi::OsString>, Option<String>), String> {
    let mut kept = Vec::with_capacity(argv.len());
    let mut raw = None;
    let mut args = argv.into_iter();
    while let Some(arg) = args.next() {
        let text = arg.to_string_lossy();
        if text == "--" {
            kept.push(arg);
            kept.extend(args);
            break;
        }
        if text == "--max-ram" {
            let Some(next) = args.next() else {
                return Err("--max-ram requires a size such as 4G".into());
            };
            let value = next.to_string_lossy().into_owned();
            if parse_max_ram_flag(&value).is_none() {
                return Err(format!(
                    "--max-ram expects a byte count such as 4G, 4096M, or 4294967296, not {value}"
                ));
            }
            raw = Some(value);
            continue;
        }
        if let Some(value) = text.strip_prefix("--max-ram=") {
            if parse_max_ram_flag(value).is_none() {
                return Err(format!(
                    "--max-ram expects a byte count such as 4G, 4096M, or 4294967296, not {value}"
                ));
            }
            raw = Some(value.to_owned());
            continue;
        }
        kept.push(arg);
    }
    Ok((kept, raw))
}

#[cfg(test)]
mod max_ram_flag_tests {
    use super::{parse_max_ram_flag, take_max_ram_flag, Cli};
    use clap::Parser;
    use std::ffi::OsString;

    #[test]
    fn max_ram_is_removed_before_clap_and_documented() {
        assert_eq!(parse_max_ram_flag("4G"), Some(4 * 1024 * 1024 * 1024));
        assert_eq!(parse_max_ram_flag("4096M"), Some(4 * 1024 * 1024 * 1024));
        assert!(parse_max_ram_flag("nope").is_none());
        let argv = [
            "greppy",
            "--max-ram",
            "4G",
            "web",
            "read",
            "https://example.com",
        ]
        .map(OsString::from)
        .to_vec();
        let (kept, raw) = take_max_ram_flag(argv).unwrap();
        assert_eq!(raw.as_deref(), Some("4G"));
        assert_eq!(
            kept,
            ["greppy", "web", "read", "https://example.com"].map(OsString::from)
        );
        assert!(take_max_ram_flag(vec![
            OsString::from("greppy"),
            OsString::from("--max-ram=nope")
        ])
        .is_err());
        let help = std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                Cli::try_parse_from(["greppy", "--help"])
                    .unwrap_err()
                    .to_string()
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(help.contains("--max-ram"), "{help}");
    }
}

/// Dispatch a parsed CLI to the correct handler. Returns the desired exit
/// code. Use `dispatch_to_code` to run the dispatcher and translate the
/// result into a `u8` exit code for `ExitCode::from`.
pub fn dispatch(cli: Cli) -> Result<i32> {
    let _query_progress = query_progress::for_command(cli.command.as_ref(), cli.root.as_deref());
    // If a recognised subcommand matched, dispatch it. Otherwise treat
    // the trailing args as a `grep` passthrough. This makes both
    //   greppy grep -R foo .
    // and
    //   greppy -R foo .
    // work — the latter being a common agent invocation pattern.
    // The global `--root` (RV-006) is threaded down to every command so
    // index and the query subcommands share one root-resolution path.
    let root = cli.root.clone();
    let device = cli.device.clone();
    let no_gpu = cli.no_gpu;
    if cli.limit == Some(0) {
        return Err(Error::Invalid("--limit/--max must be at least 1".into()));
    }
    if let Some(Command::Web { command }) = cli.command.as_ref() {
        web::validate_output_budget(command, cli.max_bytes)?;
    } else if cli.max_bytes == Some(0) {
        return Err(Error::Invalid("--max-bytes must be at least 1".into()));
    }
    set_cli_result_window(cli.limit, cli.offset);
    set_cli_max_bytes(cli.max_bytes);
    set_cli_json_output(command_requests_json(cli.command.as_ref()));
    let configured_device = device.clone().or_else(|| env_nonempty(ENV_DEVICE));
    if !no_gpu {
        configure_explicit_cuda_device(configured_device.as_deref())?;
    }
    set_cli_inference_override(device.clone(), no_gpu);
    if let Some(cmd) = cli.command {
        return dispatch_subcommand(cmd, root.as_deref(), device.as_deref(), no_gpu);
    }
    if !cli.passthrough.is_empty() {
        return dispatch_grep(&cli.passthrough);
    }
    // No subcommand and no pattern: a usage MISTAKE (often an agent's).
    // Print a compact cheat sheet, not the 2.5KB curated help — mid-task
    // token bombs teach nothing (P3). `--help` still prints everything.
    println!("usage: greppy PATTERN [FILES..]        (real-grep passthrough)");
    println!("   or: greppy <command> [--root DIR]   commands:");
    println!("       index PATH  who-calls S   callees S");
    println!("       trial --root DIR --question Q --check who-calls --symbol S ...");
    println!("       references S (who depends on S)   impact S [--direction incoming|outgoing]");
    println!("       brief S   search WHAT IT DOES");
    println!("       search-symbol NAME   search-pattern REGEX");
    println!("       index status   (--help for full details)");
    Ok(EXIT_USAGE as i32)
}

fn configure_explicit_cuda_device(device: Option<&str>) -> Result<()> {
    let policy = greppy_embed_native::InferencePolicy::from_selector(device, false)
        .map_err(|error| Error::Invalid(error.to_string()))?;
    let Some(index) = policy.cuda_device_index else {
        return Ok(());
    };
    let index = index.to_string();
    // SAFETY: dispatch applies the global inference policy before spawning
    // daemon/client threads; no concurrent environment access has begun.
    unsafe {
        std::env::set_var(ENV_EMBED_CUDA_DEVICE, &index);
        std::env::set_var(ENV_QWEN_CUDA_DEVICE, index);
    }
    Ok(())
}

fn is_agent_admin_invocation(argv: &[std::ffi::OsString]) -> bool {
    let rest = grep_passthrough_args(argv);
    rest.first().is_some_and(|token| token == "agent")
        && rest.get(1).is_some_and(|token| {
            token == "apply"
                || token == "sessions"
                || token == "status"
                || token == "send"
                || token == "attach"
                || token == "interrupt"
                || token == "quit"
        })
}

fn agent_help_invocation(argv: &[std::ffi::OsString]) -> bool {
    let rest = grep_passthrough_args(argv);
    let Some(args) = rest
        .iter()
        .map(|value| value.to_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    greppy_agent::greppy_env::agent_help_invocation(&args)
}

fn dispatch_agent_admin(command: AgentCommand, root: Option<&str>) -> Result<i32> {
    match command {
        AgentCommand::Sessions { command } => agent_sessions::run(command, root),
        AgentCommand::Status { id, json } => agent_clients::status(&id, json, root),
        AgentCommand::Send {
            id,
            text,
            wait,
            json,
            source,
        } => agent_clients::send(&id, &text, wait, json, &source, root),
        AgentCommand::Attach {
            id,
            json,
            since_start,
        } => agent_clients::attach(&id, json, since_start, root),
        AgentCommand::Interrupt { id, json } => agent_clients::interrupt(&id, json, root),
        AgentCommand::Quit { id, json } => agent_clients::quit(&id, json, root),
        AgentCommand::Apply { ref_name } => {
            let target = match root {
                Some(path) => std::path::PathBuf::from(path),
                None => std::env::current_dir()
                    .map_err(|error| Error::Invalid(format!("cannot resolve cwd: {error}")))?,
            };
            match greppy_agent::apply_proposal(&target, &ref_name) {
                Ok(()) => {
                    println!("applied {ref_name}; existing Git index preserved");
                    Ok(0)
                }
                Err(greppy_agent::WorkspaceError::DirtyTarget { detail, .. })
                | Err(greppy_agent::WorkspaceError::Conflict { detail, .. }) => {
                    println!("{detail}");
                    Ok(agent::EXIT_CONFLICT as i32)
                }
                Err(error) => Err(Error::Invalid(error.to_string())),
            }
        }
    }
}

fn inactive_provider_is_broken(diagnostics: &greppy_workspace_core::ProviderDiagnostics) -> bool {
    let failed = |name: &str| {
        diagnostics
            .checks
            .get(name)
            .is_some_and(|check| check.status == "failed")
    };
    if failed("heartbeat") || failed("identity") || failed("capabilities") {
        return true;
    }
    diagnostics
        .checks
        .get("mounted_identity")
        .is_some_and(|check| {
            check.status == "failed"
                && check
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("differ"))
        })
}

fn dispatch_workspace_doctor(data_root: &std::path::Path, json: bool) -> Result<i32> {
    use greppy_workspace_core::{OptionalProvider, ProviderInstallation};

    // A missing data root is not an inactive provider. Diagnosis must not
    // create it, and the historical contract is exit 73.
    if !data_root.exists() {
        let error = match ProviderInstallation::require_healthy(data_root) {
            Err(error) => error,
            Ok(_) => greppy_workspace_core::Error::AdapterUnavailable(
                "workspace provider data root is missing".into(),
            ),
        };
        return workspace_doctor_failure(data_root, &error, "not_run", json);
    }

    match ProviderInstallation::optional(data_root) {
        Err(error) => workspace_doctor_failure(data_root, &error, "not_run", json),
        Ok(OptionalProvider::Ready(provider)) => {
            if let Err(error) = provider.doctor_io(&format!("doctor-{}", std::process::id())) {
                return workspace_doctor_failure(data_root, &error, "failed", json);
            }
            let core = greppy_workspace_core::WorkspaceCore::open(data_root.join("core"))
                .map_err(|error| Error::Invalid(error.to_string()))?;
            let workspaces = core
                .list_workspaces()
                .map_err(|error| Error::Invalid(error.to_string()))?;
            let stats = core
                .chunks()
                .stats()
                .map_err(|error| Error::Invalid(error.to_string()))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "healthy": true,
                        "provider": provider.manifest(),
                        "active_workspaces": workspaces.len(),
                        "chunks": stats,
                        "smoke": {
                            "read": true,
                            "write": true,
                            "partial_write": true,
                            "rename": true,
                            "delete": true
                        }
                    }))
                    .map_err(|error| Error::Invalid(error.to_string()))?
                );
            } else {
                println!(
                    "portable workspace provider healthy — {:?}, {} active workspace(s)",
                    provider.manifest().adapter_kind,
                    workspaces.len()
                );
            }
            Ok(0)
        }
        Ok(OptionalProvider::Inactive) => {
            let diagnostics = ProviderInstallation::diagnose(data_root);
            if inactive_provider_is_broken(&diagnostics) {
                let error = match ProviderInstallation::require_healthy(data_root) {
                    Err(error) => error,
                    Ok(_) => greppy_workspace_core::Error::AdapterUnhealthy(
                        "provider is installed but not healthy".into(),
                    ),
                };
                return workspace_doctor_failure(data_root, &error, "not_run", json);
            }
            let status = agent_workspace_status(data_root)
                .map_err(|error| Error::Invalid(error.to_string()))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "healthy": true,
                        "backend": "ordinary",
                        "provider": "inactive",
                        "active_workspaces": status.workspaces.len(),
                        "chunks": status.chunks,
                        "data_root": data_root,
                    }))
                    .map_err(|error| Error::Invalid(error.to_string()))?
                );
            } else {
                println!(
                    "workspace backend ordinary; provider inactive; {} active workspace(s)",
                    status.workspaces.len()
                );
            }
            Ok(0)
        }
    }
}

fn workspace_doctor_failure(
    data_root: &std::path::Path,
    error: &dyn std::fmt::Display,
    smoke_status: &str,
    json: bool,
) -> Result<i32> {
    let diagnostics = greppy_workspace_core::ProviderInstallation::diagnose(data_root);
    let next_actions = workspace_setup::doctor_recovery_steps();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "healthy": false,
                "error": error.to_string(),
                "data_root": data_root,
                "provider": diagnostics.provider,
                "diagnostics": diagnostics,
                "smoke_status": smoke_status,
                "next_actions": next_actions
            }))
            .map_err(|error| Error::Invalid(error.to_string()))?
        );
    } else {
        eprintln!("workspace provider unhealthy: {error}");
        for (name, check) in &diagnostics.checks {
            eprintln!(
                "  {name}: {}{}",
                check.status,
                check
                    .detail
                    .as_ref()
                    .map(|detail| format!(" — {detail}"))
                    .unwrap_or_default()
            );
        }
        eprintln!("  I/O smoke: {smoke_status}");
        for action in next_actions {
            eprintln!("next: {action}");
        }
    }
    Ok(EXIT_IO as i32)
}

fn dispatch_workspace_admin(command: WorkspaceCommand) -> Result<i32> {
    let data_root = greppy_agent::workspace::workspace_data_root()
        .map_err(|error| Error::Invalid(error.to_string()))?;
    match command {
        WorkspaceCommand::Setup => {
            // Setup prepares the extension, so it works on the extension's own
            // data root before anything is mounted.
            #[cfg(target_os = "macos")]
            let data_root = match (
                std::env::var_os("GREPPY_WORKSPACE_DIR"),
                std::env::var_os("HOME"),
            ) {
                (None, Some(home)) => {
                    greppy_agent::workspace::macos_provider_data_root(std::path::Path::new(&home))
                }
                _ => data_root,
            };
            let provider = workspace_setup::setup(&data_root).map_err(Error::Invalid)?;
            println!(
                "portable workspace provider installed and healthy — {:?} at {}",
                provider.manifest().adapter_kind,
                provider.mount_root().display()
            );
            Ok(0)
        }
        WorkspaceCommand::Doctor { json } => dispatch_workspace_doctor(&data_root, json),
        WorkspaceCommand::Status { json } => {
            let status = match agent_workspace_status(&data_root) {
                Ok(status) => status,
                Err(error) if json => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "ready": false,
                            "agent_workspace_ready": false,
                            "provider_ready": false,
                            "error": error.to_string(),
                            "data_root": data_root
                        }))
                        .map_err(|error| Error::Invalid(error.to_string()))?
                    );
                    return Ok(EXIT_IO as i32);
                }
                Err(error) => return Err(Error::Invalid(error.to_string())),
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&status)
                        .map_err(|error| Error::Invalid(error.to_string()))?
                );
            } else {
                println!(
                    "agent workspace ready ({} backend; provider {}); {} workspace(s), {} chunks, {} physical bytes",
                    status.backend,
                    if status.provider_ready {
                        "ready"
                    } else {
                        "inactive"
                    },
                    status.workspaces.len(),
                    status.chunks.chunk_count,
                    status.chunks.segment_bytes
                );
            }
            Ok(0)
        }
        WorkspaceCommand::Gc => {
            let core = greppy_workspace_core::WorkspaceCore::open(data_root.join("core"))
                .map_err(|error| Error::Invalid(error.to_string()))?;
            let report = core
                .gc()
                .map_err(|error| Error::Invalid(error.to_string()))?;
            println!(
                "workspace GC removed {} unreferenced chunk(s) / {} logical bytes; segments {} → {} bytes",
                report.removed_chunks,
                report.removed_logical_bytes,
                report.segment_bytes_before,
                report.segment_bytes_after
            );
            Ok(0)
        }
    }
}

#[derive(Debug, serde::Serialize)]
struct AgentWorkspaceStatus {
    ready: bool,
    agent_workspace_ready: bool,
    provider_ready: bool,
    backend: &'static str,
    provider: Option<greppy_workspace_core::ProviderManifest>,
    data_root: std::path::PathBuf,
    workspaces: Vec<greppy_workspace_core::WorkspaceStatus>,
    chunks: greppy_workspace_core::ChunkStoreStats,
}

fn agent_workspace_status(
    data_root: &std::path::Path,
) -> std::result::Result<AgentWorkspaceStatus, greppy_workspace_core::Error> {
    let (provider_ready, backend, provider) =
        match greppy_workspace_core::ProviderInstallation::optional(data_root)? {
            greppy_workspace_core::OptionalProvider::Ready(provider) => {
                if provider
                    .doctor_io(&format!("status-{}", std::process::id()))
                    .is_ok()
                {
                    (true, "provider", Some(provider.manifest().clone()))
                } else {
                    (false, "ordinary", Some(provider.manifest().clone()))
                }
            }
            greppy_workspace_core::OptionalProvider::Inactive => (false, "ordinary", None),
        };
    if !provider_ready {
        greppy_agent::ensure_ordinary_workspace_available(data_root)
            .map_err(|error| greppy_workspace_core::Error::AdapterUnavailable(error.to_string()))?;
    }
    let core = greppy_workspace_core::WorkspaceCore::open(data_root.join("core"))?;
    let workspaces = core.list_workspaces()?;
    let stats = core.chunks().stats()?;
    Ok(AgentWorkspaceStatus {
        ready: true,
        agent_workspace_ready: true,
        provider_ready,
        backend,
        provider,
        data_root: data_root.into(),
        workspaces,
        chunks: stats,
    })
}

#[cfg(test)]
mod optional_workspace_status_tests {
    use super::*;
    use greppy_workspace_core::{
        AdapterKind, ProviderCapabilities, ProviderManifest, ProviderState,
        PROVIDER_PROTOCOL_VERSION,
    };
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn status_reports_ordinary_workspace_ready_without_provider() {
        let temp = tempfile::tempdir().unwrap();
        let status = agent_workspace_status(temp.path()).unwrap();
        assert!(status.ready);
        assert!(status.agent_workspace_ready);
        assert!(!status.provider_ready);
        assert_eq!(status.backend, "ordinary");
        let json = serde_json::to_value(&status).unwrap();
        assert!(json["chunks"].is_object());
        assert!(json["provider"].is_null());
        assert!(json["workspaces"].is_array());
        assert!(json.get("chunk_count").is_none());
    }

    #[test]
    fn status_reports_ordinary_workspace_ready_with_unmounted_provider() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        fs::create_dir(&data).unwrap();
        let manifest = ProviderManifest {
            protocol_version: PROVIDER_PROTOCOL_VERSION,
            adapter_version: "0.4.1-installed".into(),
            adapter_kind: AdapterKind::FsKit,
            state: ProviderState::Ready,
            instance_id: "installed-not-mounted".into(),
            data_root: data.clone(),
            mount_root: temp.path().join("inactive-mount"),
            heartbeat_unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64,
            capabilities: ProviderCapabilities {
                hard_links: true,
                symbolic_links: true,
                byte_range_locks: true,
                memory_maps: true,
                atomic_rename: true,
                case_preserving: true,
            },
        };
        fs::write(
            data.join("provider.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let status = agent_workspace_status(&data).unwrap();
        assert!(status.agent_workspace_ready);
        assert!(!status.provider_ready);
        assert_eq!(status.backend, "ordinary");
    }

    #[test]
    fn status_rejects_malformed_present_provider() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("provider.json"), b"not valid json").unwrap();
        assert!(agent_workspace_status(temp.path()).is_err());
    }
}

fn embed_daemon_busy_message() -> &'static str {
    #[cfg(feature = "cpu")]
    {
        "EmbeddingGemma daemon remained busy until the request deadline; \
         retry, or run with --device cpu to bypass the shared daemon"
    }
    #[cfg(not(feature = "cpu"))]
    {
        "EmbeddingGemma daemon remained busy until the request deadline; retry shortly"
    }
}

fn embed_daemon_failed_message() -> &'static str {
    #[cfg(feature = "cpu")]
    {
        "EmbeddingGemma daemon answered faulted while holding the model; \
         it recovers on its idle TTL — retry shortly, or run with \
         --device cpu to bypass it"
    }
    #[cfg(not(feature = "cpu"))]
    {
        "EmbeddingGemma daemon answered faulted while holding the model; \
         it recovers on its idle TTL — retry shortly"
    }
}

fn dispatch_subcommand(
    cmd: Command,
    root: Option<&str>,
    device: Option<&str>,
    no_gpu: bool,
) -> Result<i32> {
    // A host-impossible --device must fail before index, search, or the loader.
    let _ = embedding_device_preference(device, no_gpu)?;
    match cmd {
        Command::Passthrough(argv) => dispatch_grep(&argv),
        #[cfg(any(unix, windows))]
        Command::EmbedDaemon {
            socket,
            gguf,
            tokenizer,
            model_id,
            max_length,
            prewarm,
        } => {
            let cfg = EmbeddingModelConfig {
                model_id,
                source: EmbeddingModelSource::Gguf {
                    gguf: std::path::PathBuf::from(gguf),
                    tokenizer: std::path::PathBuf::from(tokenizer),
                },
                max_length,
                device: embedding_device_preference(device, no_gpu)?,
            };
            lower_own_priority();
            embed_daemon::daemon_main(socket, cfg, prewarm)
        }
        #[cfg(any(unix, windows))]
        Command::SummarizeDaemon {
            socket,
            gguf,
            tokenizer,
            model_id,
            prewarm,
        } => {
            let cfg = QwenSummaryConfig {
                model_id,
                gguf: std::path::PathBuf::from(gguf),
                tokenizer: std::path::PathBuf::from(tokenizer),
                device: qwen_summary_device_preference()?,
            };
            lower_own_priority();
            summarize_daemon::daemon_main(socket, cfg, prewarm)
        }
        Command::Index {
            path,
            recovery_path,
            json,
            diagnostics,
            agent_worktree,
            with_embeddings,
        } => {
            if diagnostics && !json {
                return Err(Error::Invalid(
                    "--diagnostics requires `index status --json`".into(),
                ));
            }
            if path.as_deref() == Some("status") {
                if recovery_path.is_some() {
                    return Err(Error::Invalid(
                        "index status takes no repository path; use `--root PATH`".into(),
                    ));
                }
                dispatch_index_status(json, diagnostics, root, EmbeddingCliArgs { device, no_gpu })
            } else if diagnostics {
                Err(Error::Invalid(
                    "--diagnostics requires `index status --json`".into(),
                ))
            } else if path.as_deref() == Some("recover") {
                if agent_worktree {
                    return Err(Error::Invalid(
                        "index recover cannot be combined with --agent-worktree".into(),
                    ));
                }
                dispatch_index_recover(recovery_path.as_deref(), json, root)
            } else {
                if let Some(extra) = recovery_path {
                    return Err(Error::Invalid(format!(
                        "index takes one repository path, got an unexpected second operand `{extra}`"
                    )));
                }
                if json {
                    return Err(Error::Invalid(
                        "index --json is supported for `greppy index status --json` and `greppy index recover [PATH] --json`".into(),
                    ));
                }
                let embedding_args = EmbeddingCliArgs { device, no_gpu };
                // A plain `greppy index` builds the graph only; the indexer
                // and the shared-Base build of a linked worktree read the
                // switch. The embedding job a semantic query starts is this
                // same command and keeps its own settings.
                let embedding_job = std::env::var_os("GREPPY_BACKGROUND_KIND").is_some();
                if with_embeddings {
                    std::env::remove_var(ENV_INDEX_GRAPH_ONLY);
                } else if !agent_worktree && !embedding_job {
                    std::env::set_var(ENV_INDEX_GRAPH_ONLY, "1");
                }
                if agent_worktree {
                    dispatch_index_agent_worktree(path.as_deref(), root, embedding_args)
                } else {
                    if first_index_from_sources_of_large_repository(path.as_deref(), root)? {
                        if let Some(code) =
                            index_admission::rerun_under_gate().map_err(|error| {
                                Error::io("run the index under the host gate", error)
                            })?
                        {
                            if code == i32::from(EXIT_TEMPFAIL) {
                                eprintln!(
                                    "greppy index: the first index of a repository this large is a heavy job and waits for the host's build gate; no index work started. Retry when the host is free."
                                );
                            }
                            return Ok(code);
                        }
                    }
                    dispatch_index(path.as_deref(), root, embedding_args)
                }
            }
        }
        Command::Prompt {
            external,
            mode,
            json,
        } => {
            let mode = mode
                .as_deref()
                .unwrap_or(if external { "external" } else { "one-shot" });
            let metadata = greppy_agent::prompt_metadata_for_mode(mode);
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&metadata)
                        .map_err(|e| Error::Invalid(format!("encode prompt: {e}")))?
                );
            } else {
                println!(
                    "prompt-sha256: {}",
                    metadata["prompt_sha256"].as_str().unwrap()
                );
                print!("{}", metadata["prompt"].as_str().unwrap());
            }
            Ok(0)
        }
        Command::WhereAmI { json } => dispatch_where_am_i(root, json),
        Command::Cache { command } => dispatch_cache(command, root),
        Command::Agent { command } => dispatch_agent_admin(command, root),
        Command::Workspace { command } => dispatch_workspace_admin(command),
        Command::Trial { args } => trial::run(args, root),
        Command::SearchGraph { name, json } => {
            let mut q = greppy_search::GraphQuery::any().with_limit(cli_result_limit(50));
            let name_filter = name.as_deref();
            if let Some(n) = name_filter {
                q = q.with_name(n);
            }
            dispatch_search_graph(q, name_filter, json, root)
        }
        Command::Trace {
            start: None,
            symbol: None,
            ..
        } => {
            // A trace without a start would begin at whatever node comes
            // first in the store (a manifest entry), which answers nothing.
            println!("`trace` needs its start symbol: greppy trace SYMBOL");
            Ok(64)
        }
        Command::Trace {
            start,
            symbol,
            direction,
            edge,
            depth,
            code,
            json,
        } => dispatch_trace(
            symbol.or(start).as_deref(),
            &direction,
            &edge,
            depth,
            code,
            json,
            root,
        ),
        Command::Impact {
            symbols,
            path_opts,
            code: _,
            direction,
            edge,
            depth,
            all,
            json,
        } => {
            let targets = nav_targets(&symbols, root)?;
            validate_path_filters(root, &path_opts, "--path")?;
            // The prompt's signature is `impact S` — one symbol. The multi
            // note covers who-calls and callees only; a second symbol here is
            // a usage error, like brief's (the tree of one symbol is already
            // a screen, several at once would break the size law).
            if targets.len() > 1 {
                return Err(Error::Invalid(format!(
                    "impact takes one symbol, got {}: impact them one at a time",
                    targets.len()
                )));
            }
            dispatch_impact(
                targets.first().map(String::as_str),
                &path_opts,
                &direction,
                edge.as_deref(),
                depth,
                all,
                json,
                root,
            )
        }
        Command::Brief {
            symbols,
            path_opts,
            code: _,
            all: _,
            json,
        } => {
            let targets = nav_targets(&symbols, root)?;
            validate_path_filters(root, &path_opts, "--path")?;
            dispatch_briefs(&targets, &path_opts, json, root)
        }
        #[cfg(feature = "bash-smart")]
        Command::BashSmart { regexes, argv } => bash_smart::run(&argv, &regexes, root),
        Command::Expand { id: Some(id), json } if id.starts_with("agent-output-") => {
            let owner = resolve_root(root)?;
            let outcome = greppy_agent::greppy_env::expand_agent_output(
                &owner,
                &id,
                cli_result_offset(),
                CLI_MAX_BYTES
                    .with(std::cell::Cell::get)
                    .unwrap_or(64 * 1024),
            );
            if json {
                println!(
                    "{}",
                    serde_json::json!({"id": id, "content": outcome.content, "is_error": outcome.is_error})
                );
            } else {
                println!("{}", outcome.content);
            }
            Ok(if outcome.is_error { 1 } else { 0 })
        }
        Command::Expand { id, json } => dispatch_expand(id.as_deref(), json, root),
        Command::Read {
            symbols,
            lines,
            head,
            tail,
            handle,
            code,
            json,
            path_opts,
        } => {
            let subjects = read_targets(&symbols, root)?;
            validate_path_filters(root, &path_opts, "--path")?;
            dispatch_read(
                &subjects,
                lines.as_deref(),
                head,
                tail,
                handle,
                code,
                json,
                &path_opts,
                root,
            )
        }
        Command::ReadSmart {
            symbols,
            depth,
            handle,
            path_opts,
        } => {
            let symbols = nav_targets(&symbols, root)?;
            validate_path_filters(root, &path_opts, "--path")?;
            dispatch_read_smart(&symbols, depth, handle, &path_opts, root)
        }
        Command::ReadFile {
            paths,
            lines,
            all,
            outline,
            handle,
            json,
            path_opts,
        } => {
            validate_path_filters(root, &path_opts, "--path")?;
            let result = dispatch_read_files(
                &paths,
                lines.as_deref(),
                all,
                outline,
                handle,
                json,
                &path_opts,
                root,
            );
            if matches!(result, Ok(0)) {
                context_status::attach_read_notice(root);
            }
            result
        }
        Command::Replace {
            symbol,
            new,
            body,
            dry_run,
            verify,
            json,
        } => dispatch_edit(
            EditCommand::Replace {
                symbol,
                new,
                body,
                dry_run,
                verify,
            },
            json,
            root,
        ),
        Command::ReplaceText {
            file,
            old,
            new,
            expect,
            regex,
            dry_run,
            verify,
            allow_syntax_errors,
            json,
        } => dispatch_edit(
            EditCommand::ReplaceText {
                file,
                old,
                new,
                expect,
                regex,
                dry_run,
                verify,
                allow_syntax_errors,
            },
            json,
            root,
        ),
        Command::ReplaceLines {
            file,
            lines,
            new,
            dry_run,
            verify,
            allow_syntax_errors,
            json,
        } => dispatch_edit(
            EditCommand::ReplaceLines {
                file,
                lines,
                new,
                dry_run,
                verify,
                allow_syntax_errors,
            },
            json,
            root,
        ),
        Command::ReplaceSpan {
            handle,
            new,
            dry_run,
            verify,
            json,
        } => {
            let handle = resolve_compact_read_handle(&handle, root)?.unwrap_or(handle);
            dispatch_edit(
                EditCommand::ReplaceSpan {
                    handle,
                    new,
                    dry_run,
                    verify,
                },
                json,
                root,
            )
        }
        Command::Write {
            path,
            new,
            dry_run,
            verify,
            allow_syntax_errors,
            json,
        } => dispatch_edit(
            EditCommand::Write {
                path,
                new,
                dry_run,
                verify,
                allow_syntax_errors,
            },
            json,
            root,
        ),
        Command::Delete {
            symbol,
            dry_run,
            verify,
            json,
        } => dispatch_edit(
            EditCommand::Delete {
                symbol,
                dry_run,
                verify,
            },
            json,
            root,
        ),
        Command::DeleteLines {
            file,
            lines,
            dry_run,
            verify,
            allow_syntax_errors,
            json,
        } => dispatch_edit(
            EditCommand::DeleteLines {
                file,
                lines,
                dry_run,
                verify,
                allow_syntax_errors,
            },
            json,
            root,
        ),
        Command::InsertLines {
            file,
            line,
            new,
            dry_run,
            verify,
            allow_syntax_errors,
            json,
        } => dispatch_edit(
            EditCommand::InsertLines {
                file,
                line,
                new,
                dry_run,
                verify,
                allow_syntax_errors,
            },
            json,
            root,
        ),
        Command::Rename {
            symbol,
            name,
            dry_run,
            verify,
            json,
        } => dispatch_edit(
            EditCommand::Rename {
                symbol,
                name,
                dry_run,
                verify,
            },
            json,
            root,
        ),
        Command::Undo {
            id,
            dry_run,
            verify,
            json,
        } => dispatch_edit(
            EditCommand::Undo {
                id,
                dry_run,
                verify,
            },
            json,
            root,
        ),
        Command::Patch {
            diff,
            dry_run,
            verify,
            allow_syntax_errors,
            json,
        } => dispatch_edit(
            EditCommand::Patch {
                diff,
                dry_run,
                verify,
                allow_syntax_errors,
            },
            json,
            root,
        ),
        Command::Stats => dispatch_stats(root),
        Command::Diagnostics { json } => dispatch_diagnostics(json, root),
        Command::Doctor { json } => {
            dispatch_doctor(json, root, EmbeddingCliArgs { device, no_gpu })
        }
        Command::Update { version, check } => Ok(self_update::run(version, check)),
        Command::Web { command } => web::dispatch(command, root),
        Command::Desktop { command } => {
            let json = command.requests_json();
            desktop::dispatch(json, command, CLI_MAX_BYTES.with(std::cell::Cell::get))
        }
        Command::Capabilities { command } => capabilities::dispatch(command),
        Command::Mcp { command } => mcp::dispatch(command, root),
        Command::Delivery { command } => delivery::dispatch(command),
        Command::WhoCalls {
            symbols,
            path_opts,
            code,
            all,
            json,
        } => dispatch_nav(
            "who-calls",
            NavKind::WhoCalls,
            &symbols,
            &path_opts,
            code,
            all,
            json,
            root,
        ),
        Command::Callees {
            symbols,
            path_opts,
            code,
            all,
            json,
        } => dispatch_nav(
            "callees",
            NavKind::Callees,
            &symbols,
            &path_opts,
            code,
            all,
            json,
            root,
        ),
        Command::FanIn { edge, json } => dispatch_fan_degree(
            "fan-in",
            "incoming",
            &edge,
            cli_result_limit(20),
            json,
            root,
        ),
        Command::FanOut { edge, json } => dispatch_fan_degree(
            "fan-out",
            "outgoing",
            &edge,
            cli_result_limit(20),
            json,
            root,
        ),
        Command::GraphLocate {
            location,
            file,
            line,
            json,
        } => dispatch_graph_locate(location.as_deref(), file.as_deref(), line, json, root),
        Command::Isolate { places, json } => isolate::dispatch_isolate(&places, json, root),
        Command::Path {
            from,
            to,
            edge,
            json,
            code: _,
            all: _,
        } => {
            let named = |end: Option<String>| end.map(|name| symbol_as_named(&name, root));
            let (from, to) = (named(from), named(to));
            dispatch_path(from.as_deref(), to.as_deref(), &edge, json, root)
        }
        Command::SearchPattern {
            query,
            json,
            fixed,
            ignore_case,
            after_context,
            before_context,
            context,
            kind,
            code,
            all,
            path_opts,
        } => {
            let kind = effective_search_kind(kind, json);
            dispatch_search_code(
                query.as_deref(),
                kind.as_deref(),
                code,
                all,
                json,
                search::PatternMode {
                    fixed,
                    ignore_case,
                    before: before_context.or(context).unwrap_or(0),
                    after: after_context.or(context).unwrap_or(0),
                },
                &path_opts,
                root,
            )
        }
        Command::SearchSymbol {
            query,
            kind,
            json,
            code,
            all,
            path_opts,
        } => {
            let kind = effective_search_kind(kind, json);
            let names: Vec<&str> = query
                .iter()
                .map(|name| name.trim())
                .filter(|name| !name.is_empty())
                .collect();
            if names.len() <= 1 {
                return dispatch_search_symbols(
                    names.first().copied(),
                    kind.as_deref(),
                    code,
                    all,
                    json,
                    &path_opts,
                    EmbeddingCliArgs { device, no_gpu },
                    root,
                );
            }
            // Several names are answered in one call, one section (or JSON
            // document) per name, so an agent never pays a usage error for
            // asking about two types at once.
            let mut exit = 1;
            for (index, name) in names.iter().enumerate() {
                if !json {
                    if index > 0 {
                        println!();
                    }
                    println!("== search-symbol {name} ==");
                }
                let status = dispatch_search_symbols(
                    Some(name),
                    kind.as_deref(),
                    code,
                    all,
                    json,
                    &path_opts,
                    EmbeddingCliArgs { device, no_gpu },
                    root,
                )?;
                exit = if index == 0 {
                    status
                } else {
                    combine_search_exit(exit, status)
                };
            }
            Ok(exit)
        }
        Command::Plus {
            query,
            k,
            path_opts,
            code,
            explain,
            json,
        } => dispatch_plus(
            query.as_deref(),
            k,
            &path_opts,
            code,
            explain,
            json,
            EmbeddingCliArgs { device, no_gpu },
            root,
        ),
        Command::Search {
            query_parts,
            kind,
            json,
            code,
            all,
            path_opts,
        } => {
            let query = query_parts.join(" ");
            let kind = effective_search_kind(kind, json);
            dispatch_semantic(
                (!query.trim().is_empty()).then_some(query.as_str()),
                &path_opts,
                kind.as_deref(),
                code,
                all,
                json,
                EmbeddingCliArgs { device, no_gpu },
                root,
            )
        }
        Command::Context {
            query,
            k,
            lines,
            json,
            code: _,
            all: _,
        } => dispatch_context(
            query.as_deref(),
            k,
            lines,
            json,
            EmbeddingCliArgs { device, no_gpu },
            root,
        ),
    }
}

/// Rank a node label for symbol resolution. Lower is better.
///
/// `resolve_symbol_id` previously
/// picked the FIRST node named `S`, landing on the wrong one when a name
/// is shared — e.g. `Store` resolved to the `EnumVariant`
/// `Error::Store`, and `IndexReport` resolved to the `Impl::IndexReport`
/// instead of the `Struct`. We now rank candidates so a type/def-like
/// label (Class/Interface/Type/Struct/Enum/Trait/Function/Method/TypeAlias)
/// wins over the `Impl`/`EnumVariant`/`AssocConst`/`AssocType`/`Module`
/// blocks and the `Call`/`Import` pseudo-nodes.
///
/// Rust type defs use the canonical graph labels (struct/union → `Class`,
/// trait → `Interface`, type alias → `Type`); the alternate
/// `Struct`/`Trait`/`TypeAlias` labels are kept so other-language
/// extractors and fixtures still rank as primary defs.
fn label_rank(label: &str) -> u8 {
    match label {
        "Class" | "Interface" | "Type" | "Struct" | "Enum" | "Trait" | "Function" | "Method"
        | "TypeAlias" => 0,
        // Definition-ish but secondary: only chosen if no primary exists.
        "Impl" | "EnumVariant" | "AssocConst" | "AssocType" | "Module" => 1,
        // Pseudo-nodes (reference sites) are the last resort.
        "Call" | "Import" => 3,
        // Anything else sits between secondary defs and pseudo-nodes.
        _ => 2,
    }
}

/// True for the "primary" definition labels — the type/def-like kinds we
/// prefer for resolution and that we aggregate incoming edges across
/// (so a `Struct` and its `Impl` both contribute to incoming
/// navigation). See [`resolve_symbol_nodes`].
fn is_primary_label(label: &str) -> bool {
    label_rank(label) <= 1
}

/// Split a symbol query into `(owner, member)` when it is written in the
/// natural qualified form a coding agent types — `Owner.method` or
/// `Owner::method`. Returns `None` for a bare identifier (no separator),
/// leaving all existing bare-name resolution byte-for-byte unchanged.
///
/// The split is on the **last** separator so `member` is the final path
/// component (the actual method/function name) and `owner` is everything
/// before it. Both `.` and `::` are accepted; the two never both appear as
/// the *last* separator, so we pick whichever occurs later in the string
/// (`a::b.c` → owner `a::b`, member `c`; `a.b::c` → owner `a.b`, member
/// `c`). A trailing/leading separator, or an empty owner or member, yields
/// `None` (treated as a bare/invalid query).
///
/// This is intentionally a pure string split — no store access — so it can
/// gate the qualified path cheaply before any graph work.
fn split_qualified(symbol: &str) -> Option<(&str, &str)> {
    // Find the last separator: the later of the last `::` and the last `.`.
    let dcolon = symbol.rfind("::").map(|i| (i, 2usize));
    let dot = symbol.rfind('.').map(|i| (i, 1usize));
    let (idx, sep_len) = match (dcolon, dot) {
        (Some(c), Some(d)) => {
            if c.0 >= d.0 {
                c
            } else {
                d
            }
        }
        (Some(c), None) => c,
        (None, Some(d)) => d,
        (None, None) => return None,
    };
    let owner = &symbol[..idx];
    let member = &symbol[idx + sep_len..];
    if owner.is_empty() || member.is_empty() {
        return None;
    }
    Some((owner, member))
}

/// The **owner segment** of a node's `qualified_name` — the `::`-joined
/// segment immediately before the final (name) segment.
///
/// Qnames are built by the parser as `<file_path>::<owner>::<name>` for an
/// *owned* member (a `Method` on a class/struct/type: Java
/// `JsonReader.java::JsonReader::peekNumber`, Rust
/// `ser.rs::TaggedSerializer::serialize_bool`, TS
/// `types.ts::ZodString::max`) and as `<file_path>::<Label>::<name>` for a
/// *free* function/type. The segment before the name is therefore the
/// class/type owner for members (what a `Owner.method` query disambiguates
/// on) and the Label for free defs. Returns `None` when the qname has no
/// segment before the name (e.g. a bare `name` with no `::`).
///
/// Note: file paths use `/`, never `::`, so splitting the whole qname on
/// `::` never confuses a path component for an owner segment.
fn qname_owner_segment(qualified_name: &str) -> Option<&str> {
    let mut it = qualified_name.rsplit("::");
    let _name = it.next()?; // the final segment is the node name
    it.next() // the segment before it is the owner (or Label for free defs)
}

/// Lua providers preserve dotted declaration names (`function helper.do_it()`)
/// verbatim. Return the final member only for that representation; ordinary
/// bare names and `::`-qualified qnames are not rewritten here.
fn verbatim_dotted_leaf(name: &str) -> Option<&str> {
    let (_, leaf) = name.rsplit_once('.')?;
    (!leaf.is_empty()).then_some(leaf)
}

/// Match a bare query against either an ordinary node name or the final segment
/// of a provider-preserved dotted name. Qualified queries are handled by
/// `resolve_qualified_ids`, where the full dotted spelling is authoritative.
fn bare_symbol_name_matches(node_name: &str, query: &str) -> bool {
    node_name.eq_ignore_ascii_case(query)
        || (split_qualified(query).is_none()
            && verbatim_dotted_leaf(node_name).is_some_and(|leaf| leaf.eq_ignore_ascii_case(query)))
}

/// The candidate rows a symbol query resolves against, fetched with the
/// filter pushed into SQL (never a capped whole-project scan):
///   * bare name → exact `name` matches plus provider-preserved dotted names
///     ending in `.name` (Lua's `function helper.do_it()` representation);
///   * qualified `Owner.member` → exact full-name matches plus nodes named
///     `member` (the owner is matched in [`resolve_qualified_ids`]);
///   * no symbol → the first node in qualified_name order (the historical
///     no-arg `trace` seed).
fn symbol_candidate_rows(
    store: &greppy_store::Store,
    symbol: Option<&str>,
) -> Result<Vec<greppy_search::graph::SearchGraphRow>> {
    let Some(s) = symbol else {
        let q = greppy_search::GraphQuery::any().with_limit(1);
        return greppy_search::search_graph(store, &q);
    };

    let mut rows = greppy_search::search_graph(
        store,
        &greppy_search::GraphQuery::any()
            .with_name(s)
            .with_limit(10_000),
    )?;

    if let Some((_, member)) = split_qualified(s) {
        rows.extend(greppy_search::search_graph(
            store,
            &greppy_search::GraphQuery::any()
                .with_name(member)
                .with_limit(10_000),
        )?);
    } else {
        rows.extend(greppy_search::search_graph(
            store,
            &greppy_search::GraphQuery::any()
                .with_name_contains(format!(".{s}"))
                .with_limit(10_000),
        )?);
        // `App.Text` is not meant where there is a `text`.
        let is_exact = |name: &str| name == s || verbatim_dotted_leaf(name) == Some(s);
        if rows.iter().any(|row| is_exact(&row.name)) {
            rows.retain(|row| is_exact(&row.name));
        }
    }

    rows.sort_by_key(|row| row.id);
    rows.dedup_by_key(|row| row.id);
    Ok(rows)
}

/// Resolve a symbol to the set of node ids whose incoming edges should
/// be aggregated for who-calls / trace-incoming.
///
/// a name like `IndexReport` is
/// split across a `Struct` node and one or more `Impl` nodes; the real
/// callers/usages live on either. We therefore return ALL nodes that
/// share the exact `name` and carry a primary label (Struct/Enum/Trait/
/// Function/Method/TypeAlias/Impl/EnumVariant/…) so both the `Struct`
/// and its `Impl` contribute. The set is deterministically ordered by
/// node id. If no primary-labelled node matches, we fall back to the
/// single best node from [`resolve_symbol_id`] so the old behaviour is
/// preserved for pseudo-node-only names.
/// Candidate needles for similar-name suggestions, from an agent's raw
/// query. Agents guess signature-shaped names ("impl Serialize for Range",
/// "Serialize for Range") — the useful identifier is usually the LAST
/// type-like token, so tokens are tried back to front with declaration
/// keywords dropped.
fn suggestion_needles(query: &str) -> Vec<String> {
    let mut needles: Vec<String> = Vec::new();
    if let Some((_, member)) = split_qualified(query) {
        needles.push(member.to_string());
    }
    let mut tokens: Vec<&str> = query
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|t| t.len() >= 3)
        .filter(|t| {
            !matches!(
                t.to_ascii_lowercase().as_str(),
                "impl"
                    | "for"
                    | "pub"
                    | "struct"
                    | "trait"
                    | "class"
                    | "def"
                    | "function"
                    | "static"
                    | "const"
                    | "async"
                    | "extends"
                    | "implements"
                    | "interface"
            )
        })
        .collect();
    tokens.reverse();
    for t in tokens {
        if !needles.iter().any(|n| n == t) {
            needles.push(t.to_string());
        }
    }
    if needles.is_empty() {
        needles.push(query.to_string());
    }
    needles
}

fn fuzzy_symbol_name_probes(needle: &str) -> Vec<String> {
    let characters = needle.chars().collect::<Vec<_>>();
    let len = characters.len();
    let mut probes = Vec::new();
    let mut push_probe = |probe: String| {
        if probe.chars().count() >= 3 && !probes.iter().any(|existing| existing == &probe) {
            probes.push(probe);
        }
    };
    push_probe(needle.to_string());
    if len > 3 {
        let prefix_lengths = [
            len.saturating_sub(1),
            len.saturating_sub(2),
            len.saturating_mul(3) / 4,
            len / 2,
            3,
        ];
        for prefix_len in prefix_lengths {
            if prefix_len >= 3 && prefix_len < len {
                push_probe(characters[..prefix_len].iter().collect());
            }
        }
        let suffix_starts = [1, 2, len / 4, len / 2, len.saturating_sub(3)];
        for suffix_start in suffix_starts {
            if suffix_start < len && len - suffix_start >= 3 {
                push_probe(characters[suffix_start..].iter().collect());
            }
        }
    }
    probes
}

fn symbol_name_distance(name: &str, needles: &[String]) -> usize {
    let name = name.to_ascii_lowercase();
    needles
        .iter()
        .map(|needle| levenshtein(&name, &needle.to_ascii_lowercase()))
        .min()
        .unwrap_or(usize::MAX)
}

fn is_near_symbol_name(name: &str, needles: &[String]) -> bool {
    let name_lower = name.to_ascii_lowercase();
    needles.iter().any(|needle| {
        let needle_lower = needle.to_ascii_lowercase();
        let needle_len = needle_lower.chars().count();
        let distance = levenshtein(&name_lower, &needle_lower);
        let threshold = match needle_len {
            0..=4 => 1,
            5..=8 => 2,
            _ => (needle_len / 3).max(3),
        };
        distance <= threshold
            || (needle_len >= 3
                && (name_lower.contains(&needle_lower) || needle_lower.contains(&name_lower)))
    })
}

fn symbol_miss_suggestions(store: &greppy_store::Store, project: &str, query: &str) -> Vec<String> {
    let needles = suggestion_needles(query);
    let mut suggestions = Vec::new();
    for needle in &needles {
        for probe in fuzzy_symbol_name_probes(needle) {
            for name in store
                .similar_node_names(project, &probe, 25)
                .unwrap_or_default()
            {
                if !suggestions.iter().any(|candidate| candidate == &name) {
                    suggestions.push(name);
                }
            }
        }
    }
    suggestions.retain(|name| is_near_symbol_name(name, &needles));
    suggestions.sort_by(|left, right| {
        symbol_name_distance(left, &needles)
            .cmp(&symbol_name_distance(right, &needles))
            .then_with(|| left.len().cmp(&right.len()))
            .then_with(|| left.to_ascii_lowercase().cmp(&right.to_ascii_lowercase()))
            .then_with(|| left.cmp(right))
    });
    suggestions.truncate(5);
    suggestions
}

fn symbol_miss_json(store: &greppy_store::Store, project: &str, query: &str) -> serde_json::Value {
    serde_json::json!({
        "suggestions": symbol_miss_suggestions(store, project, query),
        "next": [
            format!("greppy search-symbol {}", shell_example_arg(query)),
            format!("greppy search {}", shell_example_arg(query)),
        ],
    })
}

fn has_case_variant_suggestion(suggestions: &[String], query: &str) -> bool {
    let needle = split_qualified(query)
        .map(|(_, member)| member)
        .unwrap_or(query);
    suggestions
        .iter()
        .any(|candidate| candidate != needle && candidate.eq_ignore_ascii_case(needle))
}

fn indexed_path_matches_query(indexed_path: &str, query_path: &str) -> bool {
    let normalized_query = query_path.replace('\\', "/");
    let query = normalized_query.trim_start_matches("./");
    let path = std::path::Path::new(indexed_path);
    let exact = if query.contains('/') {
        indexed_path == query
    } else {
        path.file_name().and_then(|name| name.to_str()) == Some(query)
    };
    if exact {
        return true;
    }
    // Java/Kotlin/TS habit: `src/svc/EcrService::Class::EcrService` names the
    // file without its extension. Match the extension-less spelling too; when
    // several files share the stem (`foo.ts` and `foo.tsx`) every match is
    // returned, so the caller still reports the ambiguity instead of guessing.
    if std::path::Path::new(query).extension().is_some() {
        return false;
    }
    if query.contains('/') {
        path.with_extension("").to_str() == Some(query)
    } else {
        path.file_stem().and_then(|stem| stem.to_str()) == Some(query)
    }
}

fn is_callable_node_label(label: &str) -> bool {
    matches!(label, "Function" | "Method" | "Constructor")
}

fn is_type_container_label(label: &str) -> bool {
    matches!(
        label,
        "Class" | "Struct" | "Interface" | "Type" | "Enum" | "Trait" | "TypeAlias" | "Impl"
    )
}

fn owned_callable_ids_for_type(
    store: &greppy_store::Store,
    project: &str,
    node: &greppy_store::Node,
) -> Result<Vec<i64>> {
    if !is_type_container_label(&node.label) {
        return Ok(Vec::new());
    }
    let mut ids = std::collections::BTreeSet::new();
    for edge_type in ["DEFINES_METHOD", "DEFINES"] {
        for edge in
            store.outgoing_edges(node.id, Some(edge_type), greppy_search::MAX_REACH_RESULTS)?
        {
            if let Some(candidate) = store.get_node(edge.target_id)? {
                if is_callable_node_label(&candidate.label) {
                    ids.insert(candidate.id);
                }
            }
        }
    }
    for candidate in store.list_nodes(project, "", &node.file_path, 0, 10_000)? {
        if !is_callable_node_label(&candidate.label) {
            continue;
        }
        let owned_by_qname =
            qname_owner_segment(&candidate.qualified_name) == Some(node.name.as_str());
        let owned_by_span = candidate.id != node.id
            && candidate.start_line > node.start_line
            && candidate.end_line <= node.end_line;
        if owned_by_qname || owned_by_span {
            ids.insert(candidate.id);
        }
    }
    Ok(ids.into_iter().collect())
}

fn callee_source_ids_for_symbols(
    store: &greppy_store::Store,
    project: &str,
    source_ids: &[i64],
) -> Result<Vec<i64>> {
    let mut out = std::collections::BTreeSet::new();
    for id in source_ids {
        out.insert(*id);
        let Some(node) = store.get_node(*id)? else {
            continue;
        };
        for owned in owned_callable_ids_for_type(store, project, &node)? {
            out.insert(owned);
        }
    }
    Ok(out.into_iter().collect())
}

fn targets_include_non_callable(store: &greppy_store::Store, target_ids: &[i64]) -> Result<bool> {
    for id in target_ids {
        if let Some(node) = store.get_node(*id)? {
            if !is_callable_node_label(&node.label) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn incoming_call_nodes_for_targets(
    store: &greppy_store::Store,
    target_ids: &[i64],
) -> Result<Vec<greppy_store::Node>> {
    let mut nodes = std::collections::BTreeMap::new();
    for target_id in target_ids {
        for edge in store.incoming_edges(*target_id, Some("CALLS"), 1024)? {
            if let std::collections::btree_map::Entry::Vacant(slot) = nodes.entry(edge.source_id) {
                if let Some(node) = store.get_node(edge.source_id)? {
                    slot.insert(node);
                }
            }
        }
    }
    Ok(nodes.into_values().collect())
}

/// Is `q` a single bare identifier — i.e. a "show me the definition of X"
/// / find-definition query rather than a natural-language research query?
///
/// A bare identifier is one whitespace-free token whose characters are all
/// identifier characters (letters, digits, `_`), starting with a letter or
/// `_`. This is the shape a literal-lookup query takes (`clamp_value`,
/// `processSvc100`, `to_minor_units`); natural-language queries used for
/// research (`clamp a value to a range`, `hash fingerprint of bytes`)
/// contain spaces and so are excluded. Used by `context` to decide whether
/// an exact-name definition lookup should return minimal, grep-shaped
/// output instead of padding with related/semantic spans.
fn is_bare_identifier(q: &str) -> bool {
    let mut chars = q.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Default cap (in lines) for a single source span emitted by
/// `greppy context`. Long definitions are truncated with a note so the
/// output stays compact for an agent's context window.
const CONTEXT_SPAN_CAP: usize = 60;

/// Default cap (in lines) for the per-node source span printed by the
/// `--code` flag on the navigation commands (who-calls / callees /
/// trace). Tighter than `context` because these commands
/// can emit many nodes.
const CODE_SPAN_CAP: usize = 25;

/// Default cap on the number of result rows printed by the navigation
/// commands (who-calls / callees). Forensics finding F1: a
/// hot symbol like `Store` has hundreds of incoming edges, so an uncapped
/// dump emits hundreds of lines — *more* tokens than a `grep` an agent
/// would otherwise run, defeating the whole point. We print the first
/// `NAV_LIMIT` rows (deterministically ordered) and a `… and N more`
/// footer; `--all` lifts the cap when the agent genuinely wants every site.
const NAV_LIMIT: usize = 40;
/// Rows of the impact tree before the count takes over: one screen, the same
/// law every other command obeys.
const IMPACT_TREE_LIMIT: usize = 40;

/// Tighter row cap used when `--code` is set on a navigation command.
/// Forensics finding F1b (token-bomb replay of `callees X --code`): with
/// `--code`, EACH result row carries up to `CODE_SPAN_CAP` (25) lines of
/// source, so the 40-row `NAV_LIMIT` would emit ~1000 lines / ~11 KB in a
/// single result on a high-fan-out symbol — far worse than the pointer-only
/// form. When bodies are attached we therefore show only the first few rows
/// (and the same `… and N more` footer), which keeps `--code` useful for
/// "show me the callers' bodies" without letting it flood the agent's
/// context. `--all` still lifts the cap for the rare exhaustive case.
const CODE_NAV_LIMIT: usize = 6;
const EXPAND_NAV_EVIDENCE_LIMIT: usize = 80;
const EXPAND_CALLSITE_LINES_PER_NODE: usize = 8;

/// Freshness budget for explicit navigation queries. Ordinary grep passthrough
/// never reaches this path. Large repositories under I/O pressure need enough
/// time to prove freshness without turning a transient timeout into EX_TEMPFAIL.
const NAV_FRESHNESS_BUDGET: std::time::Duration = std::time::Duration::from_millis(5_000);

/// Default result row cap for code-search surfaces. Text output should stay
/// grep-like and compact; JSON reports exact totals plus omitted rows.
const SEARCH_CODE_LIMIT: usize = 20;

/// Max width (in characters) of a single matched-line snippet printed by
/// `search-code` / the navigation content-fallback. Forensics finding F3: a
/// hit on a minified-JS line or an embedded data blob would otherwise dump
/// the entire multi-KB line straight into the agent's context. The `file:line`
/// location is always preserved, so the agent can open the exact line for the
/// full content; the snippet is only a preview.
const SNIPPET_WIDTH: usize = 200;

/// Clamp a code snippet to [`SNIPPET_WIDTH`] characters, appending a
/// `… (+N chars)` marker when truncated. Counts by `char` so multi-byte
/// UTF-8 is never split mid-codepoint.
fn clamp_snippet(snippet: &str) -> std::borrow::Cow<'_, str> {
    let count = snippet.chars().count();
    if count <= SNIPPET_WIDTH {
        return std::borrow::Cow::Borrowed(snippet);
    }
    let head: String = snippet.chars().take(SNIPPET_WIDTH).collect();
    std::borrow::Cow::Owned(format!("{head}… (+{} chars)", count - SNIPPET_WIDTH))
}

/// Sample-priority rank for CAPPED navigation output. Lower ranks first:
/// named definitions before `__file__` file anchors, product code before
/// test code. Used only to pick WHICH rows land inside the printed sample
/// when truncation applies — counts, footers and `--all` are unaffected.
fn nav_sample_rank(file_path: &str, name: &str) -> (u8, u8) {
    let anchor = u8::from(name == "__file__");
    let test = u8::from(
        file_path.contains("/tests/")
            || file_path.contains("/test/")
            || file_path.starts_with("tests/")
            || file_path.starts_with("test/")
            || file_path.contains(".test.")
            || file_path.contains("_test.")
            || file_path.contains(".spec."),
    );
    (anchor, test)
}

#[derive(Debug, Clone)]
struct ExpandHandle {
    id: String,
    summary: String,
}

struct ExpandEvidenceNode<'a> {
    title: String,
    node: &'a greppy_store::Node,
    site_lines: Vec<u32>,
    extra_json: serde_json::Value,
}

impl ExpandHandle {
    fn json_value(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "available": true,
            "kind": "evidence_pack",
            "summary": self.summary,
        })
    }
}

fn expand_ttl_secs() -> u64 {
    std::env::var(ENV_EXPAND_TTL_SECS)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(greppy_store::DEFAULT_EXPAND_TTL_SECS)
}

fn expand_summary_text(summary: &serde_json::Value) -> String {
    summary
        .get("text")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| "evidence pack".into())
}

fn line_span(file_path: &str, start_line: i64, end_line: i64) -> String {
    if end_line > 0 && end_line >= start_line {
        format!("{file_path}:{start_line}-{end_line}")
    } else {
        format!("{file_path}:{start_line}")
    }
}

fn node_line_span(node: &greppy_store::Node) -> String {
    line_span(&node.file_path, node.start_line, node.end_line)
}

fn sorted_site_lines(lines: Option<&Vec<u32>>) -> Vec<u32> {
    let mut out = lines.cloned().unwrap_or_default();
    out.sort_unstable();
    out.dedup();
    out.truncate(EXPAND_CALLSITE_LINES_PER_NODE);
    out
}

fn append_node_evidence(
    out: &mut String,
    root: &std::path::Path,
    node: &greppy_store::Node,
    title: &str,
    site_lines: &[u32],
) {
    out.push_str(&format!("== {title} ({}) ==\n", node_line_span(node)));
    if !site_lines.is_empty() {
        out.push_str("callsites:\n");
        for line in site_lines {
            if let Some(text) = read_source_line(root, &node.file_path, *line) {
                out.push_str(&format!("  {}:{}: {}\n", node.file_path, line, text));
            }
        }
    }
    if let Some(span) = read_span(
        root,
        &node.file_path,
        node.start_line,
        node.end_line,
        CODE_SPAN_CAP,
        false,
    ) {
        out.push_str("source:\n");
        out.push_str(&span);
        if !span.ends_with('\n') {
            out.push('\n');
        }
    } else {
        out.push_str("source unavailable\n");
    }
    out.push('\n');
}

fn append_span_evidence(
    out: &mut String,
    root: &std::path::Path,
    title: &str,
    file_path: &str,
    start_line: i64,
    end_line: i64,
    cap: usize,
) {
    out.push_str(&format!(
        "== {title} ({}) ==\n",
        line_span(file_path, start_line, end_line)
    ));
    if let Some(span) = read_span(root, file_path, start_line, end_line, cap, false) {
        out.push_str(&span);
        if !span.ends_with('\n') {
            out.push('\n');
        }
    } else {
        out.push_str("source unavailable\n");
    }
    out.push('\n');
}

fn current_graph_generation_or_zero(store: &greppy_store::Store, root: Option<&str>) -> u64 {
    current_graph_generation(store, root).unwrap_or(0)
}

fn node_hit_json(node: &greppy_store::Node) -> serde_json::Value {
    serde_json::json!({
        "qualified_name": &node.qualified_name,
        // AGENTS.md prints every result as `qualified_name file:line`; the JSON
        // carries the same two fields under the same names, plus the span.
        "file": &node.file_path,
        "line": node.start_line,
        "file_path": &node.file_path,
        "start_line": node.start_line,
        "end_line": node.end_line,
    })
}

#[allow(clippy::too_many_arguments)]
fn nav_counts_json(
    store: &greppy_store::Store,
    root: Option<&str>,
    command: &str,
    symbol: &str,
    project: &str,
    symbol_found: bool,
    total_exact: usize,
    shown: usize,
    all: bool,
    hits: Vec<serde_json::Value>,
) -> Result<()> {
    nav_counts_json_with_expand(
        store,
        root,
        command,
        symbol,
        project,
        symbol_found,
        total_exact,
        shown,
        all,
        hits,
        None,
        &crate::nav::UnresolvedReceiverReport::none(),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn nav_counts_json_with_expand(
    store: &greppy_store::Store,
    root: Option<&str>,
    command: &str,
    symbol: &str,
    project: &str,
    symbol_found: bool,
    total_exact: usize,
    shown: usize,
    all: bool,
    hits: Vec<serde_json::Value>,
    expand: Option<&ExpandHandle>,
    unresolved_receivers: &crate::nav::UnresolvedReceiverReport,
    unresolved_factories: Option<&crate::nav::FactoryReceiverPage>,
) -> Result<()> {
    let omitted = total_exact.saturating_sub(shown);
    let freshness = nav_freshness_json(store, root, project);
    let fresh = freshness
        .get("fresh")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let incomplete_providers = query_incomplete_provider_json(store, project, command)?;
    // Rule 3: a one-symbol answer is a batch of one. The caller parses ONE
    // shape — `targets` plus per-hit attribution — however many symbols it
    // named.
    let mut hits = hits;
    for hit in &mut hits {
        if hit.get("target").is_none() {
            hit["target"] = serde_json::json!(symbol);
        }
    }
    let mut v = serde_json::json!({
        "command": command,
        "symbol": symbol,
        "targets": [{
            "symbol": symbol,
            "symbol_found": symbol_found,
            "total_exact": total_exact,
        }],
        "project": project,
        "symbol_found": symbol_found,
        "fresh": fresh,
        "freshness": freshness,
        "provider_complete": incomplete_providers.is_empty(),
        "incomplete_provider_count": incomplete_providers.len(),
        "incomplete_providers": incomplete_providers,
        "total_exact": total_exact,
        "shown": shown,
        "omitted": omitted,
        "truncated": omitted > 0,
        "all": all,
        "hits": hits,
    });
    if let Some(unresolved) = unresolved_factories.filter(|page| page.total > 0) {
        v["unresolved_factory_receivers"] = serde_json::json!(unresolved.rows);
        v["unresolved_factory_total"] = serde_json::json!(unresolved.total);
        v["unresolved_factory_omitted"] = serde_json::json!(unresolved.omitted);
        v["unresolved_factory_truncated"] = serde_json::json!(unresolved.omitted > 0);
        v["callees_incomplete"] = serde_json::json!(true);
        v["next"] = serde_json::json!(format!("greppy read {symbol}"));
        v["targets"][0]["callees_incomplete"] = serde_json::json!(true);
        v["targets"][0]["unresolved_factory_total"] = serde_json::json!(unresolved.total);
        v["targets"][0]["unresolved_factory_omitted"] = serde_json::json!(unresolved.omitted);
        v["targets"][0]["unresolved_factory_truncated"] = serde_json::json!(unresolved.omitted > 0);
    }
    if !symbol_found {
        let miss = symbol_miss_json(store, project, symbol);
        v["suggestions"] = miss["suggestions"].clone();
        v["next"] = miss["next"].clone();
    }
    if let Some(expand) = expand {
        v["expand"] = expand.json_value();
    }
    if unresolved_receivers.incomplete() {
        if !unresolved_receivers.rows.is_empty() {
            v["unresolved_receivers"] = serde_json::json!(unresolved_receivers.rows);
        }
        v["callers_incomplete"] = serde_json::json!(true);
        v["unresolved_omitted"] = serde_json::json!(unresolved_receivers.omitted);
        v["unresolved_truncated"] = serde_json::json!(unresolved_receivers.truncated);
        if let Some(targets) = v.get_mut("targets").and_then(|value| value.as_array_mut()) {
            for target in targets {
                if let Some(entry) = target.as_object_mut() {
                    entry.insert("callers_incomplete".into(), serde_json::json!(true));
                    entry.insert(
                        "unresolved_omitted".into(),
                        serde_json::json!(unresolved_receivers.omitted),
                    );
                    entry.insert(
                        "unresolved_truncated".into(),
                        serde_json::json!(unresolved_receivers.truncated),
                    );
                }
            }
        }
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&v)
            .map_err(|e| Error::Invalid(format!("serialize nav JSON: {e}")))?
    );
    Ok(())
}

fn incomplete_provider_json(
    store: &greppy_store::Store,
    project: &str,
) -> Result<Vec<serde_json::Value>> {
    incomplete_provider_json_for_edges(store, project, &[])
}

/// Provider completeness for a graph answer is scoped to the relations that
/// answer actually reads. A provider may be broadly partial because it omits
/// semantic, infrastructure, or history edges while still fully covering a
/// navigation command's CALLS/USAGE union. File failures remain relevant for
/// every relation because they can remove otherwise-supported edges.
fn incomplete_provider_json_for_edges(
    store: &greppy_store::Store,
    project: &str,
    required_edge_classes: &[&str],
) -> Result<Vec<serde_json::Value>> {
    Ok(store
        .list_provider_states(project)?
        .into_iter()
        .filter(|p| !is_noncode_provider(&p.status, &p.language))
        .filter(|p| {
            p.files_failed > 0
                || if required_edge_classes.is_empty() {
                    p.is_incomplete()
                } else {
                    required_edge_classes
                        .iter()
                        .any(|class| !p.supports_edge_class(class))
                }
        })
        .map(|p| {
            // Agent responses only need to know which language is partial.
            // Per-edge-class and per-file diagnostics belong to doctor and
            // diagnostics JSON; repeating them on every query wastes tokens.
            serde_json::json!({
                "language": p.language,
                "status": p.status,
            })
        })
        .collect())
}

const WHO_CALLS_PROVIDER_EDGE_CLASSES: &[&str] = &["calls", "usages"];
const CALLS_PROVIDER_EDGE_CLASSES: &[&str] = &["calls"];

fn provider_edge_classes_for_command(command: &str) -> &'static [&'static str] {
    match command {
        // dispatch_who_calls and the batched equivalent both read the incoming
        // union of CALLS and USAGE edges.
        "who-calls" => WHO_CALLS_PROVIDER_EDGE_CLASSES,
        "callees" => CALLS_PROVIDER_EDGE_CLASSES,
        _ => &[],
    }
}

fn provider_edge_classes_for_graph_edges(edge_types: &[&str]) -> Vec<&'static str> {
    let mut classes = Vec::new();
    for edge_type in edge_types {
        let class = match *edge_type {
            "CALLS" => "calls",
            "USAGE" | "USES" => "usages",
            "TYPE_REF" => "type_refs",
            "IMPORTS" => "imports",
            // Unknown/custom graph relations have no trustworthy provider
            // capability mapping, so retain broad completeness semantics.
            _ => return Vec::new(),
        };
        if !classes.contains(&class) {
            classes.push(class);
        }
    }
    classes
}

fn query_incomplete_provider_json(
    store: &greppy_store::Store,
    project: &str,
    command: &str,
) -> Result<Vec<serde_json::Value>> {
    incomplete_provider_json_for_edges(store, project, provider_edge_classes_for_command(command))
}

fn graph_edge_incomplete_provider_json(
    store: &greppy_store::Store,
    project: &str,
    edge_types: &[&str],
) -> Result<Vec<serde_json::Value>> {
    let required = provider_edge_classes_for_graph_edges(edge_types);
    incomplete_provider_json_for_edges(store, project, &required)
}

/// A provider row is "non-code noise" when it exists only because the indexer
/// saw a file it does not parse as source — snapshot/fixture artifacts like
/// `.stderr`, `.snap`, `.snapshot`, or any other unrecognised extension. These
/// map to `Language::Unsupported`, whose provider `status` is `"unsupported"`
/// and whose `language` reads `"file extension .<ext>"` / `"no file
/// extension"`. Such a provider has NO call/usage edges to miss, so counting it
/// as an "incomplete provider" wrongly told agents the code call-graph was
/// partial — the r061 28-round reconciliation blowup. Agent-facing provider
/// metadata therefore reports only real code providers.
fn is_noncode_provider(status: &str, language: &str) -> bool {
    status == "unsupported"
        || language.starts_with("file extension .")
        || language == "no file extension"
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderPolicy {
    Metadata,
    RequireComplete,
}

fn provider_incomplete_skip_message(command: &str, incomplete_count: usize) -> String {
    format!(
        "{command}: skipped indexed provider-dependent output because {incomplete_count} language provider(s) are incomplete; set {ENV_PROVIDER_POLICY}=metadata for metadata-only mode or re-index after provider acceptance"
    )
}

fn provider_incomplete_skip_json(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
    command: &str,
    incomplete_providers: &[serde_json::Value],
    extra: serde_json::Value,
    empty_collection_field: &str,
) -> Result<()> {
    let freshness = nav_freshness_json(store, root, project);
    let fresh = freshness
        .get("fresh")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let mut obj = serde_json::Map::new();
    obj.insert("command".into(), serde_json::json!(command));
    obj.insert(
        "status".into(),
        serde_json::json!("skipped_incomplete_provider"),
    );
    obj.insert("project".into(), serde_json::json!(project));
    obj.insert("fresh".into(), serde_json::json!(fresh));
    obj.insert("freshness".into(), freshness);
    obj.insert("provider_complete".into(), serde_json::json!(false));
    obj.insert(
        "incomplete_provider_count".into(),
        serde_json::json!(incomplete_providers.len()),
    );
    obj.insert(
        "incomplete_providers".into(),
        serde_json::json!(incomplete_providers),
    );
    obj.insert("total_exact".into(), serde_json::json!(0));
    obj.insert("shown".into(), serde_json::json!(0));
    obj.insert("omitted".into(), serde_json::json!(0));
    obj.insert("truncated".into(), serde_json::json!(false));
    if let serde_json::Value::Object(extra) = extra {
        for (key, value) in extra {
            obj.insert(key, value);
        }
    }
    obj.insert(empty_collection_field.into(), serde_json::json!([]));
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::Value::Object(obj)).map_err(|e| {
            Error::Invalid(format!("serialize provider policy JSON for {command}: {e}"))
        })?
    );
    Ok(())
}

struct ImpactJsonMeta<'a> {
    direction: &'a str,
    edge_type: &'a str,
    edge_types: &'a [&'a str],
    max_hops: usize,
    scope: &'a str,
}

struct ImpactEdgeSpec<'a> {
    mode: &'a str,
    edge_types: Vec<&'a str>,
}

fn impact_edge_spec<'a>(
    direction: greppy_search::ReachDirection,
    requested_edge: Option<&'a str>,
) -> ImpactEdgeSpec<'a> {
    match requested_edge {
        None if matches!(direction, greppy_search::ReachDirection::Incoming) => ImpactEdgeSpec {
            mode: "all_references",
            edge_types: greppy_search::REFERENCE_EDGE_TYPES.to_vec(),
        },
        None => ImpactEdgeSpec {
            mode: "CALLS",
            edge_types: vec!["CALLS"],
        },
        Some(edge) => ImpactEdgeSpec {
            mode: edge,
            edge_types: vec![edge],
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn impact_counts_json(
    store: &greppy_store::Store,
    root: Option<&str>,
    symbol: &str,
    project: &str,
    symbol_found: bool,
    total_exact: usize,
    shown: usize,
    all: bool,
    meta: ImpactJsonMeta<'_>,
    hits: Vec<serde_json::Value>,
) -> Result<()> {
    impact_counts_json_with_expand(
        store,
        root,
        symbol,
        project,
        symbol_found,
        total_exact,
        shown,
        all,
        meta,
        hits,
        Vec::new(),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn impact_counts_json_with_expand(
    store: &greppy_store::Store,
    root: Option<&str>,
    symbol: &str,
    project: &str,
    symbol_found: bool,
    total_exact: usize,
    shown: usize,
    all: bool,
    meta: ImpactJsonMeta<'_>,
    hits: Vec<serde_json::Value>,
    tests: Vec<serde_json::Value>,
    expand: Option<&ExpandHandle>,
) -> Result<()> {
    let omitted = total_exact.saturating_sub(shown);
    let freshness = nav_freshness_json(store, root, project);
    let fresh = freshness
        .get("fresh")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    // Only providers for the relations impact actually reads count toward
    // completeness; non-code snapshot rows are filtered by the shared helper.
    let incomplete_providers =
        graph_edge_incomplete_provider_json(store, project, meta.edge_types)?;
    // Rule 3: the one-symbol answer has the same shape as a batch of several.
    let mut hits = hits;
    for hit in &mut hits {
        if hit.get("target").is_none() {
            hit["target"] = serde_json::json!(symbol);
        }
    }
    let mut v = serde_json::json!({
        "command": "impact",
        "symbol": symbol,
        "targets": [{
            "symbol": symbol,
            "symbol_found": symbol_found,
            "total_exact": total_exact,
            "tests": tests,
        }],
        "project": project,
        "symbol_found": symbol_found,
        "fresh": fresh,
        "freshness": freshness,
        "provider_complete": incomplete_providers.is_empty(),
        "incomplete_provider_count": incomplete_providers.len(),
        "incomplete_providers": incomplete_providers,
        "scope": meta.scope,
        "direction": meta.direction,
        "edge_type": meta.edge_type,
        "edge_types": meta.edge_types,
        "max_hops": meta.max_hops,
        "total_exact": total_exact,
        "shown": shown,
        "omitted": omitted,
        "truncated": omitted > 0,
        "all": all,
        "hits": hits,
    });
    if let Some(expand) = expand {
        v["expand"] = expand.json_value();
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&v)
            .map_err(|e| Error::Invalid(format!("serialize impact JSON: {e}")))?
    );
    Ok(())
}

struct TraceJsonMeta<'a> {
    direction: &'a str,
    edge_type: Option<&'a str>,
    max_depth: usize,
}

fn trace_step_json(step: &greppy_search::TraceStep) -> serde_json::Value {
    let edge = step.edge.as_ref().map(|e| {
        serde_json::json!({
            "id": e.id,
            "edge_type": &e.edge_type,
            "source_id": e.source_id,
            "target_id": e.target_id,
        })
    });
    match &step.node {
        Some(node) => serde_json::json!({
            "depth": step.depth,
            "node_id": step.node_id,
            "qualified_name": &node.qualified_name,
            "name": &node.name,
            "label": &node.label,
            "file_path": &node.file_path,
            "start_line": node.start_line,
            "end_line": node.end_line,
            "via_edge": edge,
        }),
        None => serde_json::json!({
            "depth": step.depth,
            "node_id": step.node_id,
            "qualified_name": serde_json::Value::Null,
            "name": serde_json::Value::Null,
            "label": serde_json::Value::Null,
            "file_path": serde_json::Value::Null,
            "start_line": serde_json::Value::Null,
            "end_line": serde_json::Value::Null,
            "via_edge": edge,
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn trace_counts_json(
    store: &greppy_store::Store,
    root: Option<&str>,
    symbol: &str,
    project: &str,
    symbol_found: bool,
    meta: TraceJsonMeta<'_>,
    total_exact: usize,
    steps: &[greppy_search::TraceStep],
) -> Result<()> {
    let freshness = nav_freshness_json(store, root, project);
    let fresh = freshness
        .get("fresh")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let incomplete_providers = incomplete_provider_json(store, project)?;
    let step_json: Vec<_> = steps.iter().map(trace_step_json).collect();
    let shown = step_json.len();
    let omitted = total_exact.saturating_sub(shown);
    let v = serde_json::json!({
        "command": "trace",
        "symbol": symbol,
        "project": project,
        "symbol_found": symbol_found,
        "fresh": fresh,
        "freshness": freshness,
        "provider_complete": incomplete_providers.is_empty(),
        "incomplete_provider_count": incomplete_providers.len(),
        "incomplete_providers": incomplete_providers,
        "scope": "bounded_bfs",
        "direction": meta.direction,
        "edge_type": meta.edge_type,
        "max_depth": meta.max_depth,
        "total_exact": total_exact,
        "shown": shown,
        "omitted": omitted,
        "truncated": omitted > 0,
        "steps": step_json,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&v)
            .map_err(|e| Error::Invalid(format!("serialize trace JSON: {e}")))?
    );
    Ok(())
}

fn graph_row_json(row: &greppy_search::graph::SearchGraphRow) -> serde_json::Value {
    serde_json::json!({
        "node_id": row.id,
        "qualified_name": &row.qualified_name,
        "name": &row.name,
        "label": &row.label,
        "file_path": &row.file_path,
        "start_line": row.start_line,
        "end_line": row.end_line,
    })
}

fn degree_hit_json(hit: &greppy_search::DegreeRanked) -> serde_json::Value {
    let mut v = graph_row_json(&hit.node);
    if let Some(obj) = v.as_object_mut() {
        obj.insert("degree".to_string(), serde_json::json!(hit.degree));
    }
    v
}

struct DegreeJsonMeta<'a> {
    command: &'a str,
    direction: &'a str,
    edge_type: &'a str,
    requested_limit: usize,
    effective_limit: usize,
}

fn degree_counts_json(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
    total_exact: usize,
    hits: &[greppy_search::DegreeRanked],
    meta: DegreeJsonMeta<'_>,
) -> Result<()> {
    let shown = hits.len();
    let omitted = total_exact.saturating_sub(shown);
    let freshness = nav_freshness_json(store, root, project);
    let fresh = freshness
        .get("fresh")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let incomplete_providers = incomplete_provider_json(store, project)?;
    let hit_json: Vec<_> = hits.iter().map(degree_hit_json).collect();
    let v = serde_json::json!({
        "command": meta.command,
        "project": project,
        "fresh": fresh,
        "freshness": freshness,
        "provider_complete": incomplete_providers.is_empty(),
        "incomplete_provider_count": incomplete_providers.len(),
        "incomplete_providers": incomplete_providers,
        "scope": "degree_rank",
        "direction": meta.direction,
        "edge_type": meta.edge_type,
        "requested_limit": meta.requested_limit,
        "limit": meta.effective_limit,
        "total_exact": total_exact,
        "shown": shown,
        "omitted": omitted,
        "truncated": omitted > 0,
        "hits": hit_json,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&v)
            .map_err(|e| Error::Invalid(format!("serialize degree JSON: {e}")))?
    );
    Ok(())
}

fn graph_locate_json(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
    file_path: &str,
    line: i64,
    hit: Option<&greppy_search::graph::SearchGraphRow>,
    match_kind: Option<&str>,
) -> Result<()> {
    let freshness = nav_freshness_json(store, root, project);
    let fresh = freshness
        .get("fresh")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let incomplete_providers = incomplete_provider_json(store, project)?;
    let hits: Vec<_> = hit.into_iter().map(graph_row_json).collect();
    let total_exact = hits.len();
    let v = serde_json::json!({
        "command": "graph-locate",
        "project": project,
        "file_path": file_path,
        "line": line,
        "location_found": total_exact == 1,
        "match_kind": match_kind,
        "fresh": fresh,
        "freshness": freshness,
        "provider_complete": incomplete_providers.is_empty(),
        "incomplete_provider_count": incomplete_providers.len(),
        "incomplete_providers": incomplete_providers,
        "scope": "file_line_innermost_symbol",
        "total_exact": total_exact,
        "shown": total_exact,
        "omitted": 0,
        "truncated": false,
        "hits": hits,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&v)
            .map_err(|e| Error::Invalid(format!("serialize graph-locate JSON: {e}")))?
    );
    Ok(())
}

struct PathJsonMeta<'a> {
    edge_type: &'a str,
    max_hops: usize,
    reason: Option<&'a str>,
}

#[allow(clippy::too_many_arguments)]
fn path_counts_json(
    store: &greppy_store::Store,
    root: Option<&str>,
    from: &str,
    to: &str,
    project: &str,
    from_found: bool,
    to_found: bool,
    path: Option<&greppy_search::GraphPath>,
    meta: PathJsonMeta<'_>,
) -> Result<()> {
    let freshness = nav_freshness_json(store, root, project);
    let fresh = freshness
        .get("fresh")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let incomplete_providers =
        graph_edge_incomplete_provider_json(store, project, &[meta.edge_type])?;
    let steps: Vec<_> = path
        .map(|p| p.rows.iter().map(graph_row_json).collect())
        .unwrap_or_default();
    let step_count = steps.len();
    let hops = path
        .map(|p| serde_json::json!(p.hops))
        .unwrap_or(serde_json::Value::Null);
    let v = serde_json::json!({
        "command": "path",
        "from": from,
        "to": to,
        "project": project,
        "from_found": from_found,
        "to_found": to_found,
        "path_found": path.is_some(),
        "reason": meta.reason,
        "fresh": fresh,
        "freshness": freshness,
        "provider_complete": incomplete_providers.is_empty(),
        "incomplete_provider_count": incomplete_providers.len(),
        "incomplete_providers": incomplete_providers,
        "scope": "shortest_path",
        "direction": "outgoing",
        "edge_type": meta.edge_type,
        "max_hops": meta.max_hops,
        "hops": hops,
        "total_exact": step_count,
        "shown": step_count,
        "omitted": 0,
        "truncated": false,
        "steps": steps,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&v)
            .map_err(|e| Error::Invalid(format!("serialize path JSON: {e}")))?
    );
    Ok(())
}

fn nav_freshness_json(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
) -> serde_json::Value {
    nav_freshness_json_with_policy(store, root, project, false)
}

fn nav_freshness_json_uncached(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
) -> serde_json::Value {
    nav_freshness_json_with_policy(store, root, project, true)
}

/// A drift verdict costs a walk of the whole checkout, and one command asks
/// for it at several gates. For a few seconds the verdict of the same
/// published generation is reused; a fresh verdict never is, so a change made
/// after it is always seen.
const DRIFT_VERDICT_REUSE: std::time::Duration = std::time::Duration::from_secs(5);

/// A command that asks several questions of one index compares the checkout
/// with it once: every verdict, a fresh one included, holds for the command.
static REUSE_EVERY_VERDICT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(crate) fn reuse_freshness_verdicts_for_this_command() {
    REUSE_EVERY_VERDICT.store(true, std::sync::atomic::Ordering::Relaxed);
}

type DriftVerdict = (String, std::time::Instant, serde_json::Value);

static DRIFT_VERDICTS: std::sync::Mutex<Vec<DriftVerdict>> = std::sync::Mutex::new(Vec::new());

fn drift_verdict_key(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
) -> Option<String> {
    let root = resolve_root(root).ok()?;
    let generation = store
        .get_workspace_state(root.to_string_lossy().as_ref())
        .ok()??
        .graph_generation;
    let scope = discover_overrides_from_env().ok()?.scope_key();
    Some(format!(
        "{}\n{project}\n{scope}\n{generation}",
        root.display()
    ))
}

fn nav_freshness_json_with_policy(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
    force_uncached: bool,
) -> serde_json::Value {
    let key = drift_verdict_key(store, root, project);
    let every = REUSE_EVERY_VERDICT.load(std::sync::atomic::Ordering::Relaxed);
    if let (Some(key), Ok(mut verdicts)) = (key.as_ref(), DRIFT_VERDICTS.lock()) {
        verdicts.retain(|(_, taken, _)| every || taken.elapsed() < DRIFT_VERDICT_REUSE);
        if let Some((_, _, verdict)) = verdicts.iter().find(|(known, _, _)| known == key) {
            return verdict.clone();
        }
    }
    let step = std::time::Instant::now();
    let freshness = walked_freshness_json(store, root, project, force_uncached);
    greppy_core::profile::step("freshness: compare the checkout with the index", step);
    // Changed files, not a fingerprint that only needs its metadata renewed.
    let drifted = freshness.get("state").and_then(serde_json::Value::as_str) == Some("drift")
        && freshness
            .get("stale_file_count")
            .and_then(serde_json::Value::as_u64)
            .is_some_and(|files| files > 0);
    if let (true, Some(key), Ok(mut verdicts)) = (drifted || every, key, DRIFT_VERDICTS.lock()) {
        verdicts.push((key, std::time::Instant::now(), freshness.clone()));
    }
    freshness
}

fn walked_freshness_json(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
    force_uncached: bool,
) -> serde_json::Value {
    let overrides = match discover_overrides_from_env() {
        Ok(overrides) => overrides,
        Err(e) => {
            return serde_json::json!({
                "fresh": false,
                "state": "config_error",
                "reasons": [e.to_string()],
                "elapsed_ms": 0,
                "discover_scope": "invalid",
                "discover_scope_env": {
                    "include": ENV_DISCOVER_INCLUDE,
                    "exclude": ENV_DISCOVER_EXCLUDE,
                },
            });
        }
    };
    let discover_scope = overrides.scope_key();
    let root_path = match resolve_root(root) {
        Ok(path) => path,
        Err(e) => {
            return serde_json::json!({
                "fresh": false,
                "state": "unknown",
                "reasons": [format!("resolve root failed: {e}")],
                "elapsed_ms": 0,
                "discover_scope": discover_scope,
                "discover_scope_env": {
                    "include": ENV_DISCOVER_INCLUDE,
                    "exclude": ENV_DISCOVER_EXCLUDE,
                },
            });
        }
    };
    if discover_scope == "default" {
        match crate::store_cow::overlay_freshness_proof(&root_path, store, project) {
            Ok(Some(crate::store_cow::OverlayFreshnessProof::Fresh { total_inventory })) => {
                return serde_json::json!({
                    "fresh": true,
                    "state": "fresh",
                    "reasons": [],
                    "elapsed_ms": 0,
                    "stale_file_count": 0,
                    "changed_paths": [],
                    "total_inventory": total_inventory,
                    "ttl_hit": false,
                    "source": "verified_store_cow_overlay",
                    "discover_scope": discover_scope,
                    "discover_scope_env": {
                        "include": ENV_DISCOVER_INCLUDE,
                        "exclude": ENV_DISCOVER_EXCLUDE,
                    },
                });
            }
            Ok(Some(crate::store_cow::OverlayFreshnessProof::Stale {
                changed_paths,
                reason,
            })) => {
                return serde_json::json!({
                    "fresh": false,
                    "state": "drift",
                    "reasons": [reason],
                    "elapsed_ms": 0,
                    "stale_file_count": changed_paths.len(),
                    "changed_paths": changed_paths,
                    "total_inventory": null,
                    "ttl_hit": false,
                    "source": "verified_store_cow_overlay",
                    "discover_scope": discover_scope,
                    "discover_scope_env": {
                        "include": ENV_DISCOVER_INCLUDE,
                        "exclude": ENV_DISCOVER_EXCLUDE,
                    },
                });
            }
            Ok(None) => {}
            Err(error) => {
                return serde_json::json!({
                    "fresh": false,
                    "state": "unknown",
                    "reasons": [format!("Store-CoW freshness proof failed: {error}")],
                    "elapsed_ms": 0,
                    "stale_file_count": null,
                    "changed_paths": null,
                    "total_inventory": null,
                    "ttl_hit": false,
                    "source": "verified_store_cow_overlay",
                    "discover_scope": discover_scope,
                    "discover_scope_env": {
                        "include": ENV_DISCOVER_INCLUDE,
                        "exclude": ENV_DISCOVER_EXCLUDE,
                    },
                });
            }
        }
    }
    let report = if force_uncached {
        greppy_freshness::check_files_report_with_ttl(
            store,
            &root_path,
            project,
            NAV_FRESHNESS_BUDGET,
            &overrides,
            std::time::Duration::ZERO,
        )
    } else {
        greppy_freshness::check_files_report_with_overrides(
            store,
            &root_path,
            project,
            NAV_FRESHNESS_BUDGET,
            &overrides,
        )
    };
    match report {
        Ok(report) => {
            let (fresh, state_name, reasons) = match report.state.outcome {
                greppy_freshness::FreshnessOutcome::Fresh => (true, "fresh", Vec::<String>::new()),
                greppy_freshness::FreshnessOutcome::Cold => {
                    (false, "cold", vec!["no persisted workspace state".into()])
                }
                greppy_freshness::FreshnessOutcome::RootMismatch => {
                    (false, "drift", vec!["workspace root mismatch".into()])
                }
                greppy_freshness::FreshnessOutcome::Stale { reasons } => (false, "drift", reasons),
                greppy_freshness::FreshnessOutcome::Unknown { reasons } => {
                    (false, "unknown", reasons)
                }
            };
            let mut freshness = serde_json::json!({
                "fresh": fresh,
                "state": state_name,
                "reasons": reasons,
                "elapsed_ms": report.state.elapsed.as_millis(),
                // D2: how far the index has drifted. `null` when the
                // check could not enumerate changes (cold store, budget
                // exhausted, walk failure).
                "stale_file_count": report.changed_paths.as_ref().map(Vec::len),
                "changed_paths": report.changed_paths,
                "total_inventory": report.total_inventory,
                "ttl_hit": report.ttl_hit,
                "discover_scope": discover_scope,
                "discover_scope_env": {
                    "include": ENV_DISCOVER_INCLUDE,
                    "exclude": ENV_DISCOVER_EXCLUDE,
                },
            });
            // An active writer prevents persisting a metadata-only fingerprint
            // update, not reading content-equivalent graph rows. The completed
            // inventory proof above must establish zero changed files and no
            // root, scope, indexer-version or unknown-state drift. Keep the
            // pending metadata visible rather than pretending it was persisted.
            if metadata_only_fingerprint_drift(&freshness) && workspace_writer_active(root) {
                freshness["metadata_drift_reasons"] = freshness["reasons"].clone();
                freshness["metadata_refresh_pending"] = serde_json::json!(true);
                freshness["source"] = serde_json::json!("verified_published_snapshot");
                freshness["fresh"] = serde_json::json!(true);
                freshness["state"] = serde_json::json!("fresh");
                freshness["reasons"] = serde_json::json!([]);
            }
            freshness
        }
        Err(e) => serde_json::json!({
            "fresh": false,
            "state": "unknown",
            "reasons": [format!("freshness check failed: {e}")],
            "elapsed_ms": NAV_FRESHNESS_BUDGET.as_millis(),
            "discover_scope": discover_scope,
            "discover_scope_env": {
                "include": ENV_DISCOVER_INCLUDE,
                "exclude": ENV_DISCOVER_EXCLUDE,
            },
        }),
    }
}

/// Fresh-or-fallback policy for indexed query surfaces. Only `Fresh` may
/// expose graph or embedding rows. `Refuse` carries cold, drift, refreshing,
/// unknown, or failed state; callers either use a live filesystem backend or
/// return EX_TEMPFAIL.
enum FreshnessServe {
    Fresh(serde_json::Value),
    Refuse(serde_json::Value),
}

impl FreshnessServe {
    /// The freshness JSON to embed in the command's payload, whatever
    /// the verdict was.
    fn freshness(&self) -> &serde_json::Value {
        match self {
            FreshnessServe::Fresh(f) | FreshnessServe::Refuse(f) => f,
        }
    }
}

/// Auto-reindex caps: a content refresh is considered only for a small drift,
/// and a full non-overlay store is rebuilt inline only when the complete
/// indexed inventory is also small. Vector-backed stores are always refreshed
/// in the observable background because model loading alone can take minutes.
const AUTO_REINDEX_MAX_FILES: usize = 10;
const AUTO_REINDEX_INLINE_MAX_INDEXED_FILES: i64 = 128;

/// Kill switch for automatic inline/background refresh (`0`/`false` disables).
const ENV_AUTO_REINDEX: &str = "GREPPY_AUTO_REINDEX";

fn auto_reindex_enabled() -> bool {
    match std::env::var(ENV_AUTO_REINDEX) {
        Ok(raw) => !matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off"
        ),
        Err(_) => true,
    }
}

/// A read command indexes or refreshes only a small repository by itself.
/// On a larger one that is minutes of work for the whole host, so the read
/// answers with what there is and names `greppy index`.
const ENV_AUTO_INDEX_MAX_FILES: &str = "GREPPY_AUTO_INDEX_MAX_FILES";
const DEFAULT_AUTO_INDEX_MAX_FILES: usize = 2_000;
/// Lifts the size limit: reads index and refresh a repository of any size.
const ENV_AUTO_INDEX: &str = "GREPPY_AUTO_INDEX";

/// Above this many files a repository is large: index work on it is minutes
/// for the whole host.
fn large_repository_files() -> usize {
    std::env::var(ENV_AUTO_INDEX_MAX_FILES)
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_AUTO_INDEX_MAX_FILES)
}

/// How large a repository a read indexes by itself; `None`: any.
fn auto_index_file_limit() -> Option<usize> {
    let lifted = std::env::var(ENV_AUTO_INDEX).is_ok_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on"
        )
    });
    (!lifted).then(large_repository_files)
}

/// Whether index work on a checkout of `files` files is left to `greppy
/// index`: a read on a large repository leaves it, a symbol edit never does.
pub(crate) fn read_leaves_index_work(files: usize) -> bool {
    !freshness::waits_for_the_whole_index()
        && auto_index_file_limit().is_some_and(|limit| files > limit)
}

/// Whether this command may index or refresh a checkout of `files` files as
/// a side effect. A symbol edit always may: it cannot plan on a stale graph.
pub(crate) fn may_index_by_itself(files: impl FnOnce() -> usize) -> bool {
    auto_reindex_enabled()
        && (freshness::waits_for_the_whole_index()
            || auto_index_file_limit().is_none_or(|limit| files() <= limit))
}

/// The heavy job the host gate exists for: a repository too large for a read
/// to index by itself, with no published index and no other clone's index to
/// start from. Refreshing an index, or starting from a sibling's, is bounded
/// work and runs at once.
fn first_index_from_sources_of_large_repository(
    path: Option<&str>,
    root: Option<&str>,
) -> Result<bool> {
    if std::env::var_os("GREPPY_BACKGROUND_JOB").is_some() {
        return Ok(false);
    }
    let (_, root) = indexing::index_target_and_root(path, root)?;
    let published = sibling_seed::has_published_graph(&workspace_locator::store_path(&root), &root);
    Ok(!published
        && !sibling_seed::available(&root)
        && checkout_file_count(&root) > large_repository_files())
}

/// How many files the checkout tracks, counted only as far as the limit
/// matters: Git's own list where there is one, the walk otherwise.
pub(crate) fn checkout_file_count(root: &std::path::Path) -> usize {
    use std::io::Read as _;
    let limit = large_repository_files();
    let listed = greppy_git::command()
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()
        .and_then(|mut git| {
            let mut files = 0usize;
            let mut chunk = [0u8; 64 * 1024];
            let mut out = git.stdout.take()?;
            while files <= limit {
                match out.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => files += chunk[..read].iter().filter(|byte| **byte == 0).count(),
                }
            }
            let complete = files <= limit;
            if !complete {
                let _ = git.kill();
            }
            let listed = git.wait().is_ok_and(|status| status.success()) || !complete;
            (listed && files > 0).then_some(files)
        });
    listed.unwrap_or_else(|| {
        discover_overrides_from_env()
            .ok()
            .and_then(|overrides| {
                greppy_discover::walk_with_policy_and_overrides(
                    root,
                    &greppy_discover::SkipPolicy::walk_default(),
                    &overrides,
                )
                .ok()
            })
            .map_or(0, |entries| entries.len())
    })
}

/// Whether this command answers from an index that is not current.
fn serving_stale() -> bool {
    freshness::stale_answer_note().is_some()
}

/// `allow_auto_reindex = false` for a surface that cannot guarantee its
/// generation-scoped embeddings can be rebuilt in the same snapshot.
/// True when the indexer-version drift is a pure VERSION bump (same
/// discover scope on both sides), so a self-healing full reindex rebuilds
/// under the scope the store was already indexed with — never under a
/// different scope the user did not ask to persist. Parses the reason
/// string `indexer version/scope changed (was X, expected Y)` where both
/// X and Y are `{base}` or `{base};discover_scope={scope}`.
fn version_drift_is_scope_stable(freshness: &serde_json::Value) -> bool {
    let reason = freshness
        .get("reasons")
        .and_then(serde_json::Value::as_array)
        .and_then(|rs| {
            rs.iter()
                .filter_map(serde_json::Value::as_str)
                .find(|r| r.contains("indexer version/scope"))
        });
    let Some(reason) = reason else {
        return false;
    };
    let Some((was, expected)) = reason
        .split_once("(was ")
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .and_then(|body| body.split_once(", expected "))
    else {
        return false;
    };
    let scope_of = |s: &str| {
        s.split_once(";discover_scope=")
            .map(|(_, sc)| sc.to_string())
            .unwrap_or_default()
    };
    // Same scope on both sides, and the versions genuinely differ.
    scope_of(was) == scope_of(expected) && was != expected
}

fn metadata_only_fingerprint_drift(freshness: &serde_json::Value) -> bool {
    if freshness.get("state").and_then(serde_json::Value::as_str) != Some("drift")
        || freshness
            .get("stale_file_count")
            .and_then(serde_json::Value::as_u64)
            != Some(0)
    {
        return false;
    }
    freshness
        .get("reasons")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|reasons| {
            !reasons.is_empty()
                && reasons.iter().all(|reason| {
                    reason.as_str().is_some_and(|reason| {
                        reason.starts_with("git_dir changed")
                            || reason.starts_with("git_common_dir changed")
                            || reason.starts_with("head_oid changed")
                            || reason.starts_with("index signature changed")
                    })
                })
        })
}

fn index_status_command_for_root(root: &std::path::Path) -> String {
    let command = format!(
        "greppy --root {} index status --json",
        shell_quote_cli(&root.to_string_lossy())
    );
    match std::env::var("GREPPY_STORE_DIR")
        .ok()
        .filter(|value| !value.is_empty())
    {
        Some(store) => format!("GREPPY_STORE_DIR={} {command}", shell_quote_cli(&store)),
        None => command,
    }
}

fn preparation_refusal_diagnostics(
    mut freshness: serde_json::Value,
    root: Option<&str>,
) -> serde_json::Value {
    if freshness_json_is_fresh(&freshness) {
        return freshness;
    }
    let Ok(effective_root) = resolve_root(root) else {
        return freshness;
    };
    let failure = if freshness.get("state").and_then(serde_json::Value::as_str) == Some("failed") {
        read_background_job(&background_job_path(&effective_root))
            .filter(|job| job.get("state").and_then(serde_json::Value::as_str) == Some("failed"))
            .and_then(|job| {
                job.get("last_error")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
    } else {
        None
    };
    if let Some(object) = freshness.as_object_mut() {
        object.insert("root_path".into(), serde_json::json!(effective_root));
        object.insert(
            "diagnostics_command".into(),
            serde_json::json!(index_status_command_for_root(&effective_root)),
        );
        if let Some(error) = failure {
            let deferred = error.starts_with(
                "Automatic indexing deferred by shared host admission; no index work started.",
            );
            object.insert(
                "preparation_failure_kind".into(),
                serde_json::json!(if deferred {
                    "admission_deferred"
                } else {
                    "preparation_failed"
                }),
            );
            object.insert("preparation_error".into(), serde_json::json!(error));
        }
    }
    freshness
}

fn refresh_state_for_query(
    root: Option<&str>,
    mut freshness: serde_json::Value,
    started: bool,
) -> serde_json::Value {
    if let Some(object) = freshness.as_object_mut() {
        object.insert(
            "state".into(),
            serde_json::json!(if started { "refreshing" } else { "failed" }),
        );
        object.insert("fresh".into(), serde_json::json!(false));
    }
    preparation_refusal_diagnostics(freshness, root)
}

/// Whether the vector query path may self-heal a stale index via the
/// atomic auto-reindex: only when the embedding model is resolvable, because
/// an existing vector generation must be rebuilt as part of the snapshot.
fn vector_auto_reindex_can_rebuild(args: EmbeddingCliArgs<'_>) -> bool {
    // Product assets are embedded. Admission and the index child own their
    // extraction; probing a cold query must not write models on this thread.
    !test_inference_skipped()
        && embedding_config_for_daemon_probe(args)
            .ok()
            .flatten()
            .is_some()
}

/// Atomically published status for the one allowed background index job.
const BACKGROUND_JOB_FILE: &str = "index.job";
const ENV_BACKGROUND_DEMAND_LOCK: &str = "GREPPY_BACKGROUND_DEMAND_LOCK";
static DELEGATED_BASE_OWNER: std::sync::Mutex<Option<std::process::ChildStdin>> =
    std::sync::Mutex::new(None);
static DELEGATED_BASE_STARTING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static BACKGROUND_DEMAND_CANCELLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(crate) fn begin_delegated_base_owner() {
    DELEGATED_BASE_STARTING.store(true, std::sync::atomic::Ordering::Release);
}

pub(crate) fn register_delegated_base_owner(owner: std::process::ChildStdin) {
    *DELEGATED_BASE_OWNER
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(owner);
    DELEGATED_BASE_STARTING.store(false, std::sync::atomic::Ordering::Release);
}

pub(crate) fn clear_delegated_base_owner() {
    DELEGATED_BASE_OWNER
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    DELEGATED_BASE_STARTING.store(false, std::sync::atomic::Ordering::Release);
}

fn delegated_base_owner_starting() -> bool {
    DELEGATED_BASE_STARTING.load(std::sync::atomic::Ordering::Acquire)
}

fn cancel_delegated_base_owner(demand_cancelled: bool) -> bool {
    let owner = DELEGATED_BASE_OWNER
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    if owner.is_none() {
        return false;
    }
    // Publish the terminal reason before dropping the pipe writer. EOF wakes
    // the delegated child and can make the indexing thread reach `fail()`
    // immediately; recording cancellation afterwards races with that path and
    // mislabels a demand-driven stop as a background-index failure.
    if demand_cancelled {
        BACKGROUND_DEMAND_CANCELLED.store(true, std::sync::atomic::Ordering::Release);
    }
    drop(owner);
    true
}

/// Initialization must consume this returned path, rather than caching a locator
/// lookup that can change before the workspace ownership manifest is published.
fn ensured_workspace_store_path(root: &std::path::Path) -> Result<std::path::PathBuf> {
    greppy_core::cache::ensure_workspace_store(root)
        .map(|directory| directory.join("graph.db"))
        .map_err(|error| {
            Error::io(
                format!("create workspace store for {}", root.display()),
                error,
            )
        })
}

fn background_job_path(root: &std::path::Path) -> std::path::PathBuf {
    workspace_locator::store_path(root)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join(BACKGROUND_JOB_FILE)
}

fn background_job_demand_name(root: &std::path::Path) -> String {
    let hash = greppy_core::workspace::workspace_hash(root);
    format!("workspace-{hash}.query-demand")
}

fn acquire_background_job_demand(
    root: &std::path::Path,
) -> std::io::Result<Option<greppy_core::cache::FileLock>> {
    greppy_core::cache::acquire_named_lock(
        &background_job_demand_name(root),
        greppy_core::cache::LockMode::Shared,
        false,
    )
}

fn start_background_demand_monitor(
    job_path: &std::path::Path,
    terminal: std::sync::Arc<std::sync::Mutex<bool>>,
    expected_pid: u32,
    expected_generation: u64,
) {
    let Some(lock_name) = std::env::var_os(ENV_BACKGROUND_DEMAND_LOCK) else {
        return;
    };
    let lock_name = lock_name.to_string_lossy().into_owned();
    let job_path = job_path.to_owned();
    let monitor_path = job_path.clone();
    let spawned = std::thread::Builder::new()
        .name("greppy-query-demand".into())
        .spawn(move || loop {
            match greppy_core::cache::acquire_named_lock(
                &lock_name,
                greppy_core::cache::LockMode::Exclusive,
                true,
            ) {
                Ok(Some(_exclusive)) => {
                    let terminal = terminal.lock().unwrap_or_else(|error| error.into_inner());
                    if *terminal || background_job_retained(&job_path, expected_pid) {
                        return;
                    }
                    let job = read_background_job(&job_path);
                    if !background_demand_may_cancel(
                        job.as_ref(),
                        *terminal,
                        expected_pid,
                        expected_generation,
                    ) {
                        return;
                    }
                    if delegated_base_owner_starting() {
                        drop(terminal);
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        continue;
                    }
                    if cancel_delegated_base_owner(true) {
                        if let Some(mut job) = job {
                            job["state"] = serde_json::json!("cancelled");
                            job["updated_at_unix_secs"] = serde_json::json!(unix_now_secs_cli());
                            job["last_error"] = serde_json::json!(
                                "automatic index stopped after its last query waiter exited"
                            );
                            let _ = write_background_job(&job_path, &job);
                        }
                        return;
                    }
                    finish_background_demand_monitor(
                        &job_path,
                        "cancelled",
                        "automatic index stopped after its last query waiter exited",
                        130,
                    );
                }
                Ok(None) => {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Err(error) => {
                    let terminal = terminal.lock().unwrap_or_else(|error| error.into_inner());
                    if *terminal {
                        return;
                    }
                    let job = read_background_job(&job_path);
                    if !background_demand_may_cancel(
                        job.as_ref(),
                        *terminal,
                        expected_pid,
                        expected_generation,
                    ) {
                        return;
                    }
                    if delegated_base_owner_starting() {
                        drop(terminal);
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        continue;
                    }
                    let message = format!("automatic index demand monitor failed: {error}");
                    if cancel_delegated_base_owner(false) {
                        if let Some(mut job) = job {
                            job["state"] = serde_json::json!("failed");
                            job["updated_at_unix_secs"] = serde_json::json!(unix_now_secs_cli());
                            job["last_error"] = serde_json::json!(message.clone());
                            let _ = write_background_job(&job_path, &job);
                        }
                        return;
                    }
                    finish_background_demand_monitor(&job_path, "failed", &message, 70);
                }
            }
        });
    if let Err(error) = spawned {
        let owned = read_background_job(&monitor_path).is_some_and(|job| {
            background_demand_may_cancel(Some(&job), false, expected_pid, expected_generation)
        });
        if owned {
            finish_background_demand_monitor(
                &monitor_path,
                "failed",
                &format!("automatic index demand monitor could not start: {error}"),
                70,
            );
        }
        std::process::exit(70);
    }
}

/// A marker that keeps a background job running after its last query waiter
/// exits: `search` returns the retryable building status instead of waiting,
/// and the semantic index it asked for must still be finished. It holds the
/// job's pid so a stale marker never retains a later job.
pub(crate) fn background_job_retained_marker(job_path: &std::path::Path) -> std::path::PathBuf {
    job_path.with_extension("retained")
}

/// Keep the background job `pid` of `job_path` running after its last waiter.
pub(crate) fn retain_background_job(job_path: &std::path::Path, pid: u64) -> bool {
    std::fs::write(background_job_retained_marker(job_path), pid.to_string()).is_ok()
}

fn background_job_retained(job_path: &std::path::Path, expected_pid: u32) -> bool {
    std::fs::read_to_string(background_job_retained_marker(job_path))
        .is_ok_and(|pid| pid.trim() == expected_pid.to_string())
}

fn background_demand_may_cancel(
    job: Option<&serde_json::Value>,
    terminal: bool,
    expected_pid: u32,
    expected_generation: u64,
) -> bool {
    !terminal
        && job.is_some_and(|job| {
            job.get("pid").and_then(serde_json::Value::as_u64) == Some(u64::from(expected_pid))
                && job
                    .get("target_generation")
                    .and_then(serde_json::Value::as_u64)
                    == Some(expected_generation)
        })
}

fn finish_background_demand_monitor(
    job_path: &std::path::Path,
    state: &str,
    detail: &str,
    exit_code: i32,
) -> ! {
    if let Some(mut job) = read_background_job(job_path) {
        job["state"] = serde_json::json!(state);
        job["updated_at_unix_secs"] = serde_json::json!(unix_now_secs_cli());
        job["last_error"] = serde_json::json!(detail);
        let _ = write_background_job(job_path, &job);
    }
    std::process::exit(exit_code);
}

/// Background work (a detached index job, a model daemon) yields the CPU to
/// whatever runs in the foreground. A priority is only ever lowered.
fn lower_own_priority() {
    #[cfg(unix)]
    {
        const PRIO_PROCESS: std::ffi::c_int = 0;
        const BACKGROUND_NICE: std::ffi::c_int = 10;
        unsafe extern "C" {
            fn getpriority(which: std::ffi::c_int, who: u32) -> std::ffi::c_int;
            fn setpriority(
                which: std::ffi::c_int,
                who: u32,
                priority: std::ffi::c_int,
            ) -> std::ffi::c_int;
        }
        // SAFETY: both calls read or change only this process's scheduling
        // priority and take no pointers.
        unsafe {
            if getpriority(PRIO_PROCESS, 0) < BACKGROUND_NICE {
                let _ = setpriority(PRIO_PROCESS, 0, BACKGROUND_NICE);
            }
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, SetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS,
        };
        // SAFETY: the pseudo handle of the current process is always valid.
        unsafe {
            let _ = SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
        }
    }
}

fn process_is_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: std::ffi::c_int, signal: std::ffi::c_int) -> std::ffi::c_int;
        }
        let Ok(pid) = std::ffi::c_int::try_from(pid) else {
            return false;
        };
        let rc = unsafe { kill(pid, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(1)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return false;
        }
        let mut exit_code = 0u32;
        let queried = unsafe { GetExitCodeProcess(process, &mut exit_code) } != 0;
        unsafe {
            CloseHandle(process);
        }
        queried && i32::try_from(exit_code).ok() == Some(STILL_ACTIVE)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

fn background_job_writer_active(root: &std::path::Path) -> bool {
    greppy_freshness::is_held(&workspace_locator::store_path(root))
}

fn background_job_spawn_active(root: &std::path::Path) -> bool {
    let hash = greppy_core::workspace::workspace_hash(root);
    matches!(
        greppy_core::cache::acquire_named_lock(
            &format!("workspace-{hash}.job-spawn"),
            greppy_core::cache::LockMode::Exclusive,
            true,
        ),
        Ok(None)
    )
}

fn write_background_job(path: &std::path::Path, value: &serde_json::Value) -> Result<()> {
    write_background_job_record(path, value, false)
}

// Only a launcher holding the spawn lease or an explicit index holding the
// workspace writer lease may replace another job's identity.
fn start_background_job_record(path: &std::path::Path, value: &serde_json::Value) -> Result<()> {
    write_background_job_record(path, value, true)
}

fn write_background_job_record(
    path: &std::path::Path,
    value: &serde_json::Value,
    new_owner: bool,
) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Invalid("background job path has no parent".into()))?;
    std::fs::create_dir_all(parent)
        .map_err(|error| Error::io(format!("create {}", parent.display()), error))?;
    // The index thread, its cancellation monitor and a delegated Base child
    // can publish concurrently. Atomic rename alone permits late progress to
    // overwrite the terminal cancellation record. Serialize the read/replace
    // across processes and retain cancellation for this exact job identity.
    let _publication = greppy_core::cache::acquire_named_lock_in(
        parent,
        "background-job-publication",
        greppy_core::cache::LockMode::Exclusive,
        false,
    )
    .map_err(|error| Error::io("lock background job publication", error))?
    .ok_or_else(|| Error::Invalid("background job publication lock unavailable".into()))?;
    if !new_owner {
        // Completed owners remove their journal. Late progress must not
        // recreate it; only an authorized new launcher establishes records.
        let Some(current) = read_background_job(path) else {
            return Ok(());
        };
        let same_epoch = ["target_generation", "started_at_unix_secs"]
            .iter()
            .all(|key| {
                current
                    .get(key)
                    .and_then(serde_json::Value::as_u64)
                    .is_some()
                    && current.get(key) == value.get(key)
            });
        // Only the launcher may install the PID into a pid=null record;
        // otherwise an old writer can hijack an immediate same-second retry.
        let same_owner = current.get("pid") == value.get("pid");
        if !same_epoch
            || !same_owner
            || matches!(
                current.get("state").and_then(serde_json::Value::as_str),
                Some("cancelled" | "failed")
            )
        {
            return Ok(());
        }
    }
    publish_locked_background_job(path, value)
}

/// Caller holds `background-job-publication`. Do not call
/// [`write_background_job`] from here: that lock is not reentrant.
fn publish_locked_background_job(path: &std::path::Path, value: &serde_json::Value) -> Result<()> {
    use std::io::Write;

    let parent = path
        .parent()
        .ok_or_else(|| Error::Invalid("background job path has no parent".into()))?;
    let temp = parent.join(format!(
        ".background.job.{}.{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0)
    ));
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| Error::Invalid(format!("serialize background job: {error}")))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp)
        .map_err(|error| Error::io(format!("create {}", temp.display()), error))?;
    file.write_all(&bytes)
        .map_err(|error| Error::io(format!("write {}", temp.display()), error))?;
    // Progress is out of date after a power failure anyway. Waiting for the disk
    // twice a second took a tenth of the time of an update.
    let is_last_word = matches!(
        value.get("state").and_then(serde_json::Value::as_str),
        Some("cancelled" | "failed")
    );
    if is_last_word {
        file.sync_all()
            .map_err(|error| Error::io(format!("sync {}", temp.display()), error))?;
    }
    drop(file);
    replace_background_job_file(&temp, path)
        .map_err(|error| Error::io(format!("publish {}", path.display()), error))?;
    if is_last_word {
        sync_parent_dir(path)?;
    }
    Ok(())
}

/// Publish liveness without claiming that a validation candidate completed.
fn refresh_counting_embeddings_liveness(path: &std::path::Path) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Invalid("background job path has no parent".into()))?;
    let _publication = greppy_core::cache::acquire_named_lock_in(
        parent,
        "background-job-publication",
        greppy_core::cache::LockMode::Exclusive,
        false,
    )
    .map_err(|error| Error::io("lock background job publication", error))?
    .ok_or_else(|| Error::Invalid("background job publication lock unavailable".into()))?;
    let Some(mut current) = read_background_job(path) else {
        return Ok(());
    };
    if current.get("state").and_then(serde_json::Value::as_str) != Some("counting_embeddings") {
        return Ok(());
    }
    let Some(object) = current.as_object_mut() else {
        return Ok(());
    };
    object.insert(
        "updated_at_unix_secs".into(),
        serde_json::json!(unix_now_secs_cli()),
    );
    publish_locked_background_job(path, &current)
}

struct CountingEmbeddingsHeartbeat {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl CountingEmbeddingsHeartbeat {
    fn start(path: std::path::PathBuf) -> Self {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("greppy-embed-count".into())
            .spawn(move || {
                let mut last = std::time::Instant::now();
                while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    if flag.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    if last.elapsed() >= std::time::Duration::from_secs(2) {
                        let _ = refresh_counting_embeddings_liveness(&path);
                        last = std::time::Instant::now();
                    }
                }
            })
            .ok();
        Self { stop, handle }
    }
}

impl Drop for CountingEmbeddingsHeartbeat {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Graph readers follow structural phases. Embedding progress must not keep
/// `read` / `search-symbol` / `who-calls` parked on a published generation.
/// Only a deferred embedding job (`kind = "embedding"`) runs after the graph is
/// published. An index job in an embedding state is still embedding inline
/// into its unpublished temp store, so a graph read must keep waiting for
/// that publication or it would answer from the pre-drift graph.
fn graph_read_follows_background_job(job: Option<&serde_json::Value>) -> bool {
    let Some(job) = job else {
        return true;
    };
    job.get("kind").and_then(serde_json::Value::as_str) != Some("embedding")
}

#[cfg(not(windows))]
fn replace_background_job_file(
    source: &std::path::Path,
    destination: &std::path::Path,
) -> std::io::Result<()> {
    std::fs::rename(source, destination)
}

#[cfg(windows)]
fn replace_background_job_file(
    source: &std::path::Path,
    destination: &std::path::Path,
) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let source = source
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let destination = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) } == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[derive(Debug)]
struct EmbeddingValidationState {
    started_at_unix_secs: u64,
    total_candidates: Option<usize>,
    completed_candidates: usize,
    last_work_progress_at_unix_secs: Option<u64>,
}

struct BackgroundJobGuard {
    path: Option<std::path::PathBuf>,
    detached: bool,
    delegated: bool,
    owner_pid: u32,
    cause: String,
    kind: String,
    path_prefixes: Vec<String>,
    started_at_unix_secs: u64,
    target_generation: u64,
    worker_count: Option<usize>,
    backend: Option<String>,
    device: Option<String>,
    completed_documents: usize,
    total_documents: usize,
    reusable_documents: usize,
    local_store_reuse: usize,
    global_cache_hits: usize,
    global_cache_misses: usize,
    eta_seconds: Option<u64>,
    eta_basis: Option<&'static str>,
    rate_milli_documents_per_second: Option<u64>,
    embedding_started: Option<std::time::Instant>,
    index_phase_started: Option<std::time::Instant>,
    index_phase_completed_base: usize,
    validation: Option<EmbeddingValidationState>,
    last_progress_write: Option<std::time::Instant>,
    progress_phase: Option<&'static str>,
    current_detail: Option<String>,
    demand_terminal: std::sync::Arc<std::sync::Mutex<bool>>,
    complete: bool,
}

impl BackgroundJobGuard {
    fn from_env() -> Self {
        let direct_path = std::env::var_os("GREPPY_BACKGROUND_JOB").map(std::path::PathBuf::from);
        let delegated_path =
            std::env::var_os(ENV_DELEGATED_BACKGROUND_JOB).map(std::path::PathBuf::from);
        let detached = direct_path.is_some();
        if detached {
            lower_own_priority();
        }
        let delegated = direct_path.is_none() && delegated_path.is_some();
        let path = direct_path.or(delegated_path);
        let demand_terminal = std::sync::Arc::new(std::sync::Mutex::new(false));
        // The parent can only publish the job PID after spawn. Hold the child
        // at its entry point until that atomic record is visible, preventing
        // a very small repository from completing and removing the file
        // before the parent writes `refreshing` over it.
        if detached {
            if let Some(path) = &path {
                for _ in 0..100 {
                    if read_background_job(path)
                        .and_then(|job| job.get("pid").and_then(serde_json::Value::as_u64))
                        == Some(u64::from(std::process::id()))
                    {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
        let published = path.as_deref().and_then(read_background_job);
        let owner_pid = published
            .as_ref()
            .and_then(|job| job.get("pid"))
            .and_then(serde_json::Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
            .unwrap_or_else(std::process::id);
        let inherited = published.as_ref();
        let target_generation = inherited
            .and_then(|job| {
                job.get("target_generation")
                    .and_then(serde_json::Value::as_u64)
            })
            .or_else(|| {
                std::env::var("GREPPY_BACKGROUND_TARGET_GENERATION")
                    .ok()
                    .and_then(|value| value.parse().ok())
            })
            .unwrap_or(0);
        if detached {
            if let Some(path) = &path {
                start_background_demand_monitor(
                    path,
                    demand_terminal.clone(),
                    // Admission wrappers publish their own PID as the job owner.
                    // Fence cancellation against that same identity, not this child.
                    owner_pid,
                    target_generation,
                );
            }
        }
        Self {
            path,
            detached,
            delegated,
            owner_pid,
            cause: inherited
                .and_then(|job| job.get("cause").and_then(serde_json::Value::as_str))
                .map(str::to_owned)
                .or_else(|| std::env::var("GREPPY_BACKGROUND_CAUSE").ok())
                .unwrap_or_else(|| "background-refresh".into()),
            kind: inherited
                .and_then(|job| job.get("kind").and_then(serde_json::Value::as_str))
                .map(str::to_owned)
                .or_else(|| std::env::var("GREPPY_BACKGROUND_KIND").ok())
                .unwrap_or_else(|| "index".into()),
            path_prefixes: inherited
                .and_then(|job| job.get("path_prefixes"))
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .unwrap_or_default(),
            started_at_unix_secs: inherited
                .and_then(|job| {
                    job.get("started_at_unix_secs")
                        .and_then(serde_json::Value::as_u64)
                })
                .or_else(|| {
                    std::env::var("GREPPY_BACKGROUND_STARTED_AT")
                        .ok()
                        .and_then(|value| value.parse().ok())
                })
                .unwrap_or_else(unix_now_secs_cli),
            target_generation,
            worker_count: inherited
                .and_then(|job| job.get("worker_count").and_then(serde_json::Value::as_u64))
                .and_then(|workers| usize::try_from(workers).ok()),
            backend: published
                .as_ref()
                .and_then(|job| job.get("backend"))
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned),
            device: published
                .as_ref()
                .and_then(|job| job.get("device"))
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned),
            completed_documents: 0,
            reusable_documents: 0,
            local_store_reuse: 0,
            global_cache_hits: 0,
            global_cache_misses: 0,
            total_documents: published
                .as_ref()
                .and_then(|job| job.get("total_spans"))
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .unwrap_or(0),
            eta_seconds: published
                .as_ref()
                .and_then(|job| job.get("eta_seconds"))
                .and_then(serde_json::Value::as_u64),
            eta_basis: None,
            rate_milli_documents_per_second: None,
            embedding_started: None,
            index_phase_started: None,
            index_phase_completed_base: 0,
            validation: None,
            last_progress_write: None,
            progress_phase: None,
            current_detail: None,
            demand_terminal,
            complete: false,
        }
    }

    fn is_background(&self) -> bool {
        self.detached
    }

    fn is_foreground_owner(&self) -> bool {
        !self.detached && !self.delegated
    }

    fn has_progress_sink(&self) -> bool {
        self.path.is_some()
    }

    fn attach_foreground(&mut self, path: std::path::PathBuf) {
        if self.path.is_some() {
            return;
        }
        self.path = Some(path);
        self.owner_pid = std::process::id();
        self.cause = "foreground-index".into();
        self.kind = "index".into();
        self.started_at_unix_secs = unix_now_secs_cli();
        self.write_state("starting", None);
    }

    fn embedding_started(
        &mut self,
        backend: &str,
        total_documents: usize,
        reusable_documents: usize,
    ) {
        self.backend = Some(backend.to_string());
        self.completed_documents = 0;
        self.total_documents = total_documents;
        self.reusable_documents = reusable_documents;
        self.local_store_reuse = 0;
        self.global_cache_hits = 0;
        self.global_cache_misses = 0;
        let now = std::time::Instant::now();
        self.embedding_started = Some(now);
        self.index_phase_started = None;
        self.progress_phase = Some("embedding");
        self.rate_milli_documents_per_second = None;
        self.current_detail = None;
        self.eta_seconds = initial_embedding_eta_seconds(
            total_documents.saturating_sub(reusable_documents),
            backend,
        );
        self.eta_basis = match self.eta_seconds {
            Some(0) => Some("completed_embedding_work"),
            Some(_) => Some("backend_prior"),
            None => None,
        };
        self.write_state("embedding", None);
        self.last_progress_write = Some(now);
    }

    fn indexing_progress(&mut self, progress: greppy_indexer::IndexBuildProgress) {
        let now = std::time::Instant::now();
        let phase_changed = self.progress_phase != Some(progress.phase)
            || progress.completed_files < self.completed_documents
            || progress.total_files != self.total_documents;
        if phase_changed {
            self.index_phase_started = Some(now);
            self.index_phase_completed_base = progress.completed_files;
        }
        self.progress_phase = Some(progress.phase);
        self.completed_documents = progress.completed_files;
        self.total_documents = progress.total_files;
        self.reusable_documents = 0;
        self.local_store_reuse = 0;
        self.global_cache_hits = 0;
        self.global_cache_misses = 0;
        self.backend = None;
        self.device = None;
        self.eta_seconds = None;
        self.eta_basis = None;
        self.rate_milli_documents_per_second = None;
        self.embedding_started = None;
        self.current_detail = Some(format!(
            "{}; measured remaining time applies to this phase, not the whole index",
            progress.phase.replace('_', " ")
        ));
        if let Some(started) = self.index_phase_started {
            let elapsed_ms = u64::try_from(now.duration_since(started).as_millis())
                .unwrap_or(u64::MAX)
                .max(1);
            let measured = self
                .completed_documents
                .saturating_sub(self.index_phase_completed_base);
            let workload = self
                .total_documents
                .saturating_sub(self.index_phase_completed_base);
            self.eta_seconds = observed_embedding_eta_seconds(measured, workload, elapsed_ms);
            self.eta_basis = self.eta_seconds.map(|_| "observed_graph_phase");
            self.rate_milli_documents_per_second =
                observed_embedding_rate_milli(measured, elapsed_ms);
        }

        let finished = self.total_documents > 0 && self.completed_documents >= self.total_documents;
        let publish = phase_changed
            || finished
            || self.last_progress_write.is_none_or(|last| {
                now.duration_since(last) >= std::time::Duration::from_millis(500)
            });
        if publish {
            self.write_state(progress.phase, None);
            self.last_progress_write = Some(now);
        }
    }

    fn finalization_phase(&mut self, phase: &'static str) {
        self.progress_phase = Some(phase);
        self.completed_documents = 0;
        self.total_documents = 0;
        self.reusable_documents = 0;
        self.local_store_reuse = 0;
        self.global_cache_hits = 0;
        self.global_cache_misses = 0;
        self.backend = None;
        self.device = None;
        self.eta_seconds = None;
        self.eta_basis = None;
        self.rate_milli_documents_per_second = None;
        self.embedding_started = None;
        self.index_phase_started = None;
        self.current_detail = Some(phase.replace('_', " "));
        self.write_state(phase, None);
        self.last_progress_write = Some(std::time::Instant::now());
    }

    /// `finalization_phase` zeroes both counters, so status shows `0/0` with
    /// a null ETA for the whole document walk. Candidate-node count is known
    /// before that walk and is the concrete phase a status reader can show.
    fn begin_counting_embeddings(&mut self, candidate_nodes: Option<usize>) {
        self.validation = Some(EmbeddingValidationState {
            started_at_unix_secs: unix_now_secs_cli(),
            total_candidates: candidate_nodes,
            completed_candidates: 0,
            last_work_progress_at_unix_secs: None,
        });
        self.progress_phase = Some("counting_embeddings");
        self.completed_documents = 0;
        self.total_documents = candidate_nodes.unwrap_or(0);
        self.reusable_documents = 0;
        self.local_store_reuse = 0;
        self.global_cache_hits = 0;
        self.global_cache_misses = 0;
        self.backend = None;
        self.device = None;
        self.eta_seconds = None;
        self.eta_basis = Some("pending_document_validation");
        self.rate_milli_documents_per_second = None;
        self.embedding_started = None;
        self.index_phase_started = None;
        self.current_detail = Some(match candidate_nodes {
            Some(count) => format!(
                "validating embedding documents for {count} candidate symbols; exact span total is pending"
            ),
            None => "counting embedding candidate symbols before document validation".into(),
        });
        self.write_state("counting_embeddings", None);
        self.last_progress_write = Some(std::time::Instant::now());
    }

    fn embedding_validation_progress(
        &mut self,
        progress: greppy_indexer::EmbeddingValidationProgress,
    ) {
        let Some(validation) = self.validation.as_mut() else {
            return;
        };
        if progress.completed_candidates <= validation.completed_candidates {
            return;
        }
        let first_completed = validation.completed_candidates == 0;
        validation.completed_candidates = progress.completed_candidates;
        validation.last_work_progress_at_unix_secs = Some(unix_now_secs_cli());
        self.current_detail = Some(format!(
            "processed {} candidate symbols; last={}; exact span total is pending",
            progress.completed_candidates, progress.current_symbol,
        ));
        // Coalesce journal writes; the validation callback itself runs only
        // after real work, never on the liveness timer.
        if first_completed
            || self
                .last_progress_write
                .is_none_or(|last| last.elapsed() >= std::time::Duration::from_millis(500))
        {
            self.write_state("counting_embeddings", None);
            self.last_progress_write = Some(std::time::Instant::now());
        }
    }

    fn embedding_progress(&mut self, progress: greppy_indexer::EmbeddingIndexProgress) {
        self.embedding_progress_at(progress, std::time::Instant::now());
    }

    fn embedding_progress_at(
        &mut self,
        progress: greppy_indexer::EmbeddingIndexProgress,
        now: std::time::Instant,
    ) {
        self.completed_documents = progress.completed_documents;
        self.total_documents = progress.total_documents;
        self.reusable_documents = progress.reusable_documents;
        self.local_store_reuse = progress.local_store_reuse;
        self.global_cache_hits = progress.global_cache_hits;
        self.global_cache_misses = progress.global_cache_misses;
        self.current_detail = progress.current_symbol;
        if let Some(started) = self.embedding_started {
            let elapsed_ms = u64::try_from(now.saturating_duration_since(started).as_millis())
                .unwrap_or(u64::MAX)
                .max(1);
            // Validation proves local reuse before the pass begins. Neither
            // those copies nor global-cache hits measure GPU throughput.
            let (inferred, inference_workload) = embedding_inference_workload(
                self.completed_documents
                    .saturating_sub(self.local_store_reuse),
                self.total_documents.saturating_sub(self.reusable_documents),
                0,
                self.global_cache_hits,
            );
            let observed = observed_embedding_eta_seconds(inferred, inference_workload, elapsed_ms);
            self.eta_seconds = observed.or_else(|| {
                self.backend
                    .as_deref()
                    .and_then(|backend| initial_embedding_eta_seconds(inference_workload, backend))
            });
            self.eta_basis = match (self.eta_seconds, observed) {
                (Some(0), _) => Some("completed_embedding_work"),
                (Some(_), Some(_)) => Some("observed_inference"),
                (Some(_), None) => Some("backend_prior"),
                (None, _) => None,
            };
            self.rate_milli_documents_per_second =
                observed_embedding_rate_milli(inferred, elapsed_ms);
        }
        let finished = self.total_documents > 0 && self.completed_documents >= self.total_documents;
        let publish = finished
            || self.last_progress_write.is_none_or(|last| {
                now.duration_since(last) >= std::time::Duration::from_millis(500)
            });
        if publish {
            self.write_state("embedding", None);
            self.last_progress_write = Some(now);
        }
    }

    fn write_state(&self, state: &str, last_error: Option<&str>) {
        let Some(path) = &self.path else { return };
        let now = unix_now_secs_cli();
        let eta_unix_secs = self.eta_seconds.map(|eta| now.saturating_add(eta));
        let eta_minutes = self.eta_seconds.map(|eta| eta.saturating_add(59) / 60);
        let embedding = self.progress_phase == Some("embedding");
        let validation = (self.progress_phase == Some("counting_embeddings"))
            .then_some(self.validation.as_ref())
            .flatten();
        let total_spans = if embedding {
            self.total_documents.saturating_sub(self.reusable_documents)
        } else {
            self.total_documents
        };
        let completed_spans = if embedding {
            self.completed_documents
                .saturating_sub(self.local_store_reuse)
        } else {
            self.completed_documents
        };
        let (progress_completed, progress_total) = validation
            .map(|value| {
                (
                    value.completed_candidates,
                    value.total_candidates.unwrap_or(0),
                )
            })
            .unwrap_or((completed_spans, total_spans));
        let progress_milli_percent = if progress_total == 0 {
            0
        } else {
            progress_completed
                .min(progress_total)
                .saturating_mul(100_000)
                .checked_div(progress_total)
                .unwrap_or(0)
        };
        let progress_unit = match self.progress_phase {
            Some("embedding") => Some("spans"),
            Some("counting_embeddings") => Some("candidates"),
            Some(
                "classifying_files"
                | "extracting_files"
                | "writing_graph"
                | "building_files"
                | "removing_previous_graph",
            ) => Some("files"),
            Some("building_folders") => Some("folders"),
            Some("resolving_edges" | "writing_resolved_edges" | "writing_structure_edges") => {
                Some("edges")
            }
            Some(_) => Some("steps"),
            None => None,
        };
        let value = serde_json::json!({
            "schema_version": BACKGROUND_JOB_SCHEMA_VERSION,
            "kind": self.kind,
            "path_prefixes": self.path_prefixes,
            "pid": self.owner_pid,
            "started_at_unix_secs": self.started_at_unix_secs,
            "updated_at_unix_secs": now,
            "cause": self.cause,
            "target_generation": self.target_generation,
            "worker_count": self.worker_count,
            "state": state,
            "backend": self.backend,
            "device": self.device,
            "completed_spans": if validation.is_some() { 0 } else { completed_spans },
            "total_spans": if validation.is_some() { None } else { Some(total_spans) },
            "validation_started_at_unix_secs": validation.map(|value| value.started_at_unix_secs),
            "validation_completed_candidates": validation.map(|value| value.completed_candidates),
            "validation_total_candidates": validation.and_then(|value| value.total_candidates),
            "last_work_progress_at_unix_secs": validation.and_then(|value| value.last_work_progress_at_unix_secs),
            "validated_spans": embedding.then_some(self.total_documents),
            "reusable_spans": embedding.then_some(self.reusable_documents),
            "work_assessment": match self.progress_phase {
                Some("embedding") => Some("validated"),
                Some("counting_embeddings") | None => Some("pending_validation"),
                _ => None,
            },
            "local_store_reuse": self.local_store_reuse,
            "global_cache_hits": self.global_cache_hits,
            "global_cache_misses": self.global_cache_misses,
            "progress_milli_percent": progress_milli_percent,
            "progress_unit": progress_unit,
            "rate_milli_spans_per_second": self.rate_milli_documents_per_second,
            "eta_seconds": self.eta_seconds,
            "eta_basis": self.eta_basis,
            "eta_scope": self.eta_seconds.map(|_| "phase"),
            "eta_minutes": eta_minutes,
            "eta_unix_secs": eta_unix_secs,
            "current_detail": self.current_detail,
            "last_error": last_error,
        });
        if state == "starting" && self.is_foreground_owner() {
            let _ = start_background_job_record(path, &value);
        } else {
            let _ = write_background_job(path, &value);
        }
    }

    fn complete(&mut self) {
        self.publication_finished();
        self.complete = true;
        if self.delegated {
            self.write_state("base_graph_ready", None);
            return;
        }
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
            let _ = sync_parent_dir(path);
        }
    }

    fn progress_path(&self) -> Option<&std::path::Path> {
        self.path.as_deref()
    }

    fn publication_finished(&self) {
        *self
            .demand_terminal
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = true;
    }

    pub(crate) fn publication_boundary<T>(
        &self,
        publish: impl FnOnce() -> Result<T>,
        committed: impl FnOnce(&T) -> bool,
    ) -> Result<T> {
        let mut terminal = self
            .demand_terminal
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let result = publish()?;
        if committed(&result) {
            *terminal = true;
        }
        Ok(result)
    }

    fn fail(&mut self, error: &Error) {
        *self
            .demand_terminal
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = true;
        if BACKGROUND_DEMAND_CANCELLED.swap(false, std::sync::atomic::Ordering::AcqRel) {
            self.write_state(
                "cancelled",
                Some("automatic index stopped after its last query waiter exited"),
            );
        } else {
            self.write_state("failed", Some(&error.to_string()));
        }
        self.complete = true;
    }

    /// The snapshot published but the embedding pass is incomplete
    /// (inference failure). The background record keeps the `failed`
    /// state with the degradation reason so the next semantic query
    /// retries the remaining vectors; the published graph stays live.
    fn degraded(&mut self, reason: &str) {
        *self
            .demand_terminal
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = true;
        self.write_state("failed", Some(reason));
        self.complete = true;
    }
}

#[cfg(test)]
fn background_progress_should_publish(
    stage_changed: bool,
    finished: bool,
    last_progress_write: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    stage_changed
        || finished
        || last_progress_write
            .is_none_or(|last| now.duration_since(last) >= std::time::Duration::from_millis(250))
}

#[cfg(test)]
mod background_progress_tests {
    use super::background_progress_should_publish;

    #[test]
    fn graph_phase_forecast_is_measured_and_resets_before_new_work() {
        let mut guard = super::BackgroundJobGuard {
            path: None,
            detached: false,
            delegated: false,
            owner_pid: 0,
            cause: "test".into(),
            kind: "index".into(),
            path_prefixes: Vec::new(),
            started_at_unix_secs: 0,
            target_generation: 0,
            worker_count: None,
            backend: None,
            device: None,
            completed_documents: 0,
            total_documents: 0,
            reusable_documents: 0,
            local_store_reuse: 0,
            global_cache_hits: 0,
            global_cache_misses: 0,
            eta_seconds: None,
            eta_basis: None,
            rate_milli_documents_per_second: None,
            embedding_started: None,
            index_phase_started: None,
            index_phase_completed_base: 0,
            validation: None,
            last_progress_write: None,
            progress_phase: None,
            current_detail: None,
            demand_terminal: std::sync::Arc::new(std::sync::Mutex::new(false)),
            complete: true,
        };
        guard.indexing_progress(greppy_indexer::IndexBuildProgress {
            phase: "writing_graph",
            completed_files: 0,
            total_files: 100,
        });
        assert_eq!(guard.eta_seconds, None);
        guard.index_phase_started =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(10));
        guard.indexing_progress(greppy_indexer::IndexBuildProgress {
            phase: "writing_graph",
            completed_files: 10,
            total_files: 100,
        });
        assert!((90..=91).contains(&guard.eta_seconds.unwrap()));
        assert_eq!(guard.eta_basis, Some("observed_graph_phase"));
        assert!(guard.rate_milli_documents_per_second.unwrap() > 0);
        guard.indexing_progress(greppy_indexer::IndexBuildProgress {
            phase: "extracting_files",
            completed_files: 0,
            total_files: 100,
        });
        assert_eq!(guard.eta_seconds, None);
        assert_eq!(guard.rate_milli_documents_per_second, None);
        for (completed, total) in [(20, 100), (20, 200), (5, 200)] {
            guard.indexing_progress(greppy_indexer::IndexBuildProgress {
                phase: "writing_graph",
                completed_files: completed,
                total_files: total,
            });
            assert_eq!(guard.eta_seconds, None);
            assert_eq!(guard.rate_milli_documents_per_second, None);
            assert_eq!(guard.index_phase_completed_base, completed);
        }
        guard.finalization_phase("publishing_snapshot");
        assert_eq!(guard.eta_seconds, None);
        assert_eq!(guard.index_phase_started, None);
        assert_eq!(guard.current_detail.as_deref(), Some("publishing snapshot"));
        guard.complete = true;
    }

    #[test]
    fn phase_change_bypasses_progress_throttle() {
        let now = std::time::Instant::now();
        assert!(background_progress_should_publish(
            true,
            false,
            Some(now),
            now
        ));
        assert!(!background_progress_should_publish(
            false,
            false,
            Some(now),
            now
        ));
    }

    fn counting_guard(path: std::path::PathBuf) -> super::BackgroundJobGuard {
        super::BackgroundJobGuard {
            path: Some(path),
            detached: false,
            delegated: false,
            owner_pid: 42,
            cause: "test".into(),
            kind: "index".into(),
            path_prefixes: Vec::new(),
            started_at_unix_secs: 7,
            target_generation: 3,
            worker_count: None,
            backend: None,
            device: None,
            completed_documents: 0,
            total_documents: 0,
            reusable_documents: 0,
            local_store_reuse: 0,
            global_cache_hits: 0,
            global_cache_misses: 0,
            eta_seconds: None,
            eta_basis: None,
            rate_milli_documents_per_second: None,
            embedding_started: None,
            index_phase_started: None,
            index_phase_completed_base: 0,
            validation: None,
            last_progress_write: None,
            progress_phase: None,
            current_detail: None,
            demand_terminal: std::sync::Arc::new(std::sync::Mutex::new(false)),
            complete: true,
        }
    }

    #[test]
    fn validation_progress_publishes_candidates_without_heartbeat_work() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("job.json");
        super::start_background_job_record(
            &path,
            &serde_json::json!({
                "schema_version": super::BACKGROUND_JOB_SCHEMA_VERSION,
                "kind": "index",
                "pid": 42,
                "started_at_unix_secs": 7,
                "target_generation": 3,
                "state": "writing_graph",
            }),
        )
        .unwrap();
        let mut guard = counting_guard(path.clone());
        guard.begin_counting_embeddings(Some(12));
        let job = super::read_background_job(&path).unwrap();
        assert_eq!(job["state"], "counting_embeddings");
        assert!(job["total_spans"].is_null());
        assert_eq!(job["validation_total_candidates"], 12);
        assert_eq!(job["validation_completed_candidates"], 0);
        assert!(job["last_work_progress_at_unix_secs"].is_null());
        assert_eq!(job["completed_spans"], 0);
        assert!(job["eta_seconds"].is_null());
        assert!(job["current_detail"]
            .as_str()
            .unwrap()
            .contains("candidate"));
        guard.embedding_validation_progress(greppy_indexer::EmbeddingValidationProgress {
            completed_candidates: 1,
            current_symbol: "p.first".into(),
        });
        let mut worked = super::read_background_job(&path).unwrap();
        assert_eq!(
            worked["validation_completed_candidates"], 1,
            "the first completed candidate must publish without waiting for a timer"
        );
        assert!(worked["last_work_progress_at_unix_secs"].as_u64().is_some());
        assert!(worked["validated_spans"].is_null());
        assert!(worked["eta_seconds"].is_null());
        worked["last_work_progress_at_unix_secs"] = serde_json::json!(8);
        worked["updated_at_unix_secs"] = serde_json::json!(9);
        super::write_background_job(&path, &worked).unwrap();
        super::refresh_counting_embeddings_liveness(&path).unwrap();
        let heartbeat = super::read_background_job(&path).unwrap();
        assert!(heartbeat["updated_at_unix_secs"].as_u64().unwrap() > 9);
        assert_eq!(
            heartbeat["last_work_progress_at_unix_secs"], 8,
            "liveness must not fabricate completed validation work"
        );
        assert_eq!(heartbeat["validation_completed_candidates"], 1);
        guard.begin_counting_embeddings(None);
        let unknown = super::read_background_job(&path).unwrap();
        assert_eq!(unknown["state"], "counting_embeddings");
        assert!(unknown["validation_total_candidates"].is_null());
        assert!(unknown["current_detail"]
            .as_str()
            .unwrap()
            .contains("candidate symbols"));
        assert!(unknown["eta_seconds"].is_null());
    }
}

#[cfg(test)]
mod background_job_status_tests {
    use super::{read_background_job, start_background_job_record, write_background_job};
    use serde_json::json;

    #[test]
    fn cancelled_job_cannot_be_resurrected_by_late_progress_or_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.job");
        let cancelled = json!({
            "pid": 42,
            "target_generation": 2,
            "started_at_unix_secs": 123,
            "state": "cancelled",
            "last_error": "automatic index stopped after its last query waiter exited"
        });
        start_background_job_record(&path, &cancelled).unwrap();
        let mut late = cancelled.clone();
        for phase in [
            "preparing_base_checkout",
            "base_graph_ready",
            "embedding",
            "failed",
        ] {
            late["state"] = json!(phase);
            late["last_error"] = json!(null);
            write_background_job(&path, &late).unwrap();
            assert_eq!(read_background_job(&path).unwrap(), cancelled);
        }
    }

    #[test]
    fn cancelled_job_allows_a_fresh_launch_and_new_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.job");
        let mut job = json!({
            "pid": 42, "target_generation": 2,
            "started_at_unix_secs": 123, "state": "cancelled"
        });
        start_background_job_record(&path, &job).unwrap();
        let mut stale = job.clone();
        stale["state"] = json!("base_graph_ready");
        job["pid"] = json!(null);
        job["state"] = json!("launching");
        start_background_job_record(&path, &job).unwrap();
        write_background_job(&path, &stale).unwrap();
        assert_eq!(read_background_job(&path).unwrap(), job);
        job["pid"] = json!(43);
        job["state"] = json!("starting");
        start_background_job_record(&path, &job).unwrap();
        write_background_job(&path, &stale).unwrap();
        assert_eq!(read_background_job(&path).unwrap(), job);
        stale["target_generation"] = json!(0);
        stale["started_at_unix_secs"] = json!(124);
        write_background_job(&path, &stale).unwrap();
        assert_eq!(read_background_job(&path).unwrap(), job);
        job["state"] = json!("embedding");
        write_background_job(&path, &job).unwrap();
        assert_eq!(read_background_job(&path).unwrap(), job);
    }

    #[test]
    fn failed_or_removed_job_cannot_be_revived_by_a_late_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.job");
        let failed = json!({
            "pid": 42, "target_generation": 2,
            "started_at_unix_secs": 123, "state": "failed",
            "last_error": "demand monitor failed"
        });
        start_background_job_record(&path, &failed).unwrap();
        let mut late = failed.clone();
        late["state"] = json!("preparing_base_checkout");
        late["last_error"] = json!(null);
        write_background_job(&path, &late).unwrap();
        assert_eq!(read_background_job(&path).unwrap(), failed);
        std::fs::remove_file(&path).unwrap();
        write_background_job(&path, &late).unwrap();
        assert!(!path.exists());
    }
}

impl Drop for BackgroundJobGuard {
    fn drop(&mut self) {
        *self
            .demand_terminal
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = true;
        if self.complete {
            return;
        }
        self.write_state(
            "failed",
            Some("background index exited before successful publication"),
        );
    }
}

fn initial_embedding_rate(backend: &str) -> Option<u64> {
    match backend {
        "cuda" => Some(12),
        "metal" => Some(8),
        "cpu" => Some(1),
        _ => None,
    }
}

fn initial_embedding_eta_seconds(total_documents: usize, backend: &str) -> Option<u64> {
    let total = u64::try_from(total_documents).ok()?;
    if total == 0 {
        return Some(0);
    }
    let rate = initial_embedding_rate(backend)?;
    Some(total.saturating_add(rate - 1) / rate)
}

fn embedding_inference_workload(
    completed_documents: usize,
    total_documents: usize,
    local_store_reuse: usize,
    global_cache_hits: usize,
) -> (usize, usize) {
    let inferred = completed_documents
        .saturating_sub(local_store_reuse)
        .saturating_sub(global_cache_hits);
    let remaining = total_documents.saturating_sub(completed_documents);
    (inferred, inferred.saturating_add(remaining))
}

fn observed_embedding_eta_seconds(
    completed_documents: usize,
    total_documents: usize,
    elapsed_ms: u64,
) -> Option<u64> {
    let completed = u64::try_from(completed_documents).ok()?;
    let total = u64::try_from(total_documents).ok()?;
    if completed == 0 {
        return None;
    }
    let remaining = total.saturating_sub(completed);
    let numerator = u128::from(remaining).saturating_mul(u128::from(elapsed_ms));
    let denominator = u128::from(completed).saturating_mul(1_000);
    let rounded = numerator.saturating_add(denominator.saturating_sub(1)) / denominator.max(1);
    u64::try_from(rounded).ok()
}

fn observed_embedding_rate_milli(completed_documents: usize, elapsed_ms: u64) -> Option<u64> {
    let completed = u64::try_from(completed_documents).ok()?;
    if completed == 0 {
        return None;
    }
    completed
        .saturating_mul(1_000_000)
        .checked_div(elapsed_ms.max(1))
}

fn unix_now_secs_cli() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

/// Start at most one detached refresh for a worktree. A spawn lock closes the
/// cross-process race and the atomically published job record is the public
/// progress surface used by semantic-search.
pub(crate) enum BackgroundJobLaunch {
    Owned {
        child: std::process::Child,
        path: std::path::PathBuf,
        demand: Option<greppy_core::cache::FileLock>,
    },
    Attached {
        path: std::path::PathBuf,
        root: std::path::PathBuf,
        // Retaining this lease, rather than reading it, keeps shared work alive.
        _demand: Option<greppy_core::cache::FileLock>,
    },
}

impl BackgroundJobLaunch {
    pub(crate) fn path(&self) -> &std::path::Path {
        match self {
            Self::Owned { path, .. } | Self::Attached { path, .. } => path,
        }
    }

    pub(crate) fn owner_is_active(&mut self) -> std::io::Result<bool> {
        match self {
            Self::Owned { child, .. } => child.try_wait().map(|status| status.is_none()),
            Self::Attached { root, .. } => Ok(background_job_writer_active(root)),
        }
    }
}

fn spawn_background_job_handle(
    root: Option<&str>,
    cause: &str,
    kind: &str,
    embedding_cfg: Option<&EmbeddingModelConfig>,
) -> Option<BackgroundJobLaunch> {
    spawn_background_job_handle_scoped(root, cause, kind, embedding_cfg, &[])
}

fn spawn_background_job_handle_scoped(
    root: Option<&str>,
    cause: &str,
    kind: &str,
    embedding_cfg: Option<&EmbeddingModelConfig>,
    prefixes: &[String],
) -> Option<BackgroundJobLaunch> {
    // Integration tests use short-lived stores and explicitly opt out of
    // inference. A detached child can outlive the fixture guard, recreate the
    // removed store, and extract hundreds of MiB of embedded model assets per
    // test process. Honour the test contract for the complete background
    // lifecycle, not just the foreground inference call.
    if test_inference_skipped() && kind == "embedding" {
        return None;
    }
    let Ok(root) = resolve_root(root) else {
        return None;
    };
    let store_path = ensured_workspace_store_path(&root).ok()?;
    let demand_name = background_job_demand_name(&root);
    let Ok(Some(demand)) = acquire_background_job_demand(&root) else {
        return None;
    };
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("GREPPY_TEST_BACKGROUND_DEMAND_READY") {
        let _ = std::fs::write(path, b"ready\n");
    }
    let hash = greppy_core::workspace::workspace_hash(&root);
    let Ok(Some(_spawn_lock)) = greppy_core::cache::acquire_named_lock(
        &format!("workspace-{hash}.job-spawn"),
        greppy_core::cache::LockMode::Exclusive,
        // `false` is the blocking mode: concurrent first queries serialize
        // here, then the follower observes and attaches to the active writer.
        false,
    ) else {
        return None;
    };
    let job_path = background_job_path(&root);
    if background_job_writer_active(&root) {
        return Some(BackgroundJobLaunch::Attached {
            path: job_path,
            root,
            _demand: Some(demand),
        });
    }
    let target_generation =
        greppy_store::Store::open_with(&store_path, greppy_store::OpenOptions::read_only())
            .ok()
            .and_then(|store| {
                store
                    .get_workspace_state(root.to_string_lossy().as_ref())
                    .ok()
                    .flatten()
                    .map(|state| state.graph_generation)
            })
            .unwrap_or(0)
            .saturating_add(1);
    let Ok(exe) = std::env::current_exe() else {
        return None;
    };
    let started_at = unix_now_secs_cli();
    let (backend, device) = if let Some(cfg) = embedding_cfg {
        let (backend, device) = embedding_backend_plan(cfg);
        (Some(backend), device)
    } else {
        (None, None)
    };
    // The upcoming refresh may replace graph rows while reusing nearly all
    // vectors. Counts and ETA are unknown until scoped content validation.
    let inherited_workers = std::env::var_os("GREPPY_WORKERS");
    let worker_count = Some(automatic_index_worker_count(inherited_workers.as_deref()));
    // Publish a launch record before spawning. Otherwise a concurrent status
    // call can observe the child-owned writer lock while background_job is
    // still null and provide no useful progress or recovery information.
    let mut value = serde_json::json!({
        "schema_version": BACKGROUND_JOB_SCHEMA_VERSION,
        "kind": kind,
        "path_prefixes": prefixes,
        "pid": serde_json::Value::Null,
        "started_at_unix_secs": started_at,
        "updated_at_unix_secs": started_at,
        "cause": cause,
        "target_generation": target_generation,
        "worker_count": worker_count,
        "state": "launching",
        "backend": backend,
        "device": device,
        "completed_spans": 0,
        "total_spans": serde_json::Value::Null,
        "work_assessment": "pending_validation",
        "progress_milli_percent": 0,
        "rate_milli_spans_per_second": serde_json::Value::Null,
        "eta_seconds": serde_json::Value::Null,
        "eta_minutes": serde_json::Value::Null,
        "eta_unix_secs": serde_json::Value::Null,
        "last_error": serde_json::Value::Null,
    });
    if start_background_job_record(&job_path, &value).is_err() {
        return None;
    }
    // A structural refresh of a published index is not a heavy job: it does
    // not wait for the host's build lease. Neither does a first index that
    // starts from another clone's index, which is the same work. A graph
    // repair extracts every file again and stays under the gate.
    let refreshes_published_index = target_generation > 1 && cause == "structural-workspace-drift";
    let work = if kind == "index"
        && index_admission::refresh_slots() > 0
        && (refreshes_published_index
            || (target_generation == 1
                && cause == "first-use"
                && sibling_seed::for_first_index(&root).is_some()))
    {
        index_admission::Work::Refresh
    } else {
        index_admission::Work::Heavy
    };
    let (mut command, admission_stderr) = match index_admission::command(&exe, &job_path, work) {
        Ok(command) => command,
        Err(error) => {
            value["state"] = serde_json::json!("failed");
            value["last_error"] = serde_json::json!(format!(
                "automatic {kind} admission could not start; no index work started: {error}"
            ));
            let _ = write_background_job(&job_path, &value);
            return None;
        }
    };
    command
        .arg("index")
        .arg(&root)
        .arg("--root")
        .arg(&root)
        .env("GREPPY_BACKGROUND_JOB", &job_path)
        .env("GREPPY_BACKGROUND_CAUSE", cause)
        .env("GREPPY_BACKGROUND_KIND", kind)
        .env(
            "GREPPY_BACKGROUND_EMBED_PATHS",
            serde_json::to_string(prefixes).ok()?,
        )
        .env("GREPPY_BACKGROUND_STARTED_AT", started_at.to_string())
        .env(
            "GREPPY_BACKGROUND_TARGET_GENERATION",
            target_generation.to_string(),
        )
        .env(ENV_BACKGROUND_DEMAND_LOCK, &demand_name)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null());
    if admission_stderr.is_none() {
        command.stderr(std::process::Stdio::null());
    }
    // Keep the real child's cause for this owned CI fixture, without changing
    // release diagnostics or replacing the configured admission runner's log.
    #[cfg(all(debug_assertions, feature = "ci-test-assets"))]
    if admission_stderr.is_none() {
        if let Some(path) = std::env::var_os("GREPPY_TEST_BACKGROUND_OUTPUT") {
            command.env_remove("GREPPY_TEST_BACKGROUND_OUTPUT");
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(path).and_then(|stderr| {
                let stdout = stderr.try_clone()?;
                Ok((stdout, stderr))
            }) {
                Ok((stdout, stderr)) => {
                    command.stdout(stdout).stderr(stderr);
                }
                Err(error) => {
                    value["state"] = serde_json::json!("failed");
                    value["last_error"] =
                        serde_json::json!(format!("create owned background test log: {error}"));
                    let _ = write_background_job(&job_path, &value);
                    return None;
                }
            }
        }
    }
    let configured_workers =
        configure_automatic_index_workers(&mut command, inherited_workers.as_deref());
    debug_assert_eq!(Some(configured_workers), worker_count);
    if matches!(
        cause,
        "first-use" | "structural-workspace-drift" | "rust-graph-repair"
    ) && kind == "index"
    {
        command.env(ENV_STRUCTURAL_FIRST_USE, "1");
    }
    #[cfg(debug_assertions)]
    if std::env::var_os("GREPPY_TEST_BACKGROUND_SPAWN_FAIL").is_some() {
        command = std::process::Command::new(
            root.join("__greppy_deliberately_missing_background_indexer__"),
        );
    }
    if let Some(cfg) = embedding_cfg {
        command.env(ENV_DEVICE, inference_device_identity(&cfg.device));
    }
    agent::scrub_credential_env(&mut command);
    // The first-use caller is intentionally allowed to return after a bounded
    // join. Put the indexer in its own process group/session class so shell and
    // agent runners that clean up the caller's process group do not kill the
    // cache build they were explicitly told to continue in the background.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
    if let Some(detail) = (work == index_admission::Work::Heavy)
        .then(index_admission::occupied_gate_deferral)
        .flatten()
    {
        value["state"] = serde_json::json!("failed");
        value["preparation_failure_kind"] = serde_json::json!("admission_deferred");
        value["last_error"] = serde_json::json!(detail);
        let _ = write_background_job(&job_path, &value);
        return None;
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            value["state"] = serde_json::json!("failed");
            value["last_error"] = serde_json::json!(format!("spawn background {kind}: {error}"));
            let _ = write_background_job(&job_path, &value);
            return None;
        }
    };
    value["pid"] = serde_json::json!(child.id());
    value["state"] = serde_json::json!(if kind == "embedding" {
        "starting"
    } else {
        "refreshing"
    });
    if start_background_job_record(&job_path, &value).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    // The spawn lock remains held until the child either owns the portable
    // workspace writer lock or has exited. A later launcher can therefore use
    // that OS lock as the ownership identity without a PID/start-time race.
    // There is intentionally no elapsed-time takeover: process exit and lock
    // acquisition are the only state transitions.
    loop {
        if background_job_writer_active(&root) {
            break;
        }
        match child.try_wait() {
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
            Ok(Some(status)) => {
                if !status.success() {
                    let recorded_failure = read_background_job(&job_path).is_some_and(|job| {
                        job.get("state").and_then(serde_json::Value::as_str) == Some("failed")
                    });
                    if !recorded_failure {
                        value["state"] = serde_json::json!("failed");
                        // Only the admitted runner's known EX_TEMPFAIL means
                        // capacity denial. An index child's own failure record
                        // or an ungated child must never be relabeled.
                        value["preparation_failure_kind"] = serde_json::json!(if admission_stderr
                            .is_some()
                            && status.code() == Some(75)
                        {
                            "admission_deferred"
                        } else {
                            "preparation_failed"
                        });
                        value["last_error"] = serde_json::json!(
                            index_admission::failure_detail(admission_stderr.as_deref(), status)
                                .unwrap_or_else(|| format!(
                                    "background {kind} exited before acquiring the workspace writer lock: {status}"
                                ))
                        );
                        let _ = write_background_job(&job_path, &value);
                    }
                    // A rejected launch is completed, not a live publication.
                    return None;
                }
                break;
            }
            Err(error) => {
                value["state"] = serde_json::json!("failed");
                value["last_error"] =
                    serde_json::json!(format!("observe background {kind} startup: {error}"));
                let _ = write_background_job(&job_path, &value);
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    Some(BackgroundJobLaunch::Owned {
        child,
        path: job_path,
        demand: Some(demand),
    })
}

fn automatic_index_worker_count(inherited: Option<&std::ffi::OsStr>) -> usize {
    inherited
        .and_then(std::ffi::OsStr::to_str)
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|workers| (1..=256).contains(workers))
        .unwrap_or(AUTOMATIC_INDEX_MAX_WORKERS)
        .min(AUTOMATIC_INDEX_MAX_WORKERS)
}

fn configure_automatic_index_workers(
    command: &mut std::process::Command,
    inherited: Option<&std::ffi::OsStr>,
) -> usize {
    let workers = automatic_index_worker_count(inherited);
    command.env("GREPPY_WORKERS", workers.to_string());
    workers
}

fn spawn_background_job(
    root: Option<&str>,
    cause: &str,
    kind: &str,
    embedding_cfg: Option<&EmbeddingModelConfig>,
) -> bool {
    let Some(launch) = spawn_background_job_handle(root, cause, kind, embedding_cfg) else {
        return false;
    };
    if let BackgroundJobLaunch::Owned {
        mut child, demand, ..
    } = launch
    {
        // Detached refreshes still need a reaper in this long-lived process.
        let _ = std::thread::Builder::new()
            .name("greppy-index-reaper".into())
            .spawn(move || {
                let _demand = demand;
                let _ = child.wait();
            });
    }
    true
}

fn spawn_background_index(root: Option<&str>, cause: &str) -> bool {
    spawn_background_job(root, cause, "index", None)
}

pub(crate) fn spawn_agent_background_index(
    root: Option<&str>,
    cause: &str,
) -> Option<BackgroundJobLaunch> {
    spawn_background_job_handle(root, cause, "index", None)
}

/// The embedding configuration if this machine embeds on its processor.
pub(crate) fn embeds_on_processor() -> Option<EmbeddingModelConfig> {
    let cfg = embedding_config_for_daemon_probe(EmbeddingCliArgs {
        device: None,
        no_gpu: false,
    })
    .ok()
    .flatten()?;
    (embedding_backend_plan(&cfg).0 == "cpu").then_some(cfg)
}

/// Start the embedding daemon for a tool call of the agent that searches by
/// meaning. The call itself is confined and could only wait for a daemon that
/// never comes. Does not hold the call up: it waits for the daemon anyway.
pub(crate) fn start_embed_daemon_for(args: &[String]) {
    if !searches_by_meaning(args) {
        return;
    }
    #[cfg(any(unix, windows))]
    std::thread::spawn(|| {
        let no_args = EmbeddingCliArgs {
            device: None,
            no_gpu: false,
        };
        if let Ok(Some(cfg)) = embedding_config_optional(no_args) {
            embed_daemon::prewarm_from_env(&cfg, &embedding_query_cache_key(&cfg));
        }
    });
}

fn searches_by_meaning(args: &[String]) -> bool {
    match args.first().map(String::as_str) {
        Some("search" | "plus") => true,
        Some("bash-smart") => ["greppy search ", "greppy plus "]
            .iter()
            .any(|call| args.join(" ").contains(call)),
        _ => false,
    }
}

/// Embed the worktree of an agent in the background, unless it is so large
/// that this is left to `greppy index --with-embeddings`, or empty.
pub(crate) fn spawn_agent_background_embed(
    worktree: &std::path::Path,
    cfg: &EmbeddingModelConfig,
) -> Option<BackgroundJobLaunch> {
    let files = checkout_file_count(worktree);
    if files == 0 || !may_index_by_itself(|| files) {
        return None;
    }
    let root = worktree.to_string_lossy();
    spawn_background_job_handle(Some(&root), "agent-startup", "embedding", Some(cfg))
}

/// Kick off the complete atomic graph + embedding snapshot as a detached
/// child. The resolved inference policy is propagated so explicit CPU/Metal/
/// CUDA choices and automatic GPU priority remain identical in the child.
fn spawn_background_embed(root: Option<&str>, cfg: &EmbeddingModelConfig) -> bool {
    spawn_background_job(root, "embedding-first-use", "embedding", Some(cfg))
}

fn format_embedding_eta(seconds: u64) -> String {
    let minutes = seconds / 60;
    let remainder = seconds % 60;
    if minutes == 0 {
        format!("{remainder}s")
    } else if remainder == 0 {
        format!("{minutes}m")
    } else {
        format!("{minutes}m {remainder}s")
    }
}

/// `--code` and `--json` compose: AGENTS.md gives `--code` as "also print each
/// result's source and a handle for it" and `--json` as "the same answer as
/// data", so the source and the handle belong ON the hit.
fn ensure_nav_json_mode(_code: bool, _json: bool) -> Result<()> {
    Ok(())
}

/// Find the 0-based index of the line that ends the definition beginning
/// at `start_idx`, by balancing `{}`/`()`/`[]` delimiters from the
/// declaration line forward.
///
/// The store records only the declaration line of a symbol, so to emit
/// the real body we scan forward until the first `{` we open is balanced
/// back to zero. If no `{` appears before a top-level `;` (a unit struct,
/// a type alias, or a trait-method signature), the `;`-line is the end.
/// If neither closes within [`MAX_SCAN_LINES`] lines (a malformed or
/// truncated file), we stop at the scan window so a pathological input
/// can never run away.
///
/// String/char literals and `//` line comments are skipped so a `{` or
/// `;` inside them does not throw off the balance. This is a pragmatic
/// scanner, not a full Rust lexer — it does not special-case raw strings
/// or block comments containing unbalanced braces, which are rare inside
/// a signature/body header and at worst make the span a little longer
/// (still capped by the caller).
fn definition_end_idx(lines: &[&str], start_idx: usize) -> usize {
    // Shared with the embedding indexer (which embeds the same span this
    // prints) — single source of truth in greppy-core.
    greppy_core::spans::definition_end_idx(lines, start_idx)
}

fn dispatch_trace(
    symbol: Option<&str>,
    direction: &str,
    edge: &str,
    depth: usize,
    code: bool,
    json: bool,
    root: Option<&str>,
) -> Result<i32> {
    ensure_nav_json_mode(code, json)?;
    let dir = match direction.to_ascii_lowercase().as_str() {
        "outgoing" | "out" => greppy_search::TraceDirection::Outgoing,
        "incoming" | "in" => greppy_search::TraceDirection::Incoming,
        other => {
            return Err(Error::Invalid(format!(
                "trace --direction must be 'outgoing' or 'incoming', got '{other}'"
            )));
        }
    };
    let direction_label = match dir {
        greppy_search::TraceDirection::Outgoing => "outgoing",
        greppy_search::TraceDirection::Incoming => "incoming",
    };
    // An empty `--edge ""` means "any edge type"; otherwise filter to the
    // requested type (upper-cased to match the stored edge labels).
    let edge_upper = edge.trim().to_ascii_uppercase();
    let edge_filter: Option<&str> = if edge_upper.is_empty() {
        None
    } else {
        Some(edge_upper.as_str())
    };

    let store = open_default_store(root)?;
    let project = project_for(root)?;
    let query_symbol = symbol.unwrap_or("");
    let graph_gate_extra = serde_json::json!({
        "symbol": query_symbol,
        "symbol_found": false,
        "scope": "bounded_bfs",
        "direction": direction_label,
        "edge_type": edge_filter,
        "max_depth": depth,
    });
    if let Some(code) = graph_stale_gate(
        &store,
        root,
        &project,
        "trace",
        json,
        graph_gate_extra.clone(),
        "steps",
    )? {
        return Ok(code);
    }
    if let Some(code) = provider_policy_graph_gate(
        &store,
        root,
        &project,
        "trace",
        json,
        graph_gate_extra,
        "steps",
    )? {
        return Ok(code);
    }
    let Some(start) = resolve_symbol_id(&store, symbol)? else {
        if json {
            trace_counts_json(
                &store,
                root,
                query_symbol,
                &project,
                false,
                TraceJsonMeta {
                    direction: direction_label,
                    edge_type: edge_filter,
                    max_depth: depth,
                },
                0,
                &[],
            )?;
            return Ok(1);
        }
        println!("(symbol not found)");
        return Ok(1);
    };
    let steps = greppy_search::trace_path(&store, start, dir, edge_filter, depth)?;
    let shown = steps.len().min(cli_result_limit(NAV_LIMIT));
    let shown_steps = &steps[..shown];
    if json {
        trace_counts_json(
            &store,
            root,
            query_symbol,
            &project,
            true,
            TraceJsonMeta {
                direction: direction_label,
                edge_type: edge_filter,
                max_depth: depth,
            },
            steps.len(),
            shown_steps,
        )?;
        return Ok(0);
    }
    // `--code` reads spans from disk relative to the resolved repo root.
    let span_root = if code {
        Some(resolve_root(root)?)
    } else {
        None
    };
    for s in shown_steps {
        let edge_marker = match &s.edge {
            Some(e) => format!("via {}", e.edge_type),
            None => "start".to_string(),
        };
        // Print actionable file:line/qname rather
        // than bare node ids so an agent can act without a follow-up
        // search.
        let ctx = match &s.node {
            Some(n) => format!(
                "{} {}:{}-{}",
                display_node_name(n),
                n.file_path,
                n.start_line,
                n.end_line
            ),
            None => format!("node={}", s.node_id),
        };
        println!("depth={} {} ({})", s.depth, ctx, edge_marker);
        // Track A: with `--code`, emit the traced node's source span so
        // the agent sees the body without a separate Read.
        if let (Some(root_path), Some(n)) = (span_root.as_deref(), &s.node) {
            print_code_span(root_path, n, CODE_SPAN_CAP);
        }
    }
    Ok(0)
}

/// Rows of callers/callees shown by `brief` before truncating — smaller than
/// NAV_LIMIT because a briefing is a summary, not an exhaustive listing.
const BRIEF_LIMIT: usize = 15;

/// Folded into the summary-cache key only (not the daemon identity):
/// bump when generation behavior changes without a prompt-version bump,
/// so cached summaries cannot outlive the code that produced them.
pub(crate) const SUMMARY_CACHE_GENERATION: &str = "sc1";

/// Summary generations are cached by (model identity, path+span content):
/// a hit skips the daemon entirely, a miss generates and stores best-effort.
/// Cache problems are cache misses — they can never fail the command.
#[cfg(any(unix, windows))]
fn summarize_source_cached(
    cfg: &QwenSummaryConfig,
    model_key: &str,
    caches: (
        Option<&greppy_store::SummaryCache>,
        Option<&greppy_store::SummaryCache>,
        Option<&greppy_store::SummaryCache>,
    ),
    file_path: &str,
    source: &str,
    unbounded: bool,
) -> Option<Vec<String>> {
    // Literal source facts outrank cached/model expansions of register acronyms.
    // Keep the trained summary prompt and complex-function path unchanged.
    if file_path.ends_with(".rs") {
        if let Some(fact) = greppy_parser::grounded_hint::rust_conditional_bit_writes(source) {
            return Some(vec![fact]);
        }
    }
    let (cache, fallback_cache, global_cache) = caches;
    let cache_key = format!("{model_key}#{SUMMARY_CACHE_GENERATION}");
    let hash = greppy_store::span_hash(file_path, source);
    if let Some(cache) = cache {
        if let Ok(Some(bullets)) = cache.get(&cache_key, &hash) {
            return Some(bullets);
        }
    }
    if let Some(cache) = fallback_cache {
        if let Ok(Some(bullets)) = cache.get(&cache_key, &hash) {
            return Some(bullets);
        }
    }
    if let Some(global) = global_cache {
        if let Ok(Some(bullets)) = global.get(&cache_key, &hash) {
            if let Some(workspace_cache) = cache {
                let _ = if unbounded {
                    workspace_cache.put_unbounded(&cache_key, &hash, &bullets)
                } else {
                    workspace_cache.put(&cache_key, &hash, &bullets)
                };
            }
            return Some(bullets);
        }
    }
    if !summary_inference_allowed() {
        return None;
    }
    let inference_source = cap_summary_inference_source(source);
    let bullets = match summarize_daemon::summarize_source_via_daemon(
        cfg,
        model_key,
        file_path,
        &inference_source,
    ) {
        inference_daemon::RequestOutcome::Response(bullets) if !bullets.is_empty() => bullets,
        inference_daemon::RequestOutcome::NoDaemon => {
            SUMMARIES_UNAVAILABLE.store(true, std::sync::atomic::Ordering::Relaxed);
            return None;
        }
        _ => return None,
    };
    if let Some(cache) = cache {
        let _ = if unbounded {
            cache.put_unbounded(&cache_key, &hash, &bullets)
        } else {
            cache.put(&cache_key, &hash, &bullets)
        };
    }
    if let Some(cache) = global_cache {
        let _ = cache.put(&cache_key, &hash, &bullets);
    }
    Some(bullets)
}

/// One command asks the summary model for at most this many new summaries.
/// A purpose line is a convenience; an `impact` tree over a few hundred
/// definitions otherwise keeps the model busy for many minutes. Summaries
/// already in a cache are not counted, so a repeated command shows more.
/// A processor needs seconds for each of them, so there it is only asked when
/// the variable says so.
const ENV_SUMMARIES_PER_COMMAND: &str = "GREPPY_SUMMARIES_PER_COMMAND";
const DEFAULT_SUMMARIES_PER_COMMAND: usize = 12;

fn summaries_per_command() -> usize {
    std::env::var(ENV_SUMMARIES_PER_COMMAND)
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .unwrap_or_else(|| {
            static ON_PROCESSOR: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if *ON_PROCESSOR.get_or_init(|| embeds_on_processor().is_some()) {
                0
            } else {
                DEFAULT_SUMMARIES_PER_COMMAND
            }
        })
}

/// No daemon answered this command. Each further attempt would wait for one
/// again, three seconds for every line of the output.
static SUMMARIES_UNAVAILABLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn summary_inference_allowed() -> bool {
    // The unit tests of this crate share one process; none of them is a command.
    if cfg!(test) {
        return true;
    }
    static ASKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    !SUMMARIES_UNAVAILABLE.load(std::sync::atomic::Ordering::Relaxed)
        && ASKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < summaries_per_command()
}

/// Preserve a representative head and tail for very large single-line data
/// and generated-code spans. Truncating only the tail made long JSON records
/// lose their closing structure, while sending the full span could exceed the
/// summary daemon's bounded response time on GPU prewarm.
fn cap_summary_inference_source(source: &str) -> String {
    if source.len() <= SUMMARY_INFERENCE_SOURCE_MAX_BYTES {
        return source.to_string();
    }

    const SEPARATOR: &str = "\n/* greppy: summary source middle omitted */\n";
    let content_budget = SUMMARY_INFERENCE_SOURCE_MAX_BYTES - SEPARATOR.len();
    let head_budget = content_budget * 3 / 4;
    let tail_budget = content_budget - head_budget;
    let head = truncate_utf8_bytes(source, head_budget);
    let mut tail_start = source.len().saturating_sub(tail_budget);
    while tail_start < source.len() && !source.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    format!("{head}{SEPARATOR}{}", &source[tail_start..])
}

/// Async nudge for the Qwen daemon, called ONLY from the dispatches that
/// actually emit summaries (brief, the impact tree, semantic purposes).
/// Deterministic nav commands must never hold a summary model in memory.
#[cfg(any(unix, windows))]
pub(crate) fn prewarm_summary_daemon() {
    if summaries_per_command() == 0 {
        return;
    }
    if let Ok(Some(cfg)) = qwen_summary_config_optional() {
        summarize_daemon::prewarm_from_env(&cfg);
    }
}
#[cfg(not(any(unix, windows)))]
pub(crate) fn prewarm_summary_daemon() {}

/// `file_path` is the repo-relative path of the definition's file; the brief
/// prompt contract feeds it to the model alongside the source span.
/// `root_path` locates the workspace's summary cache — the command's resolved
/// root, so `--root` invocations hit the right cache.
fn summarize_definition_span(
    root_path: &std::path::Path,
    file_path: &str,
    source_span: &str,
) -> Option<Vec<String>> {
    #[cfg(any(unix, windows))]
    {
        let cfg = qwen_summary_config_optional().ok().flatten()?;
        let model_key = qwen_summary_model_key(&cfg);
        let cache = greppy_core::cache::ensure_workspace_store(root_path)
            .ok()
            .and_then(|directory| greppy_store::SummaryCache::open(&directory).ok());
        let base_cache = std::env::var_os(crate::store_cow::ENV_BASE_PATH)
            .map(std::path::PathBuf::from)
            .and_then(|graph| graph.parent().map(std::path::Path::to_path_buf))
            .and_then(|directory| greppy_store::SummaryCache::open_read_only(&directory).ok());
        let global_cache = greppy_store::SummaryCache::open_global().ok();
        summarize_source_cached(
            &cfg,
            &model_key,
            (cache.as_ref(), base_cache.as_ref(), global_cache.as_ref()),
            file_path,
            source_span,
            false,
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (root_path, file_path, source_span);
        None
    }
}

/// `greppy brief S` — a one-call briefing: the definition (with source
/// span), the direct callers, and the direct callees. Composes the same
/// resolution/edge helpers as context/who-calls/callees so an agent can
/// answer "how does S work / what is its role / what depends on it" from a
/// SINGLE call instead of three, which is exactly where the benchmark showed
/// research-task iteration eating the token/time savings.
const BRIEF_JSON_SCHEMA_VERSION: &str = "greppy.brief.v1";

/// Byte offsets of an inclusive 1-based line range within `content`.
fn line_range_to_bytes(content: &[u8], start_line: usize, end_line: usize) -> (usize, usize) {
    let mut line = 1usize;
    let mut start = 0usize;
    let mut idx = 0usize;
    let mut end = content.len();
    if start_line <= 1 {
        start = 0;
    }
    while idx < content.len() {
        if line == start_line {
            start = idx;
        }
        match content[idx..].iter().position(|&b| b == b'\n') {
            Some(rel) => {
                if line == end_line {
                    end = idx + rel + 1;
                    break;
                }
                idx += rel + 1;
                line += 1;
            }
            None => {
                end = content.len();
                break;
            }
        }
    }
    (start, end)
}

// ---------------------------------------------------------------------------
// The new edit grammar: four operations over one WHERE selector.
//
// `AGENTS.md` states the surface: `replace`, `insert`, `delete` and `patch`
// each take exactly one WHERE, and WHERE is one of `--file F --old TEXT`,
// `--file F --old-file F2`, `--file F --pattern REGEX`, `--file F --lines A:B`,
// `--file F`, `--symbol S`, `--symbol S --body`, or `--target H`. Every
// combination that the grammar does not provide is a refusal with a stable
// `error.code`, never a guess: the CLI grammar never reinterprets an argument
// into a different question.
// ---------------------------------------------------------------------------

/// A refused edit. The code is what a caller branches on; the message says
/// what is the case and stops there.
struct EditRefusal {
    code: &'static str,
    message: String,
    exit: i32,
    extra: Vec<(&'static str, serde_json::Value)>,
}

impl EditRefusal {
    fn new(code: &'static str, message: impl Into<String>, exit: i32) -> Self {
        Self {
            code,
            message: message.into(),
            exit,
            extra: Vec::new(),
        }
    }

    fn with(mut self, key: &'static str, value: serde_json::Value) -> Self {
        self.extra.push((key, value));
        self
    }
}

type EditResult<T> = std::result::Result<T, EditRefusal>;

/// The record schema every edit answers with, in the compact form on stdout
/// and in the full form `--report` writes.
const EDIT_RECORD_SCHEMA: &str = "greppy.edit-record.v1";

/// One written file inside a record: the spans it received, the text that is
/// now in the first of them, and the handle that marks it.
#[derive(Default)]
struct EditOperation {
    file: String,
    /// `[start, end)` in the bytes of the file as it now stands, one per span
    /// written. `--expect N` writes N of them and the report names all N.
    ranges: Vec<(usize, usize)>,
    result_span: Option<String>,
    handle: Option<String>,
    sha_before: Option<String>,
    sha_after: Option<String>,
    diff: Option<String>,
}

/// What an applied edit answers: the file, the span it wrote, the resulting
/// text, and a handle for that new span.
#[derive(Default)]
struct EditRecord {
    /// A verb-specific first line (`moved a -> b`). When set it replaces the
    /// generic `applied file:span` line — the lifecycle verbs owe the caller
    /// their own word, not a borrowed one.
    headline: Option<String>,
    files: Vec<String>,
    span: Option<(usize, usize)>,
    /// 1-based inclusive lines of the resulting file that differ from the file
    /// before this edit. Narrower than `span` when a large range is rewritten
    /// but only a few lines change. Absent when no line differs.
    changed_span: Option<(usize, usize)>,
    /// Text-receipt first line, printed ahead of `applied file:span`.
    summary: Option<String>,
    text: Option<String>,
    handle: Option<String>,
    diagnostics: Option<Vec<String>>,
    verification: Option<edit::EditVerification>,
    notes: Vec<String>,
    operations: Vec<EditOperation>,
    /// What this particular verb owes the caller beyond the common shape: the
    /// files a `move` rewrote, what still references a removed file, what an
    /// `undo` put back. It appears in the compact answer and in `--report`.
    extra: Vec<(&'static str, serde_json::Value)>,
    /// False for `--dry-run`: the record says what would be written.
    published: bool,
    /// The journal transaction that made the CAS visible.
    transaction_id: Option<String>,
    /// The requested bytes were already present, so no write was necessary.
    already_as_sent: bool,
}

struct GrammarDispatch(i32);

/// Selector arguments, before they are read as a WHERE.
struct WhereSpec {
    file: Option<String>,
    old: Option<String>,
    old_file: Option<String>,
    pattern: Option<String>,
    lines: Option<String>,
    symbol: Option<String>,
    body: bool,
    target: Option<String>,
    path: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SelectorKind {
    Text,
    Pattern,
    Lines,
    Symbol,
    Target,
}

impl SelectorKind {
    /// Line-oriented spans address whole lines, so the newline that ends the
    /// last one belongs to the file, not to the span: replacing a line with
    /// text that has no newline must not join it to the next one.
    fn line_oriented(self) -> bool {
        matches!(
            self,
            SelectorKind::Lines | SelectorKind::Symbol | SelectorKind::Target
        )
    }
}

/// A WHERE resolved against the bytes on disk.
struct Located {
    rel: String,
    abs: std::path::PathBuf,
    content: Vec<u8>,
    ranges: Vec<(usize, usize)>,
    kind: SelectorKind,
    regex: Option<regex::bytes::Regex>,
    /// What a searching selector was looking for. A refusal that only says
    /// "matched 0 times" leaves the caller unable to tell which of two texts
    /// was wrong, so the text itself is carried to the message.
    needle: Option<String>,
}

/// A resolved definition: its path relative to the root, its absolute path,
/// the bytes of the file it lives in, and the byte range it occupies.
type ResolvedSpan = (String, std::path::PathBuf, Vec<u8>, (usize, usize));

/// A rewritten file, and the byte ranges of it the edit wrote.
type EditedContent = (Vec<u8>, Vec<(usize, usize)>);

// --- the undo journal -------------------------------------------------------
//
// The journal lives in the workspace's store directory, never inside the
// repository: a directory of pre-images in the tree would turn up in every
// `git status`, in every `index`, and in every check that a refused edit
// changed nothing — greppy's own bookkeeping would read as the caller's work.

const EDIT_JOURNAL_DIR: &str = "edit-journal";
const EDIT_JOURNAL_STACK: &str = "stack.json";
const EDIT_JOURNAL_PENDING: &str = "pending.json";
const EDIT_JOURNAL_BLOBS: &str = "blobs";
/// How far back `undo` can walk. One call still reverses exactly one edit; the
/// depth only decides how many of them are still on record.
const EDIT_JOURNAL_DEPTH: usize = 100;

/// What one file looked like before an edit touched it. `None` means the file
/// was not there, so undoing that edit removes it again rather than emptying
/// it — an empty file still shadows a module and still shows up in the index.
#[derive(Clone)]
struct UndoBefore {
    rel: String,
    content: Option<Vec<u8>>,
}

// --- reporting --------------------------------------------------------------

/// Write the archival record. A refusal is the case where the evidence matters
/// most, so `--report` is honoured there too.
fn write_edit_report(path: &str, value: &serde_json::Value) -> Result<()> {
    let rendered = serde_json::to_string_pretty(value)
        .map_err(|error| Error::Invalid(format!("serialize edit record: {error}")))?;
    std::fs::write(path, format!("{rendered}\n")).map_err(|source| Error::Io {
        context: format!("write report {path}"),
        source,
    })
}

/// Map a certificate refusal onto the same `error.code` shape the grammar
/// verbs use, so one caller-side branch covers every edit verb.
fn certificate_refusal_code(certificate: &greppy_edit::Certificate) -> &'static str {
    let occurrence_miss = certificate.operations.iter().any(|operation| {
        operation.postconditions.iter().any(|postcondition| {
            !postcondition.passed
                && (postcondition.name.contains("occurrences")
                    || postcondition.name.contains("cardinality"))
        })
    });
    if occurrence_miss {
        return "match_count";
    }
    match certificate.status {
        greppy_edit::Status::NotFound => "not_found",
        greppy_edit::Status::Ambiguous => "ambiguous_symbol",
        greppy_edit::Status::Stale => "stale_handle",
        greppy_edit::Status::InvalidResult => "invalid_result",
        greppy_edit::Status::ValidationFailed => "validation_failed",
        greppy_edit::Status::PublishFailed => "publish_failed",
        _ => "refused",
    }
}

// --- dispatch ---------------------------------------------------------------

fn diff_after_line_span(diff: &str) -> Option<(usize, usize)> {
    let mut start = usize::MAX;
    let mut end = 0usize;
    for line in diff.lines().filter(|line| line.starts_with("@@ ")) {
        let range = line
            .split_whitespace()
            .find(|field| field.starts_with('+'))?
            .trim_start_matches('+');
        let (line_start, count) = range.split_once(',').unwrap_or((range, "1"));
        let line_start = line_start.parse::<usize>().ok()?.max(1);
        let count = count.parse::<usize>().ok()?;
        start = start.min(line_start);
        end = end.max(line_start.saturating_add(count.saturating_sub(1)));
    }
    (start != usize::MAX).then_some((start, end.max(start)))
}

fn line_for_byte(content: &[u8], offset: usize) -> usize {
    content[..offset.min(content.len())]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        + 1
}

fn one_line_truncated(text: &str, max_chars: usize) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            control if control.is_control() => escaped.extend(control.escape_default()),
            printable => escaped.push(printable),
        }
    }
    let mut chars = escaped.chars();
    let mut compact = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() && max_chars > 0 {
        compact.pop();
        compact.push('…');
    }
    compact
}

struct BriefJsonContext<'a> {
    root: Option<&'a str>,
    path_filters: &'a QueryPathFilters,
    semantic_backend_unavailable: Option<&'a str>,
}

fn brief_semantic_backend_json(unavailable: Option<&str>) -> serde_json::Value {
    match unavailable {
        Some(detail) => serde_json::json!({
            "status": "unavailable",
            "reason": "asset_missing",
            "detail": detail,
            "fallback": "graph_only",
        }),
        None => serde_json::json!({"status": "available"}),
    }
}

fn expand_alias_path(root: Option<&str>, alias: &str) -> Option<std::path::PathBuf> {
    if alias.is_empty()
        || !alias
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    let root_path = resolve_root(root).ok()?;
    let store_path = workspace_locator::store_path(&root_path);
    Some(store_path.parent()?.join("expand-aliases").join(alias))
}

fn dispatch_expand(id: Option<&str>, json: bool, root: Option<&str>) -> Result<i32> {
    let id = id.unwrap_or("").trim();
    if id.is_empty() {
        return Err(Error::Invalid("expand requires an id".into()));
    }
    let lookup_id = resolve_expand_alias(root, id).unwrap_or_else(|| id.to_string());
    // File and command-output continuations live in the workspace-local pack
    // store and do not depend on graph completeness. Serve them before opening
    // a linked-worktree overlay, whose immutable Base may have been cleaned up.
    let pack_store = open_default_store_pack_writer(root)?;
    let Some(pack) = pack_store.get_expand_pack(&lookup_id)? else {
        // A missing/expired handle cannot be recovered by rebuilding a graph.
        // Report the selected pack store before any structural preparation.
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "status": "expand_handle_not_found",
                    "id": id,
                    "root_path": resolve_root(root)?,
                    "store_path": workspace_locator::store_path(&resolve_root(root)?),
                    "next": {
                        "action": "use_original_project",
                        "command": format!("greppy expand {id} --root ORIGINAL_PROJECT"),
                        "message": "Use the project and store that produced this handle. If it is absent there too, rerun the original command to obtain a new handle; rebuilding a code index cannot recover stored output.",
                    },
                })
            );
        } else {
            println!("expand: id not found in this project or expired: {id}");
            println!(
                "next: for a handle saved in another project, run greppy expand {id} --root ORIGINAL_PROJECT"
            );
            println!(
                "next: if it is missing in the original project too, rerun the original command to obtain a new handle"
            );
        }
        return Ok(1);
    };
    #[cfg(feature = "bash-smart")]
    if pack.command == "bash-smart" {
        let window = bash_smart::ExpandWindow {
            offset: cli_result_offset(),
            limit: cli_result_limit_raw(),
            max_bytes: CLI_MAX_BYTES.with(std::cell::Cell::get),
        };
        return bash_smart::expand(&pack_store, pack, json, window);
    }
    if pack.command == "read-file" {
        return dispatch_read_expand(&pack_store, &pack, json, root);
    }
    drop(pack_store);
    let mut store = open_default_store_query_writer(root)?;
    maybe_reindex_stale(&mut store, root)?;
    if pack.command == "read-smart" {
        return dispatch_read_expand(&store, &pack, json, root);
    }
    let mut payload_text = pack.payload_text.clone();
    let mut payload_json = pack.payload_json.clone();
    if pack.command == "where-am-i" {
        let Some(metadata) = payload_json.as_ref() else {
            println!("expand: invalid where-am-i inventory pack");
            return Ok(1);
        };
        match where_inventory_expand_payload(&store, root, &pack.project, metadata)? {
            Ok((text, value)) => {
                payload_text = text;
                payload_json = Some(value);
            }
            Err(message) => {
                println!("{message}");
                return Ok(1);
            }
        }
    }
    if json {
        let v = serde_json::json!({
            "id": pack.id,
            "project": pack.project,
            "command": pack.command,
            "query": pack.query,
            "graph_generation": pack.graph_generation,
            "created_at": pack.created_at,
            "expires_at": pack.expires_at,
            "summary": pack.summary_json,
            "payload_text": payload_text,
            "payload_json": payload_json,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&v)
                .map_err(|e| Error::Invalid(format!("serialize expand JSON: {e}")))?
        );
    } else {
        print!("{payload_text}");
        if !payload_text.ends_with('\n') {
            println!();
        }
    }
    Ok(0)
}

/// `greppy stats` — print the deterministic graph statistics for the
/// workspace project: file count, per-label node counts, per-type edge
/// counts, and the node/edge totals. Routes through the shared
/// `--root`/project-identity resolution so it reports on the same store
/// the indexer wrote and the query commands read.
///
/// Output is stable and human-readable: the per-label and per-type lists
/// are already sorted by their key inside `Store::stats`, so two runs over
/// an unchanged graph print byte-identical text.
fn dispatch_stats(root: Option<&str>) -> Result<i32> {
    let store = open_default_store(root)?;
    let project = project_for(root)?;
    let stats = store.stats(&project)?;
    println!("project: {}", stats.project);
    println!("files: {}", stats.file_count);
    println!("nodes: {}", stats.total_nodes);
    for lc in &stats.node_counts_by_label {
        println!("  {} {}", lc.label, lc.count);
    }
    println!("edges: {}", stats.total_edges);
    for ec in &stats.edge_counts_by_type {
        println!("  {} {}", ec.edge_type, ec.count);
    }
    Ok(0)
}

fn provider_diagnostics_status(provider: &greppy_store::ProviderState) -> String {
    if provider.unsupported_edge_classes.is_empty() {
        return provider.status.clone();
    }
    format!(
        "{} (unsupported: {})",
        provider.status,
        provider.unsupported_edge_classes.join(", ")
    )
}

fn dispatch_diagnostics(json: bool, root: Option<&str>) -> Result<i32> {
    let store = open_default_store(root)?;
    let diag = store.diagnostics()?;
    let root_path = resolve_root(root)?;
    let store_path = workspace_locator::store_path(&root_path);
    let store_cow = crate::store_cow::diagnostics(&root_path, &store, &store_path);
    if json {
        let mut value = serde_json::to_value(&diag)
            .map_err(|e| Error::Invalid(format!("serialize diagnostics JSON: {e}")))?;
        value["store_cow"] = store_cow;
        println!(
            "{}",
            serde_json::to_string_pretty(&value)
                .map_err(|e| Error::Invalid(format!("serialize diagnostics JSON: {e}")))?
        );
        return Ok(if diag.is_healthy() { 0 } else { EXIT_IO as i32 });
    }

    println!(
        "schema: {}/{}",
        diag.schema_version, diag.expected_schema_version
    );
    println!(
        "integrity: {}",
        if diag.integrity_ok { "ok" } else { "failed" }
    );
    println!(
        "store_mode: {}",
        store_cow["mode"].as_str().unwrap_or("single")
    );
    if let Some(identity) = store_cow["base_identity"].as_str() {
        println!("base_identity: {identity}");
    }
    if let (Some(dirty), Some(deleted)) = (
        store_cow["dirty_file_count"].as_u64(),
        store_cow["deleted_file_count"].as_u64(),
    ) {
        println!("delta_paths: dirty={dirty} deleted={deleted}");
    }
    if let Some(reason) = store_cow["fallback_reason"].as_str() {
        println!("store_fallback: {reason}");
    }
    for message in &diag.integrity_messages {
        println!("  integrity_message: {message}");
    }
    println!("workspaces: {}", diag.workspace_states.len());
    for workspace in &diag.workspace_states {
        println!(
            "  {} generation={} indexer={}",
            workspace.root_path, workspace.graph_generation, workspace.indexer_version
        );
    }
    println!("projects: {}", diag.projects.len());
    for project in &diag.projects {
        println!(
            "  {} files={} nodes={} edges={} incomplete_providers={}",
            project.project.name,
            project.stats.file_count,
            project.stats.total_nodes,
            project.stats.total_edges,
            project.incomplete_provider_count
        );
        for skip in &project.skip_counts_by_reason {
            println!("    skipped {} {}", skip.reason, skip.count);
        }
        for provider in &project.provider_states {
            let status = provider_diagnostics_status(provider);
            println!(
                "    provider {} status={} files={}/{} missing_edges={}",
                provider.language,
                status,
                provider.files_indexed,
                provider.files_seen,
                provider.unsupported_edge_classes.len()
            );
        }
    }

    Ok(if diag.is_healthy() { 0 } else { EXIT_IO as i32 })
}

fn dispatch_doctor(
    json: bool,
    root: Option<&str>,
    embedding_args: EmbeddingCliArgs<'_>,
) -> Result<i32> {
    dispatch_index_health("doctor", json, root, embedding_args)
}

fn combined_inference_gpu_memory() -> u64 {
    let embedding_args = EmbeddingCliArgs {
        device: None,
        no_gpu: false,
    };
    let embedding = embedding_config_optional(embedding_args)
        .ok()
        .flatten()
        .and_then(|cfg| {
            let EmbeddingModelSource::Gguf { gguf, .. } = cfg.source;
            std::fs::metadata(gguf).ok()
        })
        .map(|metadata| {
            greppy_embed_native::estimated_gpu_memory(
                greppy_embed_native::InferenceModelKind::EmbeddingGemma,
                metadata.len(),
            )
        })
        .unwrap_or(0);
    let summary = qwen_summary_config_optional()
        .ok()
        .flatten()
        .map(|cfg| {
            let model_bytes = std::fs::metadata(cfg.gguf)
                .map(|metadata| metadata.len())
                .unwrap_or(qwen35_assets::GGUF_BYTES);
            greppy_embed_native::estimated_gpu_memory(
                greppy_embed_native::InferenceModelKind::Qwen35,
                model_bytes,
            )
        })
        .unwrap_or(0);
    embedding.saturating_add(summary)
}

#[derive(Default)]
struct DirtyOverlay {
    git_available: bool,
    diagnostic: Option<&'static str>,
    clean: bool,
    total: usize,
    staged_count: usize,
    unstaged_count: usize,
    untracked_count: usize,
    ignored_count: usize,
    deleted_count: usize,
    renamed_count: usize,
    files: Vec<DirtyOverlayFile>,
}

struct DirtyOverlayFile {
    path: String,
    old_path: Option<String>,
    index_status: char,
    worktree_status: char,
    staged: bool,
    unstaged: bool,
    untracked: bool,
    ignored: bool,
    deleted: bool,
    renamed: bool,
}

impl DirtyOverlay {
    fn to_json(&self) -> serde_json::Value {
        let files = self
            .files
            .iter()
            .take(40)
            .map(|f| {
                serde_json::json!({
                    "path": f.path,
                    "old_path": f.old_path,
                    "index_status": f.index_status.to_string(),
                    "worktree_status": f.worktree_status.to_string(),
                    "staged": f.staged,
                    "unstaged": f.unstaged,
                    "untracked": f.untracked,
                    "ignored": f.ignored,
                    "deleted": f.deleted,
                    "renamed": f.renamed,
                })
            })
            .collect::<Vec<_>>();
        serde_json::json!({
            "git_available": self.git_available,
            "clean": self.git_available.then_some(self.clean),
            "assessment": if self.git_available { "assessed" } else { "unknown" },
            "diagnostic": self.diagnostic,
            "total": self.total,
            "staged_count": self.staged_count,
            "unstaged_count": self.unstaged_count,
            "untracked_count": self.untracked_count,
            "ignored_count": self.ignored_count,
            "deleted_count": self.deleted_count,
            "renamed_count": self.renamed_count,
            "shown": files.len(),
            "omitted": self.total.saturating_sub(files.len()),
            "files": files,
        })
    }
}

/// `allow_optional_locks` is false for `doctor`. `git status` otherwise takes
/// an optional index lock and rewrites `.git/index` when stat cache entries
/// are racy (typical after `cp -R`). That rewrite changes the index signature
/// with zero stale files and makes a healthy copy look drifted. `GIT_OPTIONAL_LOCKS=0`
/// keeps the status read-only.
fn dirty_overlay_locking(
    root_path: &std::path::Path,
    allow_optional_locks: bool,
) -> Result<DirtyOverlay> {
    let mut command = greppy_git::command();
    if !allow_optional_locks {
        command.env("GIT_OPTIONAL_LOCKS", "0");
    }
    let out = command
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "--ignored=matching",
            "--untracked-files=all",
        ])
        .current_dir(root_path)
        .output();
    let out = match out {
        Ok(out) => out,
        // NotFound can also mean the working directory disappeared. Only a
        // valid repository directory makes a missing executable advisory.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && root_path.is_dir() => {
            return Ok(DirtyOverlay {
                diagnostic: Some("git executable unavailable; repository dirtiness is unknown"),
                ..DirtyOverlay::default()
            });
        }
        Err(e) => return Err(Error::io("spawn git status for dirty overlay", e)),
    };
    if !out.status.success() {
        return Ok(DirtyOverlay {
            diagnostic: Some("git status unsuccessful; repository dirtiness is unknown"),
            ..DirtyOverlay::default()
        });
    }

    let mut overlay = DirtyOverlay {
        git_available: true,
        clean: true,
        ..DirtyOverlay::default()
    };
    let mut records = out.stdout.split(|b| *b == 0).filter(|r| !r.is_empty());
    while let Some(record) = records.next() {
        if record.len() < 4 {
            continue;
        }
        let index_status = record[0] as char;
        let worktree_status = record[1] as char;
        let mut path = String::from_utf8_lossy(&record[3..]).to_string();
        let mut old_path = None;
        let renamed = matches!(index_status, 'R' | 'C') || matches!(worktree_status, 'R' | 'C');
        if renamed {
            if let Some(next) = records.next() {
                old_path = Some(String::from_utf8_lossy(next).to_string());
            } else if let Some((old, new)) = path.split_once(" -> ") {
                old_path = Some(old.to_string());
                path = new.to_string();
            }
        }
        let untracked = index_status == '?' && worktree_status == '?';
        let ignored = index_status == '!' && worktree_status == '!';
        let staged = !matches!(index_status, ' ' | '?' | '!');
        let unstaged = !matches!(worktree_status, ' ' | '?' | '!');
        let deleted = matches!(index_status, 'D') || matches!(worktree_status, 'D');

        overlay.staged_count += usize::from(staged);
        overlay.unstaged_count += usize::from(unstaged);
        overlay.untracked_count += usize::from(untracked);
        overlay.ignored_count += usize::from(ignored);
        overlay.deleted_count += usize::from(deleted);
        overlay.renamed_count += usize::from(renamed);
        overlay.files.push(DirtyOverlayFile {
            path,
            old_path,
            index_status,
            worktree_status,
            staged,
            unstaged,
            untracked,
            ignored,
            deleted,
            renamed,
        });
    }
    overlay.files.sort_by(|a, b| a.path.cmp(&b.path));
    overlay.total = overlay.files.len();
    overlay.clean = overlay.total == 0;
    Ok(overlay)
}

fn cache_path_bytes(path: &std::path::Path) -> u64 {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if metadata.file_type().is_symlink() {
        return 0;
    }
    if metadata.is_file() {
        return metadata.len();
    }
    if !metadata.is_dir() {
        return 0;
    }
    std::fs::read_dir(path)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| cache_path_bytes(&entry.path()))
        .fold(0u64, u64::saturating_add)
}

/// `greppy who-calls S` — the callers and users of `S`: every node with an
/// incoming CALLS or USAGE edge into `S`. Printed as `qualified_name file:line`
/// so an agent can jump straight to each call site's enclosing symbol.
/// Content-search fallback for who-calls when the call/usage
/// GRAPH has no edges for `symbol` (e.g. a weakly-connected single-file symbol,
/// a macro, or a name that is not a graph node at all). Runs the indexed
/// live source search on the name so the agent still gets `file:line` hits from ONE
/// greppy call — instead of finding nothing and falling back to a grep loop.
/// This fallback keeps name queries from losing to a plain source search when
/// the graph has no corresponding symbol.
fn content_fallback(
    store: &greppy_store::Store,
    root: Option<&str>,
    symbol: &str,
    kind: &str,
    path_filters: &QueryPathFilters,
) -> Result<i32> {
    let project = project_for(root)?;
    let suggestions = symbol_miss_suggestions(store, &project, symbol);
    if has_case_variant_suggestion(&suggestions, symbol) {
        print_symbol_miss_guidance(store, &project, symbol);
        return Ok(1);
    }
    let mut hits = greppy_search::search_code(store, &project, symbol, 200)?;
    if hits.is_empty() {
        hits = live_grep_code_hits(symbol, &resolve_root(root)?)?;
    }
    hits.retain(|hit| {
        hit.location
            .rsplit_once(':')
            .is_some_and(|(path, _)| path_filters.matches(path))
    });
    hits.truncate(50);
    if hits.is_empty() {
        print_symbol_miss_guidance(store, &project, symbol);
        if !path_filters.is_empty() {
            println!(
                "no {kind} or source matches under path filter: {}",
                path_filters.shown()
            );
        }
        return Ok(1);
    }
    println!(
        "(`{symbol}` is not a graph symbol; {} source match(es) (would-be {kind}):)",
        hits.len()
    );
    for h in &hits {
        println!("{}  {}", h.location, clamp_snippet(&h.snippet));
    }
    for suggestion in suggestions {
        println!("suggestion: `{suggestion}`");
    }
    println!("try: greppy search-symbol {}", shell_example_arg(symbol));
    println!("try: greppy search {}", shell_example_arg(symbol));
    Ok(0)
}

// ---------------------------------------------------------------------------
// Several targets per call — stable CLI grammar contract.
//
// A positional argument is a TARGET, never a path filter: the only path filter
// is `--path`, and it narrows every target in the batch. An argument the
// grammar does not provide — a path, a glob, an empty string, a name that does
// not resolve — is an error that names it, never an invented answer for the
// targets that happened to resolve. Every result says which target it answers
// for, in text and in `--json`.
// ---------------------------------------------------------------------------

/// Path-shaped: it carries a directory separator and is not one of the
/// `file.rs::Symbol` qualified names greppy itself prints.
fn looks_like_path(target: &str) -> bool {
    !names_an_operator(target)
        && (target.contains('/') || target.contains('\\'))
        && !target.contains("::")
}

/// Exit code of a multi-name search: a retryable refusal (75) or an error
/// outranks results, because the caller must retry rather than read a partial
/// answer as final; otherwise any match (0) wins over no match (1).
fn combine_search_exit(previous: i32, status: i32) -> i32 {
    if status > 1 || previous > 1 {
        previous.max(status)
    } else {
        previous.min(status)
    }
}

/// `operator[]`, `operator*` and `Box::operator/` of C++.
fn names_an_operator(target: &str) -> bool {
    let name = target.rsplit("::").next().unwrap_or(target);
    let name = name.rsplit('.').next().unwrap_or(name);
    name.strip_prefix("operator")
        .and_then(|sign| sign.trim_start().chars().next())
        .is_some_and(|sign| sign.is_ascii_punctuation() && sign != '_' && sign != '"')
}

fn looks_like_glob(target: &str) -> bool {
    if names_an_operator(target) {
        return false;
    }
    // In a qualified `file::Symbol` target the brackets of the file part are
    // literal: route files such as `api/[...path].js` or `app/[id]/page.tsx`
    // are ordinary names, and greppy prints them that way itself.
    let (file, symbol) = match target.split_once("::") {
        Some((file, symbol)) => (file, symbol),
        None => ("", target),
    };
    file.contains('*')
        || file.contains('?')
        || symbol.contains('*')
        || symbol.contains('?')
        || (symbol.contains('[') && symbol.contains(']'))
}

/// Rule 1: reject what the grammar does not provide instead of reinterpreting
/// it. Each of these used to become a silent path filter or an empty answer.
fn validate_nav_target(target: &str) -> Result<()> {
    if target.trim().is_empty() {
        return Err(Error::Invalid(
            "empty target: a symbol name was expected (an unexpanded shell variable produces \
             this). Nothing was looked up."
                .into(),
        ));
    }
    // A mistyped flag must not be swallowed as a target. `-x` stays a target
    // (after `--` a leading dash is part of the name) and fails as an unknown
    // symbol, which names it just as clearly.
    if target.starts_with("--") {
        return Err(Error::Invalid(format!(
            "unknown flag `{target}`; it was not read as a symbol. The path filter is `--path`"
        )));
    }
    if looks_like_glob(target) {
        let literal = target.replace(['*', '?', '[', ']'], "");
        return Err(Error::Invalid(format!(
            "`{target}` is a glob, not a symbol name, and greppy never expands one. Run \
             `greppy search-symbol {}` for the exact name first",
            shell_example_arg(&literal)
        )));
    }
    if looks_like_path(target) {
        let line = target.rsplit_once(':').map(|(_, line)| line);
        if line.is_some_and(|line| line.parse::<usize>().is_ok()) {
            return Err(Error::Invalid(format!(
                "`{target}` is a place, not a symbol. `greppy graph-locate {target}` names the \
                 symbol there"
            )));
        }
        return Err(Error::Invalid(format!(
            "`{target}` is a path, but a positional argument is always a symbol. To restrict the \
             results to it write `--path {target}`"
        )));
    }
    Ok(())
}

/// The name in `value` where it is written the way code or a tool writes it:
/// `fill()` for `fill`, Go's `(*Box).Area` for `Box.Area`, and an absolute file
/// before `::` for the one in the workspace.
fn symbol_as_named(value: &str, root: Option<&str>) -> String {
    let mut name = value.trim();
    if let Some(called) = name.strip_suffix("()") {
        if !called.is_empty() && !called.ends_with("operator") {
            name = called;
        }
    }
    let (file, symbol) = name.rsplit_once("::").unwrap_or(("", name));
    let receiver = symbol
        .strip_prefix('(')
        .and_then(|rest| rest.split_once(")."))
        .map(|(owner, method)| (owner.trim_start_matches('*'), method))
        .filter(|(owner, method)| !owner.is_empty() && !method.is_empty());
    let symbol = receiver.map_or(symbol.to_owned(), |(owner, method)| {
        format!("{owner}.{method}")
    });
    if file.is_empty() {
        // `::name` keeps its colons: it is not the same as `name`.
        return if name.starts_with("::") {
            name.to_owned()
        } else {
            symbol
        };
    }
    let inside = std::path::Path::new(file)
        .is_absolute()
        .then(|| resolve_root(root).ok())
        .flatten()
        .and_then(|root| {
            Some(
                std::path::Path::new(file)
                    .strip_prefix(root)
                    .ok()?
                    .to_owned(),
            )
        });
    let file = inside.map_or(file.to_owned(), |file| {
        file.to_string_lossy().replace('\\', "/")
    });
    format!("{file}::{symbol}")
}

/// Targets as written, by the name they have in the index, with `-` replaced by what arrived on the pipe.
fn nav_targets(raw: &[String], root: Option<&str>) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for value in raw {
        if value == "-" {
            out.extend(targets_from_stdin()?);
            continue;
        }
        out.push(symbol_as_named(value, root));
    }
    for target in &out {
        validate_nav_target(target)?;
    }
    Ok(out)
}

/// `read` can distinguish a path from a symbol without guessing about graph
/// meaning: either the spelling is path-shaped or it resolves to a real file.
/// Keep every other target validation so empty input, globs, and mistyped flags
/// still receive their precise usage status.
fn read_targets(raw: &[String], root: Option<&str>) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for value in raw {
        if value == "-" {
            out.extend(targets_from_stdin()?);
        } else {
            out.push(symbol_as_named(value, root));
        }
    }
    for target in &out {
        if !looks_like_path(target) {
            validate_nav_target(target)?;
        }
    }
    Ok(out)
}

/// CHAIN: `greppy who-calls S --json | greppy brief -`. Result rows become the
/// next command's targets; the previous call's `targets` echo does not — that
/// is what it was asked, not what it answered.
fn targets_from_stdin() -> Result<Vec<String>> {
    use std::io::Read as _;
    let mut buffer = String::new();
    std::io::stdin()
        .read_to_string(&mut buffer)
        .map_err(|source| Error::io("read targets from stdin", source))?;
    let text = buffer.trim();
    if text.is_empty() {
        return Err(Error::Invalid(
            "`-` was given but nothing arrived on the pipe".into(),
        ));
    }
    let mut out: Vec<String> = Vec::new();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
        collect_piped_targets(&value, &mut out);
    }
    if out.is_empty() {
        for line in text.lines() {
            let Some(name) = piped_text_target(line) else {
                continue;
            };
            if !out.contains(&name) {
                out.push(name);
            }
        }
    }
    if out.is_empty() {
        return Err(Error::Invalid(
            "`-` was given but the piped input carried no targets".into(),
        ));
    }
    Ok(out)
}

/// One target from a text result line. A navigation or search row `file:line  name …` becomes
/// the file-qualified symbol `file::name`, so `search-symbol X | read -` reads what was found.
/// Indented hint lines, `status:`-style headers and expand footers carry no target.
fn piped_text_target(line: &str) -> Option<String> {
    if line.starts_with(char::is_whitespace) {
        return None;
    }
    let mut fields = line.split_whitespace();
    let first = fields.next()?.trim();
    if let Some((path, line_no)) = first.rsplit_once(':') {
        if !path.is_empty() && !line_no.is_empty() && line_no.bytes().all(|b| b.is_ascii_digit()) {
            return Some(match fields.next() {
                Some(name) if !name.starts_with('\u{2014}') => format!("{path}::{name}"),
                _ => first.to_string(),
            });
        }
    }
    if first.ends_with(':') {
        return None;
    }
    Some(first.to_string())
}

fn collect_piped_targets(value: &serde_json::Value, out: &mut Vec<String>) {
    let mut rows: Vec<&serde_json::Value> = Vec::new();
    for key in ["hits", "definitions", "candidates"] {
        if let Some(array) = value.get(key).and_then(serde_json::Value::as_array) {
            rows.extend(array.iter());
        }
    }
    if rows.is_empty() {
        match value.as_array() {
            Some(array) => rows.extend(array.iter()),
            None => rows.push(value),
        }
    }
    // (name, file) per row; the file only enters the target when the bare
    // qualified name would be ambiguous — otherwise the shortest form wins.
    let mut pairs: Vec<(String, Option<String>)> = Vec::new();
    for row in rows {
        let name = if let Some(text) = row.as_str() {
            Some(text.to_string())
        } else {
            row.get("qualified_name")
                .or_else(|| row.get("symbol"))
                .or_else(|| row.get("path"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        };
        let Some(name) = name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()) else {
            continue;
        };
        let file = row
            .get("file")
            .or_else(|| row.get("file_path"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        pairs.push((name, file));
    }
    for index in 0..pairs.len() {
        let (name, file) = &pairs[index];
        let ambiguous = pairs
            .iter()
            .enumerate()
            .any(|(other, (candidate, _))| other != index && candidate == name);
        let target = match (ambiguous, file) {
            (true, Some(file)) if !name.starts_with(file.as_str()) => format!("{file}::{name}"),
            _ => name.clone(),
        };
        if !out.contains(&target) {
            out.push(target);
        }
    }
}

// Relative and absent search filters retain grep's bounded no-match contract.
// A canonical, existing absolute path can prove a wrong graph root before any
// index or embedding work is started.
fn validate_search_path_scope(root: Option<&str>, paths: &[String]) -> Result<()> {
    let existing_absolute = paths
        .iter()
        .filter(|raw| {
            let path = std::path::Path::new(raw.as_str());
            path.is_absolute() && path.exists()
        })
        .cloned()
        .collect::<Vec<_>>();
    validate_path_filters(root, &existing_absolute, "--path")
}

/// Rule 2: `--path` is the only path filter, so a `--path` that cannot narrow
/// anything is a mistake, not an empty scope. Answering "nothing found" would
/// confirm a typo as a fact about the repository.
///
/// `label` is how the caller spelled the filter, so the message names what was
/// actually written: `--path` for the flag, `path` for `search-code`'s
/// grep-shaped `PATTERN [PATH …]` positional.
fn validate_path_filters(root: Option<&str>, paths: &[String], label: &str) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let root_path = resolve_root(root)?;
    let canonical_root = root_path
        .canonicalize()
        .unwrap_or_else(|_| root_path.clone());
    for raw in paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(Error::Invalid(format!(
                "{label} needs a file or directory inside the repository"
            )));
        }
        let supplied = std::path::Path::new(trimmed);
        let mut candidates = Vec::new();
        if supplied.is_absolute() {
            candidates.push(supplied.to_path_buf());
        } else {
            if let Ok(cwd) = std::env::current_dir() {
                candidates.push(cwd.join(supplied));
            }
            candidates.push(root_path.join(supplied));
        }
        let Some(canonical) = candidates.iter().find_map(|c| c.canonicalize().ok()) else {
            return Err(Error::Invalid(format!(
                "{label} `{trimmed}` does not exist under {}",
                root_path.display()
            )));
        };
        if !canonical.starts_with(&canonical_root) {
            return Err(Error::Invalid(format!(
                "{label} `{trimmed}` is outside the repository {}; it cannot narrow anything in it; choose --root for the repository containing the target, or use greppy read-file for a direct file read",
                root_path.display()
            )));
        }
    }
    Ok(())
}

/// A refusal has to identify WHICH target failed — "symbol not found" without
/// the name forces the caller to bisect their own batch — and it keeps the
/// near-match guidance that turns the refusal into one cheap retry.
fn unknown_targets_message(
    store: &greppy_store::Store,
    project: &str,
    missing: &[String],
) -> String {
    let mut message = if missing.len() == 1 {
        format!("symbol not found: `{}`", missing[0])
    } else {
        format!(
            "symbols not found: {}",
            missing
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    message.push_str(" — no results were printed for the other targets either.");
    for name in missing {
        let suggestions = symbol_miss_suggestions(store, project, name);
        if !suggestions.is_empty() {
            message.push_str(&format!(
                "\n  `{name}`: did you mean {}?",
                suggestions
                    .iter()
                    .take(5)
                    .map(|s| format!("`{s}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    message
}

/// A bare name that names definitions in more than one FILE is ambiguous.
/// Answering for one of them, or silently merging both into one answer, is the
/// same reinterpretation rule 1 forbids — so refuse and print the qualified
/// names that select each definition. Several nodes on one definition site (a
/// struct and its impl) are not ambiguity.
fn ensure_unambiguous_target(store: &greppy_store::Store, target: &str, ids: &[i64]) -> Result<()> {
    if ids.len() < 2 {
        return Ok(());
    }
    let path_qualified = split_path_qualified(target).is_some();
    let mut files: Vec<String> = Vec::new();
    let mut sites: Vec<(String, i64, String)> = Vec::new();
    for id in overloads::without_parts(store, ids)? {
        let Some(node) = store.get_node(id)? else {
            continue;
        };
        if is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name) {
            continue;
        }
        if !files.contains(&node.file_path) {
            files.push(node.file_path.clone());
        }
        let start = node.start_line.max(1);
        let name = overloads::family(&node);
        if !sites
            .iter()
            .any(|(file, line, other)| file == &node.file_path && (*line == start || other == name))
        {
            sites.push((node.file_path.clone(), start, name.to_string()));
        }
    }
    if path_qualified {
        // One file can still hold the name twice (`Calls::new`, `Call::new`).
        if sites.len() < 2 || !nav::definitions_have_distinct_owners(&sites) {
            return Ok(());
        }
        sites.sort();
        return Err(Error::Invalid(format!(
            "`{target}` is {} definitions, so the answer would be a merge of them. Name the \
             definition: {}",
            sites.len(),
            nav::definition_addresses(&sites)
                .iter()
                .map(|address| format!("`{address}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    if files.len() < 2 {
        return Ok(());
    }
    files.sort();
    Err(Error::Invalid(format!(
        "`{target}` is defined in {} files, so the answer would be for one of them or for a \
         merge of both. Name the definition: {}",
        files.len(),
        files
            .iter()
            .map(|file| format!("`{file}::{target}`"))
            .collect::<Vec<_>>()
            .join(", ")
    )))
}

/// A definition is not a reference to itself: the target nodes, the members the
/// target owns, and the synthetic anchor of the file the target is defined in
/// are all part of the definition. Import anchors of OTHER files stay — they
/// A definition that only exists to exercise other code. `brief` reports "the
/// tests that reach it" and `impact` "the tests among it"; both mean the
/// test functions and, where a file has its tests outside of every function,
/// as `test("adds", () => ..)` in JavaScript, that file.
fn is_test_node(node: &greppy_store::Node) -> bool {
    let in_test_tree = is_test_path(&node.file_path);
    if is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name) {
        return in_test_tree;
    }
    let name = node.name.as_str();
    let test_name = name.starts_with("test_")
        || name.starts_with("t_")
        || name.starts_with("Test")
        || name.ends_with("_test");
    in_test_tree || test_name
}

/// `tests/a.py`, `a_test.go`, `a.spec.ts`, `src/__tests__/a.js`, `ShopTest.java`.
fn is_test_path(path: &str) -> bool {
    let (folders, file) = path.rsplit_once('/').unwrap_or(("", path));
    let is_test_folder = |part: &str| matches!(part, "test" | "tests" | "__tests__" | "spec");
    let stem = file.split('.').next().unwrap_or(file);
    folders.split('/').any(is_test_folder)
        || path.split('/').any(|part| part.starts_with("test_"))
        || path.contains("_test.")
        || path.contains("_spec.")
        || path.contains(".test.")
        || path.contains(".spec.")
        || ["Test", "Tests", "Spec"]
            .iter()
            .any(|end| stem.len() > end.len() && stem.ends_with(end))
}

/// The raw `--limit`, without the offset `cli_result_limit` folds in: the
/// multi-target window is computed explicitly as `[offset, offset + limit)`.
fn cli_result_limit_raw() -> Option<usize> {
    CLI_RESULT_LIMIT.with(|value| value.get())
}

/// Rule 5: the handle marks exactly the span that was printed — when the source
/// is capped, it covers the shown lines only, never the rest of the definition.
fn node_source_and_handle(
    root_path: &std::path::Path,
    node: &greppy_store::Node,
) -> Option<(String, String)> {
    let span = read_span_with_meta(
        root_path,
        &node.file_path,
        node.start_line,
        node.end_line,
        CODE_SPAN_CAP,
        false,
    )?;
    let content = std::fs::read(root_path.join(&node.file_path)).ok()?;
    let (byte_start, byte_end) =
        line_range_to_bytes(&content, node.start_line as usize, span.end_line as usize);
    let handle = greppy_edit::EditHandle::for_range(
        root_path,
        std::path::Path::new(&node.file_path),
        &content,
        byte_start,
        byte_end,
    )
    .ok()?;
    Some((span.text, handle.encode()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NavKind {
    WhoCalls,
    Callees,
}

struct NavMultiRequest<'a> {
    command: &'a str,
    kind: NavKind,
    targets: &'a [String],
    paths: &'a [String],
    code: bool,
    all: bool,
    json: bool,
    root: Option<&'a str>,
}

struct NavRow {
    target: usize,
    node: greppy_store::Node,
    edge_type: Option<String>,
    hops: Option<usize>,
    /// Call site for who-calls (CALLS preferred over USAGE); definition line for callees.
    line: u32,
    /// `<module>` when a synthetic file anchor is a real module-scope caller.
    display_name: Option<String>,
    /// Who-calls rows locate the call. Callees locate the definition, matching
    /// the single-symbol path.
    call_site: bool,
}

#[allow(clippy::too_many_arguments)]
fn dispatch_nav(
    command: &str,
    kind: NavKind,
    symbols: &[String],
    paths: &[String],
    code: bool,
    all: bool,
    json: bool,
    root: Option<&str>,
) -> Result<i32> {
    let targets = nav_targets(symbols, root)?;
    validate_path_filters(root, paths, "--path")?;
    if targets.len() > 1 {
        return dispatch_nav_multi(NavMultiRequest {
            command,
            kind,
            targets: &targets,
            paths,
            code,
            all,
            json,
            root,
        });
    }
    let symbol = targets.first().map(String::as_str);
    match kind {
        NavKind::WhoCalls => dispatch_who_calls(symbol, paths, code, all, json, root),
        NavKind::Callees => dispatch_callees(symbol, paths, code, all, json, root),
    }
}

fn dispatch_nav_multi(req: NavMultiRequest<'_>) -> Result<i32> {
    let mut store = open_default_store_query_writer(req.root)?;
    maybe_reindex_stale(&mut store, req.root)?;
    let project = project_for(req.root)?;
    let gate_extra = serde_json::json!({
        "symbol": req.targets.join(" "),
        "symbol_found": false,
        "all": req.all,
    });
    if let Some(code) = graph_stale_gate(
        &store,
        req.root,
        &project,
        req.command,
        req.json,
        gate_extra.clone(),
        "hits",
    )? {
        return Ok(code);
    }
    if let Some(code) = provider_policy_graph_gate(
        &store,
        req.root,
        &project,
        req.command,
        req.json,
        gate_extra,
        "hits",
    )? {
        return Ok(code);
    }
    // Rule 1: resolve EVERY target before anything is printed. Answering for
    // the neighbours of an unknown name looks like a complete answer and hides
    // the typo for the rest of the session.
    let mut resolved: Vec<Vec<i64>> = Vec::with_capacity(req.targets.len());
    let mut missing: Vec<String> = Vec::new();
    for target in req.targets {
        let ids = resolve_related_nodes(&store, Some(target.as_str()))?;
        if ids.is_empty() {
            missing.push(target.clone());
        }
        resolved.push(ids);
    }
    if !missing.is_empty() {
        return Err(Error::Invalid(unknown_targets_message(
            &store, &project, &missing,
        )));
    }
    for (index, ids) in resolved.iter().enumerate() {
        ensure_unambiguous_target(&store, &req.targets[index], ids)?;
    }
    let path_filters = prepare_query_path_filters(req.root, req.command, "", req.paths)?;
    let mut factory_cache = crate::nav::FactoryReceiverCache::default();
    let mut factory_remaining = crate::nav::factory_receiver_limit(req.code, req.all);
    let unresolved_factories = resolved
        .iter()
        .map(|ids| {
            if req.kind == NavKind::Callees {
                let page = factory_cache.page(&store, ids, factory_remaining, |path| {
                    path_filters.matches(path)
                })?;
                factory_remaining = factory_remaining.saturating_sub(page.rows.len());
                Ok(page)
            } else {
                Ok(crate::nav::FactoryReceiverPage::default())
            }
        })
        .collect::<Result<Vec<_>>>()?;

    let mut rows: Vec<NavRow> = Vec::new();
    let mut totals = vec![0usize; req.targets.len()];
    let mut tests: Vec<Vec<serde_json::Value>> = vec![Vec::new(); req.targets.len()];
    let mut unresolved_by_target = Vec::with_capacity(req.targets.len());
    for (index, ids) in resolved.iter().enumerate() {
        if req.kind == NavKind::WhoCalls {
            let fetch_limit = unresolved_receiver_fetch_limit(req.code, req.all);
            let mut unresolved = unresolved_option_receivers(&store, ids, fetch_limit)?;
            unresolved.retain(|item| path_filters.matches(&item.file));
            // Keep each filtered candidate set intact until the shared
            // response window can be applied after resolved callers.
            unresolved_by_target.push(UnresolvedReceiverPage {
                total: unresolved.len(),
                rows: unresolved,
                omitted: 0,
                truncated: false,
            });
        } else {
            unresolved_by_target.push(UnresolvedReceiverPage {
                rows: Vec::new(),
                total: 0,
                omitted: 0,
                truncated: false,
            });
        }
        let mut collected = nav_rows_for_target(&store, &project, ids, index, req.kind)?;
        collected.retain(|row| path_filters.matches(&row.node.file_path));
        totals[index] = collected.len();
        tests[index] = collected
            .iter()
            .filter(|row| is_test_node(&row.node))
            .map(|row| node_hit_json(&row.node))
            .collect();
        rows.extend(collected);
    }

    // JSON retains its prefix for the shared JSON skip. Text selects actual
    // caller rows here; headings and unresolved diagnostics are not callers.
    let total = rows.len();
    let default_cap = if req.code { CODE_NAV_LIMIT } else { NAV_LIMIT };
    let offset = cli_result_offset();
    let limit = cli_result_limit_raw().unwrap_or(if req.all { usize::MAX } else { default_cap });
    let combined_total = total + unresolved_by_target.iter().map(|p| p.total).sum::<usize>();
    let mut diagnostic_skip = offset.saturating_sub(total);
    let mut diagnostic_budget = limit.saturating_sub(total.saturating_sub(offset).min(limit));
    let mut unresolved_base = total;
    let mut unresolved_starts = Vec::with_capacity(unresolved_by_target.len());
    for page in &mut unresolved_by_target {
        let start = diagnostic_skip.min(page.total);
        unresolved_starts.push(unresolved_base + start);
        unresolved_base += page.total;
        diagnostic_skip = diagnostic_skip.saturating_sub(page.total);
        let count = diagnostic_budget.min(page.total - start);
        diagnostic_budget = diagnostic_budget.saturating_sub(count);
        page.rows = page.rows[start..start + count].to_vec();
        page.omitted = page.total - count;
        page.truncated = page.omitted > 0;
    }
    let start = if req.json { 0 } else { offset.min(total) };
    let end = offset.saturating_add(limit).min(total);
    let window = &rows[start..end];
    let shown = window.len();
    let root_path = resolve_root(req.root)?;

    if req.json {
        let hits: Vec<serde_json::Value> = window
            .iter()
            .map(|row| nav_row_json(row, &req.targets[row.target], req.code, &root_path))
            .collect();
        let targets_json: Vec<serde_json::Value> = req
            .targets
            .iter()
            .enumerate()
            .map(|(index, symbol)| {
                let mut entry = serde_json::json!({
                    "symbol": symbol,
                    "symbol_found": true,
                    "total_exact": totals[index],
                });
                entry["tests"] = serde_json::json!(tests[index]);
                let page = &unresolved_by_target[index];
                if page.total > 0 || page.omitted > 0 || page.truncated {
                    entry["callers_incomplete"] = serde_json::json!(true);
                    entry["unresolved_omitted"] = serde_json::json!(page.omitted);
                    entry["unresolved_truncated"] = serde_json::json!(page.truncated);
                }
                entry
            })
            .collect();
        let freshness = nav_freshness_json(&store, req.root, &project);
        let fresh = freshness
            .get("fresh")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let incomplete_providers = query_incomplete_provider_json(&store, &project, req.command)?;
        let omitted = total.saturating_sub(shown);
        let mut value = serde_json::json!({
            "command": req.command,
            "symbol": req.targets.join(" "),
            "targets": targets_json,
            "project": project,
            "symbol_found": true,
            "fresh": fresh,
            "freshness": freshness,
            "provider_complete": incomplete_providers.is_empty(),
            "incomplete_provider_count": incomplete_providers.len(),
            "incomplete_providers": incomplete_providers,
            "total_exact": total,
            "shown": shown,
            "omitted": omitted,
            "truncated": omitted > 0,
            "all": req.all,
            "hits": hits,
        });
        let factory_rows = unresolved_factories
            .iter()
            .enumerate()
            .flat_map(|(index, rows)| {
                rows.rows.iter().cloned().map(move |mut row| {
                    row["target"] = serde_json::json!(req.targets[index]);
                    row["next"] = serde_json::json!(format!("greppy read {}", req.targets[index]));
                    row
                })
            })
            .collect::<Vec<_>>();
        let factory_total = unresolved_factories
            .iter()
            .map(|page| page.total)
            .sum::<usize>();
        let factory_omitted = unresolved_factories
            .iter()
            .map(|page| page.omitted)
            .sum::<usize>();
        if factory_total > 0 {
            value["unresolved_factory_receivers"] = serde_json::json!(factory_rows);
            value["unresolved_factory_total"] = serde_json::json!(factory_total);
            value["unresolved_factory_omitted"] = serde_json::json!(factory_omitted);
            value["unresolved_factory_truncated"] = serde_json::json!(factory_omitted > 0);
            value["callees_incomplete"] = serde_json::json!(true);
            for (index, page) in unresolved_factories
                .iter()
                .enumerate()
                .filter(|(_, page)| page.total > 0)
            {
                value["targets"][index]["callees_incomplete"] = serde_json::json!(true);
                value["targets"][index]["unresolved_factory_total"] = serde_json::json!(page.total);
                value["targets"][index]["unresolved_factory_omitted"] =
                    serde_json::json!(page.omitted);
                value["targets"][index]["unresolved_factory_truncated"] =
                    serde_json::json!(page.omitted > 0);
            }
        }
        let unresolved_json = unresolved_by_target
            .iter()
            .enumerate()
            .flat_map(|(index, page)| {
                page.rows
                    .iter()
                    .map(move |item| unresolved_receiver_json(item, &req.targets[index]))
            })
            .collect::<Vec<_>>();
        let unresolved_incomplete = unresolved_by_target
            .iter()
            .any(|page| page.total > 0 || page.omitted > 0 || page.truncated);
        if unresolved_incomplete {
            if !unresolved_json.is_empty() {
                value["unresolved_receivers"] = serde_json::json!(unresolved_json);
            }
            value["callers_incomplete"] = serde_json::json!(true);
            value["unresolved_omitted"] = serde_json::json!(unresolved_by_target
                .iter()
                .map(|page| page.omitted)
                .sum::<usize>());
            value["unresolved_truncated"] =
                serde_json::json!(unresolved_by_target.iter().any(|page| page.truncated));
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&value)
                .map_err(|e| Error::Invalid(format!("serialize nav JSON: {e}")))?
        );
        return Ok(0);
    }

    if OUTPUT_CAPTURE.with(|capture| capture.borrow().is_some()) {
        NAV_TEXT_WINDOW.with(|window| {
            *window.borrow_mut() = Some(NavTextWindow {
                offset,
                total: combined_total,
                rows: Vec::new(),
            })
        });
    }

    // The multi answer is the single answer, grouped: one bare line naming
    // the queried symbol opens each group (it answers "which question", it is
    // not decoration), then the same rows the single-symbol path prints. An
    // empty group states its empty answer instead of vanishing.
    let mut sources: std::collections::HashMap<String, Option<Vec<String>>> =
        std::collections::HashMap::new();
    let empty_word = match req.kind {
        NavKind::WhoCalls => "no callers",
        NavKind::Callees => {
            "no resolved indexed callees; external, unresolved or filtered calls may still exist"
        }
    };
    for (index, symbol) in req.targets.iter().enumerate() {
        if index > 0 {
            println!();
        }
        println!("{symbol}");
        crate::nav::print_unresolved_factory_receivers(&unresolved_factories[index], symbol);
        let unresolved_page = &unresolved_by_target[index];
        let unresolved_incomplete =
            unresolved_page.total > 0 || unresolved_page.omitted > 0 || unresolved_page.truncated;
        let open = match req.kind {
            NavKind::WhoCalls => {
                crate::nav::open_reads(&store, req.root, &resolved[index], &path_filters)?
            }
            NavKind::Callees => Vec::new(),
        };
        let field = match open.is_empty() {
            true => String::new(),
            false => crate::nav::simple_name(&store, &resolved[index])?,
        };
        if totals[index] == 0 {
            if !unresolved_incomplete && !open.is_empty() {
                println!("no resolved callers");
                crate::open_reads::print(&open, &field);
            } else if !unresolved_incomplete {
                println!("{empty_word}");
                if matches!(req.kind, NavKind::Callees) {
                    println!("inspect source with: greppy read {symbol}");
                }
            } else {
                println!("no resolved callers");
                print_multi_unresolved_receivers(unresolved_page, unresolved_starts[index]);
                crate::open_reads::print(&open, &field);
            }
            continue;
        }
        // A group whose rows all fell behind the cap must not look like an
        // empty answer: count what is missing.
        if !window.iter().any(|row| row.target == index) {
            println!("… {} below the cut", totals[index]);
            if unresolved_incomplete {
                print_multi_unresolved_receivers(unresolved_page, unresolved_starts[index]);
            }
            continue;
        }
        for (position, row) in window
            .iter()
            .enumerate()
            .filter(|(_, row)| row.target == index)
        {
            let row_start = output_capture_position();
            // Same truth as the single-symbol rows: the shared source-aware
            // test detection, not the cheaper node-only heuristic.
            let lines = sources
                .entry(row.node.file_path.clone())
                .or_insert_with(|| nav_file_lines(&root_path, &row.node.file_path));
            let test_suffix = if nav_is_test(lines.as_ref(), &row.node) {
                "  test"
            } else {
                ""
            };
            let name = row
                .display_name
                .clone()
                .unwrap_or_else(|| nav_short_name(&row.node));
            println!(
                "{}:{}  {}{}",
                row.node.file_path, row.line, name, test_suffix
            );
            if req.code {
                if let Some((source, handle)) = node_source_and_handle(&root_path, &row.node) {
                    print_code_span_text(&source);
                    println!("handle: {handle}");
                }
            }
            record_nav_text_row(start + position, row_start);
        }
        if unresolved_incomplete {
            print_multi_unresolved_receivers(unresolved_page, unresolved_starts[index]);
        }
        crate::open_reads::print(&open, &field);
    }
    if !req.all
        && cli_result_offset() == 0
        && end < total
        && NAV_TEXT_WINDOW.with(|window| window.borrow().is_none())
    {
        println!(
            "… {} more — {}",
            total - end,
            nav_continuation_command(&req, end)
        );
    }
    Ok(0)
}

fn nav_rows_for_target(
    store: &greppy_store::Store,
    project: &str,
    ids: &[i64],
    index: usize,
    kind: NavKind,
) -> Result<Vec<NavRow>> {
    let out = match kind {
        NavKind::WhoCalls => {
            // Same evidence as the single-symbol path: every site line, with
            // CALLS winning, and a file anchor kept only for a call or use
            // outside of every definition.
            let mut nodes = std::collections::BTreeMap::new();
            let mut sites: std::collections::HashMap<i64, Vec<u32>> =
                std::collections::HashMap::new();
            let mut call_sites: std::collections::HashMap<i64, Vec<u32>> =
                std::collections::HashMap::new();
            let edges = caller_edges(store, ids)?;
            for edge in &edges {
                if let Some(line) = edge.properties.get("line").and_then(|v| v.as_u64()) {
                    sites.entry(edge.source_id).or_default().push(line as u32);
                    if edge.edge_type == "CALLS" {
                        call_sites
                            .entry(edge.source_id)
                            .or_default()
                            .push(line as u32);
                    }
                }
                if let std::collections::btree_map::Entry::Vacant(slot) =
                    nodes.entry(edge.source_id)
                {
                    if let Some(node) = store.get_node(edge.source_id)? {
                        slot.insert(node);
                    }
                }
            }
            let module_callers = module_callers(store, ids, &edges)?;
            nodes
                .into_iter()
                .filter(|(_, node)| {
                    !is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name)
                        || module_callers.contains(&node.id)
                })
                .map(|(node_id, node)| {
                    let site =
                        sorted_site_lines(call_sites.get(&node_id).or_else(|| sites.get(&node_id)))
                            .first()
                            .copied()
                            .unwrap_or_else(|| node.start_line.max(1) as u32);
                    let module =
                        is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name);
                    NavRow {
                        target: index,
                        node,
                        edge_type: None,
                        hops: None,
                        line: site,
                        display_name: module.then(|| "<module>".to_string()),
                        call_site: true,
                    }
                })
                .collect()
        }
        NavKind::Callees => {
            let mut callees: std::collections::BTreeMap<i64, greppy_store::Node> =
                std::collections::BTreeMap::new();
            for source in callee_source_ids_for_symbols(store, project, ids)? {
                for step in greppy_search::callees_of(store, source)? {
                    if let Some(node) = step.node {
                        callees.entry(step.node_id).or_insert(node);
                    }
                }
            }
            // Same as single-symbol callees: the row is where the callee is
            // defined, and a synthetic file anchor is not a callee.
            callees
                .into_values()
                .filter(|node| {
                    !is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name)
                })
                .map(|node| NavRow {
                    target: index,
                    line: node.start_line.max(1) as u32,
                    node,
                    edge_type: None,
                    hops: None,
                    display_name: None,
                    call_site: false,
                })
                .collect()
        }
    };
    Ok(out)
}

fn nav_row_json(
    row: &NavRow,
    target: &str,
    code: bool,
    root_path: &std::path::Path,
) -> serde_json::Value {
    let node = &row.node;
    let name = row
        .display_name
        .clone()
        .unwrap_or_else(|| display_node_name(node));
    let (start_line, end_line) = if row.call_site {
        crate::nav::nav_file_lines(root_path, &node.file_path)
            .as_ref()
            .map(|lines| crate::nav::nav_statement_span(lines, row.line))
            .map(|(start, end)| (i64::from(start), i64::from(end)))
            .unwrap_or((i64::from(row.line), i64::from(row.line)))
    } else {
        (node.start_line, node.end_line)
    };
    let mut value = serde_json::json!({
        "target": target,
        "qualified_name": &node.qualified_name,
        "name": name,
        "label": &node.label,
        "file": &node.file_path,
        "line": row.line,
        "file_path": &node.file_path,
        "start_line": start_line,
        "end_line": end_line,
    });
    if let Some(edge_type) = &row.edge_type {
        value["edge_type"] = serde_json::json!(edge_type);
    }
    if let Some(hops) = row.hops {
        value["hops"] = serde_json::json!(hops);
    }
    if code {
        if let Some((source, handle)) = node_source_and_handle(root_path, node) {
            value["code"] = serde_json::json!(source);
            value["handle"] = serde_json::json!(handle);
        }
    }
    value
}

/// AGENTS.md, `--all`: "without it long results are cut and the output ends
/// with the exact command that continues them" — so the last line IS a command.
fn nav_continuation_command(req: &NavMultiRequest<'_>, offset: usize) -> String {
    let mut parts = vec!["greppy".to_string(), req.command.to_string()];
    for target in req.targets {
        parts.push(shell_example_arg(target));
    }
    for path in req.paths {
        parts.push("--path".to_string());
        parts.push(shell_example_arg(path));
    }
    if req.code {
        parts.push("--code".to_string());
    }
    if let Some(limit) = cli_result_limit_raw() {
        parts.push("--limit".to_string());
        parts.push(limit.to_string());
    }
    parts.push("--offset".to_string());
    parts.push(offset.to_string());
    parts.join(" ")
}

/// `greppy fan-in` / `greppy fan-out` — project-wide degree rankings over
/// one edge type. These answer hotspot questions in one bounded command:
/// "what is most called/referenced?" and "which symbols call the most?".
fn dispatch_fan_degree(
    command: &str,
    direction: &str,
    edge: &str,
    limit: usize,
    json: bool,
    root: Option<&str>,
) -> Result<i32> {
    let store = open_default_store(root)?;
    let project = project_for(root)?;
    let edge_upper = edge.to_ascii_uppercase();
    let effective_limit = limit.min(greppy_search::MAX_REACH_RESULTS);
    let graph_gate_extra = serde_json::json!({
        "scope": "degree_rank",
        "direction": direction,
        "edge_type": &edge_upper,
        "requested_limit": limit,
        "limit": effective_limit,
    });
    if let Some(code) = graph_stale_gate(
        &store,
        root,
        &project,
        command,
        json,
        graph_gate_extra.clone(),
        "hits",
    )? {
        return Ok(code);
    }
    if let Some(code) = provider_policy_graph_gate(
        &store,
        root,
        &project,
        command,
        json,
        graph_gate_extra,
        "hits",
    )? {
        return Ok(code);
    }

    let (total, hits) = match command {
        "fan-in" => (
            greppy_search::count_fan_in(&store, &project, &edge_upper)?,
            greppy_search::fan_in(&store, &project, &edge_upper, effective_limit)?,
        ),
        "fan-out" => (
            greppy_search::count_fan_out(&store, &project, &edge_upper)?,
            greppy_search::fan_out(&store, &project, &edge_upper, effective_limit)?,
        ),
        other => {
            return Err(Error::Invalid(format!(
                "unknown fan-degree command '{other}'"
            )));
        }
    };

    if json {
        degree_counts_json(
            &store,
            root,
            &project,
            total,
            &hits,
            DegreeJsonMeta {
                command,
                direction,
                edge_type: &edge_upper,
                requested_limit: limit,
                effective_limit,
            },
        )?;
        return Ok(0);
    }

    if hits.is_empty() && total == 0 {
        println!("(no {command} hits)");
        return Ok(0);
    }
    for hit in &hits {
        println!(
            "{} {} {}:{}",
            hit.degree,
            display_row_name(&hit.node),
            hit.node.file_path,
            hit.node.start_line
        );
    }
    print_nav_more_footer(total, hits.len());
    Ok(0)
}

fn parse_graph_location(
    location: Option<&str>,
    file: Option<&str>,
    line: Option<i64>,
) -> Result<(String, i64)> {
    let location = location.map(str::trim).filter(|s| !s.is_empty());
    let file = file.map(str::trim).filter(|s| !s.is_empty());
    match (location, file, line) {
        (Some(loc), None, None) => {
            let Some((file_part, line_part)) = loc.rsplit_once(':') else {
                return Err(Error::Invalid(
                    "graph-locate location must be formatted as <file>:<line>".into(),
                ));
            };
            let parsed_line = line_part.parse::<i64>().map_err(|_| {
                Error::Invalid(format!(
                    "graph-locate line must be a positive integer, got '{line_part}'"
                ))
            })?;
            if file_part.trim().is_empty() || parsed_line <= 0 {
                return Err(Error::Invalid(
                    "graph-locate requires a non-empty file and a positive line".into(),
                ));
            }
            Ok((file_part.trim().to_string(), parsed_line))
        }
        (None, Some(file_part), Some(line_part)) => {
            if line_part <= 0 {
                return Err(Error::Invalid(
                    "graph-locate --line must be a positive integer".into(),
                ));
            }
            Ok((file_part.to_string(), line_part))
        }
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => Err(Error::Invalid(
            "graph-locate accepts either <file>:<line> or --file <FILE> --line <N>, not both"
                .into(),
        )),
        _ => Err(Error::Invalid(
            "graph-locate requires <file>:<line> or --file <FILE> --line <N>".into(),
        )),
    }
}

fn normalize_graph_location_file(file: &str, root: Option<&str>) -> Result<String> {
    let trimmed = file.trim();
    let without_dot = trimmed.strip_prefix("./").unwrap_or(trimmed);
    let path = std::path::Path::new(without_dot);
    if path.is_absolute() {
        let root_path = resolve_root(root)?;
        if let Ok(rel) = path.strip_prefix(&root_path) {
            return Ok(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(without_dot.replace('\\', "/"))
}

fn nearest_preceding_primary_symbol(
    store: &greppy_store::Store,
    project: &str,
    file_path: &str,
    line: i64,
) -> Result<Option<greppy_search::graph::SearchGraphRow>> {
    let rows = greppy_search::symbols_in_file(
        store,
        Some(project),
        file_path,
        greppy_search::MAX_REACH_RESULTS,
    )?;
    Ok(rows
        .into_iter()
        .filter(|row| row.start_line <= line && label_rank(&row.label) == 0)
        .max_by(|a, b| {
            a.start_line
                .cmp(&b.start_line)
                .then_with(|| b.end_line.cmp(&a.end_line))
                .then_with(|| b.qualified_name.cmp(&a.qualified_name))
                .then_with(|| b.id.cmp(&a.id))
        }))
}

/// `greppy graph-locate file:line` — map a grep/search hit location to the
/// innermost indexed graph symbol covering that line. If a language provider
/// only supplied one-line spans, fall back to the nearest preceding primary
/// definition and mark that as `nearest_preceding` in JSON/text output.
fn dispatch_graph_locate(
    location: Option<&str>,
    file: Option<&str>,
    line: Option<i64>,
    json: bool,
    root: Option<&str>,
) -> Result<i32> {
    let (raw_file, line) = parse_graph_location(location, file, line)?;
    let file_path = normalize_graph_location_file(&raw_file, root)?;
    let store = open_default_store(root)?;
    let project = project_for(root)?;
    let graph_gate_extra = serde_json::json!({
        "file_path": &file_path,
        "line": line,
        "location_found": false,
        "match_kind": serde_json::Value::Null,
        "scope": "file_line_innermost_symbol",
    });
    if let Some(code) = graph_stale_gate(
        &store,
        root,
        &project,
        "graph-locate",
        json,
        graph_gate_extra.clone(),
        "hits",
    )? {
        return Ok(code);
    }
    if let Some(code) = provider_policy_graph_gate(
        &store,
        root,
        &project,
        "graph-locate",
        json,
        graph_gate_extra,
        "hits",
    )? {
        return Ok(code);
    }
    let mut match_kind = "enclosing";
    let mut hit = greppy_search::definition_at(&store, Some(&project), &file_path, line)?;
    if hit.is_none() {
        hit = nearest_preceding_primary_symbol(&store, &project, &file_path, line)?;
        if hit.is_some() {
            match_kind = "nearest_preceding";
        }
    }

    if json {
        graph_locate_json(
            &store,
            root,
            &project,
            &file_path,
            line,
            hit.as_ref(),
            hit.as_ref().map(|_| match_kind),
        )?;
        return Ok(if hit.is_some() { 0 } else { 1 });
    }

    match hit {
        Some(row) => {
            println!(
                "{} {} {}:{}-{} match={}",
                row.label,
                display_row_name(&row),
                row.file_path,
                row.start_line,
                row.end_line,
                match_kind
            );
            Ok(0)
        }
        None => {
            println!("(no symbol at {file_path}:{line})");
            Ok(1)
        }
    }
}

#[derive(Debug, Clone)]
struct SearchCodeMatchLine {
    location: String,
    file: String,
    line: i64,
    text: String,
}

#[derive(Debug)]
struct SearchCodeDefinitionEntry {
    qualified_name: String,
    file: String,
    start_line: i64,
    end_line: i64,
    source: String,
    handle: String,
    matches: Vec<SearchCodeMatchLine>,
}

fn parse_search_code_match(hit: &greppy_search::CodeHit) -> Option<SearchCodeMatchLine> {
    let (file, line) = hit.location.rsplit_once(':')?;
    Some(SearchCodeMatchLine {
        location: hit.location.clone(),
        file: file.to_string(),
        line: line.parse().ok()?,
        text: hit.snippet.clone(),
    })
}

#[derive(Debug, Clone)]
struct PlusHit {
    location: String,
    file_path: String,
    line: i64,
    symbol: Option<String>,
    node: Option<greppy_store::Node>,
    score: f64,
    signals: std::collections::BTreeSet<String>,
    snippet: String,
}

struct PlusJsonMeta<'a> {
    status: &'a str,
    project: &'a str,
    query: &'a str,
    freshness: Option<&'a serde_json::Value>,
    provider_complete: bool,
    incomplete_providers: &'a [serde_json::Value],
    limit: usize,
    code: bool,
    explain: bool,
    vectors: bool,
    fetch_limit_per_signal: usize,
    precision_floor: f64,
    vector_status: Option<&'a str>,
    vector_candidate_total: Option<i64>,
    vector_candidate_limit: Option<i64>,
    vector_hits_added: Option<usize>,
}

const PLUS_VECTOR_MIN_SCORE: f32 = 0.35;
const PLUS_VECTOR_MAX_CONFIDENCE: f64 = 0.82;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlusVectorControlIntent {
    Literal,
    Graph,
}

impl PlusVectorControlIntent {
    fn status(self) -> &'static str {
        match self {
            Self::Literal => "skipped_literal_control",
            Self::Graph => "skipped_graph_control",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Literal => {
                "grep: skipped EmbeddingGemma for literal/exact query; using exact signals only"
            }
            Self::Graph => {
                "grep: skipped EmbeddingGemma for graph-control query; using graph/text signals only"
            }
        }
    }
}

impl PlusHit {
    fn add_signal(&mut self, signal: impl Into<String>, confidence: f64) {
        let signal = signal.into();
        if !self.signals.insert(signal) {
            return;
        }
        let c = confidence.clamp(0.0, 1.0);
        // Keep the public score in 0..1 while still rewarding independent
        // evidence. This is a search relevance score, not a probability.
        self.score = 1.0 - ((1.0 - self.score) * (1.0 - c));
    }
}

/// Live `grep -rnI` over the resolved repo root, used as the `search-code`
/// fallback when the content-FTS index is empty. Output mirrors the FTS
/// form (`relpath:line  snippet`) so an agent sees a consistent shape.
fn live_grep_code_hits(
    query: &str,
    root_path: &std::path::Path,
) -> Result<Vec<greppy_search::CodeHit>> {
    live_grep_code_hits_pattern(query, root_path, true)
}

fn live_grep_code_hits_pattern(
    query: &str,
    root_path: &std::path::Path,
    fixed: bool,
) -> Result<Vec<greppy_search::CodeHit>> {
    live_grep_code_hits_pattern_scoped(
        query,
        root_path,
        fixed,
        false,
        &QueryPathFilters::default(),
        None,
    )
}

fn live_grep_code_hits_pattern_scoped(
    query: &str,
    root_path: &std::path::Path,
    fixed: bool,
    ignore_case: bool,
    path_filters: &QueryPathFilters,
    progress: Option<&query_progress::LocalQueryProgress>,
) -> Result<Vec<greppy_search::CodeHit>> {
    let overrides = discover_overrides_from_env()?;
    let prefixes = path_filters.repo_prefixes();
    let entries = greppy_discover::walk_scoped_with_policy_and_overrides(
        root_path,
        &greppy_discover::SkipPolicy::walk_default(),
        &overrides,
        (!path_filters.is_empty()).then_some(prefixes.as_slice()),
    )?;
    let paths = entries
        .into_iter()
        .map(|entry| entry.rel_path)
        .collect::<Vec<_>>();
    if let Some(progress) = progress {
        progress.phase("scanning_files", paths.len(), "files");
    }
    live_grep_search_code_paths_pattern(query, root_path, &paths, fixed, ignore_case, progress)
}

fn source_code_hits_ranked(
    store: &greppy_store::Store,
    project: &str,
    query: &str,
    root_path: &std::path::Path,
    limit: usize,
) -> Result<Vec<greppy_search::RankedCodeHit>> {
    let indexed = greppy_search::search_code_ranked(store, project, query, limit)?;
    if !indexed.is_empty() {
        return Ok(indexed);
    }
    Ok(live_grep_code_hits(query, root_path)?
        .into_iter()
        .take(limit)
        .map(|hit| greppy_search::RankedCodeHit {
            location: hit.location,
            snippet: hit.snippet,
            rank: 0.0,
            relevance: 1.0,
        })
        .collect())
}

fn live_grep_search_code_paths_pattern(
    query: &str,
    root_path: &std::path::Path,
    paths: &[String],
    fixed: bool,
    ignore_case: bool,
    progress: Option<&query_progress::LocalQueryProgress>,
) -> Result<Vec<greppy_search::CodeHit>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }

    let grep_args = match (fixed, ignore_case) {
        (true, false) => ["-HnF", "--", query],
        (true, true) => ["-HnFi", "--", query],
        (false, false) => ["-HnE", "--", query],
        (false, true) => ["-HnEi", "--", query],
    };
    let mut hits = Vec::new();
    let mut completed = 0;
    for chunk in paths.chunks(128) {
        let out = std::process::Command::new("grep")
            .args(grep_args)
            .args(chunk)
            .current_dir(root_path)
            .output();
        let out = match out {
            Ok(out) => out,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && fixed && !ignore_case => {
                return internal_literal_search_code_paths(query, root_path, paths, progress);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::Invalid(
                    "search-code regex mode requires `grep`; retry with --fixed on this host"
                        .into(),
                ));
            }
            Err(error) => {
                return Err(Error::io("spawn grep for search-code source scan", error));
            }
        };
        if !out.status.success() && out.status.code() != Some(1) {
            return Err(Error::Invalid(format!(
                "grep source scan failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let as_text = match (fixed, ignore_case) {
            (true, false) => "-HnaF",
            (true, true) => "-HnaFi",
            (false, false) => "-HnaE",
            (false, true) => "-HnaEi",
        };
        hits.extend(grep_code_hits(root_path, out, [as_text, "--", query]));
        completed += chunk.len();
        if let Some(progress) = progress {
            progress.completed(completed);
        }
    }
    Ok(hits)
}

/// Portable fallback for clean Windows hosts where the product extensions
/// must work even though no system grep is installed. Ordinary grep-compatible
/// invocations still require and byte-forward the real grep process; only the
/// `search-code` extension uses this conservative literal fallback.
fn internal_literal_search_code_paths(
    query: &str,
    root_path: &std::path::Path,
    paths: &[String],
    progress: Option<&query_progress::LocalQueryProgress>,
) -> Result<Vec<greppy_search::CodeHit>> {
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let mut hits = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        if let Some(progress) = progress {
            progress.completed(index);
        }
        let absolute = root_path.join(path);
        let bytes = match std::fs::read(&absolute) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(Error::io(format!("read source file {path}"), error)),
        };
        let Ok(text) = source_text::decode_text(bytes) else {
            continue;
        };
        for (index, line) in text.lines().enumerate() {
            if line.contains(query) {
                hits.push(greppy_search::CodeHit {
                    location: format!("{path}:{}", index + 1),
                    snippet: line.to_string(),
                    rank: 0.0,
                });
            }
        }
    }
    if let Some(progress) = progress {
        progress.completed(paths.len());
    }
    Ok(hits)
}

/// The hits in what `grep` said. It stops at the first byte of a file that is
/// not UTF-8 and only says that something matches; such a file is searched
/// again as text unless it is a binary.
fn grep_code_hits(
    root_path: &std::path::Path,
    said: std::process::Output,
    as_text: [&str; 3],
) -> Vec<greppy_search::CodeHit> {
    // Which of the two it says that on depends on the version.
    let found = source_text::decode(said.stdout);
    let notes = source_text::decode(said.stderr);
    let mut again = Vec::new();
    let mut hits = Vec::new();
    for line in found.lines().chain(notes.lines()) {
        let named = line
            .strip_prefix("grep: ")
            .and_then(|rest| rest.strip_suffix(": binary file matches"))
            .or_else(|| {
                let rest = line.strip_prefix("Binary file ")?;
                rest.strip_suffix(" matches")
            });
        match named {
            Some(path) if source_text::read(&root_path.join(path)).is_ok() => again.push(path),
            Some(_) => {}
            None => hits.extend(parse_grep_code_hit(line)),
        }
    }
    if again.is_empty() {
        return hits;
    }
    let is_again = |hit: &greppy_search::CodeHit| {
        let file = hit.location.rsplit_once(':').map(|(file, _)| file);
        file.is_some_and(|file| again.contains(&file))
    };
    hits.retain(|hit| !is_again(hit));
    // In the C locale every byte is a character.
    let output = std::process::Command::new("grep")
        .args(as_text)
        .args(&again)
        .env("LC_ALL", "C")
        .current_dir(root_path)
        .output();
    if let Ok(output) = output {
        let text = source_text::decode(output.stdout);
        hits.extend(text.lines().filter_map(parse_grep_code_hit));
    }
    hits
}

fn parse_grep_code_hit(line: &str) -> Option<greppy_search::CodeHit> {
    let cleaned = line.strip_prefix("./").unwrap_or(line);
    cleaned
        .split_once(':')
        .and_then(|(file, rest)| {
            rest.split_once(':')
                .map(|(line_no, content)| (file, line_no, content))
        })
        .map(|(file, line_no, content)| greppy_search::CodeHit {
            location: format!("{file}:{line_no}"),
            snippet: content.to_string(),
            rank: 0.0,
        })
}

const SEMANTIC_VECTOR_DISPLAY_LIMIT: usize = 3;
const SEMANTIC_VECTOR_RESULT_LIMIT: usize = 6;
const SEMANTIC_VECTOR_CANDIDATE_LIMIT: usize = 24;
const SEMANTIC_JSON_SCHEMA_VERSION: &str = "greppy.semantic-search.v1";
const SEMANTIC_PURPOSE_SPAN_CAP_LINES: usize = 40;
const SEMANTIC_PURPOSE_SPAN_MAX_BYTES: usize = 2 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct SemanticVectorPurpose {
    embedding_id: i64,
    file_path: String,
    start_line: i64,
    end_line: i64,
    display_loc: String,
    signature: String,
    bullets: Vec<String>,
}

fn dedupe_semantic_vector_hits(
    hits: Vec<greppy_store::VectorSearchHit>,
    limit: usize,
) -> Vec<greppy_store::VectorSearchHit> {
    let mut seen = std::collections::HashSet::new();
    hits.into_iter()
        .filter(|hit| {
            let key = hit
                .embedding
                .node_id
                .map(|id| format!("node:{id}"))
                .unwrap_or_else(|| {
                    format!(
                        "span:{}:{}:{}",
                        hit.embedding.file_path, hit.embedding.start_line, hit.embedding.end_line
                    )
                });
            seen.insert(key)
        })
        .take(limit)
        .collect()
}

fn cap_semantic_purpose_span(code: &str) -> String {
    let mut out = code
        .lines()
        .take(SEMANTIC_PURPOSE_SPAN_CAP_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    if code.ends_with('\n') && !out.ends_with('\n') {
        out.push('\n');
    }
    truncate_utf8_bytes(&out, SEMANTIC_PURPOSE_SPAN_MAX_BYTES)
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut cut = max_bytes.saturating_sub(3);
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = s[..cut].to_string();
    out.push_str("...");
    out
}

fn vector_purpose_for_hit<'a>(
    purposes: Option<&'a [SemanticVectorPurpose]>,
    hit: &greppy_store::VectorSearchHit,
) -> Option<&'a SemanticVectorPurpose> {
    purposes?
        .iter()
        .find(|purpose| purpose.embedding_id == hit.embedding.id)
}

fn current_graph_generation(store: &greppy_store::Store, root: Option<&str>) -> Result<u64> {
    let root_path = resolve_root(root)?;
    let root_key = root_path.to_string_lossy().into_owned();
    let state = store.get_workspace_state(&root_key)?.ok_or_else(|| {
        Error::Invalid(format!(
            "no workspace_state for {}; run `greppy index {}` first",
            root_path.display(),
            root.unwrap_or(".")
        ))
    })?;
    Ok(state.graph_generation)
}

/// A definition resolved by `greppy context`, carried with the metadata
/// needed to read and print its source span.
struct ContextDef {
    qualified_name: String,
    file_path: String,
    start_line: i64,
    end_line: i64,
    /// Graph node id when known (vector/exact hits carry it), so the top hit
    /// can be expanded into a graph-linked structural digest. `None` for
    /// span-only rows that resolve to no node.
    node_id: Option<i64>,
}

struct SpanRead {
    text: String,
    end_line: i64,
    total_lines: usize,
    shown_lines: usize,
    omitted_lines: usize,
    truncated: bool,
}

/// A definition resolved by the `context` vector fallback, carrying the node
/// id (so the caller can dedup against the lexical union) and the span
/// metadata needed to print its source.
struct ContextVectorDef {
    node_id: Option<i64>,
    qualified_name: String,
    file_path: String,
    start_line: i64,
    end_line: i64,
}

/// How many vector-fallback hits the LEAN semantic-locator path emits. A
/// conceptual "which function does X" question wants the LOCATION + signature
/// of the single most-relevant routine, not K full function bodies. Three is
/// enough to cover the target plus a sibling or two when the Q4 model ranks it
/// borderline, while staying an order of magnitude leaner than the old k=6
/// full-body union (~5-6 KB -> a few hundred bytes).
const CONTEXT_VECTOR_LEAN_TOP_N: usize = 3;

/// For a *conceptual* natural-language query ("how does X validate Y"), the
/// answer is not just a location — the agent needs the body to explain the
/// mechanism. Emitting only signature lines forces a follow-up read or, worse,
/// a rephrase-and-re-search spiral (the dominant SWE-QA cost-loss pattern:
/// context→search-code→search-symbols with 3-5 reworded queries, never
/// converging). So the SINGLE top hit of a conceptual query also carries a
/// bounded body excerpt — enough to answer in one call — while #2/#3 stay lean
/// locators. Short/locate queries (< [`CONTEXT_CONCEPTUAL_MIN_WORDS`] words) and
/// near-tie low-confidence results keep the lean sig-only form, so the "where is
/// X" wins and the r042 verify-spiral guard are preserved.
const CONTEXT_TOP1_BODY_LINES: usize = 24;

/// A query with at least this many words is treated as a conceptual "how/why"
/// question (wants the mechanism), not a short "where is X" locate query.
const CONTEXT_CONCEPTUAL_MIN_WORDS: usize = 3;

/// How many of the top hit's callees the structural digest lists. Enough to
/// convey the mechanism (what the function is built from) without re-inflating
/// into a full dump.
const CONTEXT_DIGEST_MAX_CALLEES: usize = 8;

/// Canonicalize when the path exists; otherwise make it absolute
/// lexically; a path we cannot even absolutize is returned as-is (the
/// caller will fail with a clearer error when it tries to use it).
fn absolutize_path(p: &std::path::Path) -> std::path::PathBuf {
    p.canonicalize()
        .or_else(|_| std::path::absolute(p))
        .unwrap_or_else(|_| p.to_path_buf())
}

/// Canonicalize the deepest existing ancestor while retaining a missing
/// lexical suffix. This keeps deleted-file filters comparable with a
/// canonical repository root without requiring the filtered path to exist.
fn canonicalize_with_missing_suffix(p: &std::path::Path) -> std::path::PathBuf {
    let absolute = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut ancestor = absolute.as_path();
    let mut suffix = Vec::new();
    loop {
        if let Ok(mut canonical) = ancestor.canonicalize() {
            for component in suffix.iter().rev() {
                canonical.push(component);
            }
            return canonical;
        }
        let Some(name) = ancestor.file_name() else {
            return absolute;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = ancestor.parent() else {
            return absolute;
        };
        ancestor = parent;
    }
}

/// Walk up from `start` looking for a repository marker. Returns the
/// first ancestor (including `start`) that contains a marker, or `start`
/// itself when none is found. Pure path logic so it is unit-testable
/// without touching the process cwd.
fn find_repo_root(start: &std::path::Path) -> std::path::PathBuf {
    workspace_locator::resolve_workspace_root(start)
}

/// Compute the project identity string for the effective root
/// (`--root` if given, else the detected repo root). Centralised so
/// every command uses the same definition (RV-011).
/// What a published edit reaches, appended to its receipt: for the symbols at the changed lines,
/// the definitions that reference them within three hops and the tests among those. It replaces
/// the `impact` call (and the model turn) an agent would otherwise spend to learn which tests to
/// run. Best effort: without an index or a resolvable symbol the receipt simply has no such line.
/// Opt-in (`GREPPY_EDIT_IMPACT=1`): on caddy (10 runs per arm) it did not pay for its tokens.
pub(crate) fn edit_impact_lines(
    files: &[String],
    span: Option<(usize, usize)>,
    root_path: &std::path::Path,
) -> Vec<String> {
    const MAX_HOPS: usize = 3;
    const MAX_TESTS_SHOWN: usize = 6;
    let ([file], Some((first, last))) = (files, span) else {
        return Vec::new();
    };
    if std::env::var_os("GREPPY_EDIT_IMPACT").is_none_or(|value| value != "1") {
        return Vec::new();
    }
    let root = root_path.to_str();
    let (Ok(store), Ok(project)) = (open_default_store(root), project_for(root)) else {
        return Vec::new();
    };
    let mut symbols: Vec<greppy_search::graph::SearchGraphRow> = Vec::new();
    for line in [first, first + (last.saturating_sub(first)) / 2, last] {
        if let Ok(Some(row)) =
            greppy_search::definition_at(&store, Some(&project), file, line as i64)
        {
            if !symbols.iter().any(|kept| kept.id == row.id) {
                symbols.push(row);
            }
        }
    }
    let mut out = Vec::new();
    for row in symbols.iter().take(3) {
        let Ok(reached) = greppy_search::impact_radius_any_edge_type(
            &store,
            row.id,
            greppy_search::ReachDirection::Incoming,
            greppy_search::REFERENCE_EDGE_TYPES,
            MAX_HOPS,
            512,
        ) else {
            continue;
        };
        let mut dependents = 0usize;
        let mut tests: Vec<String> = Vec::new();
        for step in reached.iter().filter(|step| step.node.id != row.id) {
            match store.get_node(step.node.id) {
                Ok(Some(node)) if is_test_node(&node) => tests.push(
                    match is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name) {
                        true => node.file_path,
                        false => node.name,
                    },
                ),
                _ => dependents += 1,
            }
        }
        tests.sort();
        tests.dedup();
        let tests_part = if tests.is_empty() {
            "no test reaches it".to_string()
        } else {
            let shown = tests
                .iter()
                .take(MAX_TESTS_SHOWN)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            match tests.len().saturating_sub(MAX_TESTS_SHOWN) {
                0 => format!("tests: {shown}"),
                more => format!("tests: {shown} (+{more})"),
            }
        };
        out.push(format!(
            "affects {}: {dependents} dependents within {MAX_HOPS} hops; {tests_part}",
            row.qualified_name
        ));
    }
    out
}

fn project_for(root: Option<&str>) -> Result<String> {
    let p = resolve_root(root)?;
    Ok(workspace_locator::project_identity(&p))
}

#[derive(Debug, Clone)]
struct QueryPathFilter {
    shown: String,
    repo_prefix: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct QueryPathFilters {
    filters: Vec<QueryPathFilter>,
}

impl QueryPathFilters {
    fn from_args(root_path: &std::path::Path, paths: &[String]) -> Self {
        Self {
            filters: paths
                .iter()
                .filter(|path| !path.trim().is_empty())
                .map(|path| QueryPathFilter {
                    shown: path.clone(),
                    repo_prefix: normalize_query_filter_path(root_path, path),
                })
                .collect(),
        }
    }

    fn is_empty(&self) -> bool {
        self.filters.is_empty()
    }

    fn matches(&self, file_path: &str) -> bool {
        self.filters.is_empty()
            || self.filters.iter().any(|filter| {
                let Some(prefix) = filter.repo_prefix.as_deref() else {
                    return false;
                };
                prefix.is_empty()
                    || file_path == prefix
                    || file_path
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
    }

    fn shown(&self) -> String {
        self.filters
            .iter()
            .map(|filter| filter.shown.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn json_value(&self) -> serde_json::Value {
        serde_json::json!(self
            .filters
            .iter()
            .map(|filter| filter.shown.as_str())
            .collect::<Vec<_>>())
    }

    fn repo_prefixes(&self) -> Vec<String> {
        self.filters
            .iter()
            .filter_map(|filter| filter.repo_prefix.clone())
            .collect()
    }
}

fn normalize_query_filter_path(root_path: &std::path::Path, raw: &str) -> Option<String> {
    // Normalize both sides through their deepest existing ancestor so platform
    // aliases (for example macOS /var -> /private/var), Windows path
    // normalization, and deleted-file suffixes remain comparable.
    let normalized_root = canonicalize_with_missing_suffix(root_path);
    let supplied = std::path::Path::new(raw);
    let candidate = if supplied.is_absolute() {
        supplied.to_path_buf()
    } else {
        // A caller in another checkout must not shadow a relative filter in
        // the selected repository merely because its own path exists.
        let cwd = std::env::current_dir()
            .ok()
            .filter(|cwd| canonicalize_with_missing_suffix(cwd).starts_with(&normalized_root));
        let cwd_candidate = cwd.as_ref().map(|cwd| cwd.join(supplied));
        if let Some(path) = cwd_candidate.as_ref().filter(|path| path.exists()) {
            path.to_path_buf()
        } else if root_path.join(supplied).exists() {
            root_path.join(supplied)
        } else if let Some(cwd) = cwd {
            cwd.join(supplied)
        } else {
            root_path.join(supplied)
        }
    };
    let candidate = canonicalize_with_missing_suffix(&candidate);
    let relative = candidate.strip_prefix(&normalized_root).ok()?;
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            std::path::Component::ParentDir => {
                parts.pop();
            }
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

fn shell_example_arg(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/_-.+:".contains(&byte))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn validate_query_root_usage(root: Option<&str>, command: &str, subject: &str) -> Result<()> {
    let Some(raw_root) = root else {
        return Ok(());
    };
    let supplied = absolutize_path(std::path::Path::new(raw_root));
    let repo_root = workspace_locator::resolve_workspace_root(&supplied);
    if supplied == repo_root
        || workspace_locator::store_path(&supplied).exists()
        || !workspace_locator::store_path(&repo_root).exists()
    {
        return Ok(());
    }
    Err(Error::Invalid(format!(
        "--root selects the indexed repository root, not a file or subtree filter.\nretry: greppy {command} {} {} --root {}",
        shell_example_arg(subject),
        shell_example_arg(raw_root),
        shell_example_arg(&repo_root.to_string_lossy()),
    )))
}

fn prepare_query_path_filters(
    root: Option<&str>,
    command: &str,
    subject: &str,
    paths: &[String],
) -> Result<QueryPathFilters> {
    validate_query_root_usage(root, command, subject)?;
    validate_search_path_scope(root, paths)?;
    Ok(QueryPathFilters::from_args(&resolve_root(root)?, paths))
}

/// The browser of a one-file installation: packed into greppy, unpacked beside
/// the models at its first use.
mod embedded_web_runtime {
    use std::io::Read;
    use std::path::{Path, PathBuf};

    pub const NAME: &str = "web-runtime";

    struct Packed {
        gzip: &'static [u8],
        sha256: &'static str,
        length: usize,
    }

    include!(concat!(env!("OUT_DIR"), "/web_runtime.rs"));

    /// `None` when this build carries no browser.
    pub fn path() -> Option<std::io::Result<PathBuf>> {
        PACKED.as_ref().map(unpack)
    }

    fn unpack(packed: &Packed) -> std::io::Result<PathBuf> {
        let model_root = Path::new(NAME);
        let ready = greppy_core::cache::ensure_model_entry(NAME, packed.sha256)?.join(NAME);
        let marker = ready.with_extension("sha256");
        if super::embedded_asset_marker_matches(&ready, &marker, packed.sha256, packed.length) {
            return Ok(ready);
        }
        let mut bytes = Vec::with_capacity(packed.length);
        flate2::read::GzDecoder::new(packed.gzip).read_to_end(&mut bytes)?;
        super::extract_embedded_asset(model_root, packed.sha256, NAME, &bytes)
            .map(PathBuf::from)
            .ok_or_else(|| {
                std::io::Error::other(format!(
                    "could not unpack the browser to {} ({} MB); is the disk full or read-only?",
                    ready.display(),
                    packed.length / 1_000_000
                ))
            })
    }

    #[cfg(all(test, unix))]
    #[test]
    fn the_browser_is_unpacked_once_and_can_be_started() {
        use std::io::Write;
        let program = format!("#!/bin/sh\necho started-{}\n", std::process::id());
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(program.as_bytes()).unwrap();
        let packed = Packed {
            gzip: gzip.finish().unwrap().leak(),
            sha256: super::embedded_asset_sha256(program.as_bytes()).leak(),
            length: program.len(),
        };
        let path = unpack(&packed).unwrap();
        let output = std::process::Command::new(&path).output().unwrap();
        assert!(output.stdout.starts_with(b"started-"));

        let written = path.metadata().unwrap().modified().unwrap();
        assert_eq!(unpack(&packed).unwrap(), path);
        assert_eq!(path.metadata().unwrap().modified().unwrap(), written);

        // A damaged copy is replaced, not started.
        std::fs::write(&path, "x".repeat(program.len())).unwrap();
        assert_eq!(
            std::fs::read(unpack(&packed).unwrap()).unwrap(),
            program.as_bytes()
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}

static EMBEDDED_ASSET_TMP_COUNTER: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn extract_embedded_asset(
    model_root: &std::path::Path,
    expected_sha: &str,
    name: &str,
    bytes: &[u8],
) -> Option<String> {
    let model = model_root.file_name()?.to_str()?.to_owned();
    let root = greppy_core::cache::ensure_model_entry(&model, expected_sha).ok()?;
    let dest = root.join(name);
    let marker = root.join(format!("{name}.sha256"));
    if embedded_asset_marker_matches(&dest, &marker, expected_sha, bytes.len()) {
        greppy_core::cache::touch_last_used_dir(&root);
        return Some(dest.to_string_lossy().into_owned());
    }

    let _lease = greppy_core::cache::acquire_model_lifecycle(
        expected_sha,
        greppy_core::cache::LockMode::Exclusive,
        false,
    )
    .ok()??;
    let root = greppy_core::cache::ensure_model_entry(&model, expected_sha).ok()?;
    let dest = root.join(name);
    let marker = root.join(format!("{name}.sha256"));
    if embedded_asset_marker_matches(&dest, &marker, expected_sha, bytes.len()) {
        greppy_core::cache::touch_last_used_dir(&root);
        return Some(dest.to_string_lossy().into_owned());
    }

    let nonce = EMBEDDED_ASSET_TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = root.join(format!("{name}.tmp.{}.{}", std::process::id(), nonce));
    let marker_tmp = root.join(format!(
        "{name}.sha256.tmp.{}.{}",
        std::process::id(),
        nonce
    ));

    // Upgrade legacy markers without rewriting a valid multi-hundred-MiB
    // model. A changed metadata fingerprint always re-enters this digest path.
    let result = if embedded_asset_digest_matches(&dest, expected_sha, bytes.len()) {
        write_embedded_asset_marker(&dest, &marker_tmp, &marker, expected_sha, bytes.len())
    } else {
        write_verified_embedded_asset(&tmp, &dest, &marker_tmp, &marker, expected_sha, bytes)
    };
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&marker_tmp);
    }

    if embedded_asset_marker_matches(&dest, &marker, expected_sha, bytes.len()) {
        greppy_core::cache::touch_last_used_dir(&root);
        Some(dest.to_string_lossy().into_owned())
    } else {
        None
    }
}

fn embedded_asset_marker_matches(
    dest: &std::path::Path,
    marker: &std::path::Path,
    expected_sha: &str,
    expected_len: usize,
) -> bool {
    let Ok(metadata_fingerprint) = embedded_asset_metadata_fingerprint(dest, expected_len) else {
        return false;
    };
    let Ok(marker_metadata) = std::fs::symlink_metadata(marker) else {
        return false;
    };
    if !marker_metadata.file_type().is_file() {
        return false;
    }
    let Ok(raw) = std::fs::read(marker) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        return false;
    };
    value.get("version").and_then(serde_json::Value::as_u64) == Some(1)
        && value.get("sha256").and_then(serde_json::Value::as_str) == Some(expected_sha)
        && value.get("length").and_then(serde_json::Value::as_u64)
            == u64::try_from(expected_len).ok()
        && value
            .get("metadata_fingerprint")
            .and_then(serde_json::Value::as_str)
            == Some(metadata_fingerprint.as_str())
}

fn embedded_asset_metadata_fingerprint(
    path: &std::path::Path,
    expected_len: usize,
) -> std::io::Result<String> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("embedded asset {} is not a regular file", path.display()),
        ));
    }
    let expected_len = u64::try_from(expected_len).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "embedded asset length does not fit u64",
        )
    })?;
    if metadata.len() != expected_len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "embedded asset {} has length {}, expected {expected_len}",
                path.display(),
                metadata.len()
            ),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "embedded asset {} is not private to its owner",
                    path.display()
                ),
            ));
        }
        Ok(format!(
            "unix:{}:{}:{}:{}:{}",
            metadata.dev(),
            metadata.ino(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime_nsec()
        ))
    }
    #[cfg(not(unix))]
    {
        let modified = metadata
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(std::io::Error::other)?
            .as_nanos();
        Ok(format!("portable:{modified}:{}", metadata.len()))
    }
}

fn embedded_asset_digest_matches(
    path: &std::path::Path,
    expected_sha: &str,
    expected_len: usize,
) -> bool {
    if make_embedded_asset_private(path).is_err()
        || embedded_asset_metadata_fingerprint(path, expected_len).is_err()
    {
        return false;
    }
    embedded_asset_sha256_file(path).is_ok_and(|digest| digest == expected_sha)
}

fn embedded_asset_sha256_file(path: &std::path::Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn make_embedded_asset_private(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let name = path.file_name().and_then(|name| name.to_str());
        if name.is_some_and(|name| name.starts_with(embedded_web_runtime::NAME)) {
            return std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
        }
    }
    greppy_core::cache::secure_private_file(path)
}

fn write_verified_embedded_asset(
    tmp: &std::path::Path,
    dest: &std::path::Path,
    marker_tmp: &std::path::Path,
    marker: &std::path::Path,
    expected_sha: &str,
    bytes: &[u8],
) -> std::io::Result<()> {
    use std::io::Write;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let _ = std::fs::remove_file(tmp);
    let mut file = options.open(tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    if !embedded_asset_digest_matches(tmp, expected_sha, bytes.len()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "embedded asset {} failed SHA-256 verification",
                tmp.display()
            ),
        ));
    }

    // Invalidate trust before replacing the payload. Other processes either
    // see the old verified pair or wait for the exclusive lifecycle lease.
    let _ = std::fs::remove_file(marker);
    let _ = std::fs::remove_file(dest);
    std::fs::rename(tmp, dest)?;
    make_embedded_asset_private(dest)?;
    write_embedded_asset_marker(dest, marker_tmp, marker, expected_sha, bytes.len())
}

fn write_embedded_asset_marker(
    dest: &std::path::Path,
    marker_tmp: &std::path::Path,
    marker: &std::path::Path,
    expected_sha: &str,
    expected_len: usize,
) -> std::io::Result<()> {
    use std::io::Write;

    make_embedded_asset_private(dest)?;
    let metadata_fingerprint = embedded_asset_metadata_fingerprint(dest, expected_len)?;
    let length = u64::try_from(expected_len).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "embedded asset length does not fit u64",
        )
    })?;
    let payload = serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "sha256": expected_sha,
        "length": length,
        "metadata_fingerprint": metadata_fingerprint,
    }))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let _ = std::fs::remove_file(marker_tmp);
    let mut file = options.open(marker_tmp)?;
    file.write_all(&payload)?;
    file.sync_all()?;
    drop(file);
    let _ = std::fs::remove_file(marker);
    std::fs::rename(marker_tmp, marker)?;
    make_embedded_asset_private(marker)
}

#[cfg(test)]
fn embedded_asset_sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

/// Debug/test profile only: copy digest-verified files from the compile-time
/// repo path. This is not a production one-binary or signed-release cold-start
/// claim. Release builds still `include_bytes!` the same pinned assets.
#[cfg(debug_assertions)]
fn extract_repo_model_asset(
    model_root: &std::path::Path,
    expected_sha: &str,
    name: &str,
    src: &str,
) -> Option<String> {
    let src = std::path::Path::new(src);
    let digest = embedded_asset_sha256_file(src).ok()?;
    if digest != expected_sha {
        return None;
    }
    let bytes = std::fs::read(src).ok()?;
    extract_embedded_asset(model_root, expected_sha, name, &bytes)
}

#[cfg(all(test, debug_assertions))]
mod debug_repo_model_asset_guards {
    #[test]
    fn extract_repo_model_asset_rejects_digest_mismatch() {
        let dir = std::env::temp_dir().join(format!(
            "greppy-debug-asset-mismatch-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("bogus.bin");
        std::fs::write(&src, b"not a model").unwrap();
        assert!(super::extract_repo_model_asset(
            std::path::Path::new("debug-asset-mismatch"),
            "0000000000000000000000000000000000000000000000000000000000000000",
            "asset.bin",
            src.to_str().unwrap(),
        )
        .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compile_time_repo_assets_match_pinned_digests() {
        for (path, sha) in [
            (
                env!("GREPPY_EMBEDDED_GGUF_PATH"),
                env!("GREPPY_EMBEDDED_GGUF_SHA"),
            ),
            (
                env!("GREPPY_EMBEDDED_TOK_PATH"),
                env!("GREPPY_EMBEDDED_TOK_SHA"),
            ),
            (
                env!("GREPPY_EMBEDDED_QWEN35_GGUF_PATH"),
                env!("GREPPY_EMBEDDED_QWEN35_GGUF_SHA"),
            ),
            (
                env!("GREPPY_EMBEDDED_QWEN35_TOK_PATH"),
                env!("GREPPY_EMBEDDED_QWEN35_TOK_SHA"),
            ),
        ] {
            let path = std::path::Path::new(path);
            assert!(path.is_file(), "{}", path.display());
            assert_eq!(
                super::embedded_asset_sha256_file(path).unwrap(),
                sha,
                "{}",
                path.display()
            );
        }
    }
}

#[cfg(all(test, not(debug_assertions)))]
mod release_embedded_model_guards {
    #[test]
    fn release_include_bytes_match_pinned_digests() {
        static GGUF: &[u8] = include_bytes!(env!("GREPPY_EMBEDDED_GGUF_PATH"));
        static TOK: &[u8] = include_bytes!(env!("GREPPY_EMBEDDED_TOK_PATH"));
        static QWEN: &[u8] = include_bytes!(env!("GREPPY_EMBEDDED_QWEN35_GGUF_PATH"));
        static QWEN_TOK: &[u8] = include_bytes!(env!("GREPPY_EMBEDDED_QWEN35_TOK_PATH"));
        assert_eq!(
            super::embedded_asset_sha256(GGUF),
            env!("GREPPY_EMBEDDED_GGUF_SHA")
        );
        assert_eq!(
            super::embedded_asset_sha256(TOK),
            env!("GREPPY_EMBEDDED_TOK_SHA")
        );
        assert_eq!(
            super::embedded_asset_sha256(QWEN),
            env!("GREPPY_EMBEDDED_QWEN35_GGUF_SHA")
        );
        assert_eq!(
            super::embedded_asset_sha256(QWEN_TOK),
            env!("GREPPY_EMBEDDED_QWEN35_TOK_SHA")
        );
        assert!(
            GGUF.len() > 1024 * 1024 && QWEN.len() > 1024 * 1024,
            "release must bake the product models, not CI sentinels"
        );
    }
}

/// Built-in EmbeddingGemma: the Q4_K GGUF and
/// tokenizer are baked into the binary at build time and extracted once
/// to `<data>/greppy/models/embeddinggemma-300m-q4k/<sha>/` (mmap needs a real
/// file). The
/// extraction is atomic (tmp + rename). A cache entry is hashed before it is
/// first trusted and whenever its metadata identity changes; a private marker
/// makes the unchanged fast path constant-time without accepting stale or torn
/// payloads.
mod embeddinggemma_assets {
    const GGUF_SHA: &str = env!("GREPPY_EMBEDDED_GGUF_SHA");
    const TOK_SHA: &str = env!("GREPPY_EMBEDDED_TOK_SHA");
    const GGUF_NAME: &str = "embeddinggemma-300M-Q4_K.gguf";
    const TOK_NAME: &str = "tokenizer.json";

    /// Return the eventual model paths without creating or verifying assets.
    pub fn identity_paths() -> (String, String) {
        let root = greppy_core::cache::models_root().join("embeddinggemma-300m-q4k");
        (
            root.join(GGUF_SHA)
                .join(GGUF_NAME)
                .to_string_lossy()
                .into_owned(),
            root.join(TOK_SHA)
                .join(TOK_NAME)
                .to_string_lossy()
                .into_owned(),
        )
    }

    pub fn paths() -> Option<(String, String)> {
        let root = greppy_core::cache::models_root().join("embeddinggemma-300m-q4k");
        #[cfg(not(debug_assertions))]
        {
            static GGUF: &[u8] = include_bytes!(env!("GREPPY_EMBEDDED_GGUF_PATH"));
            static TOK: &[u8] = include_bytes!(env!("GREPPY_EMBEDDED_TOK_PATH"));
            let gguf = extract(&root, GGUF_SHA, GGUF_NAME, GGUF)?;
            let tok = extract(&root, TOK_SHA, TOK_NAME, TOK)?;
            Some((gguf, tok))
        }
        #[cfg(debug_assertions)]
        {
            let gguf = super::extract_repo_model_asset(
                &root,
                GGUF_SHA,
                GGUF_NAME,
                env!("GREPPY_EMBEDDED_GGUF_PATH"),
            )?;
            let tok = super::extract_repo_model_asset(
                &root,
                TOK_SHA,
                TOK_NAME,
                env!("GREPPY_EMBEDDED_TOK_PATH"),
            )?;
            Some((gguf, tok))
        }
    }

    #[cfg(not(debug_assertions))]
    fn extract(
        root: &std::path::Path,
        expected_sha: &str,
        name: &str,
        bytes: &[u8],
    ) -> Option<String> {
        super::extract_embedded_asset(root, expected_sha, name, bytes)
    }

    #[cfg(test)]
    mod tests {
        fn extract(
            root: &std::path::Path,
            expected_sha: &str,
            name: &str,
            bytes: &[u8],
        ) -> Option<String> {
            crate::extract_embedded_asset(root, expected_sha, name, bytes)
        }

        #[test]
        fn cached_asset_resolves_while_model_has_shared_lease() {
            const MODEL: &str = "embeddinggemma-asset-lock-test";
            const NAME: &str = "asset.bin";
            const BYTES: &[u8] = b"cached embedding asset";

            let sha = crate::embedded_asset_sha256(BYTES);
            let root = std::path::Path::new(MODEL);
            assert!(extract(root, &sha, NAME, BYTES).is_some());
            let lease = greppy_core::cache::acquire_model_lifecycle(
                &sha,
                greppy_core::cache::LockMode::Shared,
                false,
            )
            .expect("shared model lease")
            .expect("model lease available");
            let (tx, rx) = std::sync::mpsc::channel();
            let waiter_sha = sha.clone();
            let waiter = std::thread::spawn(move || {
                let result = extract(std::path::Path::new(MODEL), &waiter_sha, NAME, BYTES);
                let _ = tx.send(result.clone());
                result
            });
            let resolved = rx
                .recv_timeout(std::time::Duration::from_secs(1))
                .expect("cached asset lookup must not wait for an exclusive lease");
            drop(lease);
            assert!(resolved.is_some());
            assert!(waiter.join().expect("asset lookup thread").is_some());
            let _ = std::fs::remove_dir_all(greppy_core::cache::models_root().join(MODEL));
        }

        #[test]
        fn same_length_cached_asset_tampering_is_repaired() {
            const MODEL: &str = "embeddinggemma-asset-tamper-test";
            const NAME: &str = "asset.bin";
            const BYTES: &[u8] = b"verified model bytes";

            let sha = crate::embedded_asset_sha256(BYTES);
            let root = std::path::Path::new(MODEL);
            let path = extract(root, &sha, NAME, BYTES).expect("extract verified asset");
            std::fs::remove_file(&path).expect("remove verified payload");
            std::fs::write(&path, b"tampered model bytes").expect("write same-length tamper");
            assert_eq!(
                std::fs::metadata(&path).unwrap().len(),
                u64::try_from(BYTES.len()).unwrap()
            );

            let repaired = extract(root, &sha, NAME, BYTES).expect("repair tampered asset");
            assert_eq!(std::fs::read(repaired).unwrap(), BYTES);
            let _ = std::fs::remove_dir_all(greppy_core::cache::models_root().join(MODEL));
        }
    }
}

mod qwen35_assets {
    pub const GGUF_BYTES: u64 = include!(concat!(env!("OUT_DIR"), "/qwen35_gguf_size.rs"));
    const GGUF_SHA: &str = env!("GREPPY_EMBEDDED_QWEN35_GGUF_SHA");
    const TOK_SHA: &str = env!("GREPPY_EMBEDDED_QWEN35_TOK_SHA");

    /// Resolve shared-daemon identity without creating or verifying local assets.
    pub fn identity_paths() -> (String, String) {
        identity_paths_in(&greppy_core::cache::models_root().join("qwen35-0.8b-mtp-q4km"))
    }

    fn identity_paths_in(root: &std::path::Path) -> (String, String) {
        (
            root.join(GGUF_SHA)
                .join("Qwen3.5-0.8B-MTP-Q4_K_M.gguf")
                .to_string_lossy()
                .into_owned(),
            root.join(TOK_SHA)
                .join("tokenizer.json")
                .to_string_lossy()
                .into_owned(),
        )
    }

    pub fn paths() -> Option<(String, String)> {
        let root = greppy_core::cache::models_root().join("qwen35-0.8b-mtp-q4km");
        #[cfg(not(debug_assertions))]
        {
            static GGUF: &[u8] = include_bytes!(env!("GREPPY_EMBEDDED_QWEN35_GGUF_PATH"));
            static TOK: &[u8] = include_bytes!(env!("GREPPY_EMBEDDED_QWEN35_TOK_PATH"));
            let gguf = extract(&root, GGUF_SHA, "Qwen3.5-0.8B-MTP-Q4_K_M.gguf", GGUF)?;
            let tok = extract(&root, TOK_SHA, "tokenizer.json", TOK)?;
            Some((gguf, tok))
        }
        #[cfg(debug_assertions)]
        {
            let gguf = super::extract_repo_model_asset(
                &root,
                GGUF_SHA,
                "Qwen3.5-0.8B-MTP-Q4_K_M.gguf",
                env!("GREPPY_EMBEDDED_QWEN35_GGUF_PATH"),
            )?;
            let tok = super::extract_repo_model_asset(
                &root,
                TOK_SHA,
                "tokenizer.json",
                env!("GREPPY_EMBEDDED_QWEN35_TOK_PATH"),
            )?;
            Some((gguf, tok))
        }
    }

    #[cfg(not(debug_assertions))]
    fn extract(
        root: &std::path::Path,
        expected_sha: &str,
        name: &str,
        bytes: &[u8],
    ) -> Option<String> {
        super::extract_embedded_asset(root, expected_sha, name, bytes)
    }

    #[cfg(test)]
    mod tests {
        fn extract(
            root: &std::path::Path,
            expected_sha: &str,
            name: &str,
            bytes: &[u8],
        ) -> Option<String> {
            crate::extract_embedded_asset(root, expected_sha, name, bytes)
        }

        #[test]
        fn daemon_identity_does_not_require_writable_local_model_storage() {
            let tmp = tempfile::tempdir().unwrap();
            let blocked_root = tmp.path().join("not-a-directory");
            std::fs::write(&blocked_root, b"block local asset preparation").unwrap();
            let (gguf, tokenizer) = super::identity_paths_in(&blocked_root);
            assert_eq!(
                std::path::Path::new(&gguf)
                    .parent()
                    .unwrap()
                    .file_name()
                    .unwrap(),
                super::GGUF_SHA
            );
            assert_eq!(
                std::path::Path::new(&tokenizer)
                    .parent()
                    .unwrap()
                    .file_name()
                    .unwrap(),
                super::TOK_SHA
            );
            assert!(!std::path::Path::new(&gguf).exists());
            assert!(!std::path::Path::new(&tokenizer).exists());
            assert_eq!(
                std::fs::read(blocked_root).unwrap(),
                b"block local asset preparation"
            );
        }

        #[test]
        fn cached_asset_resolves_while_model_has_shared_lease() {
            const MODEL: &str = "qwen35-asset-lock-test";
            const NAME: &str = "asset.bin";
            const BYTES: &[u8] = b"cached qwen asset";

            let sha = crate::embedded_asset_sha256(BYTES);
            let root = std::path::Path::new(MODEL);
            assert!(extract(root, &sha, NAME, BYTES).is_some());
            let lease = greppy_core::cache::acquire_model_lifecycle(
                &sha,
                greppy_core::cache::LockMode::Shared,
                false,
            )
            .expect("shared model lease")
            .expect("model lease available");
            let (tx, rx) = std::sync::mpsc::channel();
            let waiter_sha = sha.clone();
            let waiter = std::thread::spawn(move || {
                let result = extract(std::path::Path::new(MODEL), &waiter_sha, NAME, BYTES);
                let _ = tx.send(result.clone());
                result
            });
            let resolved = rx
                .recv_timeout(std::time::Duration::from_secs(1))
                .expect("cached asset lookup must not wait for an exclusive lease");
            drop(lease);
            assert!(resolved.is_some());
            assert!(waiter.join().expect("asset lookup thread").is_some());
            let _ = std::fs::remove_dir_all(greppy_core::cache::models_root().join(MODEL));
        }
    }
}

struct LoadedQwen35Summarizer {
    inner: greppy_qwen35_native::Qwen35Summarizer,
    _model_lease: Option<greppy_core::cache::FileLock>,
}

impl std::ops::Deref for LoadedQwen35Summarizer {
    type Target = greppy_qwen35_native::Qwen35Summarizer;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

fn load_qwen35_summarizer(cfg: &QwenSummaryConfig) -> Result<LoadedQwen35Summarizer> {
    let cfg = qwen_summary_config_materialized(cfg)?;
    let lease = acquire_cached_model_lease(&cfg.gguf)?;
    let options = greppy_qwen35_native::LoadOptions {
        device: cfg.device.clone(),
    };
    let inner =
        greppy_qwen35_native::Qwen35Summarizer::load_gguf(&cfg.gguf, &cfg.tokenizer, options)
            .map_err(|e| Error::Store(format!("load Qwen3.5 summarizer {}: {e}", cfg.model_id)))?;
    Ok(LoadedQwen35Summarizer {
        inner,
        _model_lease: lease,
    })
}

/// Load the embedding model. `tokenizer_cache_dir` (normally the
/// per-workspace store dir, honoring `GREPPY_STORE_DIR`) enables the
/// tokenizer fast-load sidecar for GGUF models, cutting warm model-load
/// latency roughly in half; pass `None` to force a full parse.
struct LoadedEmbeddingModel {
    inner: greppy_embed_native::EmbeddingGemma,
    _model_lease: Option<greppy_core::cache::FileLock>,
    _runtime_owner: greppy_core::cache::FileLock,
}

impl std::ops::Deref for LoadedEmbeddingModel {
    type Target = greppy_embed_native::EmbeddingGemma;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

fn load_embedding_model(
    cfg: &EmbeddingModelConfig,
    tokenizer_cache_dir: Option<std::path::PathBuf>,
) -> Result<LoadedEmbeddingModel> {
    let options = greppy_embed_native::LoadOptions {
        device: cfg.device.clone(),
        max_length: cfg.max_length,
        tokenizer_cache_dir,
    };
    let EmbeddingModelSource::Gguf { gguf, tokenizer } = &cfg.source;
    let runtime_owner =
        inference_daemon::acquire_model_owner("embedding", &inference_device_identity(&cfg.device))
            .map_err(|e| {
                Error::io(
                    format!(
                        "wait for shared EmbeddingGemma owner ({})",
                        inference_device_identity(&cfg.device)
                    ),
                    e,
                )
            })?;
    let lease = acquire_cached_model_lease(gguf)?;
    let inner = greppy_embed_native::EmbeddingGemma::load_gguf(gguf, tokenizer, options)
        .map_err(|e| Error::Store(format!("load EmbeddingGemma model {}: {e}", cfg.model_id)))?;
    Ok(LoadedEmbeddingModel {
        inner,
        _model_lease: lease,
        _runtime_owner: runtime_owner,
    })
}

fn cached_model_digest(path: &std::path::Path) -> Option<String> {
    if !path.starts_with(greppy_core::cache::models_root()) {
        return None;
    }
    let digest = path.parent()?.file_name()?.to_str()?;
    (digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| digest.to_ascii_lowercase())
}

fn acquire_cached_model_lease(
    path: &std::path::Path,
) -> Result<Option<greppy_core::cache::FileLock>> {
    let Some(digest) = cached_model_digest(path) else {
        return Ok(None);
    };
    if let Some(parent) = path.parent() {
        greppy_core::cache::touch_last_used_dir(parent);
    }
    greppy_core::cache::acquire_model_lifecycle(
        &digest,
        greppy_core::cache::LockMode::Shared,
        false,
    )
    .map_err(|e| Error::io(format!("acquire model lease for {}", path.display()), e))
}

/// Embed a code-retrieval query, consulting the store-level query cache
/// first. On a hit the model is never loaded (saves the entire ~0.15-0.4s
/// model-load + ~30ms inference cost); on a miss the vector is computed
/// and cached best-effort. Cache failures silently degrade to a miss —
/// they must never fail a search.
fn embed_query_cached(cfg: &EmbeddingModelConfig, root: Option<&str>, q: &str) -> Result<Vec<f32>> {
    let store_dir = resolve_root(root)
        .ok()
        .and_then(|r| greppy_core::cache::ensure_workspace_store(&r).ok());
    let cache = store_dir
        .as_ref()
        .and_then(|dir| greppy_store::QueryEmbeddingCache::open(dir).ok());
    let model_key = embedding_query_cache_key(cfg);
    let normalized = greppy_store::normalize_query_text(q);
    if let Some(cache) = &cache {
        if let Ok(Some(vector)) = cache.get(&model_key, &normalized) {
            return Ok(vector);
        }
    }
    // Prefer the warm daemon (model stays resident across CLI calls; VRAM
    // freed after its idle TTL). Only a daemon proven absent may use the
    // in-process fallback. Busy or faulted live daemons retain model ownership,
    // so falling back there could allocate a second model instance.
    #[cfg(any(unix, windows))]
    let daemon_result = embed_daemon::embed_query_via_daemon_result(cfg, &model_key, &normalized);
    #[cfg(not(any(unix, windows)))]
    let daemon_result = embed_daemon::EmbedDaemonResult::NoDaemon;
    let vector = match daemon_result {
        embed_daemon::EmbedDaemonResult::Embedded(vector) => vector,
        embed_daemon::EmbedDaemonResult::NoDaemon => {
            return Err(Error::Store(
                "EmbeddingGemma daemon did not become ready; no in-process fallback was started because that can allocate one multi-gigabyte model per agent. Retry shortly or inspect `greppy doctor --json` for daemon state"
                    .into(),
            ));
        }
        embed_daemon::EmbedDaemonResult::DaemonBusy => {
            return Err(Error::Store(embed_daemon_busy_message().into()));
        }
        embed_daemon::EmbedDaemonResult::Failed => {
            return Err(Error::Store(embed_daemon_failed_message().into()));
        }
    };
    if let Some(cache) = &cache {
        let _ = cache.put(&model_key, &normalized, &vector);
    }
    Ok(vector)
}

fn log_embedding_skip_once(command: &str, err: &Error) {
    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!("{command}: embedding unavailable; skipping vector search: {err}");
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn env_bool(name: &str) -> Result<bool> {
    let Some(raw) = env_nonempty(name) else {
        return Ok(false);
    };
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(Error::Invalid(format!(
            "{name} must be one of 1/0/true/false/yes/no/on/off"
        ))),
    }
}

fn vector_exact_candidate_limit() -> Result<Option<i64>> {
    let raw = env_nonempty(ENV_VECTOR_EXACT_CANDIDATE_LIMIT);
    parse_vector_exact_candidate_limit(raw.as_deref())
}

fn parse_vector_exact_candidate_limit(raw: Option<&str>) -> Result<Option<i64>> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Some(greppy_search::DEFAULT_EXACT_VECTOR_CANDIDATE_LIMIT));
    };
    let parsed = raw.parse::<i64>().map_err(|_| {
        Error::Invalid(format!(
            "{ENV_VECTOR_EXACT_CANDIDATE_LIMIT} must be 0 or a positive integer"
        ))
    })?;
    if parsed < 0 {
        return Err(Error::Invalid(format!(
            "{ENV_VECTOR_EXACT_CANDIDATE_LIMIT} must be 0 or a positive integer"
        )));
    }
    if parsed == 0 {
        Ok(None)
    } else {
        Ok(Some(parsed))
    }
}

fn vector_exact_scan_exceeds_limit(total: i64, candidate_limit: Option<i64>) -> Option<i64> {
    match candidate_limit {
        Some(limit) if total > limit => Some(limit),
        _ => None,
    }
}

fn vector_exact_scan_skip_message(command: &str, total: i64, limit: i64) -> String {
    format!(
        "{command}: vector exact scan skipped ({total} candidates exceed limit {limit}); set {ENV_VECTOR_EXACT_CANDIDATE_LIMIT}=0 to allow an unbounded exact scan, or raise the limit until ANN vector search is implemented"
    )
}

fn preparation_recovery_message(freshness: &serde_json::Value) -> String {
    let diagnostics = freshness
        .get("diagnostics_command")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("greppy index status --json");
    match freshness.get("state").and_then(serde_json::Value::as_str) {
        Some("refreshing") => format!(
            "index publication is in progress; inspect `{diagnostics}`, then retry this command after publication"
        ),
        Some("unknown") => format!(
            "freshness could not be verified; inspect `{diagnostics}` and resolve the reported freshness failure before retrying this command"
        ),
        Some("failed") => match freshness
            .get("preparation_error")
            .and_then(serde_json::Value::as_str)
        {
            Some(error) => format!(
                "{error} Inspect `{diagnostics}`; retry the original command after resolving this preparation failure"
            ),
            None => format!(
                "automatic index preparation failed; inspect `{diagnostics}` for the concrete failure, resolve it, then retry this command"
            ),
        },
        _ => STALE_REMEDIATION.into(),
    }
}

fn vector_stale_skip_message(command: &str, freshness: &serde_json::Value) -> String {
    format!(
        "{command}: {} — vector search skipped ({})",
        preparation_recovery_message(freshness),
        stale_freshness_reason(freshness)
    )
}

fn indexed_stale_skip_message(command: &str, freshness: &serde_json::Value) -> String {
    let remediation = preparation_recovery_message(freshness);
    format!(
        "{command}: {remediation} — indexed search skipped, \
         no stale indexed hits emitted ({})",
        stale_freshness_reason(freshness)
    )
}

/// What to do about a stale index, stated the way `doctor` states it.
///
/// A stale-index answer used to open with a hash comparison and never said what
/// would fix it, so the caller read a paragraph of digests and still had to
/// guess. Callers read the front of a line, so the instruction goes first and
/// the digests move to the end, where they remain available as evidence.
pub(crate) const STALE_REMEDIATION: &str = "run `greppy index .` first";

fn stale_freshness_reason(freshness: &serde_json::Value) -> String {
    let state = freshness
        .get("state")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    let reasons = freshness
        .get("reasons")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
                .join("; ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "freshness check did not prove the index is current".into());
    format!("graph freshness is {state}: {reasons}")
}

fn dispatch_grep(argv: &[String]) -> Result<i32> {
    // clap's `trailing_var_arg` captures everything after `greppy`
    // (or `greppy <unknown_subcmd>`). Delegate to the `OsString`
    // dispatcher so grep- and rg-style routing live in exactly one place.
    let mut full: Vec<std::ffi::OsString> = Vec::with_capacity(argv.len() + 1);
    full.push(std::ffi::OsString::from("greppy"));
    full.extend(argv.iter().map(std::ffi::OsString::from));
    dispatch_grep_os(&full)
}

/// `OsString` argv variant of [`dispatch_grep`].
///
/// forwards the original (possibly non-UTF-8) argv to
/// real grep byte-for-byte via [`greppy_passthrough::run_grep_os`]. `full`
/// includes a synthetic argv[0] placeholder; `full[1..]` are the user's
/// grep arguments. A leading grep-family placeholder (when the user
/// wrote `greppy grep …`) is handled by the pre-clap router, which
/// only routes here for the *bare* form — but we still strip a leading
/// `grep`/`egrep`/… token defensively to match [`dispatch_grep`].
/// Remove greppy's own global flags before handing the line to real grep.
///
/// `--root`, `--device` and `--no-gpu` are greppy's, and the shipped agent guide
/// tells agents to pass `--root .` on every command. Forwarding them made real
/// grep answer `unrecognized option '--root'`, which cost the agent a turn every
/// time it searched — measured at 2.3 wasted turns per task, and zero in an arm
/// that just calls grep directly. `--root DIR` selects the child search process's
/// working directory; it must never become an additional grep path operand.
struct GrepGlobals {
    args: Vec<std::ffi::OsString>,
    root: Option<std::ffi::OsString>,
}

fn passthrough_flavor(args: &[std::ffi::OsString]) -> PassthroughFlavor {
    let mut index = 0;
    while index < args.len() {
        let text = args[index].to_str().unwrap_or_default();
        if matches!(text, "--root" | "--device") {
            index += 2;
            continue;
        }
        if args[index].as_encoded_bytes().starts_with(b"--root=")
            || text.starts_with("--device=")
            || matches!(text, "--no-gpu" | "--diagnostics")
        {
            index += 1;
            continue;
        }
        return if matches!(text, "rg" | "ripgrep") {
            PassthroughFlavor::Ripgrep
        } else if matches!(text, "grep" | "egrep" | "fgrep" | "rgrep") {
            PassthroughFlavor::Grep
        } else if greppy_passthrough::is_rg_style(&args[index..]) {
            PassthroughFlavor::Ripgrep
        } else {
            PassthroughFlavor::Grep
        };
    }
    PassthroughFlavor::Grep
}

fn strip_greppy_globals(args: &[std::ffi::OsString]) -> Result<Option<GrepGlobals>> {
    const VALUE_FLAGS: [&str; 2] = ["--root", "--device"];
    const BARE_FLAGS: [&str; 2] = ["--no-gpu", "--diagnostics"];
    let mut out: Vec<std::ffi::OsString> = Vec::with_capacity(args.len());
    let mut root: Option<std::ffi::OsString> = None;
    let mut removed = false;
    let flavor = passthrough_flavor(args);
    let mut index = 0;
    while index < args.len() {
        let text = args[index].to_str().unwrap_or_default();
        if text == "--" {
            out.extend_from_slice(&args[index..]);
            break;
        }
        if passthrough_option_consumes_next(&args[index], flavor) {
            out.push(args[index].clone());
            if let Some(value) = args.get(index + 1) {
                out.push(value.clone());
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if let Some(flag) = VALUE_FLAGS.iter().find(|flag| text == **flag) {
            if let Some(value) = args.get(index + 1) {
                if *flag == "--root" {
                    if value.is_empty() {
                        return Err(Error::Invalid("--root needs a directory".into()));
                    }
                    root = Some(value.clone());
                }
                index += 2;
                removed = true;
                continue;
            }
            if *flag == "--root" {
                return Err(Error::Invalid("--root needs a directory".into()));
            }
            index += 1;
            removed = true;
            continue;
        }
        if let Some(value) = args[index].as_encoded_bytes().strip_prefix(b"--root=") {
            if value.is_empty() {
                return Err(Error::Invalid("--root needs a directory".into()));
            }
            // SAFETY: these bytes came from an OsString on this platform.
            // Splitting immediately after the known ASCII '=' preserves the
            // self-synchronizing encoded-byte boundary required by OsString.
            root =
                Some(unsafe { std::ffi::OsString::from_encoded_bytes_unchecked(value.to_vec()) });
            index += 1;
            removed = true;
            continue;
        }
        if text.starts_with("--device=") {
            index += 1;
            removed = true;
            continue;
        }
        if BARE_FLAGS.contains(&text) {
            index += 1;
            removed = true;
            continue;
        }
        out.push(args[index].clone());
        index += 1;
    }
    if !removed {
        return Ok(None);
    }
    Ok(Some(GrepGlobals { args: out, root }))
}

fn grep_working_dir(root: Option<&std::ffi::OsStr>) -> Result<Option<std::path::PathBuf>> {
    let Some(root) = root else { return Ok(None) };
    let supplied = std::path::PathBuf::from(root);
    let canonical = supplied.canonicalize().map_err(|error| {
        Error::Invalid(format!("invalid --root `{}`: {error}", supplied.display()))
    })?;
    if !canonical.is_dir() {
        return Err(Error::Invalid(format!(
            "invalid --root `{}`: not a directory",
            supplied.display()
        )));
    }
    Ok(Some(canonical))
}

fn add_root_default_path(
    args: &[std::ffi::OsString],
    working_dir: Option<&std::path::Path>,
    demand: StdinDemand<'_>,
) -> Option<Vec<std::ffi::OsString>> {
    if working_dir.is_some() && matches!(demand, StdinDemand::WhenNonTerminal(_)) {
        let mut rooted = Vec::with_capacity(args.len() + 1);
        rooted.extend_from_slice(args);
        rooted.push(std::ffi::OsString::from("."));
        Some(rooted)
    } else {
        None
    }
}

/// Greppy-only flags, with the subcommand that owns each one.
///
/// An argv carrying one of these is a mistyped greppy command, not a grep
/// invocation: real grep rejects it with its own usage dump, which says nothing
/// about which greppy subcommand the caller actually wanted. No name here
/// collides with a real grep long option.
/// Flags shared by the navigation commands, which no single subcommand owns.
const NAV_OWNER: &str = "";

const GREPPY_ONLY_FLAGS: &[(&str, &str)] = &[
    ("--expect", "replace-text"),
    ("--body", "replace"),
    ("--dry-run", "replace"),
    ("--verify", "replace"),
    ("--to", "path"),
    ("--lines", "read-file"),
    ("--handle", "read"),
    ("--kind", "search-symbol"),
    ("--depth", "impact"),
    ("--direction", "impact"),
    ("--from", "path"),
    ("--path", NAV_OWNER),
    ("--all", NAV_OWNER),
    ("--code", NAV_OWNER),
    ("--json", NAV_OWNER),
    ("--offset", "read"),
];

/// The first greppy-only flag in `args`, with its owning subcommand.
fn greppy_only_flag(args: &[std::ffi::OsString]) -> Option<(&'static str, &'static str)> {
    let mut options = true;
    for argument in args {
        if argument == "--" {
            options = false;
            continue;
        }
        if !options {
            continue;
        }
        let Some(text) = argument.to_str() else {
            continue;
        };
        let name = text.split_once('=').map_or(text, |(name, _)| name);
        if let Some(hit) = GREPPY_ONLY_FLAGS.iter().find(|(flag, _)| *flag == name) {
            return Some(*hit);
        }
    }
    None
}

fn dispatch_grep_os(full: &[std::ffi::OsString]) -> Result<i32> {
    // full[0] is the "greppy" placeholder. Strip a leading
    // grep-family (or rg-family) placeholder in full[1] if present so
    // `greppy grep -R foo .`, `greppy rg -S foo` and `greppy -R foo .`
    // all agree.
    let cleaned = strip_greppy_globals(&full[1..])?;
    let args: &[std::ffi::OsString] = cleaned
        .as_ref()
        .map(|cleaned| cleaned.args.as_slice())
        .unwrap_or(&full[1..]);
    let working_dir =
        grep_working_dir(cleaned.as_ref().and_then(|cleaned| cleaned.root.as_deref()))?;
    let (stripped, named_rg, named_grep): (&[std::ffi::OsString], bool, bool) = match args
        .first()
        .and_then(|s| s.to_str())
    {
        Some("grep") | Some("egrep") | Some("fgrep") | Some("rgrep") => (&args[1..], false, true),
        Some("rg") | Some("ripgrep") => (&args[1..], true, false),
        _ => (args, false, false),
    };

    // rg-style invocations (named, or carrying rg-only flags such as
    // --smart-case / -t / --glob) get their own routing: real ripgrep if
    // installed, otherwise a grep translation, otherwise a loud refusal.
    // Blindly forwarding them to real grep would be a usage error at
    // best and a silently different search at worst.
    if named_rg || greppy_passthrough::is_rg_style(stripped) {
        return dispatch_rg_os(stripped, working_dir.as_deref());
    }

    // Ordinary grep invocations are a byte-exact delegation contract. In
    // particular, a directory operand without `-r` must keep real grep's
    // diagnostic and exit code rather than silently acquiring recursion.
    let _ = named_grep;
    let rooted = add_root_default_path(
        stripped,
        working_dir.as_deref(),
        grep_stdin_demand(stripped),
    );
    let grep_args = rooted.as_deref().unwrap_or(stripped);
    if let Some((flag, owner)) = greppy_only_flag(grep_args) {
        let guidance = if owner.is_empty() {
            "it belongs to greppy's navigation commands. Drop it, or name the command it goes with"
                .to_string()
        } else {
            format!("it belongs to `greppy {owner}`. Drop it, or run `greppy {owner} ...` instead")
        };
        return Err(Error::Invalid(format!(
            "`{flag}` is a greppy flag, not a grep flag - {guidance}."
        )));
    }
    if let Some(argument) = unknown_grep_option(grep_args) {
        return Err(Error::Invalid(format!(
            "status: invalid_invocation\nargument: `{argument}`\nmessage: this is neither a recognized greppy option nor supported grep syntax; nothing was passed to grep\nnext: run `greppy --help`, or put `--` before a literal pattern that begins with `-`"
        )));
    }
    let mut rebuilt: Vec<std::ffi::OsString> = Vec::with_capacity(grep_args.len() + 1);
    rebuilt.push(std::ffi::OsString::from("greppy"));
    rebuilt.extend_from_slice(grep_args);

    let real = greppy_passthrough::discover_grep()?;
    greppy_passthrough::run_grep_os_in_dir(&real, &rebuilt, working_dir.as_deref())
}

/// Route a ripgrep-style invocation: byte-exact delegation to real
/// ripgrep when one exists, otherwise translate the safe flag subset to a
/// real-grep call, otherwise fail loudly naming the flag and the closest
/// alternative. Absence of ripgrep must never silently change search
/// semantics.
fn dispatch_rg_os(
    args: &[std::ffi::OsString],
    working_dir: Option<&std::path::Path>,
) -> Result<i32> {
    let rooted = add_root_default_path(args, working_dir, rg_stdin_demand(args));
    let args = rooted.as_deref().unwrap_or(args);
    if let Some(real_rg) = greppy_passthrough::discover_ripgrep()? {
        let mut rebuilt: Vec<std::ffi::OsString> = Vec::with_capacity(args.len() + 1);
        rebuilt.push(std::ffi::OsString::from("rg"));
        rebuilt.extend_from_slice(args);
        return greppy_passthrough::run_grep_os_in_dir(&real_rg, &rebuilt, working_dir);
    }
    use std::io::IsTerminal;
    let stdin_piped = !std::io::stdin().is_terminal();
    let grep_args =
        greppy_passthrough::translate_to_grep(args, stdin_piped).map_err(Error::Invalid)?;
    let mut rebuilt: Vec<std::ffi::OsString> = Vec::with_capacity(grep_args.len() + 1);
    rebuilt.push(std::ffi::OsString::from("greppy"));
    rebuilt.extend(grep_args);
    let real = greppy_passthrough::discover_grep()?;
    greppy_passthrough::run_grep_os_in_dir(&real, &rebuilt, working_dir)
}

fn retire_verified_legacy_store(root: &std::path::Path) {
    let legacy = greppy_core::cache::legacy_workspace_store_dir(root);
    let graph = legacy.join("graph.db");
    let Ok(metadata) = std::fs::symlink_metadata(&legacy) else {
        return;
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return;
    }
    if legacy_indexer_alive(&graph) {
        return;
    }
    let mut header = [0u8; 16];
    let Ok(mut file) = std::fs::File::open(&graph) else {
        return;
    };
    if std::io::Read::read_exact(&mut file, &mut header).is_err() || &header != b"SQLite format 3\0"
    {
        return;
    }
    let Ok(store) = greppy_store::Store::open_with(&graph, greppy_store::OpenOptions::read_only())
    else {
        return;
    };
    let schema_valid = store
        .conn()
        .query_row(
            "SELECT value FROM schema_meta WHERE key = 'schema_version'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .is_some();
    let expected_hash = greppy_core::workspace::workspace_hash(root);
    let workspace_valid = store
        .conn()
        .query_row(
            "SELECT root_path FROM workspace_state ORDER BY updated_at DESC LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .is_some_and(|stored_root| {
            greppy_core::workspace::workspace_hash(std::path::Path::new(&stored_root))
                == expected_hash
        });
    drop(store);
    if !schema_valid || !workspace_valid {
        return;
    }
    let trash = greppy_core::cache::trash_root().join(format!(
        "legacy-{}-{}-{}",
        greppy_core::workspace::workspace_hash(root),
        std::process::id(),
        unix_now_secs_cli()
    ));
    if std::fs::create_dir_all(greppy_core::cache::trash_root()).is_ok()
        && std::fs::rename(&legacy, &trash).is_ok()
    {
        let _ = std::fs::remove_dir_all(trash);
    }
}

fn legacy_indexer_alive(graph: &std::path::Path) -> bool {
    let mut lock_name = graph.as_os_str().to_os_string();
    lock_name.push(".lock");
    let Ok(raw) = std::fs::read_to_string(std::path::PathBuf::from(lock_name)) else {
        return false;
    };
    raw.split(|ch: char| !ch.is_ascii_digit())
        .find(|part| !part.is_empty())
        .and_then(|part| part.parse::<u32>().ok())
        .is_some_and(process_is_alive)
}

#[derive(Debug, Clone)]
struct LegacyCacheEntry {
    path: std::path::PathBuf,
    root: std::path::PathBuf,
    bytes: u64,
    last_used_unix_secs: u64,
    locked: bool,
}

fn verified_legacy_cache_entries() -> Vec<LegacyCacheEntry> {
    let data = greppy_core::cache::data_root();
    let Ok(entries) = std::fs::read_dir(&data) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(hash) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if hash.len() != 16 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            continue;
        }
        let graph = path.join("graph.db");
        if !sqlite_header_is_valid(&graph) {
            continue;
        }
        let Ok(connection) = rusqlite::Connection::open_with_flags(
            &graph,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) else {
            continue;
        };
        let schema_valid = connection
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'schema_version'",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .is_some();
        let root = connection
            .query_row(
                "SELECT root_path FROM workspace_state ORDER BY updated_at DESC LIMIT 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .map(std::path::PathBuf::from);
        let Some(root) = root.filter(|root| {
            greppy_core::workspace::workspace_hash(root).eq_ignore_ascii_case(&hash)
        }) else {
            continue;
        };
        if !schema_valid {
            continue;
        }
        let last_used_unix_secs = read_last_used_unix_secs(&path);
        out.push(LegacyCacheEntry {
            bytes: cache_path_bytes(&path),
            locked: legacy_indexer_alive(&graph),
            path,
            root,
            last_used_unix_secs,
        });
    }
    out.sort_by_key(|entry| entry.last_used_unix_secs);
    out
}

fn sqlite_header_is_valid(path: &std::path::Path) -> bool {
    let mut header = [0u8; 16];
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    std::io::Read::read_exact(&mut file, &mut header).is_ok() && &header == b"SQLite format 3\0"
}

fn remove_verified_legacy_entry(entry: &LegacyCacheEntry) -> bool {
    if entry.locked {
        return false;
    }
    let trash = greppy_core::cache::trash_root().join(format!(
        "legacy-{}-{}-{}",
        greppy_core::workspace::workspace_hash(&entry.root),
        std::process::id(),
        unix_now_secs_cli()
    ));
    std::fs::create_dir_all(greppy_core::cache::trash_root()).is_ok()
        && std::fs::rename(&entry.path, &trash).is_ok()
        && std::fs::remove_dir_all(trash).is_ok()
}

struct IndexSnapshotReport {
    index: greppy_indexer::IndexReport,
    embeddings: Option<greppy_indexer::EmbeddingIndexReport>,
    embedding_deferred: bool,
    /// Set when embedding inference failed (model load or at least one
    /// batch): the graph snapshot is still published, the completeness
    /// stamp is withheld, and the background embed path finishes the
    /// remaining vectors. Vectors are enrichment — their failure must
    /// never cost the caller the graph index (nor the vectors that DID
    /// embed).
    embedding_degraded: Option<String>,
    /// Files changed while the snapshot was built: it is published, but the
    /// next query still has to refresh them.
    changed_meanwhile: bool,
}

/// Outcome of the inline embedding pass over the freshly built temp store.
///
/// `Degraded` covers inference-side failures (embedding model unavailable,
/// failed batches). Store/IO errors keep propagating as `Err`: a store that
/// cannot be written cannot be published either.
enum EmbeddingBuildOutcome {
    Complete(greppy_indexer::EmbeddingIndexReport),
    Degraded {
        report: Option<greppy_indexer::EmbeddingIndexReport>,
        reason: String,
    },
}

fn should_defer_embedding(cfg: &EmbeddingModelConfig, candidate_nodes: usize) -> bool {
    let configured = std::env::var(ENV_LAZY_EMBED_MIN_SPANS)
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0);
    let threshold = configured.unwrap_or_else(|| {
        let (backend, _) = embedding_backend_plan(cfg);
        if matches!(backend.as_str(), "metal" | "cuda") {
            DEFAULT_LAZY_EMBED_GPU_SPANS
        } else {
            DEFAULT_LAZY_EMBED_CPU_SPANS
        }
    });
    candidate_nodes >= threshold
}

/// Whether the store a publication replaces still has to be verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplacedStore {
    /// Run the full integrity check; a corrupt store is quarantined.
    Verify,
    /// The snapshot was seeded from this very store and passed its own
    /// integrity check: every page the two share is already verified.
    CoveredBySeededSnapshot,
}

fn publish_store_snapshot(
    temp_path: &std::path::Path,
    active_path: &std::path::Path,
) -> Result<()> {
    publish_store_snapshot_replacing(temp_path, active_path, ReplacedStore::Verify)
}

fn publish_store_snapshot_replacing(
    temp_path: &std::path::Path,
    active_path: &std::path::Path,
    replaced: ReplacedStore,
) -> Result<()> {
    let verify = replaced == ReplacedStore::Verify;
    let step = std::time::Instant::now();
    let quiesced = quiesce_existing_active_store(active_path, verify);
    greppy_core::profile::step("publish: quiesce the replaced store", step);
    let active_backupable = match quiesced {
        Ok(()) => active_path.exists(),
        Err(e) if active_snapshot_is_recoverable(&e) && active_path.exists() => {
            let quarantine_path = quarantine_active_store(active_path)?;
            eprintln!(
                "grep: active index {} failed validation before publish ({e}); quarantined to {}",
                active_path.display(),
                quarantine_path.display()
            );
            false
        }
        Err(e) => return Err(e),
    };
    let backup_path = store_sibling(active_path, "prev");

    #[cfg(unix)]
    {
        let _ = active_backupable;
        // POSIX rename replaces the directory entry atomically. Existing
        // readers keep their old inode; new readers see the complete new DB.
        // No full-size graph.db.prev copy is needed or retained.
        cleanup_sqlite_family(&backup_path)?;
        let step = std::time::Instant::now();
        std::fs::rename(temp_path, active_path).map_err(|error| {
            Error::io(
                format!(
                    "atomically publish temp index {} to {}",
                    temp_path.display(),
                    active_path.display()
                ),
                error,
            )
        })?;
        workspace_locator::ensure_db_mode(active_path)
            .map_err(|e| Error::io(format!("chmod db {}", active_path.display()), e))?;
        greppy_core::profile::step("publish: rename", step);
        let step = std::time::Instant::now();
        sync_file(active_path)?;
        greppy_core::profile::step("publish: sync the published file", step);
        let step = std::time::Instant::now();
        cleanup_sqlite_sidecars(temp_path)?;
        cleanup_sqlite_family(&backup_path)?;
        sync_parent_dir(active_path)?;
        greppy_core::profile::step("publish: sync the directory", step);
        Ok(())
    }

    #[cfg(not(unix))]
    {
        if active_backupable {
            cleanup_sqlite_family(&backup_path)?;
            std::fs::copy(active_path, &backup_path).map_err(|e| {
                Error::io(
                    format!(
                        "copy previous index {} to {}",
                        active_path.display(),
                        backup_path.display()
                    ),
                    e,
                )
            })?;
            workspace_locator::ensure_db_mode(&backup_path)
                .map_err(|e| Error::io(format!("chmod db {}", backup_path.display()), e))?;
            sync_file(&backup_path)?;
            sync_parent_dir(&backup_path)?;
        }

        replace_active_with_temp(
            temp_path,
            active_path,
            &backup_path,
            PublishRenameMode::Native,
        )?;
        workspace_locator::ensure_db_mode(active_path)
            .map_err(|e| Error::io(format!("chmod db {}", active_path.display()), e))?;
        sync_file(active_path)?;
        cleanup_sqlite_family(temp_path)?;
        cleanup_sqlite_family(&backup_path)?;
        sync_parent_dir(active_path)?;
        Ok(())
    }
}

fn active_snapshot_is_recoverable(error: &Error) -> bool {
    matches!(error, Error::Store(_))
}

#[cfg(any(not(unix), test))]
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublishRenameMode {
    /// Preferred path. On POSIX this atomically replaces the active file.
    /// On platforms where `rename` refuses an existing target, this falls
    /// back to [`PublishRenameMode::RemoveExistingFirst`] only for the
    /// expected "already exists" failure mode.
    Native,
    /// Recovery fallback for platforms that cannot rename over an existing
    /// file. This has a short missing-active-file window, so it is never the
    /// first choice; if the fallback rename fails, the previous known-good
    /// backup is copied back to `active_path`.
    RemoveExistingFirst,
}

#[cfg(any(not(unix), test))]
fn replace_active_with_temp(
    temp_path: &std::path::Path,
    active_path: &std::path::Path,
    backup_path: &std::path::Path,
    mode: PublishRenameMode,
) -> Result<()> {
    match mode {
        PublishRenameMode::Native => match std::fs::rename(temp_path, active_path) {
            Ok(()) => Ok(()),
            Err(e) if rename_target_exists_error(&e, active_path) => replace_active_with_temp(
                temp_path,
                active_path,
                backup_path,
                PublishRenameMode::RemoveExistingFirst,
            ),
            Err(e) => {
                let publish_error = Error::io(
                    format!(
                        "publish temp index {} to {}",
                        temp_path.display(),
                        active_path.display()
                    ),
                    e,
                );
                if !active_path.exists() && backup_path.exists() {
                    return match restore_active_from_backup(active_path, backup_path) {
                        Ok(()) => Err(publish_error),
                        Err(restore_error) => Err(Error::Store(format!(
                            "{publish_error}; failed to restore previous index {} from {}: {restore_error}",
                            active_path.display(),
                            backup_path.display()
                        ))),
                    };
                }
                Err(publish_error)
            }
        },
        PublishRenameMode::RemoveExistingFirst => {
            remove_file_if_exists(active_path)?;
            match std::fs::rename(temp_path, active_path) {
                Ok(()) => Ok(()),
                Err(e) => {
                    let publish_error = Error::io(
                        format!(
                            "publish temp index {} to {} after removing existing target",
                            temp_path.display(),
                            active_path.display()
                        ),
                        e,
                    );
                    match restore_active_from_backup(active_path, backup_path) {
                        Ok(()) => Err(publish_error),
                        Err(restore_error) => Err(Error::Store(format!(
                            "{publish_error}; failed to restore previous index {} from {}: {restore_error}",
                            active_path.display(),
                            backup_path.display()
                        ))),
                    }
                }
            }
        }
    }
}

#[cfg(any(not(unix), test))]
fn rename_target_exists_error(e: &std::io::Error, active_path: &std::path::Path) -> bool {
    if !active_path.exists() {
        return false;
    }
    if e.kind() == std::io::ErrorKind::AlreadyExists {
        return true;
    }
    #[cfg(windows)]
    {
        e.kind() == std::io::ErrorKind::PermissionDenied
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(any(not(unix), test))]
fn restore_active_from_backup(
    active_path: &std::path::Path,
    backup_path: &std::path::Path,
) -> Result<()> {
    if active_path.exists() {
        return Ok(());
    }
    if !backup_path.exists() {
        return Err(Error::NotFound(backup_path.to_path_buf()));
    }
    std::fs::copy(backup_path, active_path).map_err(|e| {
        Error::io(
            format!(
                "restore previous index {} from {}",
                active_path.display(),
                backup_path.display()
            ),
            e,
        )
    })?;
    workspace_locator::ensure_db_mode(active_path)
        .map_err(|e| Error::io(format!("chmod db {}", active_path.display()), e))?;
    sync_file(active_path)?;
    sync_parent_dir(active_path)?;
    Ok(())
}

fn prepare_existing_active_store(active_path: &std::path::Path) -> Result<()> {
    quiesce_existing_active_store(active_path, true)
}

/// Bring the active store to one quiescent file (WAL checkpointed, sidecars
/// removed). `verify` adds SQLite's full integrity check, which reads the
/// whole database: tens of seconds for a multi-gigabyte store on a cold disk.
/// A default writable open runs that check by itself, so the store is opened
/// without it here and checked at most once.
fn quiesce_existing_active_store(active_path: &std::path::Path, verify: bool) -> Result<()> {
    if !active_path.exists() {
        return Ok(());
    }
    workspace_locator::ensure_db_mode(active_path)
        .map_err(|e| Error::io(format!("chmod db {}", active_path.display()), e))?;
    let store =
        greppy_store::Store::open_with(active_path, greppy_store::OpenOptions::query_writer())?;
    checkpoint_store(&store, active_path)?;
    if verify {
        store.integrity_check().map_err(|e| {
            Error::Store(format!(
                "active index integrity_check failed for {} before snapshot publish: {e}",
                active_path.display()
            ))
        })?;
    }
    drop(store);
    cleanup_sqlite_sidecars(active_path)?;
    workspace_locator::ensure_db_mode(active_path)
        .map_err(|e| Error::io(format!("chmod db {}", active_path.display()), e))?;
    Ok(())
}

fn quarantine_active_store(active_path: &std::path::Path) -> Result<std::path::PathBuf> {
    let quarantine_path = unique_store_sibling(active_path, "corrupt");
    cleanup_sqlite_family(&quarantine_path)?;
    std::fs::rename(active_path, &quarantine_path).map_err(|e| {
        Error::io(
            format!(
                "quarantine corrupt active index {} to {}",
                active_path.display(),
                quarantine_path.display()
            ),
            e,
        )
    })?;
    let _ = rename_file_if_exists(
        &sqlite_sidecar(active_path, "-wal"),
        &sqlite_sidecar(&quarantine_path, "-wal"),
    );
    let _ = rename_file_if_exists(
        &sqlite_sidecar(active_path, "-shm"),
        &sqlite_sidecar(&quarantine_path, "-shm"),
    );
    let _ = sync_parent_dir(active_path);
    Ok(quarantine_path)
}

fn rename_file_if_exists(from: &std::path::Path, to: &std::path::Path) -> Result<()> {
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io(
            format!("rename {} to {}", from.display(), to.display()),
            e,
        )),
    }
}

fn checkpoint_store(store: &greppy_store::Store, path: &std::path::Path) -> Result<()> {
    store
        .conn()
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .map_err(|e| Error::Store(format!("checkpoint {}: {e}", path.display())))
}

/// Checkpoint a completed snapshot only after every writer handle has been
/// dropped. Running `wal_checkpoint(TRUNCATE)` on the connection that built
/// the graph can wait indefinitely when SQLite still owns a statement or
/// transaction. A dedicated maintenance connection gives the checkpoint a
/// finite busy deadline and exposes SQLite's three result counters.
fn checkpoint_store_path(path: &std::path::Path) -> Result<(i64, i64, i64)> {
    use rusqlite::OpenFlags;

    let conn = rusqlite::Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| Error::Store(format!("open checkpoint target {}: {e}", path.display())))?;
    conn.busy_timeout(std::time::Duration::from_secs(15))
        .map_err(|e| Error::Store(format!("set checkpoint timeout {}: {e}", path.display())))?;
    let result = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| Error::Store(format!("checkpoint {}: {e}", path.display())))?;
    if result.0 != 0 {
        return Err(Error::Store(format!(
            "checkpoint {} remained busy after 15s (busy={}, log_frames={}, checkpointed_frames={}); no snapshot was published; retry `greppy index` after the competing reader exits",
            path.display(),
            result.0,
            result.1,
            result.2
        )));
    }
    Ok(result)
}

fn unique_store_sibling(active_path: &std::path::Path, label: &str) -> std::path::PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_name = active_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("graph.db");
    active_path.with_file_name(format!(
        "{file_name}.{label}.{}.{}",
        std::process::id(),
        stamp
    ))
}

fn store_sibling(active_path: &std::path::Path, label: &str) -> std::path::PathBuf {
    let file_name = active_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("graph.db");
    active_path.with_file_name(format!("{file_name}.{label}"))
}

fn seed_temp_store_from_active_if_usable(
    active_path: &std::path::Path,
    temp_path: &std::path::Path,
) -> Result<bool> {
    seed_temp_store_from_active(active_path, temp_path, true)
}

/// Seed without reading the whole active store first. The caller must run
/// the integrity check on the finished snapshot (it covers every seeded
/// page) and, if a seeded build fails, verify the active store before
/// trusting it again; see `index_atomic_snapshot`.
fn seed_temp_store_from_unverified_active(
    active_path: &std::path::Path,
    temp_path: &std::path::Path,
) -> Result<bool> {
    seed_temp_store_from_active(active_path, temp_path, false)
}

fn seed_temp_store_from_active(
    active_path: &std::path::Path,
    temp_path: &std::path::Path,
    verify: bool,
) -> Result<bool> {
    if !active_path.exists() {
        return Ok(false);
    }
    let step = std::time::Instant::now();
    match quiesce_existing_active_store(active_path, verify) {
        Ok(()) => {}
        Err(e) if active_snapshot_is_recoverable(&e) => {
            return Ok(false);
        }
        Err(e) => return Err(e),
    }
    greppy_core::profile::step("seed: quiesce the active store", step);
    let step = std::time::Instant::now();
    if try_clone_store_file(active_path, temp_path)? {
        greppy_core::profile::step("seed: clone", step);
        workspace_locator::ensure_db_mode(temp_path)
            .map_err(|e| Error::io(format!("chmod db {}", temp_path.display()), e))?;
        return Ok(true);
    }
    ensure_copy_headroom(active_path, temp_path)?;
    std::fs::copy(active_path, temp_path).map_err(|e| {
        Error::io(
            format!(
                "seed temp index {} from active {}",
                temp_path.display(),
                active_path.display()
            ),
            e,
        )
    })?;
    workspace_locator::ensure_db_mode(temp_path)
        .map_err(|e| Error::io(format!("chmod db {}", temp_path.display()), e))?;
    Ok(true)
}

#[cfg(target_os = "macos")]
fn try_clone_store_file(source: &std::path::Path, target: &std::path::Path) -> Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        fn clonefile(
            source: *const std::ffi::c_char,
            target: *const std::ffi::c_char,
            flags: u32,
        ) -> i32;
    }
    let source_c = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| Error::Invalid("store path contains NUL".into()))?;
    let target_c = CString::new(target.as_os_str().as_bytes())
        .map_err(|_| Error::Invalid("store path contains NUL".into()))?;
    let cloned = unsafe { clonefile(source_c.as_ptr(), target_c.as_ptr(), 0) } == 0;
    if !cloned {
        let _ = remove_file_if_exists(target);
    }
    Ok(cloned)
}

#[cfg(target_os = "linux")]
fn try_clone_store_file(source: &std::path::Path, target: &std::path::Path) -> Result<bool> {
    use std::os::fd::AsRawFd;

    unsafe extern "C" {
        fn ioctl(fd: std::ffi::c_int, request: std::ffi::c_ulong, ...) -> std::ffi::c_int;
    }
    const FICLONE: std::ffi::c_ulong = 0x4004_9409;
    let source_file = std::fs::File::open(source)
        .map_err(|error| Error::io(format!("open {} for reflink", source.display()), error))?;
    let target_file = std::fs::File::create(target)
        .map_err(|error| Error::io(format!("create {} for reflink", target.display()), error))?;
    let cloned = unsafe { ioctl(target_file.as_raw_fd(), FICLONE, source_file.as_raw_fd()) } == 0;
    drop(target_file);
    if !cloned {
        remove_file_if_exists(target)?;
    }
    Ok(cloned)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn try_clone_store_file(_source: &std::path::Path, _target: &std::path::Path) -> Result<bool> {
    Ok(false)
}

/// Refuse a byte copy of `source` next to `target` that would leave the
/// target's volume without a reserve.
fn ensure_copy_headroom(source: &std::path::Path, target: &std::path::Path) -> Result<()> {
    let active_bytes = std::fs::metadata(source)
        .map_err(|error| Error::io(format!("stat {}", source.display()), error))?
        .len();
    let reserve = (active_bytes / 4).max(256 * 1024 * 1024);
    let required = active_bytes.saturating_add(reserve);
    let parent = target.parent().unwrap_or_else(|| std::path::Path::new("."));
    let output = std::process::Command::new("df")
        .args(["-Pk"])
        .arg(parent)
        .output()
        .map_err(|error| Error::io("run df for snapshot capacity check", error))?;
    if !output.status.success() {
        return Err(Error::Store(format!(
            "cannot verify free space before copying {}",
            source.display()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let available_kib = stdout
        .lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().nth(3))
        .filter_map(|value| value.parse::<u64>().ok())
        .last()
        .ok_or_else(|| Error::Store("cannot parse free-space result from df".into()))?;
    let available = available_kib.saturating_mul(1024);
    if available < required {
        return Err(Error::Store(format!(
            "insufficient free space for atomic index snapshot: need {} bytes, have {} bytes",
            required, available
        )));
    }
    Ok(())
}

#[cfg(debug_assertions)]
fn maybe_index_test_failpoint(name: &str, temp_path: &std::path::Path) -> Result<()> {
    match std::env::var(ENV_TEST_INDEX_FAILPOINT) {
        Ok(value) if value == name => {}
        Ok(value) if value == format!("error-{name}") => {
            return Err(Error::Store(format!(
                "test failpoint {value} before publishing {}",
                temp_path.display()
            )));
        }
        _ => return Ok(()),
    }
    if let Ok(ready_path) = std::env::var(ENV_TEST_INDEX_FAILPOINT_READY) {
        let ready_path = std::path::PathBuf::from(ready_path);
        if let Some(parent) = ready_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                Error::io(
                    format!("create failpoint ready dir {}", parent.display()),
                    e,
                )
            })?;
        }
        std::fs::write(&ready_path, temp_path.display().to_string()).map_err(|e| {
            Error::io(
                format!("write failpoint ready file {}", ready_path.display()),
                e,
            )
        })?;
    }
    let hold_ms = std::env::var(ENV_TEST_INDEX_FAILPOINT_HOLD_MS)
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(300_000);
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(hold_ms);
    if let Ok(release_path) = std::env::var(ENV_TEST_INDEX_FAILPOINT_RELEASE) {
        let release_path = std::path::PathBuf::from(release_path);
        while !release_path.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        return Ok(());
    }
    std::thread::sleep(std::time::Duration::from_millis(hold_ms));
    Ok(())
}

#[cfg(not(debug_assertions))]
fn maybe_index_test_failpoint(_name: &str, _temp_path: &std::path::Path) -> Result<()> {
    Ok(())
}

fn sqlite_sidecar(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    std::path::PathBuf::from(os)
}

fn remove_file_if_exists(path: &std::path::Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io(format!("remove {}", path.display()), e)),
    }
}

fn sync_parent_dir(path: &std::path::Path) -> Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    let dir = open_directory_for_sync(parent)
        .map_err(|e| Error::io(format!("open parent dir {}", parent.display()), e))?;
    #[cfg(windows)]
    {
        // Windows rejects FlushFileBuffers for directory handles opened with
        // FILE_FLAG_BACKUP_SEMANTICS. Opening the parent still verifies that
        // the destination directory exists; sync_file flushed the payload.
        drop(dir);
        return Ok(());
    }
    #[cfg(not(windows))]
    dir.sync_all()
        .map_err(|e| Error::io(format!("sync parent dir {}", parent.display()), e))
}

fn sync_file(path: &std::path::Path) -> Result<()> {
    #[cfg(windows)]
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| Error::io(format!("open file {}", path.display()), e))?;
    #[cfg(not(windows))]
    let file = std::fs::File::open(path)
        .map_err(|e| Error::io(format!("open file {}", path.display()), e))?;
    file.sync_all()
        .map_err(|e| Error::io(format!("sync file {}", path.display()), e))
}

#[cfg(windows)]
fn open_directory_for_sync(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

#[cfg(not(windows))]
fn open_directory_for_sync(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

fn command_requests_json(command: Option<&Command>) -> bool {
    match command {
        Some(Command::SearchGraph { json, .. })
        | Some(Command::Trace { json, .. })
        | Some(Command::Impact { json, .. })
        | Some(Command::Brief { json, .. })
        | Some(Command::Expand { json, .. })
        | Some(Command::Read { json, .. })
        | Some(Command::WhoCalls { json, .. })
        | Some(Command::Callees { json, .. })
        | Some(Command::FanIn { json, .. })
        | Some(Command::FanOut { json, .. })
        | Some(Command::GraphLocate { json, .. })
        | Some(Command::Isolate { json, .. })
        | Some(Command::Path { json, .. })
        | Some(Command::SearchPattern { json, .. })
        | Some(Command::SearchSymbol { json, .. })
        | Some(Command::Plus { json, .. })
        | Some(Command::Search { json, .. })
        | Some(Command::Context { json, .. })
        | Some(Command::ReadFile { json, .. }) => *json,
        _ => false,
    }
}

fn compact_default_json_requested(cli: &Cli) -> bool {
    !cli.diagnostics && command_requests_json(cli.command.as_ref())
}

#[derive(Debug, Clone)]
struct OutputBudgetSpec {
    command: &'static str,
    json: bool,
    max_bytes: Option<usize>,
    offset: usize,
}

fn output_budget_spec(cli: &Cli) -> Option<OutputBudgetSpec> {
    if cli.max_bytes.is_none() && cli.offset == 0 {
        return None;
    }
    let (command, json) = match cli.command.as_ref()? {
        Command::SearchGraph { json, .. } => ("search-graph", *json),
        Command::Trace { json, .. } => ("trace", *json),
        Command::Impact { json, .. } => ("impact", *json),
        Command::Brief { json, .. } => ("brief", *json),
        Command::Expand { json, .. } => ("expand", *json),
        Command::Read { json, .. } => ("read", *json),
        Command::WhoCalls { json, .. } => ("who-calls", *json),
        Command::Callees { json, .. } => ("callees", *json),
        Command::FanIn { json, .. } => ("fan-in", *json),
        Command::FanOut { json, .. } => ("fan-out", *json),
        Command::GraphLocate { json, .. } => ("graph-locate", *json),
        Command::Path { json, .. } => ("path", *json),
        Command::SearchPattern { json, .. } => ("search-pattern", *json),
        Command::SearchSymbol { json, .. } => ("search-symbol", *json),
        Command::Plus { json, .. } => ("plus", *json),
        Command::Search { json, .. } => ("search", *json),
        Command::Context { json, .. } => ("context", *json),
        _ => return None,
    };
    Some(OutputBudgetSpec {
        command,
        json,
        max_bytes: cli.max_bytes,
        offset: cli.offset,
    })
}

#[derive(Clone)]
struct NavTextWindow {
    offset: usize,
    total: usize,
    // Absolute canonical caller index and its whole rendered block.
    rows: Vec<(usize, usize, usize)>,
}

fn output_capture_position() -> usize {
    OUTPUT_CAPTURE.with(|capture| capture.borrow().as_ref().map_or(0, Vec::len))
}

fn record_nav_text_row(index: usize, start: usize) {
    let end = output_capture_position();
    NAV_TEXT_WINDOW.with(|window| {
        if let Some(window) = window.borrow_mut().as_mut() {
            window.rows.push((index, start, end));
        }
    });
}

fn print_multi_unresolved_receivers(page: &UnresolvedReceiverPage, start: usize) {
    for (offset, item) in page.rows.iter().enumerate() {
        let row_start = output_capture_position();
        println!("{}", unresolved_receiver_line(item));
        record_nav_text_row(start + offset, row_start);
    }
    if page.truncated {
        println!("… {} unresolved receivers omitted", page.omitted.max(1));
    }
}

/// Run a command's own dispatch and take the JSON it printed, instead of
/// letting it reach the output: a command composed of other commands reads
/// their answers this way.
pub(crate) fn captured_json(run: impl FnOnce() -> Result<i32>) -> Result<(i32, serde_json::Value)> {
    let outer = OUTPUT_CAPTURE.with(|capture| capture.borrow_mut().replace(Vec::new()));
    let outcome = run();
    let printed = OUTPUT_CAPTURE
        .with(|capture| std::mem::replace(&mut *capture.borrow_mut(), outer))
        .unwrap_or_default();
    let code = outcome?;
    let said = serde_json::from_slice(&printed).unwrap_or(serde_json::Value::Null);
    Ok((code, said))
}

fn begin_output_capture() {
    OUTPUT_OWNED_BY_COMMAND.with(|owned| owned.set(false));
    NAV_TEXT_WINDOW.with(|window| *window.borrow_mut() = None);
    OUTPUT_CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
}

pub(crate) fn command_owns_output() {
    OUTPUT_OWNED_BY_COMMAND.with(|owned| owned.set(true));
}

fn retry_with_offset(command: &str, offset: usize) -> String {
    let invocation = CLI_INVOCATION.with(|value| value.borrow().clone());
    if invocation.is_empty() {
        return format!("greppy {command} --offset {offset}");
    }
    let mut args = vec!["greppy".to_string()];
    let mut index = 1usize;
    while index < invocation.len() {
        let token = invocation[index].to_string_lossy();
        if token == "--offset" {
            index = (index + 2).min(invocation.len());
            continue;
        }
        if token.starts_with("--offset=") {
            index += 1;
            continue;
        }
        args.push(shell_quote_cli(&token));
        index += 1;
    }
    args.push("--offset".into());
    args.push(offset.to_string());
    args.join(" ")
}

const BUDGET_ARRAY_FIELDS: &[&str] = &[
    "hits",
    "lines",
    "steps",
    "results",
    "matches",
    "nodes",
    "definitions",
    "callers",
    "references",
    "callees",
    "candidates",
];

fn result_item_count(value: &serde_json::Value) -> usize {
    BUDGET_ARRAY_FIELDS
        .iter()
        .filter_map(|key| value.get(*key).and_then(serde_json::Value::as_array))
        .map(Vec::len)
        .sum::<usize>()
        + value
            .get("unresolved_receivers")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len)
            .unwrap_or(0)
        + value
            .get("source")
            .and_then(serde_json::Value::as_str)
            .map(|source| source.lines().count())
            .unwrap_or(0)
}

fn skip_result_items(value: &mut serde_json::Value, mut count: usize) {
    for key in BUDGET_ARRAY_FIELDS {
        let Some(rows) = value
            .get_mut(*key)
            .and_then(serde_json::Value::as_array_mut)
        else {
            continue;
        };
        let take = count.min(rows.len());
        rows.drain(..take);
        count -= take;
        if count == 0 {
            return;
        }
    }
    if count > 0 {
        if let Some(source) = value.get_mut("source") {
            if let Some(text) = source.as_str() {
                let retained = text.lines().skip(count).collect::<Vec<_>>().join("\n");
                *source = retained.into();
            }
        }
    }
}

fn pop_result_item(value: &mut serde_json::Value) -> bool {
    // Caller windows are ordered confirmed first, uncertain candidates last.
    if let Some(rows) = value
        .get_mut("unresolved_receivers")
        .and_then(serde_json::Value::as_array_mut)
    {
        if rows.pop().is_some() {
            return true;
        }
    }
    if let Some(source) = value.get_mut("source") {
        if let Some(text) = source.as_str() {
            let mut lines = text.lines().collect::<Vec<_>>();
            if lines.pop().is_some() {
                *source = lines.join("\n").into();
                return true;
            }
        }
    }
    for key in BUDGET_ARRAY_FIELDS.iter().rev() {
        if let Some(rows) = value
            .get_mut(*key)
            .and_then(serde_json::Value::as_array_mut)
        {
            if rows.pop().is_some() {
                return true;
            }
        }
    }
    false
}

fn exact_result_total(value: &serde_json::Value, available: usize, offset: usize) -> usize {
    ["total_exact", "total", "total_hits", "match_count"]
        .iter()
        .find_map(|key| value.get(*key).and_then(serde_json::Value::as_u64))
        .and_then(|total| usize::try_from(total).ok())
        .unwrap_or_else(|| offset.saturating_add(available))
}

fn json_value_is_empty(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => true,
        serde_json::Value::Array(values) => values.is_empty(),
        serde_json::Value::Object(values) => values.is_empty(),
        serde_json::Value::String(value) => value.is_empty(),
        _ => false,
    }
}

fn json_answer_warning(value: &serde_json::Value) -> Option<String> {
    let mut warnings = Vec::new();
    let freshness = value.get("freshness");
    let fresh = value
        .get("fresh")
        .and_then(serde_json::Value::as_bool)
        .or_else(|| {
            freshness
                .and_then(|freshness| freshness.get("fresh"))
                .and_then(serde_json::Value::as_bool)
        });
    if fresh == Some(false) {
        let state = freshness
            .and_then(|freshness| freshness.get("state"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("stale");
        let stale_files = freshness
            .and_then(|freshness| freshness.get("stale_file_count"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if stale_files > 0 {
            warnings.push(format!("index {state}: {stale_files} stale files"));
        } else {
            warnings.push(format!("index {state}"));
        }
    }
    if let Some(providers) = value
        .get("incomplete_providers")
        .and_then(serde_json::Value::as_array)
        .filter(|providers| !providers.is_empty())
    {
        let mut names = providers
            .iter()
            .filter_map(|provider| provider.get("language"))
            .filter_map(serde_json::Value::as_str)
            .map(str::to_string)
            .collect::<Vec<_>>();
        names.sort();
        names.dedup();
        let count = if names.is_empty() {
            providers.len()
        } else {
            names.len()
        };
        warnings.push(format!(
            "{count} incomplete provider{}; answer may be partial",
            if count == 1 { "" } else { "s" }
        ));
    }
    (!warnings.is_empty()).then(|| warnings.join("; "))
}

fn compact_result_row(value: &mut serde_json::Value, keep_target: bool) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    if !object.contains_key("file") {
        if let Some(file) = object
            .get("file_path")
            .or_else(|| object.get("path"))
            .cloned()
        {
            object.insert("file".into(), file);
        }
    }
    if !object.contains_key("line") {
        if let Some(line) = object.get("start_line").cloned() {
            object.insert("line".into(), line);
        }
    }
    for key in ["node_id", "rank", "schema_version", "file_path", "path"] {
        object.remove(key);
    }
    if !keep_target {
        object.remove("target");
    }
    object.retain(|_, value| !value.is_null());
}

fn compact_result_arrays(value: &mut serde_json::Value, keep_target: bool) {
    for key in BUDGET_ARRAY_FIELDS {
        if let Some(rows) = value
            .get_mut(*key)
            .and_then(serde_json::Value::as_array_mut)
        {
            for row in rows {
                compact_result_row(row, keep_target);
            }
        }
    }
    if let Some(candidates) = value
        .get_mut("candidates")
        .and_then(serde_json::Value::as_array_mut)
    {
        for candidate in candidates {
            compact_result_row(candidate, false);
        }
    }
}

fn compact_nav_json(value: &mut serde_json::Value) {
    let multi_target = value
        .get("targets")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|targets| targets.len() > 1);
    compact_result_arrays(value, multi_target);
    let status = value.get("status").cloned().unwrap_or_else(|| {
        match value
            .get("symbol_found")
            .and_then(serde_json::Value::as_bool)
        {
            Some(false) => serde_json::json!("not_found"),
            _ => serde_json::json!("ok"),
        }
    });
    let mut compact = serde_json::Map::new();
    compact.insert("status".into(), status);
    for key in ["total_exact", "shown", "omitted", "truncated", "expand"] {
        if let Some(field) = value.get(key).cloned() {
            compact.insert(key.into(), field);
        }
    }
    if multi_target {
        if let Some(targets) = value.get("targets").cloned() {
            compact.insert("targets".into(), targets);
        }
    }
    for key in [
        "suggestions",
        "next",
        "warning",
        "hits",
        "unresolved_receivers",
        "unresolved_factory_receivers",
        "unresolved_factory_total",
        "unresolved_factory_omitted",
        "unresolved_factory_truncated",
        "callees_incomplete",
        "callers_incomplete",
        "unresolved_omitted",
        "unresolved_truncated",
    ] {
        if let Some(field) = value.get(key).cloned() {
            compact.insert(key.into(), field);
        }
    }
    *value = serde_json::Value::Object(compact);
}

#[cfg(test)]
mod factory_diagnostic_compaction_tests {
    #[test]
    fn compact_callees_preserves_factory_coverage_and_budget() {
        let rows = serde_json::json!([{"file": "src/leaf.rs", "line": 2, "method": "upsert"}]);
        let mut value = serde_json::json!({
            "symbol_found": true,
            "hits": [],
            "unresolved_factory_receivers": rows,
            "unresolved_factory_total": 45,
            "unresolved_factory_omitted": 44,
            "unresolved_factory_truncated": true,
            "callees_incomplete": true,
            "next": "greppy read leaf"
        });
        super::compact_nav_json(&mut value);
        assert_eq!(value["unresolved_factory_receivers"], rows);
        assert_eq!(value["unresolved_factory_total"], 45);
        assert_eq!(value["unresolved_factory_omitted"], 44);
        assert_eq!(value["unresolved_factory_truncated"], true);
        assert_eq!(value["callees_incomplete"], true);
        assert_eq!(value["next"], "greppy read leaf");

        let mut direct = serde_json::json!({"symbol_found": true, "hits": []});
        super::compact_nav_json(&mut direct);
        assert!(direct.get("callees_incomplete").is_none());
        assert!(direct.get("unresolved_factory_receivers").is_none());
    }
}

fn compact_search_symbol_json(value: &mut serde_json::Value) {
    compact_result_arrays(value, false);
    if let Some(hits) = value
        .get_mut("hits")
        .and_then(serde_json::Value::as_array_mut)
    {
        for hit in hits {
            if let Some(object) = hit.as_object_mut() {
                object.retain(|key, _| {
                    matches!(
                        key.as_str(),
                        "qualified_name"
                            | "file"
                            | "line"
                            | "start_line"
                            | "end_line"
                            | "source_available"
                    )
                });
            }
        }
    }
    let mut compact = serde_json::Map::new();
    for key in [
        "status",
        "total_exact",
        "shown",
        "omitted",
        "truncated",
        "warning",
        "hits",
        "suggestions",
        "next",
    ] {
        if let Some(field) = value.get(key).cloned() {
            compact.insert(key.into(), field);
        }
    }
    if value.get("status").and_then(serde_json::Value::as_str) != Some("ok") {
        if let Some(query) = value.get("query").cloned() {
            compact.insert("query".into(), query);
        }
    }
    if let Some(filters) = value
        .get("path_filters")
        .filter(|value| !json_value_is_empty(value))
    {
        compact.insert("path_filters".into(), filters.clone());
    }
    *value = serde_json::Value::Object(compact);
}

fn compact_read_json(value: &mut serde_json::Value) {
    compact_result_arrays(value, false);
    compact_result_row(value, false);
    let status = value
        .get("status")
        .cloned()
        .unwrap_or_else(|| serde_json::json!("ok"));
    let candidate_count = value
        .get("candidates")
        .and_then(serde_json::Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let hit_count = value
        .get("hits")
        .and_then(serde_json::Value::as_array)
        .map(Vec::len);
    let total_exact = value
        .get("total_exact")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or_else(|| match status.as_str() {
            Some("ok") => hit_count.unwrap_or(1) as u64,
            Some("ambiguous") => candidate_count as u64,
            _ => 0,
        });
    let shown = value
        .get("shown")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or_else(|| match status.as_str() {
            Some("ok") => hit_count.unwrap_or(1) as u64,
            Some("ambiguous") => candidate_count as u64,
            _ => 0,
        });
    let mut compact = serde_json::Map::new();
    compact.insert("status".into(), status);
    compact.insert("total_exact".into(), total_exact.into());
    compact.insert("shown".into(), shown.into());
    for key in [
        "qualified_name",
        "file",
        "line",
        "start_line",
        "end_line",
        "source",
        "handle",
        "hits",
        "candidates",
        "query",
        "warning",
    ] {
        if let Some(field) = value.get(key).filter(|value| !value.is_null()).cloned() {
            compact.insert(key.into(), field);
        }
    }
    // A proven coverage limitation is part of the answer, not bulk diagnostics.
    // Ordinary misses retain their existing compact payload.
    if value
        .get("unsupported_definition_coverage")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|coverage| !coverage.is_empty())
    {
        for key in [
            "lookup_scope",
            "unsupported_definition_coverage",
            "source_recovery",
        ] {
            if let Some(field) = value.get(key).filter(|value| !value.is_null()).cloned() {
                compact.insert(key.into(), field);
            }
        }
    }
    *value = serde_json::Value::Object(compact);
}

/// An answer from an index that is not current says so in a field a program
/// can test, whatever the command, beside any other warning it carries.
fn mark_stale_answer(value: &mut serde_json::Value) {
    let (Some(note), Some(object)) = (freshness::stale_answer_note(), value.as_object_mut()) else {
        return;
    };
    object.insert("stale_served".into(), true.into());
    let warning = match object.get("warning").and_then(serde_json::Value::as_str) {
        Some(other) if !other.contains(&note) => format!("{note}; {other}"),
        _ => note,
    };
    object.insert("warning".into(), warning.into());
}

fn compact_default_json_output(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    mark_stale_answer(&mut value);
    // File reads already emit a compact typed payload. Preserve their command,
    // file content and continuation/handle metadata across every JSON spelling.
    if matches!(
        value.get("command").and_then(serde_json::Value::as_str),
        Some("read-file" | "isolate")
    ) {
        let mut rendered = serde_json::to_vec_pretty(&value).ok()?;
        rendered.push(b'\n');
        return Some(rendered);
    }
    // Preparation refusals have no answer rows to compact. Preserve their
    // typed failure and exact root/store recovery even without --diagnostics.
    if matches!(
        value.get("status").and_then(serde_json::Value::as_str),
        Some("preparation_deferred" | "no_index" | "index_building" | "expand_handle_not_found")
    ) {
        let mut rendered = serde_json::to_vec_pretty(&value).ok()?;
        rendered.push(b'\n');
        return Some(rendered);
    }
    let command = value
        .get("command")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    if let Some(warning) = json_answer_warning(&value) {
        value["warning"] = warning.into();
    }
    match command.as_deref() {
        Some("who-calls" | "callees") => compact_nav_json(&mut value),
        Some("search-symbol") => compact_search_symbol_json(&mut value),
        Some("read") => compact_read_json(&mut value),
        _ => {
            compact_result_arrays(&mut value, true);
            if let Some(object) = value.as_object_mut() {
                for key in [
                    "command",
                    "project",
                    "fresh",
                    "freshness",
                    "provider_complete",
                    "incomplete_provider_count",
                    "incomplete_providers",
                    "discover_scope",
                    "discover_scope_env",
                    "elapsed_ms",
                    "ttl_hit",
                ] {
                    object.remove(key);
                }
                if object.get("omitted").and_then(serde_json::Value::as_u64) == Some(0) {
                    object.remove("omitted");
                }
                if object.get("truncated").and_then(serde_json::Value::as_bool) == Some(false) {
                    object.remove("truncated");
                }
                if object.get("all").and_then(serde_json::Value::as_bool) == Some(false) {
                    object.remove("all");
                }
                if object.get("path_filters").is_some_and(json_value_is_empty) {
                    object.remove("path_filters");
                }
                // `search-pattern` is the one legacy polymorphic search shape:
                // its stable smoke contract uses `command` to distinguish live
                // filesystem matches from the other search backends.
                if command.as_deref() == Some("search-pattern") {
                    object.insert("command".into(), serde_json::json!("search-pattern"));
                }
                if !object.contains_key("status")
                    && BUDGET_ARRAY_FIELDS
                        .iter()
                        .any(|key| object.contains_key(*key))
                {
                    object.insert("status".into(), serde_json::json!("ok"));
                }
            }
        }
    }
    if let Some(object) = value.as_object_mut() {
        if object.get("omitted").and_then(serde_json::Value::as_u64) == Some(0) {
            object.remove("omitted");
        }
        if object.get("truncated").and_then(serde_json::Value::as_bool) == Some(false) {
            object.remove("truncated");
        }
    }
    // Compaction keeps only the fields it knows; mark again on what it kept.
    mark_stale_answer(&mut value);
    let mut rendered = serde_json::to_vec_pretty(&value).ok()?;
    rendered.push(b'\n');
    Some(rendered)
}

fn budget_json_output(bytes: &[u8], spec: &OutputBudgetSpec) -> Option<Vec<u8>> {
    let mut value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    // A refused preparation has no result total or continuation to budget.
    // Never manufacture an exact empty answer from its absent result rows.
    if matches!(
        value.get("status").and_then(serde_json::Value::as_str),
        Some("preparation_deferred" | "no_index" | "index_building" | "expand_handle_not_found")
    ) {
        return Some(bytes.to_vec());
    }
    let available = result_item_count(&value);
    let confirmed_total = exact_result_total(&value, available, spec.offset);
    let uncertain_initial = value
        .get("unresolved_receivers")
        .and_then(serde_json::Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let uncertain_total = uncertain_initial
        + value
            .get("unresolved_omitted")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as usize;
    let uncertain_by_target: Vec<(String, usize)> = value
        .get("targets")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|target| {
            let symbol = target.get("symbol")?.as_str()?;
            if target
                .get("callers_incomplete")
                .and_then(serde_json::Value::as_bool)
                != Some(true)
            {
                return None;
            }
            let returned = value
                .get("unresolved_receivers")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter(|row| row.get("target").and_then(serde_json::Value::as_str) == Some(symbol))
                .count();
            Some((
                symbol.to_owned(),
                returned
                    + target
                        .get("unresolved_omitted")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0) as usize,
            ))
        })
        .collect();
    let total = confirmed_total.saturating_add(uncertain_total);
    // Navigation producers already select the uncertain page at this offset;
    // only their retained confirmed prefix is skipped here.
    skip_result_items(&mut value, spec.offset);

    loop {
        if value
            .get("callers_incomplete")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            let retained = value
                .get("unresolved_receivers")
                .and_then(serde_json::Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            value["unresolved_omitted"] = uncertain_total.saturating_sub(retained).into();
            value["unresolved_truncated"] = (retained < uncertain_total).into();
        }
        for (symbol, initial_total) in &uncertain_by_target {
            let retained = value
                .get("unresolved_receivers")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter(|row| {
                    row.get("target").and_then(serde_json::Value::as_str) == Some(symbol.as_str())
                })
                .count();
            if let Some(targets) = value
                .get_mut("targets")
                .and_then(serde_json::Value::as_array_mut)
            {
                for target in targets {
                    if target.get("symbol").and_then(serde_json::Value::as_str)
                        == Some(symbol.as_str())
                    {
                        target["unresolved_omitted"] =
                            initial_total.saturating_sub(retained).into();
                        target["unresolved_truncated"] = (retained < *initial_total).into();
                    }
                }
            }
        }
        let shown = result_item_count(&value);
        let end = spec.offset.saturating_add(shown).min(total);
        let truncated = end < total;
        value["total"] = total.into();
        value["offset"] = spec.offset.into();
        value["shown"] = shown.into();
        value["omitted"] = total.saturating_sub(end).into();
        value["truncated"] = truncated.into();
        if truncated {
            value["try"] = retry_with_offset(spec.command, end).into();
        }
        let mut rendered = serde_json::to_vec(&value).ok()?;
        rendered.push(b'\n');
        if spec
            .max_bytes
            .is_none_or(|max_bytes| rendered.len() <= max_bytes)
        {
            return Some(rendered);
        }
        if result_item_count(&value) > 1 {
            pop_result_item(&mut value);
            continue;
        }
        // Progress guarantee: a budget too small for even one full row must
        // not shrink the answer to zero rows with a same-offset retry — that
        // offer would loop forever delivering nothing. The last row sheds its
        // heavy optional fields instead; only when fully slimmed and still
        // over budget does it ship as-is.
        if !slim_last_result_item(&mut value) {
            return Some(rendered);
        }
    }
}

/// One degrade step on the sole remaining result row: drop the heaviest
/// optional field present. Returns false when nothing is left to shed.
fn slim_last_result_item(value: &mut serde_json::Value) -> bool {
    let Some(items) = value
        .get_mut("hits")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return false;
    };
    let Some(row) = items.first_mut().and_then(|row| row.as_object_mut()) else {
        return false;
    };
    for heavy in ["handle", "source", "snippet"] {
        if row.remove(heavy).is_some() {
            return true;
        }
    }
    if let Some(matches) = row
        .get_mut("matches")
        .and_then(serde_json::Value::as_array_mut)
    {
        if matches.len() > 1 {
            matches.truncate(1);
            return true;
        }
    }
    false
}

fn text_line_is_priority(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.is_empty()
        || trimmed.starts_with("diagnosis:")
        || trimmed.starts_with("status:")
        || trimmed.starts_with("next_steps:")
        || trimmed.starts_with("try:")
        || trimmed.starts_with("usage:")
        || trimmed.starts_with("suggestion:")
        || trimmed.starts_with("hint:")
        || trimmed.starts_with("query_interpreted_as:")
        || trimmed.starts_with("path_filters:")
        || trimmed.starts_with("expand:")
        || trimmed.starts_with("— ")
        || trimmed.starts_with("… ")
        || trimmed.starts_with("(no ")
        || trimmed.starts_with("read:")
        || trimmed.starts_with("-- ")
        || trimmed.starts_with("unresolved textual candidates:")
        || trimmed.starts_with("unresolved receiver:")
        || trimmed.starts_with("no resolved callers")
}

fn budget_nav_text_output(
    bytes: &[u8],
    spec: &OutputBudgetSpec,
    mut window: NavTextWindow,
) -> Vec<u8> {
    window.rows.sort_by_key(|row| row.0);
    let mut keep = window.rows.len();
    loop {
        let mut removed = window.rows[keep..].to_vec();
        removed.sort_by_key(|row| row.1);
        let mut rendered = Vec::new();
        let mut cursor = 0;
        for (_, start, end) in removed {
            rendered.extend_from_slice(&bytes[cursor..start]);
            cursor = end;
        }
        rendered.extend_from_slice(&bytes[cursor..]);
        let next = window.offset.min(window.total).saturating_add(keep);
        let truncated = next < window.total;
        if truncated || window.offset > 0 {
            rendered.extend_from_slice(
                format!(
                    "\nshown: {keep}\ntotal: {}\noffset: {}\ntruncated: {truncated}\n",
                    window.total, window.offset
                )
                .as_bytes(),
            );
            if truncated {
                rendered.extend_from_slice(
                    format!("try: {}\n", retry_with_offset(spec.command, next)).as_bytes(),
                );
            }
        }
        // Keep one complete caller block even when the byte budget is too
        // small, so continuation advances instead of retrying the same row.
        if spec.max_bytes.is_none_or(|max| rendered.len() <= max) || keep <= 1 {
            return rendered;
        }
        keep -= 1;
    }
}

fn budget_text_output(bytes: &[u8], spec: &OutputBudgetSpec, _exit_code: u8) -> Vec<u8> {
    if let Some(window) = NAV_TEXT_WINDOW.with(|window| window.borrow_mut().take()) {
        return budget_nav_text_output(bytes, spec, window);
    }
    let text = String::from_utf8_lossy(bytes);
    let mut priority = Vec::new();
    let mut content = Vec::new();
    for line in text.lines() {
        if text_line_is_priority(line) {
            priority.push(line.to_string());
        } else {
            content.push(line.to_string());
        }
    }
    let total = content.len();
    let start = spec.offset.min(total);
    let mut selected = content[start..].to_vec();
    loop {
        let end = start.saturating_add(selected.len());
        let truncated = end < total;
        let mut lines = priority.clone();
        if truncated || spec.offset > 0 {
            lines.push(format!("truncated: {truncated}"));
            lines.push(format!("total: {total}"));
            lines.push(format!("offset: {}", spec.offset));
            if truncated {
                lines.push(format!("try: {}", retry_with_offset(spec.command, end)));
            }
        }
        lines.extend(selected.iter().cloned());
        let rendered = format!("{}\n", lines.join("\n")).into_bytes();
        if spec
            .max_bytes
            .is_none_or(|max_bytes| rendered.len() <= max_bytes)
        {
            return rendered;
        }
        if selected.pop().is_none() {
            return hard_cap_text_output(rendered, spec.max_bytes.unwrap_or(usize::MAX));
        }
    }
}

fn hard_cap_text_output(mut rendered: Vec<u8>, max_bytes: usize) -> Vec<u8> {
    if rendered.len() <= max_bytes {
        return rendered;
    }
    let mut end = max_bytes;
    while end > 0 && std::str::from_utf8(&rendered[..end]).is_err() {
        end -= 1;
    }
    rendered.truncate(end);
    rendered
}

/// Translate a `Result<i32>` into the actual exit code we should return.
/// Errors get the documented code; OK keeps its inner i32.
///
/// Defect D5: this used to map every `Err` to an exit code while printing
/// NOTHING — an agent saw a bare non-zero exit with empty stdout/stderr
/// and no hint of what went wrong. Every error now prints its message and
/// its source chain to stderr before the exit code is returned. (A few
/// paths, e.g. the missing-index diagnostic, already print a targeted
/// hint before returning `Err`; the summary line here may then repeat the
/// message — acceptable redundancy versus silent failure.)
pub fn dispatch_to_code(cli: Cli) -> u8 {
    let preparation_json = command_requests_json(cli.command.as_ref())
        || matches!(cli.command, Some(Command::WhereAmI { json: true }));
    let _web_output_budget = match cli.command.as_ref() {
        Some(Command::Web { .. }) => Some(web::human_output_budget(cli.max_bytes)),
        _ => None,
    };
    let budget = output_budget_spec(&cli);
    let compact_json = compact_default_json_requested(&cli);
    if budget.is_some() || compact_json {
        begin_output_capture();
    }
    let code = match dispatch(cli) {
        Ok(code) => code.clamp(0, 255) as u8,
        Err(Error::AdmissionDeferred { root, detail }) if preparation_json => {
            println!(
                "{}",
                unprepared_index_json(
                    &root,
                    &detail,
                    "preparation_deferred",
                    "admission_deferred",
                    "Retry the original command when host capacity is available; no index work started and no query results were served.",
                )
            );
            EXIT_TEMPFAIL
        }
        Err(Error::NoIndex { root, detail }) if preparation_json => {
            println!(
                "{}",
                unprepared_index_json(
                    &root,
                    &detail,
                    "no_index",
                    "no_index",
                    "Run `greppy index .` in this checkout, then repeat the command; no index work started and no query results were served.",
                )
            );
            EXIT_TEMPFAIL
        }
        Err(Error::IndexBuilding { root, detail }) if preparation_json => {
            println!(
                "{}",
                unprepared_index_json(
                    &root,
                    &detail,
                    "index_building",
                    "still_building",
                    "Retry the original command; the index is being built in the background and no query results were served.",
                )
            );
            EXIT_TEMPFAIL
        }
        Err(e) => {
            eprintln!("greppy: {e}");
            let mut source = std::error::Error::source(&e);
            while let Some(cause) = source {
                eprintln!("  caused by: {cause}");
                source = cause.source();
            }
            error_exit_code(&e)
        }
    };
    if budget.is_some() || compact_json {
        finish_output_capture(budget.as_ref(), compact_json, code);
    }
    code
}

/// What a `--json` caller reads when the command could not answer because
/// the index is not ready: `index.published` says whether one exists at all.
fn unprepared_index_json(
    root: &std::path::Path,
    detail: &str,
    status: &str,
    failure_kind: &str,
    next: &str,
) -> serde_json::Value {
    let diagnostics = index_status_command_for_root(root);
    let published = freshness::published_graph_generation(root).unwrap_or(0) > 0;
    let state = match failure_kind {
        "no_index" => "cold",
        "still_building" => "refreshing",
        _ => "failed",
    };
    serde_json::json!({
        "status": status,
        "fresh": false,
        "complete": false,
        "index": { "published": published },
        "freshness": {
            "state": state,
            "fresh": false,
            "root_path": root,
            "preparation_failure_kind": failure_kind,
            "preparation_error": detail,
            "diagnostics_command": diagnostics,
        },
        "next": {
            "action": "retry_original_command",
            "message": next,
            "diagnostics_command": diagnostics,
        },
    })
}

fn error_exit_code(error: &Error) -> u8 {
    match error {
        Error::NotImplemented { .. } | Error::OutOfScope { .. } => EXIT_NOT_IMPLEMENTED,
        Error::Invalid(_) => EXIT_USAGE,
        Error::Lock(_)
        | Error::AdmissionDeferred { .. }
        | Error::IndexBuilding { .. }
        | Error::NoIndex { .. } => EXIT_TEMPFAIL,
        _ => EXIT_IO,
    }
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;

#[cfg(test)]
mod piped_text_target_tests {
    use super::piped_text_target;

    #[test]
    fn result_rows_become_file_qualified_symbols() {
        assert_eq!(
            piped_text_target(
                "caddyconfig/caddyfile/parse.go:741  parser::blockTokens \u{2014} parses tokens"
            )
            .as_deref(),
            Some("caddyconfig/caddyfile/parse.go::parser::blockTokens")
        );
        assert_eq!(
            piped_text_target("cli.py:1  parse_args  function").as_deref(),
            Some("cli.py::parse_args")
        );
        assert_eq!(
            piped_text_target("src/lib.rs:12").as_deref(),
            Some("src/lib.rs:12")
        );
        assert_eq!(piped_text_target("my_func").as_deref(), Some("my_func"));
    }

    #[test]
    fn hints_headers_and_footers_carry_no_target() {
        for line in [
            "    parses a caddyfile dispenser",
            "status: no_match",
            "Expand: greppy expand 1a2b",
            "next: retry",
            "",
        ] {
            assert_eq!(piped_text_target(line), None, "{line:?}");
        }
    }
}
