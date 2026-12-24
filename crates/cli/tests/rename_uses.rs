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

/// Renames `symbol`. In `files` the places that must change stand in `‹›`.
/// Returns what the command says.
fn rename(symbol: &str, files: &[(&str, &str)]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let (root, store) = (dir.path().join("repo"), dir.path().join("store"));
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text.replace(['‹', '›'], "")).unwrap();
    }
    std::fs::create_dir_all(&store).unwrap();
    let init = Command::new("git").args(["init", "-q"]).arg(&root).status();
    assert!(init.unwrap().success());
    greppy(&root, &store, &["index", "."]);
    let (_, said) = greppy(&root, &store, &["rename", symbol, "Renamed"]);
    for (path, text) in files {
        let mut expected = String::new();
        for (index, part) in text.split(['‹', '›']).enumerate() {
            expected.push_str(if index % 2 == 1 { "Renamed" } else { part });
        }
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
