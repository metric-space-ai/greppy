//! Every language greppy reads names its definitions and who uses them. One
//! file each: `half` is defined, `run` uses it.

use std::path::Path;
use std::process::Command;

/// File, source, and the name `who-calls half` has to give.
const FILES: &[(&str, &str)] = &[
    ("a.dart", "int half(int a) { return a; }\nint run() { return half(1); }\n"),
    ("a.m", "int half(int a) { return a; }\n@implementation Box\n- (int)run { return half(2); }\n@end\n"),
    ("a.mm", "int half(int a) { return a; }\nint run() { return half(2); }\n"),
    ("a.ex", "defmodule A do\n  def half(a), do: a\n  def run do\n    half(1)\n  end\nend\n"),
    ("a.erl", "-module(a).\nhalf(A) -> A.\nrun() -> half(1).\n"),
    ("a.hs", "module A where\nhalf :: Int -> Int\nhalf a = a\nrun :: Int\nrun = half 1\n"),
    ("a.ml", "let half a = a\nlet run () = half 1\n"),
    ("a.fs", "module A\nlet half a = a\nlet run () = half 1\n"),
    ("a.clj", "(defn half [a] a)\n(defn run [] (half 1))\n"),
    ("a.groovy", "def half(a) { return a }\ndef run() { return half(1) }\n"),
    ("a.jl", "function half(a)\n  a\nend\nfunction run()\n  half(1)\nend\n"),
    ("a.f90", "module m\ncontains\ninteger function half(a)\n  integer :: a\n  half = a\nend function\nsubroutine run()\n  integer :: b\n  b = half(1)\nend subroutine\nend module\n"),
    ("a.ps1", "function half { param($a) $a }\nfunction run { half 1 }\n"),
    ("a.sol", "contract A {\n  function half(uint a) public returns (uint) { return a; }\n  function run() public returns (uint) { return half(1); }\n}\n"),
    ("a.vue", "<template><p>{{ run() }}</p></template>\n<script>\nfunction half(a) { return a }\nfunction run() { return half(1) }\n</script>\n"),
    ("a.svelte", "<script lang=\"ts\">\nfunction half(a: number) { return a }\nfunction run() { return half(1) }\n</script>\n<p>{run()}</p>\n"),
    ("a.gd", "func half(a):\n\treturn a\nfunc run():\n\treturn half(1)\n"),
    ("CMakeLists.txt", "function(half a)\nendfunction()\nfunction(run)\n  half(1)\nendfunction()\n"),
    ("a.tcl", "proc half {a} { return $a }\nproc run {} { half 1 }\n"),
    ("A.elm", "module A exposing (..)\nhalf : Int -> Int\nhalf a = a\nrun : Int\nrun = half 1\n"),
    ("a.gleam", "pub fn half(a) { a }\npub fn run() { half(1) }\n"),
    ("a.cr", "def half(a)\n  a\nend\ndef run\n  half(1)\nend\n"),
    ("a.d", "int half(int a) { return a; }\nint run() { return half(1); }\n"),
    ("a.pas", "program a;\nfunction half(a: integer): integer;\nbegin half := a; end;\nprocedure run;\nbegin half(1); end;\nbegin run; end.\n"),
    ("a.sv", "module half(input a);\nendmodule\nmodule run();\n  half h(1);\nendmodule\n"),
    ("a.scm", "(define (half a) a)\n(define (run) (half 1))\n"),
    ("a.rkt", "#lang racket\n(define (half a) a)\n(define (run) (half 1))\n"),
    ("a.lisp", "(defun half (a) a)\n(defun run () (half 1))\n"),
    ("A.purs", "module A where\nhalf :: Int -> Int\nhalf a = a\nrun :: Int\nrun = half 1\n"),
    ("a.matlab", "function r = half(a)\n  r = a;\nend\nfunction r = run()\n  r = half(1);\nend\n"),
    ("a.nix", "let half = a: a; run = half 1; in run\n"),
    ("a.glsl", "float half(float a) { return a; }\nvoid run() { half(1.0); }\n"),
    ("a.cu", "int half(int a) { return a; }\nint run() { return half(1); }\n"),
    ("Makefile", "half:\n\techo\nrun: half\n\techo\n"),
    ("a.sql", "CREATE TABLE half (a int);\nCREATE VIEW run AS SELECT a FROM half;\n"),
    ("a.tf", "variable \"half\" {}\noutput \"run\" { value = var.half }\n"),
    ("a.zig", "fn half(a: i32) i32 { return a; }\nfn run() i32 { return half(1); }\n"),
    ("a.swift", "func half(_ a: Int) -> Int { return a }\nfunc run() -> Int { return half(1) }\n"),
    ("a.r", "half <- function(a) a\nrun <- function() half(1)\n"),
    ("a.lua", "function half(a) return a end\nfunction run() return half(1) end\n"),
    ("a.zsh", "half() { echo; }\nrun() { half 1; }\n"),
    ("a.cppm", "export module a;\nimport fmt;\nexport int half(int a) { return a; }\nint run() { return half(1); }\n"),
    ("a.pyi", "def half(a): ...\ndef run(): half(1)\n"),
    ("a.mts", "export function half(a: number) { return a }\nexport function run() { return half(1) }\n"),
    ("Rakefile", "def half(a)\n  a\nend\ndef run\n  half(1)\nend\n"),
    ("tool", "#!/usr/bin/env python3\ndef half(a):\n    return a\ndef run():\n    return half(1)\n"),
];

fn greppy(root: &Path, store: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_greppy"))
        .args(args)
        .current_dir(root)
        .env("GREPPY_STORE_DIR", store)
        .env("GREPPY_TEST_SKIP_INFERENCE", "1")
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn every_language_names_its_definitions_and_their_users() {
    let dir = tempfile::tempdir().unwrap();
    let (root, store) = (dir.path().join("repo"), dir.path().join("store"));
    std::fs::create_dir_all(&store).unwrap();
    // The names differ from file to file, so that no answer comes from another.
    let name = |word: &str, at: usize| {
        format!("{word}{}", (b'a' + (at / 26) as u8) as char)
            + &((b'a' + (at % 26) as u8) as char).to_string()
    };
    for (at, (file, source)) in FILES.iter().enumerate() {
        let folder = root.join(format!("d{at}"));
        std::fs::create_dir_all(&folder).unwrap();
        let source = source
            .replace("half", &name("half", at))
            .replace("run", &name("run", at));
        std::fs::write(folder.join(file), source).unwrap();
    }
    let init = Command::new("git").args(["init", "-q"]).arg(&root).status();
    assert!(init.unwrap().success());
    let mut wrong = Vec::new();
    for (at, (file, _)) in FILES.iter().enumerate() {
        let (half, run) = (name("half", at), name("run", at));
        let place = format!("d{at}/{file}:");
        let found = greppy(&root, &store, &["search-symbol", &half]);
        if !found.contains(&place) {
            wrong.push(format!("{file}: no definition\n{found}"));
        }
        let callers = greppy(&root, &store, &["who-calls", &half]);
        let named = callers
            .lines()
            .any(|line| line.starts_with(&place) && line.contains(&run));
        if !named {
            wrong.push(format!("{file}: no caller\n{callers}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
