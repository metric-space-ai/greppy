//! Several definitions of one name in a file: overloads, `Meta` of two models,
//! `wrapper` of two decorators. Each is found, and what is read is also what is
//! changed.

use std::path::PathBuf;
use std::process::Command;

/// File, source, and per symbol the lines of its definitions.
type Case = (
    &'static str,
    &'static str,
    &'static [(&'static str, &'static [&'static str])],
);

#[rustfmt::skip]
const DEFINED: &[Case] = &[
    ("m.py", "class Book:\n    class Meta:\n        def label(self):\n            return 1\n\nclass Author:\n    class Meta:\n        def label(self):\n            return 2\n\ndef d1(f):\n    def wrapper():\n        return f(1)\n    return wrapper\n\ndef d2(f):\n    def wrapper():\n        return f(2)\n    return wrapper\n\nclass Size:\n    @property\n    def wide(self):\n        return 1\n\n    @wide.setter\n    def wide(self, value):\n        self.x = value\n\n    def one(self):\n        def inner():\n            return 1\n        return inner\n",
        &[("Book.Meta", &["2-4"]), ("Author.Meta", &["7-9"]), ("Book.Meta.label", &["3-4"]), ("Author.Meta.label", &["8-9"]), ("d1.wrapper", &["12-13"]), ("d2.wrapper", &["17-18"]), ("Size.wide", &["22-24", "26-28"]), ("one.inner", &["31-32"])]),
    ("m.ts", "class A {\n  go() {\n    const inner = () => 1;\n    return inner();\n  }\n}\nclass B {\n  go() {\n    const inner = () => 2;\n    return inner();\n  }\n}\nfunction over(a: number): number;\nfunction over(a: string): number;\nfunction over(a: any): number {\n  return a;\n}\nclass C {\n  put(a: number): number;\n  put(a: string): number;\n  put(a: any): number {\n    return a;\n  }\n}\n",
        &[("A.go", &["2-5"]), ("B.go", &["8-11"]), ("over", &["15-17"]), ("C.put", &["19-23"])]),
    ("m.cpp", "namespace a {\nint run() {\n  return 1;\n}\n}\nnamespace b {\nint run() {\n  return 2;\n}\n}\nint over(int x) {\n  return 1;\n}\nint over(double x) {\n  return 2;\n}\n",
        &[("over", &["11-13", "14-16"]), ("over#2", &["14-16"]), ("a::run", &["2-4"]), ("b::run", &["7-9"])]),
    ("m.c", "struct ctx;\nenum kind { ONE, TWO };\nstruct node {\n  struct node *next;\n  enum kind k;\n};\nint use(struct ctx *c, struct node *n) {\n  return sizeof(struct node);\n}\n",
        &[("node", &["3-6"]), ("kind", &["2-2"])]),
    ("M.java", "class M {\n  static class A {\n    static class P {\n      int go() { return 1; }\n    }\n  }\n  static class B {\n    static class P {\n      int go() { return 2; }\n    }\n  }\n  int put(int x) {\n    return 1;\n  }\n  int put(String x) {\n    return 2;\n  }\n}\n",
        &[("A.P", &["3-5"]), ("B.P", &["8-10"]), ("A.P.go", &["4-4"]), ("B.P.go", &["9-9"]), ("M.put", &["12-14", "15-17"])]),
    ("m.cs", "class M {\n  class A {\n    class P {\n      int Go() { return 1; }\n    }\n  }\n  class B {\n    class P {\n      int Go() { return 2; }\n    }\n  }\n  int Put(int x) {\n    return 1;\n  }\n  int Put(string x) {\n    return 2;\n  }\n}\n",
        &[("A.P", &["3-5"]), ("B.P", &["8-10"]), ("B.P.Go", &["9-9"]), ("M.Put", &["12-14", "15-17"])]),
    ("m.kt", "class A {\n  class P {\n    fun go(): Int { return 1 }\n  }\n}\nclass B {\n  class P {\n    fun go(): Int { return 2 }\n  }\n}\nfun over(x: Int): Int {\n  return 1\n}\nfun over(x: String): Int {\n  return 2\n}\n",
        &[("A.P", &["2-4"]), ("B.P", &["7-9"]), ("B.P.go", &["8-8"]), ("over", &["11-13", "14-16"])]),
    ("m.swift", "struct A {\n  struct P {\n    func go() -> Int { return 1 }\n  }\n}\nstruct B {\n  struct P {\n    func go() -> Int { return 2 }\n  }\n}\n",
        &[("A.P", &["2-4"]), ("B.P", &["7-9"]), ("B.P.go", &["8-8"])]),
    ("m.rb", "module A\n  class P\n    def go\n      1\n    end\n  end\nend\nmodule B\n  class P\n    def go\n      2\n    end\n  end\nend\n",
        &[("A::P", &["2-6"]), ("B::P", &["9-13"]), ("A::P.go", &["3-5"]), ("B::P.go", &["10-12"])]),
    ("m.scala", "object A {\n  class P {\n    def go(): Int = 1\n  }\n}\nobject B {\n  class P {\n    def go(): Int = 2\n  }\n}\n",
        &[("A.P", &["2-4"]), ("B.P", &["7-9"]), ("B.P.go", &["8-8"])]),
    ("m.lua", "local function f()\n  local function inner()\n    return 1\n  end\n  return inner()\nend\nlocal function g()\n  local function inner()\n    return 2\n  end\n  return inner()\nend\n",
        &[("f.inner", &["2-4"]), ("g.inner", &["8-10"])]),
    ("m.rs", "struct X;\nimpl From<u8> for X {\n    fn from(_: u8) -> X {\n        X\n    }\n}\nimpl From<u16> for X {\n    fn from(_: u16) -> X {\n        X\n    }\n}\nmod a {\n    pub fn run() -> u8 {\n        1\n    }\n}\nmod b {\n    pub fn run() -> u8 {\n        2\n    }\n}\n",
        &[("X::from", &["3-5", "8-10"]), ("a::run", &["13-15"]), ("b::run", &["18-20"])]),
    ("m.ex", "defmodule M do\n  def f(0), do: 1\n  def f(n), do: n\nend\n", &[("f", &["2-3"])]),
    ("m.erl", "-module(m).\ng(0) -> 1;\ng(N) -> N.\n", &[("g", &["2-3"])]),
    ("m.hs", "module M where\nk 0 = 1\nk n = n\n", &[("k", &["2-3"])]),
];

struct Project {
    dir: tempfile::TempDir,
}

impl Project {
    fn new<'a>(files: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let project = Self { dir };
        std::fs::create_dir_all(project.root()).unwrap();
        for (file, source) in files {
            let path = project.root().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, source).unwrap();
        }
        for arguments in [&["init", "-q"][..], &["add", "-A"]] {
            let git = Command::new("git")
                .args(arguments)
                .current_dir(project.root())
                .status();
            assert!(git.unwrap().success());
        }
        project
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("p")
    }

    fn run(&self, arguments: &[&str]) -> (bool, String) {
        let output = Command::new(env!("CARGO_BIN_EXE_greppy"))
            .args(arguments)
            .current_dir(self.root())
            .env("GREPPY_STORE_DIR", self.dir.path().join("s"))
            .env("GREPPY_TEST_SKIP_INFERENCE", "1")
            .output()
            .unwrap();
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        (output.status.success(), text)
    }

    fn source(&self, file: &str) -> String {
        std::fs::read_to_string(self.root().join(file)).unwrap()
    }
}

#[test]
fn every_definition_of_a_name_can_be_read() {
    let mut wrong = Vec::new();
    for (file, source, symbols) in DEFINED {
        let project = Project::new([(*file, *source)]);
        for (symbol, lines) in *symbols {
            let (_, text) = project.run(&["read", symbol]);
            let start = format!("{file}:");
            let shown: Vec<_> = text
                .lines()
                .filter_map(|line| line.strip_prefix(&start)?.split_once("  "))
                .map(|(lines, _)| lines)
                .collect();
            if shown != *lines {
                wrong.push(format!("{file} {symbol}, lines {lines:?}: {text}"));
            }
            for name in [symbol.to_string(), format!("{file}::{symbol}")] {
                let (_, text) = project.run(&["search-symbol", &name]);
                let found = lines.iter().all(|lines| {
                    // A decorator stands before the line that is named.
                    let (first, last) = lines.split_once('-').unwrap();
                    let mut within = first.parse::<u32>().unwrap()..=last.parse().unwrap();
                    within.any(|line| text.contains(&format!("{file}:{line}  ")))
                });
                if !found {
                    wrong.push(format!("search-symbol {name}, lines {lines:?}: {text}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

const OVER: &str = "int over(int x) {\n  return 1;\n}\nint over(double x) {\n  return 2;\n}\nint user() {\n  return over(3);\n}\n";

#[test]
fn an_overload_is_changed_where_it_was_read() {
    let project = Project::new([("o.cpp", OVER)]);
    let (done, text) = project.run(&["replace", "over", "int over() {\n  return 9;\n}"]);
    assert!(!done && text.contains("over#2"), "{text}");
    assert_eq!(project.source("o.cpp"), OVER);

    let new = "int over(double x) {\n  return 22;\n}";
    let (done, text) = project.run(&["replace", "over#2", new]);
    assert!(done, "{text}");
    let changed = OVER.replace("return 2;", "return 22;");
    assert_eq!(project.source("o.cpp"), changed);

    let first = "int over(int x) {\n  return 11;\n}";
    let (done, text) = project.run(&["replace", "o.cpp::Function::over", first]);
    assert!(done, "{text}");
    let changed = changed.replace("return 1;", "return 11;");
    assert_eq!(project.source("o.cpp"), changed);

    let (done, text) = project.run(&["who-calls", "over"]);
    assert!(done && text.trim() == "o.cpp:8  user", "{text}");
    let (done, text) = project.run(&["rename", "over", "most"]);
    assert!(done, "{text}");
    assert_eq!(project.source("o.cpp"), changed.replace("over", "most"));
}

#[test]
fn a_new_name_is_for_one_definition() {
    let helper = "def helper():\n    return 1\n\ndef use():\n    return helper()\n";
    let models = DEFINED[0].1;
    let project = Project::new([("a.py", helper), ("b.py", helper), ("m.py", models)]);
    for name in ["helper", "wrapper", "Meta", "Meta.label"] {
        let (done, text) = project.run(&["rename", name, "other"]);
        assert!(!done && text.contains("2 definitions"), "{name}: {text}");
    }
    assert_eq!(project.source("a.py"), helper);
    assert_eq!(project.source("m.py"), models);
    let (done, text) = project.run(&["rename", "d2.wrapper", "other"]);
    assert!(done, "{text}");
    let (before, after) = models.split_once("def d2").unwrap();
    let (d2, after) = after.split_once("class Size").unwrap();
    let d2 = d2.replace("wrapper", "other");
    let renamed = format!("{before}def d2{d2}class Size{after}");
    assert_eq!(project.source("m.py"), renamed);
}

#[test]
fn a_type_is_told_apart_by_the_one_around_it() {
    let nested = "class Book:\n    class Meta:\n        def label(self):\n            return 1\n\nclass Author:\n    class Meta:\n        def label(self):\n            return 2\n\nclass Sub(Author.Meta):\n    def label(self):\n        return 3\n";
    let users = "from x import Author, Book\n\ndef a(m: Author.Meta):\n    return m.label()\n\ndef b(m: Book.Meta):\n    return m.label()\n\ndef c():\n    return Book.Meta()\n";
    let project = Project::new([("x.py", nested), ("y.py", users)]);
    for (symbol, callers) in [
        ("Author.Meta", &["x.py:11  <module>", "y.py:3  a"][..]),
        ("Book.Meta", &["y.py:6  b", "y.py:10  c"]),
        ("Author.Meta.label", &["y.py:4  a"]),
        ("Book.Meta.label", &["y.py:7  b"]),
    ] {
        let (_, text) = project.run(&["who-calls", symbol]);
        let mut shown: Vec<_> = text.lines().collect();
        shown.sort_by_key(|line| line.len());
        let mut callers = callers.to_vec();
        callers.sort_by_key(|line| line.len());
        assert_eq!(shown, callers, "{symbol}: {text}");
    }
    // `Sub` extends the `Meta` of `Author` and keeps the name with it.
    let (done, text) = project.run(&["rename", "Author.Meta.label", "title"]);
    assert!(done, "{text}");
    let renamed = nested
        .replace("label", "title")
        .replacen("title", "label", 1);
    assert_eq!(project.source("x.py"), renamed);
    assert_eq!(project.source("y.py"), users.replacen("label", "title", 1));
}

#[test]
fn a_rust_path_starts_in_the_module_around_it() {
    let library = "pub mod deep;\npub fn top() -> u8 { 1 }\nmod a {\n    pub fn run() -> u8 { 1 }\n    pub mod c {\n        pub fn far() -> u8 { super::run() + super::super::top() + self::near() }\n        pub fn near() -> u8 { 1 }\n    }\n    pub fn inner() -> u8 { c::near() }\n}\nmod b {\n    pub fn run() -> u8 { 2 }\n    pub fn own() -> u8 { run() + super::a::run() }\n    pub fn up() -> u8 { super::deep::leaf() + super::top() }\n}\n";
    let deep = "pub fn leaf() -> u8 { 1 }\npub struct S;\nimpl S { pub fn new() -> S { S } }\n#[cfg(test)]\nmod tests {\n    use super::*;\n    fn helper() {}\n    #[test]\n    fn t2() { helper(); super::leaf(); super::super::top(); super::S::new(); }\n}\n";
    let project = Project::new([
        (
            "Cargo.toml",
            "[package]\nname = \"k\"\nversion = \"0.1.0\"\n",
        ),
        ("src/lib.rs", library),
        ("src/deep.rs", deep),
    ]);
    for (symbol, callees) in [
        ("far", &["src/lib.rs:2", "src/lib.rs:4", "src/lib.rs:7"][..]),
        ("inner", &["src/lib.rs:7"]),
        ("own", &["src/lib.rs:4", "src/lib.rs:12"]),
        ("up", &["src/deep.rs:1", "src/lib.rs:2"]),
        (
            "t2",
            &[
                "src/lib.rs:2",
                "src/deep.rs:1",
                "src/deep.rs:3",
                "src/deep.rs:7",
            ],
        ),
    ] {
        let (_, text) = project.run(&["callees", symbol]);
        let shown: Vec<_> = text
            .lines()
            .filter_map(|line| line.split_once("  "))
            .map(|(place, _)| place)
            .collect();
        assert_eq!(shown, callees, "{symbol}: {text}");
    }
}
