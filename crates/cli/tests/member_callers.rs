//! `who-calls` on a method names the calls on objects of that type, in every
//! language with classes: through parameters, variables, fields, results of
//! functions in other files, loops, lambdas, base classes and imports under
//! another name. A call on an object of another type with a method of the same
//! name is not listed, and one that the source leaves open is listed as
//! possible.

use std::path::Path;
use std::process::Command;

struct Question {
    method: &'static str,
    callers: &'static str,
    possible: &'static str,
    not: &'static str,
}

fn who_calls(root: &Path, store: &Path, method: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_greppy"))
        .args(["who-calls", method])
        .current_dir(root)
        .env("GREPPY_STORE_DIR", store)
        .env("GREPPY_TEST_SKIP_INFERENCE", "1")
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn check(files: &[(&str, &str)], questions: &[Question]) {
    let dir = tempfile::tempdir().unwrap();
    let (root, store) = (dir.path().join("repo"), dir.path().join("store"));
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    std::fs::create_dir_all(&store).unwrap();
    let init = Command::new("git").args(["init", "-q"]).arg(&root).status();
    assert!(init.unwrap().success());
    let mut wrong = Vec::new();
    for question in questions {
        let answer = who_calls(&root, &store, question.method);
        let names = |line: &str, caller: &str| {
            line.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|word| word == caller)
        };
        let listed = |caller: &str, possible: bool| {
            answer
                .lines()
                .filter(|line| line.starts_with("possible") == possible)
                .any(|line| names(line, caller))
        };
        for caller in question.callers.split(' ').filter(|c| !c.is_empty()) {
            if !listed(caller, false) {
                wrong.push(format!("{}: {caller} is missing", question.method));
            }
        }
        for caller in question.possible.split(' ').filter(|c| !c.is_empty()) {
            if !listed(caller, true) {
                wrong.push(format!("{}: {caller} is not possible", question.method));
            }
        }
        for caller in question.not.split(' ').filter(|c| !c.is_empty()) {
            if listed(caller, false) || listed(caller, true) {
                wrong.push(format!("{}: {caller} does not call it", question.method));
            }
        }
        if !wrong.is_empty() {
            wrong.push(answer);
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn python() {
    check(
        &[
            (
                "store/base.py",
                r#"class Base:
    def save(self):
        return self.check()
    def check(self):
        return 0
"#,
            ),
            (
                "store/disk.py",
                r#"from store.base import Base
class Disk(Base):
    def check(self):
        return 1
def open_disk() -> Disk:
    return Disk()
"#,
            ),
            (
                "store/net.py",
                r#"class Net:
    def save(self):
        return 3
def run():
    return 1
"#,
            ),
            (
                "tools.py",
                r#"def run():
    return 2
"#,
            ),
            (
                "app.py",
                r#"from store.disk import Disk, open_disk
from store import net
import tools
import tools as t
from store.net import Net as N
def inherited(d: Disk):
    d.save()
def returned():
    d = open_disk()
    d.save()
def chained():
    open_disk().save()
def aliased():
    N().save()
def unknown(x):
    x.save()
def mod_net():
    net.run()
def mod_tools():
    tools.run()
def mod_alias():
    t.run()
def text(s: str):
    s.save()
"#,
            ),
        ],
        &[
            Question {
                method: "store/base.py::Base::save",
                callers: "inherited returned chained",
                possible: "unknown",
                not: "aliased text",
            },
            Question {
                method: "store/net.py::Net::save",
                callers: "aliased",
                possible: "unknown",
                not: "inherited returned chained text",
            },
            Question {
                method: "store/disk.py::Disk::check",
                callers: "",
                possible: "save",
                not: "",
            },
            Question {
                method: "store/net.py::run",
                callers: "mod_net",
                possible: "",
                not: "mod_tools mod_alias",
            },
            Question {
                method: "tools.py::run",
                callers: "mod_tools mod_alias",
                possible: "",
                not: "mod_net",
            },
        ],
    );
}

#[test]
fn typescript() {
    check(
        &[
            (
                "base.ts",
                r#"export interface Store { save(): void }
export class Base { save() { this.check(); } check() {} }
"#,
            ),
            (
                "disk.ts",
                r#"import { Base, Store } from "./base";
export class Disk extends Base implements Store { check() {} }
export class Net implements Store { save() {} }
export function openDisk(): Disk { return new Disk(); }
export const tools = { run() { return 1; } };
"#,
            ),
            (
                "util.ts",
                r#"export function run() { return 2; }
"#,
            ),
            (
                "app.ts",
                r#"import { Disk, Net, openDisk } from "./disk";
import { Store } from "./base";
import * as util from "./util";
export function inherited(d: Disk) { d.save(); }
export function returned() { const d = openDisk(); d.save(); }
export function iface(s: Store) { s.save(); }
export function unknown(x: any) { x.save(); }
export async function waited(p: Promise<Net>) { (await p).save(); }
export function each(list: Net[]) { for (const n of list) { n.save(); } }
export function arrow(list: Net[]) { list.forEach((n) => n.save()); }
export function modfun() { util.run(); }
"#,
            ),
        ],
        &[
            Question {
                method: "base.ts::Base::save",
                callers: "inherited returned",
                possible: "unknown",
                not: "iface waited each",
            },
            Question {
                method: "disk.ts::Net::save",
                callers: "waited each arrow",
                possible: "iface unknown",
                not: "inherited returned",
            },
            Question {
                method: "util.ts::run",
                callers: "modfun",
                possible: "",
                not: "",
            },
        ],
    );
}

#[test]
fn javascript() {
    check(
        &[
            (
                "a.js",
                r#"class Cart { add(x) { this.total(); } total() {} }
class Log { add(x) {} }
module.exports = { Cart, Log };
"#,
            ),
            (
                "b.js",
                r#"const { Cart, Log } = require("./a");
function made() { const c = new Cart(); c.add(1); }
function logs() { new Log().add(2); }
function setAdd() { const s = new Set(); s.add(3); }
function unknown(x) { x.add(1); }
module.exports = { made };
"#,
            ),
        ],
        &[
            Question {
                method: "a.js::Cart::add",
                callers: "made",
                possible: "unknown",
                not: "logs setAdd",
            },
            Question {
                method: "a.js::Log::add",
                callers: "logs",
                possible: "unknown",
                not: "made setAdd",
            },
        ],
    );
}

#[test]
fn go() {
    check(
        &[
            (
                "go.mod",
                r#"module m
"#,
            ),
            (
                "store/store.go",
                r#"package store
type Saver interface { Save() }
type Base struct{}
func (b *Base) Save() {}
type Disk struct{ Base }
type Net struct{}
func (n Net) Save() {}
func NewDisk() (*Disk, error) { return nil, nil }
func Run() {}
"#,
            ),
            (
                "jobs/jobs.go",
                r#"package jobs
func Run() {}
"#,
            ),
            (
                "main.go",
                r#"package main
import ("m/store"; "m/jobs")
type App struct { disk *store.Disk; nets []store.Net }
func returned() { d, err := store.NewDisk(); _ = err; d.Save() }
func (a *App) field() { a.disk.Save() }
func (a *App) each() { for _, n := range a.nets { n.Save() } }
func iface(s store.Saver) { s.Save() }
func modStore() { store.Run() }
func modJobs() { jobs.Run() }
"#,
            ),
        ],
        &[
            Question {
                method: "store/store.go::Base::Save",
                callers: "returned field",
                possible: "",
                not: "each",
            },
            Question {
                method: "store/store.go::Net::Save",
                callers: "each",
                possible: "",
                not: "returned field",
            },
            Question {
                method: "store/store.go::Run",
                callers: "modStore",
                possible: "",
                not: "modJobs",
            },
            Question {
                method: "jobs/jobs.go::Run",
                callers: "modJobs",
                possible: "",
                not: "modStore",
            },
        ],
    );
}

#[test]
fn java() {
    check(
        &[
            (
                "p/Store.java",
                r#"package p;
public interface Store { void save(); }
"#,
            ),
            (
                "p/Base.java",
                r#"package p;
public abstract class Base implements Store { public void save() { check(); } abstract void check(); }
"#,
            ),
            (
                "p/Disk.java",
                r#"package p;
public class Disk extends Base { void check() {} static Disk open() { return new Disk(); } Net net() { return null; } }
"#,
            ),
            (
                "p/Net.java",
                r#"package p;
public class Net implements Store { public void save() {} }
"#,
            ),
            (
                "p/App.java",
                r#"package p;
import java.util.*;
class App {
 List<Net> nets;
 void inherited(Disk d) { d.save(); }
 void returned() { Disk.open().save(); }
 void chained(Disk d) { d.net().save(); }
 void iface(Store s) { s.save(); }
 void each() { for (Net n : nets) { n.save(); } }
 void varred() { var n = new Net(); n.save(); }
 void lambda() { nets.forEach(n -> n.save()); }
 void ref(Net n) { Runnable r = n::save; }
}
"#,
            ),
        ],
        &[
            Question {
                method: "p/Base.java::Base::save",
                callers: "inherited returned",
                possible: "iface",
                not: "chained each varred lambda ref",
            },
            Question {
                method: "p/Net.java::Net::save",
                callers: "chained each varred lambda ref",
                possible: "iface",
                not: "inherited returned",
            },
            Question {
                method: "p/Store.java::Store::save",
                callers: "iface",
                possible: "",
                not: "each",
            },
            Question {
                method: "p/Disk.java::Disk::check",
                callers: "",
                possible: "save",
                not: "",
            },
        ],
    );
}

#[test]
fn csharp() {
    check(
        &[
            (
                "Store.cs",
                r#"namespace P { public interface IStore { void Save(); } public class Base : IStore { public virtual void Save() { Check(); } protected virtual void Check() {} } public class Disk : Base { protected override void Check() {} public Net Peer { get; set; } public static Disk Open() => new Disk(); } public class Net : IStore { public void Save() {} } public static class Ext { public static void Half(this Net n) {} } }
"#,
            ),
            (
                "App.cs",
                r#"using P; using System.Collections.Generic;
class App {
 private readonly List<Net> _nets;
 void inherited(Disk d) { d.Save(); }
 void returned() { Disk.Open().Save(); }
 void prop(Disk d) { d.Peer.Save(); }
 void nullable(Net? n) { n?.Save(); }
 void iface(IStore s) { s.Save(); }
 void each() { foreach (var n in _nets) { n.Save(); } }
 void ext(Net n) { n.Half(); }
}
"#,
            ),
        ],
        &[
            Question {
                method: "Store.cs::Base::Save",
                callers: "inherited returned",
                possible: "iface",
                not: "prop nullable each",
            },
            Question {
                method: "Store.cs::Net::Save",
                callers: "prop nullable each",
                possible: "iface",
                not: "inherited returned",
            },
            Question {
                method: "Store.cs::Ext::Half",
                callers: "ext",
                possible: "",
                not: "",
            },
        ],
    );
}

#[test]
fn kotlin() {
    check(
        &[
            (
                "Store.kt",
                r#"interface Store { fun save() }
open class Base : Store { override fun save() { check() }
 open fun check() {} }
class Disk : Base() { override fun check() {}
 val peer: Net = Net()
 companion object { fun open(): Disk = Disk() } }
class Net : Store { override fun save() {} }
fun Net.half() {}
object Tool { fun run() {} }
"#,
            ),
            (
                "App.kt",
                r#"class App(private val nets: List<Net>) {
 fun inherited(d: Disk) { d.save() }
 fun returned() { Disk.open().save() }
 fun prop(d: Disk) { d.peer.save() }
 fun nullable(n: Net?) { n?.save() }
 fun iface(s: Store) { s.save() }
 fun each() { for (n in nets) { n.save() } }
 fun lambda() { nets.forEach { it.save() } }
 fun ext(n: Net) { n.half() }
 fun tool() { Tool.run() }
}
"#,
            ),
        ],
        &[
            Question {
                method: "Store.kt::Base::save",
                callers: "inherited returned",
                possible: "iface",
                not: "prop nullable each lambda",
            },
            Question {
                method: "Store.kt::Net::save",
                callers: "prop nullable each lambda",
                possible: "iface",
                not: "inherited returned",
            },
            Question {
                method: "Store.kt::half",
                callers: "ext",
                possible: "",
                not: "",
            },
            Question {
                method: "Store.kt::Tool::run",
                callers: "tool",
                possible: "",
                not: "",
            },
        ],
    );
}

#[test]
fn swift() {
    check(
        &[
            (
                "Store.swift",
                r#"protocol Store { func save() }
class Base: Store { func save() { check() }
 func check() {} }
class Disk: Base { override func check() {}
 var peer: Net = Net()
 static func open() -> Disk { return Disk() } }
struct Net: Store { func save() {} }
extension Net { func half() {} }
"#,
            ),
            (
                "App.swift",
                r#"class App { var nets: [Net] = []
 func inherited(d: Disk) { d.save() }
 func returned() { Disk.open().save() }
 func prop(d: Disk) { d.peer.save() }
 func nullable(n: Net?) { n?.save() }
 func iface(s: Store) { s.save() }
 func each() { for n in nets { n.save() } }
 func ext(n: Net) { n.half() }
}
"#,
            ),
        ],
        &[
            Question {
                method: "Store.swift::Base::save",
                callers: "inherited returned",
                possible: "iface",
                not: "prop nullable each",
            },
            Question {
                method: "Store.swift::Net::save",
                callers: "prop nullable each",
                possible: "iface",
                not: "inherited returned",
            },
            Question {
                method: "Store.swift::Net::half",
                callers: "ext",
                possible: "",
                not: "",
            },
        ],
    );
}

#[test]
fn php() {
    check(
        &[
            (
                "Store.php",
                r#"<?php
namespace P;
interface Store { public function save(); }
abstract class Base implements Store { public function save() { $this->check(); } abstract function check(); }
class Disk extends Base { function check() {} public Net $peer; static function open(): Disk { return new Disk(); } }
class Net implements Store { public function save() {} }
"#,
            ),
            (
                "App.php",
                r#"<?php
namespace P;
class App {
 function inherited(Disk $d) { $d->save(); }
 function returned() { Disk::open()->save(); }
 function prop(Disk $d) { $d->peer->save(); }
 function nullable(?Net $n) { $n?->save(); }
 function iface(Store $s) { $s->save(); }
 function unknown($x) { $x->save(); }
}
"#,
            ),
        ],
        &[
            Question {
                method: "Store.php::Base::save",
                callers: "inherited returned",
                possible: "iface unknown",
                not: "prop nullable",
            },
            Question {
                method: "Store.php::Net::save",
                callers: "prop nullable",
                possible: "iface unknown",
                not: "inherited returned",
            },
        ],
    );
}

#[test]
fn ruby() {
    check(
        &[
            (
                "store.rb",
                r#"class Base
  def save
    check
  end
  def check
  end
end
class Disk < Base
  def check
  end
end
class Net
  def initialize
  end
  def save
  end
end
module Tool
  def self.run
  end
end
"#,
            ),
            (
                "app.rb",
                r#"class App
  def inherited
    d = Disk.new
    d.save()
  end
  def direct
    Net.new.save()
  end
  def unknown(x)
    x.save()
  end
  def tool
    Tool.run()
  end
end
"#,
            ),
        ],
        &[
            Question {
                method: "store.rb::Base::save",
                callers: "inherited",
                possible: "unknown",
                not: "direct",
            },
            Question {
                method: "store.rb::Net::save",
                callers: "direct",
                possible: "unknown",
                not: "inherited",
            },
        ],
    );
}

#[test]
fn scala() {
    check(
        &[
            (
                "Store.scala",
                r#"trait Store { def save(): Unit }
class Base extends Store { def save(): Unit = check()
 def check(): Unit = {} }
class Disk extends Base { override def check(): Unit = {}
 val peer: Net = new Net }
class Net extends Store { def save(): Unit = {} }
object Disks { def open(): Disk = new Disk }
"#,
            ),
            (
                "App.scala",
                r#"class App(nets: List[Net]) {
 def inherited(d: Disk): Unit = d.save()
 def returned(): Unit = Disks.open().save()
 def prop(d: Disk): Unit = d.peer.save()
 def iface(s: Store): Unit = s.save()
 def each(): Unit = for (n <- nets) n.save()
}
"#,
            ),
        ],
        &[
            Question {
                method: "Store.scala::Base::save",
                callers: "inherited returned",
                possible: "iface",
                not: "prop each",
            },
            Question {
                method: "Store.scala::Net::save",
                callers: "prop each",
                possible: "iface",
                not: "inherited returned",
            },
        ],
    );
}

#[test]
fn dart() {
    check(
        &[
            (
                "store.dart",
                r#"abstract class Store { void save(); }
class Base implements Store { void save() { check(); }
 void check() {} }
class Disk extends Base { void check() {}
 Net peer = Net();
 static Disk open() { return Disk(); } }
class Net implements Store { void save() {} }
extension Half on Net { void half() {} }
"#,
            ),
            (
                "app.dart",
                r#"import 'store.dart';
class App { List<Net> nets = [];
 void inherited(Disk d) { d.save(); }
 void returned() { Disk.open().save(); }
 void prop(Disk d) { d.peer.save(); }
 void nullable(Net? n) { n?.save(); }
 void iface(Store s) { s.save(); }
 void each() { for (final n in nets) { n.save(); } }
 void ext(Net n) { n.half(); }
}
"#,
            ),
        ],
        &[
            Question {
                method: "store.dart::Base::save",
                callers: "inherited returned",
                possible: "iface",
                not: "prop nullable each",
            },
            Question {
                method: "store.dart::Net::save",
                callers: "prop nullable each",
                possible: "iface",
                not: "inherited returned",
            },
        ],
    );
}

#[test]
fn cpp() {
    check(
        &[
            (
                "store.hpp",
                r#"#include <memory>
#include <vector>
class Store { public: virtual void save() = 0; };
class Base : public Store { public: void save() override; virtual void check(); };
class Net : public Store { public: void save() override; };
class Disk : public Base { public: void check() override; Net peer; static Disk open(); };
"#,
            ),
            (
                "store.cpp",
                r#"#include "store.hpp"
void Base::save() { check(); }
void Base::check() {}
void Net::save() {}
void Disk::check() {}
Disk Disk::open() { return Disk(); }
"#,
            ),
            (
                "app.cpp",
                r#"#include "store.hpp"
struct App { std::vector<Net> nets; std::unique_ptr<Net> owned; void smart() { owned->save(); } void each() { for (auto& n : nets) { n.save(); } } };
void inherited(Disk& d) { d.save(); }
void returned() { Disk::open().save(); }
void prop(Disk* d) { d->peer.save(); }
void iface(Store& s) { s.save(); }
void made() { auto n = std::make_unique<Net>(); n->save(); }
"#,
            ),
        ],
        &[
            Question {
                method: "store.cpp::Base::save",
                callers: "inherited returned",
                possible: "iface",
                not: "prop smart made each",
            },
            Question {
                method: "store.cpp::Net::save",
                callers: "prop smart made each",
                possible: "iface",
                not: "inherited returned",
            },
        ],
    );
}

#[test]
fn nested_types_and_bases_of_the_same_name() {
    check(
        &[
            (
                "src/Request.kt",
                "class Request {\n    class Builder {\n        fun url(u: String): Builder { return this }\n        fun build(): Request { return Request() }\n    }\n}\n",
            ),
            (
                "src/Response.kt",
                "class Response {\n    class Builder {\n        fun url(u: String): Builder { return this }\n    }\n}\n",
            ),
            (
                "src/Use.kt",
                "class Use {\n    fun ask() { Request.Builder().url(\"a\") }\n    fun chain() { Request.Builder().url(\"a\").build() }\n    fun answer(b: Response.Builder) { b.url(\"a\") }\n}\n",
            ),
            (
                "db/sql/compiler.py",
                "class Compiler:\n    def quote(self):\n        pass\n\n    def as_sql(self):\n        pass\n",
            ),
            (
                "db/mysql/compiler.py",
                "from db.sql import compiler\n\n\nclass Compiler(compiler.Compiler):\n    def as_sql(self):\n        self.quote()\n        return super().as_sql()\n",
            ),
        ],
        &[
            Question {
                method: "src/Request.kt::Builder::url",
                callers: "ask chain",
                possible: "",
                not: "answer",
            },
            Question {
                method: "src/Response.kt::Builder::url",
                callers: "answer",
                possible: "",
                not: "ask chain",
            },
            Question {
                method: "src/Request.kt::Builder::build",
                callers: "chain",
                possible: "",
                not: "",
            },
            Question {
                method: "db/sql/compiler.py::Compiler::quote",
                callers: "as_sql",
                possible: "",
                not: "",
            },
            Question {
                method: "db/sql/compiler.py::Compiler::as_sql",
                callers: "as_sql",
                possible: "",
                not: "",
            },
        ],
    );
}

#[test]
fn abstract_classes_modules_and_common_names() {
    check(
        &[
            (
                "src/base.ts",
                "export abstract class Node {\n  abstract draw(): void;\n  check() { return this.draw(); }\n}\nexport class Leaf extends Node {\n  static make() { return new Leaf(); }\n  draw() { this.check(); }\n}\nexport class Tree extends Node {\n  static make() { return new Tree(); }\n  draw() {}\n}\n",
            ),
            (
                "src/use.ts",
                "import * as shapes from './base';\nexport function grow() { return shapes.Tree.make(); }\nexport function tag(x: any) { x.label(); }\nexport function mark(x: any) { x.markAsRead(); }\n",
            ),
            (
                "src/item.ts",
                "export class Item {\n  label() {}\n  markAsRead() {}\n}\n",
            ),
        ],
        &[
            Question {
                method: "src/base.ts::Node::check",
                callers: "draw",
                possible: "",
                not: "",
            },
            Question {
                method: "src/base.ts::Node::draw",
                callers: "check",
                possible: "",
                not: "",
            },
            Question {
                method: "src/base.ts::Tree::make",
                callers: "grow",
                possible: "",
                not: "",
            },
            Question {
                method: "src/base.ts::Leaf::make",
                callers: "",
                possible: "",
                not: "grow",
            },
            Question {
                method: "src/item.ts::Item::label",
                callers: "",
                possible: "tag",
                not: "",
            },
            Question {
                method: "src/item.ts::Item::markAsRead",
                callers: "mark",
                possible: "",
                not: "",
            },
        ],
    );
}

#[test]
fn renaming_a_method_leaves_the_same_name_of_other_types() {
    let dir = tempfile::tempdir().unwrap();
    let (root, store) = (dir.path().join("repo"), dir.path().join("store"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&store).unwrap();
    let init = Command::new("git").args(["init", "-q"]).arg(&root).status();
    assert!(init.unwrap().success());
    let shape = "export class Shape {\n  area() { return 1; }\n  twice() { return this.area() * 2; }\n}\nexport class Round extends Shape {\n  area() { return 3; }\n}\nexport class Net {\n  area() { return 2; }\n}\n";
    let user = "import { Shape, Round, Net } from './shape';\nexport function a(s: Shape) {\n  return s\n    .area();\n}\nexport function b(n: Net) { return n.area(); }\nexport function c(x: any) { return x.area(); }\nexport function d(r: Round) { return r.area(); }\n";
    std::fs::write(root.join("shape.ts"), shape).unwrap();
    std::fs::write(root.join("use.ts"), user).unwrap();
    let rename = |symbol: &str| {
        Command::new(env!("CARGO_BIN_EXE_greppy"))
            .args(["rename", symbol, "surface"])
            .current_dir(&root)
            .env("GREPPY_STORE_DIR", &store)
            .env("GREPPY_TEST_SKIP_INFERENCE", "1")
            .output()
            .unwrap()
    };
    let output = rename("shape.ts::Shape::area");
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(
        said.contains("receiver type not proven: use.ts:7\n"),
        "{said}"
    );
    let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap();
    assert_eq!(
        read("shape.ts"),
        shape.replacen("area", "surface", 3),
        "the subclass overrides it, the net does not"
    );
    let expected = user
        .replace("    .area()", "    .surface()")
        .replace("r.area()", "r.surface()");
    assert_eq!(read("use.ts"), expected);
    // Two types on one line.
    let both = "import { Shape, Net } from './shape';\nexport function e(s: Shape, n: Net) { return s.surface() + n.surface(); }\n";
    std::fs::write(root.join("both.ts"), both).unwrap();
    std::fs::write(root.join("shape.ts"), shape.replace("area", "surface")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_greppy"))
        .args(["rename", "shape.ts::Net::surface", "size"])
        .current_dir(&root)
        .env("GREPPY_STORE_DIR", &store)
        .env("GREPPY_TEST_SKIP_INFERENCE", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        read("both.ts"),
        both.replace("n.surface()", "n.size()"),
        "{output:?}"
    );
    assert!(read("shape.ts").contains("class Net {\n  size()"));
}

/// `isinstance`, `instanceof`, `is` and their like, where they hold.
#[test]
fn tests_that_tell_the_type() {
    check(
        &[
            (
                "m.py",
                r#"class Box:
    def area(self): return 1
class Cup:
    def area(self): return 2
"#,
            ),
            (
                "u.py",
                r#"from m import Box, Cup
def under(x):
    if isinstance(x, Box):
        return x.area()
def below(x):
    if not isinstance(x, Cup):
        return 0
    return x.area()
def beside(x):
    return isinstance(x, Box) and x.area()
def chosen(x):
    return x.area() if isinstance(x, Cup) else 0
def listed(xs):
    return [x.area() for x in xs if isinstance(x, Box)]
def sure(x):
    assert isinstance(x, Cup)
    return x.area()
def matched(x):
    match x:
        case Box():
            return x.area()
def either(x):
    if isinstance(x, (Box, Cup)):
        return x.area()
def anew(x, y):
    if isinstance(x, Box):
        x = y
        return x.area()
def inner(x, all):
    if isinstance(x, Box):
        return map(lambda x: x.area(), all)
"#,
            ),
            (
                "m.ts",
                r#"export class Tin { area() { return 1; } }
export class Mug { area() { return 2; } }
"#,
            ),
            (
                "u.ts",
                r#"import { Tin, Mug } from './m';
export function under(x: unknown) { if (x instanceof Tin) { return x.area(); } }
export function below(x: unknown) {
  if (!(x instanceof Mug)) return 0;
  return x.area();
}
export function chosen(x: any) { return x instanceof Tin ? x.area() : 0; }
export function other(x: any) { return x instanceof Tin ? 0 : x.area(); }
"#,
            ),
            (
                "a.kt",
                r#"class Jar { fun area() = 1 }
class Pot { fun area() = 2 }
fun under(x: Any): Int { if (x is Jar) return x.area(); return 0 }
fun below(x: Any): Int {
  if (x !is Pot) return 0
  return x.area()
}
fun chosen(x: Any) = when (x) {
  is Jar -> x.area()
  else -> 0
}
"#,
            ),
            (
                "a.go",
                r#"package a
type Cap struct{}
func (c Cap) Area() int { return 1 }
type Lid struct{}
func (l Lid) Area() int { return 2 }
func one(x any) int {
	switch v := x.(type) {
	case Cap:
		return v.Area()
	}
	return 0
}
func both(x any) int {
	switch v := x.(type) {
	case Cap, Lid:
		return v.Area()
	}
	return 0
}
"#,
            ),
            (
                "a.php",
                r#"<?php
class Urn { function area() { return 1; } }
class Vat { function area() { return 2; } }
function under($x) { if ($x instanceof Urn) { $x->area(); } }
function below($x) {
  if (!$x instanceof Vat) { return; }
  $x->area();
}
"#,
            ),
            (
                "a.rb",
                r#"class Keg
  def area; 1; end
end
class Bin
  def area; 2; end
end
def under(x)
  x.area if x.is_a?(Keg)
end
def chosen(x)
  case x
  when Bin then x.area
  end
end
"#,
            ),
            (
                "a.dart",
                r#"class Bag { int area() => 1; }
class Sac { int area() => 2; }
int under(Object x) { if (x is Bag) { return x.area(); } return 0; }
int below(Object x) {
  if (x is! Sac) return 0;
  return x.area();
}
"#,
            ),
            (
                "A.java",
                r#"class Pan { int area() { return 1; } }
class Wok { int area() { return 2; } }
"#,
            ),
            (
                "U.java",
                r#"class U {
  int below(Object x) {
    if (!(x instanceof Pan p)) return 0;
    return p.area();
  }
  int chosen(Object x) {
    return switch (x) { case Wok w -> w.area(); default -> 0; };
  }
}
"#,
            ),
            (
                "a.cs",
                r#"class Cot { public int Area() => 1; }
class Bed { public int Area() => 2; }
class V {
  int Below(object x) { if (x is not Cot c) return 0; return c.Area(); }
  int Chosen(object x) { return x switch { Bed b => b.Area(), _ => 0 }; }
}
"#,
            ),
            (
                "a.cpp",
                r#"struct Den { int area() { return 1; } };
struct Hut { int area() { return 2; } };
int under(Any* x) { if (auto* d = dynamic_cast<Den*>(x)) return d->area(); return 0; }
"#,
            ),
        ],
        &[
            Question {
                method: "m.py::Box::area",
                callers: "under beside listed matched",
                possible: "either anew inner",
                not: "below chosen sure",
            },
            Question {
                method: "m.py::Cup::area",
                callers: "below chosen sure",
                possible: "either anew",
                not: "under beside listed matched",
            },
            Question {
                method: "m.ts::Tin::area",
                callers: "under chosen",
                possible: "other",
                not: "below",
            },
            Question {
                method: "m.ts::Mug::area",
                callers: "below",
                possible: "other",
                not: "under chosen",
            },
            Question {
                method: "a.kt::Jar::area",
                callers: "under chosen",
                possible: "",
                not: "below",
            },
            Question {
                method: "a.kt::Pot::area",
                callers: "below",
                possible: "",
                not: "under chosen",
            },
            Question {
                method: "a.go::Cap::Area",
                callers: "one",
                possible: "both",
                not: "",
            },
            Question {
                method: "a.go::Lid::Area",
                callers: "",
                possible: "both",
                not: "one",
            },
            Question {
                method: "a.php::Urn::area",
                callers: "under",
                possible: "",
                not: "below",
            },
            Question {
                method: "a.php::Vat::area",
                callers: "below",
                possible: "",
                not: "under",
            },
            Question {
                method: "a.rb::Keg::area",
                callers: "under",
                possible: "",
                not: "chosen",
            },
            Question {
                method: "a.rb::Bin::area",
                callers: "chosen",
                possible: "",
                not: "under",
            },
            Question {
                method: "a.dart::Bag::area",
                callers: "under",
                possible: "",
                not: "below",
            },
            Question {
                method: "a.dart::Sac::area",
                callers: "below",
                possible: "",
                not: "under",
            },
            Question {
                method: "A.java::Pan::area",
                callers: "below",
                possible: "",
                not: "chosen",
            },
            Question {
                method: "A.java::Wok::area",
                callers: "chosen",
                possible: "",
                not: "below",
            },
            Question {
                method: "a.cs::Cot::Area",
                callers: "Below",
                possible: "",
                not: "Chosen",
            },
            Question {
                method: "a.cs::Bed::Area",
                callers: "Chosen",
                possible: "",
                not: "Below",
            },
            Question {
                method: "a.cpp::Den::area",
                callers: "under",
                possible: "",
                not: "",
            },
            Question {
                method: "a.cpp::Hut::area",
                callers: "",
                possible: "",
                not: "under",
            },
        ],
    );
}

/// Outside of every function, and of a field, too.
#[test]
fn what_is_not_told_is_said() {
    check(
        &[
            (
                "m.py",
                r#"class Box:
    size = 1
    def area(self): return 1
class Cup:
    size = 2
    def area(self): return 2
"#,
            ),
            (
                "q.py",
                r#"import os
def get():
    return os.thing()
"#,
            ),
            (
                "u.py",
                r#"import q
x = q.get()
x.area()
print(x.size)
"#,
            ),
        ],
        &[
            Question {
                method: "m.py::Box::area",
                callers: "",
                possible: "module",
                not: "",
            },
            Question {
                method: "m.py::Box::size",
                callers: "",
                possible: "u",
                not: "",
            },
        ],
    );
}

/// `cls()`, `new this()` and `self.class.new`, and an interface in a Go struct.
#[test]
fn one_more_of_the_own_class() {
    check(
        &[
            (
                "m.py",
                r#"class Job:
    @classmethod
    def of(cls):
        return cls()
    @classmethod
    def two(cls):
        job = cls()
        job.run()
        return job
    def copy(self):
        return self.__class__()
    def twin(self):
        return type(self)()
    def run(self): return 1
class Cup:
    def run(self): return 2
"#,
            ),
            (
                "u.py",
                r#"from m import Job
def a(): Job.of().run()
def b(): Job.two().run()
def c(j: Job): j.copy().run()
def d(j: Job): j.twin().run()
"#,
            ),
            (
                "m.js",
                r#"export class Tin { static of() { return new this(); } copy() { return new this.constructor(); } run() {} }
export class Mug { run() {} }
"#,
            ),
            (
                "u.js",
                r#"import { Tin } from './m';
function e() { Tin.of().run(); }
function f() { new Tin().copy().run(); }
"#,
            ),
            (
                "m.rb",
                r#"class Keg
  def self.of
    new
  end
  def copy
    self.class.new
  end
  def run
  end
end
class Bin
  def run
  end
end
def g
  Keg.of.run
end
def h
  Keg.new.copy.run
end
"#,
            ),
            (
                "a.go",
                r#"package shop

type Store interface{ Get(id int) string }
type Mem struct{}
func (s Mem) Get(id int) string { return "" }
type Server struct{ Store }
func (s *Server) Serve() string { return s.Get(1) }
"#,
            ),
        ],
        &[
            Question {
                method: "m.py::Job::run",
                callers: "two a b c d",
                possible: "",
                not: "",
            },
            Question {
                method: "m.py::Cup::run",
                callers: "",
                possible: "",
                not: "two a b c d",
            },
            Question {
                method: "m.js::Tin::run",
                callers: "e f",
                possible: "",
                not: "",
            },
            Question {
                method: "m.js::Mug::run",
                callers: "",
                possible: "",
                not: "e f",
            },
            Question {
                method: "m.rb::Keg::run",
                callers: "g h",
                possible: "",
                not: "",
            },
            Question {
                method: "m.rb::Bin::run",
                callers: "",
                possible: "",
                not: "g h",
            },
            Question {
                method: "Store::Get",
                callers: "Serve",
                possible: "",
                not: "",
            },
            Question {
                method: "Mem::Get",
                callers: "",
                possible: "Serve",
                not: "",
            },
        ],
    );
}
