use super::*;

fn contract(value: Value) -> Contract {
    Contract::read(&value.to_string(), &[]).unwrap()
}

/// `(kind, subject, ok)` of every check.
fn verify(
    contract: &Contract,
    worktree: &Path,
    changes: &[(char, &str)],
    baseline: &[&str],
) -> Vec<(&'static str, String, bool)> {
    let changes: Vec<_> = changes
        .iter()
        .map(|(status, path)| (*status, (*path).to_owned()))
        .collect();
    contract
        .verify(
            worktree,
            &|| Ok(changes.clone()),
            &|path| {
                let below = format!("{path}/");
                let files = baseline.iter();
                files
                    .filter(|file| **file == path || file.starts_with(&below))
                    .map(|file| (*file).to_owned())
                    .collect()
            },
            &mut |command| CommandResult {
                exit_code: Some(i32::from(command != "true")),
                ok: command == "true",
                output: "out".into(),
            },
        )
        .into_iter()
        .map(|check| (check.kind, check.subject, check.ok))
        .collect()
}

#[test]
fn files_schema_scope_and_command_are_checked() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let contract = contract(json!({
        "files": [
            {"path": "result.json", "schema": {"type": "object", "required": ["name"]}},
            {"path": "sources/"},
            {"path": "notes.md", "required": false},
        ],
        "check": "true",
    }));

    // Nothing was done: every reason is named, and the command does not run.
    assert_eq!(
        verify(&contract, root, &[], &[]),
        [
            ("exists", "result.json".into(), false),
            ("exists", "sources".into(), false),
            ("exists", "any file".into(), false),
            ("scope", "changed files".into(), true),
            ("command", "true".into(), false),
        ]
    );

    std::fs::create_dir(root.join("sources")).unwrap();
    std::fs::write(root.join("sources/a.txt"), "a").unwrap();
    std::fs::write(root.join("result.json"), r#"{"nam": 1}"#).unwrap();
    let changes = [('A', "result.json"), ('A', "sources/a.txt")];
    let failed: Vec<_> = verify(&contract, root, &changes, &[])
        .into_iter()
        .filter(|(_, _, ok)| !ok)
        .collect();
    assert_eq!(failed, [("schema", "result.json".into(), false)]);

    std::fs::write(root.join("result.json"), r#"{"name": 1}"#).unwrap();
    assert!(verify(&contract, root, &changes, &[])
        .iter()
        .all(|(_, _, ok)| *ok));

    // A changed check script would prove nothing, so it is not run.
    let more = [changes[0], changes[1], ('M', "check.py")];
    let failed: Vec<_> = verify(&contract, root, &more, &[])
        .into_iter()
        .filter(|(_, _, ok)| !ok)
        .collect();
    assert_eq!(
        failed,
        [
            ("scope", "changed files".into(), false),
            ("command", "true".into(), false)
        ]
    );
}

#[test]
fn a_file_git_would_leave_out_does_not_count() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("a.log"), "x").unwrap();
    std::fs::write(folder.path().join("b.txt"), "x").unwrap();
    let contract = contract(json!({"files": ["a.log", "b.txt"]}));
    let checks = contract.verify(
        folder.path(),
        &|| Ok(vec![('A', "b.txt".into())]),
        &|_| Vec::new(),
        &mut |_| unreachable!(),
    );
    let text = feedback(&checks);
    assert!(text.contains("a.log: exists, but Git ignores it"), "{text}");
    assert!(!text.contains("b.txt"), "{text}");
}

#[cfg(unix)]
#[test]
fn a_link_is_not_a_delivered_file() {
    let folder = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("/etc/hosts", folder.path().join("result.json")).unwrap();
    let contract = contract(json!({"files": ["result.json"]}));
    let checks = verify(&contract, folder.path(), &[('A', "result.json")], &[]);
    assert_eq!(checks[0], ("exists", "result.json".into(), false));
}

/// Folders are no part of a commit, only the files in them.
#[test]
fn a_folder_counts_only_with_a_file_that_is_handed_in() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    std::fs::create_dir_all(root.join("notes/more")).unwrap();
    std::fs::write(root.join("notes/debug.log"), "left out by Git").unwrap();
    let contract = contract(json!({"files": ["notes/"]}));
    let ok = |changes: &[(char, &str)], baseline: &[&str]| {
        verify(&contract, root, changes, baseline)[0].2
    };
    assert!(!ok(&[('D', "notes/old.txt")], &["notes/old.txt"]));
    assert!(!ok(&[('A', "else.txt")], &[]));
    std::fs::write(root.join("notes/more/new.txt"), "new").unwrap();
    assert!(ok(&[('A', "notes/more/new.txt")], &[]));
    // Unchanged from before.
    assert!(ok(&[], &["notes/more/new.txt"]));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("/etc/hosts", root.join("notes/link")).unwrap();
        assert!(!ok(&[('A', "notes/link")], &[]));
    }
}

#[test]
fn an_unclear_contract_is_refused_before_the_run() {
    for (source, reason) in [
        ("{", "EOF"),
        (r#"{"file": []}"#, "unknown field \"file\""),
        (r#"{"version": 2}"#, "only version 1"),
        (r#"{"files": [{"path": "../x"}]}"#, "inside the repository"),
        (r#"{"files": [{"path": "/x"}]}"#, "inside the repository"),
        (
            r#"{"files": [{"path": ".git/../x"}]}"#,
            "inside the repository",
        ),
        (
            r#"{"files": [{"path": "a", "shema": {}}]}"#,
            "unknown field \"shema\"",
        ),
        (
            r#"{"files": [{"path": "a", "schema": "none.json"}]}"#,
            "none.json",
        ),
        (
            r#"{"files": [{"path": "a", "schema": {"typ": 1}}]}"#,
            "not supported",
        ),
        (
            r#"{"files": [{"path": "a/", "schema": {}}]}"#,
            "is a folder",
        ),
        (r#"{"check": ""}"#, "command line"),
        (r#"{"attempts": 0}"#, "from 1 to 10"),
        ("missing.json", "missing.json"),
    ] {
        let error = Contract::read(source, &[Path::new("/nonexistent")]).unwrap_err();
        assert!(error.contains(reason), "{source}: {error}");
    }
}

#[test]
fn status_and_exit_code_are_read_from_text() {
    for (answer, status) in [
        ("Title\n\n**Status:** done", Some("done")),
        (
            "Title\nStatus: Partial, two sources missing",
            Some("partial"),
        ),
        ("## Status: blocked", Some("blocked")),
        ("The Status: done line", None),
        ("", None),
    ] {
        assert_eq!(reported_status(answer), status, "{answer}");
    }
    let failed = CommandResult::from_tool("FAILED — exit 3 (0.1 s)\nboom", false);
    assert_eq!((failed.exit_code, failed.ok), (Some(3), false));
    let ok = CommandResult::from_tool("all good", false);
    assert_eq!((ok.exit_code, ok.ok), (Some(0), true));
    let late = CommandResult::from_tool("timed out after 5s", true);
    assert_eq!((late.exit_code, late.ok), (None, false));
}
