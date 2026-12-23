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
