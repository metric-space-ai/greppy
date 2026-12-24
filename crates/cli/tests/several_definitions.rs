//! A name that stands for several definitions selects none of them, whichever
//! command asks: an answer for one of them, or for all at once, looks like the
//! answer to the question.

use std::process::Command;

#[test]
fn every_navigation_command_names_the_definitions() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, store) = (dir.path().join("repo"), dir.path().join("store"));
    std::fs::create_dir_all(&repo).unwrap();
    let a = "def run(): return 1\ndef a(): return run()\nclass Z:\n    def go(self): return 1\n";
    let b = "def run(): return 2\ndef b(): return run()\nclass Y:\n    def go(self): return 2\n";
    std::fs::write(repo.join("a.py"), a).unwrap();
    std::fs::write(repo.join("b.py"), b).unwrap();
    let init = Command::new("git").args(["init", "-q"]).arg(&repo).status();
    assert!(init.unwrap().success());
    let ask = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_greppy"))
            .args(args)
            .current_dir(&repo)
            .env("GREPPY_STORE_DIR", &store)
            .env("GREPPY_TEST_SKIP_INFERENCE", "1")
            .output()
            .unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        (
            output.status.code(),
            text(&output.stdout),
            text(&output.stderr),
        )
    };
    for command in ["who-calls", "callees", "brief", "impact", "trace"] {
        for (name, files) in [
            ("run", ["a.py::run", "b.py::run"]),
            ("go", ["a.py::go", "b.py::go"]),
        ] {
            let (code, out, err) = ask(&[command, name]);
            assert_eq!(code, Some(1), "{command} {name}: {out}{err}");
            assert!(out.contains("is 2 definitions"), "{command} {name}: {out}");
            assert!(
                files.iter().all(|file| out.contains(file)),
                "{command} {name}: {out}"
            );
        }
    }
    for command in ["impact", "trace"] {
        let (code, out, err) = ask(&[command, "run", "--json"]);
        assert_ne!(code, Some(0), "{command}: {out}");
        assert!(err.contains("`a.py::run`") || out.contains("`a.py::run`"));
    }
    let (code, out, _) = ask(&["impact", "a.py::run"]);
    assert_eq!((code, out.trim()), (Some(0), "a.py:2  a"));
    let (code, out, _) = ask(&["trace", "a.py::a"]);
    assert_eq!(code, Some(0));
    assert!(out.contains("a.py::Function::run") && !out.contains("b.py"));
}
