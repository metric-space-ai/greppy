//! A function is used where it is passed on, not only where it is called:
//! `items.map(half)`, `{ on: half }`, `route("/", half)`. And a variable of
//! the same name is another thing.

use std::path::Path;
use std::process::Command;

/// File, source, and the lines that use `half_a` as an argument, `half_b` in a
/// value that is returned or stored, and `half_c` outside of every function.
const PASSED_ON: &[(&str, &str, [u32; 3])] = &[
    ("a.js", "function half_a(a) { return a }\nfunction half_b(a) { return a }\nfunction half_c(a) { return a }\nfunction run_a(x) { return x.map(half_a) }\nfunction run_b() { return { half_b } }\nconst run_c = route('/', half_c)\n", [4, 5, 6]),
    ("a.ts", "function half_a(a: number) { return a }\nfunction half_b(a: number) { return a }\nfunction half_c(a: number) { return a }\nfunction run_a(x: number[]) { return x.map(half_a) }\nfunction run_b() { return { on: half_b } }\nconst run_c = route('/', half_c)\n", [4, 5, 6]),
    ("a.py", "def half_a(a): return a\ndef half_b(a): return a\ndef half_c(a): return a\ndef run_a(x): return map(half_a, x)\ndef run_b(): return {'on': half_b}\nrun_c = route('/', half_c)\n", [4, 5, 6]),
    ("a.go", "package a\nfunc half_a(a int) int { return a }\nfunc half_b(a int) int { return a }\nfunc half_c(a int) int { return a }\nfunc run_a(x X) { x.Each(half_a) }\nfunc run_b() F { return F{on: half_b} }\nvar run_c = route(half_c)\n", [5, 6, 7]),
    ("a.rs", "fn half_a(a: i32) -> i32 { a }\nfn half_b(a: i32) -> i32 { a }\nfn half_c(a: i32) -> i32 { a }\nfn run_a(x: Vec<i32>) { x.into_iter().map(half_a); }\nfn run_b() -> F { F { on: half_b } }\nstatic run_c: F = route(half_c);\n", [4, 5, 6]),
    ("a.c", "int half_a(int a) { return a; }\nint half_b(int a) { return a; }\nint half_c(int a) { return a; }\nvoid run_a(X *x) { each(x, half_a); }\nvoid run_b(X *x) { x->on = half_b; }\nstruct ops run_c = { .on = half_c };\n", [4, 5, 6]),
    ("a.cpp", "int half_a(int a) { return a; }\nint half_b(int a) { return a; }\nint half_c(int a) { return a; }\nvoid run_a(X &x) { x.each(half_a); }\nvoid run_b(X &x) { x.on = &half_b; }\nauto run_c = route(half_c);\n", [4, 5, 6]),
    ("A.java", "class A {\n static int half_a(int a) { return a; }\n static int half_b(int a) { return a; }\n static int half_c(int a) { return a; }\n void run_a(X x) { x.each(A::half_a); }\n F run_b() { return A::half_b; }\n F run_c = route(A::half_c);\n}\n", [5, 6, 7]),
    ("a.kt", "fun half_a(a: Int) = a\nfun half_b(a: Int) = a\nfun half_c(a: Int) = a\nfun run_a(x: List<Int>) { x.map(::half_a) }\nfun run_b(): F { return ::half_b }\nval run_c = route(::half_c)\n", [4, 5, 6]),
    ("a.cs", "class A {\n static int half_a(int a) { return a; }\n static int half_b(int a) { return a; }\n static int half_c(int a) { return a; }\n void run_a(X x) { x.Select(half_a); }\n F run_b() { return half_b; }\n F run_c = Route(half_c);\n}\n", [5, 6, 7]),
    ("a.rb", "def half_a(a) a end\ndef half_b(a) a end\ndef half_c(a) a end\ndef run_a(x) x.map(&method(:half_a)) end\ndef run_b() { on: method(:half_b) } end\nrun_c = route(method(:half_c))\n", [4, 5, 6]),
    ("a.php", "<?php\nfunction half_a($a) { return $a; }\nfunction half_b($a) { return $a; }\nfunction half_c($a) { return $a; }\nfunction run_a($x) { return array_map(half_a(...), $x); }\nfunction run_b() { return ['on' => half_b(...)]; }\n$run_c = route('half_c');\n", [5, 6, 7]),
    ("a.swift", "func half_a(_ a: Int) -> Int { return a }\nfunc half_b(_ a: Int) -> Int { return a }\nfunc half_c(_ a: Int) -> Int { return a }\nfunc run_a(x: [Int]) { x.map(half_a) }\nfunc run_b() -> F { return F(on: half_b) }\nlet run_c = route(half_c)\n", [4, 5, 6]),
    ("a.scala", "object A {\n def half_a(a: Int) = a\n def half_b(a: Int) = a\n def half_c(a: Int) = a\n def run_a(x: List[Int]) = x.map(half_a)\n def run_b() = Map(\"on\" -> half_b)\n val run_c = route(half_c)\n}\n", [5, 6, 7]),
    ("a.lua", "function half_a(a) return a end\nfunction half_b(a) return a end\nfunction half_c(a) return a end\nfunction run_a(x) return each(x, half_a) end\nfunction run_b() return { on = half_b } end\nrun_c = route(half_c)\n", [4, 5, 6]),
    ("a.dart", "int half_a(int a) { return a; }\nint half_b(int a) { return a; }\nint half_c(int a) { return a; }\nvoid run_a(x) { x.map(half_a); }\nrun_b() { return {'on': half_b}; }\nvar run_c = route(half_c);\n", [4, 5, 6]),
    ("a.ex", "defmodule A do\n  def half_a(a), do: a\n  def half_b(a), do: a\n  def half_c(a), do: a\n  def run_a(x) do\n    Enum.map(x, &half_a/1)\n  end\n  def run_b() do\n    %{on: &half_b/1}\n  end\n  @run_c route(&half_c/1)\nend\n", [6, 9, 11]),
    ("a.zig", "fn half_a(a: i32) i32 { return a; }\nfn half_b(a: i32) i32 { return a; }\nfn half_c(a: i32) i32 { return a; }\nfn run_a(x: X) void { x.each(half_a); }\nfn run_b() F { return F{ .on = half_b }; }\nconst run_c = route(half_c);\n", [4, 5, 6]),
    ("a.hs", "module A where\nhalf_a a = a\nhalf_b a = a\nhalf_c a = a\nrun_a x = map half_a x\nrun_b = F { on = half_b }\nrun_c = route half_c\n", [5, 6, 7]),
    ("a.ml", "let half_a a = a\nlet half_b a = a\nlet half_c a = a\nlet run_a x = List.map half_a x\nlet run_b () = { on = half_b }\nlet run_c = route half_c\n", [4, 5, 6]),
    ("a.jl", "half_a(a) = a\nhalf_b(a) = a\nhalf_c(a) = a\nfunction run_a(x)\n  map(half_a, x)\nend\nfunction run_b()\n  Dict(:on => half_b)\nend\nrun_c = route(half_c)\n", [5, 8, 10]),
    ("a.r", "half_a <- function(a) a\nhalf_b <- function(a) a\nhalf_c <- function(a) a\nrun_a <- function(x) lapply(x, half_a)\nrun_b <- function() list(on = half_b)\nrun_c <- route(half_c)\n", [4, 5, 6]),
    ("a.vue", "<template><p /></template>\n<script>\nfunction half_a(a) { return a }\nfunction half_b(a) { return a }\nfunction half_c(a) { return a }\nfunction run_b() { return { half_b } }\nfunction run_a(x) { return x.map(half_a) }\nconst run_c = route('/', half_c)\n</script>\n", [7, 6, 8]),
    ("a.tsx", "function half_a(a) { return a }\nfunction half_b(a) { return a }\nfunction half_c(a) { return a }\nfunction run_a(x) { return x.map(half_a) }\nfunction run_b() { return <a onClick={half_b}/> }\nconst run_c = route('/', half_c)\n", [4, 5, 6]),
    ("a.clj", "(defn half_a [a] a)\n(defn half_b [a] a)\n(defn half_c [a] a)\n(defn run_a [x] (map half_a x))\n(defn run_b [] {:on half_b})\n(def run_c (route half_c))\n", [4, 5, 6]),
    ("a.scm", "(define (half_a a) a)\n(define (half_b a) a)\n(define (half_c a) a)\n(define (run_a x) (map half_a x))\n(define (run_b) (list half_b))\n(define run_c (route half_c))\n", [4, 5, 6]),
    ("a.erl", "-module(a).\nhalf_a(A) -> A.\nhalf_b(A) -> A.\nhalf_c(A) -> A.\nrun_a(X) -> lists:map(fun half_a/1, X).\nrun_b() -> #{on => fun half_b/1}.\nrun_c() -> route(fun half_c/1).\n", [5, 6, 7]),
    ("A.elm", "module A exposing (..)\nhalf_a a = a\nhalf_b a = a\nhalf_c a = a\nrun_a x = List.map half_a x\nrun_b = { on = half_b }\nrun_c = route half_c\n", [5, 6, 7]),
    ("a.gleam", "pub fn half_a(a) { a }\npub fn half_b(a) { a }\npub fn half_c(a) { a }\npub fn run_a(x) { list.map(x, half_a) }\npub fn run_b() { F(on: half_b) }\nconst run_c = [half_c]\n", [4, 5, 6]),
    ("a.fs", "module A\nlet half_a a = a\nlet half_b a = a\nlet half_c a = a\nlet run_a x = List.map half_a x\nlet run_b () = { on = half_b }\nlet run_c = route half_c\n", [5, 6, 7]),
    ("a.groovy", "def half_a(a) { return a }\ndef half_b(a) { return a }\ndef half_c(a) { return a }\ndef run_a(x) { x.collect(this.&half_a) }\ndef run_b() { [on: this.&half_b] }\ndef run_c = route(this.&half_c)\n", [4, 5, 6]),
    ("a.gd", "func half_a(a):\n\treturn a\nfunc half_b(a):\n\treturn a\nfunc half_c(a):\n\treturn a\nfunc run_a(x):\n\tx.map(half_a)\nfunc run_b():\n\treturn [half_b]\nvar run_c = route(half_c)\n", [8, 10, 11]),
    ("a.d", "int half_a(int a) { return a; }\nint half_b(int a) { return a; }\nint half_c(int a) { return a; }\nvoid run_a(X x) { x.each(&half_a); }\nF run_b() { return &half_b; }\nauto run_c = route(&half_c);\n", [4, 5, 6]),
    ("a.m", "int half_a(int a) { return a; }\nint half_b(int a) { return a; }\nint half_c(int a) { return a; }\nvoid run_a(X *x) { each(x, half_a); }\nvoid run_b(X *x) { x->on = half_b; }\nstruct ops run_c = { .on = half_c };\n", [4, 5, 6]),
    ("a.cr", "def half_a(a) a end\ndef half_b(a) a end\ndef half_c(a) a end\ndef run_a(x) each(x, ->half_a(Int32)) end\ndef run_b() [->half_b(Int32)] end\nrun_c = route(->half_c(Int32))\n", [4, 5, 6]),
    ("a.nix", "let\n  half_a = a: a;\n  half_b = a: a;\n  half_c = a: a;\n  run_a = x: map half_a x;\n  run_b = { on = half_b; };\n  run_c = route half_c;\nin run_a\n", [5, 6, 7]),
];

/// Nobody uses `half` here: parameters, variables, fields and labels.
const ANOTHER: &[(&str, &str)] = &[
    ("n.js", "function half(a) { return a }\nfunction r1(half) { return f(half) }\nfunction r2(x) { return f(x.half, { half: 1 }) }\nfunction r3() { const half = 2; return f(half) }\nconst r4 = half => f(half)\nfunction r5(x) { const { half } = x; for (const h of x) f(h); return f(half) }\n"),
    ("n.ts", "function half(a: number) { return a }\nfunction r1(half: number) { return f(half) }\nfunction r2(x: X) { return f(x.half, { half: 1 }) }\nfunction r3() { const half = 2; return f(half) }\nconst r4 = (half: number) => f(half)\ninterface I { half: number }\n"),
    ("n.py", "def half(a): return a\ndef r1(half): return f(half)\ndef r2(x): return f(x.half, half=1)\ndef r3(x):\n    half = 2\n    return f(half)\nr4 = lambda half: f(half)\ndef r5(x): return [f(half) for half in x]\ndef r6(x):\n    with x as half:\n        f(half)\ndef r7(x):\n    a, half = x\n    f(half)\n"),
    ("n.go", "package a\nfunc half(a int) int { return a }\nfunc r1(half int) { f(half) }\nfunc r2(x X) { f(x.half, F{half: 1}) }\nfunc r3() {\n half := 2\n f(half)\n}\nfunc r4(x X) {\n for _, half := range x {\n  f(half)\n }\n}\nfunc r5() {\n var half int\n f(half)\n}\n"),
    ("n.rs", "fn half(a: i32) -> i32 { a }\nfn r1(half: i32) { f(half); }\nfn r2(x: X) { f(x.half, F { half: 1 }); }\nfn r3() {\n let half = 2;\n f(half);\n}\nfn r4(x: X) { x.map(|half| f(half)); }\nfn r5(x: X) {\n if let Some(half) = x {\n  f(half);\n }\n}\nfn r6(x: X) {\n for half in x {\n  f(half);\n }\n}\n"),
    ("n.c", "int half(int a) { return a; }\nvoid r1(int half) { f(half); }\nvoid r2(X *x) { f(x->half, x->half); }\nvoid r3() {\n int half = 2;\n f(half);\n}\nvoid r4(char *half) { f(half); }\n"),
    ("n.cpp", "int half(int a) { return a; }\nvoid r1(int half) { f(half); }\nvoid r2(X &x) { f(x.half); }\nvoid r3() {\n int half = 2;\n f(half);\n}\nvoid r4(X &half) { f(half); }\nauto r5 = [](int half) { return f(half); };\nvoid r6(X &x) {\n for (auto &half : x) f(half);\n}\n"),
    ("N.java", "class N {\n static int half(int a) { return a; }\n void r1(int half) { f(half); }\n void r2(X x) { f(x.half); }\n void r3() {\n  int half = 2;\n  f(half);\n }\n void r4(X x) { x.each(half -> f(half)); }\n void r5(X x) {\n  for (int half : x) f(half);\n }\n}\n"),
    ("n.kt", "fun half(a: Int) = a\nfun r1(half: Int) { f(half) }\nfun r2(x: X) { f(x.half, half = 1) }\nfun r3() {\n val half = 2\n f(half)\n}\nfun r4(x: X) { x.map { half -> f(half) } }\nfun r5(x: X) {\n for (half in x) f(half)\n}\n"),
    ("n.cs", "class N {\n static int half(int a) { return a; }\n void r1(int half) { f(half); }\n void r2(X x) { f(x.half, half: 1); }\n void r3() {\n  var half = 2;\n  f(half);\n }\n void r4(X x) { x.Each(half => f(half)); }\n void r5(X x) {\n  foreach (var half in x) f(half);\n }\n}\n"),
    ("n.php", "<?php\nfunction half($a) { return $a; }\nfunction r1($half) { f($half); }\nfunction r2($x) { f($x->half, half: 1); }\nfunction r3() {\n $half = 2;\n f($half, ['half' => 1]);\n}\n"),
    ("n.swift", "func half(_ a: Int) -> Int { return a }\nfunc r1(half: Int) { f(half) }\nfunc r2(x: X) { f(x.half, half: 1) }\nfunc r3() {\n let half = 2\n f(half)\n}\nfunc r4(x: X) { x.map { half in f(half) } }\nfunc r5(x: X) {\n for half in x { f(half) }\n}\nfunc r6(with half: Int) { f(half) }\n"),
    ("n.scala", "object N {\n def half(a: Int) = a\n def r1(half: Int) = f(half)\n def r2(x: X) = f(x.half, half = 1)\n def r3() = {\n  val half = 2\n  f(half)\n }\n def r4(x: X) = x.map(half => f(half))\n def r5(x: X) = {\n  for (half <- x) f(half)\n }\n def r6(x: X) = x match {\n  case Some(half) => f(half)\n }\n}\n"),
    ("n.lua", "function half(a) return a end\nfunction r1(half) f(half) end\nfunction r2(x) f(x.half, { half = 1 }) end\nfunction r3()\n local half = 2\n f(half)\nend\nfunction r4(x)\n for _, half in ipairs(x) do f(half) end\nend\n"),
    ("n.dart", "int half(int a) { return a; }\nvoid r1(int half) { f(half); }\nvoid r2(x) { f(x.half, half: 1); }\nvoid r3() {\n var half = 2;\n f(half);\n}\nvoid r4(x) { x.map((half) => f(half)); }\nvoid r5(x) {\n for (var half in x) { f(half); }\n}\n"),
    ("n.ex", "defmodule N do\n  def half(a), do: a\n  def r1(half) do\n    f(half)\n  end\n  def r2(x) do\n    f(x.half, half: 1)\n  end\n  def r3() do\n    half = 2\n    f(half)\n  end\n  def r4(x) do\n    Enum.map(x, fn half -> f(half) end)\n  end\nend\n"),
    ("n.zig", "fn half(a: i32) i32 { return a; }\nfn r1(half: i32) void { f(half); }\nfn r2(x: X) void { f(x.half, .{ .half = 1 }); }\nfn r3() void {\n const half = 2;\n f(half);\n}\nfn r4(x: X) void {\n for (x) |half| { f(half); }\n}\n"),
    ("n.hs", "module N where\nhalf a = a\nr1 half = f half\nr3 = let half = 2 in f half\nr4 x = map (\\half -> f half) x\n"),
    ("n.ml", "let half a = a\nlet r1 half = f half\nlet r3 () =\n  let half = 2 in\n  f half\nlet r4 x = List.map (fun half -> f half) x\n"),
    ("n.jl", "half(a) = a\nfunction r1(half)\n  f(half)\nend\nfunction r2(x)\n  f(x.half; half=1)\nend\nfunction r3()\n  half = 2\n  f(half)\nend\nr4(half) = f(half)\nfunction r5(x)\n  for half in x\n    f(half)\n  end\nend\nr6(x) = map(half -> f(half), x)\n"),
    ("n.r", "half <- function(a) a\nr1 <- function(half) f(half)\nr2 <- function(x) f(x$half, half = 1)\nr3 <- function() {\n  half <- 2\n  f(half)\n}\nr5 <- function(x) {\n  for (half in x) f(half)\n}\n"),
    ("n.clj", "(defn half [a] a)\n(defn r1 [half] (f half))\n(defn r2 [x] (f (:half x)))\n(defn r3 []\n  (let [half 2]\n    (f half)))\n(defn r4 [x] (map (fn [half] (f half)) x))\n"),
    ("n.scm", "(define (half a) a)\n(define (r1 half) (f half))\n(define (r3)\n  (let ((half 2))\n    (f half)))\n(define (r4 x) (map (lambda (half) (f half)) x))\n"),
    ("n.erl", "-module(n).\nhalf(A) -> A.\nr1(Half) -> f(Half).\nr2() -> f(half).\nr3() -> #{half => 1}.\n"),
    ("N.elm", "module N exposing (..)\nhalf a = a\nr1 half = f half\nr2 x = f x.half\nr3 =\n    let\n        half = 2\n    in\n    f half\nr4 x = List.map (\\half -> f half) x\n"),
    ("n.gleam", "pub fn half(a) { a }\npub fn r1(half) { f(half) }\npub fn r2(x) { f(x.half, half: 1) }\npub fn r3() {\n  let half = 2\n  f(half)\n}\npub fn r4(x) { list.map(x, fn(half) { f(half) }) }\n"),
    ("n.fs", "module N\nlet half a = a\nlet r1 half = f half\nlet r2 x = f x.half\nlet r3 () =\n  let half = 2\n  f half\nlet r4 x = List.map (fun half -> f half) x\n"),
    ("n.groovy", "def half(a) { return a }\ndef r1(half) { f(half) }\ndef r2(x) { f(x.half, half: 1) }\ndef r3() {\n  def half = 2\n  f(half)\n}\ndef r4(x) { x.each { half -> f(half) } }\n"),
    ("n.gd", "func half(a):\n\treturn a\nfunc r1(half):\n\tf(half)\nfunc r2(x):\n\tf(x.half)\nfunc r3():\n\tvar half = 2\n\tf(half)\nfunc r5(x):\n\tfor half in x:\n\t\tf(half)\n"),
    ("n.d", "int half(int a) { return a; }\nvoid r1(int half) { f(half); }\nvoid r2(X x) { f(x.half); }\nvoid r3() {\n  int half = 2;\n  f(half);\n}\nvoid r5(X x) {\n  foreach (half; x) f(half);\n}\n"),
    ("n.m", "int half(int a) { return a; }\nvoid r1(int half) { f(half); }\nvoid r2(X *x) { f(x->half, x.half); [x half]; }\nvoid r3() {\n int half = 2;\n f(half);\n}\n"),
    ("n.cr", "def half(a) a end\ndef r1(half) f(half) end\ndef r2(x) f(x.half, half: 1) end\ndef r3\n  half = 2\n  f(half)\nend\ndef r4(x) x.each { |half| f(half) } end\n"),
    ("n.nix", "let\n  half = a: a;\n  r1 = half: f half;\n  r2 = x: f x.half;\n  r3 = { half }: f half;\nin r1\n"),
    ("p.js", "function half(a) { return a }\nfunction r1(half) {\n  half(1)\n}\nfunction r2(x) {\n  const half = x\n  half(1)\n}\n"),
    ("p.py", "def half(a): return a\ndef r1(half):\n    half(1)\ndef r2(x):\n    half = x\n    half(1)\n"),
    ("p.go", "package a\nfunc half(a int) int { return a }\nfunc r1(half F) {\n half(1)\n}\n"),
    ("p.rs", "fn half(a: i32) -> i32 { a }\nfn r1(half: F) {\n half(1);\n}\nfn r2() {\n let half = |a| a;\n half(1);\n}\n"),
    ("p.c", "int half(int a) { return a; }\nvoid r1(F half) {\n half(1);\n}\n"),
    ("p.kt", "fun half(a: Int) = a\nfun r1(half: F) {\n half(1)\n}\n"),
    ("p.cs", "class P {\n static int half(int a) { return a; }\n void r1(F half) {\n  half(1);\n }\n}\n"),
    ("p.swift", "func half(_ a: Int) -> Int { return a }\nfunc r1(half: F) {\n half(1)\n}\n"),
    ("p.scala", "object P {\n def half(a: Int) = a\n def r1(half: F) = {\n  half(1)\n }\n}\n"),
    ("p.lua", "function half(a) return a end\nfunction r1(half)\n half(1)\nend\n"),
    ("p.dart", "int half(int a) { return a; }\nvoid r1(F half) {\n half(1);\n}\n"),
    ("p.jl", "half(a) = a\nfunction r1(half)\n  half(1)\nend\n"),
];

/// `r1` calls `half`.
const CALLED: &[(&str, &str)] = &[
    ("q.rs", "fn half(a: i32) -> i32 { a }\nfn r1() {\n let half = half(1);\n}\n"),
    ("q.go", "package a\nfunc half(a int) int { return a }\nfunc r1() {\n half := half(1)\n f(half)\n}\n"),
    ("q.js", "function r1() {\n  function half(a) { return a }\n  return half(1)\n}\n"),
    ("q.py", "def r1():\n    def half(a): return a\n    return half(1)\n"),
    ("Q.java", "class Q {\n int half(int a) { return a; }\n void r1() {\n  int half = 2;\n  half(half);\n }\n}\n"),
    ("q.jl", "half(a) = a\nfunction r1()\n  half(1)\nend\nr2(x) = half(x)\n"),
    ("q.ex", "defmodule Q do\n  def half(a), do: a\n  def r1(x), do: half(x)\n  def r2(x) do\n    x |> half()\n  end\nend\n"),
    ("q.clj", "(defn half [a] a)\n(defn r1 [x] (half x))\n"),
    ("q.scm", "(define (half a) a)\n(define (r1 x) (half x))\n"),
];

struct Project {
    dir: tempfile::TempDir,
}

impl Project {
    fn new<'a>(files: impl Iterator<Item = (&'a str, &'a str)>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("p");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        for (file, source) in files {
            // Each in its own folder: a name in one file is not that in another.
            let folder = root.join(file.replace('.', "_"));
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join(file), source).unwrap();
        }
        Self { dir }
    }

    /// The answers of `who-calls` as (line, caller) within the same file.
    fn callers(&self, file: &str, name: &str) -> Vec<(u32, String)> {
        let path = format!("{}/{file}", file.replace('.', "_"));
        let output = Command::new(env!("CARGO_BIN_EXE_greppy"))
            .args(["who-calls", &format!("{path}::{name}")])
            .current_dir(self.root())
            .env("GREPPY_STORE_DIR", self.dir.path().join("s"))
            .env("GREPPY_TEST_SKIP_INFERENCE", "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(output.status.success(), "{path}::{name}: {text}");
        text.lines()
            .filter_map(|row| {
                let (line, caller) = row
                    .strip_prefix(&path)?
                    .strip_prefix(':')?
                    .split_once(' ')?;
                Some((line.parse().ok()?, caller.trim().to_string()))
            })
            .collect()
    }

    fn root(&self) -> std::path::PathBuf {
        Path::new(self.dir.path()).join("p")
    }
}

#[test]
fn passing_a_function_on_is_a_use_of_it() {
    let project = Project::new(PASSED_ON.iter().map(|(file, source, _)| (*file, *source)));
    let mut missing = Vec::new();
    for (file, _, lines) in PASSED_ON {
        for (name, line) in ["half_a", "half_b", "half_c"].iter().zip(lines) {
            let callers = project.callers(file, name);
            if callers.iter().all(|(at, _)| at != line) || callers.len() != 1 {
                missing.push(format!("{file}:{line} {name}: {callers:?}"));
            }
        }
    }
    assert!(missing.is_empty(), "{missing:#?}");
}

#[test]
fn a_variable_of_the_same_name_is_no_use() {
    let project = Project::new(ANOTHER.iter().copied());
    let wrong: Vec<_> = ANOTHER
        .iter()
        .map(|(file, _)| (file, project.callers(file, "half")))
        .filter(|(_, callers)| !callers.is_empty())
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_call_beside_a_variable_of_the_name_remains() {
    let project = Project::new(CALLED.iter().copied());
    for (file, _) in CALLED {
        let callers = project.callers(file, "half");
        assert!(
            callers.iter().any(|(_, caller)| caller.ends_with("r1")),
            "{file}: {callers:?}"
        );
    }
}
