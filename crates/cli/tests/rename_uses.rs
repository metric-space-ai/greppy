//! `rename` changes every use of what is meant, however the language writes it,
//! and nothing that only has the same name. What it cannot tell it reports.

use std::path::Path;
use std::process::Command;

fn greppy(root: &Path, store: &Path, args: &[&str]) -> (bool, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_greppy"))
        .args(args)
        .current_dir(root)
        .env("GREPPY_STORE_DIR", store)
        .env("GREPPY_TEST_SKIP_INFERENCE", "1")
        .output()
        .unwrap();
    let text = [output.stdout, output.stderr].concat();
    (
        output.status.success(),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

/// What `text` is before and after the renaming.
fn marked(text: &str) -> (String, String) {
    let (mut before, mut after) = (String::new(), String::new());
    for (index, part) in text.split(['‹', '›']).enumerate() {
        let is_place = index % 2 == 1;
        let (old, new) = match part.split_once('|').filter(|_| is_place) {
            Some(pair) => pair,
            None if is_place => (part, "Renamed"),
            None => (part, part),
        };
        before.push_str(old);
        after.push_str(new);
    }
    (before, after)
}

/// Renames `symbol`. In `files` the places that must change stand in `‹›`, with
/// what they become after a `|` if that is not the new name alone.
/// Returns what the command says.
fn rename(symbol: &str, files: &[(&str, &str)]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let (root, store) = (dir.path().join("repo"), dir.path().join("store"));
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, marked(text).0).unwrap();
    }
    std::fs::create_dir_all(&store).unwrap();
    let init = Command::new("git").args(["init", "-q"]).arg(&root).status();
    assert!(init.unwrap().success());
    greppy(&root, &store, &["index", "."]);
    let (_, said) = greppy(&root, &store, &["rename", symbol, "Renamed"]);
    for (path, text) in files {
        let expected = marked(text).1;
        let found = std::fs::read_to_string(root.join(path)).unwrap();
        assert_eq!(found, expected, "{path} after {symbol}: {said}");
    }
    said
}

#[test]
fn a_component_in_markup_and_a_type_with_arguments() {
    rename(
        "a.tsx::Card",
        &[
            ("a.tsx", "export function ‹Card›(p: any) { return <b/>; }\n"),
            ("z.tsx", "export function Card(p: any) { return <i/>; }\n"),
            (
                "use.tsx",
                "import { ‹Card› } from './a';\nexport function Page() {\n  return <div><‹Card› x={1}/>\n  <‹Card›>hi</‹Card›></div>;\n}\n",
            ),
        ],
    );
    // Exported at the end of the file, as itself and under another name.
    rename(
        "a.tsx::Card",
        &[
            (
                "a.tsx",
                "function ‹Card›() { return <b/>; }\nexport { ‹Card› };\n",
            ),
            (
                "z.tsx",
                "function Card() { return <i/>; }\nexport { Card };\n",
            ),
            (
                "use.tsx",
                "import { ‹Card› } from './a';\nexport const P = () => <‹Card›/>;\n",
            ),
        ],
    );
    rename(
        "a.ts::_void",
        &[
            (
                "a.ts",
                "function ‹_void›() {}\nexport { ‹_void› as void };\n",
            ),
            ("z.ts", "function _void() {}\nexport { _void as void };\n"),
        ],
    );
    rename(
        "a.ts::Box",
        &[
            ("a.ts", "export class ‹Box›<T> { v?: T }\n"),
            ("z.ts", "export class Box<T> { w?: T }\n"),
            (
                "use.ts",
                "import { ‹Box› } from './a';\nimport * as a from './a';\nexport function f(b: ‹Box›<string>): ‹Box›<number> { return new ‹Box›<number>(); }\nexport let q: a.‹Box›<string>;\n",
            ),
        ],
    );
}

#[test]
fn members_in_csharp_and_php_and_constants_in_ruby() {
    rename(
        "A.cs::A::Total",
        &[
            ("A.cs", "namespace N { public class A { public int ‹Total›() { return 1; } } }\n"),
            ("B.cs", "namespace N { public class B { public int Total() { return 2; } } }\n"),
            (
                "U.cs",
                "namespace N {\n class U {\n  int M(A a, B b) {\n   var x = a.‹Total›();\n   var y = a?.‹Total›();\n   return b.Total();\n  }\n }\n}\n",
            ),
        ],
    );
    rename(
        "A.cs::Item",
        &[
            ("A.cs", "namespace N { public class ‹Item› { public static int K = 1; } }\n"),
            ("B.cs", "namespace P { public class Item { } }\n"),
            (
                "U.cs",
                "namespace N {\n class U {\n  N.‹Item› one;\n  ‹Item› two = new ‹Item›();\n  int k = ‹Item›.K;\n }\n}\n",
            ),
        ],
    );
    rename(
        "A.php::A::total",
        &[
            ("A.php", "<?php\nclass A { public $total; public function ‹total›() { return $this->total; } }\n"),
            ("B.php", "<?php\nclass B { public function total() { return 2; } }\n"),
            (
                "U.php",
                "<?php\nfunction u(A $a, B $b) {\n  $total = $a->‹total›();\n  $a?->‹total›();\n  return $b->total();\n}\n",
            ),
        ],
    );
    rename(
        "a.rb::Item",
        &[
            ("a.rb", "module M\n  class ‹Item›\n  end\nend\n"),
            ("b.rb", "module P\n  class Item\n  end\nend\n"),
            (
                "u.rb",
                "require_relative 'a'\nx = M::‹Item›.new\ny = P::Item.new\n",
            ),
        ],
    );
}

#[test]
fn a_key_with_the_name_of_its_value_stays() {
    rename(
        "a.py::run",
        &[
            ("a.py", "def ‹run›(x=1):\n    pass\n"),
            ("b.py", "def run(x=1):\n    pass\n"),
            (
                "u.py",
                "import a\nfrom a import ‹run› as go\nimport b\na.‹run›(x=2)\ngo()\nb.run()\nd = dict(run=a.‹run›)\n",
            ),
        ],
    );
    rename(
        "a.js::run",
        &[
            ("a.js", "export function ‹run›() {}\n"),
            ("b.js", "export function run() {}\n"),
            (
                "u.js",
                "import { ‹run› } from './a';\nexport const t = { run: ‹run› };\n‹run›(t.run);\n",
            ),
        ],
    );
    rename(
        "src/a.rs::run",
        &[
            ("Cargo.toml", "[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            ("src/a.rs", "pub fn ‹run›() {}\n"),
            (
                "src/lib.rs",
                "pub mod a;\npub struct Task {\n    pub run: fn(),\n}\npub fn t() -> Task {\n    Task { run: a::‹run› }\n}\npub fn u(t: Task) {\n    (t.run)()\n}\n",
            ),
        ],
    );
}

const MANIFEST: (&str, &str) = (
    "Cargo.toml",
    "[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
);

#[test]
fn a_rust_name_on_every_line_that_the_graph_knows() {
    rename(
        "src/a.rs::Item",
        &[
            MANIFEST,
            ("src/lib.rs", "pub mod a;\npub mod b;\npub mod u;\npub use a::‹Item›;\n"),
            (
                "src/a.rs",
                "pub struct ‹Item› { pub n: u8 }\nimpl ‹Item› {\n    pub fn new() -> ‹Item› { ‹Item› { n: 1 } }\n}\n",
            ),
            ("src/b.rs", "pub struct Item;\n"),
            (
                "src/u.rs",
                "use crate::{\n    a,\n    a::‹Item›,\n    b,\n};\npub fn f(i: ‹Item›,\n    _: b::Item,\n) -> ‹Item› {\n    let ‹Item› { n } = i;\n    crate::a::‹Item› { n }\n}\n",
            ),
        ],
    );
    // Calls from a module of tests, and two of them on a line.
    rename(
        "src/lib.rs::half",
        &[
            MANIFEST,
            (
                "src/lib.rs",
                "pub fn ‹half›(n: u8) -> u8 { n / 2 }\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn t() {\n        assert_eq!(‹half›(4), 2);\n        assert_eq!(‹half›(4), ‹half›(5));\n    }\n}\n",
            ),
        ],
    );
    rename(
        "src/lib.rs::Pair::sum",
        &[
            MANIFEST,
            (
                "src/lib.rs",
                "pub struct Pair(u8);\nimpl Pair {\n    pub fn ‹sum›(&self) -> u8 { self.0 }\n}\npub fn same(a: &Pair, b: &Pair) -> bool { a.‹sum›() == b.‹sum›() }\n",
            ),
        ],
    );
}

#[test]
fn a_rust_name_of_unknown_meaning_is_named_and_nothing_written() {
    let source = "pub struct Pair(u8);\nimpl Pair {\n    pub fn sum(&self) -> u8 { self.0 }\n}\npub fn f(a: &Pair) -> u8 { a.sum() }\npub fn g() { ext::make().lock().sum(); }\n";
    let said = rename("src/lib.rs::Pair::sum", &[MANIFEST, ("src/lib.rs", source)]);
    assert!(said.contains("src/lib.rs:6"), "{said}");
    assert!(said.contains("nothing written"), "{said}");
}

#[test]
fn a_rust_name_that_the_standard_library_has_too() {
    rename(
        "src/lib.rs::channel",
        &[
            MANIFEST,
            (
                "src/lib.rs",
                "pub mod a;\npub mod b;\nuse std::sync::mpsc;\npub fn ‹channel›() {}\npub fn f() {\n    let _ = mpsc::channel::<u8>();\n    let _ = std::sync::mpsc::channel::<u8>();\n    let _ = ::std::sync::mpsc::channel::<u8>();\n    drop(vec![mpsc::channel::<u8>()]);\n    ‹channel›();\n}\n",
            ),
            (
                "src/a.rs",
                "use std::sync::{mpsc::{channel, Sender}, mpsc as pipe};\npub fn g() -> Sender<u8> {\n    let _ = pipe::channel::<u8>();\n    crate::‹channel›();\n    channel().0\n}\n",
            ),
            (
                "src/b.rs",
                "use super::*;\nmod inner {\n    pub fn h() {\n        use std::sync::mpsc;\n        let _ = mpsc::channel::<u8>();\n    }\n}\npub fn i() { ‹channel›(); }\n",
            ),
        ],
    );
    // What a glob import brings along may be ours.
    for source in [
        "pub fn channel() {}\nmod a {\n    use std::sync::mpsc;\n    fn f() {\n        use ext::*;\n        let _ = mpsc::channel();\n    }\n}\n",
        "pub fn channel() {}\nmod a {\n    use ext::mpsc;\n    fn f() { let _ = mpsc::channel(); }\n}\n",
    ] {
        let said = rename("src/lib.rs::channel", &[MANIFEST, ("src/lib.rs", source)]);
        assert!(said.contains("nothing written"), "{said}");
    }
}

#[test]
fn a_rust_type_that_paths_begin_with() {
    let user = |before: &str, after: &str| {
        format!(
            "use crate::rt::‹Handle›;\n{before}pub fn spawn() -> u32 {{\n    let handle = ‹Handle›::new();\n    let all = Vec::<‹Handle›>::new();\n    let one = <‹Handle› as Default>::default();\n    all.len() as u32 + one.run() + handle.run() + Some(1).map(‹Handle›::of).unwrap().run()\n}}\n{after}"
        )
    };
    let rt = "#[derive(Default)]\npub struct ‹Handle› {\n    size: u32,\n}\nimpl ‹Handle› {\n    pub fn new() -> Self {\n        ‹Handle› { size: 1 }\n    }\n    pub fn of(size: u32) -> Self {\n        Self { size }\n    }\n    pub fn run(&self) -> u32 {\n        self.size\n    }\n}\n";
    let other = "pub struct Handle;\nimpl Handle {\n    pub fn new() -> Self {\n        Handle\n    }\n}\npub fn f<Handle: Default>() -> Handle {\n    Handle::default()\n}\npub fn g() {\n    Handle::new();\n    super::other::Handle::new();\n}\n";
    for (before, after) in [("", ""), ("cfg_rt! {\n", "}\n")] {
        rename(
            "src/rt.rs::Handle",
            &[
                MANIFEST,
                (
                    "src/lib.rs",
                    "pub mod rt;\npub mod task;\npub mod other;\npub fn start() -> u32 {\n    crate::rt::‹Handle›::new().run()\n}\n",
                ),
                ("src/rt.rs", rt),
                ("src/task.rs", &user(before, after)),
                ("src/other.rs", other),
            ],
        );
    }
}

#[test]
fn a_rust_name_that_other_crates_have_too() {
    let manifest = "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nfutures-util = \"0.3\"\n[dev-dependencies]\nother = { version = \"1\" }\n";
    let user = "use crate::task::{\n    all,\n    ‹spawn›,\n};\nuse crate::worker::{\n    one,\n    Kind,\n};\nuse other::thread;\npub fn start(mut command: std::process::Command) -> u32 {\n    futures_util::spawn();\n    thread::spawn();\n    command.spawn().unwrap();\n    match Kind::spawn {\n        Kind::spawn => all() + one(),\n        kind if ‹spawn›() == 1 => ‹spawn›(),\n    }\n}\n";
    let worker = "#[allow(non_camel_case_types)]\npub enum Kind {\n    spawn,\n}\npub fn one() -> u32 {\n    1\n}\npub fn spawn() {}\n";
    let third = "use crate::worker::{\n    one,\n    spawn,\n};\npub fn both() {\n    spawn();\n    crate::task::‹spawn›();\n    one();\n}\n";
    rename(
        "src/task.rs::spawn",
        &[
            ("Cargo.toml", manifest),
            (
                "src/lib.rs",
                "pub mod task;\npub mod third;\npub mod user;\npub mod worker;\n",
            ),
            (
                "src/task.rs",
                "pub fn ‹spawn›() -> u32 {\n    1\n}\npub fn all() -> u32 {\n    ‹spawn›()\n}\n",
            ),
            ("src/user.rs", user),
            ("src/worker.rs", worker),
            ("src/third.rs", third),
        ],
    );
}

#[test]
fn rust_items_within_a_macro() {
    let lib = "#[macro_use]\nmod macros;\npub mod task;\ncfg_rt! {\n    pub mod rt;\n    pub use task::spawn;\n}\npub fn start() -> u32 {\n    task::spawn(1) + spawn(2)\n}\n";
    let macros = "macro_rules! cfg_rt {\n    ($($item:item)*) => { $($item)* }\n}\n";
    let task = "cfg_rt! {\n    pub fn spawn(size: u32) -> u32 {\n        inner(size)\n    }\n    fn inner(size: u32) -> u32 {\n        size\n    }\n}\n";
    let rt = "pub struct Sleep {\n    size: u32,\n}\nimpl Sleep {\n    cfg_rt! {\n        pub fn size(&self) -> u32 {\n            self.size\n        }\n    }\n}\n";
    let named = |text: &str, name: &str| text.replace(name, &format!("‹{name}›"));
    for (symbol, name) in [
        ("src/task.rs::spawn", "spawn"),
        ("inner", "inner"),
        ("cfg_rt", "cfg_rt"),
    ] {
        let texts = [lib, macros, task, rt].map(|text| named(text, name));
        let [lib, macros, task, rt] = &texts;
        rename(
            symbol,
            &[
                MANIFEST,
                ("src/lib.rs", lib),
                ("src/macros.rs", macros),
                ("src/task.rs", task),
                ("src/rt.rs", rt),
            ],
        );
    }
}

#[test]
fn a_member_that_the_parser_saw_no_call_of_is_reported() {
    let said = rename(
        "A.scala::Item::total",
        &[
            ("A.scala", "package a\nclass Item { def ‹total›: Int = 1 }\n"),
            ("B.scala", "package b\nclass Other { def total: Int = 2 }\n"),
            (
                "U.scala",
                "package c\nimport a.Item\nobject U {\n  def f(i: Item): Int = {\n    i.‹total›\n  }\n  def g(u: Unknown) = {\n    u.total\n  }\n}\n",
            ),
        ],
    );
    assert!(!said.contains("U.scala:5,"), "{said}");
    assert!(said.contains("proven: U.scala:8"), "{said}");
}

#[test]
fn a_name_in_an_import_over_several_lines() {
    let ts = "export class ‹Item› {}\nexport class Two {}\n";
    let other = "export class Item {}\n";
    rename(
        "a.ts::Item",
        &[
            ("a.ts", ts),
            ("b.ts", other),
            ("u.ts", "import {\n  Two,\n  type ‹Item›,\n} from './a';\nexport function f(i: ‹Item›, t: Two) {}\n"),
            ("v.ts", "import {\n  ‹Item› as It,\n} from './a';\nexport function g(i: It) {}\n"),
            ("w.js", "const {\n  Two,\n  ‹Item›,\n} = require('./a');\nnew ‹Item›();\n"),
        ],
    );
    rename(
        "a.py::Item",
        &[
            ("a.py", "class ‹Item›: pass\nclass Two: pass\n"),
            ("b.py", "class Item: pass\n"),
            (
                "u.py",
                "from a import (\n    Two,\n    ‹Item›,\n)\nx = ‹Item›()\n",
            ),
        ],
    );
    rename(
        "a.scala::Item",
        &[
            ("a.scala", "package a\nclass ‹Item›\nclass Two\n"),
            ("b.scala", "package b\nclass Item\n"),
            (
                "u.scala",
                "package u\nimport a.{\n  Two,\n  ‹Item›\n}\nclass U(x: ‹Item›)\n",
            ),
        ],
    );
    rename(
        "a.php::Item",
        &[
            (
                "a.php",
                "<?php\nnamespace A;\nclass ‹Item› {}\nclass Two {}\n",
            ),
            ("b.php", "<?php\nnamespace B;\nclass Item {}\n"),
            (
                "u.php",
                "<?php\nnamespace U;\nuse A\\{\n  Two,\n  ‹Item›\n};\nfunction f(‹Item› $x) {}\n",
            ),
        ],
    );
}

/// A field in the languages that name it only with its owner, and a Java method
/// beside a field of its name.
#[test]
fn a_field_is_renamed_where_it_is_read_and_set() {
    rename(
        "a.go::S.Size",
        &[
            ("a.go", "package a\ntype S struct {\n\t‹Size› int\n}\ntype Low struct {\n\tSize int\n}\n"),
            ("b.go", "package a\nfunc f(s S, low Low) int {\n\tx := S{‹Size›: 2}\n\ty := low.Size\n\treturn s.‹Size› + x.‹Size› + y\n}\n"),
        ],
    );
    rename(
        "a.ts::P.size",
        &[
            ("a.ts", "export interface P { ‹size›: number }\nexport interface Low { size: number }\n"),
            ("b.ts", "import { P, Low } from './a';\nexport function f(p: P, low: Low) {\n  const x = low.size;\n  return p.‹size› + x;\n}\n"),
        ],
    );
    rename(
        "A.java::A::lenient",
        &[
            ("A.java", "class A {\n  boolean lenient;\n  A ‹lenient›() {\n    lenient = true;\n    return this;\n  }\n}\n"),
            ("B.java", "class B {\n  void f(A a) {\n    a.‹lenient›();\n  }\n  boolean g(A a) {\n    return a.lenient;\n  }\n}\n"),
        ],
    );
}

/// The text that `rename` starts from has `size` for `‹size›` and `{ size }` for
/// `{ ‹size›: size }`.
#[test]
fn a_parameter_or_variable_with_the_name_of_a_field_stays() {
    let files = [
        ("a.java", "class A {\n  int ‹size›;\n  A(int size) {\n    this.‹size› = size;\n  }\n  int get() {\n    return ‹size›;\n  }\n  int low() {\n    int size = 3;\n    return size;\n  }\n  void set(int size) {\n    this.‹size› = size;\n  }\n}\n"),
        ("a.cpp", "struct A {\n  int ‹size›;\n  A(int size) {\n    this->‹size› = size;\n  }\n  int get() {\n    return ‹size›;\n  }\n  int low() {\n    int size = 3;\n    return size;\n  }\n  int out(int size);\n};\nint A::out(int size) {\n  return size;\n}\nint fr(int size) {\n  return size;\n}\n"),
        ("a.cs", "class A {\n  int ‹size›;\n  A(int size) {\n    this.‹size› = size;\n  }\n  int Get() {\n    return ‹size›;\n  }\n  int Low() {\n    int size = 3;\n    return size;\n  }\n}\n"),
        ("a.kt", "class A {\n  var ‹size›: Int = 1\n  fun set(size: Int) {\n    this.‹size› = size\n  }\n  fun get(): Int {\n    return ‹size›\n  }\n  fun low(): Int {\n    val size = 3\n    return size\n  }\n}\nfun fr(size: Int): Int {\n  return size\n}\n"),
        ("a.swift", "class A {\n  var ‹size›: Int\n  init(size: Int) {\n    self.‹size› = size\n  }\n  func get() -> Int {\n    return ‹size›\n  }\n  func low() -> Int {\n    let size = 3\n    return size\n  }\n}\nfunc fr(size: Int) -> Int {\n  return size\n}\n"),
        ("a.dart", "class A {\n  int ‹size› = 0;\n  void set(int size) {\n    this.‹size› = size;\n  }\n  int get() {\n    return ‹size›;\n  }\n  int low() {\n    int size = 3;\n    return size;\n  }\n}\nint fr(int size) {\n  return size;\n}\n"),
        ("a.scala", "class A {\n  var ‹size›: Int = 1\n  def set(size: Int) = {\n    this.‹size› = size\n  }\n  def get: Int = {\n    ‹size›\n  }\n  def low: Int = {\n    val size = 3\n    size\n  }\n}\nobject B {\n  def fr(size: Int) =\n    size\n}\n"),
        ("a.groovy", "class A {\n  int ‹size›\n  void set(int size) {\n    this.‹size› = size\n  }\n  int get() {\n    return ‹size›\n  }\n}\n"),
        ("a.kt", "class A(val ‹size›: Int)\nfun fr(size: Int): Int {\n  return size\n}\nfun x() {\n  val a = A(‹size› = 1)\n  fr(size = 2)\n  val size = a.‹size›\n  fr(size)\n}\n"),
        ("a.swift", "class A {\n  var ‹size›: Int\n  init(size: Int) { self.‹size› = size }\n}\nfunc fr(size: Int) -> Int {\n  return size\n}\nfunc x() {\n  let a = A(size: 1)\n  _ = fr(size: 2)\n  _ = a.‹size›\n}\n"),
        ("a.py", "class A:\n    ‹size›: int = 1\n\ndef fr(size):\n    return size\n\ndef x():\n    a = A(‹size›=1)\n    fr(size=2)\n    size = a.‹size›\n    return size\n"),
        ("g.py", "‹size› = 1\n\ndef up():\n    global ‹size›\n    ‹size› = 2\n\ndef fr(size):\n    return size\n\ndef x():\n    fr(size=2)\n    return ‹size›\n"),
        ("a.ts", "interface A {\n  ‹size›: number;\n}\nfunction fr({ ‹size›: size }: A) {\n  return size;\n}\nfunction mk(): A {\n  const size = 3;\n  return { ‹size›: size };\n}\n"),
        ("a.rs", "struct A {\n    ‹size›: u32,\n}\nfn mk(size: u32) -> A {\n    A { ‹size›: size }\n}\nfn fr(a: &A) -> u32 {\n    let size = a.‹size›;\n    println!(\"{}\", a.‹size›);\n    println!(\"{}\", size);\n    size\n}\nfn pa(a: A) -> u32 {\n    let A { ‹size›: size } = a;\n    size\n}\n"),
        ("a.go", "package a\n\ntype A struct {\n\t‹size› int\n}\n\nfunc (a *A) Set(size int) {\n\ta.‹size› = size\n}\n\nfunc mk(length int) A {\n\treturn A{‹size›: length}\n}\n"),
        ("a.c", "struct A {\n  int ‹size›;\n};\nvoid set(struct A *a, int size) {\n  a->‹size› = size;\n}\nint fr(int size) {\n  return size;\n}\n"),
        ("a.cpp", "struct A {\n  int ‹size›;\n  A(int size) : ‹size›(size) {}\n  int get() const { return ‹size›; }\n};\n"),
        ("a.cs", "class A {\n  int ‹size›;\n  void Set(int size) { this.‹size› = size; }\n  void X() {\n    Set(size: 3);\n    var a = new A { ‹size› = 1 };\n  }\n}\n"),
        ("a.dart", "class A {\n  int ‹size›;\n  A({this.‹size› = 0});\n  int fr({int size = 1}) => size;\n  int x() {\n    A(‹size›: 1);\n    return fr(size: 2);\n  }\n}\n"),
        ("a.php", "<?php\nclass A {\n  public $‹size›;\n  function set($size) {\n    $this->‹size› = $size;\n  }\n  function low() {\n    $size = 3;\n    return $size;\n  }\n}\n"),
        ("a.ts", "class A {\n  ‹size›: number;\n  constructor(size: number) {\n    this.‹size› = size;\n  }\n  low() {\n    const size = 3;\n    return size;\n  }\n}\n"),
        ("a.py", "class A:\n    ‹size› = 1\n    def set(self, size):\n        self.‹size› = size\n    def low(self):\n        size = 3\n        return size\n"),
    ];
    for (file, text) in files {
        let short = text.replace("‹size›: size", "size");
        let short = short.replace(['‹', '›'], "");
        let expected = text.replace("‹size›", "Renamed");
        let dir = tempfile::tempdir().unwrap();
        let (root, store) = (dir.path().join("repo"), dir.path().join("store"));
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(root.join(file), &short).unwrap();
        greppy(&root, &store, &["index", "."]);
        let symbol = if file == "g.py" { "size" } else { "A.size" };
        let (_, said) = greppy(&root, &store, &["rename", symbol, "Renamed"]);
        let found = std::fs::read_to_string(root.join(file)).unwrap();
        assert_eq!(found, expected, "{file}: {said}");
    }
}

/// What a function binds is meant from there on and to the end of its block.
#[test]
fn a_variable_hides_a_name_only_where_it_is_bound() {
    rename("a.py::run", &[("a.py", "def ‹run›(x):\n    return x\n\ndef f(run):\n    return run(1)\n\ndef g():\n    run = 3\n    return run\n\ndef h():\n    f(run=‹run›)\n    return ‹run›(2)\n"), ("b.py", "from a import ‹run›\n\ndef k(run=1):\n    return run\n\ndef m():\n    k(run=2)\n    return ‹run›(3)\n")]);
    rename("a.js::run", &[("a.js", "export function ‹run›(x) {\n  return x;\n}\nexport function f(run) {\n  return run(1);\n}\nexport const g = (run) => run + 1;\nexport function h() {\n  const { run } = f(1);\n  return { run };\n}\n")]);
    rename("a.js::Box", &[("a.js", "export class ‹Box› {}\nexport function f(Box) {\n  return new Box();\n}\nexport function h() {\n  return new ‹Box›();\n}\n")]);
    rename("A.run", &[("A.java", "class A {\n  int ‹run›() { return 1; }\n  int f(int run) { return run + ‹run›(); }\n  int g() { int run = ‹run›(); return run; }\n}\n")]);
    rename("a.kt::run2", &[("a.kt", "fun ‹run2›(x: Int): Int = x\nfun f(run2: Int): Int = run2\nfun g(): Int {\n  val run2 = ‹run2›(1)\n  return f(run2 = run2)\n}\n")]);
    rename("a.go::run", &[("a.go", "package a\n\nfunc ‹run›(x int) int { return x }\n\nfunc f(run int) int { return run }\n\nfunc g() int {\n\ty := ‹run›(2)\n\trun := 3\n\treturn run + y\n}\n")]);
    rename("A.run", &[("a.rb", "class A\n  def ‹run›\n    1\n  end\n\n  def f(run)\n    run + 1\n  end\n\n  def g\n    ‹run›()\n  end\nend\n")]);
    rename("a.php::run", &[("a.php", "<?php\nfunction ‹run›($x) { return $x; }\nfunction f($run) { return $run; }\nfunction g() { return ‹run›(1); }\n")]);
    rename("a.swift::run", &[("a.swift", "func ‹run›(_ x: Int) -> Int { return x }\nfunc f(run: Int) -> Int { return run }\nfunc g() -> Int {\n  return f(run: ‹run›(1))\n}\n")]);
    rename("A.Limit", &[("a.cs", "class A {\n  const int ‹Limit› = 3;\n  int F(int Limit) { return Limit; }\n  int G() { return F(Limit: ‹Limit›); }\n}\nclass B { int H() { return A.‹Limit›; } }\n")]);
    rename("a.c::run", &[("a.c", "int ‹run›(int x) { return x; }\nint f(int run) { return run; }\nint g(void) { return f(‹run›(1)); }\n")]);
    rename("a.cpp::run", &[("a.cpp", "int ‹run›(int x) { return x; }\nint f(int run) { return run; }\nint g() { int y = ‹run›(1); int run = y; return run; }\n")]);
    rename("a.rs::run", &[("a.rs", "fn ‹run›(x: u8) -> u8 {\n    x\n}\nfn f(run: u8) -> u8 {\n    run\n}\nfn g() -> u8 {\n    f(‹run›(1))\n}\n")]);
    rename("A.run", &[("a.scala", "object A {\n  def ‹run›(x: Int): Int = x\n  def f(run: Int): Int = run\n  def g: Int = f(run = ‹run›(1))\n}\n")]);
    rename("a.lua::run", &[("a.lua", "function ‹run›(x)\n  return x\nend\nfunction f(run)\n  return run\nend\nfunction g()\n  return f(‹run›(1))\nend\n")]);
    rename("A.size", &[("a.ts", "export interface A {\n  ‹size›: number;\n}\n"), ("b.ts", "import { A } from './a';\nexport function f(a: A, size: number) {\n  return a.‹size› + size;\n}\nexport function g(size: number) {\n  return size;\n}\n"), ("c.ts", "export function k(size: number) {\n  return size;\n}\n")]);
    rename(
        "A.size",
        &[
            ("a.py", "class A:\n    ‹size› = 1\n"),
            (
                "b.py",
                "from a import A\n\ndef f(size):\n    return A().‹size› + size\n",
            ),
            (
                "c.py",
                "def k(size):\n    return size\n\ndef m():\n    return k(size=1)\n",
            ),
        ],
    );
    rename("a.go::run", &[("a.go", "package a\n\nfunc ‹run›(x int) []int { return nil }\n\nfunc g() int {\n\tfor _, run := range ‹run›(2) {\n\t\tprintln(run)\n\t}\n\tfor run := 0; run < 3; run++ {\n\t\tprintln(run)\n\t}\n\tif run := ‹run›(1); run != nil {\n\t\tprintln(run)\n\t}\n\tx := ‹run›(3)\n\treturn len(x)\n}\n")]);
    rename("a.kt::run2", &[("a.kt", "fun ‹run2›(x: Int): List<Int> = listOf(x)\nfun g(): Int {\n  for (run2 in ‹run2›(1)) {\n    println(run2)\n  }\n  if (true) {\n    val run2 = 3\n    println(run2)\n  }\n  return ‹run2›(2).size\n}\n")]);
    rename("a.cpp::run", &[("a.cpp", "int ‹run›(int x) { return x; }\nint g() {\n  for (int run = 0; run < 3; run++) {\n    f(run);\n  }\n  {\n    int run = 2;\n    f(run);\n  }\n  return ‹run›(1);\n}\n")]);
    rename("A.size", &[("A.java", "class A {\n  int ‹size›;\n  int f() {\n    for (int size : list) {\n      g(size);\n    }\n    try (R size = open()) {\n      g(size);\n    } catch (E size) {\n      g(size);\n    }\n    return ‹size›;\n  }\n}\n")]);
    rename("A.size", &[("a.cs", "class A {\n  int ‹size›;\n  int F(object o) {\n    foreach (var size in list) {\n      G(size);\n    }\n    if (o is int size) {\n      G(size);\n    }\n    return 1;\n  }\n  int H() { return ‹size›; }\n}\n")]);
    rename("A.size", &[("a.swift", "class A {\n  var ‹size›: Int = 1\n  func f() -> Int {\n    for size in [1] {\n      g(size)\n    }\n    guard let size = h(‹size›) else { return 1 }\n    if let size = h(size), size > 1 {\n      g(size)\n    }\n    return size\n  }\n  func k() -> Int {\n    return ‹size›\n  }\n}\n")]);
    rename("A.size", &[("a.rs", "struct A {\n    ‹size›: Option<u8>,\n}\nfn f(a: A) {\n    for size in 0..3 {\n        g(size);\n    }\n    if let Some(size) = a.‹size› {\n        g(size);\n    } else {\n        g(a.‹size›);\n    }\n    match a.‹size› {\n        Some(size) => g(size),\n        None => {}\n    }\n}\n")]);
    rename("a.rs::run", &[("a.rs", "fn ‹run›(x: u8) -> u8 {\n    x\n}\nfn g() -> u8 {\n    let run = ‹run›(1);\n    println!(\"{}\", run);\n    run + 1\n}\n")]);
    rename("A.size", &[("a.scala", "class A {\n  var ‹size›: Int = 1\n  def f: Int = {\n    for (size <- List(1)) {\n      println(size)\n    }\n    x match {\n      case size: Int => size\n    }\n    this.‹size›\n  }\n  def g: Int = ‹size›\n}\n")]);
    rename("A.size", &[("a.dart", "class A {\n  int ‹size› = 0;\n  int f() {\n    for (var size in [1]) {\n      print(size);\n    }\n    for (int size = 0; size < 3; size++) {\n      print(size);\n    }\n    return ‹size›;\n  }\n}\n")]);
    rename("a.js::run", &[("a.js", "export function ‹run›(x) {\n  return x;\n}\nexport function h() {\n  for (const run of [1]) {\n    g(run);\n  }\n  return ‹run›(2);\n}\n")]);
    rename("a.js::run", &[("a.js", "export function ‹run›(x) {\n  return x;\n}\nexport function h() {\n  if (x) {\n    let run = 3;\n    g(run);\n  }\n  try {\n  } catch (run) {\n    g(run);\n  }\n  return ‹run›(2);\n}\n")]);
    rename("A.size", &[("a.swift", "class A {\n  var ‹size›: Int = 1\n  func f() {\n    if let size = h(‹size›), size > 1 {\n      g(size)\n    } else {\n      g(‹size›)\n    }\n    while let size = h(‹size›) {\n      g(size)\n    }\n    g(‹size›)\n  }\n}\n")]);
}

#[test]
fn a_name_that_is_exported_under_another() {
    rename(
        "low.ts::_slug",
        &[
            ("low.ts", "export function ‹_slug›() {}\nexport function _trim() {}\n"),
            ("index.ts", "export * from \"./low.js\";\n"),
            (
                "checks.ts",
                "export {\n  _trim as trim,\n  ‹_slug› as slug,\n} from \"./index.js\";\n",
            ),
            (
                "use.ts",
                "import * as checks from \"./checks.js\";\nexport function slug() {\n  return checks.slug();\n}\n",
            ),
        ],
    );
}

#[test]
fn a_variable_that_is_called() {
    rename(
        "s.ts::useStore",
        &[
            ("s.ts", "export const ‹useStore› = create(1);\nfunction own() {\n  ‹useStore›();\n}\n"),
            (
                "b.ts",
                "import { ‹useStore› } from \"./s\";\nexport const f = () => ‹useStore›((s) => s.a);\n",
            ),
            ("c.ts", "function g(useStore: any) {\n  useStore();\n}\n"),
        ],
    );
}

/// Attributes without a declaration, and fields that a subclass sets anew.
#[test]
fn an_attribute_that_an_assignment_defines() {
    rename(
        "Box.size",
        &[
            ("a.py", "class Box:\n    def __init__(self, size, other):\n        self.‹size› = size\n        self.width = other.width\n\n    def grow(self):\n        self.‹size› += 1\n\n\ndef f(box: Box, size):\n    print(size)\n    return box.‹size›\n"),
            ("b.py", "from a import Box\n\n\nclass Low(Box):\n    def __init__(self):\n        self.‹size› = 2\n\n\nclass Pen:\n    def __init__(self):\n        self.size = 3\n\n\ndef g(low: Low, pen: Pen):\n    print(low.‹size›)\n    return pen.size\n"),
        ],
    );
    rename(
        "Cup.lid",
        &[("c.js", "class Cup {\n  constructor(lid) {\n    this.‹lid› = lid;\n  }\n  open() {\n    return this.‹lid›;\n  }\n}\n")],
    );
    rename(
        "Cup.lid",
        &[("c.ts", "export class Cup {\n  ‹lid› = 1;\n}\nexport class Mug extends Cup {\n  ‹lid› = 2;\n  f() {\n    return this.‹lid›;\n  }\n}\nexport function f(a: Cup, b: Mug) {\n  return [a.‹lid›, b.‹lid›];\n}\n")],
    );
}

#[test]
fn a_type_that_an_import_only_passes_through() {
    rename(
        "Outer",
        &[
            ("p/Outer.java", "package p;\npublic class ‹Outer› {\n  public static class Inner {}\n  public enum Kind { ONE }\n  public static int go() { return 1; }\n}\n"),
            ("p/q/Use.java", "package p.q;\nimport p.‹Outer›.Inner;\nimport static p.‹Outer›.go;\nimport static p.‹Outer›.Kind.ONE;\nclass Use {\n  Inner a;\n  int x = go();\n}\n"),
        ],
    );
    rename(
        "ONE",
        &[
            ("p/Outer.java", "package p;\npublic class Outer {\n  public enum Kind { ‹ONE› }\n}\n"),
            ("p/q/Use.java", "package p.q;\nimport static p.Outer.Kind.‹ONE›;\nclass Use {\n  Object a = ‹ONE›;\n}\n"),
        ],
    );
    rename(
        "Shell",
        &[
            ("a.kt", "package k\nclass ‹Shell› {\n  class Nut\n  companion object { fun go() = 1 }\n}\n"),
            ("b.kt", "package u\nimport k.‹Shell›.Nut\nimport k.‹Shell›.Companion.go\nfun f(a: Nut) = go()\n"),
        ],
    );
}

/// `interface Box` and `const Box` of one file are one `Box`.
#[test]
fn a_type_and_a_value_of_one_name() {
    rename(
        "s.ts::Box",
        &[
            ("s.ts", "export interface ‹Box› {\n  a: number;\n}\nexport const ‹Box›: Make<‹Box›> = make(\"Box\");\nexport function box(): ‹Box› {\n  return new ‹Box›();\n}\n"),
            ("e.ts", "export * from \"./s.js\";\n"),
            ("t.ts", "import * as z from \"./e.js\";\nimport { ‹Box› } from \"./e.js\";\nconst a: z.‹Box› = z.box();\nconst b = new z.‹Box›();\ntype T = ‹Box›;\n"),
            ("v3.ts", "export class Box {}\n"),
        ],
    );
}

/// Places that say less or more than the name.
#[test]
fn what_names_it_in_another_way() {
    rename(
        "a.py::run",
        &[
            ("a.py", "__all__ = [\"‹run›\", \"other\"]\n\n\ndef ‹run›():\n    return \"run\"\n\n\ndef other():\n    pass\n"),
            ("b.py", "from a import ‹run›\n\n__all__ = (\"‹run›\",) + (\"x\",)\n__all__ += [\"‹run›\"]\n__all__.append(\"‹run›\")\n"),
            ("c.py", "from a import ‹run› as go\n\n__all__ = [\"go\", \"run\"]\n"),
        ],
    );
    rename(
        "TagAttribute",
        &[("a.cs", "namespace N {\n  public class ‹TagAttribute› : System.Attribute {}\n  [‹Tag›]\n  class C { [N.‹Tag›] int x; [‹TagAttribute›] int y; int Tag; }\n}\n")],
    );
    rename(
        "App.Lid",
        &[
            ("a.ex", "defmodule App.‹Lid› do\n  def open(x), do: x\nend\n"),
            ("b.ex", "defmodule App.B do\n  alias App.‹Lid›\n  def f(x), do: ‹Lid›.open(%‹Lid›{a: x})\nend\n"),
            ("c.ex", "defmodule App.C do\n  alias App.{‹Lid›, Box}\n  def f(x), do: ‹Lid›.open(x)\nend\n"),
            ("d.ex", "defmodule App.D do\n  alias App.‹Lid›, as: L\n  def f(x), do: L.open(x) + Lid.open(x) + App.‹Lid›.open(x)\nend\n"),
            ("e.ex", "defmodule App.E do\n  alias Other.Lid\n  def f(x), do: Lid.open(x)\nend\n"),
        ],
    );
}

#[test]
fn an_attribute_in_ruby() {
    rename(
        "Cup.@hot",
        &[("a.rb", "class Cup\n  def initialize\n    @‹hot› = 1\n  end\n\n  def cool\n    @‹hot› -= 1\n  end\nend\nclass Mug\n  def f\n    @hot\n  end\nend\n")],
    );
    // `attr_reader` ties the attribute to a method of its name.
    let text = "class Cup\n  attr_reader :rim\n  def initialize(rim)\n    @rim = rim\n  end\nend\n";
    for symbol in ["Cup.@rim", "Cup.rim"] {
        let said = rename(symbol, &[("a.rb", text)]);
        assert!(said.contains("attr_reader :rim"), "{said}");
    }
}

/// `a.size + b.size`, where only `a` is of the type.
#[test]
fn one_of_several_in_a_line() {
    for (symbol, file, text) in [
        ("Box.size", "a.py", "class Box:\n    def __init__(self):\n        self.‹size› = 1\n\n\ndef f(arr, box: Box):\n    return arr.size + box.‹size› + len(size=1)\n"),
        ("Hat.fit", "a.py", "class Hat:\n    def ‹fit›(self):\n        return 1\n\n\ndef f(a: Hat, b):\n    return a.‹fit›() + b.fit()\n"),
        ("Cup.lid", "a.ts", "export class Cup {\n  ‹lid› = 1;\n}\nexport function f(a: any, b: Cup, c: HTMLElement) {\n  return a.lid + b.‹lid› + c.lid;\n}\n"),
        ("Cat.purr", "a.ts", "class Cat { ‹purr›() { return 1; } }\nclass Dog { purr() { return 1; } }\nfunction f(a: Cat, b: Dog, c: any) { return a.‹purr›() + b.purr() + c.purr() + a.‹purr›(); }\n"),
        ("Jar.top", "a.go", "package c\n\ntype Jar struct{ ‹top› int }\n\nfunc f(j Jar, x other.T) int { return j.‹top› + x.top }\n"),
        ("Tin.rim", "A.java", "class Tin {\n  int ‹rim›;\n  int f(Tin t, Other o) { return t.‹rim› + o.rim + o.x().rim; }\n}\n"),
        ("Lamp.glow", "a.kt", "class Lamp(val ‹glow›: Int) { fun dim() = 1 }\nfun f(a: Lamp, b: Other) = a.‹glow› + b.glow + a.dim() + b.dim()\n"),
        ("Lamp.dim", "a.kt", "class Lamp(val glow: Int) { fun ‹dim›() = 1 }\nfun f(a: Lamp, b: Other) = a.glow + b.glow + a.‹dim›() + b.dim()\n"),
        ("Owl.hoot", "a.rb", "class Owl\n  def ‹hoot›\n    1\n  end\nend\nx = Owl.new\nx.‹hoot› + y.hoot\n"),
    ] {
        let said = rename(symbol, &[(file, text)]);
        assert!(said.contains("still `"), "{symbol}: {said}");
    }
}

/// `{ size: 1 }`, where the code says what it is.
#[test]
fn a_key_of_an_object_with_a_type() {
    rename(
        "Box.size",
        &[
            ("a.ts", "export interface Box { ‹size›: number; }\n"),
            (
                "b.ts",
                "import type { Box } from './a';\nconst d: Box = { ‹size›: 1 };\nfunction mk({ ‹size›: size, x: y }: Box = d): number { return size; }\nconst f = (): Box => ({ ‹size›: 3 });\nconst g = { ‹size›: 3 } as Box;\nconst h = { ‹size›: 3 } satisfies Box;\nclass A { o: Box = { ‹size›: 3 }; async m(): Promise<Box> { return { ‹size›: 2 }; } }\nconst q: Box[] = [{ ‹size›: 4 }];\nconst z: Other = { size: 4 };\n",
            ),
        ],
    );
}

/// `Row(cell=1)` sets the field, `dict(cell=1)` does not.
#[test]
fn a_field_that_a_call_sets_by_name() {
    for (symbol, file, text) in [
        ("Row.cell", "a.py", "@dataclass\nclass Row:\n    ‹cell›: int = 0\n\n\ndef f(r: Row):\n    return Row(‹cell›=1), r.‹cell›, dict(cell=1)\n"),
        ("Key.cut", "a.kt", "class Key(val ‹cut›: Int)\nfun f(k: Key, o: Other) = Key(‹cut› = 1).copy(‹cut› = k.‹cut›) + o.cut\n"),
    ] {
        rename(symbol, &[(file, text)]);
    }
    // A parameter of the constructor is no attribute.
    rename(
        "Pen.ink",
        &[
            (
                "a.py",
                "class Pen:\n    def __init__(self, ink):\n        self.‹ink› = ink\n",
            ),
            ("b.py", "from a import Pen\n\nprint(Pen(ink=1).‹ink›)\n"),
        ],
    );
}

/// Several signatures are one method.
#[test]
fn overloads_in_typescript() {
    let class = "export abstract class Zed {\n  ‹refine›(a: string): number;\n  ‹refine›(a: number): number;\n  ‹refine›(a: any): number { return 1; }\n  other() {}\n}\nexport interface Zod { refine(a: string): number; }\n";
    rename("Zed.refine", &[("a.ts", class)]);
    rename(
        "Zod.refine",
        &[("a.ts", "export interface Zod {\n  ‹refine›(a: string): number;\n  size: number;\n  ‹refine›(a: number): number;\n}\nclass Zed { refine() {} }\n")],
    );
    rename(
        "a.ts::go",
        &[
            ("a.ts", "export function ‹go›(a: string): number;\nexport function ‹go›(a: number): number;\nexport function ‹go›(a: any): number { return 1; }\n"),
            ("b.ts", "export function go() {}\n"),
        ],
    );
}

#[test]
fn a_component_of_a_record_and_a_field_of_several_parts() {
    for (symbol, file, text) in [
        ("Leg.n", "Leg.java", "record Leg(Row row, int ‹n›) {\n  Leg { if (‹n› < 0) throw new Error(); }\n}\nclass W { int f(Leg leg, Other o) { return leg.‹n›() + o.n(); } }\n"),
        ("Pan.Rim", "a.cs", "record Pan(int ‹Rim›);\nclass U { int F(Pan p) { return new Pan(‹Rim›: 1).‹Rim› + (p with { ‹Rim› = 2 }).‹Rim›; } }\n"),
        ("Kind.kind", "a.ts", "export type Kind = { ‹kind›: 'a'; x: number } | { ‹kind›: 'b'; y: number };\nexport function g(k: Kind) { return k.‹kind› === 'a' ? k.x : k.y; }\n"),
    ] {
        rename(symbol, &[(file, text)]);
    }
}

/// Who has all methods of a Go interface fulfils it, and does so no longer if
/// only one of the two gets another name.
#[test]
fn a_method_of_a_go_interface() {
    let st = |reader: &str, file: &str| {
        format!("package st\n\ntype Row struct{{}}\ntype Reader interface{{ {reader}(id int, k string) (Row, error) }}\ntype RW interface {{\n\tReader\n\tSave(r Row) error\n}}\ntype File struct{{}}\n\nfunc (f *File) {file}(n int, key string) (Row, error) {{ return Row{{}}, nil }}\nfunc (f *File) Save(r Row) error {{ return nil }}\n\ntype Odd struct{{}}\n\nfunc (o Odd) Load(k string) Row {{ return Row{{}} }}\n")
    };
    let user = |net: &str, reader: &str, file: &str| {
        format!("package a\n\nimport \"x/st\"\n\ntype Net struct{{}}\n\nfunc (Net) {net}(a int, b string) (st.Row, error) {{ return st.Row{{}}, nil }}\nfunc g(r st.Reader, f *st.File, o st.Odd) {{ r.{reader}(1, \"\"); f.{file}(1, \"\"); o.Load(\"\") }}\n")
    };
    let (new, old) = ("‹Load›", "Load");
    let said = rename(
        "Reader.Load",
        &[
            ("go.mod", "module x\n"),
            ("st/s.go", &st(new, new)),
            ("b.go", &user(new, new, new)),
        ],
    );
    assert!(!said.contains("still"), "{said}");
    let said = rename(
        "File.Load",
        &[
            ("go.mod", "module x\n"),
            ("st/s.go", &st(old, new)),
            ("b.go", &user(old, old, new)),
        ],
    );
    assert!(
        said.contains("still `Load`, of an interface that needs both alike: st/s.go:4"),
        "{said}"
    );
}

/// The component says of which type its properties are, and a caller that does
/// not is named.
#[test]
fn a_property_of_a_component() {
    let said = rename(
        "CardProps.title",
        &[
            ("card.tsx", "export interface CardProps { ‹title›: string; }\nexport const Card: React.FC<CardProps> = ({ ‹title›: label }) => <b>{label}</b>;\nexport const Other = ({ title }) => <b>{title}</b>;\n"),
            ("page.tsx", "import { Card } from './card';\nexport function Page() { return <Card ‹title›=\"a\" />; }\n"),
        ],
    );
    assert!(said.contains("card.tsx:3"), "{said}");
}

/// What an interface only declares is a definition like that of who fulfils it.
#[test]
fn a_member_that_is_only_declared() {
    for (symbol, file, text) in [
        ("Shape.area", "a.swift", "protocol Shape {\n  func ‹area›() -> Int\n  var size: Int { get }\n}\nstruct Sq: Shape {\n  let size: Int\n  func ‹area›() -> Int { return size }\n}\nfunc f(s: Shape, q: Sq, o: Other) -> Int {\n  return s.‹area›() + q.‹area›() + o.area() + s.size + q.size\n}\n"),
        ("Shape.size", "a.swift", "protocol Shape {\n  func area() -> Int\n  var ‹size›: Int { get }\n}\nstruct Sq: Shape {\n  let ‹size›: Int\n  func area() -> Int { return ‹size› }\n}\nfunc f(s: Shape, q: Sq, o: Other) -> Int {\n  if !q.ok && s.‹size› > q.‹size› { }\n  return s.area() + q.‹size› * o.size - s.‹size›\n}\n"),
        ("Shape.size", "a.kt", "interface Shape { fun area(): Int; val ‹size›: Int }\nclass Sq(override val ‹size›: Int) : Shape {\n  override fun area() = ‹size›\n}\nfun f(s: Shape, q: Sq, o: Other) = s.‹size› + q.‹size› + o.size\n"),
        ("Mug.rim", "a.swift", "let rim = 1\nstruct Mug { let ‹rim›: Int; func top() -> Int { return self.‹rim› } }\nstruct Cup { let rim: Int; func top() -> Int { return self.rim } }\nfunc f(m: Mug, c: Cup) -> Int { return m.‹rim› + c.rim }\n"),
        ("Shape.area", "a.cpp", "struct Shape { virtual int ‹area›() const = 0; int size = 0; };\nstruct Sq : Shape { int ‹area›() const override { return size; } };\nint f(Shape &s, Sq *q, Other *o) { return s.‹area›() + q->‹area›() + o->area(); }\n"),
        ("Shape.area", "a.ts", "export interface Shape { ‹area›(): number }\nexport class Sq implements Shape { ‹area›() { return 1; } }\nexport const lit: Shape = { ‹area›: () => 2 };\nexport const lit2: Shape = { ‹area›() { return 2; } };\nexport const lit3 = { area() { return 2; } };\nexport function f(s: Shape, q: Sq, l: Shape[]) { return s.‹area›() + q.‹area›() + l.map((x) => x.‹area›())[0]; }\n"),
        ("Shape.area", "a.py", "class Shape(Protocol):\n    def ‹area›(self) -> int: ...\n\n\nclass Sq(Shape):\n    def ‹area›(self):\n        return 1\n\n\ndef f(s: Shape, q: Sq, l: list[Shape], o):\n    [o.area() for o in o]\n    return s.‹area›() + q.‹area›() + sum(x.‹area›() for x in l)\n"),
    ] {
        rename(symbol, &[(file, text)]);
    }
}

/// What a Rust trait declares has one name in the trait, in every type that has
/// it, and where a bound, a path or a macro names it.
#[test]
fn an_item_of_a_rust_trait() {
    let draw = |paint: &str, can: &str, edge: &str, ink: &str| {
        format!("use std::fmt;\npub trait Make {{\n    const {edge}: u8 = 1;\n    type {ink};\n    fn make(n: u8) -> Self;\n}}\npub trait Draw {{\n    fn {paint}(&self) -> u8;\n    fn twice(&self) -> u8 {{\n        self.{paint}() * 2\n    }}\n}}\npub trait Loud: Draw {{\n    fn shout(&self) -> u8 {{\n        self.{paint}()\n    }}\n}}\npub struct Can;\nimpl Can {{\n    pub fn {can}(&self) -> u8 {{\n        1\n    }}\n}}\nimpl fmt::Display for Can {{\n    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {{\n        write!(f, \"{{}}\", self.{can}())\n    }}\n}}\n")
    };
    let dot = |paint: &str, edge: &str, ink: &str| {
        format!("use crate::draw::{{Draw, Loud, Make}};\npub struct Dot {{\n    pub hue: u8,\n}}\nimpl Draw for Dot {{\n    fn {paint}(&self) -> u8 {{\n        self.hue + Self::{edge}\n    }}\n}}\nimpl Make for Dot {{\n    const {edge}: u8 = 2;\n    type {ink} = u8;\n    fn make(n: u8) -> Self {{\n        Dot {{ hue: n }}\n    }}\n}}\nimpl Loud for Dot {{}}\n")
    };
    let user = |paint: &str, can: &str, edge: &str, ink: &str| {
        format!("mod dot;\nmod draw;\nuse dot::Dot;\nuse draw::{{Can, Draw, Loud, Make}};\npub struct Page<T: Draw> {{\n    top: T,\n    rest: Vec<Box<dyn Draw>>,\n}}\nimpl<T> Page<T>\nwhere\n    T: Draw + Clone,\n{{\n    pub fn all(&self, c: &Can) -> u8 {{\n        let n = self.top.{paint}() + c.{can}();\n        let rest = self.rest.iter().map(|d| d.{paint}()).sum::<u8>();\n        n + rest + <T as Draw>::{paint}(&self.top) + T::{paint}(&self.top)\n    }}\n}}\npub fn one<T: Loud + Make<{ink} = u8>>(t: T) -> u8 {{\n    let made = T::make(1);\n    t.{paint}() + made.{paint}() + T::{edge} + <Dot as Make>::{edge}\n}}\npub fn ink<T: Make<{ink} = u8>>(i: T::{ink}) -> u8 {{\n    assert_eq!(Dot::make(1).{paint}(), 2, \"{{}}\", Can.{can}());\n    assert_eq!(Dot {{ hue: 1 }}.{paint}(), 2);\n    i\n}}\n")
    };
    let manifest = "[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    for symbol in [
        "Draw.paint",
        "Dot.paint",
        "Can.paint",
        "Make.EDGE",
        "Dot.EDGE",
        "Make.Ink",
    ] {
        let part = |of: &[&str], name: &str| match of.contains(&symbol) {
            true => format!("‹{name}›"),
            false => name.to_string(),
        };
        let paint = part(&["Draw.paint", "Dot.paint"], "paint");
        let can = part(&["Can.paint"], "paint");
        let edge = part(&["Make.EDGE", "Dot.EDGE"], "EDGE");
        let ink = part(&["Make.Ink"], "Ink");
        let said = rename(
            symbol,
            &[
                ("Cargo.toml", manifest),
                ("src/draw.rs", &draw(&paint, &can, &edge, &ink)),
                ("src/dot.rs", &dot(&paint, &edge, &ink)),
                ("src/lib.rs", &user(&paint, &can, &edge, &ink)),
            ],
        );
        assert!(!said.contains("still"), "{said}");
    }
}

/// A type can fulfil several that know nothing of each other, with a field or a
/// method.
#[test]
fn what_one_type_fulfils_for_several() {
    for (symbol, file, text) in [
        ("Shape.area", "a.php", "<?php\ninterface Shape { function ‹area›(): int; }\ntrait Half {\n    abstract function ‹area›(): int;\n    function half() { return $this->‹area›() / 2; }\n}\nclass Sq implements Shape { use Half; function ‹area›(): int { return 1; } }\nclass Dot { function area() { return 9; } }\n"),
        ("Shape.size", "a.dart", "abstract class Shape {\n  int get ‹size›;\n}\nclass Sq implements Shape {\n  @override\n  final int ‹size› = 2;\n}\nint f(Shape s, Sq q) => s.‹size› + q.‹size›;\n"),
        ("Named.label", "a.scala", "trait Named {\n  def ‹label›: String\n}\ncase class Tag(‹label›: String) extends Named\nclass Pin extends Named {\n  val ‹label› = \"p\"\n}\nobject Uses {\n  def f(n: Named, t: Tag, p: Pin) = n.‹label› + t.‹label› + p.‹label›\n}\n"),
        ("Opts.onDone", "a.ts", "export interface Opts { ‹onDone›: () => void }\nexport class Impl implements Opts { ‹onDone›() {} }\nexport function f(o: Opts, i: Impl) { o.‹onDone›(); i.‹onDone›(); }\n"),
        ("Half.half", "a.rb", "module Half\n  def ‹half›\n    1\n  end\nend\nclass Sq\n  include Half\nend\ndef f\n  q = Sq.new\n  q.‹half›\nend\n"),
    ] {
        rename(symbol, &[(file, text)]);
    }
}

/// Ruby names a method in a symbol, too.
#[test]
fn a_method_that_a_ruby_symbol_names() {
    let said = rename(
        "PostsController.load",
        &[("a.rb", "class PostsController < Base\n  before_action :‹load›, only: [:‹load›]\n  rescue_from Lost, with: :‹load›\n\n  def show\n    send(:‹load›)\n    render :load\n  end\n\n  def ‹load›\n    1\n  end\n  private :‹load›\nend\n\nclass Post\n  def load\n    1\n  end\nend\n\ndef run(posts)\n  posts.map(&:load)\nend\n")],
    );
    assert!(
        said.contains("still `load`, receiver type not proven: a.rb:7 a.rb:23"),
        "{said}"
    );
}

/// The keys of an object belong to the parameter that takes it, and the
/// attributes of an element to the props of its component.
#[test]
fn keys_of_an_argument_and_attributes_in_markup() {
    let ui = "import React, { forwardRef, memo } from 'react';\nexport interface Props { ‹title›: string; style: Style }\nexport interface Style { far: number }\nexport interface Other { title: string }\nexport const Button = forwardRef<HTMLElement, Props>((props, ref) => <b ref={ref}>{props.‹title›}</b>);\nexport const Mem = memo((p: Props) => <i>{p.‹title›}</i>);\nexport const Fc: React.FC<Props> = (props) => <u>{props.‹title›}</u>;\nexport class Cls extends React.Component<Props> { render() { return <b>{this.props.‹title›}</b>; } }\nexport function Def(props: Props) { return <b>{props.‹title›}</b>; }\nexport const Oth = (o: Other) => <b>{o.title}</b>;\nexport class Box { constructor(private o: Props) {} open(id: number, how: Props) {} }\nexport const go = (id: number, o: Props) => o.‹title›;\n";
    let user = "import React from 'react';\nimport { Def, Button, Mem, Fc, Cls, Oth as Odd, Box, go } from './ui';\nimport * as ui from './ui';\nexport function All({ title }: { title: string }) {\n  const box = new Box({ ‹title›: 'a', style: { far: 1 } });\n  box.open(1, { ‹title›: title, style: { far: 1 } });\n  go(1, { ‹title›: 'z', style: { far: 1 } });\n  ui.go(1, { ‹title›: 'z', style: { far: 1 } });\n  fetch('x', { title: 'no' });\n  React.createElement(Fc, { ‹title›: 'a', style: { far: 1 } });\n  return <div title='no'>\n    <Button ‹title›='a' style={{ far: 1 }} />\n    <Mem ‹title›='b' style={{ far: 1 }} /><Fc ‹title›='c' style={{ far: 1 }}></Fc>\n    <Cls ‹title›='d' style={{ far: 1 }} /><Odd title='no' />\n    <Def ‹title›={title} style={{ far: 1 }} />\n    <ui.Button ‹title›='e' style={{ far: 1 }} />\n  </div>;\n}\n";
    let said = rename("Props.title", &[("ui.tsx", ui), ("use.tsx", user)]);
    let open = "still `title`, not proven to be this one: use.tsx:4 use.tsx:9";
    assert!(said.contains(open), "{said}");
    let plain = |text: &str| text.replace(['‹', '›'], "");
    let far = |text: &str| plain(text).replace("far:", "‹far›:");
    rename(
        "Style.far",
        &[("ui.tsx", &far(ui)), ("use.tsx", &far(user))],
    );
}

/// `{ run }` has the field `run` as its key and the function `run` as its value.
#[test]
fn a_key_with_the_name_of_its_value() {
    rename(
        "Hooks.run",
        &[("a.ts", "export interface Hooks { ‹run›: () => void; stop: () => void }\nexport function run() {}\nexport function stop() {}\nexport const a: Hooks = { ‹run|Renamed: run›, stop };\nexport function take(h: Hooks) { h.‹run›(); }\nexport function b() { take({ ‹run|Renamed: run›, stop }); fetch({ run }); }\n")],
    );
    rename(
        "a.ts::Function::run",
        &[("a.ts", "export interface Hooks { run: () => void }\nexport function ‹run›() {}\nexport const a: Hooks = { ‹run|run: Renamed› };\nexport function take(h: Hooks) { h.run(); }\nexport function b() { take({ ‹run|run: Renamed› }); fetch({ ‹run|run: Renamed› }); }\n")],
    );
    rename(
        "Ops.open",
        &[("a.ts", "export interface Ops { ‹open›(): void; shut(): void }\nexport function use(o: Ops) { o.‹open›(); }\nexport function d(open: () => void) { use({ ‹open|Renamed: open›, shut() {} }); return { open }; }\n")],
    );
}

/// `mock.patch` and settings name functions and classes in strings.
#[test]
fn a_path_in_a_python_string() {
    let init = ("shop/__init__.py", "from .cart import Cart, total\n");
    rename(
        "shop/cart.py::Function::total",
        &[
            ("shop/__init__.py", "from .cart import Cart, ‹total›\n"),
            ("shop/cart.py", "class Cart:\n    def total(self):\n        return 1\n\n\ndef ‹total›(c):\n    return 2\n"),
            ("settings.py", "NAMES = [\n    'shop.cart.‹total›',\n    'shop.‹total›',\n    'other.total',\n    'total.html',\n]\n"),
            ("tests/test_cart.py", "from unittest import mock\n\n\n@mock.patch('shop.cart.‹total›')\ndef test_a(total):\n    with mock.patch('shop.cart.Cart.total') as m, mock.patch('shop.cart.‹total›'):\n        total(m)\n"),
        ],
    );
    rename(
        "Cart.total",
        &[
            init,
            ("shop/cart.py", "class Cart:\n    def ‹total›(self):\n        return 1\n\n\ndef total(c):\n    return 2\n"),
            ("tests/test_cart.py", "from unittest import mock\n\n\ndef test_a():\n    with mock.patch('shop.cart.Cart.‹total›') as m, mock.patch('shop.cart.total'):\n        m()\n"),
        ],
    );
}

/// A test gets a fixture by the name of its parameter, unless a decorator
/// gives it one.
#[test]
fn a_fixture_and_the_parameters_that_take_it() {
    rename(
        "tests/conftest.py::db",
        &[
            ("tests/conftest.py", "import pytest\n\n\n@pytest.fixture\ndef ‹db›():\n    return 1\n\n\n@pytest.fixture\ndef user(‹db›):\n    return ‹db› + 1\n"),
            ("tests/test_db.py", "import pytest\n\n\ndef test_one(‹db›, user):\n    assert ‹db› == user\n\n\n@pytest.mark.parametrize('db, n', [(1, 2)])\ndef test_two(db, n, user):\n    assert db < n < user\n"),
        ],
    );
}

/// `host.greet()` with `impl Greets for Host {}` calls what the trait does for
/// all its types, and the module `greet` is not that method.
#[test]
fn a_method_that_a_rust_trait_does_itself() {
    let greet = "pub trait Greets {\n    fn name(&self) -> String;\n    fn ‹greet›(&self) -> String {\n        self.name()\n    }\n}\n";
    let host = "use crate::greet::Greets;\npub struct Host;\npub struct Guest(pub Host);\nimpl Greets for Host {\n    fn name(&self) -> String {\n        String::new()\n    }\n}\nimpl Greets for Guest {\n    fn name(&self) -> String {\n        self.0.name()\n    }\n    fn ‹greet›(&self) -> String {\n        self.0.‹greet›()\n    }\n}\npub fn make() -> Host {\n    Host\n}\n";
    let user = "pub mod greet;\npub mod host;\nuse greet::Greets;\nuse host::{make, Guest, Host};\npub struct Other;\nimpl Other {\n    pub fn greet(&self) -> u8 {\n        1\n    }\n}\npub fn all(h: &Host, g: Guest, o: &Other) -> String {\n    let n = o.greet();\n    let list = vec![Host];\n    let s: Vec<String> = list.iter().map(|x| x.‹greet›()).collect();\n    let f = Host::‹greet›;\n    format!(\"{}{}{}{}{}{}\", h.‹greet›(), g.‹greet›(), make().‹greet›(), s.len(), n, f(h))\n}\n";
    for symbol in ["Greets.greet", "Guest.greet"] {
        rename(
            symbol,
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                ("src/greet.rs", greet),
                ("src/host.rs", host),
                ("src/lib.rs", user),
            ],
        );
    }
}

/// `a.java::value` is one method, though an interface and its class have it.
#[test]
fn a_method_that_a_file_has_for_an_interface_and_its_class() {
    rename(
        "a/Shape.java::area",
        &[
            ("a/Shape.java", "package a;\npublic interface Shape {\n  int ‹area›();\n  class Sq implements Shape {\n    public int ‹area›() { return 1; }\n  }\n}\n"),
            ("a/Dot.java", "package a;\nclass Dot {\n  int area() { return 2; }\n  int all(Shape s, Dot d) { return s.‹area›() + d.area(); }\n}\n"),
        ],
    );
}

/// A type that uses itself, where another file has one of the same name.
#[test]
fn a_type_that_uses_itself() {
    for (file, source) in [
        ("t.java", "class ‹Node› {\n  ‹Node› left;\n  ‹Node›(‹Node› n) { left = n; }\n  ‹Node› next() { return new ‹Node›(left); }\n}\n"),
        ("t.kt", "class ‹Node›(val up: ‹Node›?) {\n    var next: ‹Node›? = null\n}\n"),
        ("t.scala", "class ‹Node›(val up: ‹Node›) {\n  val next: ‹Node› = new ‹Node›(null)\n}\n"),
        ("t.cs", "class ‹Node› {\n  ‹Node› next;\n  ‹Node›(‹Node› n) { next = n; }\n}\n"),
        ("t.swift", "class ‹Node› {\n  var up: ‹Node›?\n  init(_ up: ‹Node›) { self.up = up }\n}\n"),
        ("t.go", "package t\n\ntype ‹Node› struct {\n\tnext *‹Node›\n}\n"),
        ("t.rs", "pub struct ‹Node› {\n    next: Option<Box<‹Node›>>,\n}\n"),
        ("t.ts", "export class ‹Node› {\n  next: ‹Node› | null = null;\n  all: ‹Node›[] = [];\n}\n"),
        ("t.py", "class ‹Node›:\n    def __init__(self, up: \"‹Node› | None\" = None):\n        self.up: ‹Node› | None = up\n"),
        ("t.php", "<?php\nclass ‹Node› {\n  private ?‹Node› $up;\n  function of(): ‹Node› { return new ‹Node›(); }\n}\n"),
    ] {
        let other = source.replace(['‹', '›'], "");
        let (here, there) = (format!("a/{file}"), format!("b/{file}"));
        rename(
            &format!("{here}::Node"),
            &[(here.as_str(), source), (there.as_str(), other.as_str())],
        );
    }
}

/// `load` in `{ load() {} }` is a member of the object. Neither `load()` in the
/// file nor the `load` that it imports means it.
#[test]
fn a_member_of_an_object_and_an_import_of_its_name() {
    let api = "export function ‹load›(a: number) { return a; }\nexport function save() {}\n";
    let own = "import { ‹load›, save } from \"./api\";\nexport const api = {\n  load() {\n    return ‹load›(1);\n  },\n  save: () => save(),\n  go() { return wrap(‹load›); },\n};\nexport function other() { return ‹load›(2); }\napi.load();\n";
    let user = "import { api } from \"./own\";\nexport const all = () => api.load();\n";
    rename(
        "api.ts::load",
        &[("api.ts", api), ("own.ts", own), ("user.ts", user)],
    );
    let plain = |text: &str| text.replace(['‹', '›'], "");
    let own = plain(own)
        .replace("  load() {", "  ‹load›() {")
        .replace("api.load()", "api.‹load›()");
    rename(
        "own.ts::load",
        &[
            ("api.ts", plain(api).as_str()),
            ("own.ts", own.as_str()),
            ("user.ts", user.replace("load", "‹load›").as_str()),
        ],
    );
}

/// Python reads a type in quotes like any other.
#[test]
fn a_type_in_quotes() {
    let own = "from typing import Literal, cast\n\nclass ‹Node›:\n    def __init__(self, up: \"‹Node› | None\" = None, all: \"list[‹Node›]\" = ()):\n        self.up: \"‹Node›\" = up\n\n    def kind(self) -> \"dict[str, ‹Node›]\":\n        return cast(\"‹Node›\", {\"Node\": \"Node\"})\n\ndef f(a: Literal[\"Node\"], b: \"Literal['Node']\", c: \"‹Node›\" = \"Node\"):\n    print(\"Node\", ‹Node›(\"Node\"))\n";
    let user = "import a.own as tree\nfrom a.own import ‹Node›\n\ndef go(n: \"‹Node›\", m: \"tree.‹Node›\"):\n    return n\n";
    let other = "class Node:\n    up: \"Node\"\n";
    rename(
        "a/own.py::Node",
        &[
            ("a/__init__.py", ""),
            ("a/own.py", own),
            ("b.py", user),
            ("c.py", other),
        ],
    );
}

/// `window.run = ..` makes a global function, and `self.other.size` of an unknown
/// type is not the `size` around it.
#[test]
fn a_global_of_the_page_and_a_member_of_an_unknown_type() {
    rename(
        "a.js::Actions",
        &[
            (
                "a.js",
                "window.‹Actions› = function (all) { return all; };\nready(function () {\n  ‹Actions›([]);\n});\n",
            ),
            ("b.js", "const o = { Actions() {} };\no.Actions();\n"),
        ],
    );
    let said = rename(
        "a.py::Box.size",
        &[(
            "a.py",
            "class Box:\n    def __init__(self, other):\n        self.other = other\n\n    @property\n    def ‹size›(self):\n        return self.other.size\n",
        )],
    );
    assert!(said.contains("a.py:7"), "{said}");
    // No other definition has the name, but `inner` is still another object.
    let said = rename(
        "a.py::Box.close_all_doors",
        &[(
            "a.py",
            "class Box:\n    def ‹close_all_doors›(self):\n        return self.inner.close_all_doors()\n",
        )],
    );
    assert!(said.contains("a.py:3"), "{said}");
}

/// Another file has the name, too, which in C is no reason to change nothing.
#[test]
fn names_in_c_that_several_files_have() {
    rename(
        "a.c::run",
        &[
            (
                "a.c",
                "static int ‹run›(int a) { return a; }\nint x(void) { return ‹run›(1); }\n",
            ),
            (
                "b.c",
                "static int run(int b) { return b; }\nint y(void) { return run(2); }\n",
            ),
        ],
    );
    // The prototype is the one of the function that others can call.
    rename(
        "a.c::run",
        &[
            ("a.h", "#pragma once\nint ‹run›(int a);\n"),
            ("a.c", "#include \"a.h\"\nint ‹run›(int a) { return a; }\n"),
            (
                "u.c",
                "#include \"a.h\"\nint x(void) { return ‹run›(1); }\nint (*p)(int) = ‹run›;\n",
            ),
            (
                "b.c",
                "static int run(int b) { return b; }\nint y(void) { return run(2); }\n",
            ),
        ],
    );
    rename(
        "a.h::box",
        &[
            ("a.h", "struct ‹box› { struct ‹box› *next; int run; };\ntypedef struct ‹box› box_t;\nint size(struct ‹box› *b);\n"),
            ("a.c", "#include \"a.h\"\nint size(struct ‹box› *b) { return b->run; }\n"),
            ("b.c", "struct box { int b; };\nint z(struct box *q) { return q->b; }\n"),
        ],
    );
    rename(
        "a.c::LIMIT",
        &[
            ("a.c", "#define ‹LIMIT› 3\nstatic int count = ‹LIMIT›;\nint x(void) { return count + ‹LIMIT›; }\n"),
            ("b.c", "#define LIMIT 4\nstatic int count = LIMIT;\n"),
        ],
    );
}

/// A constructor and a destructor have the name of their class.
#[test]
fn constructors_that_the_graph_has_no_name_for() {
    rename(
        "a/t.h::Cog",
        &[
            ("a/t.h", "#pragma once\nnamespace a {\nclass ‹Cog› {\n public:\n  ‹Cog›(‹Cog› *u);\n  ~‹Cog›();\n  static ‹Cog› *of();\n  ‹Cog› *up;\n};\n}\n"),
            ("a/t.cpp", "#include \"t.h\"\nnamespace a {\n‹Cog›::‹Cog›(‹Cog› *u) { up = u; }\n‹Cog›::~‹Cog›() {}\n‹Cog› *‹Cog›::of() { return new ‹Cog›(nullptr); }\n}\n"),
            ("b/t.h", "#pragma once\nnamespace b {\nclass Cog { public: Cog(); int n; };\n}\n"),
            ("b/t.cpp", "#include \"t.h\"\nb::Cog::Cog() { n = 1; }\n"),
            ("m.cpp", "#include \"a/t.h\"\n#include \"b/t.h\"\nint main() {\n  a::‹Cog› x(nullptr);\n  b::Cog y;\n  a::‹Cog› *z = a::‹Cog›::of();\n  return y.n;\n}\n"),
        ],
    );
    let dart = "class ‹Cog› {\n  ‹Cog›? up;\n  ‹Cog›(this.up);\n  ‹Cog›.of(‹Cog› d) : up = d;\n  factory ‹Cog›.nu() => ‹Cog›(null);\n  static ‹Cog› make() {\n    return ‹Cog›.of(‹Cog›(null));\n  }\n}\n";
    let other = dart.replace(['‹', '›'], "");
    rename("a.dart::Cog", &[("a.dart", dart)]);
    rename("a.dart::Cog", &[("a.dart", dart), ("b.dart", &other)]);
    let sharp = "class ‹Bead› {\n  ‹Bead›(int a) { }\n  ~‹Bead›() { }\n}\n";
    let other = sharp.replace(['‹', '›'], "");
    rename("a.cs::Bead", &[("a.cs", sharp), ("b.cs", &other)]);
}

/// In C the name may stand below the type of a function, or at the end of a
/// `typedef`.
#[test]
fn a_definition_in_c_with_its_name_below_the_first_line() {
    let run = "#define INLINE static inline\nINLINE TARGET unsigned\n‹run_it›(int a,\n       int b)\n{ return a + b; }\nint x(void) { return ‹run_it›(1, 2); }\n";
    let dec =
        "typedef struct {\n  int a;\n  int b;\n} ‹dec_t›;\n‹dec_t› *f(‹dec_t› *p) { return p; }\n";
    let plain = |text: &str| text.replace(['‹', '›'], "");
    rename("a.c::run_it", &[("a.c", run)]);
    rename("a.c::run_it", &[("a.c", run), ("b.c", &plain(run))]);
    rename("a.c::dec_t", &[("a.c", dec)]);
    rename("a.c::dec_t", &[("a.c", dec), ("b.c", &plain(dec))]);
}

/// The key of an object that sets a field of a type. The field keeps its name,
/// and that is said.
#[test]
fn a_function_in_an_object_that_sets_a_field() {
    let api = "export interface Params { when?: (a: number) => boolean }\nexport function refine(p: Params) { return p.when ? p.when(1) : false; }\n";
    let uses = "import { refine } from './api';\nrefine({ ‹when›: (a) => a > 1 });\n";
    let said = rename("t.ts::when", &[("api.ts", api), ("t.ts", uses)]);
    let note = "still `when`, the field that this one sets: api.ts:1";
    assert!(said.contains(note), "{said}");
}
