//! Training-free `bash-smart`: byte-preserving command capture, mechanical
//! diagnostic blocks, regex lifts, skeletons, arithmetic repetition collapse,
//! optional embedding novelty, and hash-guarded paged expansion.

use super::*;
use greppy_indexer::CodeEmbeddingProvider;
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
#[cfg(unix)]
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::LazyLock;

#[path = "bash_smart_preview.rs"]
mod preview;

const SHORT_TOTAL_LINES: usize = 80;
const STDERR_VERBATIM_LINES: usize = 40;
const HEAD_LINES: usize = 20;
const SUCCESS_TAIL_LINES: usize = 30;
const FAILURE_TAIL_LINES: usize = 60;
const EXPAND_PAGE_LINES: usize = 400;
const EXPAND_TEXT_METADATA_RESERVE: usize = 1024;
const EXPAND_JSON_METADATA_RESERVE: usize = 2048;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ExpandWindow {
    pub offset: usize,
    pub limit: Option<usize>,
    pub max_bytes: Option<usize>,
}
fn expand_retry_command(
    id: &str,
    window: ExpandWindow,
    json: bool,
    offset: Option<usize>,
) -> String {
    let mut command = format!("greppy expand {id}");
    if json {
        command.push_str(" --json");
    }
    if let Some(offset) = offset {
        command.push_str(&format!(" --offset {offset}"));
    }
    if let Some(limit) = window.limit {
        command.push_str(&format!(" --limit {limit}"));
    }
    if let Some(max_bytes) = window.max_bytes {
        command.push_str(&format!(" --max-bytes {max_bytes}"));
    }
    command
}

const EMBED_BATCH_LINES: usize = 16;
const NOVELTY_TOP_K: usize = 3;
const NOVELTY_DISTANCE_FLOOR: f32 = 0.12;
const PACK_SCHEMA_VERSION: u64 = 1;
const PACK_HEAD_BYTES: u64 = 32 * 1024 * 1024;
const PACK_TAIL_BYTES: u64 = 32 * 1024 * 1024;
const INITIAL_HEARTBEAT_MS: u64 = 15_000;
const HEARTBEAT_INTERVAL_MS: u64 = 60_000;
// Normalize terminal styling only for classification. Raw capture and rendered
// diagnostic bytes remain unchanged, including escapes and non-UTF-8 paths.
static ANSI_SGR_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(r"(?-u)\x1b\[[0-9;:]*m").expect("bash-smart ANSI styling regex")
});
static OXC_RULE_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(
        r"(?-u)^[\t ]*(\xE2\x9A\xA0(?:\xEF\xB8\x8F)?|\xC3\x97)[\t ]+[A-Za-z][A-Za-z0-9_/-]*\([A-Za-z0-9_@./-]+\):(?:[\t ]|$)",
    ).expect("bash-smart Oxc rule regex")
});
static OXC_SUMMARY_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(
        r"(?-u)^[\t ]*Found[\t ]+([0-9]+)[\t ]+errors?[\t ]+and[\t ]+([0-9]+)[\t ]+warnings?(?:\.|[\t ]+in[\t ]+[0-9]+[\t ]+files?(?:[\t ]+\([^\r\n)]*\))?\.?)?[\t ]*$",
    ).expect("bash-smart Oxc summary regex")
});
#[cfg(unix)]
const SIGNAL_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

static PATH_TEMPLATE_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"(?x)(?:[A-Za-z]:[\\/]|\.{0,2}/|/)[^\s`'\"]+"#)
        .expect("bash-smart path template regex")
});
static HEX_TEMPLATE_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)\b(?:0x)?[0-9a-f]{6,}\b").expect("bash-smart hex template regex")
});
static DIGITS_TEMPLATE_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\d+").expect("bash-smart digits template regex"));
static ERROR_MARKER_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    // Fatal severity requires a diagnostic header separator, like error: above.
    // Wrapped help prose such as "fatal errors" is not a diagnostic.
    regex::bytes::Regex::new(
        r"(?i-u)^[\t ]*(?:error(?:\[[a-z0-9_-]+\])?:(?:[\t ]|$)|error[\t ]+[a-z][a-z_-]*[0-9]+:(?:[\t ]|$)|error[\t ]*$|fatal(?:[\t ]+error)?:(?:[\t ]|$)|fatal[\t ]+error[\t ]+[a-z][a-z_-]*[0-9]+:(?:[\t ]|$)|fatal[\t ]*$|panic(?:ked)?(?:[^a-z0-9_!(]|$)|FAIL(?:ED)?\b|Traceback|Exception\b|(?:Syntax|Type|Reference|Range|URI|Eval|Aggregate|Internal)Error:(?:[\t ]|$)|AssertionError\b|assert(?:ion)?(?:[\t ]+.*)?[\t ]+(?:failed|error)\b|E:|[0-9]+:[0-9]+[\t ]+error[\t ]+|test .+ \.\.\. FAILED\b|thread .+ panicked at\b)",
    )
    .expect("bash-smart error marker regex")
});
// Node's diagnostic reporter emits `fail 0` even for an entirely green run.
// Only the complete zero counter is exempt; positive counts and failure
// messages that merely start with zero remain diagnostic blocks.
static ZERO_FAILURE_COUNT_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(r"(?i-u)^[\t ]*fail(?:ed)?[\t ]+0[\t ]*$")
        .expect("bash-smart zero failure count regex")
});

// aapt `dump xmltree` uses E for an XML element, not an error. Exempt
// only its complete element/name/numeric-line record; ordinary E: failures
// (including appended diagnostic text) must still start an error block.
static AAPT_XML_ELEMENT_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(
        r"(?-u)^[\t ]*E:[\t ]+[A-Za-z_][A-Za-z0-9_.:-]*[\t ]+\(line=[0-9]+\)[\t ]*$",
    )
    .expect("bash-smart aapt XML element regex")
});

// A Rust struct field initializer printed by source-review commands is data,
// even when its field is named `error`. Exempt only the complete initializer
// header with an uppercase type name; diagnostic prose remains eligible.
static RUST_ERROR_FIELD_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(
        r"(?-u)^[\t ]*error:[\t ]+(?:[A-Za-z_][A-Za-z0-9_]*::)*[A-Z][A-Za-z0-9_]*[\t ]+\{[\t ]*$",
    )
    .expect("bash-smart Rust error field regex")
});

// A `warn!(..)` macro or `warn(..)` call at the start of a line is source
// code (e.g. a `git diff` context line), not an emitted warning.
static WARNING_MARKER_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(
        r"(?i-u)^[\t ]*(?:warn(?:ing)?(?:[^a-z0-9_!(]|$)|deprecat|note:|[0-9]+:[0-9]+[\t ]+warning[\t ]+)",
    )
    .expect("bash-smart warning marker regex")
});
// Cargo follows emitted warning diagnostics with a crate-level recap. It is
// useful when the underlying diagnostics are absent, but counting both makes
// one compiler warning look like two bash-smart warning blocks.
static CARGO_WARNING_SUMMARY_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(
        r"(?-u)^[\t ]*warning:[\t ]+`[^`\r\n]+`(?:[\t ]+\([^\r\n)]*\))?[\t ]+generated[\t ]+([0-9]+)[\t ]+warnings?(?:[\t ]+\(run[\t ][^\r\n]*\))?[\t ]*$",
    )
    .expect("bash-smart Cargo warning summary regex")
});
// Unittest `FAILED (failures=N, errors=M)` and pytest's `= N failed …` banner
// restate blocks already counted. They are recaps, like Cargo's warning summary.
static UNITTEST_FAILED_RECAP_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(r"(?i-u)^[\t ]*FAILED[\t ]+\(([^)\r\n]*)\)[\t ]*$")
        .expect("bash-smart unittest failure recap regex")
});
static PYTEST_FAILED_RECAP_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(r"(?i-u)^[\t ]*=+[\t ]*([0-9]+)[\t ]+failed\b[^\r\n]*=+[\t ]*$")
        .expect("bash-smart pytest failure recap regex")
});
// A lone success status is not a diagnostic. Test-status lines are highlighted
// only when they carry a failure marker (`FAILED`, `FAIL:`); `ok` / `PASS` do not.
static SUCCESS_STATUS_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(
        r"(?i-u)^[\t ]*(?:ok|pass(?:ed)?)[\t ]*$|^[\t ]*test\b[^\r\n]*\.\.\.[\t ]+ok[\t ]*$|^[\t ]*ok[\t ]+\S",
    )
    .expect("bash-smart success status regex")
});
// Column-0 Python `*Error:` / `*Exception:` that ends a traceback. Case-sensitive
// so a lowercase `error:` diagnostic and an uppercase `ERROR:` header stay distinct.
static EXCEPTION_TERMINATOR_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(
        r"(?-u)^(?:[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*)?(?:Error|Exception):(?:[\t ]|$)",
    )
    .expect("bash-smart exception terminator regex")
});
// tsc/tsgo place the source location before the severity, unlike Rust's
// leading `error:`. Require a numeric location and TS code, not arbitrary
// prose containing the word "error". Match both plain compiler layouts.
static TYPESCRIPT_DIAGNOSTIC_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(
        r"(?i-u)^[^\r\n]+(?:\([0-9]+,[0-9]+\):|:[0-9]+:[0-9]+[\t ]+-)[\t ]+(error|warning)[\t ]+TS[0-9]+:",
    )
    .expect("bash-smart TypeScript diagnostic regex")
});
// LLD executable names may carry a distribution version suffix. Require the
// complete linker/severity header, not prose that merely mentions a failure.
static LLD_DIAGNOSTIC_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(r"(?-u)^[\t ]*ld\.lld(?:-[0-9]+)?:[\t ]+(error|warning):(?:[\t ]|$)")
        .expect("bash-smart LLD diagnostic regex")
});
// CMake headers end in a colon, optionally with an at/in source location.
// Requiring the terminator avoids counting prose mentioning CMake warnings.
static CMAKE_DIAGNOSTIC_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(
        r"(?-u)^[\t ]*CMake (Error|Warning)(?: \(dev\))?(?::| (?:at|in) [^\r\n]+:)[\t ]*$",
    )
    .expect("bash-smart CMake diagnostic regex")
});

// GCC/Clang put a numeric file location before the severity. Keep the
// classifier byte-oriented (paths need not be UTF-8) and require the complete
// location/severity syntax rather than promoting arbitrary stderr prose.
// Linters can add a rule identifier, e.g. `error t3code(namespace-node-imports):`.
static SOURCE_DIAGNOSTIC_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(
        r"(?i-u)^[^\r\n]+:[0-9]+(?::[0-9]+)?:[\t ]+(fatal[\t ]+error|error|warning)(?:[\t ]+[a-z0-9_@][a-z0-9_@./-]*(?:\([a-z0-9_@./-]+\))?)?:(?:[\t ]|$)",
    )
    .expect("bash-smart source diagnostic regex")
});
// Python prefixes warnings with a source and line followed by the warning
// category (`SyntaxWarning`, `DeprecationWarning`, ...). Treat the complete
// diagnostic shape as a warning without promoting prose that merely contains
// a `Warning` class name.
static PYTHON_WARNING_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(
        r"^[^\r\n]+:[0-9]+(?::[0-9]+)?:[\t ]+(?:[A-Za-z_][A-Za-z0-9_]*)?Warning:(?:[\t ]|$)",
    )
    .expect("bash-smart Python warning regex")
});

// Node adds a space before bracketed error codes and prefixes warnings with
// its PID. Require those complete headers rather than arbitrary Node prose.
static NODE_ERROR_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(
        r"^[\t ]*(?:Error|TypeError|RangeError|SyntaxError|ReferenceError|URIError|EvalError|AggregateError|InternalError)[\t ]+\[ERR_[A-Z0-9_]+\]:(?:[\t ]|$)",
    )
    .expect("bash-smart Node error regex")
});
static NODE_WARNING_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(
        r"^[\t ]*\(node:[0-9]+\)[\t ]+(?:\[[A-Z][A-Z0-9_]*\][\t ]+)?[A-Za-z]*Warning:(?:[\t ]|$)",
    )
    .expect("bash-smart Node warning regex")
});

fn heartbeat_tail(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(std::io::SeekFrom::Start(len.saturating_sub(4096)))
        .ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let mut shown: String = line.chars().take(240).collect();
    if line.chars().count() > 240 {
        shown.push('…');
    }
    Some(shown)
}

#[cfg(unix)]
static PENDING_SIGNAL: AtomicI32 = AtomicI32::new(0);

#[derive(Clone, Copy)]
struct RawLine<'a> {
    content: &'a [u8],
    raw: &'a [u8],
}

#[derive(Debug, Clone)]
struct CollapseGroup {
    start: usize,
    end: usize,
    representative: Vec<u8>,
    template: String,
}

impl CollapseGroup {
    fn count(&self) -> usize {
        self.end - self.start + 1
    }
}

#[derive(Debug, Clone)]
struct LiftedLine {
    line: usize,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputStream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Error,
    Warning,
}

#[derive(Debug, Clone)]
struct AnswerLine {
    stream: OutputStream,
    line: usize,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
struct DiagnosticBlock {
    kind: BlockKind,
    lines: Vec<AnswerLine>,
}

#[derive(Debug, Clone)]
struct MatchGroup {
    representative: AnswerLine,
    count: usize,
}

#[derive(Clone)]
struct StoredRaw {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    content_sha256: String,
    payload: serde_json::Value,
}

#[cfg(unix)]
extern "C" fn record_signal(signal: libc::c_int) {
    let _ = PENDING_SIGNAL.compare_exchange(0, signal, Ordering::Relaxed, Ordering::Relaxed);
}

#[cfg(unix)]
struct SignalGuard {
    previous_int: libc::sighandler_t,
    previous_term: libc::sighandler_t,
}

#[cfg(unix)]
impl SignalGuard {
    fn install() -> std::io::Result<Self> {
        PENDING_SIGNAL.store(0, Ordering::Relaxed);
        let handler = record_signal as *const () as libc::sighandler_t;
        let previous_int = unsafe { libc::signal(libc::SIGINT, handler) };
        if previous_int == libc::SIG_ERR {
            return Err(std::io::Error::last_os_error());
        }
        let previous_term = unsafe { libc::signal(libc::SIGTERM, handler) };
        if previous_term == libc::SIG_ERR {
            let error = std::io::Error::last_os_error();
            unsafe {
                libc::signal(libc::SIGINT, previous_int);
            }
            return Err(error);
        }
        Ok(Self {
            previous_int,
            previous_term,
        })
    }

    fn take() -> Option<i32> {
        match PENDING_SIGNAL.swap(0, Ordering::Relaxed) {
            0 => None,
            signal => Some(signal),
        }
    }
}

#[cfg(unix)]
impl Drop for SignalGuard {
    fn drop(&mut self) {
        unsafe {
            libc::signal(libc::SIGINT, self.previous_int);
            libc::signal(libc::SIGTERM, self.previous_term);
        }
        PENDING_SIGNAL.store(0, Ordering::Relaxed);
    }
}

pub(crate) fn run(argv: &[String], regexes: &[String], root: Option<&str>) -> Result<i32> {
    if argv.is_empty() {
        return Err(Error::Invalid(
            "bash-smart requires a command after `--`".into(),
        ));
    }
    let matchers = compile_matchers(regexes)?;

    #[cfg(unix)]
    let _signal_guard = SignalGuard::install()
        .map_err(|error| Error::io("install bash-smart signal handlers", error))?;

    // Open the pack namespace before spawning: both pipe-drainer threads write
    // straight into this directory while the child runs. The completed output
    // is never accumulated by `Command::output`, and stdout cannot block stderr
    // (or vice versa) at the kernel pipe limit.
    let store = match open_pack_store(root) {
        Ok(store) => Some(store),
        Err(Error::Lock(_)) => {
            eprintln!(
                "bash-smart: index writer active; command execution continues without expansion storage; long output stays compact with raw-log paths instead of expand IDs"
            );
            None
        }
        Err(_) => None,
    };
    let spool_dir = spool_dir()?;
    let token = spool_token();
    let stdout_path = spool_dir.join(format!("{token}.stdout"));
    let stderr_path = spool_dir.join(format!("{token}.stderr"));
    let stdout_times = spool_dir.join(format!("{token}.stdout.times"));
    let stderr_times = spool_dir.join(format!("{token}.stderr.times"));

    let mut command = command_for_argv(argv)?;
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    // A private completion channel belongs to the enclosing edit verifier.
    // Never leak it to the arbitrary project test command or nested greppy calls.
    command.env_remove("GREPPY_INTERNAL_VERIFY_STATUS_PATH");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let exit_code = if error.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            };
            let mut stdout = std::io::stdout().lock();
            let _ = writeln!(stdout, "{}", verdict_line(exit_code, 0, 0, None));
            let _ = stdout.flush();
            let _ = writeln!(
                std::io::stderr(),
                "bash-smart: failed to run {}: {error}",
                argv[0]
            );
            return Ok(exit_code);
        }
    };
    let stdout = child.stdout.take().expect("piped child stdout");
    let stderr = child.stderr.take().expect("piped child stderr");
    let stdout_thread = spawn_drain(stdout, stdout_path.clone(), stdout_times.clone());
    let stderr_thread = spawn_drain(stderr, stderr_path.clone(), stderr_times.clone());

    let timeout_ms = std::env::var("GREPPY_BASH_SMART_TIMEOUT_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|value| *value > 0);
    let heartbeat_override_ms = std::env::var("GREPPY_BASH_SMART_HEARTBEAT_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|value| *value > 0);
    let heartbeat_interval =
        std::time::Duration::from_millis(heartbeat_override_ms.unwrap_or(HEARTBEAT_INTERVAL_MS));
    let mut next_heartbeat =
        std::time::Duration::from_millis(heartbeat_override_ms.unwrap_or(INITIAL_HEARTBEAT_MS));
    let started = std::time::Instant::now();
    let mut timed_out = false;
    #[cfg(unix)]
    let mut forwarded_signal = None;
    #[cfg(not(unix))]
    let forwarded_signal: Option<i32> = None;
    let status = loop {
        #[cfg(unix)]
        if let Some(signal) = SignalGuard::take() {
            forwarded_signal = Some(signal);
            break wait_after_forwarded_signal(&mut child, signal)
                .map_err(|error| Error::io("wait for interrupted bash-smart command", error))?;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if stdout_thread.is_finished() && stderr_thread.is_finished() {
                    break status;
                }
            }
            Ok(None) => {}
            Err(error) => return Err(Error::io("wait for bash-smart command", error)),
        }
        // Descendants may retain output pipes after the leader exits. Keep
        // deadline and signal handling alive until both drainers are done.
        {
            let elapsed = started.elapsed();
            if elapsed >= next_heartbeat {
                let latest = heartbeat_tail(&stderr_path).or_else(|| heartbeat_tail(&stdout_path));
                if let Some(latest) = latest {
                    eprintln!(
                            "bash-smart: still waiting for the command (pid={}, elapsed={}s); the result follows when it exits; latest child output: {latest}",
                            child.id(),
                            elapsed.as_secs()
                        );
                } else {
                    eprintln!(
                            "bash-smart: still waiting for the command (pid={}, elapsed={}s); the result follows when it exits",
                            child.id(),
                            elapsed.as_secs()
                        );
                }
                next_heartbeat = next_heartbeat.saturating_add(heartbeat_interval);
            }
            if timeout_ms.is_some_and(|limit| started.elapsed().as_millis() >= limit as u128) {
                timed_out = true;
                kill_child_tree(&mut child);
                break child
                    .wait()
                    .map_err(|error| Error::io("wait for timed-out bash-smart command", error))?;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    let capture_end_micros = started.elapsed().as_micros();
    let stdout_capture = join_drain(stdout_thread, "stdout")?;
    let stderr_capture = join_drain(stderr_thread, "stderr")?;
    let timeout_stdout_line = timed_out
        .then(|| line_before_largest_gap(&stdout_capture.timestamps_path, capture_end_micros))
        .flatten();
    let timeout_stderr_line = timed_out
        .then(|| line_before_largest_gap(&stderr_capture.timestamps_path, capture_end_micros))
        .flatten();
    let exit_code = forwarded_signal
        .map(|signal| 128 + signal)
        .unwrap_or_else(|| {
            if timed_out && status.success() {
                137
            } else {
                child_exit_code(&status)
            }
        });
    let raw = StoredRaw::from_capture(stdout_capture, stderr_capture)?;
    let stdout_lines = split_lines(&raw.stdout);
    let stderr_lines = split_lines(&raw.stderr);
    let blocks = detect_blocks(&stdout_lines, &stderr_lines);
    let matches = collect_matches(&stdout_lines, &stderr_lines, &matchers);
    let (error_count, warning_count) = diagnostic_counts(&blocks);
    let annotation = termination_annotation(timed_out, forwarded_signal, &status);
    let interrupted = timed_out || forwarded_signal.is_some() || status.code().is_none();
    let short = stdout_lines.len() + stderr_lines.len() <= SHORT_TOTAL_LINES;
    // Unfolded short output already contains every diagnostic and -e match.
    // Keep its stream and bytes intact instead of printing those lines twice.
    // Interrupted output still uses the diagnostic prefix and recovery pack.
    let verbatim_short = short && !interrupted;
    if short {
        let lines = stdout_lines.iter().chain(&stderr_lines);
        preview::fit_lines(lines.map(|line| line.raw.len()));
    }
    render_answer_prefix(
        &stdout_lines,
        &stderr_lines,
        if verbatim_short { &[] } else { &blocks },
        if verbatim_short { &[] } else { &matches },
        &verdict_line(exit_code, error_count, warning_count, annotation.as_deref()),
    );
    // A line-count threshold alone does not bound a minified source or data
    // URL stack. Preview such lines in every default display path, but retain
    // the original spool and make recovery explicit, even without SQLite.
    for (stream, lines) in [("stdout", &stdout_lines), ("stderr", &stderr_lines)] {
        if lines.iter().any(|line| preview::oversized(line.raw)) {
            if let Some(path) = raw.payload[stream]["path"].as_str() {
                let _ = writeln!(
                    std::io::stdout().lock(),
                    "bash-smart: oversized {stream} lines are previews; raw log {path:?}; read with greppy read-file"
                );
            }
        }
    }

    let project = project_for(root).unwrap_or_else(|_| "bash-smart".into());
    let query = argv_for_metadata(argv);
    // Kills and timeouts always receive an id, even when the partial wall is
    // short. Normal short output is printed verbatim and is not retained, so no
    // expand id is shown for it. Oversized individual lines are previews with
    // raw-log recovery.
    // Every completed capture publishes the private verifier status, including
    // the short-output fast path below. The project child never receives it.
    if let Some(path) = std::env::var_os("GREPPY_INTERNAL_VERIFY_STATUS_PATH") {
        let path = std::path::PathBuf::from(path);
        if !path.is_absolute() {
            return Err(Error::Invalid(
                "private verifier status path must be absolute".into(),
            ));
        }
        let data = serde_json::to_vec(&serde_json::json!({
            "schema": "greppy.bash-smart.verify-status.v1",
            "runner_pid": std::process::id(),
            "timed_out": timed_out,
            "elapsed_ms": started.elapsed().as_millis(),
            "exit_code": exit_code,
        }))
        .map_err(|error| Error::Invalid(format!("encode verifier completion: {error}")))?;
        greppy_core::cache::atomic_write(&path, &data)
            .map_err(|error| Error::io("write verifier completion", error))?;
    }
    if verbatim_short {
        write_stream(false, &raw.stdout);
        write_stream(true, &raw.stderr);
        return Ok(exit_code);
    }

    // Empty streams never fold: an empty stdout used to print
    // `… partial output — greppy expand ID` and retain a 0-byte capture.
    let stdout_folded = !stdout_lines.is_empty() && (!short || interrupted);
    let stderr_folded =
        !stderr_lines.is_empty() && (stderr_lines.len() > STDERR_VERBATIM_LINES || interrupted);
    let stdout_all_groups = collapse_groups(&stdout_lines);
    let stderr_all_groups = collapse_groups(&stderr_lines);
    // The embedding lift runs only when the command FAILED. On success the
    // agent reads the tail confirmation and moves on — spending model time
    // there buys lines nobody asked for; on failure it is exactly where the
    // attention belongs. (Owner-approved gating, 2026-08-03. Skeleton and
    // expand id are unaffected; the block classifier will replace this
    // heuristic behind the same gate.)
    let lift_worthwhile = exit_code != 0;
    let mut lifted_stdout = if lift_worthwhile && stdout_lines.len() > SHORT_TOTAL_LINES {
        novelty_lifts(&stdout_lines, &stdout_all_groups, root)
    } else {
        Vec::new()
    };
    let mut lifted_stderr = if lift_worthwhile && stderr_folded {
        novelty_lifts(&stderr_lines, &stderr_all_groups, root)
    } else {
        Vec::new()
    };
    push_line_lift(&mut lifted_stdout, &stdout_lines, timeout_stdout_line);
    push_line_lift(&mut lifted_stderr, &stderr_lines, timeout_stderr_line);

    let stdout_groups = folded_middle_groups(&stdout_lines, exit_code, &stdout_all_groups);
    let stderr_groups = folded_middle_groups(&stderr_lines, exit_code, &stderr_all_groups);
    let stdout_ranges = expansion_ranges(&stdout_lines, exit_code, &stdout_groups, &lifted_stdout);
    let stderr_ranges = expansion_ranges(&stderr_lines, exit_code, &stderr_groups, &lifted_stderr);
    let mut retention_error: Option<greppy_store::Error> = None;
    let stdout_id = if stdout_folded {
        retain_stream(
            store.as_ref(),
            &project,
            &query,
            &raw,
            "stdout",
            &stdout_ranges,
            &mut retention_error,
        )
    } else {
        None
    };
    let stderr_id = if stderr_folded {
        retain_stream(
            store.as_ref(),
            &project,
            &query,
            &raw,
            "stderr",
            &stderr_ranges,
            &mut retention_error,
        )
    } else {
        None
    };
    if let Some(error) = &retention_error {
        let _ = writeln!(
            std::io::stderr(),
            "greppy: output not retained ({error}); expand ids unavailable for this run"
        );
    }

    if stdout_folded {
        if let (Some(store), Some(id)) = (store.as_ref(), stdout_id.as_deref()) {
            let gated = byte_gate(store, id, "stdout", &lifted_stdout);
            render_folded(
                false,
                &stdout_lines,
                exit_code,
                &format!("greppy expand {id}"),
                &stdout_groups,
                &gated,
            );
        } else {
            render_without_pack(
                false,
                &raw,
                &stdout_lines,
                exit_code,
                &stdout_groups,
                &lifted_stdout,
            );
        }
    } else {
        write_stream(false, &raw.stdout);
    }

    if stderr_folded {
        if let (Some(store), Some(id)) = (store.as_ref(), stderr_id.as_deref()) {
            let gated = byte_gate(store, id, "stderr", &lifted_stderr);
            render_folded(
                true,
                &stderr_lines,
                exit_code,
                &format!("greppy expand {id}"),
                &stderr_groups,
                &gated,
            );
        } else {
            render_without_pack(
                true,
                &raw,
                &stderr_lines,
                exit_code,
                &stderr_groups,
                &lifted_stderr,
            );
        }
    } else {
        write_stream(true, &raw.stderr);
    }

    if interrupted
        && ((!raw.stdout.is_empty() && !raw.stdout.ends_with(b"\n"))
            || (!raw.stderr.is_empty() && !raw.stderr.ends_with(b"\n")))
    {
        let _ = writeln!(
            std::io::stderr(),
            "bash-smart: partial output ends with an unterminated line"
        );
    }
    if timed_out {
        let _ = writeln!(
            std::io::stderr(),
            "bash-smart: timed out after {} ms; partial output stored as {}",
            timeout_ms.unwrap_or_default(),
            stdout_id.as_deref().unwrap_or("unavailable")
        );
    } else if let Some(signal) = forwarded_signal {
        let _ = writeln!(
            std::io::stderr(),
            "bash-smart: interrupted by signal {signal}; partial output stored as {}",
            stdout_id.as_deref().unwrap_or("unavailable")
        );
    } else if status.code().is_none() {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt as _;
            let _ = writeln!(
                std::io::stderr(),
                "bash-smart: terminated by signal {}; partial output stored as {}",
                status.signal().unwrap_or_default(),
                stdout_id.as_deref().unwrap_or("unavailable")
            );
        }
        #[cfg(not(unix))]
        let _ = writeln!(
            std::io::stderr(),
            "bash-smart: terminated; partial output stored as {}",
            stdout_id.as_deref().unwrap_or("unavailable")
        );
    }

    Ok(exit_code)
}

fn compile_matchers(patterns: &[String]) -> Result<Vec<regex::bytes::Regex>> {
    patterns
        .iter()
        .map(|pattern| {
            regex::bytes::Regex::new(pattern).map_err(|error| {
                Error::Invalid(format!("invalid bash-smart -e regex {pattern:?}: {error}"))
            })
        })
        .collect()
}

fn plural(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {plural}")
    }
}

fn verdict_line(
    exit_code: i32,
    errors: usize,
    warnings: usize,
    annotation: Option<&str>,
) -> String {
    if exit_code == 0 {
        let mut counts = Vec::new();
        if errors > 0 {
            counts.push(plural(errors, "error", "errors"));
        }
        if warnings > 0 {
            counts.push(plural(warnings, "warning", "warnings"));
        }
        if counts.is_empty() {
            "ok — exit 0".into()
        } else {
            format!("ok — exit 0, {}", counts.join(", "))
        }
    } else {
        let mut line = format!(
            "FAILED — exit {exit_code}: {}, {}",
            plural(errors, "error", "errors"),
            plural(warnings, "warning", "warnings")
        );
        if let Some(annotation) = annotation {
            line.push_str(" (");
            line.push_str(annotation);
            line.push(')');
        }
        line
    }
}

fn termination_annotation(
    timed_out: bool,
    forwarded_signal: Option<i32>,
    status: &std::process::ExitStatus,
) -> Option<String> {
    if timed_out {
        return Some("timeout".into());
    }
    if let Some(signal) = forwarded_signal {
        return Some(signal_name(signal));
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(signal) = status.signal() {
            return Some(signal_name(signal));
        }
    }
    #[cfg(not(unix))]
    let _ = status;
    None
}

fn signal_name(signal: i32) -> String {
    #[cfg(unix)]
    let name = match signal {
        libc::SIGHUP => Some("SIGHUP"),
        libc::SIGINT => Some("SIGINT"),
        libc::SIGQUIT => Some("SIGQUIT"),
        libc::SIGILL => Some("SIGILL"),
        libc::SIGABRT => Some("SIGABRT"),
        libc::SIGFPE => Some("SIGFPE"),
        libc::SIGKILL => Some("SIGKILL"),
        libc::SIGSEGV => Some("SIGSEGV"),
        libc::SIGPIPE => Some("SIGPIPE"),
        libc::SIGALRM => Some("SIGALRM"),
        libc::SIGTERM => Some("SIGTERM"),
        _ => None,
    };
    #[cfg(not(unix))]
    let name: Option<&str> = None;
    name.map(str::to_owned)
        .unwrap_or_else(|| format!("signal {signal}"))
}

/// Normalize styling for classification without changing captured bytes.
fn diagnostic_text(bytes: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if !bytes.contains(&0x1b) {
        return std::borrow::Cow::Borrowed(bytes);
    }
    ANSI_SGR_RE.replace_all(bytes, &b""[..])
}

fn oxc_summary_counts(bytes: &[u8]) -> Option<[usize; 2]> {
    let captures = OXC_SUMMARY_RE.captures(bytes)?;
    Some([
        std::str::from_utf8(&captures[1]).ok()?.parse().ok()?,
        std::str::from_utf8(&captures[2]).ok()?.parse().ok()?,
    ])
}

fn oxc_rule_kind(bytes: &[u8]) -> Option<BlockKind> {
    let captures = OXC_RULE_RE.captures(bytes)?;
    Some(if captures[1].starts_with(b"\xc3\x97") {
        BlockKind::Error
    } else {
        BlockKind::Warning
    })
}

fn diagnostic_kind(content: &[u8]) -> Option<BlockKind> {
    if let Some(kind) = oxc_rule_kind(content) {
        return Some(kind);
    }
    if let Some([errors, warnings]) = oxc_summary_counts(content) {
        return if errors > 0 {
            Some(BlockKind::Error)
        } else if warnings > 0 {
            Some(BlockKind::Warning)
        } else {
            None
        };
    }
    if error_recap_count(content).is_some()
        || ((ERROR_MARKER_RE.is_match(content) || NODE_ERROR_RE.is_match(content))
            && !ZERO_FAILURE_COUNT_RE.is_match(content)
            && !AAPT_XML_ELEMENT_RE.is_match(content)
            && !RUST_ERROR_FIELD_RE.is_match(content))
    {
        Some(BlockKind::Error)
    } else if WARNING_MARKER_RE.is_match(content)
        || PYTHON_WARNING_RE.is_match(content)
        || NODE_WARNING_RE.is_match(content)
    {
        Some(BlockKind::Warning)
    } else {
        TYPESCRIPT_DIAGNOSTIC_RE
            .captures(content)
            .or_else(|| SOURCE_DIAGNOSTIC_RE.captures(content))
            .or_else(|| LLD_DIAGNOSTIC_RE.captures(content))
            .or_else(|| CMAKE_DIAGNOSTIC_RE.captures(content))
            .map(|captures| {
                if captures[1].eq_ignore_ascii_case(b"warning") {
                    BlockKind::Warning
                } else {
                    BlockKind::Error
                }
            })
    }
}

/// Oxc reports aggregate diagnostics, not an additional warning for its footer.
/// Keep ordinary block counts, and close each Oxc group using its reported
/// totals (never discard more explicitly emitted rule diagnostics).
fn diagnostic_counts(blocks: &[DiagnosticBlock]) -> (usize, usize) {
    let mut counts = [0usize; 2];
    let mut pending = [[0usize; 2]; 2];
    let mut covered = [[0usize; 2]; 2];
    let mut summarized = [false; 2];
    for block in blocks {
        let first = &block.lines[0];
        let stream = usize::from(first.stream == OutputStream::Stderr);
        let kind = usize::from(block.kind == BlockKind::Warning);
        let content = diagnostic_text(&first.bytes);
        if let Some(reported) = oxc_summary_counts(&content) {
            for severity in 0..2 {
                counts[severity] = counts[severity]
                    .saturating_add(reported[severity].max(pending[stream][severity]));
                covered[stream][severity] = covered[stream][severity]
                    .saturating_add(reported[severity].saturating_sub(pending[stream][severity]));
            }
            pending[stream] = [0; 2];
            summarized[stream] = true;
        } else if oxc_rule_kind(&content).is_some() {
            pending[stream][kind] = pending[stream][kind].saturating_add(1);
        } else {
            counts[kind] = counts[kind].saturating_add(1);
        }
    }
    for stream in 0..2 {
        for severity in 0..2 {
            // A footer may be on stdout while its rule diagnostics use stderr.
            // Same-stream rule blocks after a footer belong to subsequent work.
            let extra = if summarized[stream] {
                pending[stream][severity]
            } else {
                pending[stream][severity].saturating_sub(covered[1 - stream][severity])
            };
            counts[severity] = counts[severity].saturating_add(extra);
        }
    }
    (counts[0], counts[1])
}

/// Mechanical block detection retains stream origin, which alone never
/// promotes an ambiguous line to a diagnostic.
fn detect_blocks(
    stdout_lines: &[RawLine<'_>],
    stderr_lines: &[RawLine<'_>],
) -> Vec<DiagnosticBlock> {
    fn indentation(bytes: &[u8]) -> usize {
        bytes
            .iter()
            .take_while(|byte| matches!(byte, b' ' | b'\t'))
            .count()
    }

    fn blank(bytes: &[u8]) -> bool {
        bytes.iter().all(u8::is_ascii_whitespace)
    }

    fn detail_prefix(bytes: &[u8]) -> bool {
        let trimmed = bytes
            .iter()
            .position(|byte| !byte.is_ascii_whitespace())
            .map(|start| &bytes[start..])
            .unwrap_or_default();
        let lower = trimmed
            .iter()
            .map(u8::to_ascii_lowercase)
            .collect::<Vec<_>>();
        lower.starts_with(b"at ")
            || lower.starts_with(b"...")
            || lower.starts_with(b"caused by")
            || lower.starts_with(b"note:")
    }

    let mut blocks = Vec::new();
    for (stream, lines) in [
        (OutputStream::Stdout, stdout_lines),
        (OutputStream::Stderr, stderr_lines),
    ] {
        let mut stream_blocks = Vec::new();
        let mut index = 0usize;
        let mut formatting_diff = false;
        while index < lines.len() {
            let normalized = diagnostic_text(lines[index].content);
            let content = normalized.as_ref();
            if content.starts_with(b"Diff in ") && content.ends_with(b":") {
                formatting_diff = true;
                index += 1;
                continue;
            }
            if formatting_diff {
                if blank(content) || matches!(content.first(), Some(b' ' | b'\t' | b'+' | b'-')) {
                    index += 1;
                    continue;
                }
                formatting_diff = false;
            }
            // `ok` / `test … ok` are success statuses. Highlighting them would
            // require a failure marker, which these lines do not have.
            if is_success_status(content) {
                index += 1;
                continue;
            }
            let kind = diagnostic_kind(content);
            let Some(kind) = kind else {
                index += 1;
                continue;
            };

            let marker_indent = indentation(content);
            let mut end = index + 1;
            while end < lines.len() {
                let normalized = diagnostic_text(lines[end].content);
                let content = normalized.as_ref();
                if is_success_status(content) || oxc_summary_counts(content).is_some() {
                    break;
                }
                if indentation(content) > marker_indent || blank(content) || detail_prefix(content)
                {
                    end += 1;
                } else {
                    break;
                }
            }
            stream_blocks.push(DiagnosticBlock {
                kind,
                lines: (index..end)
                    .map(|line_index| AnswerLine {
                        stream,
                        line: line_index + 1,
                        bytes: lines[line_index].content.to_vec(),
                    })
                    .collect(),
            });
            index = end;
        }
        let stream_blocks = coalesce_traceback_blocks(stream_blocks, lines);
        let mut filtered_blocks = Vec::with_capacity(stream_blocks.len());
        let mut substantive_warnings = 0usize;
        let mut substantive_errors = 0usize;
        for block in stream_blocks {
            let heading = diagnostic_text(&block.lines[0].bytes).into_owned();
            if oxc_summary_counts(&heading).is_some() {
                filtered_blocks.push(block);
                substantive_errors = 0;
                substantive_warnings = 0;
                continue;
            }
            if let Some(summary_count) = error_recap_count(&heading) {
                // A recap closes the preceding failure group. Only suppress it
                // when the emitted error-block count proves it is redundant;
                // otherwise retain the uncertain recap (same rule as Cargo).
                if summary_count != substantive_errors {
                    filtered_blocks.push(block);
                }
                substantive_errors = 0;
                continue;
            }
            let summary = (block.kind == BlockKind::Warning)
                .then(|| CARGO_WARNING_SUMMARY_RE.captures(&heading))
                .flatten();
            if let Some(captures) = summary {
                let summary_count = std::str::from_utf8(&captures[1])
                    .ok()
                    .and_then(|count| count.parse::<usize>().ok());
                // A recap closes the preceding Cargo diagnostic group. Only
                // suppress it when the emitted warning-block count proves it
                // is redundant; otherwise retain the uncertain recap.
                if summary_count != Some(substantive_warnings) {
                    filtered_blocks.push(block);
                }
                substantive_warnings = 0;
            } else {
                if block.kind == BlockKind::Warning {
                    substantive_warnings += 1;
                }
                if block.kind == BlockKind::Error {
                    substantive_errors += 1;
                }
                filtered_blocks.push(block);
            }
        }
        blocks.extend(filtered_blocks);
    }
    blocks
}

fn trim_ascii_start(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| !matches!(byte, b' ' | b'\t'))
        .unwrap_or(bytes.len());
    &bytes[start..]
}

fn is_success_status(bytes: &[u8]) -> bool {
    let bytes = diagnostic_text(bytes);
    SUCCESS_STATUS_RE.is_match(&bytes) && !ERROR_MARKER_RE.is_match(&bytes)
}

fn is_unittest_header(bytes: &[u8]) -> bool {
    let bytes = diagnostic_text(bytes);
    bytes.starts_with(b"FAIL:") || bytes.starts_with(b"ERROR:")
}

fn is_traceback_start(bytes: &[u8]) -> bool {
    trim_ascii_start(&diagnostic_text(bytes)).starts_with(b"Traceback")
}

fn is_exception_terminator(bytes: &[u8]) -> bool {
    EXCEPTION_TERMINATOR_RE.is_match(&diagnostic_text(bytes))
}

fn is_rule_banner(bytes: &[u8]) -> bool {
    let normalized = diagnostic_text(bytes);
    let trimmed = trim_ascii_start(&normalized);
    let end = trimmed
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map(|index| index + 1)
        .unwrap_or(0);
    let trimmed = &trimmed[..end];
    trimmed.len() >= 3 && trimmed.iter().all(|byte| matches!(byte, b'=' | b'-'))
}

fn line_is_blank(bytes: &[u8]) -> bool {
    diagnostic_text(bytes).iter().all(u8::is_ascii_whitespace)
}

fn gap_is_banner_or_blank(lines: &[RawLine<'_>], end_line: usize, start_line: usize) -> bool {
    if start_line <= end_line || end_line > lines.len() || start_line - 1 > lines.len() {
        return false;
    }
    lines[end_line..start_line - 1]
        .iter()
        .all(|line| line_is_blank(line.content) || is_rule_banner(line.content))
}

fn block_has_traceback(block: &DiagnosticBlock) -> bool {
    block
        .lines
        .iter()
        .any(|line| is_traceback_start(&line.bytes))
}

fn error_recap_count(bytes: &[u8]) -> Option<usize> {
    let normalized = diagnostic_text(bytes);
    let bytes = normalized.as_ref();
    if let Some(captures) = PYTEST_FAILED_RECAP_RE.captures(bytes) {
        return std::str::from_utf8(&captures[1]).ok()?.parse().ok();
    }
    let captures = UNITTEST_FAILED_RECAP_RE.captures(bytes)?;
    let body = &captures[1];
    let failures = keyed_count(body, b"failures");
    let errors = keyed_count(body, b"errors");
    match (failures, errors) {
        (None, None) => None,
        (failures, errors) => Some(failures.unwrap_or(0).saturating_add(errors.unwrap_or(0))),
    }
}

fn keyed_count(body: &[u8], key: &[u8]) -> Option<usize> {
    let lower = body.iter().map(u8::to_ascii_lowercase).collect::<Vec<_>>();
    let mut needle = key.to_vec();
    needle.push(b'=');
    let start = lower
        .windows(needle.len())
        .position(|window| window == needle.as_slice())?
        + needle.len();
    let digits = body[start..]
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if digits == 0 {
        return None;
    }
    std::str::from_utf8(&body[start..start + digits])
        .ok()?
        .parse()
        .ok()
}

fn coalesce_traceback_blocks(
    mut blocks: Vec<DiagnosticBlock>,
    lines: &[RawLine<'_>],
) -> Vec<DiagnosticBlock> {
    let mut merged = Vec::with_capacity(blocks.len());
    let mut index = 0usize;
    while index < blocks.len() {
        let mut block = blocks[index].clone();
        index += 1;
        if is_unittest_header(&block.lines[0].bytes)
            && index < blocks.len()
            && is_traceback_start(&blocks[index].lines[0].bytes)
            && gap_is_banner_or_blank(
                lines,
                block.lines.last().map(|line| line.line).unwrap_or(0),
                blocks[index].lines[0].line,
            )
        {
            block.lines.extend(std::mem::take(&mut blocks[index].lines));
            index += 1;
        }
        if block_has_traceback(&block) {
            absorb_exception_terminator(&mut block, &mut blocks, &mut index, lines);
        }
        merged.push(block);
    }
    merged
}

fn absorb_exception_terminator(
    block: &mut DiagnosticBlock,
    blocks: &mut [DiagnosticBlock],
    index: &mut usize,
    lines: &[RawLine<'_>],
) {
    let Some(last_line) = block.lines.last().map(|line| line.line) else {
        return;
    };
    let next_line = last_line + 1;
    let Some(raw) = lines.get(next_line - 1) else {
        return;
    };
    if !is_exception_terminator(raw.content) {
        return;
    }
    if *index < blocks.len()
        && blocks[*index]
            .lines
            .first()
            .is_some_and(|line| line.line == next_line)
    {
        block
            .lines
            .extend(std::mem::take(&mut blocks[*index].lines));
        *index += 1;
        return;
    }
    let stream = block.lines[0].stream;
    block.lines.push(AnswerLine {
        stream,
        line: next_line,
        bytes: raw.content.to_vec(),
    });
}

fn collect_matches(
    stdout_lines: &[RawLine<'_>],
    stderr_lines: &[RawLine<'_>],
    matchers: &[regex::bytes::Regex],
) -> Vec<MatchGroup> {
    if matchers.is_empty() {
        return Vec::new();
    }
    let mut matching = Vec::new();
    for (stream, lines) in [
        (OutputStream::Stdout, stdout_lines),
        (OutputStream::Stderr, stderr_lines),
    ] {
        matching.extend(
            lines
                .iter()
                .enumerate()
                .filter(|(_, line)| {
                    matchers
                        .iter()
                        .any(|matcher| matcher.is_match(line.content))
                })
                .map(|(index, line)| AnswerLine {
                    stream,
                    line: index + 1,
                    bytes: line.content.to_vec(),
                }),
        );
    }

    let mut groups: Vec<MatchGroup> = Vec::new();
    for line in matching {
        let joins_previous = groups.last().is_some_and(|group| {
            group.representative.stream == line.stream
                && group.representative.line + group.count == line.line
                && template_identical(&group.representative.bytes, &line.bytes)
        });
        if joins_previous {
            groups.last_mut().expect("checked match group").count += 1;
        } else {
            groups.push(MatchGroup {
                representative: line,
                count: 1,
            });
        }
    }
    groups
}

fn template_identical(left: &[u8], right: &[u8]) -> bool {
    left == right
        || normalized_template(left)
            .zip(normalized_template(right))
            .is_some_and(|(left, right)| left.0 == right.0)
}

fn answer_line_is_gated(
    stdout_lines: &[RawLine<'_>],
    stderr_lines: &[RawLine<'_>],
    line: &AnswerLine,
) -> bool {
    let lines = match line.stream {
        OutputStream::Stdout => stdout_lines,
        OutputStream::Stderr => stderr_lines,
    };
    lines
        .get(line.line.saturating_sub(1))
        .is_some_and(|stored| stored.content == line.bytes)
}

fn write_answer_line(
    writer: &mut dyn Write,
    stdout_lines: &[RawLine<'_>],
    stderr_lines: &[RawLine<'_>],
    line: &AnswerLine,
) {
    if !answer_line_is_gated(stdout_lines, stderr_lines, line) {
        return;
    }
    let _ = write!(writer, "{}  ", line.line);
    let _ = preview::write_line(writer, &line.bytes);
    let _ = writer.write_all(b"\n");
}

fn write_answer_prefix(
    writer: &mut dyn Write,
    stdout_lines: &[RawLine<'_>],
    stderr_lines: &[RawLine<'_>],
    blocks: &[DiagnosticBlock],
    matches: &[MatchGroup],
    verdict: &str,
) {
    let _ = writeln!(writer, "{verdict}");
    for kind in [BlockKind::Error, BlockKind::Warning] {
        for block in blocks.iter().filter(|block| block.kind == kind) {
            for line in &block.lines {
                write_answer_line(writer, stdout_lines, stderr_lines, line);
            }
        }
    }
    for group in matches {
        let line = &group.representative;
        if !answer_line_is_gated(stdout_lines, stderr_lines, line) {
            continue;
        }
        let _ = write!(writer, "{}  ", line.line);
        let _ = preview::write_line(writer, &line.bytes);
        if group.count > 1 {
            let _ = write!(writer, " ({} matches)", group.count);
        }
        let _ = writer.write_all(b"\n");
    }
}

fn render_answer_prefix(
    stdout_lines: &[RawLine<'_>],
    stderr_lines: &[RawLine<'_>],
    blocks: &[DiagnosticBlock],
    matches: &[MatchGroup],
    verdict: &str,
) {
    let mut stdout = std::io::stdout().lock();
    write_answer_prefix(
        &mut stdout,
        stdout_lines,
        stderr_lines,
        blocks,
        matches,
        verdict,
    );
    let _ = stdout.flush();
}

pub(crate) fn expand(
    store: &greppy_store::Store,
    pack: greppy_store::ExpandPack,
    json: bool,
    window: ExpandWindow,
) -> Result<i32> {
    let reason = pack_decode_failure(&pack);
    let Some((pack, raw)) = relocate_or_refuse(store, pack)? else {
        println!("expand: bash-smart pack {reason}; refusing unverified output");
        return Ok(1);
    };
    let stream = pack
        .summary_json
        .get("stream")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("stdout");
    let bytes = if stream == "stderr" {
        &raw.stderr
    } else {
        &raw.stdout
    };
    let lines = split_lines(bytes);
    crate::command_owns_output();
    let metadata_reserve = if json {
        EXPAND_JSON_METADATA_RESERVE
    } else {
        EXPAND_TEXT_METADATA_RESERVE
    };
    if let Some(max_bytes) = window
        .max_bytes
        .filter(|max_bytes| *max_bytes < metadata_reserve)
    {
        return Err(Error::Invalid(format!(
            "bash-smart expand --max-bytes {max_bytes} is below the {metadata_reserve}-byte {} metadata minimum; raise --max-bytes or omit it",
            if json { "JSON" } else { "text" }
        )));
    }
    let ranges = pack_line_ranges(&pack, lines.len());
    let (skipped_ranges, ranges) = skip_range_lines(&ranges, window.offset);
    let page_limit = window
        .limit
        .unwrap_or(EXPAND_PAGE_LINES)
        .min(EXPAND_PAGE_LINES);
    let (candidate_ranges, mut remaining_ranges) = take_range_page(&ranges, page_limit);
    let raw_byte_budget = window.max_bytes.map(|max_bytes| {
        let available = max_bytes - metadata_reserve;
        if json {
            available / 2
        } else {
            available
        }
    });
    let (page_ranges, byte_remaining, oversized_line_bytes) = if json {
        take_range_json_page(
            &candidate_ranges,
            &lines,
            window
                .max_bytes
                .map(|max_bytes| max_bytes - metadata_reserve),
        )
    } else {
        take_range_byte_page(&candidate_ranges, &lines, raw_byte_budget)
    };
    if !byte_remaining.is_empty() {
        byte_remaining
            .into_iter()
            .rev()
            .for_each(|range| remaining_ranges.insert(0, range));
    }
    let start = page_ranges.first().map(|(start, _)| *start).unwrap_or(1);
    let end_line = page_ranges.last().map(|(_, end)| *end).unwrap_or(0);
    let next_line = remaining_ranges.first().map(|(start, _)| *start);

    let next = if remaining_ranges.is_empty() {
        None
    } else {
        insert_continuation_pack(store, &pack, &raw, stream, &remaining_ranges).ok()
    };
    let fallback_offset = (!remaining_ranges.is_empty() && next.is_none())
        .then_some(window.offset + range_line_count(&page_ranges));

    if json {
        let page = page_ranges
            .iter()
            .flat_map(|(start, end)| lines[start - 1..*end].iter())
            .map(|line| hex_encode(line.raw))
            .collect::<Vec<_>>();
        let rendered = serde_json::to_vec_pretty(&serde_json::json!({
                "id": pack.id,
                "kind": "bash-smart",
                "stream": stream,
                "content_sha256": raw.content_sha256,
                "start_line": start,
                "end_line": end_line,
                "line_count": lines.len(),
                "requested_offset": window.offset,
                "skipped_lines": range_line_count(&skipped_ranges),
                "exhausted": remaining_ranges.is_empty(),
                "raw_bytes": range_byte_count(&page_ranges, &lines),
                "max_bytes": window.max_bytes,
                "raw_byte_budget": raw_byte_budget,
                "oversized_complete_line_bytes": oversized_line_bytes,
                "raw_line_hex": page,
                "next": next.as_ref().zip(next_line).map(|(id, line)| serde_json::json!({
                        "id": id,
                        "line": line,
                        "command": expand_retry_command(id, window, true, None),
                    })).or_else(|| fallback_offset.zip(next_line).map(|(offset, line)| serde_json::json!({
                        "id": pack.id,
                        "line": line,
                        "offset": offset,
                        "command": expand_retry_command(&pack.id, window, true, Some(offset)),
                        "warning": "continuation allocation failed; retry the immutable source pack at the exact saved-line offset",
                    }))),
            }))
            .map_err(|error| Error::Invalid(format!("serialize bash-smart expand: {error}")))?;
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(&rendered)
            .and_then(|_| stdout.write_all(b"\n"))
            .and_then(|_| stdout.flush())
            .map_err(|error| Error::io("write bash-smart expand JSON", error))?;
        return Ok(0);
    }

    let mut stdout = std::io::stdout().lock();
    if window.offset > 0 {
        let _ = writeln!(
            stdout,
            "offset: {} ({} saved lines skipped by request)",
            window.offset,
            range_line_count(&skipped_ranges)
        );
    }
    write_line_ranges(&mut stdout, &lines, &page_ranges);
    if let Some((_, end)) = page_ranges.last() {
        if !lines[*end - 1].raw.ends_with(b"\n") {
            let _ = stdout.write_all(b"\n");
        }
    }
    if !remaining_ranges.is_empty() {
        if let (Some(next_id), Some(next_line)) = (next, next_line) {
            let remaining = range_line_count(&remaining_ranges);
            let command = expand_retry_command(&next_id, window, false, None);
            let _ = writeln!(
                stdout,
                "… {remaining} lines — {command} continues at {next_line}"
            );
        } else if let Some(offset) = fallback_offset {
            let command = expand_retry_command(&pack.id, window, false, Some(offset));
            let _ = writeln!(
                stdout,
                "continuation allocation failed; retry without loss: {command}"
            );
        }
    }
    if let Some(bytes) = oversized_line_bytes {
        let _ = writeln!(
            stdout,
            "note: one complete raw line is {bytes} bytes and exceeds the {}-byte raw payload allowance within --max-bytes {}; emitted whole to preserve exact bytes",
            raw_byte_budget.unwrap_or(bytes),
            window.max_bytes.unwrap_or(bytes)
        );
    }
    Ok(0)
}

struct CapturedStream {
    path: PathBuf,
    timestamps_path: PathBuf,
    byte_len: u64,
    line_count: usize,
    sha256: String,
}

fn spool_dir() -> Result<PathBuf> {
    // Captured stdout/stderr is scratch state, not workspace state. Keeping it
    // below the graph store coupled command execution to that store's ACLs and
    // lifecycle: a concurrently published/replaced store could make the drain
    // threads fail with EPERM even though the child command itself was valid.
    // Keep one hardened namespace below the process' effective TMPDIR. Agent
    // sandboxes grant their run-specific TMPDIR, not the whole OS temp root;
    // using `/private/tmp` directly therefore fails closed on macOS. The run
    // scratch directory outlives individual tool subprocesses, so a later
    // expansion command can still consume the durable pack during the run.
    #[cfg(unix)]
    let dir =
        std::env::temp_dir().join(format!("greppy-bash-smart-{}", unsafe { libc::geteuid() }));
    #[cfg(not(unix))]
    let dir = std::env::temp_dir().join("greppy-bash-smart");
    workspace_locator::ensure_store_dir(&dir)
        .map_err(|error| Error::io("create private bash-smart spool directory", error))?;
    Ok(dir)
}

fn spool_token() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

fn spawn_drain<R>(
    mut reader: R,
    path: PathBuf,
    timestamps_path: PathBuf,
) -> std::thread::JoinHandle<std::io::Result<CapturedStream>>
where
    R: Read + Send + 'static,
{
    std::thread::spawn(move || {
        use std::io::{Seek, SeekFrom};

        // stdout and stderr drain concurrently. Replacing the extension made
        // both `<token>.stdout` and `<token>.stderr` target the same
        // `<token>.tail-ring`, so the two writers could truncate one another.
        let tail_path = tail_ring_path(&path);
        let mut output = std::fs::File::create(&path)?;
        // The ring is read back after the head limit; File::create is write-only.
        let mut tail = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tail_path)?;
        let mut timestamps = std::fs::File::create(&timestamps_path)?;
        let started = std::time::Instant::now();
        let mut byte_len = 0u64;
        let mut overflow_len = 0u64;
        let mut line_count = 0usize;
        let mut saw_bytes_since_newline = false;
        let mut buffer = [0u8; 16 * 1024];
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            let chunk = &buffer[..read];
            let head_remaining = PACK_HEAD_BYTES.saturating_sub(byte_len);
            let head_len = usize::try_from(head_remaining.min(read as u64)).unwrap_or(read);
            if head_len > 0 {
                output.write_all(&chunk[..head_len])?;
            }
            let mut rest = &chunk[head_len..];
            while !rest.is_empty() {
                let ring_at = overflow_len % PACK_TAIL_BYTES;
                let room = usize::try_from(PACK_TAIL_BYTES - ring_at).unwrap_or(rest.len());
                let take = room.min(rest.len());
                tail.seek(SeekFrom::Start(ring_at))?;
                tail.write_all(&rest[..take])?;
                overflow_len += take as u64;
                rest = &rest[take..];
            }
            byte_len = byte_len.saturating_add(read as u64);
            for byte in chunk {
                saw_bytes_since_newline = true;
                if *byte == b'\n' {
                    line_count += 1;
                    writeln!(timestamps, "{}", started.elapsed().as_micros())?;
                    saw_bytes_since_newline = false;
                }
            }
        }
        if saw_bytes_since_newline {
            line_count += 1;
            writeln!(timestamps, "{}", started.elapsed().as_micros())?;
        }

        if overflow_len > 0 {
            tail.flush()?;
            if overflow_len > PACK_TAIL_BYTES {
                let omitted = overflow_len - PACK_TAIL_BYTES;
                writeln!(
                    output,
                    "\n… bash-smart store gap: {omitted} bytes omitted by pack cap …"
                )?;
                let ring_at = overflow_len % PACK_TAIL_BYTES;
                tail.seek(SeekFrom::Start(ring_at))?;
                std::io::copy(
                    &mut (&mut tail).take(PACK_TAIL_BYTES - ring_at),
                    &mut output,
                )?;
                tail.seek(SeekFrom::Start(0))?;
                std::io::copy(&mut (&mut tail).take(ring_at), &mut output)?;
            } else {
                tail.seek(SeekFrom::Start(0))?;
                std::io::copy(&mut tail, &mut output)?;
            }
        }
        output.flush()?;
        timestamps.flush()?;
        drop(output);
        let _ = std::fs::remove_file(tail_path);
        let sha256 = sha256_file(&path)?;
        Ok(CapturedStream {
            path,
            timestamps_path,
            byte_len,
            line_count,
            sha256,
        })
    })
}

fn tail_ring_path(path: &Path) -> PathBuf {
    let tail_name = format!(
        "{}.tail-ring",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("stream")
    );
    path.with_file_name(tail_name)
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn join_drain(
    handle: std::thread::JoinHandle<std::io::Result<CapturedStream>>,
    stream: &str,
) -> Result<CapturedStream> {
    handle
        .join()
        .map_err(|_| Error::Invalid(format!("bash-smart {stream} drainer panicked")))?
        .map_err(|error| Error::io(format!("spool bash-smart {stream}"), error))
}

fn line_before_largest_gap(path: &Path, capture_end_micros: u128) -> Option<usize> {
    let raw = std::fs::read_to_string(path).ok()?;
    let timestamps = raw
        .lines()
        .map(str::parse::<u128>)
        .collect::<std::result::Result<Vec<_>, _>>()
        .ok()?;
    let first = *timestamps.first()?;
    let mut largest_gap = 0u128;
    let mut line = 1usize;
    let mut previous = first;
    for (index, current) in timestamps.iter().copied().enumerate().skip(1) {
        let gap = current.saturating_sub(previous);
        if gap > largest_gap {
            largest_gap = gap;
            line = index;
        }
        previous = current;
    }
    let final_gap = capture_end_micros.saturating_sub(previous);
    if final_gap >= largest_gap {
        line = timestamps.len();
    }
    Some(line)
}

fn push_line_lift(lifts: &mut Vec<LiftedLine>, lines: &[RawLine<'_>], line: Option<usize>) {
    let Some(line) = line.filter(|line| *line > 0) else {
        return;
    };
    let Some(raw) = lines.get(line - 1) else {
        return;
    };
    if lifts.iter().any(|lift| lift.line == line) {
        return;
    }
    lifts.push(LiftedLine {
        line,
        bytes: raw.content.to_vec(),
    });
}

fn command_for_argv(argv: &[String]) -> Result<std::process::Command> {
    if argv.len() == 1 {
        #[cfg(windows)]
        {
            if argv[0].contains('|') {
                return Err(Error::Invalid(
                    "bash-smart refuses pipeline scripts on Windows because cmd.exe has no pipefail contract; pass an argv command without a pipeline"
                        .into(),
                ));
            }
            let mut command = std::process::Command::new("cmd");
            command.arg("/C").arg(&argv[0]);
            return Ok(command);
        }
        #[cfg(not(windows))]
        {
            let mut command = std::process::Command::new("bash");
            command.args(["-o", "pipefail", "-c"]).arg(&argv[0]);
            keep_greppy_callable(&mut command);
            return Ok(command);
        }
    }

    let assignment_count = argv
        .iter()
        .take_while(|arg| env_assignment(arg).is_some())
        .count();
    let command_argv = &argv[assignment_count..];
    if command_argv.is_empty() {
        return Err(Error::Invalid(
            "bash-smart requires a command after environment assignments".into(),
        ));
    }
    if command_argv[0] == "cd" || command_argv.iter().any(|arg| is_shell_operator(arg)) {
        return Err(Error::Invalid(
            "bash-smart received unquoted shell syntax; pass the complete shell expression as one quoted argument, for example `greppy bash-smart -- \"cd DIR && COMMAND\"`"
                .into(),
        ));
    }

    let mut command = std::process::Command::new(&command_argv[0]);
    command.args(&command_argv[1..]);
    keep_greppy_callable(&mut command);
    for assignment in &argv[..assignment_count] {
        let (name, value) = env_assignment(assignment).expect("counted assignment");
        command.env(name, value);
    }
    Ok(command)
}

/// A command may call greppy itself, also where greppy was started by its path
/// and is not installed. Its directory then comes last, so it hides nothing.
fn keep_greppy_callable(command: &mut std::process::Command) {
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    if let Some(path) = path_with_greppy(std::env::var_os("PATH"), &executable) {
        command.env("PATH", path);
    }
}

fn path_with_greppy(
    path: Option<std::ffi::OsString>,
    executable: &std::path::Path,
) -> Option<std::ffi::OsString> {
    let name = executable.file_name()?;
    if executable.file_stem()? != "greppy" {
        return None;
    }
    let mut directories: Vec<_> = std::env::split_paths(&path?).collect();
    if directories.iter().any(|dir| dir.join(name).is_file()) {
        return None;
    }
    directories.push(executable.parent()?.to_path_buf());
    std::env::join_paths(directories).ok()
}

fn env_assignment(arg: &str) -> Option<(&str, &str)> {
    let (name, value) = arg.split_once('=')?;
    let mut chars = name.chars();
    let first = chars.next()?;
    if !(first == '_' || first.is_ascii_alphabetic())
        || !chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
    {
        return None;
    }
    Some((name, value))
}

fn is_shell_operator(arg: &str) -> bool {
    matches!(arg, "&&" | "||" | "|" | ";" | "<" | ">" | ">>") || arg.starts_with("2>")
}

#[cfg(unix)]
fn wait_after_forwarded_signal(
    child: &mut std::process::Child,
    signal: i32,
) -> std::io::Result<std::process::ExitStatus> {
    let process_group = child.id() as i32;
    if unsafe { libc::kill(-process_group, signal) } != 0 {
        let _ = unsafe { libc::kill(process_group, signal) };
    }

    let deadline = std::time::Instant::now() + SIGNAL_GRACE;
    let mut status = None;
    while std::time::Instant::now() < deadline {
        if status.is_none() {
            status = child.try_wait()?;
        }
        let group_is_gone = unsafe { libc::kill(-process_group, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if group_is_gone {
            if let Some(status) = status.take() {
                return Ok(status);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // A descendant may ignore the forwarded signal while retaining a pipe.
    // Reap the whole dedicated process group before joining either drainer.
    let _ = unsafe { libc::kill(-process_group, libc::SIGKILL) };
    if let Some(status) = status {
        Ok(status)
    } else {
        child.wait()
    }
}

fn kill_child_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let process_group = -(child.id() as i32);
        // The child starts a fresh process group, so descendants that inherited
        // its pipes cannot keep the drainer threads alive after a timeout.
        if unsafe { libc::kill(process_group, libc::SIGKILL) } == 0 {
            return;
        }
    }
    let _ = child.kill();
}

fn child_exit_code(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        status.signal().map(|signal| 128 + signal).unwrap_or(1)
    }
    #[cfg(not(unix))]
    {
        1
    }
}

// New packs retain their disk backing outside the command's run-specific TMPDIR.
// Pack rows stay small and continuations share the same verified artifacts.
fn decode_capture_stream(stream: &serde_json::Value) -> std::result::Result<Vec<u8>, String> {
    let path = stream
        .get("path")
        .and_then(serde_json::Value::as_str)
        .ok_or("capture path missing from pack")?;
    let meta = std::fs::symlink_metadata(path)
        .map_err(|error| format!("capture unavailable at {path}: {error}; rerun the command"))?;
    if !meta.is_file() || meta.len() > PACK_HEAD_BYTES + PACK_TAIL_BYTES + 256 {
        return Err(format!(
            "capture is not a bounded regular file at {path}; rerun the command"
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options
        .open(path)
        .map_err(|error| format!("capture unavailable at {path}: {error}; rerun the command"))?;
    let limit = PACK_HEAD_BYTES + PACK_TAIL_BYTES + 256;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("read capture at {path}: {error}; rerun the command"))?;
    if bytes.len() as u64 > limit {
        return Err(format!(
            "capture exceeds byte bound at {path}; rerun the command"
        ));
    }
    Ok(bytes)
}

impl StoredRaw {
    fn from_capture(stdout: CapturedStream, stderr: CapturedStream) -> Result<Self> {
        // Capture itself is always disk-backed. The bounded delivery pass reads
        // the completed spool only after both child pipes have reached EOF.
        let stdout_bytes = std::fs::read(&stdout.path)
            .map_err(|error| Error::io("read captured bash-smart stdout", error))?;
        let stderr_bytes = std::fs::read(&stderr.path)
            .map_err(|error| Error::io("read captured bash-smart stderr", error))?;
        let content_sha256 = combined_sha256(&stdout_bytes, &stderr_bytes);
        let payload = serde_json::json!({
            "schema_version": PACK_SCHEMA_VERSION,
            "kind": "bash-smart",
            "content_sha256": content_sha256,
            "retained_until": unix_now_secs().saturating_add(expand_ttl_secs()).saturating_add(60),
            "stdout": {
                "sha256": stdout.sha256,
                "byte_len": stdout.byte_len,
                "line_count": stdout.line_count,
                "path": stdout.path,
                "timestamps_path": stdout.timestamps_path,
                "timestamp_unit": "microseconds_since_capture_start",
            },
            "stderr": {
                "sha256": stderr.sha256,
                "byte_len": stderr.byte_len,
                "line_count": stderr.line_count,
                "path": stderr.path,
                "timestamps_path": stderr.timestamps_path,
                "timestamp_unit": "microseconds_since_capture_start",
            },
            "stream_order": "stdout and stderr captured separately; relative order approximate",
        });
        Ok(Self {
            stdout: stdout_bytes,
            stderr: stderr_bytes,
            content_sha256,
            payload,
        })
    }

    fn decode(payload: &serde_json::Value) -> Option<Self> {
        if payload.get("schema_version")?.as_u64()? != PACK_SCHEMA_VERSION
            || payload.get("kind")?.as_str()? != "bash-smart"
        {
            return None;
        }
        let _lease = if let Some(root) = payload.get("retained_artifact_dir") {
            let root = Path::new(root.as_str()?);
            if !std::fs::symlink_metadata(root).ok()?.is_dir() {
                return None;
            }
            for name in ["stdout", "stderr"] {
                let path = Path::new(payload.get(name)?.get("path")?.as_str()?);
                if path.parent()?.parent()? != root {
                    return None;
                }
            }
            Some(
                greppy_core::cache::acquire_named_lock_in(
                    root,
                    "capture",
                    greppy_core::cache::LockMode::Shared,
                    false,
                )
                .ok()??,
            )
        } else {
            None
        };
        let stdout = decode_capture_stream(payload.get("stdout")?).ok()?;
        let stderr = decode_capture_stream(payload.get("stderr")?).ok()?;
        let content_sha256 = combined_sha256(&stdout, &stderr);
        let claimed = payload.get("content_sha256")?.as_str()?;
        let stdout_claimed = payload.get("stdout")?.get("sha256")?.as_str()?;
        let stderr_claimed = payload.get("stderr")?.get("sha256")?.as_str()?;
        (content_sha256 == claimed
            && sha256(&stdout) == stdout_claimed
            && sha256(&stderr) == stderr_claimed)
            .then_some(Self {
                stdout,
                stderr,
                content_sha256,
                payload: payload.clone(),
            })
    }
}

fn open_pack_store(root: Option<&str>) -> Result<greppy_store::Store> {
    // Expansion storage is optional; executing the requested command is not.
    // Opening a writable graph store while an indexer owns the workspace can
    // block in SQLite migration/journal setup before the target process is
    // even spawned. Skip the pack in that state and preserve bash semantics.
    if workspace_writer_active(root) {
        return Err(Error::Lock(
            "index writer active; bash-smart expansion storage unavailable".into(),
        ));
    }
    let effective_root = resolve_root(root)?;
    let path = ensured_workspace_store_path(&effective_root)?;
    if let Some(parent) = path.parent() {
        workspace_locator::ensure_store_dir(parent)
            .map_err(|error| Error::io("create bash-smart pack store", error))?;
    }
    greppy_store::Store::open_with(&path, greppy_store::OpenOptions::query_writer())
        .map_err(Error::from)
}

fn retain_stream(
    store: Option<&greppy_store::Store>,
    project: &str,
    query: &str,
    raw: &StoredRaw,
    stream: &str,
    line_ranges: &[(usize, usize)],
    retention_error: &mut Option<greppy_store::Error>,
) -> Option<String> {
    let store = store?;
    match insert_pack(store, project, query, raw, stream, line_ranges) {
        Ok(id) => Some(id),
        Err(error) => {
            // One notice per run, even when both streams fail to publish.
            if retention_error.is_none() {
                *retention_error = Some(error);
            }
            None
        }
    }
}

fn insert_pack(
    store: &greppy_store::Store,
    project: &str,
    query: &str,
    raw: &StoredRaw,
    stream: &str,
    line_ranges: &[(usize, usize)],
) -> std::result::Result<String, greppy_store::Error> {
    let ttl = raw
        .payload
        .get("retained_until")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
        .saturating_sub(unix_now_secs().saturating_add(60))
        .min(expand_ttl_secs());
    if ttl == 0 {
        return Err(greppy_store::Error::Store(
            "retained capture deadline elapsed; no expansion handle published".into(),
        ));
    }
    let retained = store.retain_bash_smart_capture(&raw.payload, &raw.stdout, &raw.stderr)?;
    if StoredRaw::decode(&retained).is_none() {
        return Err(greppy_store::Error::Store(
            "retained capture failed integrity verification; no expansion handle published".into(),
        ));
    }
    let start_line = line_ranges.first().map(|(start, _)| *start).unwrap_or(1);
    let summary = serde_json::json!({
        "text": format!("bash-smart {stream} raw output"),
        "kind": "bash-smart",
        "stream": stream,
        "start_line": start_line,
        "line_ranges": line_ranges,
        "content_sha256": raw.content_sha256,
    });
    store.insert_expand_pack(&greppy_store::NewExpandPack {
        project: project.to_string(),
        command: "bash-smart".into(),
        query: query.to_string(),
        graph_generation: 0,
        summary_json: summary,
        payload_text: format!(
            "bash-smart {stream} raw output sha256:{} starts at {start_line}\n",
            raw.content_sha256
        ),
        payload_json: Some(retained),
        ttl_secs: ttl,
    })
}

fn insert_continuation_pack(
    store: &greppy_store::Store,
    previous: &greppy_store::ExpandPack,
    raw: &StoredRaw,
    stream: &str,
    line_ranges: &[(usize, usize)],
) -> std::result::Result<String, greppy_store::Error> {
    let start_line = line_ranges.first().map(|(start, _)| *start).unwrap_or(1);
    store.insert_expand_pack(&greppy_store::NewExpandPack {
        project: previous.project.clone(),
        command: "bash-smart".into(),
        query: previous.query.clone(),
        graph_generation: previous.graph_generation,
        summary_json: serde_json::json!({
            "text": format!("bash-smart {stream} raw output"),
            "kind": "bash-smart",
            "stream": stream,
            "start_line": start_line,
            "line_ranges": line_ranges,
            "content_sha256": raw.content_sha256,
        }),
        payload_text: format!(
            "bash-smart {stream} raw output sha256:{} starts at {start_line}\n",
            raw.content_sha256
        ),
        payload_json: Some(raw.payload.clone()),
        ttl_secs: previous.expires_at.saturating_sub(unix_now_secs()).max(1),
    })
}

fn pack_decode_failure(pack: &greppy_store::ExpandPack) -> String {
    let Some(payload) = pack.payload_json.as_ref() else {
        return "metadata missing or malformed; rerun the command".into();
    };
    if payload
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        != Some(PACK_SCHEMA_VERSION)
        || payload.get("kind").and_then(serde_json::Value::as_str) != Some("bash-smart")
    {
        return "unsupported or malformed capture schema; rerun the command".into();
    }
    for name in ["stdout", "stderr"] {
        let Some(stream) = payload.get(name) else {
            return format!("{name} metadata missing; rerun the command");
        };
        let Some(path) = stream.get("path").and_then(serde_json::Value::as_str) else {
            return format!("{name} capture path missing; rerun the command");
        };
        if let Err(error) = std::fs::symlink_metadata(path) {
            return format!("{name} capture unavailable at {path}: {error}; rerun the command");
        }
    }
    "hash drift or malformed retained bytes/hash metadata; rerun the command".into()
}

fn relocate_or_refuse(
    store: &greppy_store::Store,
    pack: greppy_store::ExpandPack,
) -> Result<Option<(greppy_store::ExpandPack, StoredRaw)>> {
    let expected = pack
        .summary_json
        .get("content_sha256")
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned);
    if let Some(raw) = pack.payload_json.as_ref().and_then(StoredRaw::decode) {
        if expected.as_deref() == Some(raw.content_sha256.as_str()) {
            return Ok(Some((pack, raw)));
        }
    }
    let Some(expected) = expected else {
        return Ok(None);
    };

    // Packs are immutable in normal operation. If a copied/partially restored
    // row drifted, relocate by content hash to another valid row; never print
    // bytes merely because they occupy the old id.
    let ids = {
        let mut statement = store
            .conn()
            .prepare("SELECT id FROM expand_packs WHERE command = 'bash-smart' AND id <> ?1")
            .map_err(greppy_store::Error::Sqlite)?;
        let ids = statement
            .query_map([&pack.id], |row| row.get::<_, String>(0))
            .map_err(greppy_store::Error::Sqlite)?
            .filter_map(std::result::Result::ok)
            .collect::<Vec<_>>();
        ids
    };
    for id in ids {
        let Some(candidate) = store.get_expand_pack(&id)? else {
            continue;
        };
        if candidate
            .summary_json
            .get("content_sha256")
            .and_then(serde_json::Value::as_str)
            != Some(expected.as_str())
        {
            continue;
        }
        if let Some(raw) = candidate.payload_json.as_ref().and_then(StoredRaw::decode) {
            if raw.content_sha256 == expected {
                return Ok(Some((candidate, raw)));
            }
        }
    }
    Ok(None)
}

fn byte_gate(
    store: &greppy_store::Store,
    id: &str,
    stream: &str,
    candidates: &[LiftedLine],
) -> Vec<LiftedLine> {
    let Some(raw) = store
        .get_expand_pack(id)
        .ok()
        .flatten()
        .and_then(|pack| pack.payload_json.as_ref().and_then(StoredRaw::decode))
    else {
        return Vec::new();
    };
    let lines = split_lines(if stream == "stderr" {
        &raw.stderr
    } else {
        &raw.stdout
    });
    gate_lifts(&lines, candidates)
}

fn gate_lifts(lines: &[RawLine<'_>], candidates: &[LiftedLine]) -> Vec<LiftedLine> {
    candidates
        .iter()
        .filter(|candidate| {
            candidate.line > 0
                && lines
                    .get(candidate.line - 1)
                    .is_some_and(|stored| stored.content == candidate.bytes)
        })
        .cloned()
        .collect()
}

fn folded_middle_bounds(lines: &[RawLine<'_>], exit_code: i32) -> (usize, usize) {
    let tail = if exit_code == 0 {
        SUCCESS_TAIL_LINES
    } else {
        FAILURE_TAIL_LINES
    };
    let head_end = HEAD_LINES.min(lines.len());
    let tail_start = lines.len().saturating_sub(tail).max(head_end);
    (head_end, tail_start)
}

fn folded_middle_groups(
    lines: &[RawLine<'_>],
    exit_code: i32,
    all_groups: &[CollapseGroup],
) -> Vec<CollapseGroup> {
    let (head_end, tail_start) = folded_middle_bounds(lines, exit_code);
    all_groups
        .iter()
        .filter_map(|group| {
            let start = group.start.max(head_end + 1);
            let end = group.end.min(tail_start);
            (start <= end).then(|| CollapseGroup {
                start: start - head_end,
                end: end - head_end,
                representative: lines[start - 1].raw.to_vec(),
                template: group.template.clone(),
            })
        })
        .collect()
}

fn displayed_middle_lines(
    lines: &[RawLine<'_>],
    exit_code: i32,
    groups: &[CollapseGroup],
    lifted: &[LiftedLine],
) -> Vec<usize> {
    let (head_end, tail_start) = folded_middle_bounds(lines, exit_code);
    let mut displayed = groups
        .iter()
        .filter(|group| group.count() > 1)
        .map(|group| head_end + group.start)
        .collect::<Vec<_>>();
    displayed.extend(
        lifted
            .iter()
            .filter(|line| line.line > head_end && line.line <= tail_start)
            .map(|line| line.line),
    );
    displayed.sort_unstable();
    displayed.dedup();
    displayed
}

fn hidden_middle_ranges(
    head_end: usize,
    tail_start: usize,
    displayed: &[usize],
) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut range_start = None;
    for line in (head_end + 1)..=tail_start {
        if displayed.binary_search(&line).is_ok() {
            if let Some(start) = range_start.take() {
                ranges.push((start, line - 1));
            }
        } else if range_start.is_none() {
            range_start = Some(line);
        }
    }
    if let Some(start) = range_start {
        ranges.push((start, tail_start));
    }
    ranges
}

fn full_line_range(lines: &[RawLine<'_>]) -> Vec<(usize, usize)> {
    (!lines.is_empty())
        .then_some((1, lines.len()))
        .into_iter()
        .collect()
}

fn expansion_ranges(
    lines: &[RawLine<'_>],
    exit_code: i32,
    groups: &[CollapseGroup],
    lifted: &[LiftedLine],
) -> Vec<(usize, usize)> {
    let (head_end, tail_start) = folded_middle_bounds(lines, exit_code);
    let displayed = displayed_middle_lines(lines, exit_code, groups, lifted);
    let hidden = hidden_middle_ranges(head_end, tail_start, &displayed);
    if hidden.is_empty() {
        full_line_range(lines)
    } else {
        hidden
    }
}

fn pack_line_ranges(pack: &greppy_store::ExpandPack, line_count: usize) -> Vec<(usize, usize)> {
    if let Some(raw_ranges) = pack
        .summary_json
        .get("line_ranges")
        .and_then(serde_json::Value::as_array)
    {
        return raw_ranges
            .iter()
            .filter_map(|range| {
                let range = range.as_array()?;
                let start = usize::try_from(range.first()?.as_u64()?).ok()?.max(1);
                let end = usize::try_from(range.get(1)?.as_u64()?)
                    .ok()?
                    .min(line_count);
                (start <= end).then_some((start, end))
            })
            .collect();
    }

    let start = pack
        .summary_json
        .get("start_line")
        .and_then(serde_json::Value::as_u64)
        .and_then(|line| usize::try_from(line).ok())
        .unwrap_or(1)
        .max(1);
    (start <= line_count)
        .then_some((start, line_count))
        .into_iter()
        .collect()
}

/// Inclusive 1-based line ranges, the shape every expansion page speaks in.
type LineRanges = Vec<(usize, usize)>;

fn take_range_page(ranges: &[(usize, usize)], page_lines: usize) -> (LineRanges, LineRanges) {
    let mut page = Vec::new();
    let mut remaining = Vec::new();
    let mut available = page_lines;
    for &(start, end) in ranges {
        let count = end - start + 1;
        if available == 0 {
            remaining.push((start, end));
        } else if count <= available {
            page.push((start, end));
            available -= count;
        } else {
            page.push((start, start + available - 1));
            remaining.push((start + available, end));
            available = 0;
        }
    }
    (page, remaining)
}

fn skip_range_lines(ranges: &[(usize, usize)], mut offset: usize) -> (LineRanges, LineRanges) {
    let mut skipped = Vec::new();
    let mut remaining = Vec::new();
    for &(start, end) in ranges {
        let count = end - start + 1;
        if offset == 0 {
            remaining.push((start, end));
        } else if offset >= count {
            skipped.push((start, end));
            offset -= count;
        } else {
            skipped.push((start, start + offset - 1));
            remaining.push((start + offset, end));
            offset = 0;
        }
    }
    (skipped, remaining)
}

fn take_range_byte_page(
    ranges: &[(usize, usize)],
    lines: &[RawLine<'_>],
    max_bytes: Option<usize>,
) -> (LineRanges, LineRanges, Option<usize>) {
    let Some(max_bytes) = max_bytes else {
        return (ranges.to_vec(), Vec::new(), None);
    };
    let mut keep = 0usize;
    let mut used = 0usize;
    let mut oversized = None;
    'outer: for &(start, end) in ranges {
        for line in &lines[start - 1..end] {
            let bytes = line.raw.len();
            if keep == 0 && bytes > max_bytes {
                keep = 1;
                oversized = Some(bytes);
                break 'outer;
            }
            if used.saturating_add(bytes) > max_bytes {
                break 'outer;
            }
            used += bytes;
            keep += 1;
        }
    }
    let (page, remaining) = take_range_page(ranges, keep);
    (page, remaining, oversized)
}

fn take_range_json_page(
    ranges: &[(usize, usize)],
    lines: &[RawLine<'_>],
    encoded_budget: Option<usize>,
) -> (LineRanges, LineRanges, Option<usize>) {
    let Some(encoded_budget) = encoded_budget else {
        return (ranges.to_vec(), Vec::new(), None);
    };
    let mut keep = 0usize;
    let mut encoded = 0usize;
    let mut oversized = None;
    'outer: for &(start, end) in ranges {
        for line in &lines[start - 1..end] {
            // Pretty JSON renders each hex string with quotes, indentation,
            // an optional comma, and a newline. Twelve bytes is a strict
            // upper bound for that framing at this fixed nesting depth.
            let line_encoded = line.raw.len().saturating_mul(2).saturating_add(12);
            if keep == 0 && line_encoded > encoded_budget {
                keep = 1;
                oversized = Some(line.raw.len());
                break 'outer;
            }
            if encoded.saturating_add(line_encoded) > encoded_budget {
                break 'outer;
            }
            encoded += line_encoded;
            keep += 1;
        }
    }
    let (page, remaining) = take_range_page(ranges, keep);
    (page, remaining, oversized)
}

fn range_byte_count(ranges: &[(usize, usize)], lines: &[RawLine<'_>]) -> usize {
    ranges
        .iter()
        .flat_map(|(start, end)| &lines[start - 1..*end])
        .map(|line| line.raw.len())
        .sum()
}

fn range_line_count(ranges: &[(usize, usize)]) -> usize {
    ranges.iter().map(|(start, end)| end - start + 1).sum()
}

fn write_line_ranges(writer: &mut dyn Write, lines: &[RawLine<'_>], ranges: &[(usize, usize)]) {
    for &(start, end) in ranges {
        for line in &lines[start - 1..end] {
            let _ = writer.write_all(line.raw);
        }
    }
}

fn display_line_ranges(ranges: &[(usize, usize)]) -> String {
    if ranges.len() == 1 {
        let (start, end) = ranges[0];
        if start == end {
            return format!("line {start}");
        }
        return format!("lines {start}-{end}");
    }
    let joined = ranges
        .iter()
        .map(|(start, end)| {
            if start == end {
                start.to_string()
            } else {
                format!("{start}-{end}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("lines {joined}")
}

fn render_without_pack(
    stderr: bool,
    raw: &StoredRaw,
    lines: &[RawLine<'_>],
    exit_code: i32,
    groups: &[CollapseGroup],
    lifted: &[LiftedLine],
) {
    let stream = if stderr { "stderr" } else { "stdout" };
    if let Some(path) = raw.payload[stream]["path"].as_str() {
        // The spool already exists independently of SQLite and remains available
        // after this command exits. Never invent an expand ID or hide raw output
        // without a recovery location. Debug formatting quotes the path as data,
        // not as a shell command (TMPDIR may contain shell metacharacters).
        let recovery = format!("raw log {path:?}; read with greppy read-file");
        render_folded(stderr, lines, exit_code, &recovery, groups, lifted);
    } else {
        write_stream(stderr, if stderr { &raw.stderr } else { &raw.stdout });
    }
}

fn render_folded(
    stderr: bool,
    lines: &[RawLine<'_>],
    exit_code: i32,
    recovery: &str,
    groups: &[CollapseGroup],
    lifted: &[LiftedLine],
) {
    // An empty capture has nothing to fold and must not invent a partial-output
    // line or an expand id for zero bytes.
    if lines.is_empty() {
        return;
    }
    let mut writer: Box<dyn Write> = if stderr {
        Box::new(std::io::stderr().lock())
    } else {
        Box::new(std::io::stdout().lock())
    };
    let (head_end, tail_start) = folded_middle_bounds(lines, exit_code);

    // Head and tail are literal raw bytes unless an individual line exceeds
    // the display bound; the raw spool and explicit expansion remain exact.
    for line in &lines[..head_end] {
        let _ = preview::write_line(&mut writer, line.raw);
    }
    ensure_newline_after_raw(&mut writer, lines, head_end.checked_sub(1));

    let displayed = displayed_middle_lines(lines, exit_code, groups, lifted);
    let hidden_ranges = hidden_middle_ranges(head_end, tail_start, &displayed);
    let mut next_line = head_end + 1;
    // Mark each omission BEFORE the next retained value, in source order.
    // Otherwise unrelated JSON arrays can appear stitched into one array.
    for &number in &displayed {
        if next_line < number {
            render_hidden_gap(&mut writer, next_line, number - 1, recovery, groups);
        }
        if let Some(line) = lifted.iter().find(|line| line.line == number) {
            let _ = write!(writer, "{}:", line.line);
            let _ = preview::write_line(&mut writer, &line.bytes);
            if !line.bytes.ends_with(b"\n") {
                let _ = writer.write_all(b"\n");
            }
        } else {
            let _ = preview::write_line(&mut writer, lines[number - 1].raw);
            ensure_newline_after_raw(&mut writer, lines, Some(number - 1));
        }
        next_line = number + 1;
    }
    if next_line <= tail_start {
        render_hidden_gap(&mut writer, next_line, tail_start, recovery, groups);
    }
    if hidden_ranges.is_empty() {
        let _ = writeln!(writer, "… partial output — {recovery}");
    }
    for line in &lines[tail_start..] {
        let _ = preview::write_line(&mut writer, line.raw);
    }
}

fn render_hidden_gap(
    writer: &mut dyn Write,
    start: usize,
    end: usize,
    recovery: &str,
    groups: &[CollapseGroup],
) {
    let hidden_count = end - start + 1;
    let range_text = display_line_ranges(&[(start, end)]);
    if groups.len() == 1
        && groups[0].count() > 1
        && !preview::oversized(groups[0].template.as_bytes())
    {
        let noun = if hidden_count == 1 {
            "repeat"
        } else {
            "repeats"
        };
        let _ = writeln!(
            writer,
            "… {range_text} ({hidden_count} collapsed `{}` {noun}) — {recovery}",
            groups[0].template
        );
    } else {
        let noun = if hidden_count == 1 { "line" } else { "lines" };
        let _ = writeln!(
            writer,
            "… {range_text} ({hidden_count} collapsed {noun}) — {recovery}"
        );
    }
}

fn ensure_newline_after_raw(
    writer: &mut dyn Write,
    lines: &[RawLine<'_>],
    last_index: Option<usize>,
) {
    if last_index.is_some_and(|index| !lines[index].raw.ends_with(b"\n")) {
        let _ = writer.write_all(b"\n");
    }
}

// Novelty is an optional supplement to complete mechanical diagnostics and
// expandable raw output. Bound it to one GPU batch per stream even for huge
// failed-build logs, sampling across the hidden output rather than its prefix.
fn novelty_candidate_indices(groups: &[CollapseGroup], line_count: usize) -> Vec<usize> {
    let middle_end = line_count.saturating_sub(SUCCESS_TAIL_LINES);
    let eligible = groups
        .iter()
        .enumerate()
        .filter(|(_, group)| {
            group.count() == 1 && group.start > HEAD_LINES && group.start <= middle_end
        })
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    if eligible.is_empty() {
        return Vec::new();
    }
    // The weighted centroid needs representative routine output, otherwise a
    // lone anomaly becomes its own baseline and can never be lifted. Reserve
    // up to half a batch for the largest repeated groups; rank_novelty still
    // permits only hidden singletons as the final lifted lines.
    let mut baseline = groups
        .iter()
        .enumerate()
        .filter(|(_, group)| group.count() > 1)
        .map(|(index, group)| (index, group.count()))
        .collect::<Vec<_>>();
    baseline.sort_unstable_by_key(|(index, count)| (std::cmp::Reverse(*count), *index));
    baseline.truncate(EMBED_BATCH_LINES / 2);
    let budget = EMBED_BATCH_LINES - baseline.len();
    let mut selected = if eligible.len() <= budget {
        eligible
    } else {
        (0..budget)
            .map(|slot| eligible[slot * (eligible.len() - 1) / (budget - 1)])
            .collect()
    };
    selected.extend(baseline.into_iter().map(|(index, _)| index));
    selected.sort_unstable();
    selected
}

fn novelty_lifts(
    lines: &[RawLine<'_>],
    groups: &[CollapseGroup],
    root: Option<&str>,
) -> Vec<LiftedLine> {
    let candidates = novelty_candidate_indices(groups, lines.len());
    if candidates.is_empty() {
        return Vec::new();
    }
    if test_inference_skipped() {
        return Vec::new();
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (lines, root);
        return Vec::new();
    }
    #[cfg(any(unix, windows))]
    {
        let args = EmbeddingCliArgs {
            device: None,
            no_gpu: false,
        };
        let Some(cfg) = embedding_config_if_daemon_ready_with(
            args,
            embedding_config_for_daemon_probe,
            embed_daemon::status,
            || embedding_config_optional(args),
        ) else {
            return Vec::new();
        };
        let _ = root;
        let mut provider = embed_daemon::DaemonCodeEmbeddingProvider::new(&cfg);
        let mut embedded = Vec::<(usize, Vec<f32>)>::new();
        for chunk in candidates.chunks(EMBED_BATCH_LINES) {
            let texts = chunk
                .iter()
                .map(|index| std::str::from_utf8(&groups[*index].representative).ok())
                .collect::<Vec<_>>();
            let valid = texts
                .iter()
                .enumerate()
                .filter_map(|(index, text)| text.map(|text| (index, (None, text))))
                .collect::<Vec<_>>();
            if valid.is_empty() {
                continue;
            }
            let docs = valid.iter().map(|(_, doc)| *doc).collect::<Vec<_>>();
            let Ok(vectors) = provider.embed_code_documents(&docs) else {
                return Vec::new();
            };
            if vectors.len() != valid.len() {
                return Vec::new();
            }
            for ((index, _), vector) in valid.into_iter().zip(vectors) {
                embedded.push((chunk[index], vector));
            }
        }
        rank_novelty(lines, groups, &embedded)
    }
}

#[cfg(any(unix, windows))]
fn embedding_config_if_daemon_ready_with<P, S, M>(
    args: EmbeddingCliArgs<'_>,
    probe: P,
    status: S,
    materialize: M,
) -> Option<EmbeddingModelConfig>
where
    P: FnOnce(EmbeddingCliArgs<'_>) -> Result<Option<EmbeddingModelConfig>>,
    S: FnOnce(&EmbeddingModelConfig, &str) -> serde_json::Value,
    M: FnOnce() -> Result<Option<EmbeddingModelConfig>>,
{
    let Ok(Some(probe_cfg)) = probe(args) else {
        return None;
    };
    let key = embedding_query_cache_key(&probe_cfg);
    if status(&probe_cfg, &key)
        .get("state")
        .and_then(serde_json::Value::as_str)
        != Some("ready")
    {
        return None;
    }
    let Ok(Some(cfg)) = materialize() else {
        return None;
    };
    debug_assert_eq!(key, embedding_query_cache_key(&cfg));
    Some(cfg)
}

fn rank_novelty(
    lines: &[RawLine<'_>],
    groups: &[CollapseGroup],
    embedded: &[(usize, Vec<f32>)],
) -> Vec<LiftedLine> {
    let Some(width) = embedded.first().map(|(_, vector)| vector.len()) else {
        return Vec::new();
    };
    if width == 0 || embedded.iter().any(|(_, vector)| vector.len() != width) {
        return Vec::new();
    }
    let mut centroid = vec![0.0f32; width];
    let mut total_weight = 0.0f32;
    for (group_index, vector) in embedded {
        let weight = groups[*group_index].count() as f32;
        total_weight += weight;
        let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-12);
        for (sum, value) in centroid.iter_mut().zip(vector) {
            *sum += (*value / norm) * weight;
        }
    }
    if total_weight == 0.0 {
        return Vec::new();
    }
    for value in &mut centroid {
        *value /= total_weight;
    }
    let centroid_norm = centroid
        .iter()
        .map(|value| value * value)
        .sum::<f32>()
        .sqrt()
        .max(1e-12);
    for value in &mut centroid {
        *value /= centroid_norm;
    }

    let mut distances = Vec::new();
    let mut weighted_sum = 0.0f32;
    let mut weighted_square_sum = 0.0f32;
    for (group_index, vector) in embedded {
        let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-12);
        let cosine = vector
            .iter()
            .zip(&centroid)
            .map(|(value, center)| (*value / norm) * center)
            .sum::<f32>()
            .clamp(-1.0, 1.0);
        let distance = 1.0 - cosine;
        let weight = groups[*group_index].count() as f32;
        weighted_sum += distance * weight;
        weighted_square_sum += distance * distance * weight;
        distances.push((*group_index, distance));
    }
    let mean = weighted_sum / total_weight;
    let variance = (weighted_square_sum / total_weight - mean * mean).max(0.0);
    let threshold = NOVELTY_DISTANCE_FLOOR.max(mean + 1.5 * variance.sqrt());
    let middle_end = lines.len().saturating_sub(SUCCESS_TAIL_LINES);
    distances.retain(|(group_index, distance)| {
        let group = &groups[*group_index];
        group.count() == 1
            && group.start > HEAD_LINES
            && group.start <= middle_end
            && *distance >= threshold
            && !is_success_status(lines[group.start - 1].content)
    });
    distances.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.0.cmp(&right.0))
    });
    distances
        .into_iter()
        .take(NOVELTY_TOP_K)
        .map(|(group_index, _)| LiftedLine {
            line: groups[group_index].start,
            bytes: lines[groups[group_index].start - 1].content.to_vec(),
        })
        .collect()
}

fn collapse_groups(lines: &[RawLine<'_>]) -> Vec<CollapseGroup> {
    let mut groups = Vec::new();
    let mut index = 0usize;
    while index < lines.len() {
        let normalized = normalized_template(lines[index].content);
        let mut end = index + 1;
        while end < lines.len()
            && (lines[end].content == lines[index].content
                || normalized.as_ref().is_some_and(|template| {
                    normalized_template(lines[end].content).as_ref() == Some(template)
                }))
        {
            end += 1;
        }
        groups.push(CollapseGroup {
            start: index + 1,
            end,
            representative: lines[index].raw.to_vec(),
            template: normalized
                .map(|(_, display)| display)
                .unwrap_or_else(|| template_display(lines[index].content)),
        });
        index = end;
    }
    groups
}

fn normalized_template(line: &[u8]) -> Option<(String, String)> {
    let text = std::str::from_utf8(line).ok()?;
    let masked = PATH_TEMPLATE_RE.replace_all(text, "<PATH>");
    let masked = HEX_TEMPLATE_RE.replace_all(&masked, "<HEX>");
    let masked = DIGITS_TEMPLATE_RE.replace_all(&masked, "<N>");
    // A wall of bare counters (`seq 1 500`) contains no stable shape worth
    // collapsing. Keep enough alphabetic context to distinguish a template
    // from values that merely happen to share a primitive type.
    if masked.chars().filter(|ch| ch.is_alphabetic()).count() < 4 {
        return None;
    }
    let display = masked
        .replace("<PATH>", "…")
        .replace("<HEX>", "…")
        .replace("<N>", "…");
    Some((masked.into_owned(), display))
}

fn template_display(line: &[u8]) -> String {
    String::from_utf8_lossy(line).into_owned()
}

fn split_lines(bytes: &[u8]) -> Vec<RawLine<'_>> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            let physical = &bytes[start..index];
            // Carriage-return progress rewrites are one displayed line. Keep
            // every stored byte in `raw`, but classify/collapse the final
            // visible rewrite rather than counting each update as a line.
            // A final CR is the CRLF terminator, not an empty rewrite.
            let content_end = if physical.ends_with(b"\r") {
                index - 1
            } else {
                index
            };
            let rewrite_start = bytes[start..content_end]
                .iter()
                .rposition(|byte| *byte == b'\r')
                .map(|position| start + position + 1)
                .unwrap_or(start);
            lines.push(RawLine {
                content: &bytes[rewrite_start..content_end],
                raw: &bytes[start..=index],
            });
            start = index + 1;
        }
    }
    if start < bytes.len() {
        let physical = &bytes[start..];
        let rewrite_start = physical
            .iter()
            .rposition(|byte| *byte == b'\r')
            .map(|position| start + position + 1)
            .unwrap_or(start);
        lines.push(RawLine {
            content: &bytes[rewrite_start..],
            raw: &bytes[start..],
        });
    }
    lines
}

fn write_stream(stderr: bool, bytes: &[u8]) {
    if stderr {
        let _ = preview::write_stream(&mut std::io::stderr().lock(), bytes);
    } else {
        let _ = preview::write_stream(&mut std::io::stdout().lock(), bytes);
    }
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn combined_sha256(stdout: &[u8], stderr: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"stdout\0");
    hasher.update((stdout.len() as u64).to_le_bytes());
    hasher.update(stdout);
    hasher.update(b"stderr\0");
    hasher.update((stderr.len() as u64).to_le_bytes());
    hasher.update(stderr);
    format!("{:x}", hasher.finalize())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn argv_for_metadata(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| format!("{arg:?}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_window_preserves_disjoint_ranges_and_advances_without_gaps() {
        let ranges = vec![(2, 4), (7, 10)];
        let (skipped, remaining) = skip_range_lines(&ranges, 2);
        assert_eq!(skipped, vec![(2, 3)]);
        assert_eq!(remaining, vec![(4, 4), (7, 10)]);

        let (page, remaining) = take_range_page(&remaining, 3);
        assert_eq!(page, vec![(4, 4), (7, 8)]);
        assert_eq!(remaining, vec![(9, 10)]);
        assert_eq!(range_line_count(&skipped), 2);
        assert_eq!(range_line_count(&page), 3);
        assert_eq!(range_line_count(&remaining), 2);
    }

    #[test]
    fn expand_byte_window_keeps_complete_lines_and_reports_oversized_first_line() {
        let raw = b"one\ntwo-two\nthree\n";
        let lines = split_lines(raw);
        let ranges = vec![(1, 3)];

        let (page, remaining, oversized) = take_range_byte_page(&ranges, &lines, Some(12));
        assert_eq!(page, vec![(1, 2)]);
        assert_eq!(remaining, vec![(3, 3)]);
        assert_eq!(range_byte_count(&page, &lines), 12);
        assert_eq!(oversized, None);

        let (page, remaining, oversized) = take_range_byte_page(&ranges, &lines, Some(3));
        assert_eq!(page, vec![(1, 1)]);
        assert_eq!(remaining, vec![(2, 3)]);
        assert_eq!(oversized, Some(4));
        assert_eq!(write_ranges_to_vec(&lines, &page), b"one\n");
    }

    #[test]
    fn expand_json_window_accounts_for_each_short_lines_encoding_overhead() {
        let raw = b"x\n".repeat(400);
        let lines = split_lines(&raw);
        let ranges = vec![(1, 400)];
        let encoded_budget = 3_000 - EXPAND_JSON_METADATA_RESERVE;
        let (page, remaining, oversized) =
            take_range_json_page(&ranges, &lines, Some(encoded_budget));
        let kept = range_line_count(&page);
        assert!(kept > 0 && kept < 400);
        assert_eq!(range_line_count(&remaining), 400 - kept);
        assert_eq!(oversized, None);
        let hex = page
            .iter()
            .flat_map(|(start, end)| lines[start - 1..*end].iter())
            .map(|line| hex_encode(line.raw))
            .collect::<Vec<_>>();
        assert!(serde_json::to_vec_pretty(&hex).unwrap().len() <= encoded_budget);
    }

    fn write_ranges_to_vec(lines: &[RawLine<'_>], ranges: &[(usize, usize)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_line_ranges(&mut bytes, lines, ranges);
        bytes
    }

    #[cfg(any(unix, windows))]
    fn deterministic_daemon_probe_config() -> EmbeddingModelConfig {
        let (gguf, tokenizer) = embeddinggemma_assets::identity_paths();
        let source = EmbeddingModelSource::Gguf {
            gguf: gguf.into(),
            tokenizer: tokenizer.into(),
        };
        let source_digest = embedding_source_content_digest(&source).unwrap();
        let model_id = format!("{DEFAULT_EMBEDDINGGEMMA_MODEL_ID}@sha256:{source_digest}");
        let mut embedded = Sha256::new();
        for (name, digest) in [
            (
                "embeddinggemma-300M-Q4_K.gguf",
                env!("GREPPY_EMBEDDED_GGUF_SHA"),
            ),
            ("tokenizer.json", env!("GREPPY_EMBEDDED_TOK_SHA")),
        ] {
            embedded.update(name.as_bytes());
            embedded.update([0]);
            embedded.update(digest.as_bytes());
            embedded.update([0]);
        }
        let embedded_model_id = format!(
            "{DEFAULT_EMBEDDINGGEMMA_MODEL_ID}@sha256:{:x}",
            embedded.finalize()
        );
        assert_eq!(model_id, embedded_model_id);
        EmbeddingModelConfig {
            model_id,
            source,
            max_length: None,
            device: "auto".parse().expect("auto device preference"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn spool_directory_uses_effective_private_temp_namespace() {
        use std::os::unix::fs::PermissionsExt;

        let dir = spool_dir().expect("sandbox-shared spool");
        assert!(dir.starts_with(std::env::temp_dir()));
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn retained_capture_survives_spool_cleanup_and_rejects_tampering() {
        let dir = std::env::temp_dir().join(format!("greppy-retention-{}", spool_token()));
        std::fs::create_dir_all(&dir).unwrap();
        let capture = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            CapturedStream {
                path,
                timestamps_path: dir.join(format!("{name}.times")),
                byte_len: bytes.len() as u64,
                line_count: 1,
                sha256: sha256(bytes),
            }
        };
        let raw = StoredRaw::from_capture(
            capture("stdout", b"\0\xff\r\n"),
            capture("stderr", b"error[E0308]: mismatch\n"),
        )
        .unwrap();
        let legacy = raw.payload.clone();
        let store_dir =
            std::env::temp_dir().join(format!("greppy-retention-store-{}", spool_token()));
        std::fs::create_dir_all(&store_dir).unwrap();
        let store = greppy_store::Store::open(&store_dir.join("graph.db")).unwrap();
        let payload = store
            .retain_bash_smart_capture(&raw.payload, &raw.stdout, &raw.stderr)
            .unwrap();
        let serialized = serde_json::to_string(&payload).unwrap();
        assert!(
            serialized.len() < 4096,
            "rows contain metadata, never captured bytes"
        );
        let payload: serde_json::Value = serde_json::from_str(&serialized).unwrap();
        assert!(StoredRaw::decode(&legacy).is_some());
        std::fs::write(dir.join("stdout"), b"changed spool").unwrap();
        assert!(
            StoredRaw::decode(&legacy).is_none(),
            "legacy drift remains refused"
        );
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
        let decoded =
            StoredRaw::decode(&payload).expect("retained artifacts outlive capture TMPDIR");
        assert_eq!(decoded.stdout, b"\0\xff\r\n");
        assert_eq!(decoded.stderr, b"error[E0308]: mismatch\n");
        assert!(StoredRaw::decode(&legacy).is_none());
        assert!(decode_capture_stream(&legacy["stderr"])
            .unwrap_err()
            .contains("capture unavailable"));
        let retained_stdout = Path::new(payload["stdout"]["path"].as_str().unwrap());
        std::fs::write(retained_stdout, b"\0\xff\n\n").unwrap();
        assert!(
            StoredRaw::decode(&payload).is_none(),
            "same-length artifact tamper fails hashes"
        );
        std::fs::write(retained_stdout, b"\0\xff\r\n").unwrap();
        let mut tampered = payload.clone();
        tampered["content_sha256"] = serde_json::json!("wrong combined hash");
        assert!(StoredRaw::decode(&tampered).is_none());
        let root = Path::new(payload["retained_artifact_dir"].as_str().unwrap());
        let _lease = greppy_core::cache::acquire_named_lock_in(
            root,
            "capture",
            greppy_core::cache::LockMode::Exclusive,
            false,
        )
        .unwrap()
        .unwrap();
        for name in ["stdout", "stderr"] {
            std::fs::remove_file(payload[name]["path"].as_str().unwrap()).unwrap();
        }
        std::fs::remove_dir(retained_stdout.parent().unwrap()).unwrap();
        drop(_lease);
        std::fs::remove_dir_all(store_dir).unwrap();
    }

    #[test]
    fn large_capture_keeps_continuation_rows_small_and_shared() {
        let dir = std::env::temp_dir().join(format!("greppy-retention-rows-{}", spool_token()));
        std::fs::create_dir_all(&dir).unwrap();
        let stdout = vec![b'x'; 1024 * 1024];
        let stderr = Vec::new();
        let content_sha256 = combined_sha256(&stdout, &stderr);
        let payload = serde_json::json!({
            "schema_version": PACK_SCHEMA_VERSION, "kind": "bash-smart",
            "content_sha256": content_sha256, "retained_until": unix_now_secs() + 300,
            "stdout": {"sha256": sha256(&stdout), "path": dir.join("original.stdout")},
            "stderr": {"sha256": sha256(&stderr), "path": dir.join("original.stderr")},
        });
        let raw = StoredRaw {
            stdout,
            stderr,
            content_sha256,
            payload,
        };
        let unavailable = greppy_store::Store::open_memory().unwrap();
        assert!(insert_pack(&unavailable, "test", "test", &raw, "stdout", &[(1, 1)]).is_err());
        let count: i64 = unavailable
            .conn()
            .query_row("SELECT count(*) FROM expand_packs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0, "failed persistence must not advertise a handle");
        let store = greppy_store::Store::open(&dir.join("graph.db")).unwrap();
        let id = insert_pack(&store, "test", "test", &raw, "stdout", &[(1, 1)]).unwrap();
        let initial = store.get_expand_pack(&id).unwrap().unwrap();
        let retained = initial.payload_json.as_ref().unwrap();
        let decoded = StoredRaw::decode(retained).unwrap();
        for _ in 0..3 {
            let next =
                insert_continuation_pack(&store, &initial, &decoded, "stdout", &[(1, 1)]).unwrap();
            let next = store.get_expand_pack(&next).unwrap().unwrap();
            assert_eq!(
                next.payload_json.as_ref().unwrap()["stdout"]["path"],
                retained["stdout"]["path"]
            );
            assert_eq!(next.expires_at, initial.expires_at);
        }
        let largest: i64 = store
            .conn()
            .query_row(
                "SELECT max(length(payload_json)) FROM expand_packs",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            largest < 4096,
            "megabyte capture and continuations keep rows small: {largest}"
        );
        let path = Path::new(retained["stdout"]["path"].as_str().unwrap());
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            2,
            "one shared artifact pair"
        );
        let root = Path::new(retained["retained_artifact_dir"].as_str().unwrap());
        let _lease = greppy_core::cache::acquire_named_lock_in(
            root,
            "capture",
            greppy_core::cache::LockMode::Exclusive,
            false,
        )
        .unwrap()
        .unwrap();
        for name in ["stdout", "stderr"] {
            std::fs::remove_file(retained[name]["path"].as_str().unwrap()).unwrap();
        }
        std::fs::remove_dir(path.parent().unwrap()).unwrap();
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bare_counters_do_not_template_collapse() {
        let raw = b"1\n2\n3\n";
        let groups = collapse_groups(&split_lines(raw));
        assert_eq!(groups.len(), 3);
    }

    #[test]
    fn stable_digit_template_collapses_arithmetically() {
        let raw = b"routine line 1\nroutine line 2\nroutine line 3\n";
        let groups = collapse_groups(&split_lines(raw));
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].count(), 3);
        assert_eq!(groups[0].template, "routine line …");
    }

    #[test]
    fn folded_groups_clipped_from_full_collapse_match_direct_middle_collapse() {
        let mut raw = Vec::new();
        for line in 1..=100 {
            if line <= 25 || line >= 70 {
                writeln!(raw, "routine line {line}").unwrap();
            } else {
                writeln!(raw, "steady state").unwrap();
            }
        }
        let lines = split_lines(&raw);
        let all_groups = collapse_groups(&lines);
        let clipped = folded_middle_groups(&lines, 0, &all_groups);
        let (head_end, tail_start) = folded_middle_bounds(&lines, 0);
        let direct = collapse_groups(&lines[head_end..tail_start]);

        assert_eq!(clipped.len(), direct.len());
        for (clipped, direct) in clipped.iter().zip(&direct) {
            assert_eq!(clipped.start, direct.start);
            assert_eq!(clipped.end, direct.end);
            assert_eq!(clipped.representative, direct.representative);
            assert_eq!(clipped.template, direct.template);
        }
    }

    #[test]
    fn novelty_work_is_bounded_and_spans_large_failed_output() {
        let groups = (1..=10_000)
            .map(|line| CollapseGroup {
                start: line,
                end: line,
                representative: format!("context line {line}").into_bytes(),
                template: String::new(),
            })
            .collect::<Vec<_>>();
        let selected = novelty_candidate_indices(&groups, 10_000);
        assert!(
            selected.len() <= 16,
            "optional log analysis must use at most one batch"
        );
        assert!(selected.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(selected.iter().all(|index| {
            let line = groups[*index].start;
            line > HEAD_LINES && line <= 10_000 - SUCCESS_TAIL_LINES
        }));
        for quarter in 0..4 {
            assert!(
                selected.iter().any(|index| {
                    let line = groups[*index].start;
                    line > quarter * 2_500 && line <= (quarter + 1) * 2_500
                }),
                "sampling must cover the whole log, including late anomalies"
            );
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn unavailable_daemon_does_not_enter_materializing_path() {
        let args = EmbeddingCliArgs {
            device: None,
            no_gpu: false,
        };
        let materialized = std::cell::Cell::new(false);
        let cfg = embedding_config_if_daemon_ready_with(
            args,
            |_| Ok(Some(deterministic_daemon_probe_config())),
            |_, _| serde_json::json!({"state": "unavailable"}),
            || {
                materialized.set(true);
                embedding_config_optional(args)
            },
        );
        assert!(cfg.is_none());
        assert!(!materialized.get());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn ready_daemon_preserves_materializing_novelty_path() {
        let args = EmbeddingCliArgs {
            device: None,
            no_gpu: false,
        };
        let materialized = std::cell::Cell::new(false);
        let cfg = embedding_config_if_daemon_ready_with(
            args,
            |_| Ok(Some(deterministic_daemon_probe_config())),
            |_, _| serde_json::json!({"state": "ready"}),
            || {
                materialized.set(true);
                Ok(Some(deterministic_daemon_probe_config()))
            },
        );
        assert!(cfg.is_some());
        assert!(materialized.get());
    }

    #[test]
    fn alphabetic_failed_log_fixture_reaches_novelty_candidates() {
        let output = (0..128)
            .map(|i| {
                let name = (0..4)
                    .map(|place| char::from(b'a' + ((i / 26usize.pow(place)) % 26) as u8))
                    .collect::<String>();
                format!("fn source_{name}() {{ error.next_action(); }}\n")
            })
            .collect::<String>();
        let lines = split_lines(output.as_bytes());
        assert!(lines.len() > SHORT_TOTAL_LINES);
        let groups = collapse_groups(&lines);
        assert_eq!(
            groups.len(),
            lines.len(),
            "alphabetic identifiers stay distinct"
        );
        assert!(!novelty_candidate_indices(&groups, lines.len()).is_empty());
    }

    #[test]
    fn novelty_sampling_retains_repeated_background_for_a_single_anomaly() {
        let output = format!(
            "{}novel anomaly\n{}",
            "routine output\n".repeat(64),
            "routine output\n".repeat(64),
        );
        let lines = split_lines(output.as_bytes());
        let groups = collapse_groups(&lines);
        let selected = novelty_candidate_indices(&groups, lines.len());
        assert!(selected.len() <= EMBED_BATCH_LINES);
        assert!(selected.iter().any(|index| groups[*index].count() > 1));
        let embedded = selected
            .into_iter()
            .map(|index| {
                let vector = if groups[index].count() == 1 {
                    vec![0.0, 1.0]
                } else {
                    vec![1.0, 0.0]
                };
                (index, vector)
            })
            .collect::<Vec<_>>();
        let lifted = rank_novelty(&lines, &groups, &embedded);
        assert_eq!(lifted.len(), 1);
        assert_eq!(lifted[0].line, 65);
        assert_eq!(lifted[0].bytes, b"novel anomaly");
    }

    #[test]
    fn rustfmt_source_diff_is_not_a_compiler_diagnostic() {
        let output = b"Diff in /work/src/lib.rs:42:\n     error.next_action = next.to_owned();\n-    panic!(\"old\");\n+    panic!(\"new\");\n\nerror: real formatter failure after diff\n";
        for (stdout, stderr) in [(output.as_slice(), &b""[..]), (&b""[..], output.as_slice())] {
            let blocks = detect_blocks(&split_lines(stdout), &split_lines(stderr));
            assert_eq!(blocks.len(), 1, "source excerpts are not failures");
            assert_eq!(blocks[0].kind, BlockKind::Error);
            assert_eq!(
                blocks[0].lines[0].bytes,
                b"error: real formatter failure after diff"
            );
        }
    }

    #[test]
    fn rust_error_field_initializers_are_source_but_diagnostics_remain() {
        let source = split_lines(
            b"error: ClaudeErrorDetail {\n    message: value,\n},\n  error: crate::ClaudeErrorDetail {\n",
        );
        assert!(detect_blocks(&source, &[]).is_empty());
        assert!(detect_blocks(&[], &source).is_empty());
        let matchers = compile_matchers(&["error:".into()]).unwrap();
        assert_eq!(collect_matches(&source, &[], &matchers).len(), 2);

        let diagnostics = split_lines(
            b"error: compiler failed\nerror[E0308]: mismatched types\nerror: ClaudeErrorDetail { unexpected token\nerror: failed to parse {\nfatal error: missing.h: No such file\n",
        );
        for blocks in [
            detect_blocks(&diagnostics, &[]),
            detect_blocks(&[], &diagnostics),
        ] {
            assert_eq!(blocks.len(), 5);
            assert!(blocks.iter().all(|block| block.kind == BlockKind::Error));
        }
    }

    #[test]
    fn split_lines_preserves_exact_line_bytes() {
        let raw = b"a\r\nb\nlast";
        let lines = split_lines(raw);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].content, b"a");
        assert_eq!(lines[0].raw, b"a\r\n");
        assert_eq!(lines[2].raw, b"last");
    }

    #[test]
    fn carriage_return_rewrites_are_one_visible_line() {
        let raw = b"building 10%\rbuilding 90%\r\ndone\n";
        let lines = split_lines(raw);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].content, b"building 90%");
        assert_eq!(lines[0].raw, b"building 10%\rbuilding 90%\r\n");
    }

    #[test]
    fn verdict_ok_without_diagnostics_omits_zero_counts() {
        assert_eq!(verdict_line(0, 0, 0, None), "ok — exit 0");
    }

    #[test]
    fn verdict_ok_with_warnings_prints_warning_count() {
        assert_eq!(verdict_line(0, 0, 3, None), "ok — exit 0, 3 warnings");
    }

    #[test]
    fn verdict_ok_with_error_blocks_is_still_ok() {
        let stdout = split_lines(b"error: marked despite success\n");
        let blocks = detect_blocks(&stdout, &[]);
        let errors = blocks
            .iter()
            .filter(|block| block.kind == BlockKind::Error)
            .count();
        assert_eq!(
            verdict_line(0, errors, 3, None),
            "ok — exit 0, 1 error, 3 warnings"
        );
    }

    #[test]
    fn verdict_failed_always_prints_both_counts() {
        assert_eq!(
            verdict_line(101, 2, 1, None),
            "FAILED — exit 101: 2 errors, 1 warning"
        );
        assert_eq!(
            verdict_line(1, 0, 0, None),
            "FAILED — exit 1: 0 errors, 0 warnings"
        );
    }

    #[test]
    fn verdict_signal_is_annotated() {
        assert_eq!(
            verdict_line(130, 0, 0, Some("SIGINT")),
            "FAILED — exit 130: 0 errors, 0 warnings (SIGINT)"
        );
        assert_eq!(
            verdict_line(137, 0, 0, Some("timeout")),
            "FAILED — exit 137: 0 errors, 0 warnings (timeout)"
        );
    }

    #[test]
    fn verdict_uses_singular_and_plural_nouns() {
        assert_eq!(
            verdict_line(2, 1, 1, None),
            "FAILED — exit 2: 1 error, 1 warning"
        );
        assert_eq!(
            verdict_line(2, 2, 2, None),
            "FAILED — exit 2: 2 errors, 2 warnings"
        );
    }

    #[test]
    fn traceback_indented_and_caused_by_details_join_one_block() {
        let stdout = split_lines(
            b"Traceback (most recent call last):\n  File \"main.py\", line 3\n    run()\ncaused by missing fixture\nordinary tail\n",
        );
        let blocks = detect_blocks(&stdout, &[]);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].kind, BlockKind::Error);
        assert_eq!(blocks[0].lines.len(), 4);
        assert_eq!(blocks[0].lines[3].bytes, b"caused by missing fixture");
    }

    #[test]
    fn zero_failure_counters_are_not_diagnostics_but_real_failures_remain() {
        for text in ["fail 0\n", "failed 0\n", "  FAIL 0  \n"] {
            let lines = split_lines(text.as_bytes());
            assert!(detect_blocks(&lines, &[]).is_empty(), "{text}");
            assert!(detect_blocks(&[], &lines).is_empty(), "{text}");
        }
        for text in ["fail 1\n", "FAIL zero-case: broken\n", "FAIL 0: broken\n"] {
            let lines = split_lines(text.as_bytes());
            let blocks = detect_blocks(&lines, &[]);
            assert_eq!(blocks.len(), 1, "{text}");
            assert_eq!(blocks[0].kind, BlockKind::Error, "{text}");
        }
    }

    #[test]
    fn stderr_origin_alone_does_not_create_a_block() {
        let stderr = split_lines(b"compiler stopped here\n");
        assert!(detect_blocks(&[], &stderr).is_empty());
    }

    #[test]
    fn node_coded_errors_and_pid_warnings_keep_severity_and_details() {
        let errors = split_lines(b"Error [ERR_MODULE_NOT_FOUND]: Cannot find package playwright-core\n    at packageResolve (node:internal/modules/esm/resolve:1:2)\nTypeError [ERR_INVALID_ARG_TYPE]: invalid input\n    at fixture.js:3:4\n");
        let warnings = split_lines(b"(node:42) [MODULE_TYPELESS_PACKAGE_JSON] Warning: reparsing as ES module\n(Use node --trace-warnings to show where the warning was created)\n(node:43) [DEP0040] DeprecationWarning: deprecated module\n(node:44) ExperimentalWarning: experimental API\n(node:45) [MODULE_TYPELESS_PACKAGE_JSON] Warning: another process\n");
        for (stdout, stderr) in [(&errors[..], &warnings[..]), (&warnings[..], &errors[..])] {
            let blocks = detect_blocks(stdout, stderr);
            assert_eq!(
                blocks.iter().filter(|b| b.kind == BlockKind::Error).count(),
                2
            );
            assert_eq!(
                blocks
                    .iter()
                    .filter(|b| b.kind == BlockKind::Warning)
                    .count(),
                4
            );
            assert!(blocks
                .iter()
                .filter(|b| b.kind == BlockKind::Error)
                .all(|b| b.lines.len() == 2));
        }
    }

    #[test]
    fn node_header_lookalikes_are_not_diagnostics() {
        let prose = split_lines(b"Error [ERR_MODULE_NOT_FOUND] is documented\nError [ERR_MODULE_NOT_FOUND]:without-separator\n(node:pid) [DEP0040] Warning: prose\n(node:42) [DEP0040] Warning handling\nconsole.warn('(node:42) [DEP0040] Warning: source')\n");
        assert!(detect_blocks(&prose, &[]).is_empty());
        assert!(detect_blocks(&[], &prose).is_empty());
    }

    #[test]
    fn aapt_xml_elements_are_not_errors_but_diagnostics_remain() {
        let xml = split_lines(b"E: manifest (line=1)\n  A: package=example\n  E: uses-sdk (line=2)\n    A: android:minSdkVersion=26\n\tE: ns:activity.name (line=12)\n");
        assert!(detect_blocks(&xml, &[]).is_empty());
        assert!(detect_blocks(&[], &xml).is_empty());
        for diagnostic in [
            "E: failed to load resource\n",
            "E: manifest (line=1): invalid package\n",
            "E: manifest (line=x)\n",
            "E: manifest (line=1) trailing failure\n",
        ] {
            let lines = split_lines(diagnostic.as_bytes());
            for blocks in [detect_blocks(&lines, &[]), detect_blocks(&[], &lines)] {
                assert_eq!(blocks.len(), 1, "{diagnostic}");
                assert_eq!(blocks[0].kind, BlockKind::Error, "{diagnostic}");
            }
        }
    }

    #[test]
    fn javascript_exception_headers_are_errors_but_prose_and_source_are_not() {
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
            let text = format!("{class}: diagnostic probe\n    at fixture.js:1:7\n");
            let lines = split_lines(text.as_bytes());
            for blocks in [detect_blocks(&lines, &[]), detect_blocks(&[], &lines)] {
                assert_eq!(blocks.len(), 1, "{class}");
                assert_eq!(blocks[0].kind, BlockKind::Error);
            }
        }
        let prose = split_lines(b"SyntaxError handling is documented\nthrow new SyntaxError('source code')\n{\"SyntaxError\": \"data\"}\nSyntaxError:without-separator\n");
        assert!(detect_blocks(&prose, &[]).is_empty());
        assert!(detect_blocks(&[], &prose).is_empty());
    }

    #[test]
    fn error_help_prose_is_not_a_diagnostic_but_explicit_markers_remain() {
        let prose = split_lines(b"Usage: vp lint [OPTIONS]\n  --max-warnings <COUNT>\n      error status if there are too many warning-level rule violations in\n      error handling is configurable\n");
        assert!(detect_blocks(&prose, &[]).is_empty());
        assert!(detect_blocks(&[], &prose).is_empty());
        for diagnostic in [
            "error: lint failed\n",
            "error[E0308]: mismatched types\n",
            "ERROR: unavailable\n",
            "error\n",
            "error TS18003: No inputs were found in config file\n",
            "error MSB1009: Project file does not exist.\n",
            "error NETSDK1045: SDK does not support this target\n",
            "error CS2008: No source files specified\n",
        ] {
            let lines = split_lines(diagnostic.as_bytes());
            for blocks in [detect_blocks(&lines, &[]), detect_blocks(&[], &lines)] {
                assert_eq!(blocks.len(), 1, "{diagnostic}");
                assert_eq!(blocks[0].kind, BlockKind::Error);
            }
        }
    }

    #[test]
    fn fatal_help_prose_requires_a_diagnostic_header() {
        let help = split_lines(b"Usage: pnpm install [options]\n  --reporter <name>\n      fatal errors are always printed\n      fatal error handling is configurable\n      fatal error C1083 handling is configurable\n");
        for blocks in [detect_blocks(&help, &[]), detect_blocks(&[], &help)] {
            assert!(blocks.is_empty());
            assert_eq!(verdict_line(0, blocks.len(), 0, None), "ok — exit 0");
        }
        for diagnostic in [
            "fatal: not a git repository\n",
            "  FATAL: connection unavailable\n",
            "fatal error: missing.h: No such file\n",
            "fatal error C1083: Cannot open include file: missing.h\n",
            "  FATAL ERROR C1001: Internal compiler error\n",
            "fatal\n",
            "src/main.c:12:4: fatal error: missing.h: No such file\n",
        ] {
            let lines = split_lines(diagnostic.as_bytes());
            for blocks in [detect_blocks(&lines, &[]), detect_blocks(&[], &lines)] {
                assert_eq!(blocks.len(), 1, "{diagnostic}");
                assert_eq!(blocks[0].kind, BlockKind::Error);
                assert_eq!(verdict_line(0, 1, 0, None), "ok — exit 0, 1 error");
            }
        }
    }

    #[test]
    fn typescript_file_prefixed_errors_count_in_either_stream() {
        let diagnostics = b"apps/server/one.ts(12,3): error TS2375: incompatible value\n  property details\nC:\\project files\\two.ts(4,1): error TS377004: type failure\napps/web/three.ts:7:9 - error TS2322: bad assignment\n";
        for (stdout, stderr) in [
            (diagnostics.as_slice(), &b""[..]),
            (&b""[..], diagnostics.as_slice()),
        ] {
            let blocks = detect_blocks(&split_lines(stdout), &split_lines(stderr));
            assert_eq!(blocks.len(), 3, "{blocks:?}");
            assert!(blocks.iter().all(|block| block.kind == BlockKind::Error));
            assert_eq!(blocks[0].lines.len(), 2);
            assert_eq!(blocks[0].lines[1].bytes, b"  property details");
        }
    }

    #[test]
    fn typescript_file_prefixed_warnings_keep_severity_and_details() {
        let diagnostics = b"src/example.test.ts(113,7): warning TS377033: This expression chains multiple Effect.provide calls. effect(multipleEffectProvide)\n  suggestion details\nC:\\project files\\two.ts:4:1 - warning TS377004: review this expression\napp.ts(8,2): error TS2322: incompatible value\n";
        for (stdout, stderr) in [
            (diagnostics.as_slice(), &b""[..]),
            (&b""[..], diagnostics.as_slice()),
        ] {
            let blocks = detect_blocks(&split_lines(stdout), &split_lines(stderr));
            assert_eq!(blocks.len(), 3, "{blocks:?}");
            assert_eq!(blocks[0].kind, BlockKind::Warning);
            assert_eq!(blocks[0].lines.len(), 2);
            assert_eq!(blocks[1].kind, BlockKind::Warning);
            assert_eq!(blocks[2].kind, BlockKind::Error);
            let errors = blocks
                .iter()
                .filter(|block| block.kind == BlockKind::Error)
                .count();
            assert_eq!(
                verdict_line(1, errors, blocks.len() - errors, None),
                "FAILED — exit 1: 1 error, 2 warnings"
            );
        }
        let prose = split_lines(b"docs mention warning TS377033\nexample.ts(x,y): warning TS377033: no numeric location\nexample.ts(1,1): warning TSfoo: no numeric code\nexample.ts(1,1): no warning TS377033: all good\n");
        assert!(detect_blocks(&prose, &[]).is_empty());
    }

    #[test]
    fn typescript_words_without_a_compiler_location_are_not_errors() {
        let text = split_lines(b"the docs mention error TS2322\nexample.ts(x,y): error TS2322: not a location\nexample.ts(1,1): error TSfoo: not a numeric code\nexample.ts(1,1): no error TS2322: all good\n");
        assert!(detect_blocks(&text, &[]).is_empty());
    }

    #[test]
    fn source_prefixed_compiler_diagnostics_count_in_either_stream() {
        let diagnostics = b"/example/header.h:41:8: error: #error \"incompatible headers\"\n  41 | #error \"incompatible headers\"\n     |        ^~~~~\nC:\\project files\\source.cpp:9: fatal error: missing.h: No such file\nsrc/main.c:12:4: warning: unused variable\nsrc/\xff.c:13: error: invalid declaration\n";
        for (stdout, stderr) in [
            (diagnostics.as_slice(), &b""[..]),
            (&b""[..], diagnostics.as_slice()),
        ] {
            let blocks = detect_blocks(&split_lines(stdout), &split_lines(stderr));
            assert_eq!(blocks.len(), 4, "{blocks:?}");
            assert_eq!(blocks[0].kind, BlockKind::Error);
            assert_eq!(blocks[0].lines.len(), 3);
            assert_eq!(blocks[1].kind, BlockKind::Error);
            assert_eq!(blocks[2].kind, BlockKind::Warning);
            assert_eq!(blocks[3].kind, BlockKind::Error);
            let errors = blocks.iter().filter(|b| b.kind == BlockKind::Error).count();
            assert_eq!(
                verdict_line(1, errors, blocks.len() - errors, None),
                "FAILED — exit 1: 3 errors, 1 warning"
            );
        }
    }

    #[test]
    fn cmake_diagnostics_keep_indented_details_and_reject_prose() {
        let diagnostics = split_lines(b"CMake Error in sample/CMakeLists.txt:\n  Missing path\n\nCMake Warning (dev) at CMakeLists.txt:2 (project):\n  Developer warning\nCMake Warning:\n  Unused variables\n");
        let blocks = detect_blocks(&diagnostics, &[]);
        assert_eq!(blocks.len(), 3, "{blocks:?}");
        assert_eq!(blocks[0].kind, BlockKind::Error);
        assert_eq!(blocks[0].lines.len(), 3);
        assert!(blocks[1..]
            .iter()
            .all(|block| block.kind == BlockKind::Warning));
        let prose = split_lines(
            b"CMake Error handling documentation\nCMake Warning examples:\nCMake Error_count: 4\n",
        );
        assert!(detect_blocks(&prose, &[]).is_empty());
    }

    #[test]
    fn source_prefixed_compiler_diagnostics_require_location_and_severity() {
        // Colons are valid path bytes, so `header.h:x:8:` could legitimately
        // mean line 8 of a file named `header.h:x`; use no numeric suffix here.
        let text = split_lines(b"header.h: error: no source line\nheader.h:x:y: error: not a numeric location\nheader.h:41:8: no error: successful\nheader.h:41:8: error_count: 0\nheader.h:41:8: note: informational\nheader.h:41:8: warning_count: 0\n");
        assert!(detect_blocks(&text, &[]).is_empty());
    }

    #[test]
    fn python_file_prefixed_warning_categories_count_and_keep_source_detail() {
        let diagnostics = b"<unknown>:251: SyntaxWarning: invalid escape sequence '\\/'\n  value = r\"~/\\/admin\"\nfixture.py:9: DeprecationWarning: old API\nplain prose mentions SyntaxWarning: but has no source line\nfixture.py:x: RuntimeWarning: non-numeric line\n";
        for (stdout, stderr) in [
            (diagnostics.as_slice(), &b""[..]),
            (&b""[..], diagnostics.as_slice()),
        ] {
            let blocks = detect_blocks(&split_lines(stdout), &split_lines(stderr));
            assert_eq!(blocks.len(), 2, "{blocks:?}");
            assert!(blocks.iter().all(|block| block.kind == BlockKind::Warning));
            assert_eq!(blocks[0].lines.len(), 2);
            assert_eq!(
                verdict_line(0, 0, blocks.len(), None),
                "ok — exit 0, 2 warnings"
            );
        }
    }

    #[test]
    fn source_warn_macro_and_call_are_not_warnings() {
        let diff = split_lines(
            b"@@ -10,6 +10,7 @@ impl Server {\n             warn!(\"timed out waiting for background tasks\");\n-                                warn!(\"receiver lagged\");\n+    warn(\"call\")\n",
        );
        assert!(detect_blocks(&diff, &[]).is_empty());
        let emitted =
            split_lines(b"warning: unused import\nWARN  pool exhausted\nwarn: deprecated flag\n");
        let blocks = detect_blocks(&emitted, &[]);
        assert_eq!(blocks.len(), 3, "{blocks:?}");
        assert!(blocks.iter().all(|block| block.kind == BlockKind::Warning));
    }

    #[test]
    fn warning_marker_inside_error_detail_stays_in_error_block() {
        let stdout = split_lines(b"error: outer\n  warning: nested context\nwarning: separate\n");
        let blocks = detect_blocks(&stdout, &[]);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].kind, BlockKind::Error);
        assert_eq!(blocks[0].lines.len(), 2);
        assert_eq!(blocks[1].kind, BlockKind::Warning);
    }

    #[test]
    fn ansi_oxc_headers_preserve_capture_bytes_and_reject_source() {
        // Saved ANSI Error replay; classification must not alter captured bytes.
        let error = b"\x1b[31mError\x1b[39m: Test timed out in 60000ms.\n";
        for (stdout, stderr) in [(error.as_slice(), &b""[..]), (&b""[..], error.as_slice())] {
            let blocks = detect_blocks(&split_lines(stdout), &split_lines(stderr));
            assert_eq!(
                diagnostic_counts(&blocks),
                (1, 0),
                "SGR styling must not hide diagnostic headers"
            );
            assert_eq!(blocks[0].lines[0].bytes, &error[..error.len() - 1]);
        }
        let source = b"\x1b[31merror:\x1b[0m SomeError {\n\x1b[33mwarn!(\"source\");\x1b[0m\n";
        assert!(detect_blocks(&split_lines(source), &[]).is_empty());
        let traceback = b"\x1b[31mERROR:\x1b[0m test_case\n---\n\x1b[31mTraceback\x1b[0m (most recent call last):\n  File \"a.py\", line 1\n\x1b[31mValueError:\x1b[0m broken\nFAILED (errors=1)\n";
        assert_eq!(
            diagnostic_counts(&detect_blocks(&split_lines(traceback), &[])),
            (1, 0)
        );
    }

    #[test]
    fn ansi_oxc_summary_totals_cover_rules_without_losing_other_work() {
        // This is the saved synthetic Oxc-shaped replay, not a project result.
        let rule = "\x1b[33m⚠ eslint(no-unused-vars)\x1b[0m: fixture warning\n";
        let summary = "Found 0 errors and 1058 warnings in 3920 files (7.5s, 2 threads)\n";
        for (stdout, stderr) in [
            (format!("{rule}{summary}"), String::new()),
            (summary.into(), rule.into()),
        ] {
            let blocks = detect_blocks(
                &split_lines(stdout.as_bytes()),
                &split_lines(stderr.as_bytes()),
            );
            assert_eq!(
                diagnostic_counts(&blocks),
                (0, 1058),
                "Oxc recap totals must replace duplicate rule/footer counts"
            );
        }
        let groups = format!(
            "{rule}Found 0 errors and 2 warnings.\n{rule}Found 0 errors and 3 warnings.\n{rule}"
        );
        let other = b"warning: independent compiler diagnostic\n";
        assert_eq!(
            diagnostic_counts(&detect_blocks(
                &split_lines(groups.as_bytes()),
                &split_lines(other)
            )),
            (0, 7)
        );
        let mixed = "× eslint(no-debugger): fixture error\nFound 2 errors and 3 warnings.\n";
        assert_eq!(
            diagnostic_counts(&detect_blocks(&split_lines(mixed.as_bytes()), &[])),
            (2, 3)
        );
        let zero_and_prose = "Found 0 errors and 0 warnings.\n⚠ ordinary prose\nFound errors and warnings in this guide\n";
        assert!(detect_blocks(&split_lines(zero_and_prose.as_bytes()), &[]).is_empty());
        let repeated = format!("{rule}{rule}");
        assert_eq!(
            diagnostic_counts(&detect_blocks(&split_lines(repeated.as_bytes()), &[])),
            (0, 2)
        );
    }

    #[test]
    fn cargo_warning_summary_does_not_double_count_substantive_warning() {
        let diagnostics = b"warning: unused variable: `x`\n --> src/main.rs:1:1\nwarning: `fixture` (bin \"fixture\") generated 1 warning\n";
        for (stdout, stderr) in [
            (diagnostics.as_slice(), &b""[..]),
            (&b""[..], diagnostics.as_slice()),
        ] {
            let blocks = detect_blocks(&split_lines(stdout), &split_lines(stderr));
            assert_eq!(blocks.len(), 1, "{blocks:?}");
            assert_eq!(blocks[0].kind, BlockKind::Warning);
            assert_eq!(blocks[0].lines[0].bytes, b"warning: unused variable: `x`");
            assert_eq!(blocks[0].lines[1].bytes, b" --> src/main.rs:1:1");
        }
    }

    #[test]
    fn cargo_warning_summary_remains_as_fallback_without_diagnostic() {
        let summary = b"warning: `fixture` (lib) generated 2 warnings (run `cargo fix --lib -p fixture` to apply 1 suggestion)\n";
        for (stdout, stderr) in [
            (summary.as_slice(), &b""[..]),
            (&b""[..], summary.as_slice()),
        ] {
            let blocks = detect_blocks(&split_lines(stdout), &split_lines(stderr));
            assert_eq!(blocks.len(), 1, "{blocks:?}");
            assert_eq!(blocks[0].kind, BlockKind::Warning);
            assert_eq!(blocks[0].lines[0].bytes, &summary[..summary.len() - 1]);
        }
    }

    #[test]
    fn independent_warning_blocks_are_not_deduplicated() {
        let diagnostics = b"warning: unused variable: `x`\nwarning: deprecated API\nwarning: `fixture` (bin \"fixture\") generated 2 warnings\n";
        let blocks = detect_blocks(&split_lines(diagnostics), &[]);
        assert_eq!(blocks.len(), 2, "{blocks:?}");
        assert!(blocks.iter().all(|block| block.kind == BlockKind::Warning));
        assert_eq!(blocks[0].lines[0].bytes, b"warning: unused variable: `x`");
        assert_eq!(blocks[1].lines[0].bytes, b"warning: deprecated API");
    }

    #[test]
    fn later_recap_only_crate_is_not_hidden_by_an_earlier_warning_group() {
        let diagnostics = b"warning: unused variable: `x`\nwarning: `crate-a` (lib) generated 1 warning\nwarning: `crate-b` (lib) generated 1 warning\n";
        let blocks = detect_blocks(&split_lines(diagnostics), &[]);
        assert_eq!(blocks.len(), 2, "{blocks:?}");
        assert_eq!(blocks[0].lines[0].bytes, b"warning: unused variable: `x`");
        assert_eq!(
            blocks[1].lines[0].bytes,
            b"warning: `crate-b` (lib) generated 1 warning"
        );
    }

    #[test]
    fn cargo_recap_with_greater_count_than_preceding_warnings_is_retained() {
        let diagnostics =
            b"warning: unused variable: `x`\nwarning: `fixture` (lib) generated 2 warnings\n";
        let blocks = detect_blocks(&split_lines(diagnostics), &[]);
        assert_eq!(blocks.len(), 2, "{blocks:?}");
        assert_eq!(blocks[0].lines[0].bytes, b"warning: unused variable: `x`");
        assert_eq!(
            blocks[1].lines[0].bytes,
            b"warning: `fixture` (lib) generated 2 warnings"
        );
    }

    #[test]
    fn printed_panic_calls_are_source_and_real_panics_are_errors() {
        for source in [
            "    panic!(\"expected value\");",
            "panic!(\"a\")",
            "\tpanic(\"unreachable\")",
            "    panicked!()",
            "panic_handler = true",
        ] {
            assert!(
                !ERROR_MARKER_RE.is_match(source.as_bytes()),
                "counted source: {source}"
            );
        }
        for diagnostic in [
            "panic: runtime error: index out of range [5] with length 3",
            "thread 'main' panicked at src/main.rs:2:5:",
            "panicked at src/main.rs:2:5",
            "Panic",
        ] {
            assert!(
                ERROR_MARKER_RE.is_match(diagnostic.as_bytes()),
                "missed: {diagnostic}"
            );
        }
    }

    #[test]
    fn rust_test_failure_keeps_test_identity_panic_and_assertion() {
        let stdout = split_lines(
            b"running 2 tests\ntest tests::works ... ok\ntest tests::fails ... FAILED\n\nfailures:\n\n---- tests::fails stdout ----\n\nthread 'tests::fails' panicked at src/lib.rs:10:5:\nassertion `left == right` failed\n  left: 1\n right: 2\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\nfailures:\n    tests::fails\n\ntest result: FAILED. 1 passed; 1 failed\nerror: test failed, to rerun pass `--lib`\n",
        );
        let blocks = detect_blocks(&stdout, &[]);

        assert!(blocks.iter().any(|block| {
            block
                .lines
                .iter()
                .any(|line| line.bytes == b"test tests::fails ... FAILED")
        }));
        assert!(blocks.iter().any(|block| {
            block
                .lines
                .iter()
                .any(|line| line.bytes.starts_with(b"thread 'tests::fails' panicked at"))
        }));
        let assertion = blocks
            .iter()
            .find(|block| {
                block
                    .lines
                    .iter()
                    .any(|line| line.bytes.starts_with(b"assertion `left == right` failed"))
            })
            .expect("assertion block");
        assert!(assertion
            .lines
            .iter()
            .any(|line| line.bytes == b"  left: 1"));
        assert!(assertion
            .lines
            .iter()
            .any(|line| line.bytes == b" right: 2"));
        assert!(assertion
            .lines
            .iter()
            .any(|line| line.bytes.starts_with(b"note:")));
        assert!(blocks.iter().all(|block| {
            block
                .lines
                .iter()
                .all(|line| line.bytes != b"test tests::works ... ok")
        }));
    }

    fn error_blocks(bytes: &[u8]) -> Vec<DiagnosticBlock> {
        detect_blocks(&split_lines(bytes), &[])
            .into_iter()
            .filter(|block| block.kind == BlockKind::Error)
            .collect()
    }

    #[test]
    fn unittest_failure_transcript_counts_as_one_error() {
        let stdout = b"\
======================================================================\n\
FAIL: test_one (test_mod.Example)\n\
----------------------------------------------------------------------\n\
Traceback (most recent call last):\n\
\x20\x20File \"test_mod.py\", line 4, in test_one\n\
\x20\x20\x20\x20self.assertEqual(1, 2)\n\
AssertionError: 1 != 2\n\
\n\
----------------------------------------------------------------------\n\
Ran 1 test in 0.001s\n\
\n\
FAILED (failures=1)\n\
";
        for (stdout_bytes, stderr_bytes) in [(stdout.as_slice(), &b""[..]), (&b""[..], stdout)] {
            let blocks = detect_blocks(&split_lines(stdout_bytes), &split_lines(stderr_bytes));
            let errors: Vec<_> = blocks
                .iter()
                .filter(|block| block.kind == BlockKind::Error)
                .collect();
            assert_eq!(errors.len(), 1, "{errors:?}");
            let lines: Vec<_> = errors[0]
                .lines
                .iter()
                .map(|line| line.bytes.as_slice())
                .collect();
            assert!(lines.iter().any(|line| line.starts_with(b"FAIL:")));
            assert!(lines.iter().any(|line| line.starts_with(b"Traceback")));
            assert!(lines
                .iter()
                .any(|line| line.starts_with(b"AssertionError:")));
            assert!(lines.iter().all(|line| !line.starts_with(b"FAILED (")));
            assert_eq!(
                verdict_line(1, errors.len(), 0, None),
                "FAILED — exit 1: 1 error, 0 warnings"
            );
        }
    }

    #[test]
    fn unittest_exception_terminator_joins_traceback_and_summary_matches() {
        let stdout = b"\
ERROR: test_boom (test_mod.Example)\n\
----------------------------------------------------------------------\n\
Traceback (most recent call last):\n\
\x20\x20File \"test_mod.py\", line 8, in test_boom\n\
\x20\x20\x20\x20raise ValueError('bad')\n\
ValueError: bad\n\
\n\
FAILED (errors=1)\n\
";
        let errors = error_blocks(stdout);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0]
            .lines
            .iter()
            .any(|line| line.bytes == b"ValueError: bad"));
        assert!(errors[0]
            .lines
            .iter()
            .any(|line| line.bytes.starts_with(b"ERROR:")));

        let two = b"\
FAIL: test_one (test_mod.Example)\n\
----------------------------------------------------------------------\n\
Traceback (most recent call last):\n\
\x20\x20File \"test_mod.py\", line 4, in test_one\n\
\x20\x20\x20\x20self.assertEqual(1, 2)\n\
AssertionError: 1 != 2\n\
ERROR: test_two (test_mod.Example)\n\
----------------------------------------------------------------------\n\
Traceback (most recent call last):\n\
\x20\x20File \"test_mod.py\", line 9, in test_two\n\
\x20\x20\x20\x20raise RuntimeError('nope')\n\
RuntimeError: nope\n\
FAILED (failures=1, errors=1)\n\
";
        assert_eq!(error_blocks(two).len(), 2);
    }

    #[test]
    fn pytest_failure_recap_is_not_an_extra_error() {
        let stdout = b"\
FAILED test_mod.py::test_one - AssertionError: one\n\
FAILED test_mod.py::test_two - AssertionError: two\n\
============================== 2 failed in 0.01s ==============================\n\
";
        let errors = error_blocks(stdout);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors
            .iter()
            .all(|block| { block.lines.iter().all(|line| !line.bytes.contains(&b'=')) }));

        let summary_only =
            b"============================== 1 failed in 0.01s ==============================\n";
        assert_eq!(error_blocks(summary_only).len(), 1);

        let mismatched = b"\
FAILED test_mod.py::test_one - AssertionError: one\n\
============================== 2 failed in 0.01s ==============================\n\
";
        assert_eq!(error_blocks(mismatched).len(), 2);
    }

    #[test]
    fn lone_ok_line_is_not_highlighted_without_a_failure_marker() {
        let stdout =
            split_lines(b"ok\nOK\npass\nPASSED\ntest tests::works ... ok\nok \tpkg\t0.01s\n");
        assert!(
            detect_blocks(&stdout, &[]).is_empty(),
            "success statuses are not diagnostics"
        );
        let mut rendered = Vec::new();
        write_answer_prefix(&mut rendered, &stdout, &[], &[], &[], "ok — exit 0");
        assert_eq!(rendered, b"ok \xe2\x80\x94 exit 0\n");

        let mixed = split_lines(b"test tests::works ... ok\ntest tests::fails ... FAILED\n");
        let blocks = detect_blocks(&mixed, &[]);
        assert!(blocks.iter().any(|block| {
            block
                .lines
                .iter()
                .any(|line| line.bytes == b"test tests::fails ... FAILED")
        }));
        assert!(blocks.iter().all(|block| {
            block
                .lines
                .iter()
                .all(|line| line.bytes != b"test tests::works ... ok")
        }));
        assert_eq!(
            detect_blocks(&split_lines(b"FAIL\tpkg\t0.01s\n"), &[]).len(),
            1
        );

        let output = format!(
            "{}ok\n{}",
            "routine output\n".repeat(64),
            "routine output\n".repeat(64),
        );
        let lines = split_lines(output.as_bytes());
        let groups = collapse_groups(&lines);
        let embedded = novelty_candidate_indices(&groups, lines.len())
            .into_iter()
            .map(|index| {
                let vector = if groups[index].count() == 1 {
                    vec![0.0, 1.0]
                } else {
                    vec![1.0, 0.0]
                };
                (index, vector)
            })
            .collect::<Vec<_>>();
        assert!(
            rank_novelty(&lines, &groups, &embedded).is_empty(),
            "a lone ok outlier is not lifted"
        );
    }

    #[test]
    fn repeated_e_patterns_or_together_and_collapse_consecutive_templates() {
        let stdout = split_lines(
            b"test_toml case 1 passed\ntest_toml case 2 passed\nunrelated\njson fixture passed\n",
        );
        let matchers = compile_matchers(&["test_toml".into(), "json".into()]).unwrap();
        let groups = collect_matches(&stdout, &[], &matchers);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].representative.line, 1);
        assert_eq!(groups[0].count, 2);
        assert_eq!(groups[1].representative.line, 4);
        assert_eq!(groups[1].count, 1);

        let mut rendered = Vec::new();
        write_answer_prefix(&mut rendered, &stdout, &[], &[], &groups, "ok — exit 0");
        assert_eq!(
            rendered,
            b"ok \xe2\x80\x94 exit 0\n1  test_toml case 1 passed (2 matches)\n4  json fixture passed\n"
        );
    }

    #[test]
    fn drainer_spools_incrementally_and_records_line_timestamps() {
        let dir = std::env::temp_dir().join(format!("greppy-bash-smart-test-{}", spool_token()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stdout");
        let times = dir.join("stdout.times");
        let capture = join_drain(
            spawn_drain(
                std::io::Cursor::new(b"one\ntwo\nlast".to_vec()),
                path.clone(),
                times.clone(),
            ),
            "test",
        )
        .unwrap();
        assert_eq!(capture.byte_len, 12);
        assert_eq!(capture.line_count, 3);
        assert_eq!(std::fs::read(path).unwrap(), b"one\ntwo\nlast");
        assert_eq!(std::fs::read_to_string(times).unwrap().lines().count(), 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tail_ring_capture_preserves_overflow_and_wrap_order() {
        for (overflow, suffix) in [
            (1, b"!".as_slice()),
            (PACK_TAIL_BYTES + 19, b"last nineteen bytes".as_slice()),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("capture.stdout");
            let input = std::io::repeat(b'h')
                .take(PACK_HEAD_BYTES)
                .chain(std::io::repeat(b't').take(overflow - suffix.len() as u64))
                .chain(std::io::Cursor::new(suffix));
            let captured = spawn_drain(input, path.clone(), dir.path().join("times"))
                .join()
                .unwrap()
                .unwrap();
            assert_eq!(captured.byte_len, PACK_HEAD_BYTES + overflow);
            assert_eq!(captured.line_count, 1);
            let raw = std::fs::read(&path).unwrap();
            let head = PACK_HEAD_BYTES as usize;
            assert!(raw[..head].iter().all(|byte| *byte == b'h'));
            let tail_start = if overflow > PACK_TAIL_BYTES {
                let gap = format!(
                    "\n… bash-smart store gap: {} bytes omitted by pack cap …\n",
                    overflow - PACK_TAIL_BYTES
                );
                assert!(raw[head..].starts_with(gap.as_bytes()));
                head + gap.len()
            } else {
                head
            };
            let retained = overflow.min(PACK_TAIL_BYTES) as usize;
            assert_eq!(raw.len(), tail_start + retained);
            assert!(raw[tail_start..raw.len() - suffix.len()]
                .iter()
                .all(|byte| *byte == b't'));
            assert!(raw.ends_with(suffix));
            assert!(!tail_ring_path(&path).exists());
        }
    }

    #[test]
    fn concurrent_streams_use_distinct_tail_rings() {
        let dir = std::env::temp_dir().join(format!("greppy-tail-ring-test-{}", spool_token()));
        let stdout = dir.join("capture.stdout");
        let stderr = dir.join("capture.stderr");
        assert_ne!(tail_ring_path(&stdout), tail_ring_path(&stderr));
        assert_eq!(
            tail_ring_path(&stdout).file_name().unwrap(),
            "capture.stdout.tail-ring"
        );
        assert_eq!(
            tail_ring_path(&stderr).file_name().unwrap(),
            "capture.stderr.tail-ring"
        );
    }

    #[test]
    fn timeout_gap_names_the_line_before_the_longest_pause() {
        let dir = std::env::temp_dir().join(format!("greppy-bash-smart-gap-{}", spool_token()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("times");
        std::fs::write(&path, "10\n20\n900\n910\n").unwrap();
        assert_eq!(line_before_largest_gap(&path, 1_000), Some(2));
        std::fs::write(&path, "10\n20\n30\n").unwrap();
        assert_eq!(line_before_largest_gap(&path, 1_000), Some(3));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn lifted_lines_hold_content_bytes_for_the_byte_gate() {
        let raw = b"one\ntwo\n";
        let lines = split_lines(raw);
        let mut lifts = Vec::new();
        push_line_lift(&mut lifts, &lines, Some(2));
        lifts.push(LiftedLine {
            line: 1,
            bytes: b"invented".to_vec(),
        });
        let gated = gate_lifts(&lines, &lifts);
        assert_eq!(gated.len(), 1);
        assert_eq!(gated[0].line, 2);
        assert_eq!(gated[0].bytes, b"two");
    }

    #[test]
    fn child_signal_maps_to_shell_exit_code() {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt as _;
            let status = std::process::ExitStatus::from_raw(9);
            assert_eq!(child_exit_code(&status), 137);
        }
    }
}
