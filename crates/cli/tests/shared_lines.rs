//! `replace` and `delete` work on whole lines. Another definition on the same
//! line must not go with them without a word.

use std::process::Command;

#[test]
fn a_definition_on_the_same_line_is_not_lost() {
    let dir = tempfile::tempdir().unwrap();
    let (root, store) = (dir.path().join("repo"), dir.path().join("store"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&store).unwrap();
    let init = Command::new("git").args(["init", "-q"]).arg(&root).status();
    assert!(init.unwrap().success());
    let refused: &[(&str, &str, &[&str])] = &[
        (
            "m.rs",
            "fn a() { b() } fn b() {}\n",
            &["replace", "b", "fn b() { 1; }"],
        ),
        (
            "m.rs",
            "fn a() { b() } fn b() {}\n",
            &["replace", "a", "fn a() {}"],
        ),
        ("m.rs", "fn a() { b() } fn b() {}\n", &["delete", "b"]),
        (
            "a.js",
            "const p = () => 1, q = () => 2;\n",
            &["delete", "q"],
        ),
        (
            "a.js",
            "export class K { m() { return 1 } n() { return 2 } }\n",
            &["delete", "m"],
        ),
        (
            "a.c",
            "int f(void) { return 1; } int g(void) { return 2; }\n",
            &["replace", "g", "int g(void) { return 3; }"],
        ),
        (
            "A.java",
            "class A { int m() { return 1; } int n() { return 2; } }\n",
            &["delete", "n"],
        ),
    ];
    // What belongs to the definition goes with it, and a whole line may be given.
    let applied: &[(&str, &str, &[&str], &str)] = &[
        (
            "m.rs",
            "fn a() { b() } fn b() {}\n",
            &["replace", "b", "fn a() { b() } fn b() { 1; }"],
            "fn a() { b() } fn b() { 1; }\n",
        ),
        (
            "a.js",
            "const f = () => { const g = () => 1; return g(); };\n",
            &["replace", "f", "const f = () => 1;"],
            "const f = () => 1;\n",
        ),
        (
            "a.js",
            "export class K { m() { return 1 } }\n",
            &["replace", "K", "export class K {}"],
            "export class K {}\n",
        ),
        (
            "t.rs",
            "pub struct Tank { level: u32 }\n",
            &["replace", "Tank", "pub struct Tank;"],
            "pub struct Tank;\n",
        ),
        (
            "a.py",
            "class A:\n    def m(self): return 1\n    def n(self): return 2\n",
            &["delete", "m"],
            "class A:\n    def n(self): return 2\n",
        ),
        (
            "a.js",
            "function f() { return [1].map(function h(x) {\n  return x;\n}); }\n",
            &["replace", "f", "function f() {}"],
            "function f() {}\n",
        ),
    ];
    let run = |file: &str, text: &str, args: &[&str]| {
        std::fs::write(root.join(file), text).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_greppy"))
            .args(args)
            .current_dir(&root)
            .env("GREPPY_STORE_DIR", &store)
            .env("GREPPY_TEST_SKIP_INFERENCE", "1")
            .output()
            .unwrap();
        let after = std::fs::read_to_string(root.join(file)).unwrap();
        std::fs::remove_file(root.join(file)).unwrap();
        let said = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        (output.status.code(), after, said)
    };
    for (file, text, args) in refused {
        let (code, after, said) = run(file, text, args);
        assert_eq!(
            (code, after.as_str()),
            (Some(13), *text),
            "{args:?}: {said}"
        );
        assert!(
            said.contains("would be lost") && said.contains("replace-text"),
            "{said}"
        );
    }
    for (file, text, args, expected) in applied {
        let (code, after, said) = run(file, text, args);
        assert_eq!(
            (code, after.as_str()),
            (Some(0), *expected),
            "{args:?}: {said}"
        );
    }
}
