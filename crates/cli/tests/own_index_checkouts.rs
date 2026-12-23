//! Checkouts that stand on their own although `.git` is a file, and
//! repositories somebody is working in while they are indexed.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

struct Host {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // Everything, the store included, lives where a German user's home does.
        let root = dir.path().canonicalize().unwrap().join("Jörg Müller");
        std::fs::create_dir(&root).unwrap();
        Self { _dir: dir, root }
    }

    fn git(&self, dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "protocol.file.allow=always"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn repository(&self, name: &str, source: &str) -> PathBuf {
        let repo = self.root.join(name);
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("lib.rs"), source).unwrap();
        self.git(&repo, &["init", "-q"]);
        self.git(&repo, &["add", "."]);
        self.git(&repo, &["commit", "-q", "-m", "first"]);
        repo
    }

    fn greppy(&self, dir: &Path, args: &[&str]) -> (Option<i32>, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_greppy"))
            .args(args)
            .current_dir(dir)
            .env("GREPPY_STORE_DIR", self.root.join("store"))
            .env("GREPPY_TEST_SKIP_INFERENCE", "1")
            .output()
            .expect("spawn greppy");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// The first query in `dir` and the first one after an edit.
    fn answers_and_follows_edits(&self, dir: &Path) {
        let (code, out, err) = self.greppy(dir, &["who-calls", "helper"]);
        assert_eq!(code, Some(0), "{out}{err}");
        assert!(out.contains("caller"), "{out}{err}");
        let source = std::fs::read_to_string(dir.join("lib.rs")).unwrap();
        std::fs::write(
            dir.join("lib.rs"),
            format!("{source}pub fn later() -> u32 {{ caller() }}\n"),
        )
        .unwrap();
        let (code, out, err) = self.greppy(dir, &["who-calls", "caller"]);
        assert_eq!(code, Some(0), "{out}{err}");
        assert!(out.contains("later"), "{out}{err}");
    }
}

const LIBRARY: &str = "pub fn helper() -> u32 { 1 }\npub fn caller() -> u32 { helper() }\n";

#[test]
fn a_submodule_has_an_index_of_its_own() {
    let host = Host::new();
    let library = host.repository("library", LIBRARY);
    let app = host.repository("app", "fn main() {}\n");
    host.git(
        &app,
        &["submodule", "add", "-q", library.to_str().unwrap(), "sub"],
    );
    assert!(app.join("sub/.git").is_file());
    host.answers_and_follows_edits(&app.join("sub"));
}

#[test]
fn worktrees_of_a_bare_repository_have_an_index_of_their_own() {
    let host = Host::new();
    let library = host.repository("library", LIBRARY);
    host.git(
        &host.root,
        &["clone", "-q", "--bare", library.to_str().unwrap(), "bare"],
    );
    let bare = host.root.join("bare");
    for name in ["one", "two"] {
        host.git(
            &bare,
            &["worktree", "add", "-q", "-b", name, &format!("../{name}")],
        );
        host.answers_and_follows_edits(&host.root.join(name));
    }
}

/// A worktree of a checkout shares that checkout's index, which is opened by
/// a URI: a path with an umlaut in it could not be opened.
#[test]
fn a_linked_worktree_answers_below_a_path_with_umlauts() {
    let host = Host::new();
    let library = host.repository("library", LIBRARY);
    host.git(
        &library,
        &["worktree", "add", "-q", "-b", "other", "../other"],
    );
    host.answers_and_follows_edits(&host.root.join("other"));
}

/// An editor, a build or another agent writes all the time. The index used to
/// be built twice and then thrown away: there was no answer at all.
#[test]
fn an_index_is_published_while_files_keep_changing() {
    let host = Host::new();
    let repo = host.repository("busy", LIBRARY);
    for number in 0..400 {
        std::fs::write(
            repo.join(format!("part{number}.rs")),
            format!("pub fn part{number}() -> u32 {{ helper() }}\n"),
        )
        .unwrap();
    }
    let done = AtomicBool::new(false);
    let (code, out, err) = std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut round = 0;
            while !done.load(Ordering::Relaxed) {
                round += 1;
                std::fs::write(
                    repo.join("busy.rs"),
                    format!("pub fn busy() -> u32 {{ {round} }}\n"),
                )
                .unwrap();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        let result = host.greppy(&repo, &["index", "."]);
        done.store(true, Ordering::Relaxed);
        result
    });
    assert_eq!(code, Some(0), "{out}{err}");
    let (code, out, err) = host.greppy(&repo, &["who-calls", "helper", "--all"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("part399"), "{out}{err}");
    let (code, out, err) = host.greppy(&repo, &["search-symbol", "busy"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("busy.rs"), "{out}{err}");
}
