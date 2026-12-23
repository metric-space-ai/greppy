//! Symbols, places and patterns as code and other tools write them.

use std::process::Command;

#[test]
fn common_spellings_are_understood() {
    let dir = tempfile::tempdir().unwrap();
    let (root, store) = (dir.path().join("repo"), dir.path().join("store"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&store).unwrap();
    let root = root.canonicalize().unwrap();
    let init = Command::new("git").args(["init", "-q"]).arg(&root).status();
    assert!(init.unwrap().success());
    let go = "package lib\n\ntype Box struct{ W int }\n\nfunc (b *Box) Area() int { return b.W }\n\nfunc Use() int { b := Box{W: 2}; return b.Area() }\n";
    std::fs::write(root.join("box.go"), go).unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    let cpp = "int help(int x) { return x; }\nstruct Twice {\n  int operator()(int x) { return help(x); }\n  int operator [] (int at) { return at; }\n  Twice operator*(const int by) const { return *this; }\n  operator bool() const { return true; }\n  ~Twice() { help(1); }\n  Twice operator/(int by);\n};\nTwice Twice::operator/(int by) { return *this; }\n";
    std::fs::write(root.join("src/twice.cpp"), cpp).unwrap();
    let ask = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_greppy"))
            .args(args)
            .current_dir(&root)
            .env("GREPPY_STORE_DIR", &store)
            .env("GREPPY_TEST_SKIP_INFERENCE", "1")
            .output()
            .unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        (text(&output.stdout), text(&output.stderr))
    };
    let absolute = format!("{}::Area", root.join("box.go").display());
    for name in [
        "Area",
        "Area()",
        "Box.Area()",
        "(*Box).Area",
        "(Box).Area",
        &absolute,
    ] {
        assert_eq!(ask(&["who-calls", name]).0, "box.go:7  Use\n", "{name}");
    }
    let path = ask(&["path", "--from", "Use()", "--to", "(*Box).Area"]).0;
    assert!(
        path.contains("box.go:7  Box.Area") || path.contains("Area"),
        "{path}"
    );
    assert!(!path.contains("no "), "{path}");
    for (name, line) in [
        ("operator()", 3),
        ("Twice::operator()", 3),
        ("operator[]", 4),
        ("Twice::operator*", 5),
        ("operator bool", 6),
        ("~Twice", 7),
        ("operator/", 10),
    ] {
        let source = ask(&["read", name]);
        let place = format!("src/twice.cpp:{line}-{line}  ");
        assert!(source.0.starts_with(&place), "{name}: {source:?}");
    }
    let callers = ask(&["who-calls", "help"]).0;
    assert!(
        callers.contains("operator()") && callers.contains("~Twice"),
        "{callers}"
    );
    let kinds = ask(&["search-symbol", "operator"]).0;
    assert!(
        kinds.contains("operator()  method") && !kinds.contains("const"),
        "{kinds}"
    );
    let uses = ask(&["who-calls", "Twice::operator*"]).0;
    assert!(uses.contains("not recorded"), "{uses}");
    let place = ask(&["who-calls", "src/twice.cpp:1"]);
    let place = place.0 + &place.1;
    assert!(
        place.contains("greppy graph-locate src/twice.cpp:1"),
        "{place}"
    );

    let lines = ask(&["read-file", "box.go", "--lines", "3:5"]).0;
    assert!(
        lines.contains("type Box") && lines.contains("Area"),
        "{lines}"
    );
    assert_eq!(ask(&["read-file", "box.go", "--lines", "3-5"]).0, lines);
    assert_eq!(ask(&["read-file", "box.go:3-5"]).0, lines);
    assert_eq!(ask(&["read-file", "box.go:3:5"]).0, lines);
    let line = ask(&["read-file", "box.go", "--lines", "3:3"]).0;
    assert_eq!(ask(&["read-file", "box.go", "--lines", "3"]).0, line);
    assert_eq!(ask(&["read-file", "box.go:3"]).0, line);

    let (hits, note) = ask(&["search-pattern", "func ("]);
    assert!(hits.contains("box.go:5"), "{hits}");
    assert!(note.contains("not a valid regular expression"), "{note}");
}
