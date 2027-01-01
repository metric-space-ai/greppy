//! The built-in Git answers like the installed one.
//!
//! Every command runs in two copies of the same repository, once with each
//! program. Exit code, output and the resulting repository must be equal.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Pair {
    root: tempfile::TempDir,
}

struct Answer {
    code: Option<i32>,
    out: Vec<u8>,
}

const PROGRAMS: [&str; 2] = ["git", env!("CARGO_BIN_EXE_greppy-git")];

fn installed() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

fn run(
    program: &str,
    directory: &Path,
    args: &[&str],
    input: &[u8],
    env: &[(&str, &str)],
) -> Answer {
    let mut child = Command::new(program)
        .args(args)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Ada")
        .env("GIT_AUTHOR_EMAIL", "ada@example.org")
        .env("GIT_COMMITTER_NAME", "Bob")
        .env("GIT_COMMITTER_EMAIL", "bob@example.org")
        .env("GIT_AUTHOR_DATE", "2024-02-29T12:00:00+0200")
        .env("GIT_COMMITTER_DATE", "1700000000 +0130")
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A command that reads no input may be gone already.
    let _ = child.stdin.take().unwrap().write_all(input);
    let output = child.wait_with_output().unwrap();
    if std::env::var_os("SHOW").is_some() {
        eprintln!(
            "{program} {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Answer {
        code: output.status.code(),
        out: output.stdout,
    }
}

impl Pair {
    fn new() -> Self {
        let pair = Self {
            root: tempfile::tempdir().unwrap(),
        };
        for side in 0..2 {
            std::fs::create_dir(pair.side(side)).unwrap();
        }
        pair
    }

    fn side(&self, side: usize) -> PathBuf {
        self.root.path().join(["one", "two"][side])
    }

    fn write(&self, path: &str, text: &str) {
        for side in 0..2 {
            let path = self.side(side).join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    fn change(&self, change: impl Fn(&Path)) {
        for side in 0..2 {
            change(&self.side(side));
        }
    }

    /// Same command on both sides, same answer; returns it.
    #[track_caller]
    fn same(&self, args: &[&str]) -> String {
        self.same_with(args, b"", &[], "")
    }

    #[track_caller]
    fn same_in(&self, below: &str, args: &[&str]) -> String {
        self.same_with(args, b"", &[], below)
    }

    #[track_caller]
    fn same_with(&self, args: &[&str], input: &[u8], env: &[(&str, &str)], below: &str) -> String {
        let answer = |side: usize| {
            let directory = self.side(side).join(below);
            let mut answer = run(PROGRAMS[side], &directory, args, input, env);
            // The copies differ only in their name.
            let real = self.side(side).canonicalize().unwrap();
            for name in [real, self.side(side)] {
                let text = String::from_utf8_lossy(&answer.out).into_owned();
                answer.out = text.replace(name.to_str().unwrap(), "ROOT").into_bytes();
            }
            let text = String::from_utf8_lossy(&answer.out).into_owned();
            (answer.code, without_similarity(&text))
        };
        let answers = std::thread::scope(|scope| {
            let other = scope.spawn(|| answer(1));
            [answer(0), other.join().unwrap()]
        });
        assert_eq!(
            answers[1], answers[0],
            "greppy (left) and git (right): {args:?} in {below:?}"
        );
        answers[0].1.clone()
    }

    /// Both repositories hold the same commits, index and references.
    #[track_caller]
    fn same_state(&self) {
        for args in [
            &["ls-files", "--stage", "-z"][..],
            &["for-each-ref"],
            &["status", "--porcelain=v2", "-z", "--ignored=matching"],
            &["fsck", "--strict", "--no-dangling"],
        ] {
            let of = |side: usize| {
                let answer = run("git", &self.side(side), args, b"", &[]);
                (
                    answer.code,
                    String::from_utf8_lossy(&answer.out).into_owned(),
                )
            };
            assert_eq!(
                of(1),
                of(0),
                "state after greppy (left) and git (right): {args:?}"
            );
        }
    }

    /// A repository with two commits and one change of every kind.
    fn with_history() -> Self {
        let pair = Self::new();
        pair.same(&["init", "--quiet", "--initial-branch=main"]);
        pair.write(".gitignore", "*.log\n/build/\n");
        pair.write(".gitattributes", "*.big filter=lfs\n*.bin -text\n");
        pair.write("src/a.rs", "fn a() {\n    1\n}\n");
        pair.write("src/deep/b.rs", "fn b() {}\n");
        pair.write("README.md", "# one\ntwo\nthree\nfour\nfive\n");
        pair.write("with space ä.txt", "x\n");
        pair.write("gone.txt", "bye\n");
        pair.write("run.sh", "#!/bin/sh\n");
        pair.change(|root| {
            std::fs::write(root.join("data.bin"), [0u8, 1, 2, 255, 0]).unwrap();
            executable(&root.join("run.sh"));
            link("src/a.rs", &root.join("link"));
        });
        pair.same(&["add", "-A"]);
        pair.same(&["commit", "-q", "-m", "first\n\nwith a body"]);
        pair.write("src/a.rs", "fn a() {\n    2\n}\n");
        pair.same(&["add", "--", "src/a.rs"]);
        pair.same(&["commit", "-q", "-m", "second"]);
        pair.same_state();
        pair
    }

    fn with_changes() -> Self {
        let pair = Self::with_history();
        pair.write("staged.txt", "staged\n");
        pair.same(&["add", "staged.txt"]);
        pair.write("staged.txt", "staged\nand more\n");
        pair.write("README.md", "# one\n2\nthree\nfour\nfive\nsix\n");
        pair.write("new/one.txt", "1\n");
        pair.write("new/two.log", "2\n");
        pair.write("build/out", "o\n");
        pair.write("with \"quote\".txt", "q\n");
        pair.change(|root| {
            std::fs::remove_file(root.join("gone.txt")).unwrap();
            std::fs::write(root.join("data.bin"), [9u8, 0, 2, 255, 0, 7]).unwrap();
        });
        pair
    }
}

/// How alike the two sides of a rename are is an estimate that differs, and
/// only Git writes a tab after a file name with spaces.
fn without_similarity(text: &str) -> String {
    let mut out = String::new();
    let mut rest = &*text.replace("\"\t\n", "\"\n");
    while let Some(at) = rest.find([' ', '\0', '\n']) {
        let (word, after) = rest.split_at(at);
        let score = word.strip_prefix('R').or(word.strip_suffix('%'));
        let number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        out.push_str(if score.is_some_and(number) {
            "SCORE"
        } else {
            word
        });
        out.push_str(&after[..1]);
        rest = &after[1..];
    }
    // `--name-status` separates by tabs.
    let lines = (out + rest)
        .split_inclusive('\n')
        .map(|line| match line.split_once('\t') {
            Some((word, after)) if word.len() == 4 && word.starts_with('R') => {
                format!("R\t{after}")
            }
            _ => line.to_owned(),
        })
        .collect();
    lines
}

#[cfg(unix)]
fn executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}
#[cfg(not(unix))]
fn executable(_: &Path) {}

#[cfg(unix)]
fn link(target: &str, path: &Path) {
    std::os::unix::fs::symlink(target, path).unwrap();
}
#[cfg(not(unix))]
fn link(_: &str, _: &Path) {}

#[test]
fn questions_about_the_repository() {
    if !installed() {
        return;
    }
    let pair = Pair::with_history();
    for args in [
        &["rev-parse", "--is-inside-work-tree"][..],
        &["rev-parse", "--show-toplevel"],
        &["rev-parse", "--absolute-git-dir"],
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ],
        &["rev-parse", "--show-object-format"],
        &["rev-parse", "--abbrev-ref", "HEAD"],
        &["rev-parse", "HEAD"],
        &["rev-parse", "--short", "HEAD"],
        &["rev-parse", "HEAD^{tree}"],
        &["rev-parse", "HEAD~1^{commit}"],
        &["rev-parse", "--verify", "HEAD^{commit}"],
        &["rev-parse", "--verify", "--quiet", "refs/none"],
        &["rev-parse", "--verify", "nonsense"],
        &["config", "--get", "core.none"],
        &["config", "--bool", "core.bare"],
        &["config", "-z", "--get-regexp", "^filter\\."],
        &["config", "user.name", "Someone"],
        &["config", "--get", "user.name"],
        &["config", "-z", "--get-regexp", "^user\\."],
        &["symbolic-ref", "--short", "HEAD"],
        &["show-ref"],
        &["show-ref", "--heads"],
        &["show-ref", "--tags", "none"],
        &["show-ref", "--verify", "HEAD"],
        &["show-ref", "--verify", "refs/heads/none"],
        &["show-ref", "--verify", "--quiet", "refs/heads/none"],
        &["diff-tree", "-r", "--name-only", "HEAD"],
        &["diff-tree", "--no-commit-id", "--name-status", "-r", "HEAD"],
        &["diff-tree", "-r", "-p", "HEAD~1", "HEAD"],
        &["branch", "--show-current"],
        &["branch", "side"],
        &["branch"],
        &["branch", "gone"],
        &["branch", "-d", "gone"],
        &["branch", "-D", "gone"],
        &["branch", "-D", "side"],
        &["branch", "side"],
        &["update-ref", "refs/greppy/agent/x", "HEAD"],
        &["update-ref", "refs/greppy/agent/x", "HEAD~1", "HEAD"],
        &["update-ref", "refs/greppy/agent/x", "HEAD~1", "HEAD"],
        &["update-ref", "-d", "refs/greppy/agent/x", "HEAD"],
        &["update-ref", "-d", "refs/greppy/agent/x", "HEAD~1"],
        &["cat-file", "-e", "HEAD^{commit}"],
        &["cat-file", "-e", "0000000000000000000000000000000000000001"],
        &["cat-file", "blob", "HEAD:src/a.rs"],
        &["cat-file", "-t", "HEAD"],
        &["cat-file", "-p", "HEAD"],
        &["cat-file", "-p", "HEAD^{tree}"],
        &["ls-tree", "HEAD"],
        &["ls-tree", "-r", "-z", "HEAD"],
        &["ls-tree", "-r", "-t", "-l", "HEAD"],
        &["ls-tree", "-z", "HEAD", "--", "src"],
        &["ls-tree", "HEAD", "src/"],
        &[
            "ls-tree",
            "-r",
            "--name-only",
            "HEAD",
            "--",
            "src/deep",
            "README.md",
        ],
        &["ls-tree", "-z", "HEAD", "--", "src/deep/b.rs", "none"],
        &["rev-list", "--parents", "-n", "1", "HEAD"],
        &["rev-list", "HEAD"],
        &["rev-list", "--count", "HEAD~1..HEAD"],
        &["show", "-s", "--format=%B", "HEAD~1"],
        &["show", "-s", "--format=%H|%an|%ae|%aI|%s|%b", "HEAD~1"],
        &["show", "HEAD"],
        &["show", "HEAD:README.md"],
        &["log"],
        &["log", "--oneline", "-1"],
        &["log", "--format=%h %cd %s", "--", "README.md"],
        &["log", "--stat", "-n", "1"],
        &["check-ignore", "x.log"],
        &["check-ignore", "src/a.rs"],
    ] {
        pair.same(args);
    }
    pair.same_in("src", &["rev-parse", "--show-toplevel"]);
    pair.same_in("src", &["rev-parse", "--show-prefix"]);
    pair.same_in("src", &["ls-files"]);
    pair.same_in("src", &["ls-tree", "--name-only", "HEAD"]);
    let head = pair.same(&["rev-parse", "HEAD"]);
    let batch = format!("{head}HEAD:src/a.rs\nmissing\n");
    pair.same_with(&["cat-file", "--batch"], batch.as_bytes(), &[], "");
    pair.same_with(
        &["check-attr", "-z", "--stdin", "filter"],
        b"x.big\0src/a.rs\0data.bin\0",
        &[],
        "",
    );
    pair.same_with(
        &["check-ignore", "-z", "--stdin"],
        b"x.log\0src/a.rs\0build/out\0",
        &[],
        "",
    );
    pair.same_state();
}

#[test]
fn changes_in_the_work_tree() {
    if !installed() {
        return;
    }
    let pair = Pair::with_changes();
    for args in [
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"][..],
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=all",
            "--ignored=matching",
        ],
        &["status", "--porcelain=v2", "-z", "--ignore-submodules=none"],
        &["status", "--porcelain"],
        &["status", "--short", "--branch"],
        &[
            "status",
            "--porcelain",
            "--untracked-files=no",
            "--",
            "README.md",
        ],
        &["status", "--short", "src", "new"],
        &["diff"],
        &["diff", "--name-only"],
        &["diff", "--name-only", "-z"],
        &["diff", "--name-status", "--no-renames", "HEAD"],
        &["diff", "--stat"],
        &["diff", "--numstat"],
        &["diff", "--shortstat"],
        &[
            "diff",
            "--binary",
            "--no-renames",
            "HEAD",
            "--",
            "src",
            "README.md",
            "gone.txt",
        ],
        &["diff", "--full-index", "HEAD"],
        &["diff", "--cached"],
        &["diff", "--cached", "--name-only", "-z"],
        &["diff", "HEAD", "--", "README.md"],
        &["diff", "HEAD~1", "HEAD"],
        &["diff", "HEAD~1..HEAD", "--stat"],
        &["diff", "--binary", "HEAD~1", "HEAD", "--", "src"],
        &["diff", "--exit-code", "--", "src"],
        &["diff", "--quiet", "HEAD"],
        &["diff-files", "--name-status", "-z"],
        &["ls-files", "-z"],
        &["ls-files", "--stage", "-z"],
        &["ls-files", "-t", "-v", "-z"],
        &["ls-files", "-z", "--others", "--exclude-standard"],
        &["ls-files", "-z", "--others"],
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
        ],
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            "new",
            "README.md",
        ],
        &[
            "ls-files",
            "-z",
            "--others",
            "--exclude-standard",
            "--",
            "new/one.txt",
            "new/two.log",
        ],
        &["ls-files", "-z", "--", ":(glob)**/.gitattributes"],
        &["ls-files", "--deleted"],
        &["ls-files", "--modified"],
        &["ls-files", "--error-unmatch", "none"],
        &["ls-files", "*.rs"],
    ] {
        pair.same(args);
    }
    pair.same(&["add", "none"]);
    pair.same(&["add", "new/two.log"]);
    pair.same(&["add", "-u"]);
    pair.same_state();
    pair.same(&["add", "-A", "--", "new", "with \"quote\".txt"]);
    pair.same_state();
    pair.same(&["write-tree"]);
    pair.change(|root| std::fs::rename(root.join("README.md"), root.join("READ.md")).unwrap());
    pair.same(&["add", "-A"]);
    pair.same(&["status", "--porcelain=v2", "-z"]);
    pair.same(&["status", "--short"]);
    pair.same(&["diff", "--cached", "--find-renames", "--name-status"]);
    pair.same(&["diff", "--cached", "-M"]);
    pair.same(&["commit", "-q", "-m", "third"]);
    pair.same(&["rev-parse", "HEAD"]);
    pair.same(&["commit", "--allow-empty", "-q", "-m", "empty"]);
    pair.same(&["commit", "--amend", "-q", "-m", "amended"]);
    pair.same(&["commit", "--amend", "--allow-empty", "-q", "-m", "amended"]);
    pair.same(&["log", "-1", "--format=%s"]);
    pair.same(&["log", "--format=%H %P"]);
    pair.same_state();
}

#[test]
fn an_agent_run_from_snapshot_to_commit() {
    if !installed() {
        return;
    }
    let pair = Pair::with_changes();
    // A private index builds the tree without touching the user's one.
    let index = [("GIT_INDEX_FILE", ".git/private-index")];
    let own = |args: &[&str]| pair.same_with(args, b"", &index, "");
    own(&["read-tree", "HEAD"]);
    own(&["add", "-A", "--", "."]);
    let blob = pair.same_with(&["hash-object", "-w", "--stdin"], b"from input\n", &[], "");
    let entry = format!("100755,{},tools/x.sh", blob.trim());
    own(&["update-index", "--add", "--cacheinfo", &entry]);
    own(&["update-index", "--force-remove", "--", "run.sh"]);
    let tree = own(&["write-tree"]);
    let commit = pair.same(&["commit-tree", tree.trim(), "-p", "HEAD", "-m", "proposal"]);
    let commit = commit.trim();
    pair.same(&["update-ref", "refs/greppy/agent/run", commit, ZERO]);
    pair.same(&["update-ref", "refs/greppy/agent/run", commit, ZERO]);
    pair.same(&["hash-object", "--no-filters", "--", "README.md"]);
    pair.same_state();

    // A linked work tree, used and removed.
    pair.same(&[
        "worktree", "add", "--quiet", "--detach", "--force", "linked", commit,
    ]);
    pair.same_in("linked", &["status", "--porcelain=v2", "-z"]);
    pair.same_in(
        "linked",
        &["rev-parse", "--show-toplevel", "--absolute-git-dir"],
    );
    pair.same_in(
        "linked",
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    pair.same_in(
        "linked",
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    );
    pair.same_in(
        "linked",
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ],
    );
    let list = ["worktree", "list", "--porcelain", "-z"];
    // Git knows `-z` here since 2.36.
    if run("git", &pair.side(0), &list, b"", &[]).code == Some(0) {
        pair.same(&list);
    }
    pair.same(&["worktree", "list", "--porcelain"]);
    pair.same(&["worktree", "remove", "--force", "linked"]);
    pair.same(&["worktree", "list", "--porcelain"]);
    pair.same_state();

    // A work tree whose Git directory lies next to it.
    pair.change(|root| {
        std::fs::create_dir(root.join("apart")).unwrap();
        std::fs::write(root.join("apart/.git"), "gitdir: ../store\n").unwrap();
        std::fs::write(root.join("apart/a.txt"), "a\n").unwrap();
    });
    pair.same(&["init", "-q", "--bare", "store"]);
    pair.same(&["--git-dir", "store", "config", "core.bare", "false"]);
    pair.same_in("apart", &["rev-parse", "--show-toplevel"]);
    pair.same_in("apart", &["add", "-A", "--", "a.txt"]);
    pair.same_in("apart", &["status", "--porcelain=v2", "-z"]);
    pair.change(|root| {
        std::fs::remove_dir_all(root.join("apart")).unwrap();
        std::fs::remove_dir_all(root.join("store")).unwrap();
    });

    // Applying the result elsewhere.
    pair.same(&["add", "-A"]);
    pair.same(&["commit", "-q", "-m", "mine"]);
    // Each program compresses binary files its own way; both must read both.
    let patches = [0, 1].map(|side| {
        let args = ["diff", "--binary", "--no-renames", "HEAD~1", commit];
        run(PROGRAMS[side], &pair.side(side), &args, b"", &[]).out
    });
    pair.same(&["update-ref", "HEAD", "HEAD~1"]);
    pair.same(&["read-tree", "HEAD"]);
    pair.change(|root| {
        for entry in root.read_dir().unwrap().flatten() {
            if entry.file_name() != ".git" {
                let path = entry.path();
                let _ = std::fs::remove_dir_all(&path).or_else(|_| std::fs::remove_file(&path));
            }
        }
    });
    pair.same(&["checkout-index", "--all", "--force"]);
    pair.same(&["update-index", "--refresh"]);
    pair.same(&["status", "--porcelain=v2", "-z", "--untracked-files=all"]);
    for patch in &patches {
        pair.same_with(&["apply", "--check", "-"], patch, &[], "");
        pair.same_with(
            &["apply", "--binary", "--whitespace=nowarn", "-"],
            patch,
            &[],
            "",
        );
        pair.same(&["status", "--porcelain=v2", "-z", "--untracked-files=all"]);
        pair.same(&["hash-object", "data.bin"]);
        // A second time it no longer fits.
        pair.same_with(&["apply", "--check", "-"], patch, &[], "");
        pair.change(|root| {
            for new in ["new", "tools", "staged.txt", "with \"quote\".txt"] {
                let path = root.join(new);
                let _ = std::fs::remove_dir_all(&path).or_else(|_| std::fs::remove_file(&path));
            }
        });
        pair.same(&["checkout-index", "--all", "--force"]);
    }
    pair.same_with(&["apply", "-"], b"", &[], "");
}

const ZERO: &str = "0000000000000000000000000000000000000000";

#[test]
fn another_repository_can_take_the_result() {
    if !installed() {
        return;
    }
    let pair = Pair::with_history();
    pair.same(&["update-ref", "refs/greppy/agent/run", "HEAD"]);
    pair.same(&["init", "--bare", "--quiet", "--template=", "other.git"]);
    let fetch = [
        "--git-dir",
        "other.git",
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        ".",
        "+refs/greppy/agent/run:refs/heads/taken",
    ];
    pair.same(&fetch);
    pair.same(&["--git-dir", "other.git", "log", "--format=%H %s", "taken"]);

    // A bundle from either program is read by the other.
    for writer in 0..2 {
        let made = run(
            PROGRAMS[writer],
            &pair.side(writer),
            &[
                "bundle",
                "create",
                "run.bundle",
                "refs/greppy/agent/run",
                "^HEAD~1",
            ],
            b"",
            &[],
        );
        assert_eq!(made.code, Some(0));
        let reader = PROGRAMS[1 - writer];
        let file = pair.side(writer).join("run.bundle");
        let file = file.to_str().unwrap();
        let target = pair.root.path().join(format!("reader-{writer}"));
        let from = pair.side(0);
        let base =
            String::from_utf8(run("git", &from, &["rev-parse", "HEAD~1"], b"", &[]).out).unwrap();
        let clone = [
            "clone",
            "-q",
            "--bare",
            from.to_str().unwrap(),
            target.to_str().unwrap(),
        ];
        assert_eq!(run("git", &from, &clone, b"", &[]).code, Some(0));
        let heads = run(reader, &target, &["bundle", "list-heads", file], b"", &[]);
        assert!(String::from_utf8_lossy(&heads.out).contains("refs/greppy/agent/run"));
        assert_eq!(
            run(reader, &target, &["bundle", "verify", file], b"", &[]).code,
            Some(0)
        );
        let into = "refs/greppy/agent/run:refs/heads/result";
        assert_eq!(
            run(reader, &target, &["fetch", "-q", file, into], b"", &[]).code,
            Some(0)
        );
        let parent = run("git", &target, &["rev-parse", "result~1"], b"", &[]).out;
        assert_eq!(String::from_utf8(parent).unwrap(), base);

        // Without the base it is refused instead of taken in half.
        let empty = pair.root.path().join(format!("empty-{writer}"));
        std::fs::create_dir(&empty).unwrap();
        run("git", &empty, &["init", "-q"], b"", &[]);
        assert_ne!(
            run(reader, &empty, &["fetch", "-q", file, into], b"", &[]).code,
            Some(0)
        );
    }
}

#[test]
fn a_stash_keeps_its_text_and_survives_a_conflict() {
    if !installed() {
        return;
    }
    let pair = Pair::with_history();
    pair.same(&["stash"]);
    pair.same(&["stash", "-q"]);
    for stash in [
        &["stash"][..],
        &["stash", "save", "half", "done"],
        &["stash", "push", "-m", "other half"],
    ] {
        pair.write("README.md", "mine\n");
        pair.same(stash);
    }
    assert_eq!(pair.same(&["stash", "list"]).lines().count(), 3);
    // The file has other changes by now.
    pair.write("README.md", "theirs\n");
    pair.same(&["stash", "pop", "-q"]);
    assert_eq!(pair.same(&["stash", "list"]).lines().count(), 3);
    pair.change(|root| {
        let text = std::fs::read_to_string(root.join("README.md")).unwrap();
        assert_eq!(text, "theirs\n");
    });
    let told = Command::new(PROGRAMS[1])
        .args(["stash", "pop"])
        .current_dir(pair.side(1))
        .output()
        .unwrap();
    let told = String::from_utf8_lossy(&told.stderr).into_owned();
    assert!(told.contains("does not fit the changes"), "{told}");
    for _ in 0..3 {
        pair.same(&["stash", "drop", "-q"]);
    }
    pair.same(&["stash", "pop", "-q"]);
}

/// Copies and archives often leave out empty folders, and `.git` has several.
#[test]
fn a_repository_without_its_empty_folders() {
    if !installed() {
        return;
    }
    fn prune(folder: &Path) {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                prune(&path);
                // Fails for those that hold something.
                let _ = std::fs::remove_dir(path);
            }
        }
    }
    let pair = Pair::with_history();
    pair.same(&["update-ref", "refs/greppy/export/proposal", "HEAD"]);
    pair.same(&["update-ref", "refs/greppy/export/baseline", "HEAD~1"]);
    let bundle = ["bundle", "create", "run.bundle", "main"];
    pair.change(|root| assert_eq!(run("git", root, &bundle, b"", &[]).code, Some(0)));
    let head = pair.same(&["rev-parse", "HEAD"]);

    let lonely = |name: &str| {
        pair.change(|root| {
            let init = ["init", "-q", "--initial-branch=main", name];
            assert_eq!(run("git", root, &init, b"", &[]).code, Some(0));
            std::fs::write(root.join(name).join("own.txt"), "own\n").unwrap();
            let add = run("git", &root.join(name), &["add", "-A"], b"", &[]);
            let commit = ["commit", "-q", "-m", "own"];
            let commit = run("git", &root.join(name), &commit, b"", &[]);
            assert_eq!((add.code, commit.code), (Some(0), Some(0)));
            prune(&root.join(name).join(".git"));
            assert!(!root.join(name).join(".git/objects/pack").exists());
        });
    };

    // By names alone, as an agent run hands in its work: nothing but the
    // objects tells whether they came.
    lonely("taker");
    let export = [
        "fetch",
        "--no-tags",
        "--no-write-fetch-head",
        "..",
        "refs/greppy/export/proposal",
        "refs/greppy/export/baseline",
    ];
    pair.same_in("taker", &export);
    let shown = pair.same_in("taker", &["log", "--format=%H", head.trim()]);
    assert_eq!(shown.lines().count(), 2, "{shown}");
    pair.change(|root| {
        let check = run("git", &root.join("taker"), &["fsck", "--strict"], b"", &[]);
        assert_eq!(check.code, Some(0));
    });

    lonely("bundled");
    let into = "main:refs/heads/result";
    pair.same_in("bundled", &["fetch", "-q", "../run.bundle", into]);
    assert_eq!(pair.same_in("bundled", &["rev-parse", "result"]), head);

    // Everything else that writes.
    lonely("worker");
    pair.write("worker/own.txt", "changed\n");
    pair.same_in("worker", &["stash", "-q"]);
    pair.same_in("worker", &["stash", "pop", "-q"]);
    pair.same_in("worker", &["add", "-A"]);
    pair.same_in("worker", &["commit", "-q", "-m", "more"]);
    pair.same_in("worker", &["branch", "side"]);
    pair.same_in("worker", &["update-ref", "refs/tags/one", "HEAD"]);
    pair.same_in(
        "worker",
        &["worktree", "add", "-q", "--detach", "../linked"],
    );
    pair.same_in("linked", &["status", "--porcelain"]);
    pair.same_in("worker", &["bundle", "create", "own.bundle", "main"]);
    pair.same_in("worker", &["show-ref"]);
}

#[test]
fn a_name_the_other_side_does_not_have() {
    if !installed() {
        return;
    }
    let pair = Pair::with_history();
    pair.same(&["init", "-q", "other"]);
    let head = pair.same(&["rev-parse", "HEAD"]);
    let absent = "0123456789012345678901234567890123456789";
    for wanted in [
        "refs/heads/nothing",
        "nothing:refs/heads/taken",
        absent,
        "main:refs/heads/taken",
        "HEAD",
        head.trim(),
        "refs/nothing/*:refs/heads/*",
    ] {
        pair.same_in("other", &["fetch", "-q", "--no-tags", "..", wanted]);
    }
    assert_eq!(pair.same_in("other", &["rev-parse", "taken"]), head);
}

/// A shallow copy has a commit without its parents. Who has the commit is taken to
/// have them too, so they are not sent, and that must not pass for a success.
#[test]
fn objects_that_did_not_come_are_an_error() {
    if !installed() {
        return;
    }
    let pair = Pair::with_history();
    let root = pair.side(1);
    let source = format!("file://{}", root.canonicalize().unwrap().display());
    let clone = ["clone", "-q", "--depth=1", &source, "shallow"];
    assert_eq!(run("git", &root, &clone, b"", &[]).code, Some(0));
    let make = ["update-ref", "refs/heads/before", "HEAD~1"];
    assert_eq!(run("git", &root, &make, b"", &[]).code, Some(0));
    let shallow = root.join("shallow");
    for (wanted, code) in [("main", Some(0)), ("before", Some(128))] {
        let fetch = ["fetch", "--no-tags", "--no-write-fetch-head", "..", wanted];
        assert_eq!(run(PROGRAMS[1], &shallow, &fetch, b"", &[]).code, code);
    }
    let told = Command::new(PROGRAMS[1])
        .args(["fetch", "..", "before"])
        .current_dir(&shallow)
        .output()
        .unwrap();
    let told = String::from_utf8_lossy(&told.stderr).into_owned();
    assert!(
        told.contains("did not send all necessary objects"),
        "{told}"
    );
}

#[test]
fn what_people_type() {
    if !installed() {
        return;
    }
    let pair = Pair::with_history();
    pair.same(&["checkout", "-q", "-b", "topic"]);
    pair.write("README.md", "changed\n");
    pair.write("topic.txt", "t\n");
    pair.same(&["add", "topic.txt"]);
    pair.same(&["commit", "-qam", "topic"]);
    pair.same(&["log", "--format=%H %s"]);
    pair.same(&["checkout", "-q", "main"]);
    pair.same_state();
    pair.same(&["switch", "-q", "topic"]);
    pair.same(&["checkout", "-q", "nowhere"]);
    pair.write("README.md", "in the way\n");
    pair.same(&["checkout", "-q", "main"]);
    pair.same_state();
    pair.same(&["checkout", "--", "README.md"]);
    pair.same_state();
    pair.change(|root| std::fs::remove_file(root.join("src/a.rs")).unwrap());
    pair.same(&["checkout", "-q", "src"]);
    pair.same(&["checkout", "-q", "main", "--", "README.md"]);
    pair.same(&["status", "--short"]);
    pair.same(&["restore", "--staged", "README.md"]);
    pair.same(&["status", "--short"]);
    pair.same(&["restore", "."]);
    pair.same_state();
    pair.write("src/a.rs", "staged\n");
    pair.write("new.txt", "n\n");
    pair.same(&["add", "."]);
    pair.same(&["reset", "-q", "--", "src/a.rs"]);
    pair.same(&["status", "--short"]);
    pair.same(&["reset", "-q", "HEAD", "new.txt"]);
    pair.same(&["status", "--short"]);
    pair.same(&["clean", "-n"]);
    pair.write("junk/deep/x", "x\n");
    pair.same(&["clean", "-fq"]);
    pair.same(&["stash", "list"]);
    pair.same(&["stash", "-q"]);
    pair.same(&["status", "--short"]);
    pair.same(&["stash", "pop", "-q"]);
    pair.same(&["status", "--short"]);
    pair.same(&["reset", "-q", "--hard"]);
    pair.same_state();
    pair.same(&["reset", "-q", "--soft", "HEAD~1"]);
    pair.same(&["status", "--short"]);
    pair.same(&["reset", "--hard", "topic"]);
    pair.same_state();
    pair.same(&["rm", "topic.txt"]);
    pair.same(&["rm", "src"]);
    pair.same(&["rm", "-r", "src"]);
    pair.same(&["rm", "--cached", "run.sh"]);
    pair.same(&["status", "--short"]);
    pair.same(&["mv", "README.md", "READ.md"]);
    pair.same(&["mv", "none", "READ.md"]);
    pair.same(&["status", "--short"]);
    pair.same(&["tag", "v1"]);
    pair.same(&["tag", "-a", "v2", "-m", "two"]);
    pair.same(&["tag"]);
    pair.same(&["rev-parse", "v2^{commit}"]);
    pair.same(&["checkout", "-q", "--detach", "v1"]);
    pair.same(&["branch", "--show-current"]);
}

#[test]
fn outside_a_repository() {
    if !installed() {
        return;
    }
    let pair = Pair::new();
    let env = [(
        "GIT_CEILING_DIRECTORIES",
        pair.root.path().to_str().unwrap(),
    )];
    for args in [
        &["rev-parse", "--show-toplevel"][..],
        &["status", "--porcelain"],
        &["ls-files", "-z"],
        &["log"],
    ] {
        pair.same_with(args, b"", &env, "");
    }
    pair.same(&["init", "-q", "-b", "main"]);
    pair.same(&["rev-parse", "--verify", "--quiet", "HEAD"]);
    pair.same(&["status", "--porcelain=v2", "-z"]);
    pair.same(&["diff", "--cached", "--name-only"]);
    pair.same(&["ls-files", "-z"]);
    pair.same(&["commit", "--allow-empty", "-q", "-m", "empty"]);
    pair.same(&["rev-parse", "HEAD"]);
}
