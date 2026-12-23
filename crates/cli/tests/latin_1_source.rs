//! A source file in Latin-1 is read, searched and edited like one in UTF-8.

use std::process::Command;

#[test]
fn latin_1_source_is_read_searched_and_edited() {
    let dir = tempfile::tempdir().unwrap();
    let (root, store) = (dir.path().join("repo"), dir.path().join("store"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&store).unwrap();
    let init = Command::new("git").args(["init", "-q"]).arg(&root).status();
    assert!(init.unwrap().success());
    let file = root.join("a.c");
    let source = b"/* Gr\xf6\xdfe */\nint size(int x) { return x; } /* \xe4 */\n\nint user(void)\n{\n  puts(\"\xfcber\");\n  return size(2);\n}\n";
    std::fs::write(&file, source).unwrap();
    let ask = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_greppy"))
            .args(args)
            .current_dir(&root)
            .env("GREPPY_STORE_DIR", &store)
            .env("GREPPY_TEST_SKIP_INFERENCE", "1")
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap() + &String::from_utf8_lossy(&output.stderr)
    };
    assert!(ask(&["read", "size"]).contains("int size(int x) { return x; } /* ä */"));
    assert!(ask(&["read", "user"]).contains("puts(\"über\");"));
    assert!(ask(&["brief", "user"]).contains("size"));
    assert!(ask(&["read-file", "a.c"]).contains("1\t/* Größe */"));
    let hits = ask(&["search-pattern", "size("]);
    assert!(hits.contains("a.c:2") && hits.contains("a.c:7"), "{hits}");
    let hits = ask(&["search-pattern", "SIZE", "-i"]);
    assert!(hits.contains("a.c:2") && hits.contains("a.c:7"), "{hits}");

    let applied = ask(&["replace-text", "a.c", "über", "für"]);
    assert!(
        applied.contains("applied") && applied.contains("für"),
        "{applied}"
    );
    let read = ask(&["read", "size", "--handle"]);
    let handle = read
        .split_whitespace()
        .find(|word| word.starts_with("geh2:"))
        .unwrap_or_else(|| panic!("no handle in {read}"));
    let applied = ask(&[
        "replace-span",
        handle,
        "int size(int x) { return 1; } /* ö */",
    ]);
    assert!(applied.contains("applied"), "{applied}");
    let expected = b"/* Gr\xf6\xdfe */\nint size(int x) { return 1; } /* \xf6 */\n\nint user(void)\n{\n  puts(\"f\xfcr\");\n  return size(2);\n}\n";
    assert_eq!(std::fs::read(&file).unwrap(), expected);
}

#[test]
fn an_empty_file_and_an_empty_setting_are_said_and_ignored() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("empty.rs"), "").unwrap();
    std::fs::write(dir.path().join("a.rs"), "fn a() {}\nfn b() { a() }\n").unwrap();
    let ask = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_greppy"))
            .args(args)
            .current_dir(dir.path())
            .env("HOME", dir.path().join("home"))
            .env_remove("XDG_DATA_HOME")
            .env("GREPPY_STORE_DIR", "")
            .env("GREPPY_TEST_SKIP_INFERENCE", "1")
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr)
    };
    std::fs::create_dir_all(dir.path().join("home")).unwrap();
    assert_eq!(
        ask(&["read-file", "empty.rs"]),
        "empty.rs: the file is empty\n"
    );
    assert!(ask(&["who-calls", "a"]).contains("a.rs:2  b"));
}
