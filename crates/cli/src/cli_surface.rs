//! The command-line surface: every verb, flag and its help text.
//!
//! Five hundred lines of `#[arg]` and doc comments do not belong in the
//! same file as the code that answers the commands.

use super::*;
use crate::web::WebCommand;
use clap::{Parser, Subcommand};

const EDIT_VERIFY_HELP: &str = "Verification: --verify runs local syntax/build checks, not project tests by default.\nSet GREPPY_VERIFY_TEST_COMMAND to the affected test command to run it through bash-smart\nin the same bounded verification. Example (Unix):\n  GREPPY_VERIFY_TEST_COMMAND='python3 -m unittest discover -s tests' greppy patch --verify\nJSON reports each check scope and tests_status separately; a failed test returns exit 17.";

/// How many hops `impact` follows when `--depth` is not given.
pub(crate) const IMPACT_DEFAULT_DEPTH: usize = 6;

#[derive(Debug, Parser)]
#[command(
    name = "greppy",
    bin_name = "greppy",
    version,
    long_version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("GREPPY_GIT_COMMIT"), ")"),
    about = "Code navigation for coding agents, with byte-exact real-grep passthrough for ordinary grep invocations.",
    long_about = None,
    after_help = "Agent modes:\n  greppy agent [\"INITIAL TASK\"] --model MODEL   Interactive TUI\n  greppy -p \"TASK\" --model MODEL                Headless one-shot\n\n--max-ram SIZE\n  Entire host RAM, not memory left after the OS. Example: --max-ram 4G.\n  Unset, the limit is the cgroup memory.max or /proc/meminfo value, not a\n  hardcoded size. GREPPY_MAX_RAM is the same value. Live pages, the JS heap,\n  the frame size, and the worker recycle point are derived from it (512 MiB:\n  1 page, recycle at 256 MiB; 4 GiB: 2 pages, recycle at 2 GiB). A smaller\n  budget serializes work. It does not fail the read. Network and CPU budgets\n  do not exit; only an unreachable host or a sandbox violation does.\n  --deadline is the optional time stop.",
    allow_external_subcommands = true,
    disable_help_subcommand = true,
    trailing_var_arg = true,
    allow_hyphen_values = true,
)]
pub struct Cli {
    /// Explicit repository root (RV-006). When set, `index` and every
    /// query subcommand (search-graph / trace / search-pattern /
    /// search-symbol / search) key the on-disk store and the project
    /// identity on this path instead of detecting the repo root by
    /// walking up from the current directory. `global = true` lets it be
    /// passed either before or after the subcommand:
    ///   grep --root /repo search-pattern foo
    ///   grep search-pattern --root /repo foo
    #[arg(long, global = true)]
    pub root: Option<String>,

    /// Native inference backend for both embedded models.
    /// `auto` uses CUDA or Metal when this binary was built with that feature,
    /// and the CPU kernels otherwise. `cpu` always runs the CPU kernels.
    /// `--features cpu` is a release feature; a plain `cargo build --release`
    /// without `cuda` or `metal` is the same CPU product.
    #[arg(long, global = true, value_name = "auto|cpu|metal|cuda[:INDEX]")]
    pub device: Option<String>,

    /// Legacy spelling for `--device cpu`.
    #[arg(long, global = true, conflicts_with = "device")]
    pub no_gpu: bool,

    /// Cap the number of rows returned by navigation and search commands.
    /// `--max` is an alias; `--all` lifts default caps but preserves an explicit --limit.
    #[arg(long, alias = "max", global = true, value_name = "N")]
    pub limit: Option<usize>,

    /// Hard stdout payload budget for navigation, search, read, and human web views.
    /// Result rows/content are trimmed before status and continuation metadata.
    #[arg(long, global = true, value_name = "N")]
    pub max_bytes: Option<usize>,

    /// Continue a budgeted navigation, search, or read result at row N.
    #[arg(long, global = true, default_value_t = 0, value_name = "N")]
    pub offset: usize,

    /// Restore the full machine-readable diagnostics envelope for `--json`.
    /// Default JSON carries only the answer, counts, and actionable warnings.
    #[arg(long, global = true)]
    pub diagnostics: bool,

    #[command(subcommand)]
    pub command: Option<Command>,

    /// Trailing positional / flag arguments used as a passthrough when
    /// no recognised subcommand matched. clap captures here whatever
    /// remains after subcommand parsing.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub passthrough: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run an ordinary invocation through the byte-exact real-grep passthrough.
    #[command(external_subcommand)]
    Passthrough(Vec<String>),
    /// Export the complete embedded prompt with version and hashes.
    Prompt {
        /// Export the shared contract without the built-in argv-tool adapter.
        #[arg(long)]
        external: bool,
        /// Select the exact prompt used by this agent interface.
        #[arg(long, conflicts_with = "external", value_parser = ["one-shot", "interactive", "serve", "acp", "external"])]
        mode: Option<String>,
        /// Emit metadata and the exact prompt in the JSON `prompt` field.
        /// Plain output adds a diagnostic hash line before the prompt.
        #[arg(long)]
        json: bool,
    },
    /// Index a repository.
    #[command(
        after_help = "Storage location:\n  Set GREPPY_STORE_DIR to an absolute directory on the intended volume before\n  indexing; use the same value for status, queries and later edits. The store\n  lives under GREPPY_STORE_DIR/workspaces/. This selects a different store; it\n  does not move or delete an existing one.\n\n  TMPDIR controls temporary files, not the normal persistent index location.\n  XDG_CACHE_HOME does not select the Greppy index location.\n\n  Models and inference caches use GREPPY_SHARED_INFERENCE_ROOT when explicitly\n  set; otherwise they follow GREPPY_STORE_DIR. Use one shared inference root on\n  the intended volume to retain model/cache reuse across isolated stores.\n\n  Example (Unix):\n    GREPPY_STORE_DIR=/absolute/volume/greppy-store greppy index .\n    GREPPY_STORE_DIR=/absolute/volume/greppy-store greppy index status --json"
    )]
    Index {
        /// Path to the repository root (default: cwd), or `status`/`recover`.
        path: Option<String>,
        /// Repository path used by `index recover` (default: cwd).
        recovery_path: Option<String>,
        /// With path `status`, emit machine-readable status JSON.
        #[arg(long)]
        json: bool,
        /// With `index status --json`, retain full provider, path and overlay diagnostics.
        #[arg(long)]
        diagnostics: bool,
        /// Warm the worktree and shared Base Store `greppy -p` will use.
        ///
        /// The built-in agent works in a per-repository worktree with its own
        /// workspace identity. This prepares that worktree exactly as the
        /// agent does and builds or validates its immutable shared Base Store;
        /// persistent failure is reported and uses the private-Store fallback.
        #[arg(long)]
        agent_worktree: bool,
        /// Also build the semantic index (embeddings) now. Without it the
        /// command builds the code graph, which is all navigation needs, and
        /// starts no model work; `greppy search` builds the semantic index
        /// when it is first asked.
        #[arg(long, conflicts_with = "agent_worktree")]
        with_embeddings: bool,
    },
    /// The repository at one glance: layout, languages, entry points, test roots.
    WhereAmI {
        /// Emit machine-readable JSON with the same census as the text hub.
        #[arg(long)]
        json: bool,
    },
    /// Inspect or safely reclaim Greppy-managed cache data.
    Cache {
        #[command(subcommand)]
        command: CacheCommand,
    },
    /// Manage persisted agent proposals.
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    /// Install, inspect and maintain the portable CoW provider.
    Workspace {
        #[command(subcommand)]
        command: WorkspaceCommand,
    },
    /// Run one isolated own-project baseline/Greppy observation with Pi.
    Trial {
        #[command(flatten)]
        args: trial::TrialArgs,
    },
    /// Structured graph search.
    SearchGraph {
        #[arg(long)]
        name: Option<String>,
        /// Emit machine-readable JSON with exact count metadata.
        #[arg(long)]
        json: bool,
    },
    /// Call-graph trace.
    ///
    /// `--direction outgoing` (default) walks what `S` calls/uses;
    /// `--direction incoming` walks who calls/uses `S` (backed by
    /// `TraceDirection::Incoming`). `--edge` restricts the walk to one
    /// edge type (CALLS, USES, TYPE_REF, IMPORTS); the default is CALLS.
    /// `--depth` caps the BFS hop count.
    Trace {
        /// The symbol to start from.
        #[arg(value_name = "SYMBOL")]
        start: Option<String>,
        /// The same, as an option.
        #[arg(long, conflicts_with = "start")]
        symbol: Option<String>,
        /// outgoing (what S calls) | incoming (who calls S).
        #[arg(long, default_value = "outgoing")]
        direction: String,
        /// Edge type to follow (CALLS, USES, TYPE_REF, IMPORTS).
        #[arg(long, default_value = "CALLS")]
        edge: String,
        /// Maximum BFS depth from the start symbol.
        #[arg(long, default_value_t = 4)]
        depth: usize,
        /// Also print the source code span of each traced node.
        #[arg(long)]
        code: bool,
        /// Emit machine-readable JSON with trace-step metadata.
        #[arg(long)]
        json: bool,
    },
    /// Impact / blast-radius — the TRANSITIVE set reachable from `S` over one
    /// edge type, with hop distance, in ONE call. `--direction incoming`
    /// (default) answers "if I change S, what breaks?" (all transitive
    /// callers); `--direction outgoing` answers "what does S ultimately reach?".
    /// Replaces a dozen iterative who-calls/callees an agent would otherwise run.
    Impact {
        /// The symbols to answer for. Several are answered in one call:
        /// `greppy impact A B C`. `-` reads them from the pipe.
        #[arg(value_name = "SYMBOL")]
        symbols: Vec<String>,
        /// Restrict the reported reach to these files or directory subtrees.
        /// Repeatable; this is the only path filter.
        #[arg(long = "path", value_name = "PATH")]
        path_opts: Vec<String>,
        /// Accepted for agent ergonomics — no-op (impact prints locations, not
        /// bodies); an agent carrying --code over must not hit a parse error.
        #[arg(long)]
        code: bool,
        /// incoming (transitive callers — what breaks) | outgoing (what S reaches).
        #[arg(long, default_value = "incoming")]
        direction: String,
        /// Edge type to follow. Incoming default follows all reference edge
        /// types; explicit --edge CALLS scopes to CALLS. Outgoing default is
        /// CALLS.
        #[arg(long)]
        edge: Option<String>,
        /// Maximum transitive hop distance.
        #[arg(long, default_value_t = IMPACT_DEFAULT_DEPTH)]
        depth: usize,
        /// Print every reached node (lift the default NAV_LIMIT cap) so the
        /// full transitive set is inspectable without a second query.
        #[arg(long)]
        all: bool,
        /// Emit machine-readable JSON with exact count/scope metadata.
        #[arg(long)]
        json: bool,
    },
    /// Sketch the body of a function: its doc sentence, the verbatim
    /// signature head, then one line per call site or branch naming the real
    /// symbol used there — followed by the aggregated callers and, when the
    /// call tree below is worth it, an expand offer. Structs, enums and
    /// traits have no body to sketch: they print their whole definition.
    /// This is the orientation aid; `who-calls` and `callees` give addresses.
    Brief {
        /// One or more symbols to brief. `-` reads targets from the pipe.
        #[arg(value_name = "SYMBOL", num_args = 1..)]
        symbols: Vec<String>,
        /// Restrict returned definitions/callers/callees to these files or
        /// directory subtrees. Graph resolution itself remains workspace-wide.
        /// Repeatable.
        #[arg(long = "path", value_name = "PATH")]
        path_opts: Vec<String>,
        /// Accepted for agent ergonomics: brief already prints the
        /// definition's head, so --code is a no-op — but agents
        /// carrying the flag over from the nav commands must not be
        /// punished with a parse error (P3 forensics: a real agent lost
        /// a call to exactly this).
        #[arg(long)]
        code: bool,
        /// Accepted for agent ergonomics — no-op (brief is one fixed briefing).
        #[arg(long)]
        all: bool,
        /// Emit machine-readable output with definitions, signatures, summaries,
        /// graph evidence, and a valid expand handle.
        #[arg(long)]
        json: bool,
    },
    /// Run a command untouched and fold long output behind an expand id.
    #[cfg(feature = "bash-smart")]
    #[command(name = "bash-smart")]
    BashSmart {
        /// Lift lines matching REGEX into the answer section. Repeatable.
        #[arg(short = 'e', value_name = "REGEX", action = clap::ArgAction::Append)]
        regexes: Vec<String>,
        /// Command argv after `--`.
        #[arg(
            value_name = "CMD",
            required = true,
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        argv: Vec<String>,
    },
    /// Print a prepared evidence pack created by a previous query command.
    /// Global --offset/--limit select saved raw lines. --max-bytes reserves
    /// metadata (1024 bytes text, 2048 JSON) and never splits a raw line; one
    /// oversized line is emitted whole with explicit evidence.
    Expand {
        id: Option<String>,
        /// Emit machine-readable JSON wrapper with metadata and payload.
        #[arg(long)]
        json: bool,
    },
    /// Print symbol definitions as source bytes, including documentation and
    /// attributes immediately above each definition.
    Read {
        /// Symbols to read, or `-` to take symbols from the pipe.
        #[arg(value_name = "SYMBOL", required = true)]
        symbols: Vec<String>,
        /// Print the inclusive 1-based file range A:B.
        ///
        /// Same coordinates as `read-file --lines`: line 1 is the first line of
        /// the file that contains SYMBOL (or of FILE itself), not a slice of the
        /// definition. `--head` and `--tail` still slice the definition and
        /// cannot be combined with `--lines`.
        #[arg(long, value_name = "A:B", conflicts_with_all = ["head", "tail"])]
        lines: Option<String>,
        /// Print only the first M lines of each definition.
        #[arg(long, value_name = "M")]
        head: Option<usize>,
        /// Print only the last N lines of each definition.
        #[arg(long, value_name = "N")]
        tail: Option<usize>,
        /// Also print a compact edit handle for every printed span.
        #[arg(long)]
        handle: bool,
        /// Accepted for agent ergonomics — read already prints source, so this
        /// flag is named in a note and otherwise changes nothing.
        #[arg(long)]
        code: bool,
        /// Emit the existing machine-readable read shape.
        #[arg(long, hide = true)]
        json: bool,
        /// Only results under this file or directory (repeatable).
        #[arg(long = "path", value_name = "PATH")]
        path_opts: Vec<String>,
    },
    /// Print symbol definitions with nested structural blocks folded into
    /// semantic one-line gaps that can be expanded recursively.
    #[command(name = "read-smart")]
    ReadSmart {
        /// Symbols to read, or `-` to take symbols from the pipe.
        #[arg(value_name = "SYMBOL", required = true)]
        symbols: Vec<String>,
        /// Keep blocks above this structural depth raw; fold blocks at this depth.
        #[arg(long, default_value_t = 1, value_name = "N")]
        depth: usize,
        /// Also print a compact edit handle for each definition span.
        #[arg(long)]
        handle: bool,
        /// Only results under this file or directory (repeatable).
        #[arg(long = "path", value_name = "PATH")]
        path_opts: Vec<String>,
    },
    /// Read files directly, in 400-line pages unless a range or all lines were requested.
    /// Each line is printed as `N<TAB>text`; --json keeps the raw content.
    #[command(name = "read-file")]
    ReadFile {
        /// Repository-relative or absolute file paths.
        #[arg(value_name = "PATH", required = true)]
        paths: Vec<String>,
        /// Print exactly the inclusive 1-based range A:B.
        #[arg(long, value_name = "A:B", conflicts_with = "all")]
        lines: Option<String>,
        /// Print every line without pagination.
        #[arg(long, conflicts_with = "lines")]
        all: bool,
        /// Print a fingerprint-verified indexed definition outline without indexing.
        #[arg(long, conflicts_with_all = ["lines", "all"])]
        outline: bool,
        /// Also print a compact edit handle for every printed span.
        #[arg(long)]
        handle: bool,
        /// Emit a compact machine-readable file/range result.
        #[arg(long)]
        json: bool,
        /// Only results under this file or directory (repeatable).
        #[arg(long = "path", value_name = "PATH")]
        path_opts: Vec<String>,
    },
    /// Replace a definition with NEW; without NEW, read it from stdin.
    #[command(after_help = EDIT_VERIFY_HELP)]
    Replace {
        #[arg(value_name = "S", allow_hyphen_values = true)]
        symbol: String,
        #[arg(value_name = "NEW", allow_hyphen_values = true)]
        new: Option<String>,
        /// Replace only the definition body.
        #[arg(long)]
        body: bool,
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(long)]
        verify: bool,
        #[arg(long)]
        json: bool,
    },
    /// Replace OLD in F; OLD must occur exactly once unless --expect says otherwise.
    #[command(after_help = EDIT_VERIFY_HELP)]
    ReplaceText {
        #[arg(value_name = "F", allow_hyphen_values = true)]
        file: String,
        #[arg(value_name = "OLD", allow_hyphen_values = true)]
        old: String,
        /// Replacement text (stdin when omitted). With --regex, use $$ for a literal $.
        #[arg(value_name = "NEW", allow_hyphen_values = true)]
        new: Option<String>,
        #[arg(long)]
        expect: Option<usize>,
        /// Treat OLD as a regular expression and expand capture references in NEW:
        /// $1 or ${name} insert captures; $$ inserts a literal $ (use $$ROOT to
        /// preserve shell $ROOT). Unknown capture references are refused before anything is written.
        #[arg(long)]
        regex: bool,
        /// Write even if the result has more syntax errors than the current file.
        #[arg(long)]
        allow_syntax_errors: bool,
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(long)]
        verify: bool,
        #[arg(long)]
        json: bool,
    },
    /// Replace inclusive 1-based lines A:B in F.
    #[command(after_help = EDIT_VERIFY_HELP)]
    ReplaceLines {
        #[arg(value_name = "F", allow_hyphen_values = true)]
        file: String,
        #[arg(value_name = "A:B", allow_hyphen_values = true)]
        lines: String,
        #[arg(value_name = "NEW", allow_hyphen_values = true)]
        new: Option<String>,
        /// Write even if the result has more syntax errors than the current file.
        #[arg(long)]
        allow_syntax_errors: bool,
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(long)]
        verify: bool,
        #[arg(long)]
        json: bool,
    },
    /// Replace the byte-exact span named by H.
    #[command(after_help = EDIT_VERIFY_HELP)]
    ReplaceSpan {
        #[arg(value_name = "H", allow_hyphen_values = true)]
        handle: String,
        #[arg(value_name = "NEW", allow_hyphen_values = true)]
        new: Option<String>,
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(long)]
        verify: bool,
        #[arg(long)]
        json: bool,
    },
    /// Create or overwrite PATH with NEW.
    #[command(after_help = EDIT_VERIFY_HELP)]
    Write {
        #[arg(value_name = "PATH", allow_hyphen_values = true)]
        path: String,
        #[arg(value_name = "NEW", allow_hyphen_values = true)]
        new: Option<String>,
        /// Write even if the result has more syntax errors than the current file.
        #[arg(long)]
        allow_syntax_errors: bool,
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(long)]
        verify: bool,
        #[arg(long)]
        json: bool,
    },
    /// Remove a definition.
    #[command(after_help = EDIT_VERIFY_HELP)]
    Delete {
        #[arg(value_name = "S", allow_hyphen_values = true)]
        symbol: String,
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(long)]
        verify: bool,
        #[arg(long)]
        json: bool,
    },
    /// Remove inclusive 1-based lines A:B from F.
    #[command(after_help = EDIT_VERIFY_HELP)]
    DeleteLines {
        #[arg(value_name = "F", allow_hyphen_values = true)]
        file: String,
        #[arg(value_name = "A:B", allow_hyphen_values = true)]
        lines: String,
        /// Write even if the result has more syntax errors than the current file.
        #[arg(long)]
        allow_syntax_errors: bool,
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(long)]
        verify: bool,
        #[arg(long)]
        json: bool,
    },
    /// Insert NEW after line N in F; line 0 means the top.
    #[command(after_help = EDIT_VERIFY_HELP)]
    InsertLines {
        #[arg(value_name = "F", allow_hyphen_values = true)]
        file: String,
        #[arg(value_name = "N", allow_hyphen_values = true)]
        line: usize,
        #[arg(value_name = "NEW", allow_hyphen_values = true)]
        new: Option<String>,
        /// Write even if the result has more syntax errors than the current file.
        #[arg(long)]
        allow_syntax_errors: bool,
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(long)]
        verify: bool,
        #[arg(long)]
        json: bool,
    },
    /// Rename a definition and every graph-resolved reference.
    #[command(after_help = EDIT_VERIFY_HELP)]
    Rename {
        #[arg(value_name = "S", allow_hyphen_values = true)]
        symbol: String,
        #[arg(value_name = "NAME", allow_hyphen_values = true)]
        name: String,
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(long)]
        verify: bool,
        #[arg(long)]
        json: bool,
    },
    /// Reverse an edit; without ID, reverse the latest one.
    #[command(after_help = EDIT_VERIFY_HELP)]
    Undo {
        #[arg(value_name = "ID", allow_hyphen_values = true)]
        id: Option<String>,
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(long)]
        verify: bool,
        #[arg(long)]
        json: bool,
    },
    /// Apply a unified diff to existing files as one transaction.
    ///
    /// File creation and deletion are not supported. To create a file, use
    /// `greppy write PATH` with content on stdin; it is a separate transaction,
    /// not atomic with edits in a patch.
    #[command(after_help = EDIT_VERIFY_HELP)]
    Patch {
        #[arg(value_name = "DIFF", allow_hyphen_values = true)]
        diff: Option<String>,
        /// Write even if the result has more syntax errors than the current file.
        #[arg(long)]
        allow_syntax_errors: bool,
        #[arg(long = "dry-run")]
        dry_run: bool,
        #[arg(long)]
        verify: bool,
        #[arg(long)]
        json: bool,
    },
    /// Print deterministic graph statistics for the workspace project:
    /// file count, node counts by label, edge counts by type, and the
    /// node/edge totals.
    Stats,
    /// Store/index diagnostics: schema health, integrity check, workspace
    /// state, graph stats and provider completeness.
    Diagnostics {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Update this installation to the newest release (or `--version TAG`) through the verified
    /// installer; the agent setup stays as it is. Package installs update through the package
    /// manager.
    #[command(visible_alias = "upgrade")]
    Update {
        /// Release to install, e.g. v0.4.3 (default: the latest release).
        #[arg(long, value_name = "TAG")]
        version: Option<String>,
        /// Only say whether there is a newer release.
        #[arg(long)]
        check: bool,
    },
    /// End-to-end health check for the active workspace index.
    Doctor {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Who calls or uses `S` — incoming CALLS and USAGE edges,
    /// printed as `qualified_name file:line`. With `--code`, also prints
    /// each caller's source span so the agent reads the body without a
    /// separate file Read.
    WhoCalls {
        /// The symbols to answer for. Several are answered in one call:
        /// `greppy who-calls A B C`. `-` reads them from the pipe.
        #[arg(value_name = "SYMBOL")]
        symbols: Vec<String>,
        /// Restrict returned callers to these files or directory subtrees.
        /// Repeatable; this is the only path filter.
        #[arg(long = "path", value_name = "PATH")]
        path_opts: Vec<String>,
        /// Also print the source code span of each result node.
        #[arg(long)]
        code: bool,
        /// Print every caller (lift the default NAV_LIMIT cap).
        #[arg(long)]
        all: bool,
        /// Emit machine-readable JSON with exact count metadata.
        #[arg(long)]
        json: bool,
    },
    /// Resolved indexed definitions called by `S` — direct outgoing CALLS
    /// edges, printed as `qualified_name file:line`. External or unresolved
    /// calls are not included; an empty answer does not prove the source has
    /// no calls. Use `greppy read S` for source. With `--code`, also prints
    /// each resolved callee's source span.
    Callees {
        /// The symbols to answer for. Several are answered in one call:
        /// `greppy callees A B C`. `-` reads them from the pipe.
        #[arg(value_name = "SYMBOL")]
        symbols: Vec<String>,
        /// Restrict returned callees to these files or directory subtrees.
        /// Repeatable; this is the only path filter.
        #[arg(long = "path", value_name = "PATH")]
        path_opts: Vec<String>,
        /// Also print the source code span of each result node.
        #[arg(long)]
        code: bool,
        /// Print every callee (lift the default NAV_LIMIT cap).
        #[arg(long)]
        all: bool,
        /// Emit machine-readable JSON with exact count metadata.
        #[arg(long)]
        json: bool,
    },
    /// Top symbols by incoming edge degree. Default edge type is CALLS, so this
    /// shows the most-called symbols in the current project.
    FanIn {
        /// Edge type to rank by (CALLS, USAGE, USES, TYPE_REF, IMPORTS).
        #[arg(long, default_value = "CALLS")]
        edge: String,
        /// Emit machine-readable JSON with exact count metadata.
        #[arg(long)]
        json: bool,
    },
    /// Top symbols by outgoing edge degree. Default edge type is CALLS, so
    /// this shows the symbols that directly call the most other symbols.
    FanOut {
        /// Edge type to rank by (CALLS, USAGE, USES, TYPE_REF, IMPORTS).
        #[arg(long, default_value = "CALLS")]
        edge: String,
        /// Emit machine-readable JSON with exact count metadata.
        #[arg(long)]
        json: bool,
    },
    /// Locate the innermost indexed graph symbol enclosing a grep-style
    /// `file:line` location. Accepts either `graph-locate src/lib.rs:42` or
    /// `graph-locate --file src/lib.rs --line 42`.
    GraphLocate {
        /// Grep-style location (`file:line`), split on the last colon.
        location: Option<String>,
        /// Repo-relative or absolute file path.
        #[arg(long)]
        file: Option<String>,
        /// One-based source line.
        #[arg(long)]
        line: Option<i64>,
        /// Emit machine-readable JSON with freshness/provider metadata.
        #[arg(long)]
        json: bool,
    },
    /// Everything around a place in one call: the symbol at `file:line` (or
    /// the named symbol), its direct callers, everything that reaches it,
    /// what it calls and what it reaches.
    Isolate {
        /// `file:line`, or a symbol as `who-calls` takes it. Several are
        /// answered one after another.
        #[arg(required = true)]
        places: Vec<String>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show every call chain between two symbols as one tree of call sites.
    /// The start is printed at its definition; each indented child is the
    /// editable site in its parent that calls the named symbol.
    Path {
        /// Source symbol (the path start).
        #[arg(long)]
        from: Option<String>,
        /// Destination symbol (the path goal).
        #[arg(long)]
        to: Option<String>,
        /// Stored edge type to follow (CALLS, USAGE, TYPE_ASSIGN, IMPORTS).
        #[arg(
            long,
            default_value = "CALLS",
            value_parser = ["CALLS", "USAGE", "TYPE_ASSIGN", "IMPORTS"],
            ignore_case = true
        )]
        edge: String,
        /// Emit machine-readable JSON with exact shortest-path metadata.
        #[arg(long)]
        json: bool,
        #[arg(skip)]
        code: bool,
        #[arg(skip)]
        all: bool,
    },
    /// Every source line matching a regular expression.
    SearchPattern {
        /// The regular expression (or literal text with `--fixed`) to find.
        #[arg(value_name = "REGEX")]
        query: Option<String>,
        /// Emit machine-readable JSON with the existing stable shape.
        #[arg(long)]
        json: bool,
        /// Treat REGEX as literal text instead of a regular expression.
        #[arg(long)]
        fixed: bool,
        /// Match case-insensitively (grep's -i).
        #[arg(short = 'i', long = "ignore-case")]
        ignore_case: bool,
        /// Print N source lines after each match (grep's -A).
        #[arg(short = 'A', long = "after-context", value_name = "N")]
        after_context: Option<usize>,
        /// Print N source lines before each match (grep's -B).
        #[arg(short = 'B', long = "before-context", value_name = "N")]
        before_context: Option<usize>,
        /// Print N source lines around each match (grep's -C).
        #[arg(short = 'C', long = "context", value_name = "N")]
        context: Option<usize>,
        /// Restrict matches by the enclosing definition's kind.
        #[arg(long, value_name = "KIND")]
        kind: Option<String>,
        /// Restrict matches to these files or directory subtrees. Repeatable;
        /// this is the only path filter.
        #[arg(long = "path", value_name = "PATH")]
        path_opts: Vec<String>,
        /// Also print each matched source line verbatim.
        #[arg(long)]
        code: bool,
        /// Print every result instead of the five-row distribution sample.
        #[arg(long)]
        all: bool,
    },
    /// Definitions whose name contains NAME.
    SearchSymbol {
        /// The names or name fragments to look up. Several are answered in
        /// one call: `greppy search-symbol A B`.
        #[arg(value_name = "NAME")]
        query: Vec<String>,
        /// Restrict matches to one definition kind.
        #[arg(long, value_name = "KIND")]
        kind: Option<String>,
        /// Restrict matches to these files or directory subtrees. Repeatable;
        /// this is the only path filter.
        #[arg(long = "path", value_name = "PATH")]
        path_opts: Vec<String>,
        /// Emit machine-readable JSON with the existing stable shape.
        #[arg(long)]
        json: bool,
        /// Also print each definition's source.
        #[arg(long)]
        code: bool,
        /// Print every matching definition.
        #[arg(long)]
        all: bool,
    },
    /// Fused search: combine literal/full-text, symbol, fuzzy semantic,
    /// and graph-neighbour signals into grep-like ranked hits.
    /// This is search output, not a generated answer: each row stays
    /// grep-shaped, `file:line:snippet`; `--explain` appends
    /// `# score=… signals=… symbol=…` to every row.
    Plus {
        query: Option<String>,
        /// Number of ranked hits to print.
        #[arg(long, default_value_t = 10)]
        k: usize,
        /// Restrict hits to these files or directory subtrees. Repeatable.
        #[arg(long = "path", value_name = "PATH")]
        path_opts: Vec<String>,
        /// Print the enclosing source span under symbol-backed hits.
        #[arg(long)]
        code: bool,
        /// Append score/signals/symbol diagnostics after the grep-like row.
        #[arg(long)]
        explain: bool,
        /// Emit machine-readable JSON with freshness and output-budget metadata.
        #[arg(long)]
        json: bool,
    },
    /// Definitions that do what a plain-English query describes.
    Search {
        /// Everything after the verb is joined into one meaning query.
        #[arg(value_name = "WHAT IT DOES")]
        query_parts: Vec<String>,
        /// Restrict matches to one definition kind.
        #[arg(long, value_name = "KIND")]
        kind: Option<String>,
        /// Restrict matches to these files or directory subtrees. Repeatable;
        /// this is the only path filter.
        #[arg(long = "path", value_name = "PATH")]
        path_opts: Vec<String>,
        /// Emit machine-readable JSON with the existing stable shape.
        #[arg(long)]
        json: bool,
        /// Also print each definition's source.
        #[arg(long)]
        code: bool,
        /// Accepted for family consistency; meaning search remains ranked to eight hits.
        #[arg(long)]
        all: bool,
    },
    /// Legacy compatibility command for resolving definitions. Prefer
    /// `search` for meaning-based search and `brief` for a compact
    /// structural digest.
    ///
    /// Resolve the most relevant definitions for `<query>` and print their
    /// ACTUAL SOURCE SPANS (not just file:line pointers), so an agent reads
    /// the relevant function/struct bodies directly instead of opening the
    /// files. Resolution unions symbol search, semantic search, and code
    /// search; results are ranked and the top-K (default 6) spans are
    /// emitted with a compact `== qualified_name (file:start-end) ==`
    /// header. Each span is capped (default 60 lines) with a truncation
    /// note.
    ///
    /// For MULTI-WORD natural-language queries (which contain spaces), when
    /// exact/FTS/algorithmic-semantic resolution finds nothing, this legacy command
    /// automatically falls back to NATIVE EmbeddingGemma vector similarity
    /// over the indexed code-span embeddings — the case where the question
    /// shares no literal words with the target definition. Bare single
    /// identifiers keep the lean exact find-definition path and never invoke
    /// the model, so exact-name / graph queries stay vector-free (router
    /// contract: `avoid_embedding` classes never touch the embedding model).
    /// The vector fallback uses greppy's bundled embedding model.
    #[command(hide = true)]
    Context {
        /// The natural-language or symbol query to resolve to definitions.
        query: Option<String>,
        /// Number of top definitions to emit (default 6).
        #[arg(long, default_value_t = 6)]
        k: usize,
        /// Print 1-based line numbers alongside the source span.
        #[arg(long)]
        lines: bool,
        /// Emit machine-readable JSON with freshness and truncation metadata.
        #[arg(long)]
        json: bool,
        /// Accepted for agent ergonomics — no-op.
        #[arg(long)]
        code: bool,
        /// Accepted for agent ergonomics — no-op.
        #[arg(long)]
        all: bool,
    },
    /// Internal: warm embedding daemon (spawned automatically by query
    /// commands; lazy-loads the model, drops it after an idle TTL to free
    /// GPU memory, exits after a longer idle TTL). Not part of the public
    /// surface.
    #[cfg(any(unix, windows))]
    #[command(hide = true, name = "embed-daemon")]
    EmbedDaemon {
        #[arg(long)]
        socket: String,
        #[arg(long)]
        gguf: String,
        #[arg(long)]
        tokenizer: String,
        #[arg(long)]
        model_id: String,
        #[arg(long)]
        max_length: Option<usize>,
        /// Load the model immediately at startup (session prewarm) instead
        /// of on the first request.
        #[arg(long)]
        prewarm: bool,
    },
    /// Experimental web runtime. Not a production Playwright compatibility claim.
    Web {
        #[command(subcommand)]
        command: WebCommand,
    },
    /// Accessibility-tree computer use. Off in the built-in agent until enabled.
    Desktop {
        #[command(subcommand)]
        command: crate::desktop::DesktopVerb,
    },
    /// Enable or show the web or desktop manual.
    Capabilities {
        #[command(subcommand)]
        command: crate::capabilities::CapabilitiesVerb,
    },
    /// Use tools of MCP servers, over Streamable HTTP or stdio.
    Mcp {
        #[command(subcommand)]
        command: crate::mcp::McpVerb,
    },
    /// Show, accept, reject or export what `greppy -p` runs handed in.
    Delivery {
        #[command(subcommand)]
        command: crate::delivery::DeliveryCommand,
    },
    /// Internal: warm Qwen3.5 summarization daemon for `brief`.
    #[cfg(any(unix, windows))]
    #[command(hide = true, name = "summarize-daemon")]
    SummarizeDaemon {
        #[arg(long)]
        socket: String,
        #[arg(long)]
        gguf: String,
        #[arg(long)]
        tokenizer: String,
        #[arg(long)]
        model_id: String,
        /// Load the model immediately at startup instead of on first request.
        #[arg(long)]
        prewarm: bool,
    },
}
