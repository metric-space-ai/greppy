//! `who-calls` lists every line a name is used in, with the definition around
//! it: outside of every function, twice in one, in a class body. Of names that
//! several folders or packages have, only the uses of the one asked for.

use std::path::{Path, PathBuf};
use std::process::Command;

/// File, source, name, and the lines that use it: `4 one` is line 4 in `one`,
/// `4` line 4 wherever it is.
type Uses = (
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
);

#[rustfmt::skip]
const USES: &[Uses] = &[
    ("a.py", "def run():\n    return 1\n\nrun()\nx = run()\n", "run", &["4", "5"]),
    ("a.js", "function run() {\n  return 1;\n}\nrun();\nconst x = run();\n", "run", &["4", "5"]),
    ("a.ts", "function run() {\n  return 1;\n}\nrun();\nconst x = run();\nclass A { y = run(); }\n", "run", &["4", "5", "6"]),
    ("a.rb", "def run\n  1\nend\nrun()\nx = run()\nclass A\n  run()\nend\n", "run", &["4", "5", "7"]),
    ("a.php", "<?php\nfunction run() {\n  return 1;\n}\nrun();\n$x = run();\n", "run", &["5", "6"]),
    ("a.sh", "run() {\n  echo 1\n}\nrun\nx=$(run)\n", "run", &["4", "5"]),
    ("a.lua", "local function run()\n  return 1\nend\nrun()\nlocal x = run()\n", "run", &["4", "5"]),
    ("a.R", "run <- function() {\n  1\n}\nrun()\nx <- run()\n", "run", &["4", "5"]),
    ("a.jl", "function run()\n  1\nend\nrun()\nx = run()\n", "run", &["4", "5"]),
    ("a.dart", "int run() {\n  return 1;\n}\nfinal x = run();\nclass A {\n  final y = run();\n}\n", "run", &["4", "6"]),
    ("a.kt", "fun run(): Int {\n  return 1\n}\nval x = run()\nclass A {\n  val y = run()\n  init { run() }\n}\n", "run", &["4", "6", "7"]),
    ("a.swift", "func run() -> Int {\n  return 1\n}\nlet x = run()\nrun()\nclass A {\n  let y = run()\n}\n", "run", &["4", "5", "7"]),
    ("a.scala", "object U {\n  def run(): Int = {\n    1\n  }\n  val x = run()\n}\n", "run", &["5"]),
    ("a.c", "int run(void) {\n  return 1;\n}\nint (*p)(void) = run;\n", "run", &["4"]),
    ("a.cpp", "int run() {\n  return 1;\n}\nint x = run();\nstruct A {\n  int y = run();\n};\n", "run", &["4", "6"]),
    ("a.go", "package a\n\nfunc run() int {\n\treturn 1\n}\n\nvar x = run()\n", "run", &["7"]),
    ("A.java", "class A {\n  static int run() {\n    return 1;\n  }\n  int y = run();\n  static { run(); }\n}\n", "run", &["5", "6"]),
    ("A.cs", "class A {\n  static int Run() {\n    return 1;\n  }\n  int y = Run();\n  int P => Run();\n}\n", "Run", &["5", "6"]),
    ("a.rs", "const fn run() -> u8 {\n    1\n}\nconst X: u8 = run();\nstatic Y: u8 = run();\n", "run", &["4", "5"]),
    ("CMakeLists.txt", "function(run name)\n  message(${name})\nendfunction()\nrun(core)\nif(X)\n  run(web)\nendif()\n", "run", &["4", "6"]),
    ("a.ex", "defmodule A do\n  def run do\n    1\n  end\nend\n\nA.run()\nx = A.run()\n", "run", &["7", "8"]),
    ("a.exs", "defmodule A do\n  def run do\n    1\n  end\nend\n\nA.run()\n", "run", &["7"]),
    ("a.groovy", "def run() {\n  return 1\n}\nrun()\ndef x = run()\n", "run", &["4", "5"]),
    ("a.ps1", "function Run-It {\n  return 1\n}\nRun-It\n$x = Run-It\n", "Run-It", &["4", "5"]),
    ("a.tcl", "proc run {} {\n  return 1\n}\nrun\nset x [run]\n", "run", &["4", "5"]),
    ("a.hs", "module A where\nrun :: Int -> Int\nrun x = x\ny = run 2\n", "run", &["4"]),
    ("a.ml", "let run x =\n  x\nlet y = run 2\nlet () = ignore (run 3)\n", "run", &["3", "4"]),
    ("a.fs", "module A\nlet run x =\n  x\nlet y = run 2\nrun 3 |> ignore\n", "run", &["4", "5"]),
    ("a.clj", "(ns a)\n(defn run [x]\n  x)\n(run 2)\n(def y (run 3))\n", "run", &["4", "5"]),
    ("a.scm", "(define (run x)\n  x)\n(run 2)\n(define y (run 3))\n", "run", &["3", "4"]),
    ("a.lisp", "(defun run (x)\n  x)\n(run 2)\n(defvar y (run 3))\n", "run", &["3", "4"]),
    ("a.cr", "def run\n  1\nend\nrun()\nx = run()\n", "run", &["4", "5"]),
    ("a.d", "module a;\nint run() {\n  return 1;\n}\nint x = run();\n", "run", &["5"]),
    ("a.zig", "fn run() u8 {\n    return 1;\n}\nconst x = run();\n", "run", &["4"]),
    ("a.gd", "func run():\n\treturn 1\nvar x = run()\n", "run", &["3"]),
    ("a.m", "int run(void) {\n  return 1;\n}\nstatic int (*p)(void) = run;\n", "run", &["4"]),
    ("a.nix", "let\n  run = x: x;\nin run 2\n", "run", &["3"]),
    ("a.sol", "contract A {\n  function run() public pure returns (uint) {\n    return 1;\n  }\n  uint y = run();\n}\n", "run", &["5"]),
    ("a.f90", "program a\n  call run()\ncontains\n  subroutine run()\n    print *, 1\n  end subroutine run\nend program a\n", "run", &["2"]),
    ("a.erl", "-module(a).\nrun() -> 1.\nother() -> run().\n", "run", &["3"]),
    ("a.vue", "<template><p/></template>\n<script>\nfunction run() {\n  return 1;\n}\nrun();\nconst x = run();\n</script>\n", "run", &["6", "7"]),
    ("a.pas", "program a;\nfunction run: Integer;\nbegin\n  run := 1;\nend;\nbegin\n  run;\nend.\n", "run", &["7"]),
    ("a.py", "def run():\n    return 1\ndef one():\n    run()\n    run()\ndef two():\n    run()\n", "run", &["4 one", "5 one", "7 two"]),
    ("a.js", "function run() { return 1; }\nfunction one() {\n  run();\n  run();\n}\nconst two = () => {\n  run();\n};\n", "run", &["3 one", "4 one", "7 two"]),
    ("a.rb", "def run\n  1\nend\ndef one\n  run()\n  run()\nend\ndef two\n  run()\nend\n", "run", &["5 one", "6 one", "9 two"]),
    ("a.php", "<?php\nfunction run() { return 1; }\nfunction one() {\n  run();\n  run();\n}\nfunction two() {\n  run();\n}\n", "run", &["4 one", "5 one", "8 two"]),
    ("a.sh", "run() { echo 1; }\none() {\n  run\n  run\n}\ntwo() {\n  run\n}\n", "run", &["3 one", "4 one", "7 two"]),
    ("a.lua", "local function run() return 1 end\nlocal function one()\n  run()\n  run()\nend\nlocal two = function()\n  run()\nend\n", "run", &["3 one", "4 one", "7 two"]),
    ("a.R", "run <- function() 1\none <- function() {\n  run()\n  run()\n}\ntwo <- function() {\n  run()\n}\n", "run", &["3 one", "4 one", "7 two"]),
    ("a.jl", "function run()\n  1\nend\nfunction one()\n  run()\n  run()\nend\ntwo() = run()\n", "run", &["5 one", "6 one", "8 two"]),
    ("a.dart", "int run() => 1;\nvoid one() {\n  run();\n  run();\n}\nint two() => run();\n", "run", &["3 one", "4 one", "6 two"]),
    ("a.kt", "fun run() = 1\nfun one() {\n  run()\n  run()\n}\nfun two() = run()\n", "run", &["3 one", "4 one", "6 two"]),
    ("a.swift", "func run() -> Int { return 1 }\nfunc one() {\n  run()\n  run()\n}\nfunc two() -> Int { run() }\n", "run", &["3 one", "4 one", "6 two"]),
    ("a.scala", "object U {\n  def run(): Int = 1\n  def one() = {\n    run()\n    run()\n  }\n  def two() = run()\n}\n", "run", &["4 one", "5 one", "7 two"]),
    ("a.c", "int run(void) { return 1; }\nvoid one(void) {\n  run();\n  run();\n}\nint two(void) { return run(); }\n", "run", &["3 one", "4 one", "6 two"]),
    ("a.go", "package a\n\nfunc run() int { return 1 }\nfunc one() {\n\trun()\n\trun()\n}\nfunc two() int { return run() }\n", "run", &["5 one", "6 one", "8 two"]),
    ("A.java", "class A {\n  int run() { return 1; }\n  void one() {\n    run();\n    run();\n  }\n  int two() { return run(); }\n}\n", "run", &["4 one", "5 one", "7 two"]),
    ("A.cs", "class A {\n  int run() { return 1; }\n  void one() {\n    run();\n    run();\n  }\n  int two() => run();\n}\n", "run", &["4 one", "5 one", "7 two"]),
    ("a.rs", "fn run() -> u8 { 1 }\nfn one() {\n    run();\n    run();\n}\nfn two() -> u8 { run() }\n", "run", &["3 one", "4 one", "6 two"]),
    ("a.zig", "fn run() u8 { return 1; }\nfn one() void {\n    _ = run();\n    _ = run();\n}\nfn two() u8 { return run(); }\n", "run", &["3 one", "4 one", "6 two"]),
    ("a.ex", "defmodule A do\n  def run do\n    1\n  end\n  def one do\n    run()\n    run()\n  end\n  def two, do: run()\nend\n", "run", &["6 one", "7 one", "9 two"]),
    ("a.erl", "-module(a).\nrun() -> 1.\none() ->\n  run(),\n  run().\ntwo() -> run().\n", "run", &["4 one", "5 one", "6 two"]),
    ("a.hs", "module A where\nrun :: Int -> Int\nrun x = x\none y = run 1 +\n  run 2\ntwo = run 3\n", "run", &["4 one", "5 one", "6 two"]),
    ("a.ml", "let run x = x\nlet one () =\n  ignore (run 1);\n  ignore (run 2)\nlet two () = run 3\n", "run", &["3 one", "4 one", "5 two"]),
    ("a.fs", "module A\nlet run x = x\nlet one () =\n  run 1 |> ignore\n  run 2\nlet two () = run 3\n", "run", &["4 one", "5 one", "6 two"]),
    ("a.clj", "(ns a)\n(defn run [x] x)\n(defn one []\n  (run 1)\n  (run 2))\n(defn two [] (run 3))\n", "run", &["4 one", "5 one", "6 two"]),
    ("a.scm", "(define (run x) x)\n(define (one)\n  (run 1)\n  (run 2))\n(define (two) (run 3))\n", "run", &["3 one", "4 one", "5 two"]),
    ("a.lisp", "(defun run (x) x)\n(defun one ()\n  (run 1)\n  (run 2))\n(defun two () (run 3))\n", "run", &["3 one", "4 one", "5 two"]),
    ("a.rkt", "#lang racket\n(define (run x) x)\n(define (one)\n  (run 1)\n  (run 2))\n(define (two) (run 3))\n", "run", &["4 one", "5 one", "6 two"]),
    ("a.cr", "def run\n  1\nend\ndef one\n  run()\n  run()\nend\ndef two\n  run()\nend\n", "run", &["5 one", "6 one", "9 two"]),
    ("a.d", "module a;\nint run() { return 1; }\nvoid one() {\n  run();\n  run();\n}\nint two() { return run(); }\n", "run", &["4 one", "5 one", "7 two"]),
    ("a.gd", "func run():\n\treturn 1\nfunc one():\n\trun()\n\trun()\nfunc two():\n\treturn run()\n", "run", &["4 one", "5 one", "7 two"]),
    ("a.m", "int run(void) { return 1; }\nvoid one(void) {\n  run();\n  run();\n}\nint two(void) { return run(); }\n", "run", &["3 one", "4 one", "6 two"]),
    ("a.sol", "contract A {\n  function run() public pure returns (uint) { return 1; }\n  function one() public pure {\n    run();\n    run();\n  }\n  function two() public pure returns (uint) { return run(); }\n}\n", "run", &["4 one", "5 one", "7 two"]),
    ("a.groovy", "def run() { return 1 }\ndef one() {\n  run()\n  run()\n}\ndef two() { return run() }\n", "run", &["3 one", "4 one", "6 two"]),
    ("a.ps1", "function run { return 1 }\nfunction one {\n  run\n  run\n}\nfunction two { run }\n", "run", &["3 one", "4 one", "6 two"]),
    ("a.tcl", "proc run {} { return 1 }\nproc one {} {\n  run\n  run\n}\nproc two {} { run }\n", "run", &["3 one", "4 one", "6 two"]),
    ("a.elm", "module A exposing (..)\nrun x = x\none =\n    run 1 +\n    run 2\ntwo = run 3\n", "run", &["4 one", "5 one", "6 two"]),
    ("a.f90", "module a\ncontains\n  subroutine run()\n    print *, 1\n  end subroutine run\n  subroutine one()\n    call run()\n    call run()\n  end subroutine one\n  subroutine two()\n    call run()\n  end subroutine two\nend module a\n", "run", &["7 one", "8 one", "11 two"]),
    ("CMakeLists.txt", "function(run x)\nendfunction()\nfunction(one)\n  run(a)\n  run(b)\nendfunction()\nmacro(two)\n  run(c)\nendmacro()\n", "run", &["4 one", "5 one", "8 two"]),
    ("a.sql", "CREATE FUNCTION run() RETURNS int AS $$ SELECT 1 $$ LANGUAGE sql;\nCREATE VIEW one AS\n  SELECT run() a,\n  run() b;\nCREATE VIEW two AS SELECT run();\n", "run", &["3 one", "4 one", "5 two"]),
    ("Makefile", "run:\n\techo 1\none: run\n\techo 2\ntwo: run\n\techo 3\n", "run", &["3 one", "5 two"]),
    ("a.java", "class Box { static int LIMIT = 1; }\nclass Run {\n  Box b;\n  int c = Box.LIMIT;\n}\n", "Box", &["3 Run", "4 Run"]),
    ("a.java", "class Box { static int LIMIT = 1; }\nclass Run {\n  Box b;\n  int c = Box.LIMIT;\n}\n", "LIMIT", &["4 Run"]),
    ("a.kt", "class Box\nconst val LIMIT = 1\nclass Run {\n  val b: Box? = null\n  val c = LIMIT\n}\n", "Box", &["4 Run"]),
    ("a.kt", "class Box\nconst val LIMIT = 1\nclass Run {\n  val b: Box? = null\n  val c = LIMIT\n}\n", "LIMIT", &["5 Run"]),
    ("a.scala", "class Box\nclass Run {\n  val b: Box = null\n}\n", "Box", &["3 Run"]),
    ("a.cs", "class Box { public const int LIMIT = 1; }\nclass Run {\n  Box b;\n  int c = Box.LIMIT;\n}\n", "Box", &["3 Run", "4 Run"]),
    ("a.cs", "class Box { public const int LIMIT = 1; }\nclass Run {\n  Box b;\n  int c = Box.LIMIT;\n}\n", "LIMIT", &["4 Run"]),
    ("a.php", "<?php\nclass Box { const LIMIT = 1; }\nclass Run {\n  private Box $b;\n  private $c = Box::LIMIT;\n}\n", "Box", &["4 Run", "5 Run"]),
    ("a.php", "<?php\nclass Box { const LIMIT = 1; }\nclass Run {\n  private Box $b;\n  private $c = Box::LIMIT;\n}\n", "LIMIT", &["5 Run"]),
    ("a.py", "LIMIT = 1\nclass Box:\n    pass\nclass Run:\n    b: Box\n    c = LIMIT\n", "Box", &["5 Run"]),
    ("a.py", "LIMIT = 1\nclass Box:\n    pass\nclass Run:\n    b: Box\n    c = LIMIT\n", "LIMIT", &["6 Run"]),
    ("a.ts", "class Box {}\nconst LIMIT = 1;\nclass Run {\n  b: Box;\n  c = LIMIT;\n}\n", "Box", &["4 Run"]),
    ("a.ts", "class Box {}\nconst LIMIT = 1;\nclass Run {\n  b: Box;\n  c = LIMIT;\n}\n", "LIMIT", &["5 Run"]),
    ("a.rb", "LIMIT = 1\nclass Box; end\nclass Run\n  B = Box\n  C = LIMIT\nend\n", "Box", &["4 Run"]),
    ("a.rb", "LIMIT = 1\nclass Box; end\nclass Run\n  B = Box\n  C = LIMIT\nend\n", "LIMIT", &["5 Run"]),
    ("a.swift", "class Box {}\nlet LIMIT = 1\nclass Run {\n  var b: Box?\n  var c = LIMIT\n}\n", "Box", &["4 Run"]),
    ("a.swift", "class Box {}\nlet LIMIT = 1\nclass Run {\n  var b: Box?\n  var c = LIMIT\n}\n", "LIMIT", &["5 Run"]),
    ("a.go", "package a\n\ntype Box struct{}\n\ntype Run struct {\n\tb Box\n}\n", "Box", &["6 Run"]),
    ("a.rs", "struct Box1;\nstruct Run {\n    b: Box1,\n}\n", "Box1", &["3 Run"]),
    ("a.cpp", "struct Box {};\nstruct Run {\n  Box b;\n};\n", "Box", &["3 Run"]),
    ("a.c", "struct Box { int a; };\nstruct Run {\n  struct Box b;\n};\n", "Box", &["3 Run"]),
    ("a.dart", "class Box {}\nconst LIMIT = 1;\nclass Run {\n  Box? b;\n  int c = LIMIT;\n}\n", "Box", &["4 Run"]),
    ("a.dart", "class Box {}\nconst LIMIT = 1;\nclass Run {\n  Box? b;\n  int c = LIMIT;\n}\n", "LIMIT", &["5 Run"]),
    ("a.groovy", "class Box { }\nclass Run {\n  Box b\n}\n", "Box", &["3 Run"]),
    ("a.proto", "syntax = \"proto3\";\nmessage Box { int32 a = 1; }\nmessage Run {\n  Box b = 1;\n}\n", "Box", &["4 Run"]),
    ("a.sol", "contract Box {}\ncontract Run {\n  Box b;\n}\n", "Box", &["3 Run"]),
    ("a.graphql", "type Box { a: Int }\ntype Run {\n  b: Box\n}\n", "Box", &["3 Run"]),
    ("a.cr", "class Box\nend\nclass Run\n  @b : Box?\nend\n", "Box", &["4 Run"]),
    ("a.d", "module a;\nstruct Box { int a; }\nstruct Run {\n  Box b;\n}\n", "Box", &["4 Run"]),
    ("a.jl", "struct Box\n  a::Int\nend\nstruct Run\n  b::Box\nend\n", "Box", &["5 Run"]),
    ("a.hs", "module A where\ndata Box = Box1 Int\ndata Run = Run\n  { b :: Box }\n", "Box", &["4 Run"]),
    ("a.fs", "module A\ntype Box = { A: int }\ntype Run =\n  { B: Box }\n", "Box", &["4 Run"]),
    ("a.ml", "type box = { a: int }\ntype run = {\n  b: box;\n}\n", "box", &["3 run"]),
];

/// Extension, what `p` and `q` both define, what in each of them uses it, and
/// the name. `{d}` is the package.
type Twins = (&'static str, &'static str, &'static str, &'static str);

#[rustfmt::skip]
const TWINS: &[Twins] = &[
    ("go", "package {d}\n\nfunc half(a int) int { return a }\n", "package {d}\n\nfunc run() int { return half(1) }\n", "half"),
    ("go", "package {d}\n\nconst Limit = 1\n", "package {d}\n\nfunc run() int { return Limit }\n", "Limit"),
    ("go", "package {d}\n\ntype Box struct { A int }\n", "package {d}\n\nfunc run(b Box) int { return b.A }\n", "Box"),
    ("go", "package {d}\n\nvar limit = 1\n", "package {d}\n\nvar run = limit\n", "limit"),
    ("java", "package {d};\nclass Box { int a; }\n", "package {d};\nclass Run { Box b; }\n", "Box"),
    ("java", "package {d};\nclass Box { static int half(int a) { return a; } static int LIMIT = 1; }\n", "package {d};\nclass Run { int b() { return Box.half(1); } }\n", "half"),
    ("java", "package {d};\nclass Box { static int half(int a) { return a; } static int LIMIT = 1; }\n", "package {d};\nclass Run { int b() { return Box.LIMIT; } }\n", "LIMIT"),
    ("java", "package {d};\nclass Box { int a; }\n", "package {d};\nclass Run { Object b() { return new Box(); } }\n", "Box"),
    ("kt", "package {d}\nfun half(a: Int) = a\n", "package {d}\nfun run() = half(1)\n", "half"),
    ("kt", "package {d}\nval limit = 1\n", "package {d}\nfun run() = limit\n", "limit"),
    ("kt", "package {d}\nclass Box\n", "package {d}\nfun run(b: Box) = b\n", "Box"),
    ("scala", "package {d}\nclass Box\n", "package {d}\nclass Run { val b: Box = null }\n", "Box"),
    ("cs", "namespace {d};\nclass Box { }\n", "namespace {d};\nclass Run { Box b; }\n", "Box"),
    ("cs", "namespace {d};\nclass Box { public static int Half() { return 1; } }\n", "namespace {d};\nclass Run { int R() { return Box.Half(); } }\n", "Half"),
    ("swift", "func half(_ a: Int) -> Int { return a }\n", "func run() -> Int { return half(1) }\n", "half"),
    ("swift", "class Box { }\n", "class Run { var b: Box? }\n", "Box"),
    ("php", "<?php\nnamespace {d};\nclass Box { }\n", "<?php\nnamespace {d};\nclass Run { function r(): Box { return new Box(); } }\n", "Box"),
    ("php", "<?php\nnamespace {d};\nfunction half() { return 1; }\n", "<?php\nnamespace {d};\nfunction run() { return half(); }\n", "half"),
    ("groovy", "package {d}\nclass Box { }\n", "package {d}\nclass Run { Box b }\n", "Box"),
    ("proto", "syntax = \"proto3\";\npackage {d};\nmessage Box { int32 a = 1; }\n", "syntax = \"proto3\";\npackage {d};\nmessage Run { Box b = 1; }\n", "Box"),
    ("R", "half <- function() 1\n", "run <- function() half()\n", "half"),
    ("sol", "contract Box { }\n", "import \"./a.sol\";\ncontract Run { Box b; }\n", "Box"),
    ("c", "int half(int a) { return a; }\n", "int half(int a);\nint run(void) { return half(1); }\n", "half"),
    ("h", "struct Box { int a; };\n", "#include \"a.h\"\nint run(struct Box *b) { return b->a; }\n", "Box"),
    ("hpp", "class Box { int a; };\n", "#include \"a.hpp\"\nint run(Box *b) { return 1; }\n", "Box"),
    ("tf", "variable \"half\" {}\n", "output \"run\" { value = var.half }\n", "half"),
];

struct Project {
    dir: tempfile::TempDir,
}

impl Project {
    fn new(files: impl IntoIterator<Item = (String, String)>) -> Self {
        let project = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        for (file, source) in files {
            let path = project.root().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, source).unwrap();
        }
        let git = Command::new("git")
            .args(["init", "-q"])
            .arg(project.root())
            .status();
        assert!(git.unwrap().success());
        project
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    fn users(&self, name: &str) -> Vec<String> {
        self.ask(&["who-calls", name])
    }

    /// The lines of the answer.
    fn ask(&self, arguments: &[&str]) -> Vec<String> {
        let store: &Path = &self.dir.path().join("store");
        std::fs::create_dir_all(store).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_greppy"))
            .args(arguments)
            .current_dir(self.root())
            .env("GREPPY_STORE_DIR", store)
            .env("GREPPY_TEST_SKIP_INFERENCE", "1")
            .output()
            .unwrap();
        let answer = String::from_utf8_lossy(&output.stdout).into_owned();
        answer.lines().map(str::to_owned).collect()
    }
}

#[test]
fn every_line_that_uses_a_name_is_listed_with_its_place() {
    // The names differ from file to file, so that no answer comes from another.
    let name = |at: usize, name: &str| {
        let letter = |at: usize| (b'a' + at as u8) as char;
        format!("{name}x{}{}", letter(at / 26), letter(at % 26))
    };
    let project = Project::new(
        USES.iter()
            .enumerate()
            .map(|(at, (file, source, used, _))| {
                let source = source.replace(used, &name(at, used));
                (format!("d{at}/{file}"), source)
            }),
    );
    let mut wrong = Vec::new();
    for (at, (file, _, used, expected)) in USES.iter().enumerate() {
        let answer = project.users(&name(at, used));
        let place = format!("d{at}/{file}:");
        let mut found: Vec<(usize, &str)> = answer
            .iter()
            .filter_map(|line| {
                line.strip_prefix("possible caller: ")
                    .unwrap_or(line)
                    .strip_prefix(&place)
            })
            .filter_map(|line| {
                let mut words = line.split_whitespace();
                Some((words.next()?.parse().ok()?, words.next().unwrap_or("")))
            })
            .collect();
        found.sort_unstable();
        found.dedup_by_key(|(line, _)| *line);
        let fits = found.len() == expected.len()
            && found.iter().zip(*expected).all(|((line, user), expected)| {
                let (at, by) = expected.split_once(' ').unwrap_or((expected, ""));
                let own = user.rsplit("::").next().unwrap_or(user);
                line.to_string() == at && (by.is_empty() || own == by)
            });
        if !fits {
            wrong.push(format!(
                "{file} {used}: {expected:?}\n{}",
                answer.join("\n")
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn of_two_folders_with_the_same_names_each_uses_its_own() {
    let file = |at: usize, folder: &str, file: &str| format!("d{at}/{folder}/{file}");
    let user = |extension: &str| match extension {
        "h" => "b.c".to_string(),
        "hpp" => "b.cpp".to_string(),
        _ => format!("b.{extension}"),
    };
    let mut files = Vec::new();
    for (at, (extension, defines, uses, name)) in TWINS.iter().enumerate() {
        for folder in ["p", "q"] {
            let own = |source: &str| {
                source
                    .replace("{d}", &format!("{folder}{at}"))
                    .replace(name, &format!("{name}{at}"))
            };
            files.push((file(at, folder, &format!("a.{extension}")), own(defines)));
            files.push((file(at, folder, &user(extension)), own(uses)));
        }
    }
    let project = Project::new(files);
    let mut wrong = Vec::new();
    for (at, (extension, _, _, name)) in TWINS.iter().enumerate() {
        for folder in ["p", "q"] {
            let defined = file(at, folder, &format!("a.{extension}"));
            let answer = project.users(&format!("{defined}::{name}{at}"));
            let here = format!("{}:", file(at, folder, &user(extension)));
            let there = format!("d{at}/{}/b.", if folder == "p" { "q" } else { "p" });
            if !answer.iter().any(|line| line.starts_with(&here))
                || answer.iter().any(|line| line.contains(&there))
            {
                wrong.push(format!("{defined} {name}\n{}", answer.join("\n")));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn an_import_says_which_of_two_is_meant() {
    let files = [
        ("go.mod", "module m\n"),
        ("root.go", "package m\n\ntype Box struct{}\n\nfunc Half() int { return 1 }\n"),
        ("a/util/a.go", "package util\n\ntype Box struct{}\n\nfunc Half() int { return 1 }\n\nfunc New() *Box { return nil }\n\nfunc (b *Box) Go() {}\n"),
        ("b/util/a.go", "package util\n\ntype Box struct{}\n\nfunc Half() int { return 1 }\n\nfunc New() *Box { return nil }\n\nfunc (b *Box) Go() {}\n"),
        ("z/z.go", "package z\n\nimport (\n\t\"m\"\n\tu \"m/b/util\"\n)\n\nfunc run(b u.Box, c m.Box) int {\n\tu.New().Go()\n\treturn u.Half() + m.Half()\n}\n"),
        ("com/p/Box.java", "package com.p;\npublic class Box { public static int half() { return 1; } }\n"),
        ("com/q/Box.java", "package com.q;\npublic class Box { public static int half() { return 1; } }\n"),
        ("com/r/Run.java", "package com.r;\nimport com.q.Box;\nclass Run {\n  Box b;\n  int c() { return Box.half(); }\n}\n"),
        ("inc/a.h", "struct Kiste { int a; };\n"),
        ("inc/b.h", "struct Kiste { int b; };\n"),
        ("src/c.c", "#include \"../inc/b.h\"\nint run(struct Kiste *k) { return k->b; }\n"),
        ("net/main.tf", "resource \"aws_vpc\" \"main\" {}\nresource \"aws_subnet\" \"main\" {\n  vpc = aws_vpc.main.id\n}\nresource \"aws_route\" \"r\" {\n  net = aws_subnet.main.id\n}\n"),
    ];
    let project = Project::new(files.map(|(file, source)| (file.into(), source.into())));
    let mut wrong = Vec::new();
    for (name, expected) in [
        ("root.go::Box", "z/z.go:8"),
        ("root.go::Half", "z/z.go:10"),
        ("a/util/a.go::Half", ""),
        ("b/util/a.go::Half", "z/z.go:10"),
        ("a/util/a.go::Box.Go", ""),
        ("b/util/a.go::Box.Go", "z/z.go:9"),
        ("com/p/Box.java::Box", ""),
        ("com/q/Box.java::Box", "com/r/Run.java:4 com/r/Run.java:5"),
        ("com/p/Box.java::half", ""),
        ("com/q/Box.java::half", "com/r/Run.java:5"),
        ("inc/a.h::Kiste", ""),
        ("inc/b.h::Kiste", "src/c.c:2"),
        ("aws_vpc.main", "net/main.tf:3"),
        ("aws_subnet.main", "net/main.tf:6"),
    ] {
        let answer = project.users(name);
        let places = answer
            .iter()
            .filter_map(|line| line.split_whitespace().next());
        let places: Vec<_> = places.filter(|place| place.contains(':')).collect();
        if places.join(" ") != expected {
            wrong.push(format!("{name}: {expected}\n{}", answer.join("\n")));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_constructor_of_cpp_is_called_where_an_object_is_made() {
    let project = Project::new(
        [
            ("box.h", "struct Box { Box(int a = 0); };\nnamespace n { struct Low { Low() {} }; }\nstruct Plain { int a; };\ntypedef int size;\n"),
            ("box.cpp", "#include \"box.h\"\nBox::Box(int a) {}\n"),
            ("use.cpp", "#include \"box.h\"\nvoid f(Box* given) {\n  Box* a = new Box(1);\n  Box b(1);\n  Box c{1};\n  Box d;\n  Box* e = given;\n  auto* g = new n::Low();\n  auto* p = new Plain;\n  Plain q;\n  size s;\n}\n"),
        ]
        .map(|(file, text)| (file.to_owned(), text.to_owned())),
    );
    assert_eq!(
        places(&project.users("box.cpp::Box::Box")),
        "use.cpp:3 use.cpp:4 use.cpp:5 use.cpp:6"
    );
    assert_eq!(places(&project.users("box.h::n.Low::Low")), "use.cpp:8");
    assert_eq!(
        places(&project.users("box.h::Plain")),
        "use.cpp:9 use.cpp:10"
    );
    assert_eq!(places(&project.users("box.h::size")), "use.cpp:11");
}

#[test]
fn a_name_from_elsewhere_is_not_the_one_of_the_project() {
    let project = Project::new(
        [
            ("shop/__init__.py", ""),
            // Not what `import datetime` gives.
            ("shop/datetime.py", "def date(x):\n    return x\n"),
            ("shop/filters.py", "def time(x):\n    return x\ndef total(x):\n    return x\n"),
            ("shop/app/__init__.py", ""),
            ("shop/app/models.py", "class Nice:\n    pass\n"),
            (
                "use.py",
                "import datetime\nfrom datetime import time\ndef f():\n    return datetime.date(1), time(2), datetime.total(3)\n",
            ),
            (
                "own.py",
                "from shop.datetime import date\nfrom shop import filters\nfrom shop.filters import time\ndef g():\n    return date(1), time(2), filters.total(3)\n",
            ),
            // `shop` may be on the path of Python.
            ("shop/other.py", "from app.models import Nice\ndef h():\n    return Nice()\n"),
        ]
        .map(|(file, text)| (file.to_owned(), text.to_owned())),
    );
    assert_eq!(
        places(&project.users("shop/datetime.py::date")),
        "own.py:1 own.py:5"
    );
    assert_eq!(
        places(&project.users("shop/filters.py::time")),
        "own.py:3 own.py:5"
    );
    assert_eq!(places(&project.users("shop/filters.py::total")), "own.py:5");
    assert_eq!(
        places(&project.users("shop/app/models.py::Nice")),
        "shop/other.py:1 shop/other.py:3"
    );
}

#[test]
fn what_a_function_defines_is_not_used_by_other_files() {
    let files = [
        (
            "a.py",
            "def f():\n    def helper():\n        pass\n    helper()\n",
        ),
        (
            "b.py",
            "def g(helper=None):\n    return other.helper()\ndef h():\n    helper()\n",
        ),
        (
            "a.ts",
            "test('x', () => {\n  type Shape = string;\n  const s: Shape = 'a';\n});\n",
        ),
        (
            "b.ts",
            "import { Shape } from 'shapes';\nexport function g(x: Shape) {}\n",
        ),
        (
            "a.rs",
            "fn f() {\n    struct Unit;\n    let _u = Unit;\n}\n",
        ),
        ("b.rs", "use other::Unit;\nfn g(_: Unit) {}\n"),
        // In Bash it is there for all.
        ("a.sh", "setup() {\n  log() {\n    echo\n  }\n}\n"),
        ("b.sh", "log\n"),
    ];
    let project = Project::new(files.map(|(file, text)| (file.to_owned(), text.to_owned())));
    for (name, users) in [
        ("a.py::helper", "a.py:4"),
        ("a.ts::Shape", "a.ts:3"),
        ("a.rs::Unit", "a.rs:3"),
        ("a.sh::log", "b.sh:1"),
    ] {
        assert_eq!(places(&project.users(name)), users, "{name}");
    }
}

#[test]
fn new_means_the_own_class_also_without_a_constructor() {
    let files = [
        ("A.java", "package p;\nclass A {\n  void f() { new Base(); }\n  static class Base { int v; }\n}\n"),
        ("B.java", "package p;\nclass B {\n  void g() { new Base(1); }\n  static class Base { Base(int b) {} }\n}\n"),
        ("A.cs", "namespace P { class A {\n  void F() { new Base(); }\n  class Base { public int V; }\n} }\n"),
        ("B.cs", "namespace P { class B {\n  void G() { new Base(1); }\n  class Base { public Base(int b) {} }\n} }\n"),
        ("a.cpp", "namespace {\nstruct Base { int v; };\n}\nvoid f() { new Base(); }\n"),
        ("b.cpp", "namespace {\nstruct Base { Base(int b) {} };\n}\nvoid g() { new Base(1); }\n"),
        // The class of `far.h` has its constructor in `far.cpp`.
        ("far.h", "struct Far { Far(int b); };\n"),
        ("far.cpp", "#include \"far.h\"\nFar::Far(int b) {}\n"),
        ("near.cpp", "namespace {\nstruct Far { int v; };\n}\nvoid n() { Far(); }\n"),
        ("use.cpp", "#include \"far.h\"\nvoid h() { Far(2); }\n"),
    ];
    let project = Project::new(files.map(|(file, text)| (file.to_owned(), text.to_owned())));
    for (name, caller) in [
        ("A.java::Base", "A.java:3"),
        ("B.java::Base", "B.java:3"),
        ("A.cs::Base", "A.cs:2"),
        ("B.cs::Base", "B.cs:2"),
        ("a.cpp::Base", "a.cpp:4"),
        ("b.cpp::Base", "b.cpp:4"),
        ("far.cpp::Far", "use.cpp:2"),
        ("near.cpp::Far", "near.cpp:4"),
    ] {
        assert_eq!(places(&project.users(name)), caller, "{name}");
    }
}

#[test]
fn a_go_interface_leads_to_the_types_that_have_its_methods() {
    let files = [
        ("a.go", "package a\n\ntype Shape interface {\n\tArea() int\n\tName() string\n}\n\ntype Square struct{}\n\nfunc (s Square) Area() int { return 1 }\nfunc (s Square) Name() string { return \"\" }\n\ntype Field struct{}\n\nfunc (f Field) Area() int { return 2 }\n"),
        ("b.go", "package a\n\nfunc run(s Shape) int {\n\treturn s.Area()\n}\n"),
    ];
    let project = Project::new(files.map(|(file, source)| (file.into(), source.into())));
    let listed = |name: &str| {
        project
            .users(name)
            .iter()
            .any(|line| line.contains("b.go:4"))
    };
    assert!(listed("Shape.Area"));
    assert!(listed("Square.Area"));
    // `Field` has no `Name`, so it is no `Shape`.
    assert!(!listed("Field.Area"));
}

#[test]
fn a_struct_literal_and_a_pattern_use_the_fields_they_name() {
    let source = "pub struct Size {\n    pub high: u8,\n    pub wide: u8,\n}\nfn make(high: u8) -> Size {\n    Size { high, wide: 1 }\n}\nfn get(s: Size) -> u8 {\n    let Size { wide, .. } = s;\n    wide\n}\nimpl Size {\n    fn own() -> u8 {\n        Self { high: 1, wide: 2 }.wide\n    }\n}\nenum Kind {\n    A { deep: u8 },\n}\nfn take(kind: Kind) {\n    let Kind::A { deep: _ } = kind;\n}\n";
    let other =
        "pub struct Size {\n    pub wide: u8,\n}\nfn other() -> Size {\n    Size { wide: 1 }\n}\n";
    let caller = "mod b;\nfn named() -> b::Size {\n    b::Size { wide: 3 }\n}\n";
    let files = [("a.rs", source), ("b.rs", other), ("lib.rs", caller)];
    let project = Project::new(files.map(|(file, text)| (format!("src/{file}"), text.into())));
    for (name, expected) in [
        ("src/a.rs::Size.high", "src/a.rs:6 src/a.rs:14"),
        ("src/a.rs::Size.wide", "src/a.rs:6 src/a.rs:9 src/a.rs:14"),
        ("src/a.rs::deep", "src/a.rs:21"),
        ("src/b.rs::Size.wide", "src/b.rs:5 src/lib.rs:3"),
    ] {
        let answer = project.users(name);
        let places = answer
            .iter()
            .filter_map(|line| line.split_whitespace().next());
        let places: Vec<_> = places.filter(|place| place.contains(':')).collect();
        assert_eq!(places.join(" "), expected, "{name}\n{}", answer.join("\n"));
    }
}

#[test]
fn one_overload_is_asked_for_by_its_number() {
    let source = "int over(int x) {\n  return 1;\n}\nint over(double x) {\n  return 2;\n}\nint run() {\n  return over(1);\n}\n";
    let project = Project::new([("a.cpp".to_string(), source.to_string())]);
    let ask = |arguments: &[&str]| project.ask(arguments).join("\n");
    assert_eq!(ask(&["impact", "over#2"]), "a.cpp:7  run");
    assert_eq!(ask(&["impact", "over"]), "a.cpp:7  run");
    assert!(ask(&["path", "--from", "run", "--to", "over#2"]).contains("over#2"));
    let brief = ask(&["brief", "over#2"]);
    assert!(
        brief.contains("double x") && !brief.contains("int over(int x)"),
        "{brief}"
    );
}

#[test]
fn a_zig_struct_has_methods_constants_and_typed_values() {
    let shape = "const std = @import(\"std\");\npub const LIMIT = 9;\npub const Box = struct {\n    const Self = @This();\n    size: u8 = 1,\n    pub const LIMIT = 3;\n    pub fn make(n: u8) Box {\n        return Box{ .size = n };\n    }\n    pub fn area(self: *const Box) u8 {\n        return self.size + helper();\n    }\n    pub fn twice(self: Self) u8 {\n        return self.area() * 2;\n    }\n};\npub const Other = struct {\n    box: Box,\n    pub fn area(self: *Other) u8 {\n        return self.box.area();\n    }\n};\npub const Kind = enum { one, two };\npub fn List(comptime T: type) type {\n    return struct {\n        items: []T,\n        pub fn add(self: *@This()) void {\n            _ = self;\n        }\n    };\n}\nfn helper() u8 {\n    return 1;\n}\n";
    let main = "const shapes = @import(\"shape.zig\");\nconst Box = shapes.Box;\nfn run(b: Box, o: *shapes.Other) u8 {\n    const c = Box.make(1);\n    const l: shapes.List(u8) = undefined;\n    l.add();\n    if (Box.LIMIT > 2) return o.area();\n    return b.area() + c.twice();\n}\nfn all(boxes: []Box) void {\n    for (boxes) |box| {\n        _ = box.area();\n    }\n}\ntest \"areas\" {\n    _ = Box.make(2).area();\n}\n";
    let files = [("src/shape.zig", shape), ("src/main.zig", main)];
    let project = Project::new(files.map(|(file, text)| (file.to_string(), text.to_string())));
    for (name, expected) in [
        (
            "Box.area",
            "src/shape.zig:14 src/shape.zig:20 src/main.zig:8 src/main.zig:12 src/main.zig:16",
        ),
        ("Other.area", "src/main.zig:7"),
        ("Box.twice", "src/main.zig:8"),
        ("List.add", "src/main.zig:6"),
        ("Box.LIMIT", "src/main.zig:7"),
        ("Box.make", "src/main.zig:4 src/main.zig:16"),
    ] {
        let answer = project.users(name);
        let places = answer
            .iter()
            .filter_map(|line| line.split_whitespace().next());
        let places: Vec<_> = places.filter(|place| place.contains(':')).collect();
        assert_eq!(places.join(" "), expected, "{name}\n{}", answer.join("\n"));
    }
}

/// Each file `m` uses the `area` of `box` in the first line and that of `other`
/// in the second, by the module that the language writes before it.
#[test]
fn a_name_after_its_module_is_the_one_of_that_module() {
    let cases = [
        [
            ("box.ex", "defmodule App.Box do\n  def area(x), do: x\nend\n", "m.ex:5"),
            ("other.ex", "defmodule App.Other do\n  def area(x), do: x\nend\n", "m.ex:8"),
            ("m.ex", "defmodule App.Run do\n  alias App.{Box}\n  alias App.Other, as: O\n  def run do\n    Box.area(1)\n  end\n  def two do\n    1 |> O.area()\n  end\nend\n", ""),
        ],
        [
            ("Box.hs", "module Box where\narea :: Int -> Int\narea x = x\n", "M.hs:4"),
            ("Other.hs", "module Other where\narea :: Int -> Int\narea x = x\n", "M.hs:5"),
            ("M.hs", "module M where\nimport qualified Box\nimport qualified Other as O\nrun = Box.area 1\ntwo = O.area 1\n", ""),
        ],
        [
            ("src/Box.elm", "module Box exposing (area)\n\narea x =\n    x\n", "src/M.elm:7"),
            ("src/Other.elm", "module Other exposing (area)\n\narea x =\n    x\n", "src/M.elm:10"),
            ("src/M.elm", "module M exposing (..)\n\nimport Box\nimport Other as O\n\nrun =\n    Box.area 1\n\ntwo =\n    O.area 1\n", ""),
        ],
        [
            ("src/box.clj", "(ns box)\n(defn area [x] x)\n", "src/m.clj:4"),
            ("src/other.clj", "(ns other)\n(defn area [x] x)\n", "src/m.clj:5"),
            ("src/m.clj", "(ns m\n  (:require [box :as b]\n            [other]))\n(defn run [] (b/area 1))\n(defn two [] (other/area 1))\n", ""),
        ],
        [
            ("box.php", "<?php\nnamespace App\\Box;\nfunction area($x) {\n  return $x;\n}\n", "m.php:6"),
            ("other.php", "<?php\nnamespace App\\Other;\nfunction area($x) {\n  return $x;\n}\n", "m.php:4 m.php:9"),
            ("m.php", "<?php\nnamespace App;\nuse App\\Box;\nuse function App\\Other\\area;\nfunction run() {\n  return Box\\area(1);\n}\nfunction two() {\n  return area(1);\n}\n", ""),
        ],
        [
            ("box.ml", "let area x = x\n", "m.ml:2"),
            ("other.ml", "let area x = x\n", "m.ml:3"),
            ("m.ml", "module O = Other\nlet run () = Box.area 1\nlet two () = O.area 1\n", ""),
        ],
        [
            ("box.fs", "module Box\nlet area x = x\n", "m.fs:2"),
            ("other.fs", "module Other\nlet area x = x\n", "m.fs:3"),
            ("m.fs", "module M\nlet run () = Box.area 1\nlet two () = Other.area 1\n", ""),
        ],
        [
            ("box.jl", "module Box\nfunction area(x)\n  x\nend\nend\n", "m.jl:4"),
            ("other.jl", "module Other\nfunction area(x)\n  x\nend\nend\n", "m.jl:7"),
            ("m.jl", "include(\"box.jl\")\ninclude(\"other.jl\")\nfunction run()\n  Box.area(1)\nend\nfunction two()\n  Other.area(1)\nend\n", ""),
        ],
        [
            ("box.cr", "module Box\n  def self.area(x)\n    x\n  end\nend\n", "m.cr:2"),
            ("other.cr", "module Other\n  def self.area(x)\n    x\n  end\nend\n", "m.cr:5"),
            ("m.cr", "def run\n  Box.area(1)\nend\ndef two\n  Other.area(1)\nend\n", ""),
        ],
        [
            ("box.h", "namespace box {\ninline int area(int x) { return x; }\n}\n", "m.cpp:5"),
            ("other.h", "namespace other {\ninline int area(int x) { return x; }\n}\n", "m.cpp:8"),
            ("m.cpp", "#include \"box.h\"\n#include \"other.h\"\nnamespace o = other;\nint run() {\n  return box::area(1);\n}\nint two() {\n  return o::area(1);\n}\n", ""),
        ],
        [
            ("box.gd", "class_name Box\nstatic func area(x):\n\treturn x\n", "m.gd:2"),
            ("other.gd", "class_name Other\nstatic func area(x):\n\treturn x\n", "m.gd:4"),
            ("m.gd", "func run():\n\treturn Box.area(1)\nfunc two():\n\treturn Other.area(1)\n", ""),
        ],
        [
            ("box.d", "module box;\nint area(int x) { return x; }\n", "m.d:4"),
            ("other.d", "module other;\nint area(int x) { return x; }\n", "m.d:5"),
            ("m.d", "module m;\nimport box;\nstatic import other;\nint run() { return box.area(1); }\nint two() { return other.area(1); }\n", ""),
        ],
        [
            ("box.ts", "export namespace Box {\n  export function area(x: number) {\n    return x;\n  }\n}\n", "m.ts:4"),
            ("other.ts", "export const Other = {\n  area(x: number) {\n    return x;\n  },\n};\n", "m.ts:7"),
            ("m.ts", "import { Box } from './box';\nimport { Other } from './other';\nfunction run() {\n  return Box.area(1);\n}\nfunction two() {\n  return Other.area(1);\n}\n", ""),
        ],
        [
            ("box.kt", "package a.box\nfun area(x: Int) = x\n", "m.kt:4"),
            ("other.kt", "package a.other\nfun area(x: Int) = x\n", "m.kt:5"),
            ("m.kt", "package a\nimport a.box.area\nimport a.other.area as b\nfun run() = area(1)\nfun two() = b(1)\n", ""),
        ],
    ];
    let mut wrong = Vec::new();
    for files in cases {
        let project = Project::new(files.map(|(file, text, _)| (file.into(), text.into())));
        for (file, _, expected) in &files[..2] {
            let answer = project.users(&format!("{file}::area"));
            if places(&answer) != *expected {
                wrong.push(format!("{file}: {expected}\n{}", answer.join("\n")));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// What is asked for, the files and the expected places.
type Case = (
    &'static str,
    &'static [(&'static str, &'static str)],
    &'static str,
);

/// The places of an answer, without the names.
fn places(answer: &[String]) -> String {
    let places = answer
        .iter()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|place| place.contains(':'));
    places.collect::<Vec<_>>().join(" ")
}

#[test]
fn a_module_that_only_hands_on_a_name_leads_to_it() {
    let files = [
        ("Box.hs", "module Box (module Inner) where\nimport Inner\n"),
        ("Inner.hs", "module Inner where\narea x = x\n"),
        (
            "M.hs",
            "module M where\nimport qualified Box as B\nrun = B.area 1\n",
        ),
    ];
    let project = Project::new(files.map(|(file, text)| (file.into(), text.into())));
    assert_eq!(places(&project.users("area")), "M.hs:3");
}

/// A file that only imports a name is a place to look at. Where the file uses
/// it as well, the use says it.
#[test]
fn a_file_that_only_imports_a_name_is_listed() {
    let cases: &[Case] = &[
        (
            "Q",
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"k\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                ("src/lib.rs", "mod m;\nmod n;\npub use m::{P, Q};\n"),
                ("src/m.rs", "pub struct P;\npub struct Q;\n"),
                ("src/n.rs", "use crate::m::Q;\nfn f(_: Q) {}\n"),
            ],
            "src/lib.rs:3 src/n.rs:2",
        ),
        (
            "Y",
            &[
                ("a/X.java", "package a;\npublic class X {}\n"),
                ("a/Y.java", "package a;\npublic class Y {}\n"),
                (
                    "c/U.java",
                    "package c;\nimport a.X;\nimport a.Y;\nclass U {}\n",
                ),
            ],
            "c/U.java:3",
        ),
        (
            "Y",
            &[
                ("a.ts", "export class X {}\nexport class Y {}\n"),
                ("u.ts", "export { X, Y } from './a';\n"),
            ],
            "u.ts:1",
        ),
    ];
    let mut wrong = Vec::new();
    for (name, files, expected) in cases {
        let files = files.iter();
        let project = Project::new(files.map(|(file, text)| (file.to_string(), text.to_string())));
        let answer = project.users(name);
        if places(&answer) != *expected {
            wrong.push(format!("{expected}\n{}", answer.join("\n")));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_header_is_of_the_language_that_is_written_in_it() {
    let header = "#pragma once\nnamespace shop {\nclass Shape {\n public:\n  explicit Shape(int w);\n  int area() const;\n  int width() const { return w_; }\n  static Shape make();\n private:\n  int w_;\n};\nint total(const Shape& s);\n}\n";
    let source = "#include \"shape.h\"\nnamespace shop {\nShape::Shape(int w) : w_(w) {}\nint Shape::area() const { return width() * 2; }\nShape Shape::make() { return Shape(1); }\nint total(const Shape& s) { return s.area(); }\n}\n";
    let main = "#include \"shape.h\"\nint main() {\n  shop::Shape s = shop::Shape::make();\n  return s.area() + shop::total(s) + s.width();\n}\n";
    let files = [
        ("shape.h", header),
        ("shape.cpp", source),
        ("main.cpp", main),
    ];
    let project = Project::new(files.map(|(file, text)| (file.into(), text.into())));
    for (name, expected) in [
        ("width", "main.cpp:4 shape.cpp:4"),
        ("area", "main.cpp:4 shape.cpp:6"),
        ("make", "main.cpp:3"),
        // The constructor in the other file is a part of the class.
        (
            "Shape",
            "main.cpp:3 shape.h:8 shape.cpp:4 shape.cpp:5 shape.cpp:6",
        ),
    ] {
        let answer = project.users(name);
        assert_eq!(places(&answer), expected, "{name}\n{}", answer.join("\n"));
    }

    let header = "#import <Foundation/Foundation.h>\n@interface Box : NSObject\n- (int)area;\n+ (Box *)make;\n@end\n";
    let source = "#import \"Box.h\"\n@implementation Box\n- (int)area { return 2; }\n+ (Box *)make { return [[Box alloc] init]; }\n@end\n";
    let main = "#import \"Box.h\"\nint main() {\n  Box *b = [Box make];\n  return [b area];\n}\n";
    let files = [("Box.h", header), ("Box.m", source), ("main.m", main)];
    let project = Project::new(files.map(|(file, text)| (file.into(), text.into())));
    assert_eq!(places(&project.users("Box")), "Box.h:4 Box.m:4 main.m:3");
    assert_eq!(places(&project.users("area")), "main.m:4");
}

#[test]
fn a_class_and_its_constructor_are_one_answer() {
    let java = "class Box {\n  int w;\n  Box(int w) { this.w = w; }\n}\nclass Run {\n  int run() { return new Box(1).w; }\n  Box two() { return null; }\n}\n";
    let cs = "class Box {\n  int w;\n  public Box(int w) { this.w = w; }\n}\nclass Run {\n  void Go() { var b = new Box(1); }\n  Box Two() { return null; }\n}\n";
    for (file, text) in [("Box.java", java), ("box.cs", cs)] {
        let project = Project::new([(file.to_string(), text.to_string())]);
        let expected = format!("{file}:6 {file}:7");
        assert_eq!(places(&project.users("Box")), expected);
        let brief = project.ask(&["brief", "Box"]).join("\n");
        assert!(brief.contains("class Box {"), "{brief}");
        // The constructor alone is still there.
        let alone = project
            .ask(&["read", &format!("{file}::Box::Box")])
            .join("\n");
        assert!(
            alone.contains("this.w = w") && !alone.contains("class Box"),
            "{alone}"
        );
    }
}

#[test]
fn what_a_list_or_a_map_holds_has_its_methods() {
    // Loops, functions of a list, an index and pairs of a map.
    let cases: [Case; 10] = [
        (
            "Box.area",
            &[
                ("a.py", "class Box:\n    def area(self): return 1\nclass Other:\n    def area(self): return 2\ndef run(d: dict[str, Box]):\n    for k, v in d.items():\n        v.area()\n    for v in d.values():\n        v.area()\n    d['a'].area()\n    d.get('a').area()\n"),
            ],
            "a.py:7 a.py:9 a.py:10 a.py:11",
        ),
        (
            "Box.area",
            &[
                ("a.ts", "class Box { area() { return 1 } }\nclass Other { area() { return 2 } }\nfunction run(m: Map<string, Box>, r: Record<string, Box>) {\n  for (const [k, v] of m) v.area();\n  for (const v of m.values()) v.area();\n  for (const [k, v] of m.entries()) v.area();\n  m.get('a')!.area();\n  r['a'].area();\n  const xs: Other[] = [];\n  xs.forEach((x) => x.area());\n}\n"),
            ],
            "a.ts:4 a.ts:5 a.ts:6 a.ts:7 a.ts:8",
        ),
        (
            "Box.Area",
            &[
                ("a.go", "package a\ntype Box struct{}\nfunc (b Box) Area() int { return 1 }\ntype Other struct{}\nfunc (b Other) Area() int { return 2 }\nfunc run(m map[string]Box, l []*Box, o []Other) {\n\tfor _, v := range m { v.Area() }\n\tfor _, v := range l { v.Area() }\n\tfor _, v := range o { v.Area() }\n\tif v, ok := m[\"a\"]; ok { v.Area() }\n}\n"),
            ],
            "a.go:7 a.go:8 a.go:10",
        ),
        (
            "Box.area",
            &[
                ("a.kt", "class Box { fun area() = 1 }\nclass Other { fun area() = 2 }\nfun run(m: Map<String, Box>, o: List<Other>) {\n  for ((k, v) in m) v.area()\n  for (v in m.values) v.area()\n  m[\"a\"]!!.area()\n  m[\"a\"]?.area()\n  o.forEach { it.area() }\n}\n"),
            ],
            "a.kt:4 a.kt:5 a.kt:6 a.kt:7",
        ),
        (
            "Box.area",
            &[
                ("a.java", "class Box { int area() { return 1; } }\nclass Other { int area() { return 2; } }\nclass Run {\n  void run(java.util.Map<String, Box> m, java.util.List<Other> o) {\n    for (Box v : m.values()) v.area();\n    m.get(\"a\").area();\n    m.values().forEach(v -> v.area());\n    for (var v : m.values()) v.area();\n    o.get(0).area();\n  }\n}\n"),
            ],
            "a.java:5 a.java:6 a.java:7 a.java:8",
        ),
        (
            "Box.area",
            &[
                ("a.cpp", "struct Box { int area() { return 1; } };\nstruct Other { int area() { return 2; } };\nvoid run() {\n  Box few[3];\n  std::map<int, Box> m;\n  std::vector<Other> o;\n  few[1].area();\n  m[1].area();\n  m.at(1).area();\n  for (auto &[k, v] : m) v.area();\n  for (auto &x : few) x.area();\n  o.back().area();\n}\n"),
            ],
            "a.cpp:7 a.cpp:8 a.cpp:9 a.cpp:10 a.cpp:11",
        ),
        (
            "Box.area",
            &[
                ("a.cs", "class Box { public int area() { return 1; } }\nclass Other { public int area() { return 2; } }\nclass Run {\n  void Go(Dictionary<string, Box> m, List<Other> o) {\n    m[\"a\"].area();\n    foreach (var v in m.Values) v.area();\n    o.Select(x => x.area());\n    o.ForEach((x) => x.area());\n  }\n}\n"),
            ],
            "a.cs:5 a.cs:6",
        ),
        (
            "Box.area",
            &[
                ("a.swift", "class Box { func area() -> Int { return 1 } }\nclass Other { func area() -> Int { return 2 } }\nfunc run(all: [Box], m: [String: Box], o: [Other]) {\n  all[0].area()\n  all.map { b in b.area() }\n  for v in m.values { v.area() }\n  m[\"a\"]?.area()\n  o.forEach { $0.area() }\n}\n"),
            ],
            "a.swift:4 a.swift:5 a.swift:6 a.swift:7",
        ),
        (
            "Box1.area",
            &[
                ("a.rs", "struct Box1 { n: u8 }\nimpl Box1 { fn new() -> Self { Box1 { n: 1 } } fn area(&self) {} }\nstruct Other;\nimpl Other { fn area(&self) {} }\nuse std::collections::HashMap;\nfn run(all: Vec<Box1>, m: HashMap<String, Box1>, o: &[Other]) {\n    for b in &all { b.area(); }\n    all[0].area();\n    all.iter().for_each(|b| b.area());\n    for v in m.values() { v.area(); }\n    for (_, v) in &m { v.area(); }\n    m[\"a\"].area();\n    if let Some(v) = m.get(\"a\") { v.area(); }\n    if let Some(v) = all.first() { v.area(); }\n    let few = vec![Box1::new(), Box1::new()];\n    for b in few { b.area(); }\n    for x in o { x.area(); }\n    let n: Vec<_> = all.iter().map(|b| b.area()).collect();\n}\n"),
            ],
            "a.rs:7 a.rs:8 a.rs:9 a.rs:10 a.rs:11 a.rs:12 a.rs:13 a.rs:14 a.rs:16 a.rs:18",
        ),
        (
            "File.take",
            &[
                ("a.rs", "use std::fs;\nstruct File;\nimpl File { fn take(&self) {} }\nfn a(f: &fs::File) { f.take(); }\nfn b(f: &File) { f.take(); }\nfn c(all: Vec<fs::File>, own: Vec<File>) {\n    for f in &all { f.take(); }\n    for f in &own { f.take(); }\n}\nfn d() { let f = fs::File::open(\"x\").unwrap(); f.take(); }\n"),
            ],
            "a.rs:5 a.rs:8",
        ),
    ];
    for (name, files, expected) in cases {
        let files = files
            .iter()
            .map(|(file, text)| ((*file).into(), (*text).into()));
        let project = Project::new(files);
        assert_eq!(
            places(&project.users(name)),
            expected,
            "{:?}",
            project.users(name)
        );
    }
}

#[test]
fn another_name_of_a_type_and_lists_in_lists() {
    // `type F = Fixed<number>` of another file, `Map<String, List<F>>`.
    let cases: [Case; 10] = [
        (
            "Fixed.area",
            &[
                ("f.h", "template<class T> struct Fixed { int area() { return 1; } };\nstruct Other { int area() { return 2; } };\nusing F = Fixed<int>;\ntypedef Fixed<int> G;\n"),
                ("a.cpp", "#include \"f.h\"\n#include <vector>\n#include <memory>\nvoid run(F f, G &g, std::vector<std::unique_ptr<F>> all, std::vector<std::vector<F>> deep) {\n  f.area();\n  g.area();\n  all[0]->area();\n  for (auto &p : all) p->area();\n  deep[0][1].area();\n  F few[2]; few[0].area();\n}\n"),
            ],
            "a.cpp:5 a.cpp:6 a.cpp:7 a.cpp:8 a.cpp:9 a.cpp:10",
        ),
        (
            "Fixed.area",
            &[
                ("f.ts", "export class Fixed<T> { area() { return 1 } }\nexport class Other { area() { return 2 } }\nexport type F = Fixed<number>;\nexport type Fs = Fixed<number>[];\n"),
                ("a.ts", "import { F, Fixed } from './f';\ntype Many = F[];\nfunction run(f: F, all: Many, m: Map<string, Fixed<number>[]>) {\n  f.area();\n  all[0].area();\n  all.forEach((x) => x.area());\n  for (const [k, v] of m) v[0].area();\n  m.get('a')!.forEach((x) => x.area());\n}\n"),
            ],
            "a.ts:4 a.ts:5 a.ts:6 a.ts:7 a.ts:8",
        ),
        (
            "Fixed.area",
            &[
                ("f.kt", "package a\nclass Fixed<T> { fun area() = 1 }\nclass Other { fun area() = 2 }\ntypealias F = Fixed<Int>\n"),
                ("a.kt", "package a\ntypealias Fs = List<F>\nfun run(f: F, all: Fs, m: Map<String, List<F>>) {\n  f.area()\n  all[0].area()\n  all.forEach { it.area() }\n  for ((k, v) in m) v.first().area()\n  m.values.forEach { it[0].area() }\n}\n"),
            ],
            "a.kt:4 a.kt:5 a.kt:6 a.kt:7 a.kt:8",
        ),
        (
            "Fixed.area",
            &[
                ("f.swift", "class Fixed<T> { func area() -> Int { return 1 } }\nclass Other { func area() -> Int { return 2 } }\ntypealias F = Fixed<Int>\n"),
                ("a.swift", "func run(f: F, all: [[F]], m: [String: [F]]) {\n  f.area()\n  all[0][0].area()\n  all.forEach { $0[0].area() }\n  for (k, v) in m { v[0].area() }\n}\n"),
            ],
            "a.swift:2 a.swift:3 a.swift:4 a.swift:5",
        ),
        (
            "Fixed.area",
            &[
                ("f.scala", "package a\nclass Fixed[T] { def area() = 1 }\nclass Other { def area() = 2 }\nobject T { type F = Fixed[Int] }\n"),
                ("a.scala", "package a\nimport a.T.F\nobject Run {\n  def run(f: F, all: List[List[F]]) = {\n    f.area()\n    all.head.head.area()\n    all.map(_.head.area())\n  }\n}\n"),
            ],
            "a.scala:5 a.scala:6 a.scala:7",
        ),
        (
            "Fixed.area",
            &[
                ("f.java", "class Fixed<T> { int area() { return 1; } }\nclass Other { int area() { return 2; } }\n"),
                ("a.java", "import java.util.*;\nclass Run {\n  void run(Map<String, List<Fixed<Integer>>> m, Optional<Fixed<Integer>> o) {\n    m.get(\"a\").get(0).area();\n    m.values().forEach(v -> v.get(0).area());\n    for (var e : m.values()) for (var x : e) x.area();\n    o.get().area();\n    o.ifPresent(x -> x.area());\n  }\n}\n"),
            ],
            "a.java:4 a.java:5 a.java:6 a.java:7 a.java:8",
        ),
        (
            "Fixed.area",
            &[
                ("f.py", "class Fixed:\n    def area(self): return 1\nclass Other:\n    def area(self): return 2\n"),
                ("a.py", "from f import Fixed\ndef run(m: dict[str, list[Fixed]], all: list[list[Fixed]]):\n    m['a'][0].area()\n    for k, v in m.items():\n        v[0].area()\n        for x in v: x.area()\n    [x.area() for row in all for x in row]\n    for i, row in enumerate(all): row[0].area()\n"),
            ],
            "a.py:3 a.py:5 a.py:6 a.py:7 a.py:8",
        ),
        (
            "Fixed.Area",
            &[
                ("f.go", "package a\ntype Fixed struct{}\nfunc (f *Fixed) Area() int { return 1 }\ntype Other struct{}\nfunc (f *Other) Area() int { return 2 }\ntype F = Fixed\n"),
                ("a.go", "package a\nfunc run(f F, m map[string][]*Fixed, all [][]F) {\n\tf.Area()\n\tm[\"a\"][0].Area()\n\tfor _, v := range m { for _, x := range v { x.Area() } }\n\tall[0][0].Area()\n}\n"),
            ],
            "a.go:3 a.go:4 a.go:5 a.go:6",
        ),
        (
            "Fixed.area",
            &[
                ("f.cs", "class Fixed<T> { public int area() { return 1; } }\nclass Other { public int area() { return 2; } }\n"),
                ("a.cs", "class Run {\n  void Go(Dictionary<string, List<Fixed<int>>> m, List<Fixed<int>[]> all) {\n    m[\"a\"][0].area();\n    foreach (var v in m.Values) v[0].area();\n    all[0][0].area();\n    all.ForEach(x => x[0].area());\n    foreach (var (k, v) in m) v[0].area();\n    foreach (var e in m) e.Value[0].area();\n  }\n}\n"),
            ],
            "a.cs:3 a.cs:4 a.cs:5 a.cs:6 a.cs:7 a.cs:8",
        ),
        (
            "Fixed.area",
            &[
                ("f.rs", "pub struct Fixed;\nimpl Fixed { pub fn area(&self) {} }\npub struct Other;\nimpl Other { pub fn area(&self) {} }\npub type F = Fixed;\n"),
                ("a.rs", "use crate::f::{F, Fixed};\nuse std::collections::HashMap;\nfn run(f: &F, m: HashMap<String, Vec<Fixed>>, all: &[Vec<F>]) {\n    f.area();\n    m[\"a\"][0].area();\n    for (_, v) in &m { for x in v { x.area(); } }\n    all[0][0].area();\n    all.iter().flat_map(|v| v.iter()).for_each(|x| x.area());\n    for v in m.values() { v[0].area(); }\n}\n"),
                ("lib.rs", "mod a;\npub mod f;\n"),
            ],
            "a.rs:4 a.rs:5 a.rs:6 a.rs:7 a.rs:8 a.rs:9",
        ),
    ];
    for (name, files, expected) in cases {
        let files = files
            .iter()
            .map(|(file, text)| ((*file).into(), (*text).into()));
        let project = Project::new(files);
        assert_eq!(
            places(&project.users(name)),
            expected,
            "{:?}",
            project.users(name)
        );
    }
}

#[test]
fn what_a_function_without_a_written_type_gives() {
    // `make().post()`, `local()`, a property, and what a pytest fixture gives;
    // a chain on a type from elsewhere is no caller, not even a possible one.
    let cases: [Case; 8] = [
        (
            "Client.post",
            &[
                ("shop.py", "class Client:\n    def post(self): return 1\nclass Other:\n    def post(self): return 2\nclass App:\n    def client(self): return Client()\n    @property\n    def main(self): return Client()\n"),
                ("conftest.py", "import pytest\nfrom shop import App\n@pytest.fixture\ndef app():\n    app = App()\n    return app\n@pytest.fixture\ndef client(app):\n    return app.client()\n@pytest.fixture\ndef late(app):\n    c = app.client()\n    yield c\n"),
                ("sub/test_a.py", "def make(app):\n    return app\ndef test_one(client):\n    client.post()\ndef test_two(app, late):\n    app.client().post()\n    late.post()\n    app.main.post()\ndef test_three(monkeypatch, tmp_path):\n    monkeypatch.post()\nclass TestA:\n    def test_x(self, client):\n        client.post()\n"),
            ],
            "sub/test_a.py:4 sub/test_a.py:6 sub/test_a.py:7 sub/test_a.py:8 sub/test_a.py:13",
        ),
        (
            "Client.post",
            &[
                ("shop.js", "export class Client { post() { return this } get next() { return new Client() } }\nexport class Other { post() { return 2 } }\nexport const make = () => new Client();\nexport function build(a) { if (a) return null; return make(); }\n"),
                ("a.js", "import { make, build } from './shop'\nconst local = () => { return make() }\nfunction run() {\n  make().post();\n  build(1).post();\n  local().post().post();\n  const c = build(2);\n  c.post();\n  c.next.post();\n}\n"),
            ],
            "a.js:4 a.js:5 a.js:6 a.js:8 a.js:9",
        ),
        (
            "Client.post",
            &[
                ("shop.rb", "class Client\n  def post\n    self\n  end\nend\nclass Other\n  def post\n    1\n  end\nend\ndef make\n  Client.new\nend\n"),
                ("a.rb", "require_relative 'shop'\ndef run\n  make.post\n  c = make()\n  c.post\nend\n"),
            ],
            "a.rb:3 a.rb:5",
        ),
        (
            "Client.post",
            &[
                ("shop.kt", "package a\nclass Client { fun post() = this }\nclass Other { fun post() = 2 }\nfun make() = Client()\n"),
                ("a.kt", "package a\nfun local() = make()\nfun run() {\n  make().post().post()\n  local().post()\n}\n"),
            ],
            "a.kt:4 a.kt:5",
        ),
        (
            "Client.post",
            &[
                ("shop.scala", "package a\nclass Client { def post() = this }\nclass Other { def post() = 2 }\nobject M { def make() = new Client() }\n"),
                ("a.scala", "package a\nobject Run {\n  def local() = { val x = 1; M.make() }\n  def run() = {\n    M.make().post()\n    local().post()\n  }\n}\n"),
            ],
            "a.scala:5 a.scala:6",
        ),
        (
            "Client.post",
            &[
                ("shop.php", "<?php\nclass Client { function post() { return $this; } }\nclass Other { function post() { return 2; } }\nfunction make() { return new Client(); }\n"),
                ("a.php", "<?php\nfunction run() {\n  make()->post()->post();\n  $c = make();\n  $c->post();\n}\n"),
            ],
            "a.php:3 a.php:5",
        ),
        (
            "Client.append",
            &[
                ("shop.java", "class Client { Client append(int a) { return this; } }\nclass Other { Other append(int a) { return this; } }\n"),
                ("a.java", "class Run {\n  void run() {\n    StringBuilder sb = new StringBuilder();\n    sb.append(1).append(2);\n    new Client().append(1).append(2);\n  }\n}\n"),
            ],
            "a.java:5",
        ),
        // A copy of another class, a class that is handed over, a default.
        (
            "Query.set_limits",
            &[
                ("q.py", "class Empty: pass\nclass Query:\n    def set_limits(self): pass\n    def clone(self):\n        obj = Empty()\n        obj.__class__ = self.__class__\n        return obj\n    def first(self):\n        q = self.clone()\n        q.set_limits()\n"),
                ("a.py", "import click\nfrom q import Query\ndef pick(r):\n    return getattr(r, 'query', None)\ndef run(ctx: click.Context, r):\n    ctx.ensure_object(Query).set_limits()\n    pick(r).set_limits()\n"),
            ],
            "q.py:10 a.py:6 a.py:7",
        ),
    ];
    for (name, files, expected) in cases {
        let files = files
            .iter()
            .map(|(file, text)| ((*file).into(), (*text).into()));
        let project = Project::new(files);
        assert_eq!(
            places(&project.users(name)),
            expected,
            "{:?}",
            project.users(name)
        );
    }
}

#[test]
fn a_library_is_followed_from_its_package_to_the_chain_on_a_value() {
    // `import { z } from 'zod/v3'` by the `package.json`, which may be ignored,
    // `export { z }`, `const stringType = ZodString.create`, `export { … as string }`.
    let cases: [Case; 5] = [
        (
            "packages/zod/src/v3/schemas.ts::ZodType.parse",
            &[
                ("packages/zod/package.json", "{\"name\":\"zod\",\"exports\":{\".\":{\"import\":\"./src/index.ts\"},\"./v3\":{\"@zod/source\":\"./src/v3/index.ts\",\"import\":\"./v3/index.js\"}}}"),
                ("packages/zod/src/v3/index.ts", "import * as z from './schemas.js';\nexport { z };\nexport * from './schemas.js';\nexport default z;\n"),
                ("packages/zod/src/v3/schemas.ts", "export interface ZodType { optional(): ZodOptional; parse(x: unknown): unknown }\nexport interface ZodString extends ZodType { email(): ZodString }\nexport interface ZodOptional extends ZodType { unwrap(): ZodType }\nexport function string(p?: string): ZodString { return null as any }\nexport function object<T>(p: T): ZodObject<T> { return null as any }\nexport interface ZodObject<T> extends ZodType { strict(): this }\n"),
                ("packages/zod/src/index.ts", "export * from './v4/s.js';"),
                ("packages/zod/src/v4/s.ts", "export interface ZodType { optional(): ZodOptional; parse(x: unknown): unknown }\nexport interface ZodString extends ZodType { email(): ZodString }\nexport interface ZodOptional extends ZodType { unwrap(): ZodType }\nexport function string(p?: string): ZodString { return null as any }\nexport function object<T>(p: T): ZodObject<T> { return null as any }\nexport interface ZodObject<T> extends ZodType { strict(): this }\n"),
                ("a.ts", "import { z } from 'zod/v3';\nz.string().email().optional().parse(1);\nz.object({a: z.string()}).strict().parse(2);\nconst s = z.string();\ns.parse(3);\n"),
                ("other.ts", "export class Other { optional() {} parse() {} email() {} strict() {} }\n"),
                (".gitignore", "package.json\n"),
            ],
            "a.ts:2 a.ts:3 a.ts:5",
        ),
        (
            "packages/zod/src/v3/schemas.ts::ZodObject.strict",
            &[
                ("packages/zod/package.json", "{\"name\":\"zod\",\"exports\":{\".\":{\"import\":\"./src/index.ts\"},\"./v3\":{\"@zod/source\":\"./src/v3/index.ts\",\"import\":\"./v3/index.js\"}}}"),
                ("packages/zod/src/v3/index.ts", "import * as z from './schemas.js';\nexport { z };\nexport * from './schemas.js';\nexport default z;\n"),
                ("packages/zod/src/v3/schemas.ts", "export interface ZodType { optional(): ZodOptional; parse(x: unknown): unknown }\nexport interface ZodString extends ZodType { email(): ZodString }\nexport interface ZodOptional extends ZodType { unwrap(): ZodType }\nexport function string(p?: string): ZodString { return null as any }\nexport function object<T>(p: T): ZodObject<T> { return null as any }\nexport interface ZodObject<T> extends ZodType { strict(): this }\n"),
                ("packages/zod/src/index.ts", "export * from './v4/s.js';"),
                ("packages/zod/src/v4/s.ts", "export interface ZodType { optional(): ZodOptional; parse(x: unknown): unknown }\nexport interface ZodString extends ZodType { email(): ZodString }\nexport interface ZodOptional extends ZodType { unwrap(): ZodType }\nexport function string(p?: string): ZodString { return null as any }\nexport function object<T>(p: T): ZodObject<T> { return null as any }\nexport interface ZodObject<T> extends ZodType { strict(): this }\n"),
                ("a.ts", "import { z } from 'zod/v3';\nz.string().email().optional().parse(1);\nz.object({a: z.string()}).strict().parse(2);\nconst s = z.string();\ns.parse(3);\n"),
                ("other.ts", "export class Other { optional() {} parse() {} email() {} strict() {} }\n"),
                (".gitignore", "package.json\n"),
            ],
            "a.ts:3",
        ),
        (
            "ZodType.parse",
            &[
                ("t.ts", "export class ZodType { optional() { return ZodOptional.create(this) } parse(x: any) {} }\nexport class ZodString extends ZodType { static create = (p?: any): ZodString => { return new ZodString() }; email() { return new ZodString() } }\nexport class ZodOptional extends ZodType { static create = <T>(t: T): ZodOptional => { return new ZodOptional() } }\nexport class ZodObject extends ZodType { static create = (a: any): ZodObject => new ZodObject(); strict(): ZodObject { return this } }\nconst stringType = ZodString.create;\nconst objectType = ZodObject.create;\nexport { stringType as string, objectType as object };\n"),
                ("index.ts", "import * as z from './t';\nexport * from './t';\nexport { z };\nexport default z;\n"),
                ("a.ts", "import { z } from './index';\nz.string().email().optional().parse(1);\nz.object({a: z.string()}).strict().parse(2);\nconst s = z.string();\ns.parse(3);\n"),
                ("other.ts", "export class Other { optional() {} parse() {} email() {} strict() {} }\n"),
            ],
            "a.ts:2 a.ts:3 a.ts:5",
        ),
        (
            "ZodType.optional",
            &[
                ("t.ts", "export class ZodType { optional() { return ZodOptional.create(this) } parse(x: any) {} }\nexport class ZodString extends ZodType { static create = (p?: any): ZodString => { return new ZodString() }; email() { return new ZodString() } }\nexport class ZodOptional extends ZodType { static create = <T>(t: T): ZodOptional => { return new ZodOptional() } }\nexport class ZodObject extends ZodType { static create = (a: any): ZodObject => new ZodObject(); strict(): ZodObject { return this } }\nconst stringType = ZodString.create;\nconst objectType = ZodObject.create;\nexport { stringType as string, objectType as object };\n"),
                ("index.ts", "import * as z from './t';\nexport * from './t';\nexport { z };\nexport default z;\n"),
                ("a.ts", "import { z } from './index';\nz.string().email().optional().parse(1);\nz.object({a: z.string()}).strict().parse(2);\nconst s = z.string();\ns.parse(3);\n"),
                ("other.ts", "export class Other { optional() {} parse() {} email() {} strict() {} }\n"),
            ],
            "a.ts:2",
        ),
        // The method of that name stands above it and cannot be imported.
        (
            "t.ts::Function::int",
            &[
                ("t.ts", "export class Num {\n  int() { return 1 }\n}\nexport function int() {\n  return 2;\n}\n"),
                ("a.ts", "import * as z from './t';\nexport const run = () => z.int();\n"),
            ],
            "a.ts:2",
        ),
    ];
    for (name, files, expected) in cases {
        let files = files
            .iter()
            .map(|(file, text)| ((*file).into(), (*text).into()));
        let project = Project::new(files);
        assert_eq!(
            places(&project.users(name)),
            expected,
            "{:?}",
            project.users(name)
        );
    }
}

#[test]
fn a_value_of_another_file_has_the_methods_of_its_type() {
    // `export const reg = new Box()` there, `reg.run()` here.
    let cases: [Case; 25] = [
        (
            "Box.Run",
            &[
                ("a.go", "package a\ntype Box struct{}\nfunc (b *Box) Run() {}\ntype Other struct{}\nfunc (b *Other) Run() {}\nvar Reg = &Box{}\nvar Made = NewBox()\nvar Said *Box\nfunc NewBox() *Box { return nil }\n"),
                ("b.go", "package a\nfunc use() {\n\tReg.Run()\n\tMade.Run()\n\tSaid.Run()\n}\n"),
            ],
            "b.go:3 b.go:4 b.go:5",
        ),
        // The next constant has the type of the one above.
        (
            "Kind.Run",
            &[
                ("a.go", "package a\ntype Kind int\nfunc (k Kind) Run() {}\ntype Other struct{}\nfunc (b *Other) Run() {}\nconst (\n\tOne Kind = 1 << iota\n\tTwo\n\tThree\n)\nfunc here() {\n\tOne.Run()\n\tTwo.Run()\n\tk := One | Two\n\tk.Run()\n}\n"),
                ("b.go", "package a\nfunc use() {\n\tOne.Run()\n\tTwo.Run()\n\tk := One | Two\n\tk.Run()\n\tk = k & One\n}\n"),
            ],
            "b.go:3 b.go:4 b.go:6",
        ),
        (
            "Box.Run",
            &[
                ("go.mod", "module ex.am/p\n"),
                ("reg/a.go", "package reg\ntype Box struct{}\nfunc (b *Box) Run() {}\ntype Other struct{}\nfunc (b *Other) Run() {}\nvar Reg = &Box{}\nconst Name = 1\nfunc Both() (Other, *Box, error) { return Other{}, nil, nil }\n"),
                ("b.go", "package a\nimport \"ex.am/p/reg\"\nfunc use() {\n\treg.Reg.Run()\n\t_, b, err := reg.Both()\n\tb.Run()\n\tx := reg.Reg\n\tx.Run()\n}\n"),
            ],
            "b.go:4 b.go:6 b.go:8",
        ),
        // The second of three results.
        (
            "Box.Run",
            &[
                ("a.go", "package a\ntype Box struct{}\nfunc (b *Box) Run() {}\ntype Other struct{}\nfunc (b *Other) Run() {}\nfunc Both() (Other, *Box, error) { return Other{}, nil, nil }\n"),
                ("b.go", "package a\nfunc use() {\n\t_, b, _ := Both()\n\tb.Run()\n\to, _, _ := Both()\n\to.Run()\n}\n"),
            ],
            "b.go:4",
        ),
        (
            "Box.run",
            &[
                ("a.ts", "export class Box { run() {} }\nexport class Other { run() {} }\nexport const reg = new Box();\nexport const said: Box = make();\nexport let made = make();\nfunction make(): Box { return new Box(); }\n"),
                ("b.ts", "import { reg, said, made } from './a';\nimport * as all from './a';\nfunction use() {\n  reg.run();\n  said.run();\n  made.run();\n  all.reg.run();\n}\n"),
            ],
            "b.ts:4 b.ts:5 b.ts:6 b.ts:7",
        ),
        (
            "Box.run",
            &[
                ("a.js", "class Box { run() {} }\nclass Other { run() {} }\nconst reg = new Box();\nmodule.exports = { reg };\n"),
                ("b.js", "const { reg } = require('./a');\nconst a = require('./a');\nfunction use() {\n  reg.run();\n  a.reg.run();\n}\n"),
            ],
            "b.js:4 b.js:5",
        ),
        (
            "Box.run",
            &[
                ("a.py", "class Box:\n    def run(self): pass\nclass Other:\n    def run(self): pass\nreg = Box()\nsaid: Box = make()\n"),
                ("b.py", "from a import reg, said\nimport a\ndef use():\n    reg.run()\n    said.run()\n    a.reg.run()\n"),
            ],
            "b.py:4 b.py:5 b.py:6",
        ),
        (
            "Box.join",
            &[
                ("a.py", "class Box:\n    def join(self): pass\n    def pop(self): pass\n"),
                ("b.py", "import os, sys\ndef use(x):\n    os.path.join('a')\n    sys.modules.pop('b')\n"),
            ],
            "",
        ),
        (
            "Box.run",
            &[
                ("a.kt", "class Box { fun run() {} }\nclass Other { fun run() {} }\nval reg = Box()\nval said: Box = make()\nfun make(): Box = Box()\n"),
                ("b.kt", "fun use() {\n  reg.run()\n  said.run()\n}\n"),
            ],
            "b.kt:2 b.kt:3",
        ),
        (
            "Box.run",
            &[
                ("a.swift", "class Box { func run() {} }\nclass Other { func run() {} }\nlet reg = Box()\nlet said: Box = make()\n"),
                ("b.swift", "func use() {\n  reg.run()\n  said.run()\n}\n"),
            ],
            "b.swift:2 b.swift:3",
        ),
        (
            "Box::run",
            &[
                ("a.hpp", "struct Box { void run(); };\nstruct Other { void run(); };\nextern Box reg;\n"),
                ("a.cpp", "#include \"a.hpp\"\nvoid Box::run() {}\nvoid Other::run() {}\nBox reg;\n"),
                ("b.cpp", "#include \"a.hpp\"\nvoid use() {\n  reg.run();\n}\n"),
            ],
            "b.cpp:3",
        ),
        (
            "Box.run",
            &[
                ("a.dart", "class Box { void run() {} }\nclass Other { void run() {} }\nfinal reg = Box();\nBox said = make();\n"),
                ("b.dart", "import 'a.dart';\nvoid use() {\n  reg.run();\n  said.run();\n}\n"),
            ],
            "b.dart:3 b.dart:4",
        ),
        (
            "Box.run",
            &[
                ("a.rb", "class Box\n  def run; end\nend\nclass Other\n  def run; end\nend\nREG = Box.new\n"),
                ("b.rb", "require_relative 'a'\ndef use\n  REG.run\nend\n"),
            ],
            "b.rb:3",
        ),
        (
            "Box.Run",
            &[
                ("a.cs", "class Box { public void Run() {} }\nclass Other { public void Run() {} }\nstatic class All { public static Box Reg = new Box(); public static readonly Box Two = Make(); }\n"),
                ("b.cs", "class Use {\n  void Go() {\n    All.Reg.Run();\n    All.Two.Run();\n  }\n}\n"),
            ],
            "b.cs:3 b.cs:4",
        ),
        (
            "Box.run",
            &[
                ("a.java", "class Box { void run() {} }\nclass Other { void run() {} }\nclass All { static final Box REG = new Box(); }\n"),
                ("b.java", "import static x.All.REG;\nclass Use {\n  void go() {\n    All.REG.run();\n    REG.run();\n  }\n}\n"),
            ],
            "b.java:4 b.java:5",
        ),
        (
            "Box.run",
            &[
                ("a.scala", "class Box { def run() = 1 }\nclass Other { def run() = 1 }\nobject All { val reg = new Box; val said: Box = make }\n"),
                ("b.scala", "class Use {\n  def go() = {\n    All.reg.run()\n    All.said.run()\n  }\n}\n"),
            ],
            "b.scala:3 b.scala:4",
        ),
        (
            "Box.run",
            &[
                ("a.php", "<?php\nclass Box { function run() {} }\nclass Other { function run() {} }\nclass All { public static Box $reg; const X = 1; public static function get(): Box {} }\n"),
                ("b.php", "<?php\nfunction go() {\n  All::$reg->run();\n  All::get()->run();\n}\n"),
            ],
            "b.php:3 b.php:4",
        ),
        (
            "Box.run",
            &[
                ("a.zig", "pub const Box = struct { pub fn run(_: *Box) void {} };\npub const Other = struct { pub fn run(_: *Other) void {} };\npub var reg = Box{};\npub var said: Box = undefined;\n"),
                ("b.zig", "const a = @import(\"a.zig\");\nfn use() void {\n    a.reg.run();\n    a.said.run();\n}\n"),
            ],
            "b.zig:3 b.zig:4",
        ),
        // `import k.m`
        (
            "Box.run",
            &[
                ("k/__init__.py", ""),
                ("k/m.py", "class Box:\n    def run(self): pass\nclass Other:\n    def run(self): pass\nreg = Box()\ndef run(): pass\n"),
                ("b.py", "import k.m\ndef use():\n    k.m.reg.run()\n    k.m.Box().run()\n"),
            ],
            "b.py:3 b.py:4",
        ),
        (
            "Box",
            &[
                ("k/__init__.py", ""),
                ("k/m.py", "class Box:\n    def run(self): pass\n"),
                ("b.py", "import k.m\ndef use():\n    k.m.Box()\n"),
            ],
            "b.py:3",
        ),
        // A class that hands every name on says nothing.
        (
            "Real.open_it",
            &[
                ("a.py", "class Real:\n    def open_it(self): pass\nclass Proxy:\n    def __init__(self, x): self.x = x\n    def __getattr__(self, name): return getattr(self.x, name)\nreg = Proxy(1)\n"),
                ("b.py", "from a import reg\ndef use():\n    reg.open_it()\n"),
            ],
            "b.py:3",
        ),
        // A function that is called where it is written.
        (
            "Box.Run",
            &[
                ("a.go", "package a\ntype Box struct{}\nfunc (b *Box) Run() {}\ntype Other struct{}\nfunc (b *Other) Run() {}\nvar Reg = func() *Box {\n\treturn nil\n}()\n"),
                ("b.go", "package a\nfunc use() {\n\tReg.Run()\n}\n"),
            ],
            "b.go:3",
        ),
        // `Box box (size);` is a value, not a function.
        (
            "Box::run",
            &[
                ("b.cpp", "struct Box { Box(int); void run() {} };\nstruct Other { void run(); };\nvoid use(int size) {\n  Box box (size);\n  box.run();\n}\n"),
            ],
            "b.cpp:5",
        ),
        // A global that the file does not include, a field it does not import.
        (
            "Box::run",
            &[
                ("a.cpp", "struct Box { void run() {} };\nstruct Other { void run(); };\nBox reg;\n"),
                ("b.cpp", "void use() {\n  reg.run();\n}\n"),
            ],
            "",
        ),
        (
            "Box.run",
            &[
                ("a.java", "class Box { void run() {} }\nclass Other { void run() {} }\nclass All { static Box reg; }\n"),
                ("b.java", "class Use {\n  void go() {\n    reg.run();\n  }\n}\n"),
            ],
            "",
        ),
    ];
    for (name, files, expected) in cases {
        let files = files
            .iter()
            .map(|(file, text)| ((*file).into(), (*text).into()));
        let users = Project::new(files).users(name);
        let certain = users.split(|line| line.starts_with("possible")).next();
        let certain: Vec<String> = certain
            .unwrap_or_default()
            .iter()
            .filter(|line| line.starts_with("b."))
            .cloned()
            .collect();
        assert_eq!(places(&certain), expected, "{users:?}");
    }
}

/// A getter, a property or a field is read without `()`.
#[test]
fn a_member_that_is_read_is_used() {
    let cases: &[Case] = &[
        (
            "A.size",
            &[
                ("a.ts", "export class A { get size() { return 1; } }\nexport class Low { get size() { return 2; } }\n"),
                ("b.ts", "import { A, Low } from './a';\nexport function f(xs: A[], low: Low) {\n  const p = xs[0].size;\n  const { size } = new A();\n  return low.size;\n}\n"),
            ],
            "b.ts:3 b.ts:4",
        ),
        (
            "A.size",
            &[
                ("a.ts", "export interface A { size: number }\nexport interface Low { size: number }\nexport function size() {}\n"),
                ("b.ts", "import { A, Low, size } from './a';\nexport function f(a: A, low: Low) {\n  size();\n  return a.size + size.length;\n}\n"),
            ],
            "b.ts:4",
        ),
        (
            "A.size",
            &[
                ("a.kt", "class A(val size: Int)\nclass Low(val size: Int)\n"),
                ("b.kt", "fun f(a: A, low: Low): Int {\n  val x = a.size\n  return low.size\n}\n"),
            ],
            "b.kt:2",
        ),
        (
            "A.size",
            &[
                ("a.swift", "struct A { var size: Int { 1 } }\nstruct Low { var size: Int { 2 } }\n"),
                ("b.swift", "func f(a: A, low: Low) -> Int {\n  let x = a.size\n  return low.size\n}\n"),
            ],
            "b.swift:2",
        ),
        (
            "A.size",
            &[
                ("a.dart", "class A { int size = 1; }\nclass Low { int get size => 2; }\n"),
                ("b.dart", "import 'a.dart';\nint f(A a, Low low) {\n  final x = a.size;\n  return low.size;\n}\n"),
            ],
            "b.dart:3",
        ),
        (
            "A.size",
            &[
                ("a.scala", "case class A(size: Int)\nclass Low { def size = 2 }\n"),
                ("b.scala", "object U {\n  def f(a: A) = a.size\n  def g(low: Low) = low.size\n}\n"),
            ],
            "b.scala:2",
        ),
        (
            "A.Size",
            &[
                ("a.go", "package a\ntype A struct{ Size, Rest int }\ntype Low struct{ Size int }\ntype Size struct{}\n"),
                ("b.go", "package a\nfunc f(a A, low Low) int {\n\tvar s Size\n\t_ = s\n\t_ = low.Size\n\treturn a.Size\n}\n"),
            ],
            "b.go:6",
        ),
        (
            "A.size",
            &[
                ("a.php", "<?php\nclass A { public int $size = 1; }\nclass Low { public int $size = 2; }\n"),
                ("b.php", "<?php\nfunction f(A $a, Low $low) {\n  $x = $a->size;\n  return $low->size;\n}\n"),
            ],
            "b.php:3",
        ),
        (
            "A.size",
            &[
                ("a.rb", "class A\n  attr_reader :size\nend\nclass Low\n  attr_reader :size\nend\n"),
                ("b.rb", "def f\n  a = A.new\n  a.size\n  Low.new.size\nend\n"),
            ],
            "b.rb:3",
        ),
        (
            "A::size",
            &[
                ("a.h", "struct A { int rest, size; int (*run)(int); };\nstruct Low { int size; };\n"),
                ("b.c", "#include \"a.h\"\nint f(struct A *a, struct Low *low) {\n  int x = a->size;\n  return low->size;\n}\n"),
            ],
            "b.c:3",
        ),
        // A field that holds a function is called.
        (
            "A::run",
            &[
                ("a.h", "struct A { int rest, size; int (*run)(int); };\n"),
                ("b.c", "#include \"a.h\"\nint f(struct A *a) {\n  return a->run(1);\n}\n"),
            ],
            "b.c:3",
        ),
        // Of two classes with a `size` a method that says `size` means its own.
        (
            "Low.size",
            &[
                ("a.java", "class A { int size; }\n"),
                ("b.java", "class Low {\n  int size;\n  int f(A a) {\n    int x = a.size;\n    return size;\n  }\n}\n"),
            ],
            "b.java:5",
        ),
    ];
    for (name, files, expected) in cases {
        assert_eq!(places(&certain(files, name)), *expected, "{name} {files:?}");
    }
}

/// A Java class may have a field and a method of one name.
#[test]
fn a_field_and_a_method_of_one_name_are_two() {
    let files: &[(&str, &str)] = &[
        ("a.java", "class A {\n  boolean lenient;\n  A lenient() {\n    lenient = true;\n    return this;\n  }\n}\n"),
        ("b.java", "class B {\n  void f(A a) {\n    a.lenient();\n  }\n  boolean g(A a) {\n    return a.lenient;\n  }\n}\n"),
    ];
    assert_eq!(places(&certain(files, "a.java::A::lenient")), "b.java:3");
    assert_eq!(places(&certain(files, "a.java::A::lenient#2")), "b.java:6");
}

/// `@Mark` in Java and Groovy, `[Mark]` in C#, a constant in Dart.
#[test]
fn an_annotation_uses_its_type() {
    let cases: &[Case] = &[
        (
            "a/Mark.java::Mark",
            &[
                ("a/Mark.java", "package a;\npublic @interface Mark {}\n"),
                ("b.java", "import a.Mark;\n@Mark\nclass B {\n  @a.Mark void f() {}\n  static class Low { class Mark {} }\n  @Mark int x;\n}\n"),
            ],
            "b.java:2 b.java:4 b.java:6",
        ),
        (
            "Mark",
            &[
                ("Mark.groovy", "@interface Mark { String value() }\n"),
                ("b.groovy", "@Mark('x')\nclass B {\n  @Mark('y') def f() {}\n}\n"),
            ],
            "b.groovy:1 b.groovy:3",
        ),
        (
            "MarkAttribute",
            &[
                ("a.cs", "class MarkAttribute : System.Attribute {}\n"),
                ("b.cs", "[Mark]\nclass B {\n  [MarkAttribute] void F() {}\n}\n"),
            ],
            "b.cs:1 b.cs:3",
        ),
        (
            "mark",
            &[
                ("a.dart", "const mark = 1;\n"),
                ("b.dart", "import 'a.dart';\nclass B {\n  @mark void f() {}\n}\n"),
            ],
            "b.dart:3",
        ),
    ];
    for (name, files, expected) in cases {
        assert_eq!(places(&certain(files, name)), *expected, "{name} {files:?}");
    }
}

/// `text` in `app.text.Box` is a package and not the method `text`.
#[test]
fn a_part_of_a_package_path_is_no_use() {
    let cases: &[(&str, &[(&str, &str)])] = &[
        ("text", &[
            ("a.java", "package a;\nclass A { void text() {} }\n"),
            ("b.java", "package a;\nclass B {\n  app.text.Box x;\n  app.text.low.Box y;\n}\n"),
        ]),
        ("err", &[
            ("a.java", "package a;\nclass A { void err() {} }\n"),
            ("b.java", "package a;\nclass B {\n  Object f() { return System.err; }\n}\n"),
        ]),
        ("Empty", &[
            ("a.cs", "class A { void Empty() {} }\n"),
            ("b.cs", "class B {\n  string F() { return string.Empty; }\n  string G() {\n    return String.Empty;\n  }\n}\n"),
        ]),
        ("text", &[
            ("a.scala", "package a\nclass A { def text = 1 }\n"),
            ("b.scala", "package app.text\nclass B {\n  val x: app.text.Box = null\n}\n"),
        ]),
        ("text", &[
            ("a.go", "package text\ntype A struct{}\nfunc (a A) text() {}\n"),
            ("b.go", "package text\n"),
        ]),
        ("path", &[
            ("a.py", "class A:\n    def path(self): pass\n"),
            ("b.py", "import os\nimport os.path\nx = os.path.sep\n"),
        ]),
        ("text", &[
            ("a.py", "def text(): pass\n"),
            ("b.py", "import text.low\nfrom text.low import x\n"),
        ]),
        ("Kit", &[
            ("a.swift", "class A { func Kit() {} }\n"),
            ("b.swift", "import Kit\nfunc f() { Kit.exit(1) }\n"),
        ]),
        ("io", &[
            ("a.dart", "class A { void io() {} }\n"),
            ("b.dart", "import 'dart:io' as io;\nvoid f() { io.exit(1); }\n"),
        ]),
        ("detail", &[
            ("a.cpp", "struct A { void detail(); };\nvoid A::detail() {}\n"),
            ("b.cpp", "namespace app { namespace detail { struct B {}; } }\nusing namespace app::detail;\n"),
        ]),
        ("LIMIT", &[
            ("a.rb", "class A\n  LIMIT = 1\nend\n"),
            ("b.rb", "def f\n  Etc::LIMIT\nend\n"),
        ]),
    ];
    for (name, files) in cases {
        assert_eq!(places(&certain(files, name)), "", "{name} {files:?}");
    }
}

/// `models.base.build()`, and which of several modules has the class.
#[test]
fn a_name_after_several_modules_is_the_one_of_the_last() {
    let python: &[(&str, &str)] = &[
        ("db/__init__.py", ""),
        ("db/models/__init__.py", ""),
        ("db/models/base.py", "class Box:\n    def area(self): pass\n    def make(cls): pass\nREG = Box()\ndef build(): pass\n"),
        ("db/models/other.py", "class Box:\n    def area(self): pass\n"),
        ("z.py", "class Z:\n    def area(self): pass\n    def make(self): pass\n    def build(self): pass\n"),
        ("b.py", "from db import models\nimport db\nfrom db.models import base, other\ndef f():\n    models.base.build()\n    db.models.base.build()\n    x = models.base.build\n    models.base.Box().area()\n    models.base.Box.make()\n    models.base.REG.area()\ndef g():\n    base.Box().area()\n    other.Box().area()\nclass Low(other.Box):\n    def f(self): super().area()\nclass Top(models.base.Box):\n    def f(self): super().area()\n"),
    ];
    let script: &[(&str, &str)] = &[
        ("a/base.ts", "export function build() {}\nexport class Box { area() {} }\n"),
        ("a/index.ts", "export * as base from './base';\n"),
        ("o.ts", "export class Box { area() {} }\n"),
        ("z.ts", "export class Z { build() {} area() {} }\n"),
        ("b.ts", "import * as a from './a';\nimport * as o from './o';\nexport function f() {\n  a.base.build();\n  new a.base.Box().area();\n  const x = new o.Box();\n  x.area();\n  return a.base.build;\n}\n"),
    ];
    let cases: &[Case] = &[
        ("db/models/base.py::build", python, "b.py:5 b.py:6 b.py:7"),
        (
            "db/models/base.py::Box.area",
            python,
            "b.py:8 b.py:10 b.py:12 b.py:17",
        ),
        ("db/models/other.py::Box.area", python, "b.py:13 b.py:15"),
        ("db/models/base.py::Box.make", python, "b.py:9"),
        ("a/base.ts::build", script, "b.ts:4 b.ts:8"),
        ("a/base.ts::Box.area", script, "b.ts:5"),
        ("o.ts::Box.area", script, "b.ts:7"),
    ];
    for (name, files, expected) in cases {
        assert_eq!(places(&certain(files, name)), *expected, "{name}");
    }
}

/// `class Q(tree.Node)` extends that `Node` and no other one.
#[test]
fn a_subclass_is_one_of_the_class_that_its_file_means() {
    let files: &[(&str, &str)] = &[
        ("tree.py", "class Node:\n    def check(self): pass\n"),
        (
            "base.py",
            "class Node:\n    def check(self): pass\n    def run(self): self.check()\n",
        ),
        (
            "one.py",
            "import tree\nclass Q(tree.Node):\n    def check(self): pass\n",
        ),
        (
            "two.py",
            "import base\nclass Low(base.Node):\n    def check(self): pass\n",
        ),
        (
            "three.py",
            "from base import Node\nclass Low(Node):\n    def check(self): pass\n",
        ),
    ];
    let possible = |name: &str| {
        let files = files
            .iter()
            .map(|(file, text)| ((*file).into(), (*text).into()));
        Project::new(files)
            .users(name)
            .join(" ")
            .contains("base.py:3")
    };
    assert!(possible("two.py::Low.check"));
    assert!(possible("three.py::Low.check"));
    assert!(possible("base.py::Node.check"));
    assert!(!possible("one.py::Q.check"));
}

/// `Config{Name: "x"}` in Go, also where the literal does not repeat its type.
#[test]
fn a_key_of_a_go_literal_uses_its_field() {
    let files: &[(&str, &str)] = &[
        ("a.go", "package a\ntype S struct {\n\tSize int\n}\ntype Low struct {\n\tSize int\n}\n"),
        ("b.go", "package a\nfunc f() {\n\t_ = S{Size: 2}\n\t_ = &Low{Size: 3}\n\t_ = []S{{Size: 4}}\n\t_ = map[string]*Low{\n\t\t\"a\": {Size: 1},\n\t}\n\tSize := 1\n\t_ = map[int]int{Size: 1}\n}\n"),
    ];
    assert_eq!(places(&certain(files, "S.Size")), "b.go:3 b.go:5");
    assert_eq!(places(&certain(files, "Low.Size")), "b.go:4 b.go:7");
}

/// The uses of `name` in the files `b.*` that are proven.
fn certain(files: &[(&str, &str)], name: &str) -> Vec<String> {
    let files = files
        .iter()
        .map(|(file, text)| ((*file).into(), (*text).into()));
    let users = Project::new(files).users(name);
    let certain = users.split(|line| line.starts_with("possible")).next();
    let certain = certain.unwrap_or_default().iter();
    certain
        .filter(|line| line.starts_with("b."))
        .cloned()
        .collect()
}

/// `x.half` with an unknown `x` may be the `half` of some class, `half` alone
/// is not, in a language that names a member with its owner only.
#[test]
fn a_member_of_an_unknown_value_is_a_possible_use() {
    let files: &[(&str, &str)] = &[
        (
            "box.py",
            "class Box:\n    width = 1\n\n    @property\n    def half(self):\n        return self.width\n",
        ),
        (
            "use.py",
            "from somewhere import half\n\ndef one(x):\n    return x.half\n\ndef two(x):\n    return x.width\n\ndef three(half):\n    return half\n",
        ),
        (
            "box.ts",
            "export class Pen {\n  get ink() {\n    return 1;\n  }\n}\nexport type Fn = (ink: string) => void;\n",
        ),
        (
            "use.ts",
            "import * as ink from './nowhere';\nexport type A = ink.Low;\nexport const one = (ink: number) => ink;\n",
        ),
    ];
    let files = files
        .iter()
        .map(|(file, text)| ((*file).into(), (*text).into()));
    let project = Project::new(files);
    let half = project.users("Box.half");
    assert!(
        half.iter()
            .any(|row| row.starts_with("possible use: use.py:4 one")),
        "{half:#?}"
    );
    assert!(!half.join(" ").contains("use.py:1"), "{half:#?}");
    assert!(!half.join(" ").contains("use.py:10"), "{half:#?}");
    let width = project.users("Box.width");
    assert!(
        width.iter().any(|row| row.starts_with("box.py:6")),
        "{width:#?}"
    );
    assert!(
        width
            .iter()
            .any(|row| row.starts_with("possible use: use.py:7 two")),
        "{width:#?}"
    );
    let ink = project.users("Pen.ink");
    assert_eq!(ink, ["no callers"]);
}

/// `this.size = size` and `this.size`: the lines that use the field.
#[test]
fn a_class_uses_its_own_fields() {
    let cases: &[(&str, &str, &[u32])] = &[
        ("a.ts", "export class A {\n  size: number;\n  constructor(size: number) {\n    this.size = size;\n  }\n  twice() {\n    return this.size + this.size;\n  }\n}\n", &[4, 7]),
        ("a.js", "export class A {\n  size = 1;\n  constructor(size) {\n    this.size = size;\n  }\n  twice() {\n    return this.size * 2;\n  }\n}\n", &[4, 7]),
        ("a.php", "<?php\nclass A {\n  private $size;\n  function __construct($size) {\n    $this->size = $size;\n  }\n  function g() {\n    return $this->size;\n  }\n}\n", &[5, 8]),
        ("a.dart", "class A {\n  int size = 0;\n  A(int size) {\n    this.size = size;\n  }\n  int g() {\n    return this.size;\n  }\n}\n", &[4, 7]),
        ("A.java", "class A {\n  int size;\n  A(int size) {\n    this.size = size;\n  }\n  int g() {\n    return this.size;\n  }\n}\n", &[4, 7]),
        ("a.cs", "class A {\n  int size;\n  A(int size) {\n    this.size = size;\n  }\n  int G() {\n    return this.size;\n  }\n}\n", &[4, 7]),
        ("a.kt", "class A {\n  var size: Int = 0\n  fun f(size: Int) {\n    this.size = size\n  }\n  fun g(): Int {\n    return this.size\n  }\n}\n", &[4, 7]),
        ("a.swift", "class A {\n  var size: Int\n  init(size: Int) {\n    self.size = size\n  }\n  func g() -> Int {\n    return self.size\n  }\n}\n", &[4, 7]),
        ("a.scala", "class A {\n  var size: Int = 0\n  def f(size: Int): Unit = {\n    this.size = size\n  }\n  def g: Int = this.size\n}\n", &[4, 6]),
        ("a.cpp", "class A {\n  int size;\n  void f(int size) {\n    this->size = size;\n  }\n  int g() {\n    return this->size;\n  }\n};\n", &[4, 7]),
        ("a.go", "package a\n\ntype A struct {\n\tsize int\n}\n\nfunc (a *A) f(size int) {\n\ta.size = size\n}\n\nfunc (a *A) g() int {\n\treturn a.size\n}\n", &[8, 12]),
        ("a.rs", "struct A {\n    size: u8,\n}\nimpl A {\n    fn f(&mut self, size: u8) {\n        self.size = size;\n    }\n    fn g(&self) -> u8 {\n        self.size\n    }\n}\n", &[6, 9]),
        ("a.py", "class A:\n    size = 0\n\n    def __init__(self, size):\n        self.size = size\n\n    def g(self):\n        return self.size\n", &[5, 8]),
        ("a.groovy", "class A {\n  int size\n  void f(int size) {\n    this.size = size\n  }\n  int g() {\n    return this.size\n  }\n}\n", &[4, 7]),
        ("b.dart", "class A {\n  int size = 0;\n}\nclass B {\n  int size = 0;\n}\nvoid f(A a, B b) {\n  a.size = 1;\n  b.size = 2;\n  a\n    ..size = 3\n    ..size = 4;\n  a.size++;\n  a?.size += 2;\n}\n", &[8, 11, 12, 13, 14]),
        ("b.swift", "class A {\n  var size = 0\n  func f() {\n    let size = 3\n    g(size)\n  }\n  func h() {\n    g(size)\n  }\n}\nfunc k(a: A) {\n  a.size = 1\n  a.size += 2\n}\n", &[8, 12, 13]),
    ];
    for (file, text, expected) in cases {
        let files = [((*file).to_owned(), (*text).to_owned())];
        let answer = Project::new(files).users("A.size");
        let mut lines: Vec<u32> = Vec::new();
        for row in &answer {
            let places = row.strip_prefix(&format!("{file}:"));
            let places = places.and_then(|row| row.split_whitespace().next());
            for place in places.unwrap_or_default().split(',') {
                let (from, to) = place.split_once('-').unwrap_or((place, place));
                if let (Ok(from), Ok(to)) = (from.parse::<u32>(), to.parse()) {
                    lines.extend(from..=to);
                }
            }
        }
        lines.sort_unstable();
        assert_eq!(&lines, expected, "{file}: {answer:#?}");
    }
}

/// Another name for a class or a module, given where it is imported.
#[test]
fn an_import_under_another_name_is_what_it_names() {
    let class = "class Box {\n  open() {}\n  static make() {}\n}\n";
    let use_js = "const Shape = require(\"./box\");\nconst all = [Shape];\nnew Shape().open();\nShape.make();\nclass Low extends Shape {\n  go() {\n    this.open();\n  }\n}\n";
    let use_tsx = "import Shape from \"./box\";\nexport const all = [Shape];\nexport function f(shape: Shape) {\n  shape.open();\n  Shape.make();\n}\nexport const view = <Shape/>;\n";
    let project = |files: &[(&str, String)]| {
        let files = files.iter().cloned();
        Project::new(files.map(|(file, text)| (file.to_owned(), text)))
    };
    let other = "export class Box {\n  open() {}\n  static make() {}\n}\n".to_string();
    let js = project(&[
        ("box.js", format!("{class}module.exports = Box;\n")),
        ("other.js", other.clone()),
        ("use.js", use_js.into()),
    ]);
    let answer = |project: &Project, name: &str| places(&project.users(name));
    assert_eq!(answer(&js, "box.js::Box.open"), "use.js:3 use.js:7");
    assert_eq!(answer(&js, "box.js::Box.make"), "use.js:4");
    let ts = project(&[
        ("box.ts", format!("export default {class}")),
        ("other.ts", other),
        ("use.tsx", use_tsx.into()),
    ]);
    assert_eq!(answer(&ts, "box.ts::Box.open"), "use.tsx:4");
    assert_eq!(answer(&ts, "box.ts::Box.make"), "use.tsx:5");
    let users = answer(&ts, "box.ts::Box");
    for line in [2, 3, 7] {
        assert!(users.contains(&format!("use.tsx:{line}")), "{users}");
    }
}

/// What a module does not have, no definition of that name elsewhere is.
#[test]
fn a_member_of_a_module_is_looked_for_in_it() {
    let files = [
        ("go.mod", "module example.com/app\n"),
        ("reg/reg.go", "package reg\n\ntype Reg struct{}\n\nfunc (r *Reg) Match(s string) bool { return true }\n"),
        ("run/run.go", "package run\n\nimport \"path/filepath\"\n\nfunc Run() {\n\tfilepath.Match(\"a\", \"b\")\n}\n"),
        ("low.ts", "export function _slug() {}\n"),
        ("checks.ts", "export { _slug as slug } from \"./low\";\n"),
        ("schemas.ts", "import * as checks from \"./checks\";\nimport * as low from \"./low\";\nexport function slug() {\n  checks.slug();\n  low.slug();\n  return [low];\n}\n"),
        ("values.ts", "export const low = 1;\n"),
        ("make.ts", "import type { Pen } from \"./pen\";\nexport const make: (size: number) => Pen = other();\n"),
        ("pen.ts", "export class Pen {\n  draw() {}\n}\nexport class Pencil {\n  draw() {}\n}\n"),
        ("draw.ts", "import { make } from \"./make\";\nmake(1).draw();\n"),
    ];
    let project = Project::new(files.map(|(file, text)| (file.into(), text.into())));
    let answer = |name: &str| project.users(name).join("\n");
    assert_eq!(answer("Match"), "no callers");
    assert_eq!(answer("schemas.ts::slug"), "no callers");
    assert_eq!(answer("values.ts::low"), "no callers");
    let slug = answer("_slug");
    assert!(slug.contains("schemas.ts:4"), "{slug}");
    assert!(!slug.contains("schemas.ts:5"), "{slug}");
    assert!(answer("Pen.draw").starts_with("draw.ts:2"));
}

/// `const useStore = create();` is called as a function is.
#[test]
fn a_call_of_what_a_variable_holds() {
    let cases: &[Case] = &[
        (
            "useStore",
            &[
                (
                    "s.ts",
                    "export const useStore = create(1);\nfunction own() {\n  useStore();\n}\n",
                ),
                (
                    "b.ts",
                    "import { useStore } from \"./s\";\nexport const f = () => useStore();\n",
                ),
                ("c.ts", "function g(useStore: any) {\n  useStore();\n}\n"),
            ],
            "b.ts:2 s.ts:3",
        ),
        (
            "run",
            &[
                ("s.js", "const run = wrap(1);\nmodule.exports = { run };\n"),
                (
                    "b.js",
                    "const { run } = require(\"./s\");\nfunction f() {\n  run();\n}\n",
                ),
            ],
            "b.js:3 s.js:2",
        ),
        (
            "Run",
            &[
                ("go.mod", "module e.com/a\n"),
                (
                    "s/s.go",
                    "package s\n\nvar Run = wrap(1)\n\nfunc own() {\n\tRun()\n}\n",
                ),
                ("s/t.go", "package s\n\nfunc two() {\n\tRun()\n}\n"),
                (
                    "b/b.go",
                    "package b\n\nimport \"e.com/a/s\"\n\nfunc F() {\n\ts.Run()\n}\n",
                ),
                ("x/x.go", "package x\n\nfunc F() {\n\tRun()\n}\n"),
            ],
            "b/b.go:6 s/s.go:6 s/t.go:4",
        ),
        (
            "start",
            &[
                ("s.kt", "val start = wrap(1)\nfun own() {\n  start()\n}\n"),
                ("b.kt", "fun f() {\n  start()\n}\n"),
            ],
            "b.kt:2 s.kt:3",
        ),
        (
            "start",
            &[(
                "s.swift",
                "let start = wrap(1)\nfunc own() {\n  start()\n}\n",
            )],
            "s.swift:3",
        ),
        (
            "START",
            &[(
                "src/lib.rs",
                "static START: fn() = go;\nfn go() {}\nfn own() {\n    START();\n}\n",
            )],
            "src/lib.rs:4",
        ),
        (
            "start",
            &[(
                "s.c",
                "static void (*start)(int) = go;\nvoid own(void) {\n  start(1);\n}\n",
            )],
            "s.c:3",
        ),
        (
            "start",
            &[(
                "s.scala",
                "object A {\n  val start = wrap(1)\n  def own() = {\n    start(2)\n  }\n}\n",
            )],
            "s.scala:4",
        ),
        (
            "start",
            &[(
                "s.lua",
                "local start = wrap(1)\nfunction own()\n  start()\nend\n",
            )],
            "s.lua:3",
        ),
    ];
    for (name, files, expected) in cases {
        let files = files.iter().copied();
        let project = Project::new(files.map(|(file, text)| (file.into(), text.into())));
        let mut found: Vec<_> = places(&project.users(name))
            .split(' ')
            .map(String::from)
            .collect();
        found.sort_unstable();
        assert_eq!(found.join(" "), *expected, "{name}");
    }
}

/// `self.size = 1` is all that Python, JavaScript and Ruby have to say that
/// there is a `size`.
#[test]
fn an_attribute_is_defined_by_its_first_assignment() {
    let project = Project::new([
        ("a.py".into(), "class Box:\n    def __init__(self, size, other):\n        self.size = size\n        self.a, self.b = 1, 2\n        self.width = other.width\n\n    def grow(self):\n        self.size += 1\n        self.late = self.a\n        return self.size\n\n\ndef f(box: Box, size):\n    return box.size\n".into()),
        ("b.py".into(), "from a import Box\n\n\nclass Low(Box):\n    def go(self):\n        self.size = 4\n        self.fresh = 1\n\n\nclass Pen:\n    def __init__(self):\n        self.size = 1\n".into()),
        ("c.js".into(), "class Jar {\n  constructor(lid) {\n    this.lid = lid;\n  }\n  open() {\n    return this.lid;\n  }\n}\n".into()),
        ("d.rb".into(), "class Cup\n  def initialize\n    @hot = 1\n  end\n\n  def cool\n    @hot -= 1\n  end\nend\nclass Mug\n  def f\n    @hot\n  end\nend\n".into()),
    ]);
    let of = |name: &str| {
        let answer = places(&project.users(name));
        let mut all: Vec<_> = answer.split(' ').map(String::from).collect();
        all.sort_unstable();
        all.join(" ")
    };
    assert_eq!(of("Box.size"), "a.py:10 a.py:14 a.py:8 b.py:6");
    assert_eq!(of("Box.a"), "a.py:9");
    assert_eq!(of("Jar.lid"), "c.js:6");
    assert_eq!(of("Cup.@hot"), "d.rb:7");
    for name in ["Pen.size", "Box.b", "Box.width", "Box.late"] {
        assert_eq!(project.users(name).join(" "), "no callers", "{name}");
    }
    // `Low` may have it from a class that this file does not show.
    assert!(project.users("fresh").join(" ").contains("no symbol"));
}

/// Who imports `Box` gets the interface and the constant, and who asks for it
/// means both.
#[test]
fn a_type_and_a_value_of_one_name_are_one_answer() {
    let project = Project::new([
        ("s.ts".into(), "export interface Box {\n  a: number;\n}\nexport const Box: Make<Box> = make();\nexport function box(): Box {\n  return new Box();\n}\n".into()),
        ("t.ts".into(), "import * as z from \"./s\";\nconst a: z.Box = z.box();\nconst b = new z.Box();\n".into()),
        ("p/Outer.java".into(), "package p;\npublic class Outer {\n  public static class Inner {}\n}\n".into()),
        ("q/Use.java".into(), "package q;\nimport p.Outer.Inner;\nclass Use {\n  Inner a;\n}\n".into()),
    ]);
    let mut users = project.users("s.ts::Box");
    users.sort_unstable();
    assert_eq!(places(&users), "s.ts:5 s.ts:6 t.ts:2 t.ts:3");
    assert_eq!(places(&project.users("Outer")), "q/Use.java:2");
}

/// `again = again()` calls what the variable holds, however often the line has
/// the name.
#[test]
fn a_local_variable_that_is_called_in_a_line_with_its_name() {
    let project = Project::new([(
        "a.py".into(),
        "def again(x):\n    return x\n\n\ndef live(rows):\n    for again in rows:\n        again = again()\n    return again\n\n\ndef two():\n    return again(1) + again(2)\n".into(),
    )]);
    assert_eq!(places(&project.users("again")), "a.py:12");
}

/// Components of records, and members of types that are joined of others.
#[test]
fn members_of_records_and_of_type_aliases() {
    let project = Project::new([
        ("Leg.java".into(), "record Row(int cell) {\n  int two() { return 2; }\n}\nrecord Leg(Row row, int n) {\n  Leg { if (n < 0) throw new Error(); }\n}\nclass W {\n  int f(Leg leg) {\n    int a = leg.row().cell();\n    return leg.row().two() + leg.n();\n  }\n}\nrecord Own(int cut) {\n  public int cut() { return 1; }\n  static int g(Own o) {\n    return o.cut();\n  }\n}\n".into()),
        ("d.cs".into(), "record Pan(int Rim);\nrecord Pot(Pan Lid, int N) { public int Two => N * 2; }\nclass W {\n  int F(Pot pot) {\n    return pot.Lid.Rim + pot.N;\n  }\n}\n".into()),
        ("t.ts".into(), "export type Shape = { side: number; area(): number };\nexport type Round = Shape & { rad: number };\nexport type Maybe = Shape | null;\nexport type Kind = { kind: 'a'; x: number } | { kind: 'b'; y: number };\n".into()),
        ("u.ts".into(), "import type { Shape, Round, Maybe, Kind } from './t';\nexport function a(s: Shape) { return s.side + s.area(); }\nexport function b(s: Round) { return s.rad + s.side; }\nexport function c(s: Maybe) { return s.side; }\nexport function d(s: Readonly<Shape>) { return s.side; }\nexport function e(k: Kind) { return k.kind === 'a' ? k.x : k.y; }\ntype Own = { side: number };\nexport function f({ side }: Own) { return side; }\nconst o: Own = { side: 1 };\n".into()),
    ]);
    for (name, uses) in [
        ("Row.cell", "Leg.java:9"),
        ("Row.two", "Leg.java:10"),
        ("Leg.row", "Leg.java:9 Leg.java:10"),
        ("Leg.n", "Leg.java:5 Leg.java:10"),
        ("Own.cut", "Leg.java:16"),
        ("Pan.Rim", "d.cs:5"),
        ("Pot.N", "d.cs:2 d.cs:5"),
        ("Shape.side", "u.ts:2 u.ts:3 u.ts:4 u.ts:5"),
        ("Shape.area", "u.ts:2"),
        ("Round.rad", "u.ts:3"),
        ("Kind.kind", "u.ts:6"),
        ("Kind.y", "u.ts:6"),
        ("Own.side", "u.ts:8 u.ts:9"),
    ] {
        assert_eq!(places(&project.users(name)), uses, "{name}");
    }
}

/// `list[Box]` names a type, and `def f[T]` a name of its own. What a
/// comprehension runs over has a type too.
#[test]
fn a_type_in_brackets_in_python() {
    let project = Project::new([(
        "a.py".into(),
        "class Box:\n    def area(self):\n        return 1\n\n\nclass Pen:\n    def area(self):\n        return 2\n\n\ndef f(b: Box, l: list[Box], d: dict[str, Pen]):\n    b.area()\n    sum(x.area() for x in l)\n    [y.area() for y in l if y]\n    {z.area() for z in l}\n    {w.area(): 1 for w in l}\n    d[0].area()\n\n\ndef g[T: Box](b: T):\n    b.area()\n".into(),
    )]);
    assert_eq!(
        places(&project.users("Box.area")),
        "a.py:12 a.py:13 a.py:14 a.py:15 a.py:16 a.py:21"
    );
    assert_eq!(places(&project.users("Pen.area")), "a.py:17");
}

/// A module of TypeScript is handed on by name and with all that it exports, and
/// `z.Card` is a type of it, too.
#[test]
fn types_and_calls_behind_the_name_of_a_module() {
    let files = [
        ("s/card.ts", "export class Card { a = 1 }\n"),
        ("other.ts", "export class Card { b = 1 }\n"),
        (
            "s/index.ts",
            "import * as z from \"./card.js\";\nexport { z };\nexport * from \"./card.js\";\n",
        ),
        ("top.ts", "export * from \"./s/index.js\";\n"),
        ("ns.ts", "export * as ns from \"./s/card.js\";\n"),
        (
            "u1.ts",
            "import { z } from \"./s/index.js\";\nnew z.Card();\n",
        ),
        (
            "u2.ts",
            "import { z } from \"./top.js\";\nnew z.Card();\nlet a: z.Card;\n",
        ),
        (
            "u3.ts",
            "import * as z from \"./top.js\";\nfunction f(b: z.Card): z.Card[] { return b; }\n",
        ),
        (
            "u4.ts",
            "import { ns as k } from \"./ns.js\";\nlet a: k.Card;\n",
        ),
        (
            "u5.ts",
            "import * as z from \"somewhere\";\nlet a: z.Card;\n",
        ),
    ];
    let project = Project::new(files.map(|(file, text)| (file.into(), text.into())));
    assert_eq!(
        places(&project.users("s/card.ts::Card")),
        "u1.ts:2 u3.ts:2 u4.ts:2 u2.ts:2 u2.ts:3"
    );
    assert_eq!(places(&project.users("other.ts::Card")), "");
}

/// A file may use a definition outside of every function, and call it there.
#[test]
fn uses_beside_a_call_outside_of_every_function() {
    let files = [
        ("card.ts", "export class Card { a = 1 }\n"),
        (
            "a.ts",
            "import { Card } from \"./card\";\nnew Card();\nlet a: Card;\n",
        ),
        ("m.py", "def run():\n    pass\n"),
        (
            "b.py",
            "from m import (\n    run,\n)\n\nrun()\nTABLE = [\n    run,\n]\n",
        ),
    ];
    let project = Project::new(files.map(|(file, text)| (file.into(), text.into())));
    assert_eq!(places(&project.users("Card")), "a.ts:2 a.ts:3");
    assert_eq!(places(&project.users("run")), "b.py:5 b.py:7");
}

/// Tests in JavaScript stand outside of every function, and `<Card/>` runs
/// `Card`. `impact` said that nothing reaches what only a test calls.
#[test]
fn impact_and_path_know_tests_and_elements() {
    let files = [
        (
            "a.js",
            "export function load() { return 1; }\nexport function save() { return load(); }\nexport function dead() {}\n",
        ),
        (
            "a.test.js",
            "import { load, save, dead } from \"./a\";\n\ntest(\"a\", () => { load(); });\ntest(\"b\", () => { save(); });\n",
        ),
        ("card.tsx", "export function Card() { return <b/>; }\n"),
        (
            "page.tsx",
            "import { Card } from \"./card\";\nexport function Page() { return <Card />; }\n",
        ),
        ("m.py", "def f():\n    return 1\n\nclass Box:\n    size = 1\n"),
        ("latest_run.py", "from m import f\n\nx = f()\nprint(x.size)\n"),
    ];
    let project = Project::new(files.map(|(file, text)| (file.into(), text.into())));
    for (question, answer) in [
        (
            &["impact", "load"][..],
            "a.js:2  save\n  a.test.js:4  <module>  test\na.test.js:3  <module>  test\n",
        ),
        (&["impact", "save"], "a.test.js:4  <module>  test\n"),
        (&["impact", "dead"], "nothing reached\n"),
        (&["impact", "f"], "latest_run.py:3  <module>\n"),
        (&["impact", "Card"], "page.tsx:2  Page\n"),
        (&["callees", "Page"], "card.tsx:1  Card\n"),
        (
            &["path", "--from", "Page", "--to", "Card"],
            "page.tsx:2  Page\n  page.tsx:2  Card\n",
        ),
        (
            &["who-calls", "Box::size", "f"],
            "Box::size\nno resolved callers\npossible use: latest_run.py:4 <module> — receiver type not proven\n\nf\nlatest_run.py:3  <module>\n",
        ),
    ] {
        let said = project.ask(question).join("\n") + "\n";
        assert_eq!(said, answer, "{question:?}");
    }
    let brief = project.ask(&["brief", "load"]).join("\n");
    assert!(brief.contains("called by save and 1 test"), "{brief}");
    let brief = project.ask(&["brief", "f"]).join("\n");
    assert!(brief.contains("called by latest_run.py"), "{brief}");
}

/// `Card.vue` and `Card.svelte` are the component `Card`, whatever uses it.
#[test]
fn a_component_is_its_file() {
    let files = [
        ("api.js", "export function load() { return 1; }\n"),
        (
            "Card.svelte",
            "<script>\n  import { load } from './api';\n  function pick() { return load(); }\n</script>\n<b on:click={pick}/>\n",
        ),
        (
            "Page.svelte",
            "<script>\n  import Card from './Card.svelte';\n</script>\n<p/>\n<Card title='a' />\n",
        ),
        (
            "use.ts",
            "import Card from './Card.svelte';\nexport function show() { return new Card({}); }\n",
        ),
        (
            "ui/Box.vue",
            "<template>\n  <p>{{ hue() }}</p>\n</template>\n<script setup>\nfunction hue() { return 2 }\n</script>\n",
        ),
        ("ui/ShopItem.vue", "<template><p/></template>\n"),
        (
            "App.vue",
            "<template>\n  <Box/>\n  <shop-item/>\n</template>\n<script setup>\nimport Box from './ui/Box.vue'\nimport ShopItem from './ui/ShopItem.vue'\n</script>\n",
        ),
        ("Auto.vue", "<template>\n  <Box/>\n</template>\n"),
        (
            "routes.js",
            "export const routes = [\n  { component: () => import('./ui/Box.vue') },\n];\n",
        ),
    ];
    let project = Project::new(files.map(|(file, text)| (file.into(), text.into())));
    for (question, answer) in [
        (&["who-calls", "Card"][..], "Page.svelte:5  Page\nuse.ts:2  show"),
        (
            &["impact", "load"],
            "Card.svelte:3  pick\n  Card.svelte:1  Card\n    Page.svelte:1  Page\n    use.ts:2  show",
        ),
        (
            &["who-calls", "Box"],
            "App.vue:2  App\nAuto.vue:2  Auto\nroutes.js:2  component",
        ),
        (&["who-calls", "ShopItem"], "App.vue:3  App"),
        (&["callees", "Box"], "ui/Box.vue:5  hue"),
        (&["search-symbol", "Box"], "ui/Box.vue:1  Box  class"),
    ] {
        assert_eq!(project.ask(question).join("\n"), answer, "{question:?}");
    }
}

/// Whoever changes `Mem.get` changes what `store.get()` with a `Store` does.
#[test]
fn impact_goes_through_the_base_type() {
    let files = [
        (
            "m.py",
            "class Store:\n    def get(self): ...\n\nclass Mem(Store):\n    def get(self):\n        return 1\n",
        ),
        (
            "u.py",
            "from m import Store\n\ndef read(store: Store):\n    return store.get()\n\ndef test_read():\n    read(None)\n",
        ),
    ];
    let project = Project::new(files.map(|(file, text)| (file.into(), text.into())));
    assert_eq!(
        project.ask(&["impact", "Mem::get"]).join("\n"),
        "u.py:3  read\n  u.py:6  test_read  test"
    );
}
