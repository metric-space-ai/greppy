//! Explanatory empty-output coverage for `search-pattern`, plus the
//! retirement pin for the pre-0.3.0 name `search-code` whose literal-search
//! contract this file used to pin.
//!
//! 0.3.0 CLI contract (normative):
//! * `search-code` is dead vocabulary: refused as an unknown subcommand
//!   (exit 64) before grep passthrough — never grepped, never answered.
//! * `search-pattern` is regex-native: a pattern with metacharacters is
//!   simply a pattern. Zero hits are a successful bounded status: they name
//!   the empty scope, distinguish a path-filter miss when possible, and give
//!   concrete broader-search and refresh actions.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_greppy")
}

fn fresh_workspace(tag: &str) -> (PathBuf, PathBuf) {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let base = std::env::temp_dir().join(format!(
        "greppy-cli-search-empty-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    (repo, base.join("store"))
}

fn run(repo: &Path, store: &Path, args: &[&str]) -> (i32, String, String) {
    let output = Command::new(bin())
        .args(args)
        .current_dir(repo)
        .env("GREPPY_STORE_DIR", store)
        .env("GREPPY_TEST_SKIP_INFERENCE", "1")
        .output()
        .expect("run greppy");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn assert_indexed(repo: &Path, store: &Path) {
    let (code, stdout, stderr) = run(repo, store, &["index", "."]);
    assert_eq!(
        code, 0,
        "fixture index must complete; stdout={stdout}\nstderr={stderr}"
    );
}

/// The pre-0.3.0 `search-code` subcommand is dead-listed vocabulary: like
/// `edit change-signature` (edit_m4) it must be REFUSED as an unknown
/// subcommand — an agent with a stale habit learns immediately instead of
/// getting garbage grep matches for `search-code` as a pattern.
#[test]
fn retired_search_code_is_refused_not_grepped() {
    let (repo, store) = fresh_workspace("retired");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn present() {}\n").unwrap();

    let (code, stdout, stderr) = run(&repo, &store, &["search-code", "absent_value", "src"]);

    let text = format!("{stdout}{stderr}");
    assert_eq!(
        code, 64,
        "`greppy search-code` must refuse as invalid vocabulary; stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        text.contains("unrecognized subcommand 'search-code'"),
        "the refusal names the dead verb; got: {text}"
    );
    assert!(
        !text.contains("src/lib.rs") && !text.contains("no matches"),
        "the refusal neither greps nor answers; got: {text}"
    );
}

/// Zero hits bind the active path filter to concrete next actions.
#[test]
fn empty_search_pattern_names_the_path_filter_and_next_actions() {
    let (repo, store) = fresh_workspace("empty-filter");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn present() {}\n").unwrap();
    assert_indexed(&repo, &store);

    let (code, stdout, _stderr) = run(
        &repo,
        &store,
        &["search-pattern", "absent_value", "--path", "src"],
    );

    assert_eq!(
        code, 1,
        "a bounded no-match status still uses grep's convention — 0 for a hit, 1 for none. The status block carries the guidance; stdout={stdout}"
    );
    assert!(stdout.contains("status: no_matches"), "{stdout}");
    assert!(
        stdout.contains("message: no matches under path filter: src"),
        "{stdout}"
    );
    assert!(
        stdout.contains("next: retry without the path filter"),
        "{stdout}"
    );
    assert!(!stdout.contains("greppy index ."), "{stdout}");
    assert!(
        stdout.contains("next: search excluded source directly: greppy rg -n absent_value ."),
        "a live no-match must disclose the direct source recovery for vendor/ignored files; got: {stdout}"
    );
}

#[test]
fn scoped_pattern_miss_discloses_excluded_tracked_source() {
    let (repo, store) = fresh_workspace("excluded-tracked-vendor");
    std::fs::create_dir_all(repo.join("tests/vendor")).unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let target_path = "tests/vendor/adapter.c";
    let definition = "int board_target_initialize(void) { return 7; }\n";
    std::fs::write(repo.join(target_path), definition).unwrap();
    std::fs::write(
        repo.join("src/control.c"),
        "int board_host_initialize(void) { return 3; }\n",
    )
    .unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["add", target_path, "src/control.c"],
        vec![
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@invalid",
            "commit",
            "-qm",
            "tracked C source fixture",
        ],
        vec!["ls-files", "--error-unmatch", target_path],
    ] {
        let output = Command::new("git")
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let ignored = Command::new("git")
        .current_dir(&repo)
        .args(["check-ignore", target_path])
        .output()
        .unwrap();
    assert_eq!(ignored.status.code(), Some(1), "{ignored:?}");
    assert_indexed(&repo, &store);

    let control = run(&repo, &store, &["read", "board_host_initialize"]);
    assert_eq!(control.0, 0, "{control:?}");
    assert!(control.1.contains("return 3;"), "{control:?}");
    let graph_miss = run(&repo, &store, &["read", "board_target_initialize"]);
    assert_eq!(graph_miss.0, 1, "{graph_miss:?}");
    let direct = run(
        &repo,
        &store,
        &["rg", "-n", "board_target_initialize", target_path],
    );
    assert_eq!(direct.0, 0, "{direct:?}");
    assert!(direct.1.contains(definition.trim()), "{direct:?}");
    let (code, stdout, stderr) = run(
        &repo,
        &store,
        &[
            "search-pattern",
            "board_target_initialize",
            "--path",
            "tests/vendor",
            "--limit",
            "8",
        ],
    );
    assert_eq!(code, 1, "stdout={stdout}\nstderr={stderr}");
    println!("excluded tracked source scoped result:\n{stdout}");
    assert!(
        stdout
            .contains("scope: live Greppy-discovered source files under path filter tests/vendor"),
        "{stdout}"
    );
    assert!(stdout.contains("excluded files"), "{stdout}");
    assert!(!stdout.contains("no source match exists"), "{stdout}");
    assert!(
        stdout.contains("next: search excluded source directly: greppy rg"),
        "{stdout}"
    );
    assert!(!stdout.contains("greppy index ."), "{stdout}");
    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}

/// A repository-wide miss must not claim that excluded vendor/ignored files
/// were searched. It names the graph discovery boundary and gives the exact
/// direct-source recovery instead of sending the caller into a futile reindex.
#[test]
fn empty_repository_search_pattern_discloses_discovery_exclusions() {
    let (repo, store) = fresh_workspace("empty-repository-scope");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn present() {}\n").unwrap();
    assert_indexed(&repo, &store);

    let (code, stdout, _stderr) = run(
        &repo,
        &store,
        &["search-pattern", "vendor_only_marker", "--fixed"],
    );

    assert_eq!(code, 1, "stdout={stdout}");
    assert!(
        stdout.contains("scope: live Greppy-discovered source files in the repository"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "next: search excluded source directly: greppy rg -n -F vendor_only_marker ."
        ),
        "{stdout}"
    );
}

/// `search-pattern` is regex-native: `absent.*value` is simply a pattern that
/// matches nothing. The pre-0.3.0 teaching ("regex metacharacters are literal
/// in search-code" + "try: greppy rg ...") is dead with the command.
#[test]
fn metacharacter_pattern_is_just_a_pattern_without_teaching() {
    let (repo, store) = fresh_workspace("metacharacters");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn present() {}\n").unwrap();
    assert_indexed(&repo, &store);

    let (code, stdout, _stderr) = run(
        &repo,
        &store,
        &["search-pattern", "absent.*value", "--path", "src"],
    );

    assert_eq!(
        code, 1,
        "a bounded no-match status still uses grep's convention — 0 for a hit, 1 for none. The status block carries the guidance; stdout={stdout}"
    );
    assert!(stdout.contains("status: no_matches"), "{stdout}");
    assert!(
        stdout.contains("message: no matches under path filter: src"),
        "{stdout}"
    );
    assert!(
        stdout.contains("greppy search-pattern 'absent.*value'"),
        "the retry preserves the regex instead of reinterpreting it; got: {stdout:?}"
    );
}

/// A computed case-insensitive count remains attached to the bounded status.
#[test]
fn empty_search_pattern_reports_the_case_insensitive_fact() {
    let (repo, store) = fresh_workspace("case-fact");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn present() {}\n").unwrap();
    assert_indexed(&repo, &store);

    let (code, stdout, _stderr) = run(
        &repo,
        &store,
        &["search-pattern", "PRESENT", "--fixed", "--path", "src"],
    );

    assert_eq!(
        code, 1,
        "case-insensitive suggestions are not primary case-sensitive hits; stdout={stdout}"
    );
    assert!(stdout.contains("status: no_matches"), "{stdout}");
    assert!(
        stdout.contains("case-insensitive: 1 matches"),
        "the empty answer carries the computed case-insensitive fact; got: {stdout:?}"
    );
}

/// The no-match status is terminal output: it comes after the diagnostic scan,
/// which looks only where the search did, and neither needs a `grep`.
#[test]
fn empty_search_pattern_scans_its_scope_without_a_grep() {
    let (repo, store) = fresh_workspace("terminal-status-order");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join("other")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn Absent_Value() {}\n").unwrap();
    std::fs::write(repo.join("other/large.rs"), "pub fn Absent_Value() {}\n").unwrap();
    assert_indexed(&repo, &store);
    let search = |pattern: &str| {
        let output = Command::new(bin())
            .args(["search-pattern", pattern, "--path", "src"])
            .current_dir(&repo)
            .env("GREPPY_STORE_DIR", &store)
            .env("GREPPY_TEST_SKIP_INFERENCE", "1")
            .env("PATH", repo.join("no-programs-here"))
            .output()
            .expect("run greppy");
        let stdout = String::from_utf8(output.stdout).unwrap();
        (output.status.code(), stdout)
    };
    let (code, stdout) = search("absent_value");
    assert_eq!(code, Some(1), "{stdout}");
    assert_eq!(
        stdout.lines().next(),
        Some("status: no_matches"),
        "{stdout}"
    );
    assert!(stdout.contains("case-insensitive: 1 matches"), "{stdout}");
    let (code, stdout) = search(r"^pub fn \w+_Value\(\) {");
    assert_eq!(code, Some(0), "{stdout}");
    assert!(stdout.contains("src/lib.rs:1"), "{stdout}");
    assert!(!stdout.contains("other/large.rs"), "{stdout}");
}

/// A folder for a research holds no code. A search in it unpacked the model,
/// 272 MB, and then said only that an index is unavailable.
#[test]
fn a_folder_without_code_prepares_no_model() {
    let (repo, store) = fresh_workspace("no-code");
    std::fs::write(repo.join("schema.json"), "{\"type\": \"object\"}\n").unwrap();
    for command in ["search", "search-symbol"] {
        let output = Command::new(bin())
            .args([command, "domain"])
            .current_dir(&repo)
            .env("GREPPY_STORE_DIR", &store)
            .output()
            .expect("run greppy");
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(1), "{command}: {text}");
        assert!(text.contains("status: no_matches"), "{command}: {text}");
        if command == "search" {
            assert!(text.contains("holds no functions"), "{text}");
            assert!(text.contains("greppy web search domain"), "{text}");
        }
        assert!(!store.join("models").exists(), "{command} unpacked a model");
    }

    // What the index does not know yet is not missing: try again later.
    std::fs::write(repo.join("more.json"), "{}\n").unwrap();
    std::fs::write(repo.join("domain.rs"), "pub fn domain() {}\n").unwrap();
    for form in [&["search", "domain"][..], &["search", "domain", "--json"]] {
        let output = Command::new(bin())
            .args(form)
            .current_dir(&repo)
            .env("GREPPY_STORE_DIR", &store)
            .env("GREPPY_AUTO_INDEX_MAX_FILES", "1")
            .output()
            .expect("run greppy");
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(75), "{form:?}: {text}");
        assert!(!text.contains("holds no functions"), "{form:?}: {text}");
        assert!(!store.join("models").exists(), "{form:?} unpacked a model");
    }
}
