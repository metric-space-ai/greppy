//! `greppy-core` — shared types and error definitions for the workspace.
//!
//! This crate hosts:
//! - [`Error`] — the public error type used by all other crates. It
//!   does not use `anyhow` on the public API; conversion into `anyhow` is
//!   the caller's choice.
//! - [`Result`] — shorthand for `Result<T, Error>`.
//! - [`logging`] — tracing initialisation used by the `cli` crate and
//!   integration tests.
//!
//! What this crate is **not**:
//! - It does **not** contain placeholder, mock, demo, or fake modules. If
//!   you find a `mod demo` or `mod mock` here, it is a bug.

#![deny(rust_2018_idioms)]
#![warn(missing_debug_implementations)]

/// Stable base identifier for indexer output stored in
/// `workspace_state.indexer_version`. Bump this whenever the extraction or
/// the persisted edge/node format changes in a way that makes an OLD store
/// wrong or incomplete: the freshness fingerprint then mismatches and the
/// affected stores auto-reindex on next use instead of silently serving
/// stale data (they previously stayed "fresh" and thus wrong across binary
/// upgrades — robustness lesson from the O3/O8/O9/P4 batch).
///   v1 -> v2 (2026-07-07): O9 discovery boundary, O8 resolver window,
///   O3 closure attribution, P4 edge call-site line now persisted.
///   v2 -> v3 (2026-07-12): preserve Rust receiver-call shape and resolve
///   receiver dispatch only to Method nodes, never same-named free functions.
///   v3 -> v4 (2026-07-12): resolve type-evident local receiver calls, use a
///   wider P-core work queue, and keep source bodies authoritative in the
///   worktree instead of duplicating them into SQLite by default.
///   v4 -> v5 (2026-09-05): Rust grammar 0.24.2 correctly parses borrows of
///   the contextual identifier `raw`; old extraction trees may be incomplete.
///   v5 -> v6: resolve module-qualified Rust calls before same-file twins;
///   existing resolved CALLS edges must not survive as a no-op incremental run.
///   v6 -> v7: retain grouped Rust reexports and scoped function-item usages;
///   existing ambiguous caller edges need complete re-extraction/resolution.
///   v7 -> v8: recognize imported Effect.fn callback bindings as Functions.
///   v8 -> v9: persist Rust declared-field and trait receiver facts required
///   by caller repair; unchanged-source v8 nodes need full re-extraction.
///   v9 -> v10: persist JS/TS computed, private, string and numeric methods;
///   unchanged-source v9 graphs lack their reference-source definitions.
///   v10 -> v11: CALLS for nine more languages, Rust calls into inline `mod`
///   blocks, workspace-crate / language-scoped / alias call resolution; their
///   new node and edge properties exist only after full re-extraction.
///
/// A bump removes the whole graph first, and with it every embedding. What only
/// some languages extract anew belongs into
/// `greppy_parser::extraction_revision`: that keeps the unchanged definitions
/// and their embeddings.
pub const INDEXER_VERSION_BASE: &str = "greppy-indexer-v11";

/// The version an index records: [`INDEXER_VERSION_BASE`], and the discovery
/// scope when it is not the default one. An index of another scope holds
/// another file set.
pub fn indexer_version(discover_scope: &str) -> String {
    if discover_scope == "default" {
        INDEXER_VERSION_BASE.into()
    } else {
        format!("{INDEXER_VERSION_BASE};discover_scope={discover_scope}")
    }
}

pub mod cache;
pub mod diag;
pub mod error;
pub mod git_fingerprint;
pub mod logging;
pub mod membudget;
pub mod profile;
pub mod spans;
pub mod strutil;
pub mod sysinfo;
pub mod validate;
pub mod workspace;

pub use crate::diag::{Diagnostics, Snapshot, SAMPLE_CAPACITY};
pub use crate::error::{Error, Result};
pub use crate::git_fingerprint::GitFingerprint;
pub use crate::membudget::{
    budget as mem_budget, init as mem_budget_init, over_budget as mem_over_budget, rss as mem_rss,
    worker_budget as mem_worker_budget,
};
pub use crate::profile::{
    enable as profile_enable, init as profile_init, is_active as profile_is_active,
    span as profile_span, ProfileSpan, Profiler, Span as ProfileScope, Started as ProfileStarted,
    PROFILE_ENV,
};
pub use crate::sysinfo::{
    default_worker_count, logical_cpu_count, physical_cpu_count, system_info, total_ram, SystemInfo,
};
pub use crate::validate::{
    is_valid_project_name, is_valid_shell_arg, json_escape, validate_project_name,
    validate_shell_arg, ProjectNameError, ShellArgError,
};
pub use crate::workspace::{
    project_identity, resolve_workspace_root, store_dir, store_path, workspace_hash,
    PROJECT_IDENTITY_ENV,
};
