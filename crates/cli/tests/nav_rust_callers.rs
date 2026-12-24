//! Rust callers are complete: every call site a fix agent must visit is in
//! `who-calls`, and no site is attributed to a target it does not reach --
//! calls in `tokio::select!` and other known macros, receivers behind
//! `Arc<T>`, `T::open(..).await?` or a method's declared return type, trait
//! objects, field reads, several calls in one caller, tests in the same file.

#[path = "support/nav_fixture.rs"]
mod nav_fixture;

use nav_fixture::*;

#[test]
fn who_calls_lists_every_call_site_of_one_caller() {
    let (repo, store) = indexed("sites");
    let out = who_calls(&repo, &store, "src/node.rs::answer_one");
    for marker in ["site-1", "site-2", "site-3"] {
        let row = format!("src/node.rs:{}  dispatch", line_of(NODE_RS, marker));
        assert!(out.contains(&row), "missing {row}; got:\n{out}");
    }

    let (code, out, err) = run(
        &["who-calls", "src/node.rs::answer_one", "--json"],
        &repo,
        &store,
    );
    assert_eq!(code, 0, "stderr={err}\nstdout={out}");
    let value: serde_json::Value = serde_json::from_str(&out).expect("json");
    let hits = value["hits"].as_array().expect("hits");
    assert_eq!(hits.len(), 1, "one caller; got {value}");
    let lines: Vec<u64> = hits[0]["lines"]
        .as_array()
        .expect("lines")
        .iter()
        .filter_map(|line| line.as_u64())
        .collect();
    let expected: Vec<u64> = ["site-1", "site-2", "site-3"]
        .iter()
        .map(|marker| line_of(NODE_RS, marker) as u64)
        .collect();
    assert_eq!(lines, expected, "{value}");
}

#[test]
fn who_calls_sees_calls_and_references_inside_tokio_select() {
    let (repo, store) = indexed("select");
    let out = who_calls(&repo, &store, "src/dock.rs::publish");
    let row = format!("src/node.rs:{}  run", line_of(NODE_RS, "select-publish"));
    assert!(out.contains(&row), "missing {row}; got:\n{out}");

    // `dock` is `Dock::open(..).await?`: the receiver's type is known, and
    // the other package's `Dock::serve` is not the one meant.
    let out = who_calls(&repo, &store, "src/dock.rs::Dock::serve");
    let row = format!("src/node.rs:{}  run", line_of(NODE_RS, "select-serve"));
    assert!(out.contains(&row), "missing {row}; got:\n{out}");
    assert!(!out.contains("other/src"), "{out}");
    // `use wj_dock::Dock;` names the workspace package `wj-dock`.
    let out = who_calls(&repo, &store, "engine/dock/src/lib.rs::Dock::stand_by");
    let row = format!(
        "app/src/lib.rs:{}  wait",
        line_of(APP_LIB_RS, "workspace-import")
    );
    assert!(out.contains(&row), "missing {row}; got:\n{out}");
    let out = who_calls(&repo, &store, "other/src/lib.rs::Dock::stand_by");
    assert!(!out.contains("app/src"), "{out}");
    let out = who_calls(&repo, &store, "other/src/lib.rs::Dock::serve");
    let row = format!(
        "other/src/lib.rs:{}  unrelated",
        line_of(OTHER_LIB_RS, "other-serve")
    );
    assert!(out.contains(&row), "missing {row}; got:\n{out}");
    assert!(!out.contains("src/node.rs"), "{out}");

    // A function handed to a call inside the macro is referenced there.
    let out = who_calls(&repo, &store, "src/dock.rs::carry_out");
    let row = format!("src/node.rs:{}  run", line_of(NODE_RS, "select-serve"));
    assert!(out.contains(&row), "missing {row}; got:\n{out}");
}

#[test]
fn who_calls_follows_receivers_behind_arc_clones_and_unwrapped_constructors() {
    let (repo, store) = indexed("receivers");
    let out = who_calls(&repo, &store, "src/node.rs::Shown::say");
    for marker in ["say-arc", "say-closure"] {
        let row = format!("src/node.rs:{}  keep", line_of(NODE_RS, marker));
        assert!(out.contains(&row), "missing {row}; got:\n{out}");
    }
    let out = who_calls(&repo, &store, "src/dock.rs::Dock::stand");
    let row = format!("src/node.rs:{}  checked", line_of(NODE_RS, "stand-unwrap"));
    assert!(out.contains(&row), "missing {row}; got:\n{out}");
}

#[test]
fn who_calls_reaches_trait_methods_through_trait_objects() {
    let (repo, store) = indexed("traits");
    // A required trait method is a definition of its own.
    let out = who_calls(&repo, &store, "src/calls.rs::admits");
    let row = format!("src/calls.rs:{}  ask", line_of(CALLS_RS, "admits-dyn"));
    assert!(out.contains(&row), "missing {row}; got:\n{out}");

    // The implementation is called wherever the trait method is.
    let out = who_calls(&repo, &store, "src/blobs.rs::Blobs::admits");
    assert!(out.contains(&row), "missing {row} on the impl; got:\n{out}");

    // The type of a map says what `get` gives.
    let out = who_calls(&repo, &store, "src/blobs.rs::Blobs::answer");
    let row = format!(
        "src/calls.rs:{}  route\n",
        line_of(CALLS_RS, "answer-in-map")
    );
    assert!(out.contains(&row), "missing {row}; got:\n{out}");

    // A receiver whose type the source does not spell out is a possible
    // caller, listed rather than silently dropped.
    let site = format!(
        "possible caller: src/calls.rs:{} route_elsewhere",
        line_of(CALLS_RS, "answer-unproven")
    );
    assert!(
        out.contains(&site) && out.contains("receiver type not proven"),
        "missing possible caller {site}; got:\n{out}"
    );
    // A type that only inherits the trait's default method, and a generic
    // bounded by the trait, reach the trait's declaration.
    let out = who_calls(&repo, &store, "src/calls.rs::Greets::greet");
    for (marker, caller) in [
        ("default-method-call", "welcome"),
        ("generic-bound-call", "welcome_any"),
    ] {
        let site = format!("src/calls.rs:{}  {caller}\n", line_of(CALLS_RS, marker));
        assert!(out.contains(&site), "missing {site}; got:\n{out}");
    }
    assert!(!out.contains("possible"), "{out}");
    // `impact` follows proven edges only, and says that more may exist.
    let (code, out, err) = run(&["impact", "src/blobs.rs::Blobs::answer"], &repo, &store);
    assert_eq!(code, 0, "stderr={err}\nstdout={out}");
    assert!(
        out.contains("possible call sites whose receiver type is not proven"),
        "{out}"
    );
}

#[test]
fn field_reads_are_found_across_crates_in_closures_and_in_macros() {
    let (repo, store) = indexed("fields");
    // `rights` is what `Dock::rights_of` returns: its declared type names
    // the owner; the free function `may_lead` is not the field.
    let out = who_calls(&repo, &store, "src/dock.rs::Rights::may_lead");
    let row = format!(
        "src/node.rs:{}  admitted",
        line_of(NODE_RS, "may-lead-read")
    );
    assert!(out.contains(&row), "missing {row}; got:\n{out}");
    let out = who_calls(&repo, &store, "src/node.rs::may_lead");
    assert!(
        !out.contains("admitted"),
        "a field read is not a call; got:\n{out}"
    );

    // The parameter of a closure on an `Option<SourceState>` is one. Where the
    // source does not tell, the read is listed as a possible use, never as a
    // proven one.
    let out = who_calls(&repo, &store, "src/calls.rs::SourceState::next_page");
    for (row, caller) in [
        ("next-page-closure", "\nsrc/calls.rs:{}  resume\n"),
        (
            "next-page-unproven",
            "possible use: src/calls.rs:{} resume_elsewhere",
        ),
    ] {
        let row = caller.replace("{}", &line_of(CALLS_RS, row).to_string());
        assert!(
            format!("\n{out}").contains(&row),
            "missing {row}; got:\n{out}"
        );
    }

    let out = who_calls(&repo, &store, "src/calls.rs::Source::article_type");
    let row = format!(
        "src/calls.rs:{}  article",
        line_of(CALLS_RS, "article-type-macro")
    );
    assert!(out.contains(&row), "missing {row}; got:\n{out}");
    // `let source = match check_source() { Ok(source) => source, .. }`.
    let row = format!(
        "src/calls.rs:{}  listed",
        line_of(CALLS_RS, "article-type-match")
    );
    assert!(out.contains(&row), "missing {row}; got:\n{out}");
}

#[test]
fn closure_and_loop_bindings_are_not_callers() {
    let (repo, store) = indexed("bindings");
    let out = who_calls(&repo, &store, "src/calls.rs::Folder::secret");
    let row = format!(
        "src/calls.rs:{}  Folder::keep",
        line_of(CALLS_RS, "secret-call")
    );
    assert!(out.contains(&row), "missing {row}; got:\n{out}");
    let closure = line_of(CALLS_RS, "|(name, secret)|");
    assert!(
        !out.contains(&format!("src/calls.rs:{closure} ")),
        "a closure parameter is not a call; got:\n{out}"
    );
    let loop_pattern = line_of(CALLS_RS, "for (name, secret)");
    assert!(
        !out.contains(&format!("src/calls.rs:{loop_pattern} ")),
        "a loop pattern is not a call; got:\n{out}"
    );
}

#[test]
fn who_calls_includes_tests_in_the_same_file() {
    let (repo, store) = indexed("same-file-test");
    let out = who_calls(&repo, &store, "src/calls.rs::loopback");
    let row = format!("src/calls.rs:{}  ", line_of(CALLS_RS, "loopback-test"));
    assert!(
        out.lines()
            .any(|line| line.starts_with(&row) && line.contains("loops")),
        "missing {row}loops; got:\n{out}"
    );
}

#[test]
fn standard_library_receivers_do_not_bind_to_project_types_of_that_name() {
    let (repo, store) = indexed("std-path");
    let out = who_calls(&repo, &store, "src/store_path.rs::Path::join");
    let own = format!(
        "src/store_path.rs:{}  own",
        line_of(STORE_PATH_RS, "own-join")
    );
    assert!(out.contains(&own), "missing {own}; got:\n{out}");
    assert!(
        !out.contains("src/fs.rs"),
        "`folder: &std::path::Path` does not call the project's Path::join; got:\n{out}"
    );

    // `use rusqlite::Connection;` names another crate's type, not the
    // project's `Connection`.
    let out = who_calls(&repo, &store, "src/store_path.rs::Connection::transaction");
    let own = format!(
        "src/store_path.rs:{}  begin",
        line_of(STORE_PATH_RS, "own-transaction")
    );
    assert!(out.contains(&own), "missing {own}; got:\n{out}");
    assert!(!out.contains("src/fs.rs"), "{out}");
}

#[test]
fn who_calls_finds_associated_function_calls_imported_from_another_package() {
    let (repo, store) = indexed("workspace-assoc");
    // `app/src/lib.rs` imports `use wj_dock::{Dock, Stream};` and calls
    // `Dock::open(..)`: only `wj-dock`'s `Dock::open` gets the caller, not
    // the same-named `Dock::open` in `other` or the root package.
    let out = who_calls(&repo, &store, "engine/dock/src/lib.rs::Dock::open");
    let row = format!(
        "app/src/lib.rs:{}  start",
        line_of(APP_LIB_RS, "workspace-open")
    );
    assert!(out.contains(&row), "missing {row}; got:\n{out}");

    let out = who_calls(&repo, &store, "other/src/lib.rs::Dock::open");
    assert!(
        !out.contains("app/src"),
        "unimported package's Dock::open must not get the call; got:\n{out}"
    );
    let out = who_calls(&repo, &store, "src/dock.rs::Dock::open");
    assert!(
        !out.contains("app/src"),
        "root package's Dock::open must not get the call; got:\n{out}"
    );
}

/// Two types with a method of one name: each line says which is meant, and
/// nothing but the way to the receiver tells.
const WAYS_RS: &str = r#"
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub struct Kid { n: u8 }
impl Kid { pub fn ping(&self) -> u8 { self.n } }
pub struct Other;
impl Other { pub fn ping(&self) {} }

pub struct Home { kid: Kid, all: Vec<Kid>, by_name: HashMap<String, Kid>, shared: Arc<Mutex<Kid>> }
pub enum Backend { Near(Kid), Far(Other) }
pub type Shared = Arc<Kid>;
const PAIRS: &[(&str, Kid)] = &[];
static OTHERS: &[Other] = &[];

impl Home {
    fn first(&self) -> Option<&Kid> { self.all.first() }
    fn load() -> Result<Home, String> { Err(String::new()) }
    fn kids(&self) -> impl Iterator<Item = &Kid> { self.all.iter() }
}
fn pair() -> (Kid, Other) { todo!() }

pub fn ways(home: &Home, backend: &Backend, alias: Shared) -> Result<(), String> {
    home.kid.ping(); // kid
    home.first().unwrap().ping(); // kid
    Home::load()?.kid.ping(); // kid
    home.shared.lock().unwrap().ping(); // kid
    home.by_name.get("a").unwrap().ping(); // kid
    home.by_name.values().for_each(|one| { one.ping(); }); // kid
    alias.ping(); // kid
    let (kid, other) = pair();
    kid.ping(); // kid
    other.ping(); // other
    match backend {
        Backend::Near(one) => { one.ping(); } // kid
        Backend::Far(one) => one.ping(), // other
    }
    for (_, one) in PAIRS { one.ping(); } // kid
    for one in OTHERS { one.ping(); } // other
    for one in home.kids() { one.ping(); } // kid
    let old = home.all.iter().filter(|one| one.ping() > 1).max_by_key(|one| one.n); // kid
    if let Some(one) = old { one.ping(); } // kid
    let mut some = Vec::new();
    some.push(pair().1);
    some[0].ping(); // other
    let Some(one) = home.first() else { return Ok(()) };
    one.ping(); // kid
    Ok(())
}
"#;

#[test]
fn a_method_belongs_to_the_type_its_receiver_comes_to() {
    let (repo, store) = indexed("ways");
    std::fs::write(repo.join("src/ways.rs"), WAYS_RS).unwrap();
    for (name, mark) in [("Kid", "// kid"), ("Other", "// other")] {
        let out = who_calls(&repo, &store, &format!("src/ways.rs::{name}::ping"));
        let sure = out.split("possible").next().unwrap_or(&out);
        let listed: Vec<usize> = sure
            .lines()
            .filter_map(|line| line.strip_prefix("src/ways.rs:")?.split_once("  "))
            .filter(|(_, caller)| caller.starts_with("ways"))
            .filter_map(|(line, _)| line.parse().ok())
            .collect();
        let lines = WAYS_RS.lines().enumerate();
        let marked = lines.filter(|(_, line)| line.ends_with(mark));
        let expected: Vec<usize> = marked.map(|(at, _)| at + 1).collect();
        assert_eq!(listed, expected, "{name}: {out}");
    }
}

/// `files` in a repository of their own, indexed.
fn of_files(name: &str, files: &[(&str, &str)]) -> (std::path::PathBuf, std::path::PathBuf) {
    let base = fresh_dir(name);
    let (repo, store) = (base.join("repo"), base.join("store"));
    std::fs::create_dir_all(&store).unwrap();
    let manifest = "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    for (path, text) in [("Cargo.toml", manifest)].iter().chain(files) {
        let path = repo.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let (code, out, err) = run(&["index", "."], &repo, &store);
    assert_eq!(code, 0, "{out}{err}");
    (repo, store)
}

#[test]
fn a_path_means_the_function_of_that_module() {
    let (repo, store) = of_files(
        "module-paths",
        &[
            (
                "src/lib.rs",
                "pub mod only;\npub mod other;\nuse std::sync::mpsc;\npub fn f1() {\n    other::open();\n}\npub fn f2() {\n    other::inner::open();\n}\npub fn f3() {\n    other::T::open();\n}\npub fn f4() {\n    only::open();\n}\npub fn open() {}\npub fn f5() {\n    drop(vec![mpsc::open::<u8>()]);\n    unknown!(mpsc::open::<u8>());\n    drop(vec![crate::other::open(), other::inner::open::<u8>()]);\n}\n",
            ),
            (
                "src/only.rs",
                "pub struct T;\nimpl T {\n    pub fn open() {}\n}\n",
            ),
            (
                "src/other.rs",
                "pub fn open() {}\npub struct T;\nimpl T {\n    pub fn open() {}\n}\npub mod inner {\n    pub fn open() {}\n}\nmod tests {\n    fn open() {}\n    fn g1() {\n        open();\n        super::open();\n    }\n}\npub fn g2() {\n    fn open() {}\n    open();\n}\n",
            ),
        ],
    );
    let callers = |symbol: &str| {
        let out = who_calls(&repo, &store, symbol);
        let rows = out.lines().filter(|line| line.contains(".rs:"));
        rows.map(str::trim).collect::<Vec<_>>().join("\n")
    };
    assert_eq!(
        callers("src/other.rs::Function::open"),
        "src/other.rs:13  tests::g1\nsrc/lib.rs:5  f1\nsrc/lib.rs:20  f5"
    );
    assert_eq!(
        callers("src/other.rs::inner::open"),
        "src/lib.rs:8  f2\nsrc/lib.rs:20  f5"
    );
    assert_eq!(callers("src/other.rs::T::open"), "src/lib.rs:11  f3");
    assert_eq!(callers("src/only.rs::T::open"), "");
    assert_eq!(callers("src/lib.rs::open"), "");
}

/// The places that `who-calls` lists, without the names.
fn places(repo: &std::path::Path, store: &std::path::Path, symbol: &str) -> Vec<String> {
    let out = who_calls(repo, store, symbol);
    let rows = out.lines().filter(|line| line.contains(".rs:"));
    let place = |row: &str| row.split_whitespace().next().unwrap().to_string();
    rows.map(place).collect()
}

#[test]
fn modules_that_other_modules_give_on() {
    let lib = "pub mod net;\npub mod user;\n#[path = \"os/unix.rs\"]\npub mod system;\n";
    let net = "mod wire;\npub mod futures {\n    pub use super::wire::{send, Packet};\n}\npub mod outer {\n    pub use crate::net::wire;\n}\npub mod tcp;\nmod tests {\n    use super::*;\n    fn check() {\n        assert!(near());\n    }\n}\nfn near() -> bool {\n    true\n}\n";
    let user = "use crate::net::tcp;\npub fn f1() {\n    crate::net::futures::send();\n}\npub fn f2() {\n    tcp::wire::send();\n}\npub fn f3() {\n    crate::system::halt();\n}\npub fn f4(packet: &crate::net::futures::Packet) {\n    packet.size();\n}\n";
    let (repo, store) = of_files(
        "given-on-modules",
        &[
            ("src/lib.rs", lib),
            ("src/net/mod.rs", net),
            (
                "src/net/wire.rs",
                "pub fn send() {}\npub struct Packet;\nimpl Packet {\n    pub fn size(&self) {}\n}\n",
            ),
            ("src/net/tcp.rs", "pub use crate::net::wire;\npub fn send() {}\n"),
            ("src/os/unix.rs", "pub fn halt() {}\n"),
            ("src/user.rs", user),
        ],
    );
    let places = |symbol: &str| places(&repo, &store, symbol);
    assert_eq!(
        places("src/net/wire.rs::send"),
        ["src/net/mod.rs:3", "src/user.rs:3", "src/user.rs:6"]
    );
    assert_eq!(places("src/net/tcp.rs::send"), Vec::<String>::new());
    assert_eq!(places("halt"), ["src/user.rs:9"]);
    assert_eq!(places("Packet::size"), ["src/user.rs:12"]);
    assert_eq!(places("near"), ["src/net/mod.rs:12"]);
}

#[test]
fn calls_in_a_standard_macro_beside_an_import_of_all() {
    let manifest = "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nrayon = \"1\"\n";
    let (repo, store) = of_files(
        "macros-and-globs",
        &[
            ("Cargo.toml", manifest),
            (
                "src/lib.rs",
                "pub mod tool;\npub mod hash {\n    pub fn digest() -> u32 {\n        1\n    }\n}\npub fn size() -> u32 {\n    1\n}\n",
            ),
            ("src/main.rs", "fn main() {}\n"),
            (
                "src/tool.rs",
                "use crate::hash::digest;\nuse crate::*;\nuse rayon::prelude::*;\npub fn show() -> String {\n    println!(\"{}\", size());\n    digest();\n    format!(\"{}\", digest())\n}\n",
            ),
        ],
    );
    let places = |symbol: &str| places(&repo, &store, symbol);
    assert_eq!(places("size"), ["src/tool.rs:5"]);
    assert_eq!(places("digest"), ["src/tool.rs:6", "src/tool.rs:7"]);
}

#[test]
fn the_type_that_a_path_names_has_the_method() {
    let (repo, store) = of_files(
        "written-types",
        &[
            (
                "src/lib.rs",
                "pub mod dense;\npub mod sparse;\npub mod value;\n",
            ),
            (
                "src/dense.rs",
                "pub struct Table;\nimpl Table {\n    pub fn len(&self) -> usize {\n        1\n    }\n}\n",
            ),
            (
                "src/sparse.rs",
                "use crate::dense;\npub struct Table {\n    inner: dense::Table,\n}\nimpl Table {\n    pub fn len(&self) -> usize {\n        self.inner.len()\n    }\n}\npub fn from(table: &dense::Table) -> usize {\n    table.len()\n}\npub fn own(table: &Table, other: Option<&crate::dense::Table>) -> usize {\n    table.len()\n        + other.map(|other| other.len()).unwrap_or(0)\n}\n",
            ),
            (
                "src/value.rs",
                "pub struct Value;\nimpl Value {\n    pub fn as_array(&self) {}\n}\npub fn own(value: &Value) {\n    value.as_array();\n}\n",
            ),
            (
                "src/bin/tool.rs",
                "fn main() {}\nfn other(value: &std::option::Option<u8>, json: &serde_json::Value) {\n    json.as_array();\n}\n",
            ),
            (
                "tool/Cargo.toml",
                "[package]\nname = \"tool\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nserde_json = \"1\"\n",
            ),
        ],
    );
    let places = |symbol: &str| places(&repo, &store, symbol);
    assert_eq!(
        places("src/dense.rs::Table::len"),
        ["src/sparse.rs:7", "src/sparse.rs:11", "src/sparse.rs:15"]
    );
    assert_eq!(places("src/sparse.rs::Table::len"), ["src/sparse.rs:14"]);
    assert_eq!(places("Value::as_array"), ["src/value.rs:6"]);
}

#[test]
fn items_within_a_macro_are_known() {
    let (repo, store) = of_files(
        "item-macros",
        &[
            (
                "src/lib.rs",
                "pub mod task;\nuse task::spawn;\npub fn start() -> u32 {\n    task::spawn(1) + spawn(2)\n}\n",
            ),
            (
                "src/task.rs",
                "cfg_rt! {\n    /// Starts a task.\n    pub fn spawn(size: u32) -> u32 {\n        Sleep::new(size).run()\n    }\n}\npin_project! {\n    pub struct Sleep {\n        #[pin]\n        size: u32,\n    }\n}\nimpl Sleep {\n    cfg_rt! {\n        pub fn new(size: u32) -> Self {\n            Sleep { size }\n        }\n    }\n    pub fn run(&self) -> u32 {\n        self.size\n    }\n}\ncfg_if::cfg_if! {\n    if #[cfg(unix)] {\n        pub fn on_unix() {}\n    } else {\n        pub fn elsewhere() {}\n    }\n}\n",
            ),
        ],
    );
    let out = who_calls(&repo, &store, "spawn");
    assert!(out.contains("src/lib.rs:4  start"), "{out}");
    let out = who_calls(&repo, &store, "Sleep::new");
    assert!(out.contains("src/task.rs:4  spawn"), "{out}");
    let out = who_calls(&repo, &store, "src/task.rs::Sleep");
    assert!(out.contains("src/task.rs:4  spawn"), "{out}");
    let out = who_calls(&repo, &store, "Sleep::run");
    assert!(out.contains("src/task.rs:4  spawn"), "{out}");
    let (_, out, err) = run(&["read", "spawn"], &repo, &store);
    assert!(
        out.contains("pub fn spawn(size: u32) -> u32 {"),
        "{out}{err}"
    );
    for (name, line) in [("on_unix", 25), ("elsewhere", 27)] {
        let (_, out, err) = run(&["search-symbol", name], &repo, &store);
        assert!(out.contains(&format!("src/task.rs:{line}")), "{out}{err}");
    }
}

#[test]
fn a_method_that_a_path_names_without_a_call() {
    let (repo, store) = of_files(
        "method-values",
        &[
            (
                "src/lib.rs",
                "pub mod rt;\nuse rt::{Draw, Handle};\npub fn value() {\n    let _ = Some(1).map(Handle::of);\n    let _ = Some(Handle::of(1)).map(Draw::paint);\n    let _ = Some(1).map(rt::Handle::of);\n}\npub fn tokens() {\n    unknown!(Handle::of(1), Draw::paint(&x));\n}\nmacro_rules! all {\n    ($x:expr) => {\n        Handle::of($x);\n        $crate::rt::Handle::of($x);\n    };\n}\n",
            ),
            (
                "src/rt.rs",
                "pub struct Handle(u32);\npub trait Draw {\n    fn paint(self);\n}\nimpl Handle {\n    pub fn of(size: u32) -> Self {\n        Handle(size)\n    }\n}\nimpl Draw for Handle {\n    fn paint(self) {}\n}\n",
            ),
        ],
    );
    let out = who_calls(&repo, &store, "Handle::of");
    for line in [4, 5, 6, 9, 13, 14] {
        assert!(
            out.contains(&format!("src/lib.rs:{line}  ")),
            "{line}: {out}"
        );
    }
    let out = who_calls(&repo, &store, "Draw::paint");
    for line in [5, 9] {
        assert!(
            out.contains(&format!("src/lib.rs:{line}  ")),
            "{line}: {out}"
        );
    }
}
