//! Integration tests for the Track-A graph-navigation commands:
//! `who-calls` and the extended `trace` (incoming
//! direction + edge filter + depth).
//!
//! These spawn the real `greppy` binary against a multi-file fixture
//! indexed end-to-end, so the cross-file CALLS / USES / TYPE_REF edges
//! resolved by the indexer/resolver are exercised exactly as an agent
//! would see them. Each test gets an isolated `GREPPY_STORE_DIR` so
//! parallel runs never collide.
//!
//! The fixture shapes mirror the proven cross-file edge tests in
//! `crates/indexer/src/lib.rs` (`cross_file_calls_edge_is_persisted_*`,
//! `cross_file_type_ref_edge_is_persisted`,
//! `cross_file_uses_edge_is_persisted`) so we know the indexer really
//! produces the edges these commands read back.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_greppy")
}

fn fresh_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("greppy-cli-graphnav-{tag}-{pid}-{n}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn find_graph_db(store_dir: &Path) -> Option<PathBuf> {
    fn walk(dir: &Path, found: &mut Option<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, found);
            } else if path.file_name().and_then(|name| name.to_str()) == Some("graph.db") {
                *found = Some(path);
                return;
            }
            if found.is_some() {
                return;
            }
        }
    }

    let mut found = None;
    walk(store_dir, &mut found);
    found
}

fn set_rust_provider_completeness(
    store_dir: &Path,
    supported: &[&str],
    unsupported: &[&str],
    files_failed: i64,
) {
    let db = find_graph_db(store_dir).expect("graph.db after fixture index");
    let store = greppy_store::Store::open(&db).expect("open provider fixture store");
    let supported = serde_json::to_string(supported).unwrap();
    let unsupported = serde_json::to_string(unsupported).unwrap();
    let changed = store
        .conn()
        .execute(
            "UPDATE provider_state
             SET status = 'partial', supported_edge_classes = ?1,
                 unsupported_edge_classes = ?2, files_failed = ?3
             WHERE project = 'repo' AND language = 'rust'",
            rusqlite::params![supported, unsupported, files_failed],
        )
        .expect("update Rust provider fixture");
    assert_eq!(changed, 1, "fixture must contain one Rust provider row");
}

/// Build a git-rooted repo whose `src/lib.rs` exercises all three
/// cross-file reference edges into `src/helper.rs` / `src/types.rs`:
///
/// * `caller()`  --CALLS-->    `do_it()`       (helper.rs)
/// * `render(w: Widget)` --TYPE_REF--> `Widget` (types.rs)
/// * `build()`   --USES-->     `Marker`        (types.rs)
///
/// Returns (repo_root, store_dir).
fn make_graph_repo(tag: &str) -> (PathBuf, PathBuf) {
    let root = fresh_dir(tag);
    let repo = root.join("repo");
    let src = repo.join("src");
    std::fs::create_dir_all(&src).unwrap();
    // `.git` is the repo-root marker resolve_root walks up to find.
    std::fs::create_dir_all(repo.join(".git")).unwrap();

    // lib.rs references symbols defined in the two sibling modules.
    std::fs::write(
        src.join("lib.rs"),
        r#"
mod helper;
mod types;

fn caller() {
    helper::do_it();
}

fn render(w: types::Widget) -> u32 { w.w }

fn build() {
    let _m = make(types::Marker);
}

fn make(_x: types::Marker) {}
"#,
    )
    .unwrap();

    std::fs::write(
        src.join("helper.rs"),
        "pub fn do_it() -> u32 {\n    let answer = 42;\n    answer\n}\n",
    )
    .unwrap();

    std::fs::write(
        src.join("types.rs"),
        "pub struct Widget { pub w: u32 }\npub struct Marker;\n",
    )
    .unwrap();

    let store = root.join("store");
    (repo, store)
}

fn make_python_class_repo(tag: &str) -> (PathBuf, PathBuf) {
    let root = fresh_dir(tag);
    let repo = root.join("repo");
    let checkov = repo.join("checkov");
    let cloudformation = checkov.join("cloudformation");
    std::fs::create_dir_all(&cloudformation).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();

    std::fs::write(
        checkov.join("runner_filter.py"),
        r#"def setup_filter():
    return 1

def should_run_check():
    return 2

class RunnerFilter:
    def __init__(self):
        setup_filter()

    def apply(self):
        should_run_check()
        setup_filter()
"#,
    )
    .unwrap();

    std::fs::write(
        cloudformation.join("runner.py"),
        r#"from checkov.runner_filter import RunnerFilter

def build_filter():
    return RunnerFilter()

def use_filter():
    f = RunnerFilter()
    return f
"#,
    )
    .unwrap();

    let store = root.join("store");
    (repo, store)
}

fn index_python_class_fixture(tag: &str) -> (PathBuf, PathBuf) {
    let (repo, store) = make_python_class_repo(tag);
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(
        code, 0,
        "index . should succeed; stderr={err}\nstdout={out}"
    );
    (repo, store)
}

fn run(args: &[&str], cwd: &Path, store_dir: &Path) -> (i32, String, String) {
    run_with_env(args, cwd, store_dir, &[])
}

fn run_with_env(
    args: &[&str],
    cwd: &Path,
    store_dir: &Path,
    envs: &[(&str, &str)],
) -> (i32, String, String) {
    let mut cmd = Command::new(bin());
    cmd.args(args)
        .current_dir(cwd)
        .env("GREPPY_STORE_DIR", store_dir)
        .env("GREPPY_TEST_SKIP_INFERENCE", "1");
    for (key, value) in envs {
        cmd.env(key, value);
    }
    let out = cmd.output().expect("spawn greppy");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn run_with_stdin(
    args: &[&str],
    stdin: &str,
    cwd: &Path,
    store_dir: &Path,
) -> (i32, String, String) {
    use std::io::Write as _;

    let mut child = Command::new(bin())
        .args(args)
        .current_dir(cwd)
        .env("GREPPY_STORE_DIR", store_dir)
        .env("GREPPY_TEST_SKIP_INFERENCE", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn greppy with stdin");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(stdin.as_bytes())
        .expect("write greppy stdin");
    let out = child.wait_with_output().expect("wait for greppy");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Index the fixture once and assert it succeeded; shared setup.
fn index_fixture(tag: &str) -> (PathBuf, PathBuf) {
    let (repo, store) = make_graph_repo(tag);
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(
        code, 0,
        "index . should succeed; stderr={err}\nstdout={out}"
    );
    (repo, store)
}

// ---------------------------------------------------------------------------
// who-calls — incoming CALLS edges resolve to the cross-file caller.
// ---------------------------------------------------------------------------

/// A module-qualified call (`store::resolve_root()`) belongs to the named
/// module even when the caller's own file defines a same-named function.
/// Before the qualifier was honoured, the store function had no callers and
/// the local twin collected both call sites (readiness ledger, item 5).
#[test]
fn who_calls_honours_the_module_qualifier_over_a_same_file_twin() {
    let (repo, store) = make_graph_repo("qualified-caller");
    let src = repo.join("src");
    std::fs::write(
        src.join("lib.rs"),
        "mod helper;\nmod types;\nmod store;\nmod app;\n",
    )
    .unwrap();
    std::fs::write(src.join("store.rs"), "pub fn resolve_root() -> u32 { 1 }\n").unwrap();
    std::fs::write(
        src.join("app.rs"),
        "use crate::store;\n\npub fn resolve_root() -> u32 { 2 }\n\npub fn use_store_root() -> u32 {\n    store::resolve_root()\n}\n\npub fn use_local_root() -> u32 {\n    resolve_root()\n}\n",
    )
    .unwrap();
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(
        code, 0,
        "index . should succeed; stderr={err}\nstdout={out}"
    );

    let (code, out, _) = run(&["who-calls", "src/store.rs::resolve_root"], &repo, &store);
    assert_eq!(code, 0, "who-calls store::resolve_root: {out}");
    assert!(
        out.contains("use_store_root") && !out.contains("use_local_root"),
        "the qualified call must be the store function's only caller: {out}"
    );

    let (code, out, _) = run(&["who-calls", "src/app.rs::resolve_root"], &repo, &store);
    assert_eq!(code, 0, "who-calls app::resolve_root: {out}");
    assert!(
        out.contains("use_local_root") && !out.contains("use_store_root"),
        "the unqualified call must be the local twin's only caller: {out}"
    );

    let (code, out, _) = run(&["callees", "use_store_root"], &repo, &store);
    assert_eq!(code, 0, "callees use_store_root: {out}");
    assert!(
        out.contains("src/store.rs"),
        "callees must point at the store module: {out}"
    );
}

#[test]
fn index_upgrade_repairs_old_call_edges_without_source_edits() {
    let (repo, store_dir) = make_graph_repo("old-call-edges");
    let src = repo.join("src");
    std::fs::write(src.join("lib.rs"), "mod store;\nmod app;\n").unwrap();
    std::fs::write(src.join("store.rs"), "pub fn resolve_root() -> u32 { 1 }\n").unwrap();
    std::fs::write(src.join("app.rs"), "use crate::store;\npub fn resolve_root() -> u32 { 2 }\npub fn use_store_root() -> u32 { store::resolve_root() }\n").unwrap();
    let (code, out, err) = run(&["index", "."], &repo, &store_dir);
    assert_eq!(code, 0, "{out}\n{err}");
    let db = find_graph_db(&store_dir).unwrap();
    {
        let store = greppy_store::Store::open(&db).unwrap();
        // Simulate the persisted v5 defect, keeping raw callee_path metadata
        // and unchanged file hashes so a no-op incremental run cannot repair it.
        store
            .conn()
            .execute(
                "UPDATE workspace_state SET indexer_version = 'greppy-indexer-v5'",
                [],
            )
            .unwrap();
        let changed = store.conn().execute(
            "UPDATE edges SET target_id = (SELECT id FROM nodes WHERE name = 'resolve_root' AND file_path = 'src/app.rs')
             WHERE edge_type = 'CALLS' AND source_id = (SELECT id FROM nodes WHERE name = 'use_store_root' AND file_path = 'src/app.rs')",
            [],
        ).unwrap();
        assert_eq!(
            changed, 1,
            "seed the wrong same-file twin as the persisted target"
        );
    }
    let (code, out, err) = run(&["index", "."], &repo, &store_dir);
    assert_eq!(
        code, 0,
        "upgrade must rebuild persisted edges: {out}\n{err}"
    );
    let (code, out, err) = run(
        &["who-calls", "src/store.rs::resolve_root"],
        &repo,
        &store_dir,
    );
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(
        out.contains("use_store_root"),
        "missing real caller after upgrade: {out}\n{err}"
    );
    let (code, out, err) = run(
        &["who-calls", "src/app.rs::resolve_root"],
        &repo,
        &store_dir,
    );
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(
        !out.contains("use_store_root"),
        "stale wrong edge survived migration: {out}\n{err}"
    );
    let store =
        greppy_store::Store::open_with(&db, greppy_store::OpenOptions::read_only()).unwrap();
    assert!(store
        .list_workspace_states()
        .unwrap()
        .iter()
        .all(|state| state.indexer_version == greppy_core::INDEXER_VERSION_BASE));
}

#[test]
fn who_calls_lists_cross_file_caller_with_file_line() {
    let (repo, store) = index_fixture("whocalls");

    // `do_it` is defined in helper.rs and called by `caller` in lib.rs.
    let (code, out, err) = run(&["who-calls", "do_it"], &repo, &store);
    assert_eq!(
        code, 0,
        "who-calls should exit 0; stderr={err}\nstdout={out}"
    );
    assert!(
        out.contains("caller"),
        "who-calls do_it must list the caller `caller`; got: {out:?}"
    );
    assert!(
        out.contains("src/lib.rs:"),
        "who-calls must print the caller's file:line (src/lib.rs); got: {out:?}"
    );
    // The callee itself must NOT appear as its own caller.
    assert!(
        !out.contains("(no callers)"),
        "who-calls must find at least one caller; got: {out:?}"
    );
}

#[test]
fn who_calls_resolves_function_items_under_a_src_core_crate_root() {
    let root = fresh_dir("src-core-crate-root");
    let repo = root.join("repo");
    let store = root.join("store");
    let channels = repo.join("src/core/mission/channels");
    let business_os = repo.join("src/core/decoy/business_os");
    std::fs::create_dir_all(&channels).unwrap();
    std::fs::create_dir_all(&business_os).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"src-core-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[[bin]]\nname = \"fixture\"\npath = \"src/core/main.rs\"\n",
    )
    .unwrap();
    std::fs::write(repo.join("src/core/main.rs"), "mod mission; mod decoy;\n").unwrap();
    std::fs::write(
        repo.join("src/core/decoy/main.rs"),
        "pub fn unrelated_decoy_root() {}\n",
    )
    .unwrap();
    std::fs::write(repo.join("src/core/mission/mod.rs"), "pub mod channels;\n").unwrap();
    std::fs::write(
        channels.join("mod.rs"),
        "pub fn direct_target() {}\npub fn alternate_target() {}\n",
    )
    .unwrap();
    std::fs::write(business_os.join("mod.rs"), "pub mod store;\n").unwrap();
    std::fs::write(
        business_os.join("store.rs"),
        "use crate::mission::channels;\n\
         pub fn direct_caller() { channels::direct_target(); }\n\
         pub fn function_item_caller(flag: bool) {\n\
             let selected = if flag { channels::direct_target } else { channels::alternate_target };\n\
             selected();\n\
         }\n",
    )
    .unwrap();

    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(
        code, 0,
        "index . should succeed; stderr={err}\nstdout={out}"
    );

    let (code, out, err) = run(&["who-calls", "direct_target"], &repo, &store);
    assert_eq!(
        code, 0,
        "who-calls direct_target should succeed; stderr={err}\nstdout={out}"
    );
    assert!(
        out.contains("direct_caller"),
        "missing direct caller: {out}"
    );
    assert!(
        out.contains("function_item_caller"),
        "missing function-item caller: {out}"
    );

    let (code, out, err) = run(&["who-calls", "alternate_target"], &repo, &store);
    assert_eq!(
        code, 0,
        "who-calls alternate_target should succeed; stderr={err}\nstdout={out}"
    );
    assert!(
        out.contains("function_item_caller"),
        "missing alternate function-item caller: {out}"
    );
}

#[test]
fn who_calls_typescript_factory_callback_reports_module_variable() {
    let root = fresh_dir("typescript-factory-callback");
    let repo = root.join("repo");
    let src = repo.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(
        src.join("app.ts"),
        r#"
import { helper } from "./helper.ts";
export const make = Effect.gen(function* () {
    helper(platform);
}).pipe(Effect.withSpan("make"));

Effect.gen(function* () {
    bareHelper(platform);
});
"#,
    )
    .unwrap();
    std::fs::write(
        src.join("helper.ts"),
        "export function helper(platform: string): void {}\nexport function bareHelper(platform: string): void {}\n",
    )
    .unwrap();
    let store = root.join("store");
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(
        code, 0,
        "index . should succeed; stderr={err}\nstdout={out}"
    );

    let (code, out, err) = run(&["who-calls", "helper", "--code"], &repo, &store);
    assert_eq!(
        code, 0,
        "who-calls should exit 0; stderr={err}\nstdout={out}"
    );
    assert!(
        out.contains("src/app.ts:4") && out.contains("make") && out.contains("helper(platform)"),
        "who-calls must report the module variable and exact call site; got: {out:?}"
    );
    assert!(
        !out.contains("no callers") && !out.contains("__file__"),
        "a real callback call must not collapse to an empty answer or file anchor: {out:?}"
    );

    let (code, out, err) = run(&["who-calls", "bareHelper", "--code"], &repo, &store);
    assert_eq!(code, 0, "module caller should exit 0: {out}\n{err}");
    assert!(
        out.contains("src/app.ts:8")
            && out.contains("<module>")
            && out.contains("bareHelper(platform)"),
        "a bare module callback must report its real call site: {out:?}"
    );

    // Recreate the already-persisted graph from the reported installation:
    // both raw and resolved CALLS sources point at the synthetic file anchor,
    // while source files and the workspace fingerprint remain unchanged. A
    // replacement executable must answer from this retained graph without a
    // rebuild (and therefore without invalidating reusable embeddings).
    let db = find_graph_db(&store).unwrap();
    {
        let old = greppy_store::Store::open(&db).unwrap();
        let raw = old
            .conn()
            .execute(
                "UPDATE raw_edges SET source_qname = 'src/app.ts::__file__'
                 WHERE edge_type = 'CALLS' AND json_extract(properties, '$.callee_name') = 'helper'",
                [],
            )
            .unwrap();
        assert_eq!(raw, 1, "seed the persisted v6 raw CALLS source");
        let resolved = old
            .conn()
            .execute(
                "UPDATE edges SET source_id = (SELECT id FROM nodes WHERE qualified_name = 'src/app.ts::__file__')
                 WHERE edge_type = 'CALLS' AND json_extract(properties, '$.callee_name') = 'helper'",
                [],
            )
            .unwrap();
        assert_eq!(resolved, 1, "seed the persisted v6 resolved CALLS source");
        let usage = old
            .conn()
            .execute(
                "INSERT INTO edges (project, source_id, target_id, edge_type, properties)
                 SELECT source.project, source.id, target.id, 'USAGE', '{\"line\":2}'
                 FROM nodes source, nodes target
                 WHERE source.qualified_name = 'src/app.ts::__file__'
                   AND target.qualified_name = 'src/helper.ts::Function::helper'
                   AND target.project = source.project",
                [],
            )
            .unwrap();
        assert_eq!(usage, 1, "seed an earlier same-anchor USAGE site");
    }
    let (code, out, err) = run(&["who-calls", "helper", "--code"], &repo, &store);
    assert_eq!(
        code, 0,
        "retained-graph who-calls should exit 0: {out}\n{err}"
    );
    assert!(
        out.contains("src/app.ts:4")
            && out.contains("<module>")
            && out.contains("helper(platform)"),
        "the replacement executable must expose the retained call without reindexing: {out:?}"
    );
    assert!(
        !out.contains("src/app.ts:2") && !out.contains("import { helper }"),
        "CALLS evidence must win over an earlier same-anchor USAGE: {out:?}"
    );

    let (code, out, err) = run(&["who-calls", "helper", "--json"], &repo, &store);
    assert_eq!(code, 0, "retained-graph JSON should exit 0: {out}\n{err}");
    let value: serde_json::Value = serde_json::from_str(&out).unwrap();
    let hit = &value["hits"][0];
    assert_eq!(hit["qualified_name"], "src/app.ts::__file__", "{value}");
    assert_eq!(hit["name"], "<module>", "{value}");
    assert_eq!(hit["line"], 4, "{value}");
    assert_eq!(hit["start_line"], 4, "{value}");
    assert_eq!(hit["end_line"], 4, "{value}");

    let (code, read_out, read_err) = run_with_stdin(&["read", "-"], &out, &repo, &store);
    assert_eq!(
        code, 0,
        "canonical retained caller must round-trip through read: {read_out}\n{read_err}"
    );
    assert!(
        read_out.contains("src/app.ts:") && read_out.contains("helper(platform)"),
        "piped module identity must resolve back to its source file: {read_out:?}"
    );

    let (code, head_out, head_err) =
        run_with_stdin(&["read", "-", "--head", "2"], &out, &repo, &store);
    assert_eq!(
        code, 0,
        "module head read should succeed: {head_out}\n{head_err}"
    );
    assert!(
        head_out.contains("import { helper }") && !head_out.contains("helper(platform)"),
        "--head must slice the current file span rather than the old 1:1 anchor: {head_out:?}"
    );

    let (code, tail_out, tail_err) =
        run_with_stdin(&["read", "-", "--tail", "3"], &out, &repo, &store);
    assert_eq!(
        code, 0,
        "module tail read should succeed: {tail_out}\n{tail_err}"
    );
    assert!(
        tail_out.contains("bareHelper(platform)"),
        "--tail must address the end of the current file span: {tail_out:?}"
    );

    let (code, smart_out, smart_err) = run_with_stdin(&["read-smart", "-"], &out, &repo, &store);
    assert_eq!(
        code, 0,
        "canonical module caller must round-trip through read-smart: {smart_out}\n{smart_err}"
    );
    assert!(
        smart_out.contains("helper(platform)") && smart_out.contains("bareHelper(platform)"),
        "read-smart must expose the verified module source without a fabricated callable: {smart_out:?}"
    );
}

#[test]
fn who_calls_prints_line_span_and_expand_pack_round_trips() {
    let (repo, store) = index_fixture("whocalls-expand");

    let (code, out, err) = run(&["who-calls", "do_it"], &repo, &store);
    assert_eq!(
        code, 0,
        "who-calls should exit 0; stderr={err}\nstdout={out}"
    );
    // An answer line is an address and a name, nothing else: the call site the
    // agent acts on, and who makes the call.
    let caller_line = out
        .lines()
        .find(|line| line.contains("src/lib.rs:"))
        .unwrap_or_else(|| panic!("missing caller line in stdout: {out:?}"));
    let mut fields = caller_line.split_whitespace();
    let address = fields.next().unwrap_or_default();
    assert!(
        address.starts_with("src/lib.rs:") && !address.contains('-'),
        "the address names the call site, not a span, got: {caller_line:?}"
    );
    assert!(
        fields.next().is_some_and(|name| !name.contains("::")
            && !name.contains("src/")
            && !name.contains("Function")),
        "the name is the bare symbol, with no path and no kind, got: {caller_line:?}"
    );
    // Nothing is hidden here, so nothing is counted and nothing is offered.
    assert!(
        !out.contains("Expand:") && !out.contains(" callers:"),
        "a complete answer carries no count and no expand offer, got: {out:?}"
    );
}

#[test]
fn expand_missing_id_reports_clear_message() {
    let (repo, store) = index_fixture("expand-missing");

    let (code, out, err) = run(&["expand", "does-not-exist"], &repo, &store);
    assert_eq!(code, 1, "missing expand id should exit 1; stderr={err}");
    assert!(
        out.contains("expand: id not found in this project or expired: does-not-exist"),
        "missing expand id must be visible on stdout; got: {out:?}"
    );
    assert!(
        out.contains("--root ORIGINAL_PROJECT"),
        "cross-project recovery missing: {out:?}"
    );
    assert!(
        out.contains("rerun the original command"),
        "expired handle recovery missing: {out:?}"
    );
}

#[test]
fn symbol_miss_names_unsupported_indexed_html_without_reindex_loop() {
    let (repo, store) = index_fixture("html-symbol-coverage");
    std::fs::create_dir_all(repo.join("public/crm")).unwrap();
    std::fs::write(
        repo.join("public/crm/index.html"),
        "<script>async function dispatchAction() {} async function refreshCrmData() { return dispatchAction(); }</script>",
    )
    .unwrap();
    let (code, out, err) = run(
        &[
            "search-symbol",
            "dispatchAction",
            "--code",
            "--path",
            "public/crm/index.html",
        ],
        &repo,
        &store,
    );
    assert_eq!(code, 1, "HTML provider is not supported: {out} {err}");
    assert!(
        out.contains("definition extraction is unsupported for indexed file public/crm/index.html")
    );
    assert!(
        out.contains("search-pattern dispatchAction --fixed --path public/crm/index.html --root")
    );
    assert!(out.contains("reindexing does not add symbol coverage"));
    assert!(
        !out.contains("next: refresh definitions")
            && !out.contains("retry without the path filter")
    );

    // A guessed HTML suffix is not evidence that a nonexistent path was
    // indexed and skipped, nor that supported Rust definitions were omitted.
    for path in ["public/crm/missing.html", "src/lib.rs"] {
        let (code, out, err) = run(
            &["search-symbol", "dispatchAction", "--path", path],
            &repo,
            &store,
        );
        assert_eq!(code, 1, "unexpected symbol match: {out} {err}");
        assert!(!out.contains("definition extraction is unsupported"));
    }
    let (code, out, err) = run(
        &[
            "search-pattern",
            "dispatchAction",
            "--fixed",
            "--path",
            "public/crm/index.html",
        ],
        &repo,
        &store,
    );
    assert_eq!(
        code, 0,
        "literal recovery must still find the source: {out} {err}"
    );
    assert!(out.contains("public/crm/index.html"));
}

#[test]
fn who_calls_lists_usage_references_into_a_struct() {
    let (repo, store) = index_fixture("whocalls-struct-usage");

    let (code, out, err) = run(&["who-calls", "Widget"], &repo, &store);
    assert_eq!(
        code, 0,
        "who-calls on a referenced struct should exit 0; stderr={err}\nstdout={out}"
    );
    assert!(
        out.contains("src/lib.rs:") && out.contains("render"),
        "who-calls Widget must print its USAGE referrer in the normal row format; got: {out:?}"
    );
    assert!(
        !out.contains("not a function") && !out.contains("no callers"),
        "a referenced struct must produce rows, not a refusal or empty answer; got: {out:?}"
    );
}

#[test]
fn who_calls_covers_calls_and_usages_without_naming_the_edge() {
    let (repo, store) = index_fixture("references");

    // A call site and a type reference are both "places that use S". The edge
    // kind is how the graph stores them, not something the agent acts on, so it
    // is not printed -- the answer is the address and the symbol.
    let (code, out, err) = run(&["who-calls", "do_it"], &repo, &store);
    assert_eq!(
        code, 0,
        "who-calls should exit 0; stderr={err}\nstdout={out}"
    );
    assert!(
        out.contains("caller") && !out.contains("CALLS"),
        "the caller is named, the edge kind is not; got: {out:?}"
    );

    let (code, out, err) = run(&["who-calls", "Widget"], &repo, &store);
    assert_eq!(
        code, 0,
        "who-calls should exit 0; stderr={err}\nstdout={out}"
    );
    assert!(
        out.contains("render") && !out.contains("USAGE"),
        "a struct's referrers are listed the same way as callers; got: {out:?}"
    );
}

#[test]
fn direct_navigation_json_reports_exact_counts() {
    let (repo, store) = index_fixture("nav-json");

    // The edge kind is no longer part of any answer, so no case asserts one.
    let cases: [(&str, &str, &str, Option<&str>); 3] = [
        ("who-calls", "do_it", "caller", None),
        ("callees", "caller", "do_it", None),
        ("who-calls", "Widget", "render", None),
    ];

    for (cmd, symbol, expected_qname, expected_edge) in cases {
        let (code, out, err) = run(&[cmd, symbol, "--json", "--diagnostics"], &repo, &store);
        assert_eq!(
            code, 0,
            "{cmd} --json should exit 0; stderr={err}\nstdout={out}"
        );
        let v: serde_json::Value = serde_json::from_str(&out)
            .unwrap_or_else(|e| panic!("invalid {cmd} json: {e}; stdout={out:?}"));
        assert_eq!(v["command"], cmd);
        assert_eq!(v["symbol"], symbol);
        assert_eq!(v["project"], "repo");
        assert_eq!(v["symbol_found"], true);
        assert_eq!(v["fresh"], true);
        assert_eq!(v["freshness"]["state"], "fresh");
        assert!(
            v["freshness"]["reasons"].as_array().unwrap().is_empty(),
            "fresh graph must not report stale reasons: {v:?}"
        );
        // The Rust fixture supports the relations these commands actually
        // query; unrelated missing capabilities do not make the answer partial.
        assert_eq!(v["provider_complete"], true, "{v:?}");
        assert_eq!(v["incomplete_provider_count"], 0, "{v:?}");
        assert_eq!(v["incomplete_providers"], serde_json::json!([]));
        assert_eq!(v["total_exact"], 1);
        assert_eq!(v["shown"], 1);
        assert_eq!(v["omitted"], 0);
        assert_eq!(v["truncated"], false);
        assert_eq!(v["expand"]["available"], true);
        assert_eq!(v["expand"]["kind"], "evidence_pack");
        assert!(
            v["expand"]["id"].as_str().is_some_and(|id| !id.is_empty()),
            "{cmd} JSON must expose expand id: {v:?}"
        );
        let hits = v["hits"].as_array().expect("hits array");
        assert_eq!(hits.len(), 1);
        assert!(
            hits[0]["qualified_name"]
                .as_str()
                .unwrap_or("")
                .contains(expected_qname),
            "{cmd} hit should include {expected_qname}, got {v:?}"
        );
        assert!(
            hits[0]["file_path"]
                .as_str()
                .unwrap_or("")
                .starts_with("src/"),
            "{cmd} hit must carry a repo-relative file path, got {v:?}"
        );
        if let Some(edge) = expected_edge {
            assert_eq!(hits[0]["edge_type"], edge);
        }
    }
}

#[test]
fn default_json_is_answer_only_and_diagnostics_restores_the_envelope() {
    let (repo, store) = index_fixture("answer-only-json");

    // Exercise a genuinely missing requested relation. A normal Rust provider
    // is complete for who-calls, even if unrelated capabilities are partial.
    set_rust_provider_completeness(
        &store,
        &["definitions", "calls"],
        &["usages", "semantic"],
        0,
    );

    let (code, out, err) = run(&["who-calls", "do_it", "--json"], &repo, &store);
    assert_eq!(code, 0, "stderr={err}\nstdout={out}");
    let value: serde_json::Value = serde_json::from_str(&out).expect("compact who-calls JSON");
    assert_eq!(value["status"], "ok");
    assert_eq!(value["total_exact"], 1);
    assert_eq!(value["shown"], 1);
    assert!(value.get("omitted").is_none(), "{value}");
    assert!(value.get("truncated").is_none(), "{value}");
    for dropped in [
        "command",
        "project",
        "fresh",
        "freshness",
        "provider_complete",
        "incomplete_provider_count",
        "incomplete_providers",
    ] {
        assert!(value.get(dropped).is_none(), "{dropped} leaked: {value}");
    }
    let hit = &value["hits"][0];
    for required in ["qualified_name", "file", "line", "start_line", "end_line"] {
        assert!(hit.get(required).is_some(), "missing {required}: {value}");
    }
    for dropped in ["file_path", "node_id", "rank", "schema_version"] {
        assert!(hit.get(dropped).is_none(), "{dropped} leaked: {value}");
    }
    assert!(
        value["warning"]
            .as_str()
            .is_some_and(|warning| warning.contains("incomplete provider")),
        "provider incompleteness must survive as one short warning: {value}"
    );

    let (code, out, err) = run(&["search-symbol", "do_it", "--json"], &repo, &store);
    assert_eq!(code, 0, "stderr={err}\nstdout={out}");
    let value: serde_json::Value = serde_json::from_str(&out).expect("compact search JSON");
    let hit = &value["hits"][0];
    assert_eq!(value["status"], "ok");
    for dropped in ["command", "freshness", "node_id", "rank"] {
        assert!(
            value.get(dropped).is_none() && hit.get(dropped).is_none(),
            "{dropped} leaked: {value}"
        );
    }

    let (code, out, err) = run(&["read", "do_it", "--json"], &repo, &store);
    assert_eq!(code, 0, "stderr={err}\nstdout={out}");
    let value: serde_json::Value = serde_json::from_str(&out).expect("compact read JSON");
    assert_eq!(value["status"], "ok");
    assert_eq!(value["total_exact"], 1);
    assert_eq!(value["shown"], 1);
    assert_eq!(value["file"], "src/helper.rs");
    assert!(value["source"]
        .as_str()
        .is_some_and(|source| source.contains("answer = 42")));
    for dropped in ["schema_version", "command", "byte_start", "byte_end"] {
        assert!(value.get(dropped).is_none(), "{dropped} leaked: {value}");
    }

    let (code, out, err) = run(
        &["who-calls", "do_it", "--json", "--diagnostics"],
        &repo,
        &store,
    );
    assert_eq!(code, 0, "stderr={err}\nstdout={out}");
    let value: serde_json::Value = serde_json::from_str(&out).expect("diagnostic who-calls JSON");
    assert_eq!(value["command"], "who-calls");
    assert_eq!(value["freshness"]["state"], "fresh");
    assert!(value["incomplete_providers"].is_array());
}

#[test]
fn first_use_json_is_one_parseable_document_without_progress_noise() {
    let (repo, store) = make_graph_repo("first-use-json");
    let (mut code, mut out, mut err) = run(&["who-calls", "do_it", "--json"], &repo, &store);
    if code == 75 {
        assert!(
            out.is_empty()
                && err.contains("no snapshot is ready yet")
                && err.contains("greppy index status --json"),
            "bounded first-use retry must be explicit; stderr={err:?} stdout={out:?}"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let (status_code, status_out, status_err) =
                run(&["index", "status", "--json"], &repo, &store);
            let healthy = serde_json::from_str::<serde_json::Value>(&status_out)
                .ok()
                .and_then(|value| value["healthy"].as_bool())
                .unwrap_or(false);
            if status_code == 0 && healthy {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "first-use background index did not publish; code={status_code} stderr={status_err} stdout={status_out}"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        (code, out, err) = run(&["who-calls", "do_it", "--json"], &repo, &store);
    }
    assert_eq!(code, 0, "stderr={err}\nstdout={out}");
    assert!(
        !err.contains("first use") && !out.contains("greppy: indexing"),
        "JSON first use must suppress progress noise; stderr={err:?} stdout={out:?}"
    );
    let value: serde_json::Value = serde_json::from_str(&out).expect("first-use JSON document");
    assert_eq!(value["status"], "ok");
    assert_eq!(value["total_exact"], 1);
}

/// Small drift heals in-band (1b7135b): the triggering request reindexes and
/// serves the POST-drift truth with `fresh: true` — never the old generation.
#[test]
fn direct_navigation_json_heals_small_stale_drift_in_band() {
    let (repo, store) = index_fixture("nav-json-stale");
    std::fs::write(
        repo.join("src/lib.rs"),
        r#"
mod helper;
mod types;

fn caller() {
    helper::do_it();
}

fn caller_added_after_index() {
    helper::do_it();
}

fn render(w: types::Widget) -> u32 { w.w + 1 }
"#,
    )
    .unwrap();

    let (code, out, err) = run(
        &["who-calls", "do_it", "--json", "--diagnostics"],
        &repo,
        &store,
    );
    assert_eq!(
        code, 0,
        "healable small drift must serve fresh results; stderr={err}\nstdout={out}"
    );
    let v: serde_json::Value = serde_json::from_str(&out)
        .unwrap_or_else(|e| panic!("invalid nav json: {e}; stdout={out:?}"));
    assert_eq!(v["command"], "who-calls");
    assert_eq!(
        v["fresh"], true,
        "the healed response must prove freshness: {v:?}"
    );
    let hits = v["hits"].as_array().expect("hits array");
    assert!(
        hits.iter().any(|h| {
            h["qualified_name"]
                .as_str()
                .unwrap_or_default()
                .contains("caller_added_after_index")
        }),
        "healed graph must contain the post-drift caller: {v:?}"
    );
}

/// Multi-file drift below the large-drift threshold heals in the same way:
/// one request reindexes BOTH changed files and serves post-drift truth from
/// each of them — never a mix of generations.
#[test]
fn direct_navigation_json_heals_multi_file_stale_drift_in_band() {
    let (repo, store) = index_fixture("nav-json-stale-multi");
    std::fs::write(
        repo.join("src/lib.rs"),
        r#"
mod helper;
mod types;

fn caller() {
    helper::do_it();
}

fn second_caller_added_after_index() {
    helper::do_it();
    helper::late_helper();
}

fn render(w: types::Widget) -> u32 { w.w + 1 }
"#,
    )
    .unwrap();
    std::fs::write(
        repo.join("src/helper.rs"),
        "pub fn do_it() -> u32 { 42 }\npub fn late_helper() -> u32 { 7 }\n",
    )
    .unwrap();

    let (code, out, err) = run(
        &["who-calls", "do_it", "--json", "--diagnostics"],
        &repo,
        &store,
    );
    assert_eq!(
        code, 0,
        "healable multi-file drift must serve fresh results; stderr={err}\nstdout={out}"
    );
    let v: serde_json::Value = serde_json::from_str(&out)
        .unwrap_or_else(|e| panic!("invalid nav json: {e}; stdout={out:?}"));
    assert_eq!(
        v["fresh"], true,
        "the healed response must prove freshness: {v:?}"
    );
    let hits = v["hits"].as_array().expect("hits array");
    assert!(
        hits.iter().any(|h| {
            h["qualified_name"]
                .as_str()
                .unwrap_or_default()
                .contains("second_caller_added_after_index")
        }),
        "healed graph must contain the caller added in lib.rs: {v:?}"
    );

    // The same healed generation must also know the symbol added in the
    // SECOND drifted file, with its post-drift caller.
    let (code, out, err) = run(
        &["who-calls", "late_helper", "--json", "--diagnostics"],
        &repo,
        &store,
    );
    assert_eq!(
        code, 0,
        "the healed generation must resolve the symbol added in helper.rs; stderr={err}\nstdout={out}"
    );
    let v: serde_json::Value = serde_json::from_str(&out)
        .unwrap_or_else(|e| panic!("invalid nav json: {e}; stdout={out:?}"));
    assert_eq!(v["fresh"], true, "second lookup must stay fresh: {v:?}");
    let hits = v["hits"].as_array().expect("hits array");
    assert!(
        hits.iter().any(|h| {
            h["qualified_name"]
                .as_str()
                .unwrap_or_default()
                .contains("second_caller_added_after_index")
        }),
        "late_helper must be called by the post-drift caller: {v:?}"
    );
}

/// Large drift fails closed when automatic healing is explicitly disabled.
/// No command may expose rows from the old generation.
fn large_stale_graph_fixture(tag: &str) -> (PathBuf, PathBuf) {
    let (repo, store) = index_fixture(tag);
    std::fs::write(
        repo.join("src/helper.rs"),
        "pub fn do_it_renamed() -> u32 { 42 }\n",
    )
    .unwrap();
    for i in 0..11 {
        std::fs::write(
            repo.join(format!("src/extra_{i}.rs")),
            format!("pub fn extra_{i}() -> u32 {{ {i} }}\n"),
        )
        .unwrap();
    }
    (repo, store)
}

#[test]
fn graph_commands_refuse_rows_when_auto_reindex_is_disabled() {
    let (repo, store) = large_stale_graph_fixture("graph-stale-gate-brief");

    let (code, out, err) = run_with_env(
        &["brief", "do_it"],
        &repo,
        &store,
        &[("GREPPY_AUTO_REINDEX", "0")],
    );
    assert_eq!(
        code, 75,
        "stale brief must return EX_TEMPFAIL; stderr={err}\nstdout={out}"
    );
    assert!(
        err.is_empty(),
        "brief freshness refusal must stay on stdout; stderr={err:?}"
    );
    assert!(
        out.contains("graph freshness is drift")
            && out.contains("no stale indexed hits emitted")
            && !out.contains("== do_it"),
        "stale brief must explain the refusal without old evidence; got: {out:?}"
    );

    let json_cases: Vec<(Vec<&str>, &str, &str)> = vec![
        (
            vec!["search-graph", "--name", "do_it", "--json", "--diagnostics"],
            "search-graph",
            "hits",
        ),
        (
            vec!["trace", "--symbol", "caller", "--json", "--diagnostics"],
            "trace",
            "steps",
        ),
        (
            vec!["graph-locate", "src/helper.rs:1", "--json", "--diagnostics"],
            "graph-locate",
            "hits",
        ),
        (
            vec!["impact", "do_it", "--json", "--diagnostics"],
            "impact",
            "hits",
        ),
        (vec!["fan-in", "--json", "--diagnostics"], "fan-in", "hits"),
    ];
    for (case, (args, command, collection_field)) in json_cases.into_iter().enumerate() {
        let (repo, store) = large_stale_graph_fixture(&format!("graph-stale-gate-{case}"));
        let (code, out, err) = run_with_env(&args, &repo, &store, &[("GREPPY_AUTO_REINDEX", "0")]);
        assert_eq!(
            code, 75,
            "stale {command} must return EX_TEMPFAIL; stderr={err}\nstdout={out}"
        );
        assert!(
            err.is_empty(),
            "JSON freshness refusal must stay on stdout; stderr={err:?}"
        );
        let v: serde_json::Value = serde_json::from_str(&out)
            .unwrap_or_else(|e| panic!("invalid stale {command} json: {e}; stdout={out:?}"));
        assert_eq!(v["command"], command);
        assert_eq!(
            v["status"], "skipped_stale_index",
            "stale {command} must be skipped: {v:?}"
        );
        assert_eq!(
            v["fresh"], false,
            "{command} must label the result stale: {v:?}"
        );
        assert_eq!(v["freshness"]["state"], "drift");
        assert_eq!(
            v["freshness"]["stale_file_count"], 12,
            "{command} must report the drift extent: {v:?}"
        );
        assert!(
            v[collection_field].as_array().unwrap().is_empty(),
            "refreshing {command} must not serve rows from the old index: {v:?}"
        );
        if command == "impact" {
            assert_eq!(
                v["provider_complete"], true,
                "stale impact metadata must use its default incoming reference union, not broad provider completeness: {v:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// trace --direction incoming — walks back from the callee to the caller.
// ---------------------------------------------------------------------------

#[test]
fn trace_incoming_walks_back_to_caller() {
    let (repo, store) = index_fixture("trace-in");

    // Incoming CALLS trace from `do_it` must include the caller `caller`.
    let (code, out, err) = run(
        &[
            "trace",
            "--symbol",
            "do_it",
            "--direction",
            "incoming",
            "--edge",
            "CALLS",
        ],
        &repo,
        &store,
    );
    assert_eq!(
        code, 0,
        "trace incoming should exit 0; stderr={err}\nstdout={out}"
    );
    assert!(
        out.contains("do_it"),
        "trace must include the start symbol do_it; got: {out:?}"
    );
    assert!(
        out.contains("caller"),
        "incoming trace from do_it must reach `caller`; got: {out:?}"
    );
    // Actionable output: qualified_name + file:line span.
    assert!(
        out.contains("src/lib.rs:"),
        "trace must print actionable file:line for the caller; got: {out:?}"
    );
}

#[test]
fn trace_outgoing_default_walks_to_callee() {
    let (repo, store) = index_fixture("trace-out");

    // Default direction (outgoing) from `caller` must reach `do_it`.
    let (code, out, err) = run(&["trace", "--symbol", "caller"], &repo, &store);
    assert_eq!(
        code, 0,
        "trace outgoing should exit 0; stderr={err}\nstdout={out}"
    );
    assert!(
        out.contains("do_it"),
        "outgoing trace from caller must reach do_it; got: {out:?}"
    );
    assert!(
        out.contains("src/helper.rs:"),
        "outgoing trace must print the callee's file:line (helper.rs); got: {out:?}"
    );
}

#[test]
fn trace_json_reports_steps_counts_and_metadata() {
    let (repo, store) = index_fixture("trace-json");

    let (code, out, err) = run(
        &["trace", "--symbol", "caller", "--json", "--diagnostics"],
        &repo,
        &store,
    );
    assert_eq!(
        code, 0,
        "trace --json should exit 0; stderr={err}\nstdout={out}"
    );
    let v: serde_json::Value = serde_json::from_str(&out)
        .unwrap_or_else(|e| panic!("invalid trace json: {e}; stdout={out:?}"));
    assert_eq!(v["command"], "trace");
    assert_eq!(v["symbol"], "caller");
    assert_eq!(v["project"], "repo");
    assert_eq!(v["symbol_found"], true);
    assert_eq!(v["fresh"], true);
    assert_eq!(v["provider_complete"], false);
    assert_eq!(v["scope"], "bounded_bfs");
    assert_eq!(v["direction"], "outgoing");
    assert_eq!(v["edge_type"], "CALLS");
    assert_eq!(v["max_depth"], 4);
    assert_eq!(v["total_exact"], 2);
    assert_eq!(v["shown"], 2);
    assert_eq!(v["omitted"], 0);
    assert_eq!(v["truncated"], false);
    let steps = v["steps"].as_array().expect("steps array");
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0]["depth"], 0);
    assert!(steps[0]["qualified_name"]
        .as_str()
        .unwrap_or("")
        .contains("caller"));
    assert!(steps[0]["via_edge"].is_null());
    assert_eq!(steps[1]["depth"], 1);
    assert!(steps[1]["qualified_name"]
        .as_str()
        .unwrap_or("")
        .contains("do_it"));
    assert_eq!(steps[1]["via_edge"]["edge_type"], "CALLS");
}

#[test]
fn trace_depth_zero_returns_only_start() {
    let (repo, store) = index_fixture("trace-depth0");

    // depth 0 means: emit only the start node, no neighbours.
    let (code, out, err) = run(
        &["trace", "--symbol", "caller", "--depth", "0"],
        &repo,
        &store,
    );
    assert_eq!(code, 0, "trace --depth 0 should exit 0; stderr={err}");
    assert!(
        out.contains("caller") && out.contains("depth=0"),
        "depth 0 must emit the start node; got: {out:?}"
    );
    assert!(
        !out.contains("do_it"),
        "depth 0 must NOT walk to the callee do_it; got: {out:?}"
    );
}

// ---------------------------------------------------------------------------
// search-symbols — improved output carries label + qualified_name + file:line.
// ---------------------------------------------------------------------------

#[test]
fn search_formats_share_primary_results_counts_filters_and_no_match_codes() {
    let (repo, store) = make_graph_repo("search-format-contract");
    for index in 0..8 {
        std::fs::write(
            repo.join(format!("src/symbol_{index}.rs")),
            "pub fn contract_main() {}\n",
        )
        .unwrap();
    }
    for scope in ["a", "b"] {
        std::fs::create_dir_all(repo.join("src").join(scope)).unwrap();
        for index in 0..2 {
            std::fs::write(
                repo.join(format!("src/{scope}/path_{index}.rs")),
                "pub fn path_match() {}\n",
            )
            .unwrap();
        }
    }
    std::fs::write(
        repo.join("src/kinds.rs"),
        "pub struct ContractKind;\npub fn makeContractKind() {}\n",
    )
    .unwrap();
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0, "{out}\n{err}");
    let (code, text, err) = run(
        &["search-symbol", "contract_main", "--limit", "3"],
        &repo,
        &store,
    );
    assert_eq!(code, 0, "{text}\n{err}");
    let (code, out, err) = run(
        &["search-symbol", "contract_main", "--limit", "3", "--json"],
        &repo,
        &store,
    );
    assert_eq!(code, 0, "{out}\n{err}");
    let value: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(value["total_exact"], 8, "{out}");
    assert_eq!(value["shown"], 3, "{out}");
    assert_eq!(value["omitted"], 5, "{out}");
    let locations = value["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| {
            format!(
                "{}:{}",
                hit["file"]
                    .as_str()
                    .unwrap_or_else(|| panic!("missing compact file: {out}")),
                hit["start_line"]
                    .as_u64()
                    .unwrap_or_else(|| panic!("missing line: {out}"))
            )
        })
        .collect::<Vec<_>>();
    let text_locations = text
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|token| token.starts_with("src/symbol_"))
        .collect::<Vec<_>>();
    assert_eq!(
        text_locations, locations,
        "JSON must only change presentation"
    );

    for command in ["search-symbol", "search-pattern"] {
        let args = [command, "path_match", "--path", "src/b", "--limit", "1"];
        let (code, text, err) = run(&args, &repo, &store);
        assert_eq!(code, 0, "{text}\n{err}");
        assert!(text.contains("src/b/path_0.rs:1"), "{text}");
        assert!(!text.contains("src/a/"), "{text}");
        let mut json_args = args.to_vec();
        json_args.push("--json");
        let (code, out, err) = run(&json_args, &repo, &store);
        assert_eq!(code, 0, "{out}\n{err}");
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            value["total_exact"], 2,
            "count must exclude other directory: {out}"
        );
        assert_eq!(value["shown"], 1, "{out}");
        assert_eq!(value["omitted"], 1, "{out}");
        let location = if command == "search-symbol" {
            format!(
                "{}:{}",
                value["hits"][0]["file"]
                    .as_str()
                    .unwrap_or_else(|| panic!("missing compact file: {out}")),
                value["hits"][0]["start_line"]
                    .as_u64()
                    .unwrap_or_else(|| panic!("missing line: {out}"))
            )
        } else {
            value["hits"][0]["matches"][0]["location"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(location, "src/b/path_0.rs:1");
        let (code, out, err) = run(
            &[command, "ContractKind", "--kind", "struct", "--json"],
            &repo,
            &store,
        );
        assert_eq!(code, 0, "{command}: {out}\n{err}");
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            value["total_exact"], 1,
            "kind filter must precede counting: {out}"
        );
        assert_eq!(value["shown"], 1, "{out}");
        // search-symbol matches names case-insensitively (0.4.2, like symbol
        // resolution); search-pattern stays a case-sensitive text search.
        if command == "search-symbol" {
            let (code, out, err) = run(&[command, "CONTRACT_MAIN"], &repo, &store);
            assert_eq!(code, 0, "case-insensitive name must hit: {out}\n{err}");
            assert!(out.contains("contract_main"), "{out}");
        }
        let misses: &[&str] = if command == "search-symbol" {
            &["QQZZABSENT987654321"]
        } else {
            &["QQZZABSENT987654321", "CONTRACT_MAIN"]
        };
        for &query in misses {
            for json in [false, true] {
                let mut args = vec![command, query];
                if json {
                    args.push("--json");
                }
                let (code, out, err) = run(&args, &repo, &store);
                assert_eq!(
                    code, 1,
                    "primary no-match must remain a miss, {args:?}: {out}\n{err}"
                );
                if json {
                    let value: serde_json::Value = serde_json::from_str(&out).unwrap();
                    assert_eq!(value["total_exact"], 0, "{out}");
                    let status_key = if command == "search-symbol" {
                        "status"
                    } else {
                        "result_status"
                    };
                    assert_eq!(value[status_key], "no_matches", "{out}");
                    assert_eq!(value["hits"].as_array().unwrap().len(), 0, "{out}");
                } else {
                    assert!(out.contains("no_matches"), "{out}");
                }
            }
        }
    }
}

#[test]
fn explicit_cap_pattern_all_preserves_budget_and_offset() {
    let (repo, store) = make_graph_repo("pattern-explicit-all-cap");
    let content = (0..80)
        .map(|i| format!("EXPLICIT_CAP_{i:03}\n"))
        .collect::<String>();
    std::fs::write(repo.join("matches.txt"), content).unwrap();
    for offset in [0, 30] {
        let offset_arg = offset.to_string();
        let args = [
            "search-pattern",
            "EXPLICIT_CAP_",
            "--fixed",
            "--path",
            "matches.txt",
            "--all",
            "--limit",
            "30",
            "--offset",
            &offset_arg,
        ];
        let (code, text, err) = run(&args, &repo, &store);
        assert_eq!(code, 0, "{text}\n{err}");
        let rows = text
            .lines()
            .filter(|line| line.starts_with("matches.txt:"))
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 30, "{text}");
        assert!(
            rows[0].starts_with(&format!("matches.txt:{}", offset + 1)),
            "{text}"
        );
        let mut json_args = args.to_vec();
        json_args.push("--json");
        let (code, json, err) = run(&json_args, &repo, &store);
        assert_eq!(code, 0, "{json}\n{err}");
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["total_exact"], 80, "{json}");
        assert_eq!(value["shown"], 30, "{json}");
        assert_eq!(value["hits"].as_array().unwrap().len(), 30, "{json}");
        assert_eq!(value["hits"][0]["matches"][0]["line"], offset + 1, "{json}");
    }
    let (code, json, err) = run(
        &[
            "search-pattern",
            "EXPLICIT_CAP_",
            "--fixed",
            "--all",
            "--path",
            "matches.txt",
            "--json",
        ],
        &repo,
        &store,
    );
    assert_eq!(code, 0, "{json}\n{err}");
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["shown"], 80, "{json}");
    assert_eq!(value["hits"].as_array().unwrap().len(), 80, "{json}");
    assert!(
        find_graph_db(&store).is_none(),
        "literal cap controls must not start indexing"
    );
    let (code, help, err) = run(&["search-pattern", "--help"], &repo, &store);
    assert_eq!(code, 0, "{help}\n{err}");
    assert!(help.contains("preserves an explicit --limit"), "{help}");
}

#[test]
fn explicit_cap_symbol_all_preserves_budget_and_max_alias() {
    let (repo, store) = make_graph_repo("symbol-explicit-all-cap");
    let content = (0..40)
        .map(|i| format!("pub fn explicit_cap_symbol_{i:03}() {{}}\n"))
        .collect::<String>();
    std::fs::write(repo.join("src/cap.rs"), content).unwrap();
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0, "{out}\n{err}");
    for limit_flag in ["--limit", "--max"] {
        let (code, json, err) = run(
            &[
                "search-symbol",
                "explicit_cap_symbol_",
                "--all",
                limit_flag,
                "3",
                "--offset",
                "2",
                "--json",
            ],
            &repo,
            &store,
        );
        assert_eq!(code, 0, "{json}\n{err}");
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["total_exact"], 40, "{json}");
        assert_eq!(value["shown"], 3, "{json}");
        assert_eq!(value["hits"].as_array().unwrap().len(), 3, "{json}");
    }
    let (code, json, err) = run(
        &["search-symbol", "explicit_cap_symbol_", "--all", "--json"],
        &repo,
        &store,
    );
    assert_eq!(code, 0, "{json}\n{err}");
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["shown"], 40, "{json}");
}

#[test]
fn search_pattern_limited_summary_does_not_expand_omitted_files() {
    let (repo, store) = make_graph_repo("pattern-limited-summary");
    for index in 0..30 {
        std::fs::write(
            repo.join(format!("src/summary_{index:02}.rs")),
            "pub fn limited_summary_marker() {}\n",
        )
        .unwrap();
    }
    // Name-order scanning would put this file first, but the shared result
    // order prefers files with fewer matches. Exercise a real ranking split.
    std::fs::write(repo.join("src/summary_00.rs"),
        "pub fn limited_summary_marker() {}\n// limited_summary_marker\n// limited_summary_marker\n").unwrap();
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0, "{out}\n{err}");
    let (code, out, err) = run(
        &["search-pattern", "limited_summary_marker", "--limit", "3"],
        &repo,
        &store,
    );
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(out.contains("32 matches in 30 files; showing 3"), "{out}");
    let text_locations = out
        .lines()
        .filter(|line| line.starts_with("src/summary_"))
        .map(|line| line.split_whitespace().next().unwrap().to_string())
        .collect::<Vec<_>>();
    let (code, json, err) = run(
        &[
            "search-pattern",
            "limited_summary_marker",
            "--limit",
            "3",
            "--json",
        ],
        &repo,
        &store,
    );
    assert_eq!(code, 0, "{json}\n{err}");
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["total_exact"], 32, "{json}");
    let json_locations = value["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["matches"][0]["location"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        text_locations, json_locations,
        "both formats must rank the same rows"
    );
    assert_eq!(text_locations[0], "src/summary_01.rs:1");
    assert!(
        !out.contains("src/summary_29.rs"),
        "omitted paths must not leak through the summary: {out}"
    );
    assert_eq!(
        out.lines()
            .filter(|line| line.starts_with("src/summary_"))
            .count(),
        3,
        "{out}"
    );
}

#[test]
fn search_symbols_prints_label_and_file_line() {
    let (repo, store) = index_fixture("symbols");

    let (code, out, err) = run(&["search-symbol", "Widget"], &repo, &store);
    assert_eq!(
        code, 0,
        "search-symbol should exit 0; stderr={err}\nstdout={out}"
    );
    assert!(
        out.contains("src/types.rs:") && out.contains("Widget"),
        "search-symbol prints file:line and the name; got: {out:?}"
    );
    assert!(
        // The kind is the declaring keyword in the source, in the language's
        // own words — a Rust struct is a struct, not the index label `Class`.
        out.contains("struct") && !out.contains("Class"),
        "search-symbol prints the source kind; got: {out:?}"
    );
}

#[test]
fn search_symbols_json_reports_exact_counts_and_metadata() {
    let (repo, store) = index_fixture("symbols-json");

    let (code, out, err) = run(
        &["search-symbol", "Widget", "--json", "--diagnostics"],
        &repo,
        &store,
    );
    assert_eq!(
        code, 0,
        "search-symbol --json should exit 0; stderr={err}\nstdout={out}"
    );
    let v: serde_json::Value =
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("invalid json: {e}; stdout={out:?}"));
    assert_eq!(v["command"], "search-symbol");
    assert_eq!(v["status"], "ok");
    assert_eq!(v["fresh"], true);
    assert_eq!(v["provider_complete"], false);
    assert!(
        v["incomplete_provider_count"].as_u64().unwrap_or(0) >= 1,
        "search-symbols JSON must expose provider incompleteness: {v:?}"
    );
    assert!(
        v["incomplete_providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["language"] == "rust"),
        "rust provider incompleteness must be visible: {v:?}"
    );
    let hits = v["hits"].as_array().expect("hits array");
    assert!(!hits.is_empty());
    assert_eq!(v["total_exact"].as_i64().unwrap(), hits.len() as i64);
    assert_eq!(v["shown"].as_i64().unwrap(), hits.len() as i64);
    assert_eq!(v["omitted"], 0);
    assert_eq!(v["truncated"], false);
    assert!(
        hits.iter().any(|h| h["label"] == "Class"
            && h["file_path"] == "src/types.rs"
            && h["qualified_name"]
                .as_str()
                .unwrap_or("")
                .contains("Widget")),
        "search-symbols JSON must expose the matched symbol; got: {v:?}"
    );
}

/// A one-file edit heals on the triggering symbol search, and a read issued
/// while a refresh holds the writer lock waits for that fresh snapshot
/// instead of returning an empty `refreshing` payload.
#[test]
fn search_symbol_heals_single_file_edits_in_band() {
    let (repo, store) = index_fixture("symbols-json-stale");
    std::fs::write(
        repo.join("src/types.rs"),
        "pub struct WidgetRenamed { pub w: u32 }\npub struct Marker;\n",
    )
    .unwrap();

    let (code, out, err) = run(
        &["search-symbol", "WidgetRenamed", "--json", "--diagnostics"],
        &repo,
        &store,
    );
    assert_eq!(
        code, 0,
        "search-symbol must heal one-file drift in-band; stderr={err}\nstdout={out}"
    );
    let v: serde_json::Value =
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("invalid json: {e}; stdout={out:?}"));
    assert_eq!(v["command"], "search-symbol");
    assert_eq!(v["status"], "ok");
    assert_eq!(v["fresh"], true);
    assert!(
        v["hits"]
            .as_array()
            .is_some_and(|hits| hits.iter().any(|hit| {
                hit["qualified_name"]
                    .as_str()
                    .is_some_and(|name| name.contains("WidgetRenamed"))
            })),
        "healed symbol search must contain the edited definition: {v:?}"
    );
}

/// Start an indexer for a one-file edit that pauses at the publication
/// failpoint, holding the writer lock. It publishes as soon as the returned
/// release path exists; HOLD_MS only bounds a test that never releases.
#[cfg(debug_assertions)]
fn spawn_held_publication(repo: &Path, store: &Path, tag: &str) -> (std::process::Child, PathBuf) {
    let ready = repo.parent().unwrap().join(format!("{tag}-ready"));
    let release = repo.parent().unwrap().join(format!("{tag}-release"));
    let child = Command::new(bin())
        .args(["index", "."])
        .current_dir(repo)
        .env("GREPPY_STORE_DIR", store)
        .env("GREPPY_TEST_SKIP_INFERENCE", "1")
        .env("GREPPY_TEST_INDEX_FAILPOINT", "after-temp-before-publish")
        .env("GREPPY_TEST_INDEX_FAILPOINT_READY", &ready)
        .env("GREPPY_TEST_INDEX_FAILPOINT_RELEASE", &release)
        .env("GREPPY_TEST_INDEX_FAILPOINT_HOLD_MS", "60000")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn indexer with held publication");
    for _ in 0..1500 {
        if ready.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        ready.exists(),
        "indexer did not reach the publication failpoint"
    );
    (child, release)
}

/// Keep the actual query alive while publication is held. Its result is
/// checked after releasing the writer, without coupling to progress wording.
#[cfg(debug_assertions)]
fn spawn_read_during_refresh(repo: &Path, store: &Path) -> std::process::Child {
    Command::new(bin())
        .args(["read", "do_it", "--json", "--diagnostics"])
        .current_dir(repo)
        .env("GREPPY_STORE_DIR", store)
        .env("GREPPY_TEST_SKIP_INFERENCE", "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn read")
}

#[cfg(debug_assertions)]
fn edit_helper_to_84(repo: &Path) {
    std::fs::write(
        repo.join("src/helper.rs"),
        "pub fn do_it() -> u32 {\n    let answer = 84;\n    answer\n}\n",
    )
    .unwrap();
}

/// Ordinary queries join a healthy refresh and return the current definition.
/// They do not ask the agent to retry just because a former 2s budget elapsed.
/// The publication hold is a debug-only product hook, so this synchronization
/// test remains in the debug suite rather than pretending to exercise it in a
/// production binary where the hook is deliberately compiled out.
#[cfg(debug_assertions)]
#[test]
fn read_waits_for_a_publishing_refresh_and_serves_fresh_source() {
    let (repo, store) = index_fixture("read-waits-for-edit-refresh");
    edit_helper_to_84(&repo);
    let (child, release) = spawn_held_publication(&repo, &store, "publishing");
    let mut query = spawn_read_during_refresh(&repo, &store);
    std::thread::sleep(std::time::Duration::from_millis(2200));
    let premature = query.try_wait().expect("observe waiting query");
    std::fs::write(&release, b"").unwrap();
    let result = query.wait_with_output().expect("finish waiting query");
    let code = result.status.code().unwrap_or(-1);
    let out = String::from_utf8_lossy(&result.stdout);
    let err = String::from_utf8_lossy(&result.stderr);
    let index_out = child.wait_with_output().expect("wait for indexer");
    assert!(
        premature.is_none(),
        "query ended before publication: {result:?}"
    );
    assert!(index_out.status.success(), "indexer failed: {index_out:?}");
    assert_eq!(
        code, 0,
        "read must observe the published refresh; stderr={err}\nstdout={out}"
    );
    let v: serde_json::Value = serde_json::from_str(&out)
        .unwrap_or_else(|e| panic!("invalid read json: {e}; stdout={out:?}"));
    assert_eq!(v["status"], "ok");
    assert!(
        v["source"]
            .as_str()
            .is_some_and(|source| source.contains("answer = 84")),
        "read must return the post-edit definition: {v:?}"
    );
}

/// Explicitly declining automatic healing still must not expose stale spans.
#[cfg(debug_assertions)]
#[test]
fn read_with_auto_refresh_disabled_refuses_stale_spans_while_writer_is_held() {
    let (repo, store) = index_fixture("read-refuses-held-refresh");
    edit_helper_to_84(&repo);
    let (child, release) = spawn_held_publication(&repo, &store, "held");

    let (code, out, err) = run_with_env(
        &["read", "do_it", "--json", "--diagnostics"],
        &repo,
        &store,
        &[("GREPPY_AUTO_REINDEX", "0")],
    );
    // Release and reap even if the following assertions expose a regression.
    std::fs::write(&release, b"").unwrap();
    let index_out = child.wait_with_output().expect("wait for indexer");
    assert!(index_out.status.success(), "indexer failed: {index_out:?}");
    assert_eq!(
        code, 75,
        "a held publication is a temporary failure, not an answer; stderr={err}\nstdout={out}"
    );
    let v: serde_json::Value = serde_json::from_str(&out)
        .unwrap_or_else(|e| panic!("invalid read json: {e}; stdout={out:?}"));
    assert_eq!(v["status"], "skipped_stale_index");
    assert_eq!(v["fresh"], false);
    assert_eq!(v["freshness"]["state"], "refreshing");
    assert!(
        v["hits"].as_array().is_some_and(|hits| hits.is_empty()),
        "no stale hits: {v:?}"
    );
    assert!(v.get("source").is_none(), "no stale span emitted: {v:?}");
    assert!(
        !out.contains("fn do_it"),
        "no source from the stale graph may leak: {out}"
    );

    let (code, out, err) = run(&["read", "do_it", "--json", "--diagnostics"], &repo, &store);
    assert_eq!(
        code, 0,
        "published refresh must serve; stderr={err}\nstdout={out}"
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["status"], "ok");
    assert!(
        v["source"]
            .as_str()
            .is_some_and(|source| source.contains("answer = 84")),
        "read must return the post-edit definition after publication: {v:?}"
    );
}

/// Existing-vector publication timing depends on the same debug-only hold
/// hook. Keep the complete oracle in debug builds; release coverage must not
/// infer a timing failure from an environment variable the binary ignores.
#[cfg(debug_assertions)]
#[test]
fn structural_query_with_existing_vectors_joins_refresh_and_returns_callers() {
    let (repo, store) = index_fixture("vector-drift-refresh-is-bounded");
    let db = find_graph_db(&store).expect("indexed graph");
    let graph = rusqlite::Connection::open(db).expect("open graph for vector fixture");
    let generation = graph
        .query_row(
            "SELECT graph_generation FROM workspace_state LIMIT 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    let mut vector = Vec::new();
    vector.extend_from_slice(&1.0f32.to_le_bytes());
    vector.extend_from_slice(&0.0f32.to_le_bytes());
    graph
        .execute(
            "INSERT INTO vector_embeddings
             (project, model_id, prompt_version, task, node_id, chunk_idx,
              qualified_name, file_path, start_line, end_line, content_sha256,
              graph_generation, dim, vector_norm, vector, created_at, vector_i8, i8_scale)
             VALUES ('repo', 'test-model', ?1, ?2, NULL, 0, 'repo.do_it',
                     'src/helper.rs', 1, 1, ?3, ?4, 2, 1.0, ?5, 'test', NULL, NULL)",
            rusqlite::params![
                greppy_embed_native::PROMPT_VERSION,
                greppy_search::EMBEDDINGGEMMA_CODE_RETRIEVAL_PROFILE,
                "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
                generation,
                vector,
            ],
        )
        .unwrap();
    drop(graph);

    std::fs::write(
        repo.join("src/helper.rs"),
        "pub fn do_it() -> u32 {\n    let answer = 84;\n    answer\n}\n",
    )
    .unwrap();
    let ready = repo.parent().unwrap().join("background-refresh-ready");
    let ready_value = ready.to_string_lossy().into_owned();
    let started = std::time::Instant::now();
    let (code, out, err) = run_with_env(
        &["who-calls", "do_it", "--json", "--diagnostics"],
        &repo,
        &store,
        &[
            ("GREPPY_TEST_INDEX_FAILPOINT", "after-temp-before-publish"),
            ("GREPPY_TEST_INDEX_FAILPOINT_READY", &ready_value),
            ("GREPPY_TEST_INDEX_FAILPOINT_HOLD_MS", "5000"),
        ],
    );
    let elapsed = started.elapsed();
    assert_eq!(
        code, 0,
        "ordinary navigation must finish after its refresh publishes; stderr={err}\nstdout={out}"
    );
    assert!(
        ready.exists() && elapsed >= std::time::Duration::from_secs(5),
        "query must join the held publication before serving: {elapsed:?}"
    );
    let value: serde_json::Value = serde_json::from_str(&out)
        .unwrap_or_else(|error| panic!("invalid query JSON: {error}; stdout={out:?}"));
    assert_eq!(value["fresh"], true, "{value:?}");
    assert!(
        out.contains("caller") && out.contains("src/lib.rs"),
        "actual caller evidence must be returned: {value:?}"
    );
}

#[test]
fn search_graph_json_reports_exact_counts_and_metadata() {
    let (repo, store) = index_fixture("search-graph-json");

    let (code, out, err) = run(
        &[
            "search-graph",
            "--name",
            "Widget",
            "--json",
            "--diagnostics",
        ],
        &repo,
        &store,
    );
    assert_eq!(
        code, 0,
        "search-graph --json should exit 0; stderr={err}\nstdout={out}"
    );
    let v: serde_json::Value = serde_json::from_str(&out)
        .unwrap_or_else(|e| panic!("invalid search-graph json: {e}; stdout={out:?}"));
    assert_eq!(v["command"], "search-graph");
    assert_eq!(v["project"], "repo");
    assert_eq!(v["filters"]["name"], "Widget");
    assert_eq!(v["fresh"], true);
    assert_eq!(v["provider_complete"], false);
    assert_eq!(v["scope"], "node_search");
    assert_eq!(v["limit"], 50);
    assert_eq!(v["total_exact"], 1);
    assert_eq!(v["shown"], 1);
    assert_eq!(v["omitted"], 0);
    assert_eq!(v["truncated"], false);
    let hits = v["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["name"], "Widget");
    assert_eq!(hits[0]["file_path"], "src/types.rs");
    assert_eq!(hits[0]["label"], "Class");
}

#[test]
fn provider_policy_require_complete_blocks_graph_commands_json_and_brief_text() {
    let (repo, store) = index_fixture("provider-policy-graph");
    let env = [("GREPPY_PROVIDER_POLICY", "require_complete")];

    let cases: Vec<(Vec<&str>, &str, &str)> = vec![
        (
            vec![
                "search-graph",
                "--name",
                "Widget",
                "--json",
                "--diagnostics",
            ],
            "search-graph",
            "hits",
        ),
        (
            vec!["trace", "--symbol", "caller", "--json", "--diagnostics"],
            "trace",
            "steps",
        ),
        (
            vec!["graph-locate", "src/lib.rs:6", "--json", "--diagnostics"],
            "graph-locate",
            "hits",
        ),
        (vec!["fan-in", "--json", "--diagnostics"], "fan-in", "hits"),
    ];

    for (args, command, empty_field) in cases {
        let (code, out, err) = run_with_env(&args, &repo, &store, &env);
        assert_eq!(
            code, 1,
            "strict provider policy should block {command}; stderr={err}\nstdout={out}"
        );
        assert!(
            err.is_empty(),
            "strict graph JSON should not require stderr parsing for {command}; stderr={err:?}"
        );
        let v: serde_json::Value = serde_json::from_str(&out)
            .unwrap_or_else(|e| panic!("invalid {command} json: {e}; stdout={out:?}"));
        assert_eq!(v["command"], command);
        assert_eq!(v["status"], "skipped_incomplete_provider");
        assert_eq!(v["provider_complete"], false);
        assert!(
            v["incomplete_provider_count"].as_u64().unwrap_or(0) >= 1,
            "strict graph JSON must expose incomplete providers for {command}: {v:?}"
        );
        assert_eq!(v["total_exact"], 0);
        assert_eq!(v["shown"], 0);
        assert_eq!(v[empty_field].as_array().unwrap().len(), 0);
    }

    let (code, out, err) = run_with_env(&["brief", "do_it"], &repo, &store, &env);
    assert_eq!(
        code, 1,
        "strict provider policy should block brief text; stderr={err}\nstdout={out}"
    );
    assert!(
        err.is_empty(),
        "strict brief text skip should stay on stdout; stderr={err:?}"
    );
    assert!(
        out.contains("brief: skipped indexed provider-dependent output"),
        "brief strict skip must be explicit; got: {out:?}"
    );
}

#[test]
fn who_calls_provider_completeness_tracks_its_relation_union_and_file_failures() {
    let (repo, store) = index_fixture("who-calls-provider-relations");

    // Broad partial status is legitimate metadata, but unrelated omitted
    // capabilities must not hedge or block a CALLS+USAGE answer.
    set_rust_provider_completeness(
        &store,
        &["definitions", "calls", "usages"],
        &["semantic", "gitdiff"],
        0,
    );
    let (code, out, err) = run_with_env(
        &["who-calls", "do_it", "--json", "--all"],
        &repo,
        &store,
        &[("GREPPY_PROVIDER_POLICY", "require_complete")],
    );
    assert_eq!(
        code, 0,
        "relation-complete provider must pass strict policy: stderr={err}\nstdout={out}"
    );
    let value: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(value["status"], "ok", "{value:#}");
    assert!(
        value.get("warning").is_none(),
        "unrelated partial capabilities must not warn: {value:#}"
    );

    // who-calls reads the union of incoming CALLS and USAGE. Missing either
    // relation makes the answer partial even when the observed caller came
    // from the supported half of that union.
    set_rust_provider_completeness(
        &store,
        &["definitions", "calls"],
        &["usages", "semantic"],
        0,
    );
    let (code, out, err) = run(&["who-calls", "do_it", "--json", "--all"], &repo, &store);
    assert_eq!(
        code, 0,
        "metadata policy still serves partial evidence: stderr={err}\nstdout={out}"
    );
    let value: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        value["warning"], "1 incomplete provider; answer may be partial",
        "{value:#}"
    );
    let (strict_code, strict_out, strict_err) = run_with_env(
        &["who-calls", "do_it", "--json", "--all"],
        &repo,
        &store,
        &[("GREPPY_PROVIDER_POLICY", "require_complete")],
    );
    assert_eq!(strict_code, 1, "missing requested relation must block strict policy: stderr={strict_err}\nstdout={strict_out}");
    let strict: serde_json::Value = serde_json::from_str(&strict_out).unwrap();
    assert_eq!(
        strict["status"], "skipped_incomplete_provider",
        "{strict:#}"
    );

    // The related graph commands have narrower, source-traced relation sets:
    // callees and path(CALLS) read only calls, as does outgoing impact by
    // default. They remain complete while incoming default impact's all-
    // reference union correctly requires usages/type_refs/imports too.
    for args in [
        vec!["callees", "caller", "--json", "--all"],
        vec!["path", "--from", "caller", "--to", "do_it", "--json"],
        vec!["impact", "caller", "--direction", "outgoing", "--json"],
    ] {
        let (code, out, err) = run_with_env(
            &args,
            &repo,
            &store,
            &[("GREPPY_PROVIDER_POLICY", "require_complete")],
        );
        assert_eq!(
            code, 0,
            "CALLS-only command {args:?} must pass strict policy: stderr={err}\nstdout={out}"
        );
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(
            value.get("warning").is_none(),
            "compact warning must use the same CALLS-only relation set as the strict gate for {args:?}: {value:#}"
        );
    }
    let (incoming_warn_code, incoming_warn_out, incoming_warn_err) =
        run(&["impact", "do_it", "--json"], &repo, &store);
    assert_eq!(
        incoming_warn_code, 0,
        "metadata policy must serve partial incoming impact: stderr={incoming_warn_err}\nstdout={incoming_warn_out}"
    );
    let incoming_warn: serde_json::Value = serde_json::from_str(&incoming_warn_out).unwrap();
    assert_eq!(
        incoming_warn["warning"], "1 incomplete provider; answer may be partial",
        "compact warning must use the same incoming reference union as the strict gate: {incoming_warn:#}"
    );
    let (incoming_code, incoming_out, incoming_err) = run_with_env(
        &["impact", "do_it", "--json"],
        &repo,
        &store,
        &[("GREPPY_PROVIDER_POLICY", "require_complete")],
    );
    assert_eq!(
        incoming_code, 1,
        "incoming all-reference impact must require its full union: stderr={incoming_err}\nstdout={incoming_out}"
    );

    // A failed source file can hide edges even when the manifest advertises
    // every requested relation, so it remains incomplete for every query.
    set_rust_provider_completeness(
        &store,
        &["definitions", "calls", "usages"],
        &["semantic"],
        1,
    );
    let (code, out, err) = run(&["who-calls", "do_it", "--json", "--all"], &repo, &store);
    assert_eq!(
        code, 0,
        "metadata policy serves evidence despite failed files: stderr={err}\nstdout={out}"
    );
    let value: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        value["warning"], "1 incomplete provider; answer may be partial",
        "{value:#}"
    );
}

#[test]
fn graph_locate_maps_grep_line_to_enclosing_symbol() {
    let (repo, store) = index_fixture("graph-locate");

    let (code, out, err) = run(&["graph-locate", "src/lib.rs:6"], &repo, &store);
    assert_eq!(
        code, 0,
        "graph-locate should exit 0; stderr={err}\nstdout={out}"
    );
    assert!(
        out.contains("caller") && out.contains("src/lib.rs:"),
        "graph-locate src/lib.rs:6 must locate the enclosing caller function; got: {out:?}"
    );
    assert!(
        out.contains("match=enclosing"),
        "enclosing-body match must be explicit in text output; got: {out:?}"
    );
    assert!(
        out.contains("Function"),
        "graph-locate text output must include the node label; got: {out:?}"
    );
}

#[test]
fn graph_locate_json_reports_metadata_and_no_match() {
    let (repo, store) = index_fixture("graph-locate-json");

    let (code, out, err) = run(
        &[
            "graph-locate",
            "--file",
            "./src/lib.rs",
            "--line",
            "9",
            "--json",
            "--diagnostics",
        ],
        &repo,
        &store,
    );
    assert_eq!(
        code, 0,
        "graph-locate --json should exit 0; stderr={err}\nstdout={out}"
    );
    let v: serde_json::Value = serde_json::from_str(&out)
        .unwrap_or_else(|e| panic!("invalid graph-locate json: {e}; stdout={out:?}"));
    assert_eq!(v["command"], "graph-locate");
    assert_eq!(v["project"], "repo");
    assert_eq!(v["file_path"], "src/lib.rs");
    assert_eq!(v["line"], 9);
    assert_eq!(v["location_found"], true);
    assert_eq!(v["match_kind"], "enclosing");
    assert_eq!(v["fresh"], true);
    assert_eq!(v["provider_complete"], false);
    assert_eq!(v["scope"], "file_line_innermost_symbol");
    assert_eq!(v["total_exact"], 1);
    assert_eq!(v["shown"], 1);
    assert_eq!(v["omitted"], 0);
    assert_eq!(v["truncated"], false);
    let hits = v["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 1);
    assert!(hits[0]["qualified_name"]
        .as_str()
        .unwrap_or("")
        .contains("render"));

    let (code, out, err) = run(
        &["graph-locate", "src/lib.rs:4", "--json", "--diagnostics"],
        &repo,
        &store,
    );
    assert_eq!(
        code, 1,
        "graph-locate no-match should exit 1; stderr={err}\nstdout={out}"
    );
    let v: serde_json::Value = serde_json::from_str(&out)
        .unwrap_or_else(|e| panic!("invalid graph-locate no-match json: {e}; stdout={out:?}"));
    assert_eq!(v["location_found"], false);
    assert!(v["match_kind"].is_null());
    assert_eq!(v["total_exact"], 0);
    assert!(v["hits"].as_array().unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// Unknown symbol — the navigation commands exit 1 with a clear message,
// they do not panic or report a bogus result.
// ---------------------------------------------------------------------------

#[test]
fn navigation_commands_report_missing_symbol() {
    let (repo, store) = index_fixture("missing");

    for cmd in [
        vec!["who-calls", "does_not_exist_xyz"],
        vec!["who-calls", "does_not_exist_xyz"],
        vec!["trace", "--symbol", "does_not_exist_xyz"],
    ] {
        let (code, out, _err) = run(&cmd, &repo, &store);
        assert_eq!(
            code, 1,
            "missing symbol must exit 1 for {cmd:?}; got out={out:?}"
        );
        assert!(
            out.contains("symbol not found") || out.contains("no symbol `"),
            "missing symbol must report not-found for {cmd:?}; got: {out:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// F1 — who-calls caps its output (token-bomb guard) and `--all` lifts it.
// ---------------------------------------------------------------------------

/// Build a repo where `hub()` is called from 60 distinct functions across
/// many files, so `who-calls hub` resolves far more than the NAV_LIMIT (40)
/// callers.
fn make_hot_symbol_repo(tag: &str) -> (PathBuf, PathBuf) {
    let root = fresh_dir(tag);
    let repo = root.join("repo");
    let src = repo.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();

    // hub.rs defines the hot target.
    std::fs::write(src.join("hub.rs"), "pub fn hub() -> u32 { 7 }\n").unwrap();

    // 60 caller functions, 10 per module file, each calling hub().
    let mut lib = String::from("mod hub;\n");
    for f in 0..6 {
        lib.push_str(&format!("mod callers{f};\n"));
        let mut m = String::new();
        for i in 0..10 {
            m.push_str(&format!(
                "pub fn caller_{f}_{i}() {{ let _ = crate::hub::hub(); }}\n"
            ));
        }
        std::fs::write(src.join(format!("callers{f}.rs")), m).unwrap();
    }
    std::fs::write(src.join("lib.rs"), lib).unwrap();

    let store = root.join("store");
    (repo, store)
}

#[test]
fn who_calls_caps_output_and_all_lifts_it() {
    let (repo, store) = make_hot_symbol_repo("hot");
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0, "index must succeed; stderr={err}\nstdout={out}");

    // Past 25 rows the shape leads and five rows follow as an example: on a
    // long result the distribution over files is the answer, not the roll call.
    let (code, out, err) = run(&["who-calls", "hub"], &repo, &store);
    assert_eq!(code, 0, "who-calls should exit 0; stderr={err}");
    let caller_lines = out
        .lines()
        .filter(|l| l.contains("caller_") && !l.starts_with(' '))
        .count();
    assert_eq!(
        caller_lines, 5,
        "a long result shows five rows below the shape line; got {caller_lines}\n{out}"
    );
    let shape = out.lines().next().unwrap_or_default();
    assert!(
        shape.starts_with("60 callers: ") && shape.contains(".rs "),
        "the first line states how many and across which files; got: {shape:?}"
    );
    assert!(
        !out.contains("shown of") && !out.contains("--all"),
        "the count says something is missing; the output never argues for a flag: {out}"
    );

    // `--all` lifts the cap: all 60 callers, no footer.
    let (code, out, err) = run(&["who-calls", "hub", "--all"], &repo, &store);
    assert_eq!(code, 0, "who-calls --all should exit 0; stderr={err}");
    let caller_lines = out
        .lines()
        .filter(|l| l.contains("caller_") && !l.starts_with(' '))
        .count();
    assert_eq!(
        caller_lines, 60,
        "--all must print every caller; got {caller_lines}\n{out}"
    );
    assert!(
        !out.contains("shown of"),
        "--all must not print a truncation footer; got: {out}"
    );
    assert!(
        !out.contains("Expand:"),
        "--all already emits the full result set and must not advertise expand; got: {out}"
    );
}

#[test]
fn fan_in_and_fan_out_rank_call_graph_degrees() {
    let (repo, store) = make_hot_symbol_repo("fan-degree");
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0, "index must succeed; stderr={err}\nstdout={out}");

    let (code, out, err) = run(&["fan-in", "--limit", "3"], &repo, &store);
    assert_eq!(code, 0, "fan-in should exit 0; stderr={err}");
    let first = out.lines().next().unwrap_or("");
    assert!(
        first.starts_with("60 ") && first.contains("hub"),
        "fan-in must rank hub first with 60 incoming CALLS; got: {out:?}"
    );

    let (code, out, err) = run(&["fan-out", "--limit", "3"], &repo, &store);
    assert_eq!(code, 0, "fan-out should exit 0; stderr={err}");
    let caller_rows = out.lines().filter(|l| l.contains("caller_")).count();
    assert_eq!(
        caller_rows, 3,
        "fan-out --limit 3 must print three caller rows; got: {out:?}"
    );
    assert!(
        out.lines().take(3).all(|l| l.starts_with("1 ")),
        "each hot caller has outgoing degree 1; got: {out:?}"
    );
    assert!(
        out.contains("3 shown of 60 total"),
        "fan-out must carry exact truncation footer; got: {out:?}"
    );
}

#[test]
fn fan_degree_json_reports_exact_counts_and_metadata() {
    let (repo, store) = make_hot_symbol_repo("fan-degree-json");
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0, "index must succeed; stderr={err}\nstdout={out}");

    let (code, out, err) = run(
        &["fan-in", "--limit", "3", "--json", "--diagnostics"],
        &repo,
        &store,
    );
    assert_eq!(code, 0, "fan-in --json should exit 0; stderr={err}");
    let v: serde_json::Value = serde_json::from_str(&out)
        .unwrap_or_else(|e| panic!("invalid fan-in json: {e}; stdout={out:?}"));
    assert_eq!(v["command"], "fan-in");
    assert_eq!(v["project"], "repo");
    assert_eq!(v["scope"], "degree_rank");
    assert_eq!(v["direction"], "incoming");
    assert_eq!(v["edge_type"], "CALLS");
    assert_eq!(v["total_exact"], 1);
    assert_eq!(v["shown"], 1);
    assert_eq!(v["omitted"], 0);
    assert_eq!(v["truncated"], false);
    let hits = v["hits"].as_array().expect("fan-in hits");
    assert_eq!(hits[0]["degree"], 60);
    assert!(hits[0]["qualified_name"]
        .as_str()
        .unwrap_or("")
        .contains("hub"));

    let (code, out, err) = run(
        &["fan-out", "--limit", "3", "--json", "--diagnostics"],
        &repo,
        &store,
    );
    assert_eq!(code, 0, "fan-out --json should exit 0; stderr={err}");
    let v: serde_json::Value = serde_json::from_str(&out)
        .unwrap_or_else(|e| panic!("invalid fan-out json: {e}; stdout={out:?}"));
    assert_eq!(v["command"], "fan-out");
    assert_eq!(v["scope"], "degree_rank");
    assert_eq!(v["direction"], "outgoing");
    assert_eq!(v["edge_type"], "CALLS");
    assert_eq!(v["requested_limit"], 3);
    assert_eq!(v["limit"], 3);
    assert_eq!(v["total_exact"], 60);
    assert_eq!(v["shown"], 3);
    assert_eq!(v["omitted"], 57);
    assert_eq!(v["truncated"], true);
    let hits = v["hits"].as_array().expect("fan-out hits");
    assert_eq!(hits.len(), 3);
    assert!(hits.iter().all(|hit| hit["degree"] == 1));
}

// ---------------------------------------------------------------------------
// impact — the transitive blast radius in ONE call.
// ---------------------------------------------------------------------------

#[test]
fn impact_incoming_reports_transitive_callers_in_one_call() {
    // hub() is called by 60 functions (all hop 1). `impact hub` must report
    // them as the transitive caller set, capped at NAV_LIMIT (40) + footer —
    // the single-command answer to "what breaks if I change hub?".
    let (repo, store) = make_hot_symbol_repo("impact");
    let (code, _out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0, "index must succeed; stderr={err}");

    let (code, out, err) = run(&["impact", "hub"], &repo, &store);
    assert_eq!(code, 0, "impact should exit 0; stderr={err}");
    // The answer is a tree: one row per reached caller, indentation is the
    // route. No `hop N` prefixes, no expand offer — and, like every other
    // command, one screen plus a TRUE count of what is missing; `--all` is
    // the flag that delivers the rest.
    let rows = out.lines().filter(|l| l.contains("caller_")).count();
    assert_eq!(
        rows, 40,
        "impact shows one screen of the 60 callers; got {rows}\n{out}"
    );
    assert!(
        out.contains("… 20 more reached — greppy impact hub --all"),
        "the tail is one true count with the exact command; got: {out}"
    );
    assert!(
        !out.contains("hop ") && !out.contains("shown of") && !out.contains("Expand:"),
        "the flat hop list is gone; got: {out}"
    );

    let (code, out, err) = run(&["impact", "hub", "--all"], &repo, &store);
    assert_eq!(code, 0, "impact --all should exit 0; stderr={err}");
    let rows = out.lines().filter(|l| l.contains("caller_")).count();
    assert_eq!(rows, 60, "--all reaches all 60 callers; got {rows}\n{out}");
    assert!(
        !out.contains("more reached"),
        "--all leaves nothing to count; got: {out}"
    );
}

#[test]
fn impact_json_reports_exact_scope_counts_and_metadata() {
    let (repo, store) = make_hot_symbol_repo("impact-json");
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0, "index must succeed; stderr={err}\nstdout={out}");

    let (code, out, err) = run(&["impact", "hub", "--json", "--diagnostics"], &repo, &store);
    assert_eq!(
        code, 0,
        "impact --json should exit 0; stderr={err}\nstdout={out}"
    );
    let v: serde_json::Value = serde_json::from_str(&out)
        .unwrap_or_else(|e| panic!("invalid impact json: {e}; stdout={out:?}"));
    assert_eq!(v["command"], "impact");
    assert_eq!(v["symbol"], "hub");
    assert_eq!(v["project"], "repo");
    assert_eq!(v["symbol_found"], true);
    assert_eq!(v["fresh"], true);
    assert_eq!(v["provider_complete"], true);
    assert_eq!(v["incomplete_provider_count"], 0);
    assert_eq!(v["incomplete_providers"], serde_json::json!([]));
    assert_eq!(v["scope"], "transitive");
    assert_eq!(v["direction"], "incoming");
    assert_eq!(v["edge_type"], "all_references");
    assert_eq!(
        v["edge_types"],
        serde_json::json!(["CALLS", "USAGE", "USES", "TYPE_REF", "IMPORTS"])
    );
    assert_eq!(v["max_hops"], 6);
    assert_eq!(v["total_exact"], 60);
    assert_eq!(v["shown"], 40);
    assert_eq!(v["omitted"], 20);
    assert_eq!(v["truncated"], true);
    let hits = v["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 40);
    assert!(
        hits.iter().all(|hit| hit["hops"] == 1),
        "all hot callers are direct hop-1 callers: {v:?}"
    );
    assert!(
        hits.iter().all(|hit| hit["qualified_name"]
            .as_str()
            .unwrap_or("")
            .contains("caller_")),
        "impact hits should be caller functions: {v:?}"
    );
}

#[test]
fn impact_json_explicit_calls_edge_is_not_remapped_to_all_references() {
    let (repo, store) = make_hot_symbol_repo("impact-json-explicit-calls");
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0, "index must succeed; stderr={err}\nstdout={out}");

    let (code, out, err) = run(
        &[
            "impact",
            "hub",
            "--edge",
            "CALLS",
            "--json",
            "--diagnostics",
        ],
        &repo,
        &store,
    );
    assert_eq!(
        code, 0,
        "impact --edge CALLS --json should exit 0; stderr={err}\nstdout={out}"
    );
    let v: serde_json::Value = serde_json::from_str(&out)
        .unwrap_or_else(|e| panic!("invalid impact json: {e}; stdout={out:?}"));
    assert_eq!(v["edge_type"], "CALLS");
    assert_eq!(v["edge_types"], serde_json::json!(["CALLS"]));
}

fn make_real_git_diff_impact_repo(tag: &str) -> (PathBuf, PathBuf) {
    let root = fresh_dir(tag);
    let repo = root.join("repo");
    let src = repo.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("lib.rs"), "mod hub;\nmod callers;\n").unwrap();
    std::fs::write(src.join("hub.rs"), "pub fn hub() -> u32 { 7 }\n").unwrap();
    std::fs::write(
        src.join("callers.rs"),
        r#"
pub fn caller_a() -> u32 { crate::hub::hub() }
pub fn caller_b() -> u32 { crate::hub::hub() }
pub fn caller_c() -> u32 { crate::hub::hub() }
"#,
    )
    .unwrap();

    git(&repo, &["init"]);
    git(&repo, &["config", "user.email", "greppy@example.invalid"]);
    git(&repo, &["config", "user.name", "greppy test"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "baseline"]);
    git(&repo, &["branch", "basepoint"]);

    std::fs::write(src.join("hub.rs"), "pub fn hub() -> u32 { 8 }\n").unwrap();
    git(&repo, &["add", "src/hub.rs"]);
    git(&repo, &["commit", "-m", "change hub"]);

    let store = root.join("store");
    (repo, store)
}

#[test]
fn impact_refuses_the_retired_diff_flags() {
    // --since/--base died with the ORIENT dissolution; the prompt's impact
    // signature is `impact S [--depth N] [--direction outgoing]`. The retired
    // flags are a usage error, not a silent alias.
    let (repo, store) = make_real_git_diff_impact_repo("impact-retired-flags");
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0, "index must succeed; stderr={err}\nstdout={out}");

    for flag in [
        &["impact", "--since", "HEAD~1"][..],
        &["impact", "--base", "main"][..],
    ] {
        let (code, out, err) = run(flag, &repo, &store);
        assert_eq!(
            code, 64,
            "retired flag must be a usage error; stdout={out} stderr={err}"
        );
        // The refusal must name the flag it rejected and the command it does
        // not fit, and show the signature that does exist. "unexpected
        // argument" was clap's phrasing; it named the flag but not the command
        // and offered no signature, so a caller learned less from a longer
        // message.
        let refused = flag[1];
        let shown = format!("{out}{err}");
        assert!(
            shown.contains(refused) && shown.contains("impact"),
            "the refusal names the rejected flag and the command; stdout={out} stderr={err}"
        );
        assert!(
            shown.contains("usage: greppy impact SYMBOL"),
            "the refusal shows the signature that does exist; stdout={out} stderr={err}"
        );
    }
}

#[test]
fn brief_sketches_the_body_instead_of_bundling_three_commands() {
    // caller() is defined in lib.rs and calls do_it() in helper.rs.
    // `brief caller` prints the sentence-less head verbatim and a sketch
    // naming the one call — not the old CALLERS/REFERENCES/CALLS bundle.
    let (repo, store) = index_fixture("brief");
    let (code, out, err) = run(&["brief", "caller"], &repo, &store);
    assert_eq!(code, 0, "brief should exit 0; stderr={err}\nstdout={out}");
    assert!(
        out.contains("src/lib.rs:5\nfn caller() {"),
        "brief must print the head address and the verbatim signature; got: {out}"
    );
    assert!(
        out.contains("do_it") && out.contains('}'),
        "brief's sketch must name the callee and close the block; got: {out}"
    );
    assert!(
        !out.contains("-- CALLERS")
            && !out.contains("-- REFERENCES")
            && !out.contains("-- CALLS")
            && !out.contains("== "),
        "brief must not bundle who-calls/callees behind ASCII bars; got: {out}"
    );

    // do_it calls nothing: the sketch is empty and the aggregated callers
    // line carries the one caller.
    let (code, out, err) = run(&["brief", "do_it"], &repo, &store);
    assert_eq!(code, 0, "brief should exit 0; stderr={err}\nstdout={out}");
    assert!(
        out.contains("pub fn do_it() -> u32 {"),
        "brief must show the verbatim head; got: {out}"
    );
    assert!(
        out.contains("called by caller"),
        "brief must aggregate callers into one line; got: {out}"
    );
    assert!(
        !out.contains("-- CALLERS") && !out.contains("-- CALLS"),
        "brief must not print section bars; got: {out}"
    );
}

#[test]
fn brief_sketches_match_branches_as_the_parser_sees_them() {
    let root = fresh_dir("brief-match");
    let repo = root.join("repo");
    let src = repo.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(
        src.join("lib.rs"),
        r#"fn classify(x: u32) -> u32 {
    match x {
        0 => zero(),
        _ => one(),
    }
}
fn only(spans: Vec<u32>) -> u32 {
    match spans.as_slice() {
        [] => zero(),
        [x] => one(),
        many => zero(),
    }
}
fn zero() -> u32 { 0 }
fn one() -> u32 { 1 }
"#,
    )
    .unwrap();
    let store = root.join("store");
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0, "index must succeed; stderr={err}\nstdout={out}");

    let (code, out, err) = run(&["brief", "classify"], &repo, &store);
    assert_eq!(code, 0, "brief classify should exit 0; stderr={err}");
    assert!(
        out.contains("match x"),
        "brief must sketch the match branch; got: {out}"
    );
    assert!(
        out.contains("0 — zero") && out.contains("else — one"),
        "brief must fold each arm's call into the arm's line; got: {out}"
    );

    let (code, out, err) = run(&["brief", "only"], &repo, &store);
    assert_eq!(code, 0, "brief only should exit 0; stderr={err}");
    assert!(
        out.contains("match spans.as_slice()"),
        "brief must sketch the slice match with its scrutinee; got: {out}"
    );
    assert!(
        out.contains("[] — zero") && out.contains("[x] — one") && out.contains("many — zero"),
        "slice and binding patterns keep their real shape; got: {out}"
    );
}

#[test]
fn brief_prints_a_struct_as_its_whole_definition_without_a_sketch() {
    let (repo, store) = index_fixture("brief-struct");
    let (code, out, err) = run(&["brief", "Widget"], &repo, &store);
    assert_eq!(code, 0, "brief Widget should exit 0; stderr={err}");
    assert!(
        out.contains("src/types.rs:1\npub struct Widget { pub w: u32 }"),
        "a struct's fields are its interface: whole definition, no sketch; got: {out}"
    );
}

#[test]
fn brief_refuses_an_ambiguous_name_with_addresses_not_bodies() {
    let root = fresh_dir("brief-ambiguous");
    let repo = root.join("repo");
    let src = repo.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(src.join("lib.rs"), "mod a;\nmod b;\n").unwrap();
    std::fs::write(src.join("a.rs"), "pub fn dup() -> u32 { 1 }\n").unwrap();
    std::fs::write(src.join("b.rs"), "pub fn dup() -> u32 { 2 }\n").unwrap();
    let store = root.join("store");
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0, "index must succeed; stderr={err}\nstdout={out}");

    let (code, out, err) = run(&["brief", "dup"], &repo, &store);
    assert_eq!(code, 1, "brief dup must refuse; stderr={err}\nstdout={out}");
    assert!(
        out.contains("`dup` is 2 definitions")
            && out.contains("src/a.rs:1")
            && out.contains("src/b.rs:1"),
        "brief must refuse with one address per definition; got: {out}"
    );
    assert!(
        !out.contains("pub fn dup"),
        "brief must not print the bodies of every definition; got: {out}"
    );
}

#[test]
fn brief_reports_a_missing_symbol() {
    let (repo, store) = index_fixture("brief-missing");
    let (code, out, err) = run(&["brief", "no_such_symbol"], &repo, &store);
    assert_eq!(
        code, 1,
        "brief must exit 1 for an unknown name; stderr={err}"
    );
    assert!(
        out.contains("no symbol `no_such_symbol`"),
        "brief must say the name does not resolve; got: {out}"
    );
}

#[test]
fn brief_accepts_multiple_symbols_in_order_for_text_and_json() {
    // 0.3.2 aligns the binary with the agent contract: related symbols can
    // be briefed in one high-yield call without losing per-symbol structure.
    let (repo, store) = index_fixture("brief-two-symbols");
    let (code, out, err) = run(&["brief", "caller", "do_it"], &repo, &store);
    assert_eq!(code, 0, "multi brief must succeed; stderr={err}");
    assert!(
        out.contains("== caller ==") && out.contains("== do_it =="),
        "text output must retain ordered per-symbol boundaries; got: {out}"
    );
    assert!(
        out.find("== caller ==") < out.find("== do_it =="),
        "request order must be stable; got: {out}"
    );

    let (code, out, err) = run(&["brief", "caller", "do_it", "--json"], &repo, &store);
    assert_eq!(code, 0, "JSON multi brief must succeed; stderr={err}");
    let value: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(value["schema_version"], "greppy.brief.batch.v1");
    assert_eq!(value["total_exact"], 2);
    assert_eq!(value["results"][0]["query"], "caller");
    assert_eq!(value["results"][1]["query"], "do_it");
    assert!(value["results"][0]["definitions"].is_array());

    let (code, piped, err) =
        run_with_stdin(&["brief", "-", "--json"], "caller\ndo_it\n", &repo, &store);
    assert_eq!(code, 0, "piped multi brief must succeed; stderr={err}");
    let piped: serde_json::Value = serde_json::from_str(&piped).unwrap();
    assert_eq!(piped["symbols"], serde_json::json!(["caller", "do_it"]));
    assert_eq!(piped["results"][0]["query"], "caller");
    assert_eq!(piped["results"][1]["query"], "do_it");

    let (code, out, err) = run(&["brief", "caller", "definitely_missing"], &repo, &store);
    assert_eq!(code, 64, "mixed hit/miss must refuse the whole batch");
    assert!(
        out.is_empty(),
        "a refused batch must print no partial answer"
    );
    assert!(
        err.contains("definitely_missing"),
        "the refusal must name the missing target; stderr={err}"
    );
}

#[test]
fn brief_refuses_a_name_that_has_nothing_to_sketch() {
    let root = fresh_dir("brief-const");
    let repo = root.join("repo");
    let src = repo.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(
        src.join("lib.rs"),
        "pub const LIMIT: u32 = 10;\npub fn within(x: u32) -> bool { x < LIMIT }\n",
    )
    .unwrap();
    let store = root.join("store");
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0, "index must succeed; stderr={err}\nstdout={out}");

    let (code, out, err) = run(&["brief", "LIMIT"], &repo, &store);
    assert_eq!(
        code, 1,
        "brief LIMIT must refuse; stderr={err}\nstdout={out}"
    );
    assert!(
        out.contains("`LIMIT` is a ") && out.contains("not a function"),
        "brief must print the kind line for a name with no body; got: {out}"
    );
}

#[test]
fn brief_offers_the_call_tree_below_as_an_expand_pack() {
    let root = fresh_dir("brief-expand");
    let repo = root.join("repo");
    let src = repo.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(
        src.join("lib.rs"),
        "fn hub() { a(); b(); }\nfn a() {}\nfn b() {}\n",
    )
    .unwrap();
    let store = root.join("store");
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0, "index must succeed; stderr={err}\nstdout={out}");

    let (code, out, err) = run(&["brief", "hub"], &repo, &store);
    assert_eq!(code, 0, "brief hub should exit 0; stderr={err}");
    let offer = out
        .lines()
        .find(|line| line.starts_with("expand "))
        .unwrap_or_else(|| panic!("brief must offer the call tree pack; got: {out}"));
    assert!(
        offer.ends_with("the call tree below hub sketched, 2 functions"),
        "the offer must state the function count; got: {offer}"
    );
    let id = offer
        .split_whitespace()
        .nth(1)
        .expect("the offer carries an expand id");
    let (code, out, err) = run(&["expand", id], &repo, &store);
    assert_eq!(code, 0, "expand should exit 0; stderr={err}");
    assert!(
        out.contains("fn a() {}") && out.contains("fn b() {}"),
        "the pack must sketch every function below hub; got: {out}"
    );

    // The sketches are of the source as it is when they are asked for.
    std::fs::write(
        src.join("lib.rs"),
        "fn hub() { a(); b(); }\nfn a() -> u8 { 1 }\nfn b() {}\n",
    )
    .unwrap();
    let (code, out, err) = run(&["expand", id], &repo, &store);
    assert_eq!(code, 0, "expand after an edit; stderr={err}");
    assert!(out.contains("fn a() -> u8") && out.contains("fn b() {}"));
    let (code, out, _) = run(&["expand", id, "--json"], &repo, &store);
    assert_eq!(code, 0);
    let json: serde_json::Value = serde_json::from_str(&out).unwrap();
    let text = json["payload_text"].as_str().unwrap();
    assert!(text.contains("fn a() -> u8") && json["payload_json"].is_null());
}

#[test]
fn brief_lists_recursive_function_as_its_own_caller() {
    let root = fresh_dir("brief-recursive");
    let repo = root.join("repo");
    let src = repo.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(
        src.join("lib.rs"),
        r#"
fn recurse(n: u32) -> u32 {
    if n == 0 {
        0
    } else {
        recurse(n - 1)
    }
}
"#,
    )
    .unwrap();
    let store = root.join("store");
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0, "index must succeed; stderr={err}\nstdout={out}");

    let (code, out, err) = run(&["brief", "recurse"], &repo, &store);
    assert_eq!(code, 0, "brief recurse should exit 0; stderr={err}");
    assert!(
        out.contains("called by recurse"),
        "brief must report a recursive self-call as a caller, got: {out}"
    );
    assert!(
        out.lines().any(|line| {
            let mut fields = line.split_whitespace();
            fields
                .next()
                .is_some_and(|field| field.parse::<u32>().is_ok())
                && fields.next() == Some("recurse")
        }),
        "brief's sketch must name the recursive call, got: {out}"
    );
}

#[test]
fn class_navigation_is_first_class_for_callees_brief_imports_and_search_symbols() {
    let (repo, store) = index_python_class_fixture("python-class-nav");

    let (code, out, err) = run(&["callees", "RunnerFilter"], &repo, &store);
    assert_eq!(code, 0, "callees RunnerFilter should exit 0; stderr={err}");
    assert!(
        out.contains("setup_filter") && out.contains("should_run_check"),
        "class callees must aggregate calls from owned methods/constructor; got: {out}"
    );
    assert!(
        !out.contains("(no callees)"),
        "class callees must not report an empty callable answer; got: {out}"
    );

    let (code, out, err) = run(&["brief", "RunnerFilter"], &repo, &store);
    assert_eq!(code, 0, "brief RunnerFilter should exit 0; stderr={err}");
    assert!(
        out.contains("class RunnerFilter:")
            && out.contains("def __init__(self):")
            && !out.contains("-- CALLERS")
            && !out.contains("-- REFERENCES")
            && !out.contains("-- CALLS"),
        "brief on a class must print the whole definition, no sketch, no bars; got: {out}"
    );
    assert!(
        !out.contains("__file__"),
        "brief must not leak synthetic file qnames; got: {out}"
    );

    let (code, out, err) = run(&["impact", "RunnerFilter"], &repo, &store);
    assert_eq!(code, 0, "impact RunnerFilter should exit 0; stderr={err}");
    // The tree lists the functions a change reaches. Module rows were file
    // anchors wearing a kind — bookkeeping, not symbols an agent can act on —
    // and they are filtered like `__file__` everywhere else.
    assert!(
        out.contains("build_filter") && out.contains("use_filter") && !out.contains("Module "),
        "impact on a class reaches its instantiating functions; got: {out}"
    );
    assert!(
        !out.contains("__file__"),
        "impact must not leak synthetic file qnames; got: {out}"
    );

    let (code, out, err) = run(&["search-symbol", "RunnerFilter"], &repo, &store);
    assert_eq!(
        code, 0,
        "search-symbol RunnerFilter should exit 0; stderr={err}"
    );
    assert!(
        out.contains("RunnerFilter") && out.contains("class"),
        "search-symbol finds the class with its source kind; got: {out}"
    );
    assert!(
        !out.contains("__file__") && !out.contains(":0") && !out.contains("File "),
        "search-symbol must suppress synthetic file anchors; got: {out}"
    );
}

#[test]
fn impact_outgoing_from_a_caller_reaches_the_hub() {
    let (repo, store) = make_hot_symbol_repo("impact-out");
    let (code, _o, _e) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0);
    // caller_0_0 calls hub() → outgoing impact must reach hub.
    let (code, out, err) = run(
        &["impact", "caller_0_0", "--direction", "outgoing"],
        &repo,
        &store,
    );
    assert_eq!(code, 0, "impact outgoing should exit 0; stderr={err}");
    assert!(
        out.contains("hub"),
        "outgoing impact from caller_0_0 must reach hub; got: {out}"
    );
}

#[test]
fn read_symbol_miss_reports_unsupported_wgsl_without_reindex_advice() {
    let (repo, store) = index_fixture("wgsl-read-coverage");
    std::fs::create_dir_all(repo.join("browser-runtime/src")).unwrap();
    std::fs::write(
        repo.join("browser-runtime/src/scene.wgsl"),
        "fn road_structure(value: f32) -> f32 { return value; }\n",
    )
    .unwrap();
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0, "fixture index: {out} {err}");
    for command in ["read", "read-smart"] {
        let (code, out, err) = run(&[command, "road_structure"], &repo, &store);
        assert_eq!(code, 1, "unsupported graph lookup: {out} {err}");
        assert!(out.contains("no indexed symbol `road_structure`"), "{out}");
        assert!(
            out.to_ascii_lowercase()
                .contains("definition extraction is unsupported")
                && out.to_ascii_lowercase().contains("wgsl"),
            "{out}"
        );
        assert!(out.contains("cannot rule out a definition"), "{out}");
        assert!(
            out.contains("reindexing does not add symbol coverage"),
            "{out}"
        );
        assert!(
            out.contains("search-pattern road_structure --fixed --root"),
            "{out}"
        );
        assert!(out.contains("greppy read-file PATH --root"), "{out}");
        assert!(!out.contains("greppy index ."), "{out}");
    }
    let (code, out, err) = run(&["read", "road_structure", "--json"], &repo, &store);
    assert_eq!(code, 1, "JSON lookup: {out} {err}");
    let value: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(value["status"], "not-found");
    assert_eq!(value["lookup_scope"], "indexed-definitions");
    assert!(value["unsupported_definition_coverage"]
        .as_array()
        .unwrap()
        .iter()
        .any(|provider| provider["language"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("wgsl")
            && provider["status"] == "unsupported"));
    assert!(value["source_recovery"]
        .as_str()
        .unwrap()
        .contains("--root"));
    {
        let path = "src/lib.rs";
        let (code, out, err) = run(&["read", "road_structure", "--path", path], &repo, &store);
        assert_eq!(code, 1, "filtered miss: {out} {err}");
        assert!(
            !out.contains("definition extraction is unsupported"),
            "{out}"
        );
        let (code, out, err) = run(
            &["read", "road_structure", "--path", path, "--json"],
            &repo,
            &store,
        );
        assert_eq!(code, 1, "ordinary JSON miss: {out} {err}");
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["status"], "not-found");
        assert!(
            value.get("unsupported_definition_coverage").is_none(),
            "{out}"
        );
        assert!(value.get("source_recovery").is_none(), "{out}");
    }
    let (code, out, err) = run(
        &[
            "read",
            "road_structure",
            "--path",
            "browser-runtime/src/missing.wgsl",
        ],
        &repo,
        &store,
    );
    assert_eq!(code, 64, "invalid nonexistent path: {out} {err}");
    assert!(err.contains("does not exist"), "{err}");
    assert!(
        !out.contains("definition extraction is unsupported"),
        "{out}"
    );
    let (code, out, err) = run(
        &[
            "read",
            "road_structure",
            "--path",
            "browser-runtime/src/scene.wgsl",
        ],
        &repo,
        &store,
    );
    assert_eq!(code, 1, "actual unsupported file: {out} {err}");
    assert!(
        out.to_ascii_lowercase()
            .contains("definition extraction is unsupported")
            && out.to_ascii_lowercase().contains("wgsl"),
        "{out}"
    );
}
