//! What each language defines: `read` finds it and shows all of it, no more
//! and no less.

use std::path::PathBuf;
use std::process::Command;

/// File, source, and per symbol its first and last line.
type Case = (
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
);

#[rustfmt::skip]
const DEFINED: &[Case] = &[
    ("a.dart", "int half(int a) {\n  var b = a;\n  return b;\n}\nclass Box {\n  int run(int a) {\n    var b = a;\n    return b;\n  }\n  int get wide {\n    return 1;\n  }\n  Box.make(int a) {\n    run(a);\n  }\n}\nenum Kind {\n  one,\n  two\n}\nmixin Mix {\n  int mixed() {\n    return 1;\n  }\n}\nextension Ext on Box {\n  int extra() {\n    return 1;\n  }\n}\n",
        &[("half", "1-4"), ("Box", "5-16"), ("Box.run", "6-9"), ("wide", "10-12"), ("make", "13-15"), ("Kind", "17-20"), ("Mix", "21-25"), ("mixed", "22-24"), ("Ext", "26-30"), ("extra", "27-29")]),
    ("a.m", "int half(int a) {\n  int b = a;\n  return b;\n}\n@implementation Box\n- (int)run {\n  return 1;\n}\n@end\n@interface Low\n- (int)walk;\n@end\n",
        &[("half", "1-4"), ("Box", "5-9"), ("run", "6-8"), ("Low", "10-12")]),
    ("a.ex", "defmodule A do\n  def half(a) do\n    b = a\n    b\n  end\n  defp quart(a) do\n    a\n  end\n  defmacro mac(a) do\n    a\n  end\nend\n",
        &[("A", "1-12"), ("half", "2-5"), ("quart", "6-8"), ("mac", "9-11")]),
    ("a.erl", "-module(a).\nhalf(A) ->\n  B = A,\n  B.\n",
        &[("half", "2-4")]),
    ("a.hs", "module A where\nhalf a =\n  let b = a\n  in b\ndata Box = Box\n  { wide :: Int\n  }\nclass Shape a where\n  area :: a -> Int\n",
        &[("half", "2-4"), ("Box", "5-7"), ("Shape", "8-9")]),
    ("a.ml", "let half a =\n  let b = a in\n  b\nmodule M = struct\n  let run a =\n    a\nend\ntype box = {\n  wide : int;\n}\n",
        &[("half", "1-3"), ("run", "5-6"), ("box", "8-10")]),
    ("a.fs", "module A\nlet half a =\n  let b = a\n  b\ntype Box() =\n  member this.Run a =\n    a\n",
        &[("half", "2-4"), ("Box", "5-7"), ("Run", "6-7")]),
    ("a.clj", "(defn half [a]\n  (let [b a]\n    b))\n(defmacro mac [a]\n  a)\n",
        &[("half", "1-3"), ("mac", "4-5")]),
    ("a.groovy", "def half(a) {\n  def b = a\n  return b\n}\nclass Box {\n  int run() {\n    return 1\n  }\n}\n",
        &[("half", "1-4"), ("Box", "5-9"), ("run", "6-8")]),
    ("a.jl", "function half(a)\n  b = a\n  b\nend\nstruct Box\n  wide\nend\nmodule M\nfunction run()\n  1\nend\nend\n",
        &[("half", "1-4"), ("Box", "5-7"), ("run", "9-11")]),
    ("a.f90", "module m\ncontains\ninteger function half(a)\n  integer :: a\n  half = a\nend function\nsubroutine run()\n  integer :: b\n  b = half(1)\nend subroutine\nend module\n",
        &[("half", "3-6"), ("run", "7-10")]),
    ("a.ps1", "function half {\n  param($a)\n  $a\n}\nclass Box {\n  [int] Run() {\n    return 1\n  }\n}\n",
        &[("half", "1-4"), ("Box", "5-9"), ("Run", "6-8")]),
    ("a.sol", "contract A {\n  function half(uint a) public returns (uint) {\n    return a;\n  }\n  struct Box {\n    uint wide;\n  }\n  modifier only() {\n    _;\n  }\n}\n",
        &[("A", "1-11"), ("half", "2-4"), ("Box", "5-7"), ("only", "8-10")]),
    ("a.gd", "func half(a):\n\tvar b = a\n\treturn b\nclass Box:\n\tfunc run():\n\t\treturn 1\n",
        &[("half", "1-3"), ("Box", "4-6"), ("run", "5-6")]),
    ("CMakeLists.txt", "function(half a)\n  set(b a)\nendfunction()\nmacro(mac a)\n  set(b a)\nendmacro()\n",
        &[("half", "1-3"), ("mac", "4-6")]),
    ("a.tcl", "proc half {a} {\n  set b $a\n  return $b\n}\n",
        &[("half", "1-4")]),
    ("A.elm", "module A exposing (..)\nhalf : Int -> Int\nhalf a =\n    let\n        b = a\n    in\n    b\ntype Kind\n    = One\n    | Two\n",
        &[("half", "3-7"), ("Kind", "8-10")]),
    ("a.gleam", "pub fn half(a) {\n  let b = a\n  b\n}\npub type Box {\n  Box(wide: Int)\n}\n",
        &[("half", "1-4"), ("Box", "5-7")]),
    ("a.cr", "def half(a)\n  b = a\n  b\nend\nclass Box\n  def run\n    1\n  end\nend\n",
        &[("half", "1-4"), ("Box", "5-9"), ("run", "6-8")]),
    ("a.d", "int half(int a) {\n  int b = a;\n  return b;\n}\nclass Box {\n  int run() {\n    return 1;\n  }\n}\nstruct Low {\n  int x;\n}\n",
        &[("half", "1-4"), ("Box", "5-9"), ("run", "6-8"), ("Low", "10-12")]),
    ("a.rkt", "#lang racket\n(define (half a)\n  (define b a)\n  b)\n",
        &[("half", "2-4")]),
    ("a.scm", "(define (half a)\n  (let ((b a))\n    b))\n",
        &[("half", "1-3")]),
    ("a.lisp", "(defun half (a)\n  (let ((b a))\n    b))\n",
        &[("half", "1-3")]),
    ("a.purs", "module A where\nhalf a =\n  let b = a\n  in b\n",
        &[("half", "2-4")]),
    ("a.nix", "{\n  half = a:\n    let b = a;\n    in b;\n}\n",
        &[("half", "2-4")]),
    ("a.r", "half <- function(a) {\n  b <- a\n  b\n}\n",
        &[("half", "1-4")]),
    ("a.lua", "function half(a)\n  local b = a\n  return b\nend\nlocal M = {}\nfunction M.run(a)\n  return a\nend\nfunction M:walk(a)\n  return a\nend\nlocal low = function(a)\n  return a\nend\n",
        &[("half", "1-4"), ("run", "6-8"), ("walk", "9-11"), ("low", "12-14")]),
    ("a.pas", "program A;\nfunction Half(a: Integer): Integer;\nbegin\n  Half := a;\nend;\nbegin\nend.\n",
        &[("Half", "2-5")]),
    ("a.adb", "procedure A is\n   function Half (X : Integer) return Integer is\n   begin\n      return X;\n   end Half;\nbegin\n   null;\nend A;\n",
        &[("Half", "2-5")]),
    ("a.vhd", "entity box is\n  port (a : in bit);\nend entity;\narchitecture rtl of box is\nbegin\nend architecture;\n",
        &[("box", "1-3")]),
    ("a.v", "module box(input a);\n  wire b;\nendmodule\n",
        &[("box", "1-3")]),
    ("a.sql", "CREATE TABLE box (\n  wide INT\n);\nCREATE VIEW low AS\n  SELECT wide\n  FROM box;\n",
        &[("box", "1-3"), ("low", "4-6")]),
    ("a.proto", "syntax = \"proto3\";\nmessage Box {\n  int32 wide = 1;\n}\nservice Low {\n  rpc Run (Box) returns (Box);\n}\nenum Kind {\n  ONE = 0;\n}\n",
        &[("Box", "2-4"), ("Low", "5-7"), ("Kind", "8-10")]),
    ("a.graphql", "type Box {\n  wide: Int\n}\nenum Kind {\n  ONE\n}\n",
        &[("Box", "1-3"), ("Kind", "4-6")]),
    ("a.prisma", "model Box {\n  id Int @id\n}\nenum Kind {\n  ONE\n}\n",
        &[("Box", "1-3"), ("Kind", "4-6")]),
    ("a.tf", "resource \"aws_vpc\" \"main\" {\n  cidr = \"1\"\n}\nvariable \"wide\" {\n  type = string\n}\n",
        &[("main", "1-3"), ("wide", "4-6")]),
    ("Makefile", "half: low\n\techo 1\n\techo 2\n\nlow:\n\techo 3\n",
        &[("half", "1-3"), ("low", "5-6")]),
    ("a.glsl", "float half(float a) {\n  float b = a;\n  return b;\n}\nstruct Box {\n  float wide;\n};\n",
        &[("half", "1-4"), ("Box", "5-7")]),
    ("a.cu", "__device__ int half(int a) {\n  int b = a;\n  return b;\n}\n",
        &[("half", "1-4")]),
    ("a.scala", "class Box {\n  def run(a: Int): Int = {\n    val b = a\n    b\n  }\n}\nobject Low {\n  def walk(a: Int) =\n    a\n}\ntrait Shape {\n  def area: Int\n}\n",
        &[("Box", "1-6"), ("run", "2-5"), ("Low", "7-10"), ("walk", "8-9"), ("Shape", "11-13")]),
    ("a.kt", "class Box {\n  fun run(a: Int): Int {\n    return a\n  }\n  val wide: Int\n    get() = 1\n  companion object {\n    fun make(): Box {\n      return Box()\n    }\n  }\n}\ninterface Shape {\n  fun area(): Int\n}\nobject Low {\n  fun walk() {\n  }\n}\n",
        &[("Box", "1-12"), ("run", "2-4"), ("make", "8-10"), ("Shape", "13-15"), ("Low", "16-19"), ("walk", "17-18")]),
    ("a.swift", "class Box {\n  init(a: Int) {\n    b = a\n  }\n  func run(a: Int) -> Int {\n    return a\n  }\n  var wide: Int {\n    return 1\n  }\n}\nprotocol Shape {\n  func area() -> Int\n}\nenum Kind {\n  case one\n}\nextension Box {\n  func extra() {\n  }\n}\n",
        &[("run", "5-7"), ("wide", "8-10"), ("Shape", "12-14"), ("Kind", "15-17"), ("extra", "19-20")]),
    ("a.php", "<?php\nfunction half($a) {\n  return $a;\n}\nclass Box {\n  public function run($a) {\n    return $a;\n  }\n}\ninterface Shape {\n  function area();\n}\ntrait Low {\n  function walk() {\n  }\n}\n",
        &[("half", "2-4"), ("Box", "5-9"), ("run", "6-8"), ("Shape", "10-12"), ("Low", "13-16"), ("walk", "14-15")]),
    ("a.rb", "class Box\n  def run(a)\n    a\n  end\n  def self.make\n    new\n  end\nend\nmodule Low\n  def walk\n    1\n  end\nend\n",
        &[("Box", "1-8"), ("run", "2-4"), ("make", "5-7"), ("Low", "9-13"), ("walk", "10-12")]),
    ("a.cs", "class Box {\n  int Run(int a) {\n    return a;\n  }\n  int Wide {\n    get { return 1; }\n  }\n  Box(int a) {\n  }\n}\ninterface IShape {\n  int Area();\n}\nrecord Low(\n  int A\n);\nenum Kind {\n  One\n}\n",
        &[("Run", "2-4"), ("Wide", "5-7"), ("IShape", "11-13"), ("Low", "14-16"), ("Kind", "17-19")]),
    ("A.java", "class Box {\n  int run(int a) {\n    return a;\n  }\n  @Override\n  public String toString() {\n    return \"\";\n  }\n}\ninterface Shape {\n  int area();\n}\nrecord Low(\n  int a\n) {}\nenum Kind {\n  ONE\n}\n",
        &[("Box", "1-9"), ("run", "2-4"), ("toString", "5-8"), ("Shape", "10-12"), ("Low", "13-15"), ("Kind", "16-18")]),
    ("a.go", "package a\nfunc half(a int) int {\n\treturn a\n}\ntype Box struct {\n\tWide int\n}\nfunc (b *Box) Run() int {\n\treturn 1\n}\ntype Shape interface {\n\tArea() int\n}\n",
        &[("half", "2-4"), ("Box", "5-7"), ("Run", "8-10"), ("Shape", "11-13")]),
    ("a.cpp", "template <typename T>\nT half(T a) {\n  return a;\n}\nclass Box {\n public:\n  int run() {\n    return 1;\n  }\n  Box() {\n  }\n  ~Box() {\n  }\n  bool operator==(int a) {\n    return true;\n  }\n};\nenum Kind {\n  ONE\n};\n",
        &[("half", "1-4"), ("run", "7-9"), ("Kind", "18-20")]),
    ("a.rs", "fn half(a: i32) -> i32 {\n    a\n}\nstruct Box {\n    wide: i32,\n}\ntrait Shape {\n    fn area(&self) -> i32;\n}\nmacro_rules! mac {\n    () => {};\n}\nenum Kind {\n    One,\n}\nimpl Box {\n    fn run(&self) {\n    }\n}\n",
        &[("half", "1-3"), ("Box", "4-6"), ("Shape", "7-9"), ("mac", "10-12"), ("Kind", "13-15"), ("run", "17-18")]),
    ("a.py", "import x\n\n@x.deco\ndef half(a):\n    b = a\n    return b\n\nclass Box:\n    @property\n    def wide(self):\n        return 1\n\n    async def run(self):\n        return 1\n",
        &[("half", "3-6"), ("Box", "8-14"), ("wide", "9-11"), ("run", "13-14")]),
    ("a.ts", "export const half = (a: number) => {\n  return a\n}\nexport class Box {\n  run(a: number) {\n    return a\n  }\n  get wide() {\n    return 1\n  }\n  low = () => {\n    return 1\n  }\n}\ninterface Shape {\n  area: number\n}\ntype Pair = {\n  a: number\n}\nenum Kind {\n  One\n}\nnamespace Name {\n  export function deep() {\n    return 1\n  }\n}\n",
        &[("half", "1-3"), ("Box", "4-14"), ("run", "5-7"), ("wide", "8-10"), ("low", "11-13"), ("Shape", "15-17"), ("Pair", "18-20"), ("Kind", "21-23"), ("deep", "25-27")]),
    ("a.js", "const half = function (a) {\n  return a\n}\nclass Box {\n  run(a) {\n    return a\n  }\n  static make() {\n    return 1\n  }\n}\nmodule.exports.low = function () {\n  return 1\n}\nconst obj = {\n  walk() {\n    return 1\n  },\n  fly: () => {\n    return 1\n  }\n}\nexport default function main() {\n  return 1\n}\n",
        &[("half", "1-3"), ("Box", "4-11"), ("run", "5-7"), ("make", "8-10"), ("low", "12-14"), ("walk", "16-18"), ("fly", "19-21"), ("main", "23-25")]),
    ("a.sh", "half() {\n  echo 1\n}\nfunction run {\n  echo 1\n}\n",
        &[("half", "1-3"), ("run", "4-6")]),
    ("a.zig", "fn half(a: i32) i32 {\n    return a;\n}\nconst Box = struct {\n    wide: i32,\n    fn run() void {\n    }\n};\n",
        &[("half", "1-3"), ("Box", "4-8"), ("run", "6-7")]),
];

struct Project {
    dir: tempfile::TempDir,
}

impl Project {
    fn new<'a>(files: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let project = Self { dir };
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

    fn run(&self, arguments: &[&str]) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_greppy"))
            .args(arguments)
            .current_dir(self.root())
            .env("GREPPY_STORE_DIR", self.dir.path().join("s"))
            .env("GREPPY_TEST_SKIP_INFERENCE", "1")
            .output()
            .unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        text(&output.stdout) + &text(&output.stderr)
    }
}

#[test]
fn every_definition_is_read_to_its_end() {
    let project = Project::new(DEFINED.iter().map(|(file, source, _)| (*file, *source)));
    let mut wrong = Vec::new();
    for (file, _, symbols) in DEFINED {
        for (symbol, lines) in *symbols {
            let read = project.run(&["read", &format!("{file}::{symbol}")]);
            let head = read.lines().next().unwrap_or("");
            let place = head.split("  ").next().unwrap_or("");
            if place != format!("{file}:{lines}") {
                wrong.push(format!("{file} {symbol}: {lines}, not {head}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Files, and per symbol the lines that use it.
type Uses = (
    &'static [(&'static str, &'static str)],
    &'static [(&'static str, &'static [&'static str])],
);

#[rustfmt::skip]
const USED: &[Uses] = &[
    // A Lua table is a module, and `self` is of the table around it.
    (&[
        ("util.lua", "local M = {}\nfunction M.run()\n  return 1\nend\nfunction M:walk()\n  return self:step()\nend\nfunction M:step()\n  return M.run()\nend\nM.fly = function() end\nreturn M\n"),
        ("lib/other.lua", "local O = {}\nfunction O.run()\n  return 2\nend\nreturn O\n"),
        ("main.lua", "local util = require(\"util\")\nlocal other = require(\"lib.other\")\nlocal function go()\n  util.run()\n  other.run()\n  util:walk()\n  util.fly()\nend\n"),
    ], &[
        ("M.run", &["main.lua:4", "util.lua:9"]), ("O.run", &["main.lua:5"]),
        ("M:walk", &["main.lua:6"]), ("M:step", &["util.lua:6"]), ("fly", &["main.lua:7"]),
    ]),
    // Macros are called like functions.
    (&[("a.c", "#define MAX(a, b) ((a) > (b))\n#define LOW 3\nint run(int x) {\n  return MAX(x, LOW);\n}\n")],
     &[("MAX", &["a.c:4"]), ("LOW", &["a.c:4"])]),
    (&[("a.rs", "macro_rules! twice {\n    () => {};\n}\nfn run() {\n    twice!();\n}\n")],
     &[("twice", &["a.rs:5"])]),
    // A call is of every overload, and a chain does not end at the second.
    (&[("A.java", "class A {\n  void put(int x) { low(); }\n  void put(String x) { high(); }\n  void low() { }\n  void high() { }\n  void run() { put(1); }\n}\n")],
     &[("A.put", &["A.java:6"]), ("high", &["A.java:3"])]),
    // A field that the header declares.
    (&[
        ("job.hpp", "struct Job { void begin(); };\nstruct Other { void begin(); };\nstruct Line { Job job_; void run(); };\n"),
        ("job.cpp", "#include \"job.hpp\"\nvoid Job::begin() {}\nvoid Other::begin() {}\nvoid Line::run() { job_.begin(); }\n"),
    ], &[("Job::begin", &["job.cpp:4"]), ("Other::begin", &[])]),
    // Classes that a variable or a property holds.
    (&[("k.js", "const Box = class {\n  open() {\n    return this.low();\n  }\n  low() {\n    return 1;\n  }\n};\nexports.Late = class extends Box {\n  late() {\n    return this.low();\n  }\n};\nmodule.exports = class Main {\n  go() {\n    return new Box().open();\n  }\n};\nclass Other {\n  low() {\n    return 2;\n  }\n}\n")],
     &[("Box", &["k.js:16", "k.js:9"]), ("Box.low", &["k.js:11", "k.js:3"]), ("Box.open", &["k.js:16"]), ("Other.low", &[])]),
    (&[("k.ts", "const Box = class {\n  open() {\n    return this.low();\n  }\n  low() {\n    return 1;\n  }\n};\nexports.Late = class extends Box {\n  late() {\n    return this.low();\n  }\n};\nmodule.exports = class Main {\n  go() {\n    return new Box().open();\n  }\n};\nclass Other {\n  low() {\n    return 2;\n  }\n}\n")],
     &[("Box", &["k.ts:16", "k.ts:9"]), ("Box.low", &["k.ts:11", "k.ts:3"]), ("Box.open", &["k.ts:16"]), ("Other.low", &[])]),
    // A Rust function in the body of a method.
    (&[("in.rs", "struct A;\nstruct B;\nimpl A {\n    fn go(&self) -> u8 {\n        fn inner() -> u8 {\n            1\n        }\n        inner()\n    }\n}\nimpl B {\n    fn go(&self) -> u8 {\n        fn inner() -> u8 {\n            2\n        }\n        inner()\n    }\n}\n")],
     &[("A.go.inner", &["in.rs:8"]), ("B.go.inner", &["in.rs:16"])]),
    // A type and a value of one name.
    (&[("kind.ts", "export type Kind = keyof typeof Kind;\nexport const Kind = { a: 1 };\nexport function f(k: Kind) {\n  return g(Kind);\n}\nfunction g(k: object) {\n  return k;\n}\n")],
     &[("kind.ts::Variable::Kind", &["kind.ts:1", "kind.ts:4"]), ("kind.ts::Type::Kind", &["kind.ts:3"])]),
    // Types, enums, constants and variables, wherever they are named.
    (&[("a.py", "class Box:\n    pass\nLIMIT = 3\ndef a(b: Box) -> None: pass\ndef b(): return f(LIMIT)\ndef c(): return Box()\ndef d(x): return isinstance(x, Box)\ndef e(x): return x + LIMIT\n")],
     &[("Box", &["a.py:4", "a.py:6", "a.py:7"]), ("LIMIT", &["a.py:5", "a.py:8"])]),
    (&[("a.ts", "class Box { }\nconst LIMIT = 3\nenum Kind { One }\ninterface Shape { x: number }\ntype Pair = { a: Box }\nfunction a(b: Box): Shape { return b as any }\nfunction b() { return f(LIMIT, Kind.One) }\nfunction c() { return new Box() }\nfunction d(k: Kind, p: Pair) { return g<Shape>(k) }\nfunction e(x) { return x instanceof Box }\n")],
     &[("Box", &["a.ts:10", "a.ts:5", "a.ts:6", "a.ts:8"]), ("LIMIT", &["a.ts:7"]), ("Kind", &["a.ts:7", "a.ts:9"]), ("Shape", &["a.ts:6", "a.ts:9"]), ("Pair", &["a.ts:9"])]),
    (&[("A.java", "class Box { static final int LIMIT = 3; }\nenum Kind { ONE }\ninterface Shape { }\nclass Use {\n  Box a(Box b) { return b; }\n  int b() { return f(Box.LIMIT, Kind.ONE); }\n  Object c() { return new Box(); }\n  void d(java.util.List<Shape> k) { }\n  boolean e(Object x) { return x instanceof Box; }\n}\n")],
     &[("Box", &["A.java:5", "A.java:6", "A.java:7", "A.java:9"]), ("Kind", &["A.java:6"]), ("Shape", &["A.java:8"]), ("LIMIT", &["A.java:6"])]),
    (&[("a.go", "package a\ntype Box struct{ X int }\nconst Limit = 3\ntype Kind int\nfunc a(b *Box) Kind { return 1 }\nfunc b() int { return f(Limit) }\nfunc c() interface{} { return &Box{X: 1} }\nfunc d(m map[string]Box) []Box { return nil }\n")],
     &[("Box", &["a.go:5", "a.go:7", "a.go:8"]), ("Limit", &["a.go:6"]), ("Kind", &["a.go:5"])]),
    (&[("a.rs", "struct Box1 { x: i32 }\nconst LIMIT: i32 = 3;\nenum Kind { One }\ntrait Shape {}\nfn a(b: &Box1) -> Kind { Kind::One }\nfn b() -> i32 { f(LIMIT) }\nfn c() -> Box1 { Box1 { x: 1 } }\nfn d(m: Vec<Box1>, s: &dyn Shape) {}\nfn e() { g(Kind::One) }\n")],
     &[("Box1", &["a.rs:5", "a.rs:7", "a.rs:8"]), ("LIMIT", &["a.rs:6"]), ("Kind", &["a.rs:5", "a.rs:9"]), ("Shape", &["a.rs:8"])]),
    (&[("a.c", "struct box { int x; };\ntypedef struct box Box;\nenum kind { ONE };\nstatic int limit = 3;\nBox *a(struct box *b) { return 0; }\nint b(void) { return f(limit, ONE); }\nint c(enum kind k) { return sizeof(Box); }\n")],
     &[("box", &["a.c:2", "a.c:5"]), ("Box", &["a.c:5", "a.c:7"]), ("kind", &["a.c:7"]), ("limit", &["a.c:6"]), ("ONE", &["a.c:6"])]),
    (&[("a.cpp", "class Box { };\nconst int LIMIT = 3;\nenum class Kind { One };\nBox *a(const Box &b) { return nullptr; }\nint b() { return f(LIMIT, Kind::One); }\nauto c() { return new Box(); }\nvoid d(std::vector<Box> k) { }\nauto e() { return std::make_unique<Box>(); }\n")],
     &[("Box", &["a.cpp:4", "a.cpp:6", "a.cpp:7", "a.cpp:8"]), ("LIMIT", &["a.cpp:5"]), ("Kind", &["a.cpp:5"])]),
    (&[("a.cs", "class Box { public const int Limit = 3; }\nenum Kind { One }\ninterface IShape { }\nclass Use {\n  Box A(Box b) { return b; }\n  int B() { return F(Box.Limit, Kind.One); }\n  object C() { return new Box(); }\n  void D(List<IShape> k) { }\n  bool E(object x) { return x is Box; }\n}\n")],
     &[("Box", &["a.cs:5", "a.cs:6", "a.cs:7", "a.cs:9"]), ("Kind", &["a.cs:6"]), ("IShape", &["a.cs:8"]), ("Limit", &["a.cs:6"])]),
    (&[("a.kt", "class Box\nconst val LIMIT = 3\nenum class Kind { ONE }\ninterface Shape\nfun a(b: Box): Shape? { return null }\nfun b() = f(LIMIT, Kind.ONE)\nfun c() = Box()\nfun d(k: List<Shape>) { }\nfun e(x: Any) = x is Box\n")],
     &[("Box", &["a.kt:5", "a.kt:7", "a.kt:9"]), ("LIMIT", &["a.kt:6"]), ("Kind", &["a.kt:6"]), ("Shape", &["a.kt:5", "a.kt:8"])]),
    (&[("a.swift", "class Box { }\nlet limit = 3\nenum Kind { case one }\nprotocol Shape { }\nfunc a(b: Box) -> Shape? { return nil }\nfunc b() -> Int { return f(limit, Kind.one) }\nfunc c() -> Any { return Box() }\nfunc d(k: [Shape]) { }\nfunc e(x: Any) -> Bool { return x is Box }\n")],
     &[("Box", &["a.swift:5", "a.swift:7", "a.swift:9"]), ("limit", &["a.swift:6"]), ("Kind", &["a.swift:6"]), ("Shape", &["a.swift:5", "a.swift:8"])]),
    (&[("a.scala", "class Box\nobject Conf { val Limit = 3 }\ntrait Shape\nobject Use {\n  def a(b: Box): Shape = null\n  def b() = f(Conf.Limit)\n  def c() = new Box()\n  def d(k: List[Shape]) = 1\n}\n")],
     &[("Box", &["a.scala:5", "a.scala:7"]), ("Shape", &["a.scala:5", "a.scala:8"]), ("Conf", &["a.scala:6"])]),
    (&[("a.php", "<?php\nclass Box { const LIMIT = 3; }\nenum Kind { case One; }\ninterface Shape { }\nfunction a(Box $b): Shape { return $b; }\nfunction b() { return f(Box::LIMIT, Kind::One); }\nfunction c() { return new Box(); }\nfunction e($x) { return $x instanceof Box; }\n")],
     &[("Box", &["a.php:5", "a.php:6", "a.php:7", "a.php:8"]), ("Kind", &["a.php:6"]), ("Shape", &["a.php:5"])]),
    (&[("a.rb", "class Box\nend\nLIMIT = 3\nmodule Shape\nend\ndef a\n  f(LIMIT)\nend\ndef b\n  Box.new\nend\ndef c(x)\n  x.is_a?(Box)\nend\nclass Low < Box\n  include Shape\nend\n")],
     &[("Box", &["a.rb:10", "a.rb:13", "a.rb:15"]), ("LIMIT", &["a.rb:7"]), ("Shape", &["a.rb:16"])]),
    (&[("a.dart", "class Box { }\nconst limit = 3;\nenum Kind { one }\nBox a(Box b) { return b; }\nint b() { return f(limit, Kind.one); }\nObject c() { return Box(); }\nvoid d(List<Box> k) { }\nbool e(Object x) { return x is Box; }\n")],
     &[("Box", &["a.dart:4", "a.dart:6", "a.dart:7", "a.dart:8"]), ("limit", &["a.dart:5"]), ("Kind", &["a.dart:5"])]),
    (&[("a.lua", "local Box = {}\nlocal LIMIT = 3\nlocal function a() return f(LIMIT) end\nlocal function b() return setmetatable({}, Box) end\nlocal function c() return LIMIT end\n")],
     &[("Box", &["a.lua:4"]), ("LIMIT", &["a.lua:3", "a.lua:5"])]),
    (&[("a.sol", "contract Box {\n  uint constant LIMIT = 3;\n  enum Kind { One }\n  struct Pair { uint a; }\n  function a(Kind k) public returns (uint) { return f(LIMIT); }\n  function b() public { g(Kind.One); }\n  Pair p;\n}\ncontract Low {\n  function c(Box b) public { }\n}\n")],
     &[("Box", &["a.sol:10"]), ("LIMIT", &["a.sol:5"]), ("Kind", &["a.sol:5", "a.sol:6"]), ("Pair", &["a.sol:7"])]),
    (&[("a.d", "class Box { }\nenum Kind { one }\nimmutable int limit = 3;\nBox a(Box b) { return b; }\nint b() { return f(limit, Kind.one); }\nObject c() { return new Box(); }\n")],
     &[("Box", &["a.d:4", "a.d:6"]), ("limit", &["a.d:5"]), ("Kind", &["a.d:5"])]),
    (&[("a.fs", "module A\ntype Box = { x : int }\ntype Kind = One | Two\nlet limit = 3\nlet a (b : Box) = b\nlet b () = f limit\nlet c (k : Kind) = 1\n")],
     &[("Box", &["a.fs:5"]), ("limit", &["a.fs:6"]), ("Kind", &["a.fs:7"])]),
    (&[("a.hs", "module A where\ndata Box = Box Int\nlimit = 3\nclass Shape a where\n  area :: a -> Int\na :: Box -> Int\na b = 1\nb x = f limit\nc = Box 1\ninstance Shape Box where\n  area x = 1\n")],
     &[("Box", &["a.hs:10", "a.hs:6", "a.hs:9"]), ("limit", &["a.hs:8"]), ("Shape", &["a.hs:10"])]),
    (&[("a.ml", "type box = { x : int }\nlet limit = 3\nlet a (b : box) = b\nlet b () = f limit\n")],
     &[("box", &["a.ml:3"]), ("limit", &["a.ml:4"])]),
    (&[("a.ex", "defmodule Box do\n  defstruct [:x]\n  def new(), do: 1\nend\ndefmodule Use do\n  alias Box\n  def a(), do: f(%Box{x: 1})\n  def b(), do: Box.new()\nend\n")],
     &[("Box", &["a.ex:7", "a.ex:8"])]),
    (&[("a.zig", "const Box = struct { x: i32 };\nconst limit = 3;\nconst Kind = enum { one };\nfn a(b: Box) Kind { return Kind.one; }\nfn b() i32 { return f(limit); }\nfn c() Box { return Box{ .x = 1 }; }\n")],
     &[("Box", &["a.zig:4", "a.zig:6"]), ("limit", &["a.zig:5"]), ("Kind", &["a.zig:4"])]),
    (&[("a.jl", "struct Box\n  x\nend\nconst limit = 3\na(b::Box) = b\nb() = f(limit)\nc() = Box(1)\nd(x) = x isa Box\n")],
     &[("Box", &["a.jl:5", "a.jl:7", "a.jl:8"]), ("limit", &["a.jl:6"])]),
    (&[("a.r", "limit <- 3\na <- function() f(limit)\nb <- function(x) x + limit\n")],
     &[("limit", &["a.r:2", "a.r:3"])]),
    (&[("a.sh", "LIMIT=3\na() {\n  echo $LIMIT\n}\n")],
     &[("LIMIT", &["a.sh:3"])]),
    (&[("a.m", "@interface Box : NSObject\n@end\nstatic int limit = 3;\nint a(Box *b) { return f(limit); }\nid b(void) { return [Box new]; }\n")],
     &[("Box", &["a.m:4", "a.m:5"]), ("limit", &["a.m:4"])]),
    (&[("a.gleam", "pub type Box { Box(x: Int) }\nconst limit = 3\npub fn a(b: Box) { b }\npub fn b() { f(limit) }\n")],
     &[("Box", &["a.gleam:3"]), ("limit", &["a.gleam:4"])]),
    (&[("A.elm", "module A exposing (..)\ntype Kind = One | Two\ntype alias Box = { x : Int }\nlimit = 3\na : Box -> Kind\na b = One\nb x = f limit\n")],
     &[("Kind", &["A.elm:5"]), ("Box", &["A.elm:5"]), ("limit", &["A.elm:7"])]),
    (&[("a.erl", "-module(a).\n-record(box, {x}).\n-define(LIMIT, 3).\na(B) -> B#box.x.\nb() -> f(?LIMIT).\nc() -> #box{x = 1}.\n")],
     &[("box", &["a.erl:4", "a.erl:6"]), ("LIMIT", &["a.erl:5"])]),
    (&[("a.groovy", "class Box { }\ndef a(Box b) { return b }\ndef c() { return new Box() }\ndef e(x) { return x instanceof Box }\n")],
     &[("Box", &["a.groovy:2", "a.groovy:3", "a.groovy:4"])]),
    (&[("a.cr", "class Box\nend\nLIMIT = 3\ndef a(b : Box)\n  f(LIMIT)\nend\ndef b\n  Box.new\nend\n")],
     &[("Box", &["a.cr:4", "a.cr:8"]), ("LIMIT", &["a.cr:5"])]),
    (&[("a.gd", "class_name Main\nconst LIMIT = 3\nenum Kind { ONE }\nclass Box:\n\tvar x\nfunc a(b: Box):\n\treturn f(LIMIT, Kind.ONE)\nfunc c():\n\treturn Box.new()\n")],
     &[("Box", &["a.gd:6", "a.gd:9"]), ("LIMIT", &["a.gd:7"]), ("Kind", &["a.gd:7"])]),
    (&[("a.proto", "syntax = \"proto3\";\nmessage Box {\n  int32 x = 1;\n}\nenum Kind {\n  ONE = 0;\n}\nmessage Low {\n  Box a = 1;\n  repeated Kind k = 2;\n}\nservice S {\n  rpc Run (Box) returns (Low);\n}\n")],
     &[("Box", &["a.proto:13", "a.proto:9"]), ("Kind", &["a.proto:10"]), ("Low", &["a.proto:13"])]),
    (&[("a.graphql", "type Box {\n  x: Kind\n}\nenum Kind {\n  ONE\n}\ntype Query {\n  box(k: Kind): [Box!]!\n}\n")],
     &[("Box", &["a.graphql:8"]), ("Kind", &["a.graphql:2", "a.graphql:8"])]),
    (&[("a.prisma", "model Box {\n  id Int @id\n  kind Kind\n  low Low[]\n}\nenum Kind {\n  ONE\n}\nmodel Low {\n  id Int @id\n  box Box\n}\n")],
     &[("Box", &["a.prisma:11"]), ("Kind", &["a.prisma:3"]), ("Low", &["a.prisma:4"])]),
    (&[("a.vhd", "entity box is\nend entity;\narchitecture rtl of box is\nbegin\nend architecture;\nentity top is\nend entity;\narchitecture x of top is\nbegin\n  u1 : entity work.box;\nend architecture;\n")],
     &[("box", &["a.vhd:10", "a.vhd:3"])]),
    (&[("Conf.java", "package p;\nclass Conf {\n  static final int LIMIT = 3;\n}\nenum Kind { ONE, TWO }\n"), ("Use.java", "package p;\nclass Use {\n  int a() { return f(Conf.LIMIT); }\n  int b() { return Conf.LIMIT + 1; }\n  Kind c() { return Kind.ONE; }\n}\n"), ("Other.java", "package p;\nclass Other { static final int LIMIT = 4; }\n")],
     &[("Conf.LIMIT", &["Use.java:3", "Use.java:4"]), ("Other.LIMIT", &[]), ("ONE", &["Use.java:5"])]),
    (&[("Conf.cs", "class Conf {\n  public const int Limit = 3;\n}\nenum Kind { One, Two }\nclass Other { public const int Limit = 4; }\n"), ("Use.cs", "class Use {\n  int A() { return F(Conf.Limit); }\n  int B() { return Conf.Limit + 1; }\n  Kind C() { return Kind.One; }\n}\n")],
     &[("Conf.Limit", &["Use.cs:2", "Use.cs:3"]), ("Other.Limit", &[]), ("One", &["Use.cs:4"])]),
    (&[("conf.ts", "export class Conf {\n  static LIMIT = 3\n}\nexport class Other { static LIMIT = 4 }\nexport enum Kind { One, Two }\nexport const MAX = 3\n"), ("use.ts", "import { Conf, Kind } from './conf'\nimport * as conf from './conf'\nfunction a() { return f(Conf.LIMIT) }\nfunction b() { return Conf.LIMIT + 1 }\nfunction c() { return Kind.One }\nfunction d() { return conf.MAX }\n")],
     &[("Conf.LIMIT", &["use.ts:3", "use.ts:4"]), ("Other.LIMIT", &[]), ("One", &["use.ts:5"]), ("MAX", &["use.ts:6"])]),
    (&[("conf.py", "MAX = 3\nclass Conf:\n    LIMIT = 3\nclass Other:\n    LIMIT = 4\n"), ("use.py", "import conf\nfrom conf import Conf\ndef a(): return f(Conf.LIMIT)\ndef b(): return Conf.LIMIT + 1\ndef d(): return conf.MAX\n")],
     &[("Conf.LIMIT", &["use.py:3", "use.py:4"]), ("Other.LIMIT", &[]), ("MAX", &["use.py:5"])]),
    (&[("conf/conf.go", "package conf\nconst Max = 3\nvar Low = 1\n"), ("use.go", "package main\nimport \"m/conf\"\nfunc a() int { return f(conf.Max) }\nfunc b() int { return conf.Low + 1 }\n"), ("go.mod", "module m\n")],
     &[("Max", &["use.go:3"]), ("Low", &["use.go:4"])]),
    (&[("conf.hpp", "struct Conf { static const int LIMIT = 3; };\nstruct Other { static const int LIMIT = 4; };\nenum class Kind { One, Two };\nnamespace ns { const int MAX = 3; }\n"), ("use.cpp", "#include \"conf.hpp\"\nint a() { return f(Conf::LIMIT); }\nint b() { return Conf::LIMIT + 1; }\nKind c() { return Kind::One; }\nint d() { return ns::MAX; }\n")],
     &[("Conf::LIMIT", &["use.cpp:2", "use.cpp:3"]), ("Other::LIMIT", &[]), ("One", &["use.cpp:4"]), ("MAX", &["use.cpp:5"])]),
    (&[("conf.kt", "object Conf {\n  const val LIMIT = 3\n}\nobject Other { const val LIMIT = 4 }\nenum class Kind { ONE, TWO }\n"), ("use.kt", "fun a() = f(Conf.LIMIT)\nfun b() = Conf.LIMIT + 1\nfun c() = Kind.ONE\n")],
     &[("Conf.LIMIT", &["use.kt:1", "use.kt:2"]), ("Other.LIMIT", &[]), ("ONE", &["use.kt:3"])]),
    (&[("conf.swift", "struct Conf {\n  static let limit = 3\n}\nstruct Other { static let limit = 4 }\nenum Kind { case one, two }\n"), ("use.swift", "func a() -> Int { return f(Conf.limit) }\nfunc b() -> Int { return Conf.limit + 1 }\nfunc c() -> Kind { return Kind.one }\n")],
     &[("Conf.limit", &["use.swift:1", "use.swift:2"]), ("Other.limit", &[]), ("one", &["use.swift:3"])]),
    (&[("conf.php", "<?php\nclass Conf { const LIMIT = 3; }\nclass Other { const LIMIT = 4; }\nenum Kind { case One; }\n"), ("use.php", "<?php\nfunction a() { return f(Conf::LIMIT); }\nfunction b() { return Conf::LIMIT + 1; }\nfunction c() { return Kind::One; }\n")],
     &[("Conf::LIMIT", &["use.php:2", "use.php:3"]), ("Other::LIMIT", &[]), ("One", &["use.php:4"])]),
    (&[("conf.rb", "class Conf\n  LIMIT = 3\nend\nclass Other\n  LIMIT = 4\nend\n"), ("use.rb", "def a\n  f(Conf::LIMIT)\nend\ndef b\n  Conf::LIMIT + 1\nend\n")],
     &[("Conf::LIMIT", &["use.rb:2", "use.rb:5"]), ("Other::LIMIT", &[])]),
    (&[("conf.scala", "object Conf {\n  val Limit = 3\n}\nobject Other { val Limit = 4 }\n"), ("use.scala", "object Use {\n  def a() = f(Conf.Limit)\n  def b() = Conf.Limit + 1\n}\n")],
     &[("Conf.Limit", &["use.scala:2", "use.scala:3"]), ("Other.Limit", &[])]),
    (&[("conf.dart", "class Conf {\n  static const limit = 3;\n}\nclass Other { static const limit = 4; }\nenum Kind { one, two }\n"), ("use.dart", "import 'conf.dart';\nint a() { return f(Conf.limit); }\nint b() { return Conf.limit + 1; }\nKind c() { return Kind.one; }\n")],
     &[("Conf.limit", &["use.dart:2", "use.dart:3"]), ("Other.limit", &[]), ("one", &["use.dart:4"])]),
    (&[("src/conf.rs", "pub struct Conf;\nimpl Conf {\n    pub const LIMIT: u8 = 3;\n}\npub struct Other;\nimpl Other {\n    pub const LIMIT: u8 = 4;\n}\npub enum Kind { One, Two }\npub const MAX: u8 = 3;\n"), ("src/lib.rs", "mod conf;\nuse conf::{Conf, Kind};\nfn a() -> u8 { f(Conf::LIMIT) }\nfn b() -> u8 { Conf::LIMIT + 1 }\nfn c() -> Kind { Kind::One }\nfn d() -> u8 { conf::MAX }\n"), ("Cargo.toml", "[package]\nname = \"m\"\nversion = \"0.1.0\"\n")],
     &[("Conf::LIMIT", &["src/lib.rs:3", "src/lib.rs:4"]), ("Other::LIMIT", &[]), ("One", &["src/lib.rs:5"]), ("MAX", &["src/lib.rs:6"])]),
];

#[test]
fn every_use_is_found() {
    let mut wrong = Vec::new();
    for (files, symbols) in USED {
        let project = Project::new(files.iter().copied());
        for (symbol, lines) in *symbols {
            let callers = project.run(&["who-calls", symbol]);
            let is_place = |place: &&str| files.iter().any(|(file, _)| place.starts_with(file));
            let mut found = callers
                .lines()
                .filter_map(|line| line.split("  ").next())
                .filter(is_place)
                .collect::<Vec<_>>();
            found.sort_unstable();
            if found != *lines {
                wrong.push(format!("{symbol}: {lines:?}, not {callers}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
