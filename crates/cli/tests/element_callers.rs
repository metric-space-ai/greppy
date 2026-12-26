//! `who-calls` knows what a list, a map, a promise or a type of the project
//! with a parameter holds, however the element is taken out: by an index, a
//! loop, a pattern, a function that is handed on, or a chain of calls. Exactly
//! the callers and the possible ones are compared.

use std::collections::BTreeSet;
use std::process::Command;

/// Each question is a method, those that call it, and those that possibly do.
fn check(files: &[(&str, &str)], questions: &[(&str, &'static str, &'static str)]) {
    let dir = tempfile::tempdir().unwrap();
    let (root, store) = (dir.path().join("repo"), dir.path().join("store"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&store).unwrap();
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let init = Command::new("git").args(["init", "-q"]).arg(&root).status();
    assert!(init.unwrap().success());
    let mut wrong = Vec::new();
    for (method, callers, possible) in questions {
        let output = Command::new(env!("CARGO_BIN_EXE_greppy"))
            .args(["who-calls", method, "--all"])
            .current_dir(&root)
            .env("GREPPY_STORE_DIR", &store)
            .env("GREPPY_TEST_SKIP_INFERENCE", "1")
            .output()
            .unwrap();
        let answer = String::from_utf8_lossy(&output.stdout);
        let listed = |is_possible: bool| {
            let lines = answer.lines().filter_map(|line| {
                let rest = line
                    .strip_prefix("possible caller: ")
                    .or_else(|| line.strip_prefix("possible use: "));
                let (place, name) = match rest {
                    Some(rest) if is_possible => rest.split(" — ").next()?.split_once(' ')?,
                    None if !is_possible => line.split_once("  ")?,
                    _ => return None,
                };
                place.contains(':').then_some(name)
            });
            lines
                .map(|name| name.trim().rsplit("::").next().unwrap())
                .collect::<BTreeSet<_>>()
        };
        let named = |names: &'static str| names.split_whitespace().collect::<BTreeSet<_>>();
        if listed(false) != named(callers) || listed(true) != named(possible) {
            wrong.push(format!(
                "{method}: expected {callers:?} and possibly {possible:?}, but\n{answer}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn typescript_ways_to_an_element() {
    check(
        &[
            (
                "m.ts",
                r#"export class Item { constructor(public id: number) {} twice() { return this.id * 2; } }
export class Other { twice() { return 1; } }
export const make = (n: number) => new Item(n);
"#,
            ),
            (
                "u.ts",
                r#"import { Item, make } from './m';
type Rows = Item[];
interface Shop { items: Item[]; best?: Item; by: Record<string, Item>; run(cb: (i: Item) => void): void }
export function a(all: Map<string, Item>) { for (const [k, v] of all) v.twice(); }
export function b(all: Map<string, Item>) { all.forEach(v => v.twice()); }
export function c() { const [x] = [make(2)]; x.twice(); }
export function d(o: Record<string, Item>) { Object.values(o).forEach(i => i.twice()); }
export function e(o: Record<string, Item>) { o.a.twice(); }
export function f(o: Record<string, Item>) { o['a'].twice(); }
export function g(items: Item[]) { items.reduce((s, i) => s + i.twice(), 0); }
export function h(items: Item[]) { [...items][0].twice(); }
export function i(items: Item[]) { for (const x of [...items]) x.twice(); }
export function j(o: { [k: string]: Item }) { o.b.twice(); }
export function k(o: Record<string, Item>) { for (const [n, v] of Object.entries(o)) v.twice(); }
export function l(rows: Rows) { rows[0].twice(); }
export function m(s: Shop) { s.items.map(i => i.twice()); s.best?.twice(); }
export function n(s: Shop) { s.run(i => i.twice()); }
export function o({ items, best }: Shop) { best!.twice(); }
export function p(s: Shop) { const { best } = s; best!.twice(); }
export function q(items: Item[]) { items.slice(1).sort((a, b) => a.twice() - b.twice()); }
export function r(items: Item[]) { const last = items.at(-1); last!.twice(); }
export function s(items: Set<Item>) { Array.from(items).map(i => i.twice()); }
export function t(x: Item | undefined) { const y = x ?? make(1); y.twice(); }
export function u(x: Item | null) { if (!x) return; x.twice(); }
export function v(items: readonly Item[]) { items[0].twice(); }
export function w(items: Array<{ item: Item }>) { items.forEach(({ item }) => item.twice()); }
export function x(items: Item[]) { const p = items.pop(); p?.twice(); }
export async function y(items: Promise<Item>[]) { const all = await Promise.all(items); all[0].twice(); }
export function z(items: Item[]) { items.concat(items).flatMap(i => [i.twice()]); }
"#,
            ),
        ],
        &[(
            "Item::twice",
            "a b c d e f g h i j k l m n o p q r s t u v w x y z",
            "",
        )],
    );
}

#[test]
fn swift_ways_to_an_element() {
    check(
        &[(
            "a.swift",
            r#"class Item { func twice() -> Int { 2 } }
class Other { func twice() -> Int { 1 } }
func a(x: Item?) -> Int { guard let x = x else { return 0 }; return x.twice() }
func b(x: Item?) -> Int { if let x = x { return x.twice() }; return 0 }
func c(x: Item?) -> Int { if let x { return x.twice() }; return 0 }
func d(x: Item?) -> Int { guard let x else { return 0 }; return x.twice() }
func e(x: Item?) -> Int { x?.twice() ?? 0 }
func f(xs: [Item]) -> Int { xs.first!.twice() }
func g(xs: [Item]) -> Int { xs.first(where: { $0.twice() > 1 })?.twice() ?? 0 }
func h(xs: [Item]) -> Int { xs.sorted { $0.twice() < $1.twice() }[0].twice() }
func i(xs: [Item]) -> Int { for (n, x) in xs.enumerated() { return x.twice() }; return 0 }
func j(any: Any) -> Int { if let x = any as? Item { return x.twice() }; return 0 }
func k(any: Any) -> Int { guard case let x as Item = any else { return 0 }; return x.twice() }
func l(any: Any) -> Int { switch any { case let x as Item: return x.twice(); default: return 0 } }
func m(xs: [String: [Item]]) -> Int { xs.values.flatMap { $0 }.map { $0.twice() }.count }
class V { var item: Item?; lazy var it: Item = Item(); func n() { item?.twice(); it.twice(); self.item!.twice() } }
"#,
        )],
        &[("Item::twice", "a b c d e f g h i j k l m n", "")],
    );
}

#[test]
fn java_ways_to_an_element() {
    check(
        &[
            (
                "Item.java",
                r#"class Item { int twice() { return 2; } }
class Other { int twice() { return 1; } }
"#,
            ),
            (
                "U.java",
                r#"import java.util.*;
class U {
  long a(List<Item> xs) { return xs.stream().filter(i -> i != null).mapToLong(i -> i.twice()).sum(); }
  long b(List<Item> xs) { return xs.stream().mapToInt(i -> i.twice()).sum(); }
  void c(List<Item> xs) { xs.stream().sorted(Comparator.comparing(i -> i.twice())).findFirst().get().twice(); }
  void d(List<Item> xs) { xs.stream().findFirst().ifPresent(i -> i.twice()); }
  void e(Map<String, List<Item>> m) { m.values().stream().flatMap(l -> l.stream()).forEach(i -> i.twice()); }
  void f(Map<String, Item> m) { m.forEach((k, v) -> v.twice()); }
  void g(Map<String, Item> m) { m.computeIfAbsent("a", k -> new Item()).twice(); }
  void h(Item[] xs) { for (Item x : xs) x.twice(); xs[0].twice(); }
  void i(Object o) { ((Item) o).twice(); }
  void j(List<Item> xs) { xs.sort((a, b) -> a.twice() - b.twice()); }
  void k(Optional<Item> x) { x.orElseThrow().twice(); }
  void l(Iterator<Item> it) { while (it.hasNext()) it.next().twice(); }
  void m(Queue<Item> q) { Item x; while ((x = q.poll()) != null) x.twice(); }
  <T extends Item> void n(T x) { x.twice(); }
  void o(List<? extends Item> xs) { xs.get(0).twice(); }
  void p(Deque<Item> q) { q.peek().twice(); }
  void q(Map.Entry<String, Item> e) { e.getValue().twice(); }
  void r(java.util.function.Supplier<Item> s) { s.get().twice(); }
}
"#,
            ),
        ],
        &[("Item::twice", "a b c d e f g h i j k l m n o p q r", "")],
    );
}

#[test]
fn typescript_fields_of_other_files() {
    check(
        &[
            (
                "m.ts",
                r#"export class Item { twice() { return 2; } }
export class Other { twice() { return 1; } }
export interface Shop { items: Item[]; by: Map<string, Item>; list(): Item[]; load(): Promise<Item[]> }
export function all(): Item[] { return []; }
export const made = () => [new Item()];
"#,
            ),
            (
                "u.ts",
                r#"import { Shop, all, made } from './m';
export function a(s: Shop) { s.items.map(i => i.twice()); }
export function b(s: Shop) { s.items[0].twice(); }
export function c(s: Shop) { for (const i of s.items) i.twice(); }
export function d(s: Shop) { s.by.get('a')?.twice(); }
export function e(s: Shop) { s.list().forEach(i => i.twice()); }
export async function f(s: Shop) { for (const i of await s.load()) i.twice(); }
export function g() { for (const i of all()) i.twice(); }
export function h() { made()[0].twice(); }
export function j() { all().filter(i => i).find(i => i.twice()); }
"#,
            ),
        ],
        &[("Item::twice", "a b c d e f g h j", "")],
    );
}

#[test]
fn python_fields_of_other_files() {
    check(
        &[
            (
                "m.py",
                r#"class Item:
    def twice(self): return 2
class Other:
    def twice(self): return 1
class Shop:
    items: list[Item]
    def __init__(self):
        self.by: dict[str, Item] = {}
    def all(self) -> list[Item]: return self.items
def every() -> list[Item]: return []
"#,
            ),
            (
                "u.py",
                r#"from m import Shop, every
def a(s: Shop):
    for i in s.items: i.twice()
def b(s: Shop): s.items[0].twice()
def c(s: Shop): return [i.twice() for i in s.items]
def d(s: Shop): s.by["a"].twice()
def e(s: Shop):
    for k, v in s.by.items(): v.twice()
def f(s: Shop):
    for i in s.all(): i.twice()
def g():
    for i in every(): i.twice()
def h(s: Shop): return sum(i.twice() for i in s.items)
def i(s: Shop): return sorted(s.items, key=lambda i: i.twice())
def j(s: Shop): return max(s.items, key=lambda i: i.twice()).twice()
def k(s: Shop): return next(i for i in s.items).twice()
def l(s: Shop):
    for n, i in enumerate(s.items): i.twice()
def m(s: Shop):
    for i, o in zip(s.items, s.items): i.twice(); o.twice()
def n(s: Shop): s.by.get("a").twice()
"#,
            ),
        ],
        &[("Item::twice", "a b c d e f g h i j k l m n", "")],
    );
}

#[test]
fn go_fields_of_other_files() {
    check(
        &[
            (
                "m.go",
                r#"package shop
type Item struct{}
func (i *Item) Twice() int { return 2 }
type Other struct{}
func (o *Other) Twice() int { return 1 }
type Shop struct { Items []*Item; By map[string]*Item }
func (s *Shop) All() []*Item { return s.Items }
"#,
            ),
            (
                "u.go",
                r#"package shop
func a(s *Shop) { for _, i := range s.Items { i.Twice() } }
func b(s *Shop) { s.Items[0].Twice() }
func c(s *Shop) { s.By["a"].Twice() }
func d(s *Shop) { for _, i := range s.All() { i.Twice() } }
func e(s *Shop) { if i, ok := s.By["a"]; ok { i.Twice() } }
func f(s *Shop) { x := s.Items[1:]; x[0].Twice() }
"#,
            ),
        ],
        &[("Item::Twice", "a b c d e f", "")],
    );
}

#[test]
fn java_fields_of_other_files() {
    check(
        &[
            (
                "Item.java",
                r#"class Item { int twice() { return 2; } }
class Other { int twice() { return 1; } }
"#,
            ),
            (
                "Shop.java",
                r#"import java.util.*;
class Shop { List<Item> items; Map<String, Item> by; List<Item> all() { return items; } }
"#,
            ),
            (
                "U.java",
                r#"class U {
  void a(Shop s) { for (Item i : s.items) i.twice(); }
  void b(Shop s) { for (var i : s.items) i.twice(); }
  void c(Shop s) { s.items.get(0).twice(); }
  void d(Shop s) { s.by.get("a").twice(); }
  void e(Shop s) { s.all().forEach(i -> i.twice()); }
  void f(Shop s) { s.all().stream().map(i -> i.twice()); }
}
"#,
            ),
        ],
        &[("Item::twice", "a b c d e f", "")],
    );
}

#[test]
fn csharp_fields_of_other_files() {
    check(
        &[
            (
                "m.cs",
                r#"using System;
public class Shop { public List<Item> Items; public Dictionary<string, Item> By; public List<Item> All() => Items; }
public class Item { public int Twice() => 2; }
public class Other { public int Twice() => 1; }
"#,
            ),
            (
                "u.cs",
                r#"public class U {
  void A(Shop s) { foreach (var i in s.Items) i.Twice(); }
  void B(Shop s) { s.Items[0].Twice(); }
  void C(Shop s) { s.By["a"].Twice(); }
  void D(Shop s) { s.All().Select(i => i.Twice()); }
  void E(Shop s) { s.Items.First().Twice(); }
}
"#,
            ),
        ],
        &[("Item::Twice", "A B C D E", "")],
    );
}

#[test]
fn kotlin_fields_of_other_files() {
    check(
        &[
            (
                "m.kt",
                r#"class Item { fun twice() = 2 }
class Other { fun twice() = 1 }
class Shop(val items: List<Item>, val by: Map<String, Item>) { fun all(): List<Item> = items }
"#,
            ),
            (
                "u.kt",
                r#"fun a(s: Shop) { for (i in s.items) i.twice() }
fun b(s: Shop) { s.items[0].twice() }
fun c(s: Shop) { s.items.forEach { it.twice() } }
fun d(s: Shop) { s.by["a"]?.twice() }
fun e(s: Shop) { s.all().map { x -> x.twice() } }
"#,
            ),
        ],
        &[("Item::twice", "a b c d e", "")],
    );
}

#[test]
fn typescript_named_containers() {
    check(
        &[
            (
                "m.ts",
                r#"export class Item { twice() { return 2; } own() { return new Item(); } }
export type Rows = Item[];
export class Bag extends Array<Item> {}
export class Shelf { *[Symbol.iterator](): Iterator<Item> {} }
export async function load(): Promise<Item[]> { return []; }
export async function one(): Promise<Item> { return new Item(); }
export interface Reply { rows: Rows; best: Promise<Item>; nested: Record<string, Item[]> }
export class Repo { items = new Map<string, Item>(); private all: Item[] = []; list() { return this.all; } get(k: string) { return this.items.get(k); } first() { return this.all[0]; } pick() { return this.all.filter(i => i); } }
"#,
            ),
            (
                "u.ts",
                r#"import { Rows, Bag, load, one, Reply, Repo } from './m';
import { useState } from 'react';
export function a(r: Rows) { r[0].twice(); }
export function b(r: Reply) { r.rows.map(i => i.twice()); }
export function c(b: Bag) { b.forEach(i => i.twice()); }
export async function d() { (await load())[0].twice(); }
export async function e() { (await one()).twice(); }
export function f() { one().then(i => i.twice()); load().then(all => all.map(i => i.twice())); }
export async function g(r: Reply) { (await r.best).twice(); }
export function h(r: Reply) { Object.values(r.nested).flat(); r.nested.a[0].twice(); r.nested['a'].map(i => i.twice()); }
export function i(r: Repo) { r.list().map(i => i.twice()); }
export function j(r: Repo) { r.get('a')!.twice(); }
export function k(r: Repo) { r.first().twice(); }
export function l(r: Repo) { for (const i of r.pick()) i.twice(); }
export async function m() { const [x, y] = await Promise.all([one(), one()]); x.twice(); y.twice(); }
export function n(r: Repo) { for (const [k, v] of r.items) v.twice(); for (const v of r.items.values()) v.twice(); }
export function o(r: Repo) { const { items } = r; items.get('a')?.twice(); }
export function p() { const [item, setItem] = useState<Rows[0] | null>(null); }
export function q(r: Repo) { const all = r.list(); const last = all[all.length - 1]; last.twice(); }
"#,
            ),
        ],
        &[("Item::twice", "a b c d e f g h i j k l m n o q", "")],
    );
}

#[test]
fn go_named_containers() {
    check(
        &[
            (
                "m.go",
                r#"package shop
type Item struct{}
func (i *Item) Twice() int { return 2 }
type Other struct{}
func (o *Other) Twice() int { return 1 }
type Rows []*Item
func (r Rows) Len() int { return len(r) }
type Table map[string][]*Item
type Shop struct { Rows Rows; Table Table; ch chan *Item }
func Load() (Rows, error) { return nil, nil }
"#,
            ),
            (
                "u.go",
                r#"package shop
func a(r Rows) { for _, i := range r { i.Twice() } }
func b(s *Shop) { for _, i := range s.Rows { i.Twice() } }
func c(s *Shop) { for _, all := range s.Table { for _, i := range all { i.Twice() } } }
func d(s *Shop) { s.Table["a"][0].Twice() }
func e() { rows, _ := Load(); rows[0].Twice() }
func f(s *Shop) { for i := range s.ch { i.Twice() } }
func g(s *Shop) { i := <-s.ch; i.Twice() }
func h(s *Shop) { rows := append(s.Rows, nil); rows[0].Twice() }
"#,
            ),
        ],
        &[("Item::Twice", "a b c d e f g h", "")],
    );
}

#[test]
fn python_named_containers() {
    check(
        &[
            (
                "m.py",
                r#"class Item:
    def twice(self): return 2
class Other:
    def twice(self): return 1
Rows = list[Item]
class Bag(list[Item]): pass
class Shelf:
    def __iter__(self):
        return iter(self.items)
    def __init__(self):
        self.items = [Item()]
    def __getitem__(self, k) -> Item: return self.items[k]
class Pool:
    def __init__(self, items: Rows): self.items = items; self.more = {i: Item() for i in range(3)}
def gen():
    yield Item()
async def load() -> list[Item]: return []
"#,
            ),
            (
                "u.py",
                r#"from m import Rows, Bag, Shelf, Pool, gen, load
def a(r: Rows):
    for i in r: i.twice()
def b(b: Bag):
    for i in b: i.twice()
def c(s: Shelf):
    for i in s: i.twice()
def d(s: Shelf): s[0].twice()
def e(p: Pool):
    for i in p.items: i.twice()
def f(p: Pool): p.more[1].twice()
def g():
    for i in gen(): i.twice()
async def h():
    for i in await load(): i.twice()
def i():
    s = Shelf(); s.items[0].twice()
def j(s: Shelf):
    first = s.items[0] if s.items else None
    first.twice()
def k(s: Shelf):
    [x.twice() for x in s.items if x]
    {x.twice() for x in s.items}
    any(x.twice() for x in s.items)
def l(s: Shelf): list(map(lambda x: x.twice(), s.items))
def m(s: Shelf):
    ys = [x for x in s.items]
    ys[0].twice()
"#,
            ),
        ],
        &[("Item::twice", "b c d e f g h i j k l m", "a")],
    );
}

#[test]
fn a_map_of_the_project_is_no_list() {
    check(
        &[
            (
                "m.ts",
                r#"export class Item { twice() { return 2; } }
export class Box { map(f: (n: number) => void) {} then(f: any) {} }
export class Num { twice() { return 1; } }
export function box(): Box { return new Box(); }
"#,
            ),
            (
                "u.ts",
                r#"import { Item, box } from './m';
export function a() { box().map(x => x.twice()); }
export function b(names: string[]) { names.map(n => n.twice()); }
export function c(x: Map<Item, string>) { for (const [k, v] of x) v.twice(); }
export function d(x: Map<string, Item>) { for (const [k, v] of x) k.twice(); }
"#,
            ),
        ],
        &[("Item::twice", "", "a d"), ("Num::twice", "", "a d")],
    );
}

#[test]
fn typescript_type_parameters() {
    check(
        &[
            (
                "m.ts",
                r#"export class Item { twice() { return 2; } }
export class Other { twice() { return 1; } }
export interface Page<T> { items: T[]; first: T; total: number }
export interface Reply<T> { data: T; page?: Page<T> }
export class Repo<T> { constructor(private all: T[]) {} find(): T { return this.all[0]; } list() { return this.all; } later(): Promise<T> { return null as any; } same(): this { return this; } where(): Repo<T> { return this; } }
export class ItemRepo extends Repo<Item> {}
export class Base { twice() { return 3; } }
export class Held<T extends Base> { one: T; run() { this.one.twice(); } }
"#,
            ),
            (
                "u.ts",
                r#"import { Page, Reply, Repo, ItemRepo, Item, Held, Other } from './m';
export function a(p: Page<Item>) { p.items.map(i => i.twice()); p.first.twice(); }
export function b(r: Reply<Page<Item>>) { r.data.items[0].twice(); }
export function c(r: Repo<Item>) { r.find().twice(); }
export function d(r: ItemRepo) { r.find().twice(); r.list()[0].twice(); }
export async function e(r: ItemRepo) { (await r.later()).twice(); }
export function f() { new Repo<Item>([]).find().twice(); }
export function g(r: Repo<Item>) { r.where().same().find().twice(); }
export function h(r: Repo<Other>) { r.find().twice(); }
export function i(r: Repo<number>) { r.find().twice(); }
export function j(h: Held<any>) { h.one.twice(); }
"#,
            ),
        ],
        &[
            ("Item::twice", "a b c d e f g", ""),
            ("Other::twice", "h", ""),
            ("Base::twice", "run j", ""),
        ],
    );
}

#[test]
fn java_type_parameters() {
    check(
        &[
            (
                "Item.java",
                r#"class Item { int twice() { return 2; } }
class Other { int twice() { return 1; } }
"#,
            ),
            (
                "ItemRepo.java",
                r#"class ItemRepo extends Repo<Item, Long> {}
"#,
            ),
            (
                "Repo.java",
                r#"import java.util.*;
public abstract class Repo<T, K> { List<T> all; T find(K key) { return null; } List<T> findAll() { return all; } Optional<T> maybe() { return null; } }
"#,
            ),
            (
                "U.java",
                r#"class U {
  void a(Repo<Item, Long> r) { r.find(1L).twice(); }
  void b(ItemRepo r) { r.findAll().forEach(i -> i.twice()); }
  void c(ItemRepo r) { r.maybe().ifPresent(i -> i.twice()); r.maybe().map(i -> i.twice()); }
  void d(ItemRepo r) { r.maybe().orElseThrow().twice(); for (Item i : r.all) i.twice(); for (var i : r.all) i.twice(); }
  void e(Repo<Other, Long> r) { r.find(1L).twice(); }
}
"#,
            ),
        ],
        &[("Item::twice", "a b c d", ""), ("Other::twice", "e", "")],
    );
}

#[test]
fn csharp_and_kotlin_type_parameters() {
    check(
        &[
            (
                "m.cs",
                r#"public class Repo<T> { public T Find() => default; public List<T> All; }
public class ItemRepo : Repo<Item> {}
public class Item { public int Twice() => 2; }
public class Other { public int Twice() => 1; }
"#,
            ),
            (
                "m.kt",
                r#"open class KRepo<T> { fun find(): T? = null
 val all: List<T> = listOf() }
class KItemRepo : KRepo<KItem>()
class KItem { fun twice() = 2 }
class KOther { fun twice() = 1 }
"#,
            ),
            (
                "u.cs",
                r#"public class U {
  void A(Repo<Item> r) { r.Find().Twice(); }
  void B(ItemRepo r) { r.All.Select(i => i.Twice()); }
  void C(Repo<Other> r) { r.Find().Twice(); }
}
"#,
            ),
            (
                "u.kt",
                r#"fun a(r: KRepo<KItem>) { r.find()?.twice() }
fun b(r: KItemRepo) { r.all.forEach { it.twice() } }
fun c() { KRepo<KItem>().find()?.twice() }
fun d(r: KRepo<KOther>) { r.find()?.twice() }
"#,
            ),
        ],
        &[
            ("Item::Twice", "A B", ""),
            ("Other::Twice", "C", ""),
            ("KItem::twice", "a b c", ""),
            ("KOther::twice", "d", ""),
        ],
    );
}

#[test]
fn python_and_go_type_parameters() {
    check(
        &[
            (
                "m.go",
                r#"package shop
type Item struct{}
func (i *Item) Twice() int { return 2 }
type Other struct{}
func (o *Other) Twice() int { return 1 }
type Repo[T any] struct { items []T; one T }
func (r *Repo[T]) Find() T { return r.one }
func (r *Repo[T]) All() []T { return r.items }
"#,
            ),
            (
                "m.py",
                r#"from typing import Generic, TypeVar
T = TypeVar('T')
class Item:
    def twice(self): return 2
class Other:
    def twice(self): return 1
class Repo(Generic[T]):
    items: list[T]
    def find(self) -> T: ...
class New[T]:
    def find(self) -> T: ...
class ItemRepo(Repo[Item]): pass
def gen():
    yield Item()
"#,
            ),
            (
                "u.go",
                r#"package shop
func a(r *Repo[*Item]) { r.Find().Twice() }
func b(r Repo[Item]) { r.All()[0].Twice() }
func c(r Repo[Item]) { r.one.Twice() }
func d(r Repo[Other]) { r.one.Twice() }
"#,
            ),
            (
                "u.py",
                r#"from m import Repo, ItemRepo, Item, New, gen
def a(r: Repo[Item]): r.find().twice()
def b(r: ItemRepo): r.find().twice()
def c(r: New[Item]): r.find().twice()
def d(r: ItemRepo):
    for i, o in zip(r.items, r.items): i.twice(); o.twice()
def e():
    for i in gen(): i.twice()
def f(r: ItemRepo): next(i for i in r.items).twice()
"#,
            ),
        ],
        &[
            ("m.py::Item::twice", "a b c d e f", ""),
            ("m.go::Item::Twice", "a b c", ""),
            ("m.go::Other::Twice", "d", ""),
        ],
    );
}

#[test]
fn typescript_this_and_bounds() {
    check(
        &[
            (
                "m.ts",
                r#"export class Item { twice() { return 2; } trim() { return this; } }
export class Other { twice() { return 1; } }
export class Base { one() { return 1; } }
export class Sub extends Base { more() { return 1; } }
export class Caught<T> { unwrap(): T { return null as any; } }
export class Node1 { caught(): Caught<this> { return null as any; } same(): this { return this; } }
export class Leaf extends Node1 { twice() { return 3; } }
export class Held<T extends Base> { one: T; run() { this.one.one(); } }
export class Repo<T> { all: T[]; find(): T { return this.all[0]; } }
export class Shelf<U> extends Repo<U> { }
export class ItemShelf extends Shelf<Item> { }
export class Bag<T> extends Array<T> { }
"#,
            ),
            (
                "u.ts",
                r#"import { Item, Other, Leaf, Held, Sub, Shelf, ItemShelf, Bag } from './m';
export function a(l: Leaf) { l.caught().unwrap().twice(); l.same().twice(); }
export function b(h: Held<Sub>) { h.one.more(); }
export function c(h: Held<any>) { h.one.more(); h.one.one(); }
export function d(h: Shelf<Item>) { h.find().twice(); h.all.forEach(i => i.twice()); }
export function e(h: ItemShelf) { h.find().twice(); }
export function f(b: Bag<Item>) { b.map(i => i.twice()); for (const i of b) i.twice(); }
export function g(i: Item, s: string) { i.trim(); }
export function h(s: string, t: any) { s.trim(); t.trim(); }
export function i(h: Shelf<Other>) { h.find().twice(); }
"#,
            ),
        ],
        &[
            ("Item::twice", "d e f", ""),
            ("Leaf::twice", "a", ""),
            ("Sub::more", "b", "c"),
            ("Base::one", "run c", ""),
            ("Item::trim", "g", "h"),
            ("Other::twice", "i", ""),
        ],
    );
}

#[test]
fn typescript_type_parameters_in_one_file() {
    check(
        &[(
            "one.ts",
            r#"class Item { twice() { return 2; } }
class Other { twice() { return 1; } }
class Repo<T> { all: T[]; find(): T { return this.all[0]; } }
class Shelf<U> extends Repo<U> { first: U; }
class ItemShelf extends Shelf<Item> { }
function a(h: Shelf<Item>) { h.find().twice(); h.all[0].twice(); h.first.twice(); }
function b(h: ItemShelf) { h.find().twice(); h.first.twice(); }
function c(h: Shelf<Other>) { h.first.twice(); }
"#,
        )],
        &[("Item::twice", "a b", ""), ("Other::twice", "c", "")],
    );
}

#[test]
fn cpp_templates() {
    check(
        &[
            (
                "m.hh",
                r#"struct number_t { int to_int() const { return 1; } };
struct other_t { int to_int() const { return 2; } };
template <typename ELEM, int LIMIT> struct stack_t { ELEM &pop() { return e[0]; } ELEM e[LIMIT]; };
template <typename ARG> struct arg_stack_t : stack_t<ARG, 513> { int pop_int() { return this->pop().to_int(); } template <typename U> U as() { return U(); } };
struct set_t { void add(int); };
struct ctx_t { set_t output[1]; arg_stack_t<number_t> args; };
template <typename T, bool S> struct pick { typedef T type; };
template <typename T> struct vec { typedef typename pick<T, true>::type arr_t; arr_t arr() { return arr_t(); } };
"#,
            ),
            (
                "u.cc",
                r#"#include "m.hh"
void a(ctx_t *c) { c->output->add(1); }
int b(ctx_t *c) { return c->args.pop().to_int(); }
int d(vec<number_t> &v) { return v.arr().to_int(); }
int e(ctx_t *c) { return c->args.as<other_t>().to_int(); }
"#,
            ),
        ],
        &[
            ("number_t::to_int", "b", "pop_int d e"),
            ("other_t::to_int", "", "pop_int d e"),
        ],
    );
}

#[test]
fn a_python_manager_hands_on() {
    check(
        &[
            (
                "m.py",
                r#"class BaseManager:
    @classmethod
    def from_queryset(cls, qs): return type("x", (cls,), {})
    def all(self): return 1
class Manager(BaseManager.from_queryset(object)): pass
class QuerySet:
    @classmethod
    def as_manager(cls):
        manager = Manager.from_queryset(cls)()
        return manager
    def all(self): return 2
class Q(QuerySet): pass
class Article:
    objects = Q.as_manager()
"#,
            ),
            (
                "u.py",
                r#"from m import Article
def a(): return Article.objects.all()
"#,
            ),
        ],
        &[("m.py::QuerySet::all", "", "a")],
    );
}

#[test]
fn cpp_operators_and_references() {
    check(
        &[
            (
                "m.hh",
                r#"struct Box { int area() const { return 1; } Box &grow() { return *this; } };
struct Other { int area() const { return 2; } };
template <typename Type, typename Off> struct OffsetTo {
  friend const Type& operator + (const void *base, const OffsetTo &o) { return o(base); }
};
template <typename Type> using Offset16To = OffsetTo<Type, int>;
template <typename T> struct ptr_t { T *p; T *operator -> () { return p; } T &operator * () { return *p; } };
template <typename T> struct vec_t { T *items; unsigned n; T &operator [] (unsigned i) { return items[i]; } T *begin() { return items; } T *end() { return items + n; } };
struct Table { Offset16To<Box> box; Offset16To<Other> other; Box *raw; vec_t<Box> list; ptr_t<Box> p;
  int inside() const { return (this+box).area(); }
};
Box &make_box(int n);
Box &make_box(int n) { return *new Box(); }
auto trail(int n) -> Other & { return *new Other(); }
"#,
            ),
            (
                "u.cc",
                r#"#include "m.hh"
int a(Table *t) { return (t+t->box).area(); }
int b(Table *t) { return (t+t->other).area(); }
int c(Table *t) { return t->raw[3].area(); }
int d(Table *t) { return (t->raw + 3)->area(); }
int e(Table *t) { return t->list[2].area(); }
int f(Table *t) { int s = 0; for (auto &b : t->list) s += b.area(); return s; }
int g(Table *t) { return t->p->area(); }
int h() { return make_box(1).grow().area(); }
int i() { return trail(1).area(); }
int j(Other *o, int n) { return (o + n)->area(); }
"#,
            ),
        ],
        &[
            ("Box::area", "inside a c d e f g h", ""),
            ("Other::area", "b i j", ""),
            ("make_box", "h", ""),
        ],
    );
}

#[test]
fn typescript_index_signatures() {
    check(
        &[(
            "s.ts",
            r#"export class Item { half(): number { return 1; } }
export class Third { half(): number { return 3; } }
export type Shape = { [k: string]: Item };
export interface Bag { [k: string]: Item }
export type Rec = Record<string, Item>;
export interface Def<T extends Shape> { shape: () => T }
export class Holder<T extends Shape> {
  seen: { shape: Third; keys: string[] } | null = null;
  bag: Bag; rec: Rec; _def: Def<T>; own: T;
  get shape() { return this._def.shape(); }
  a(key: string) { const f = this.shape[key]!; return f.half(); }
  b(key: string) { return this.bag[key].half(); }
  c(key: string) { return this.rec[key].half(); }
  d(key: string) { return this._def.shape()[key].half(); }
  e(key: string) { return this.own[key].half(); }
}
export function f(h: Holder<Shape>) { h.own.first.half(); }
"#,
        )],
        &[("Item::half", "a b c d e f", ""), ("Third::half", "", "")],
    );
}

/// A function that returns a reference was no symbol at all.
#[test]
fn cpp_functions_with_a_declarator_around_the_name() {
    check(
        &[(
            "m.cc",
            r#"struct Box { int area () { return 1; } Box &grow () { return *this; } };
struct Other { int area () { return 2; } };
Box &make_box () { static Box box; return box; }
int (plain) (int a) { return a; }
int a () { return make_box ().area (); }
int b (Box &box) { return box.grow ().area (); }
int c () { return plain (1); }
"#,
        )],
        &[
            ("make_box", "a", ""),
            ("Box::grow", "b", ""),
            ("Box::area", "a b", ""),
            ("Other::area", "", ""),
            ("plain", "c", ""),
        ],
    );
}

/// `state.mode` may read the field of one class as well as the method of
/// another. The only member of a telling name is meant.
#[test]
fn a_read_of_an_unknown_value() {
    check(
        &[
            (
                "m.py",
                r#"class State:
    fetch_mode = 1
class Query:
    def fetch_mode(self): return 2
class Only:
    def single_mode(self): return 3
class Frame:
    def show(self): return self.frame_type
class Rows(Frame):
    frame_type = "rows"
class Range(Frame):
    frame_type = "range"
class Link:
    def __init__(self): self.link_settings = {}
"#,
            ),
            (
                "u.py",
                r#"def a(state): return state.fetch_mode
def b(state): return state.single_mode
def c(link): return link.link_settings
"#,
            ),
            (
                "test_link.py",
                "class Fake:\n    def __init__(self): self.link_settings = {}\n",
            ),
        ],
        &[
            ("Query::fetch_mode", "", "a"),
            ("Only::single_mode", "b", ""),
            ("Rows::frame_type", "", "show"),
            ("Range::frame_type", "", "show"),
            ("Link::link_settings", "", "c"),
        ],
    );
}

#[test]
fn a_class_that_has_the_name_of_a_kind_of_symbol() {
    check(
        &[(
            "f.py",
            r#"class Field:
    allowed = True
    def f(self): return self.allowed
class Sub(Field):
    allowed = False
class Other(Field):
    def g(self): return self.allowed
"#,
        )],
        &[("Field::allowed", "f g", ""), ("Sub::allowed", "", "")],
    );
}

#[test]
fn c_types_by_the_name_of_their_typedef() {
    check(
        &[
            (
                "m.h",
                r#"typedef struct best_s {
  int size;
} best_t;
typedef struct data_s data_t;
struct data_s { int size; };
typedef struct last_s { int size; } *last_p;
typedef best_t good_t;
"#,
            ),
            (
                "u.c",
                r#"#include "m.h"
int a (best_t *b) { int size = b->size; return size; }
int b (data_t *d) { return d->size; }
int c (last_p l) { return l->size; }
int d (good_t g) { return g.size; }
"#,
            ),
        ],
        &[
            ("best_s::size", "a d", ""),
            ("data_s::size", "b", ""),
            ("last_s::size", "c", ""),
        ],
    );
}

#[test]
fn rust_takes_out_of_a_container_into_a_variable() {
    check(
        &[(
            "a.rs",
            r#"use std::{cell::RefCell, rc::Rc, sync::{Arc, Mutex}};
pub struct Item { pub size: usize }
pub struct Other { pub size: usize }
impl Item { pub fn load(&self) -> usize { self.size } }
impl Other { pub fn load(&self) -> usize { self.size } }
pub fn a(items: Vec<Item>) { let s = items.first().unwrap(); s.load(); }
pub fn b(items: &[Item]) { let s = items.last().expect("one"); s.load(); }
pub fn c(o: Option<Item>) { let s = o.unwrap_or_else(|| panic!()); s.load(); }
pub fn d(o: Option<Item>) -> Option<usize> { let s = o?; Some(s.load()) }
pub fn e(m: Arc<Mutex<Item>>) { let s = m.lock().unwrap(); s.load(); }
pub fn f(m: Rc<RefCell<Item>>) { m.borrow().load(); }
pub fn g(m: RefCell<Item>) { let s = m.borrow_mut(); s.load(); }
pub struct Shop { cell: RefCell<Item> }
impl Shop { pub fn h(&self) { let s = self.cell.borrow(); s.load(); } }
pub fn i(o: Option<Item>) { let s = o.clone(); s.unwrap().load(); }
"#,
        )],
        &[
            ("Item::load", "a b c d e f g h i", ""),
            ("Other::load", "", ""),
        ],
    );
}

#[test]
fn csharp_awaits_and_queries() {
    check(
        &[(
            "a.cs",
            r#"using System.Collections.Generic;
class Item { public int Load() => 1; }
class Other { public int Load() => 2; }
class Shop {
  async void a(System.Threading.Tasks.Task<Item> t) { (await t).Load(); }
  async void b(System.Threading.Tasks.Task<Item> t) { var x = await t; x.Load(); }
  void c(Dictionary<string, Item> m) { if (m.TryGetValue("a", out var v)) v.Load(); }
  void d(SortedDictionary<string, Item> m) { if (!m.TryGetValue("a", out var v)) return; v.Load(); }
  void e(List<Item> xs) { var q = from x in xs select x.Load(); }
  void f(Source s) { s.TryRead(out var v); v.Load(); }
}
"#,
        )],
        &[("Item::Load", "a b c d e", "f")],
    );
}

#[test]
fn cpp_optional_and_braces() {
    check(
        &[(
            "a.cpp",
            r#"#include <memory>
#include <optional>
struct Item { int load() { return 1; } };
struct Other { int load() { return 2; } };
void a(std::optional<Item> o) { o->load(); }
void b(std::optional<Item> o) { o.value().load(); }
void c() { Item{}.load(); }
void d(std::unique_ptr<Item> p) { (*p).load(); }
void e(std::unique_ptr<Item> p) { p.get()->load(); }
"#,
        )],
        &[("Item::load", "a b c d e", "")],
    );
}

#[test]
fn swift_and_kotlin_and_dart_casts() {
    check(
        &[(
            "a.swift",
            r#"class Item { func load() -> Int { 1 } }
class Other { func load() -> Int { 2 } }
func a(o: Any) { (o as! Item).load() }
func b(o: Any) { switch o { case let x as Item: x.load(); default: break } }
"#,
        )],
        &[("Item::load", "a b", "")],
    );
    check(
        &[(
            "a.kt",
            r#"class Item { fun load() = 1 }
class Other { fun load() = 2 }
val late by lazy { Item() }
class Shop { val best by lazy { Item() }; fun b() { best.load() } }
fun a() { late.load() }
"#,
        )],
        &[("Item::load", "a b", "")],
    );
    check(
        &[(
            "a.dart",
            r#"class Item { int load() => 1; }
class Other { int load() => 2; }
void a(Object o) { (o as Item).load(); }
void b() { Item()..load(); }
void c(Item x) { x..load()..load(); }
void d(Map<String, Item> m) { m.forEach((k, v) => v.load()); }
"#,
        )],
        &[("Item::load", "a b c d", "")],
    );
}

#[test]
fn scala_options_and_places() {
    check(
        &[(
            "a.scala",
            r#"class Item { def load(): Int = 1 }
class Other { def load(): Int = 2 }
object U {
  def a(xs: List[Item]) = xs(0).load()
  def b(m: Map[String, Item]) = m("a").load()
  def c(o: Option[Item]) = o.get.load()
  def d(o: Option[Item]) = o match { case Some(x) => x.load(); case None => 0 }
  def e(m: Map[String, Item]) = m.get("a").map(_.load())
}
"#,
        )],
        &[("Item::load", "a b c d e", "")],
    );
}

#[test]
fn go_types_without_a_name() {
    check(
        &[(
            "a.go",
            r#"package m

type Item struct{ Size int }
type Other struct{ Size int }

func (i *Item) Load() int  { return 1 }
func (i *Other) Load() int { return 2 }

type Shop struct{ Inner struct{ It *Item } }

func a() {
	tests := []struct {
		name string
		it   *Item
		Size int
	}{{"a", nil, 1}, {name: "b", it: &Item{}, Size: 3}}
	for _, tt := range tests {
		tt.it.Load()
		_ = tt.Size
	}
}
func b(s *Shop)            { s.Inner.It.Load() }
func c()                   { xs := make([]*Item, 3); xs[0].Load() }
func d()                   { m := make(map[string]*Item); m["a"].Load() }
func e(make func() *Item)  { make().Load() }
func f(xs ...*Item)        { for i := range xs { xs[i].Load() } }
func g()                   { m := map[string]struct{ it *Item }{}; for _, x := range m { x.it.Load() } }
"#,
        )],
        &[
            ("Item::Load", "a b c d e f g", ""),
            // The `Size` of the tests is that of no type with a name.
            ("Item::Size", "", ""),
        ],
    );
}

#[test]
fn typescript_types_without_a_name() {
    check(
        &[(
            "a.ts",
            r#"export class Item { load() { return 1 } size = 1 }
export class Other { load() { return 2 } size = 2 }
export function a(o: { it: Item }) { o.it.load(); }
export function b({ it }: { it: Item }) { it.load(); }
export function c(o: { deep: { it: Item } }) { o.deep.it.load(); }
export const d = ({ it }: { it: Item }) => it.load();
export function e(os: { it: Item }[]) { os.forEach(o => o.it.load()); }
export function f([first, ...rest]: Item[]) { const [x, ...all] = rest; all[0].load(); }
export function g(o: Pick<Shop, "items">) { o.items[0].load(); }
export function h(o: { size: number }) { return o.size; }
export function i(items: Item[]) { return items.map(({ size }) => size); }
interface Shop { items: Item[] }
"#,
        )],
        &[("Item::load", "a b c d e f g", ""), ("Item::size", "i", "")],
    );
}

#[test]
fn python_types_in_strings_and_aliases() {
    check(
        &[(
            "a.py",
            r#"from typing import Callable, Optional, TypeAlias, Union, cast
import typing
class Item:
    def load(self): return 1
    @classmethod
    def make(cls): return cls()
class Other:
    def load(self): return 2
Rows = list[Item]
Maybe: TypeAlias = Optional[Item]
def a(xs: "list[Item]"): xs[0].load()
def b(xs: "dict[str, Item]"): xs["a"].load()
def c(o: "Item | None"): o.load()
def d(o: Union[Item, None]): o.load()
def e(xs: Rows): xs[0].load()
def f(x: Maybe): x.load()
def g(o): typing.cast(Item, o).load()
def h(o): cast("Item", o).load()
def i(xs: Rows): x, *rest = xs; x.load()
def j(xs: Rows): (x := xs[0]).load()
def k(*xs: Item): xs[0].load()
def l(**xs: Item): xs["a"].load()
def m(make: Callable[[int], Item]): make(1).load()
def n(kind: type[Item]): kind().load()
def o(kind: type[Item]): kind.make().load()
def p(**options: typing.Any): options.load()
"#,
        )],
        &[
            ("Item::load", "a b c d e f g h i j k l m n o", ""),
            ("Item::make", "o", ""),
        ],
    );
}

#[test]
fn php_types_in_comments() {
    check(
        &[(
            "a.php",
            r#"<?php
class Item { function load() { return 1; } }
class Other { function load() { return 2; } }
class Shop {
    /** @var Item[] */
    private array $items;
    /** @var Item|null */
    private $one;
    /** @return Item[] */
    function all(): array { return $this->items; }
    /** @return ?Item */
    function first() { return $this->items[0]; }
    function a() { foreach ($this->items as $x) { $x->load(); } }
    function b() { $this->one->load(); }
    function c(Shop $s) { foreach ($s->all() as $x) { $x->load(); } }
    function d() { $this->first()->load(); }
    /** @param array<string, Item> $m by name */
    function e(array $m) { foreach ($m as $k => $x) { $x->load(); } }
    /** @param Collection<int, Item> $m */
    function f($m) { foreach ($m as $x) { $x->load(); } }
    /**
     * @param Other $x is wrong
     * @param \App\Item $y
     */
    function g(Item $x, $y) { $x->load(); $y->load(); }
    function h($o) { /** @var Item $x */ $x = $o->x; $x->load(); }
    function i(Item ...$m) { foreach ($m as $x) { $x->load(); } }
    /** @template T
      * @param T $x */
    function j($x) { $x->load(); }
}
"#,
        )],
        &[
            ("Item::load", "a b c d e f g h i", "j"),
            ("Other::load", "", "j"),
        ],
    );
}

#[test]
fn javascript_types_in_comments() {
    check(
        &[(
            "a.js",
            r#"export class Item { load() { return 1 } }
export class Other { load() { return 2 } }
/** @param {Item} x */
export function a(x) { x.load(); }
/** @param {Array.<Item>} [xs=[]] all of them */
export function b(xs) { for (const x of xs) x.load(); }
/** @param {Object<string, Item>} m */
export const c = (m) => { m.a.load(); };
/** @type {Item} */
const one = globalThis.item;
export function d() { one.load(); }
/** @returns {Promise<Item>} */
export async function late() { return globalThis.x; }
export async function e() { (await late()).load(); }
class Shop { /** @type {Item} */ it = null; f() { this.it.load(); } }
// @param {Item} x
export function g(x) { x.load(); }
"#,
        )],
        &[("Item::load", "a b c d e f", "g")],
    );
}

#[test]
fn ruby_hands_on_the_value_itself() {
    check(
        &[(
            "a.rb",
            r#"class Item
  def load; 1; end
end
class Other
  def load; 2; end
end
class Shop
  def initialize; @items = [Item.new]; end
  def a; Item.new.tap { |x| x.load }; end
  def b; for x in @items do x.load end; end
end
"#,
        )],
        &[("Item::load", "a b", "")],
    );
}

// ---- tuples, and functions that are handed over where a type tells what they get

#[test]
fn typescript_tuples_and_callbacks() {
    check(
        &[(
            "a.ts",
            r#"export class Item { load() { return 1 } }
type Cb = (x: Item, n: number) => void;
export function c8() { const f: Cb = (x) => x.load(); f(null as any, 1); }
"#,
        )],
        &[("Item::load", "f", "")],
    );
}

#[test]
fn python_tuples_and_callbacks() {
    check(
        &[(
            "a.py",
            r#"class Item:
    def load(self): return 1
class Other:
    def load(self): return 2
def a6(m: dict[str, tuple[int, Item]]):
    for k, (n, x) in m.items(): x.load()
def b7(xs: list[tuple[int, Item]]):
    for i, (n, x) in enumerate(xs):
        x.load()
"#,
        )],
        &[("Item::load", "a6 b7", "")],
    );
    check(
        &[(
            "b.py",
            r#"class Item:
    def load(self): return 1
class Other:
    def load(self): return 2
class Shop:
    def __init__(self):
        self.a, self.b = 1, Item()
        self.c, self.d = pair()
    def b1(self): self.b.load()
    def b2(self): self.d.load()
def pair() -> tuple[int, Item]: return 1, Item()
def two(): return 1, Item()
def b3():
    n, x = two()
    x.load()
def b4(names: list[str], items: list[Item]):
    for i, (n, x) in enumerate(zip(names, items)): x.load()
def b5():
    a, b = Item(), Item()
    a, b = b, a
    a.load()
def b6():
    xs = [(1, Item()), (2, Item())]
    for n, x in xs: x.load()
def b7(d: dict[tuple[int, int], Item]):
    for (a, b), x in d.items(): x.load()
def b8(x: Item, o):
    x.size, o.size = 1, 2
    x.load()
def b9(p: tuple[Item, Item]):
    for x in p: x.load()
"#,
        )],
        &[("Item::load", "b1 b2 b3 b4 b6 b7 b8 b9", "b5")],
    );
}

#[test]
fn csharp_tuples_and_callbacks() {
    check(
        &[(
            "a.cs",
            r#"using System; using System.Collections.Generic;
class Item { public int load() => 1; }
class Other { public int load() => 2; }
class Shop {
  void a1((int n, Item x) p) { p.x.load(); }
  void a2((int, Item) p) { p.Item2.load(); }
  void a3((int, Item) p) { var (n, x) = p; x.load(); }
  void a4(List<(int n, Item x)> ps) { foreach (var (n, x) in ps) x.load(); }
  void a5(List<(int n, Item x)> ps) { foreach (var p in ps) p.x.load(); }
  void a6(Tuple<int, Item> p) { p.Item2.load(); }
  void a7(Action<Item> f) { a7(x => x.load()); }
  void a8() { Action<Item> f = x => x.load(); }
  void a9() { Func<Item, int> f = x => x.load(); }
  void b1(KeyValuePair<string, Item> p) { p.Value.load(); }
}
"#,
        )],
        &[("Item::load", "a1 a2 a3 a4 a5 a6 a7 a8 a9 b1", "")],
    );
}

#[test]
fn kotlin_tuples_and_callbacks() {
    check(
        &[(
            "a.kt",
            r#"class Item { fun load() = 1 }
class Other { fun load() = 2 }
fun a1(p: Pair<Int, Item>) { p.second.load() }
fun a2(p: Pair<Int, Item>) { val (n, x) = p; x.load() }
fun a3(ps: List<Pair<Int, Item>>) { for ((n, x) in ps) x.load() }
fun a4(ps: List<Pair<Int, Item>>) { ps.forEach { (n, x) -> x.load() } }
fun a5(p: Pair<Item, Int>) { p.first.load() }
fun a6() { val f: (Item) -> Int = { it.load() } }
fun a7() { val f: (Item) -> Int = { x -> x.load() } }
fun run(f: (Item) -> Int) {}
fun a8() { run { it.load() } }
fun a9() { run { x -> x.load() } }
fun b1(e: Map.Entry<String, Item>) { e.value.load() }
fun with1(f: Item.() -> Unit) {}
fun b2() { with1 { load() } }
fun b3(x: Item) { with(x) { load() } }
fun b4(x: Item) { x.apply { load() } }
fun b5(x: Item) { x.run { load() } }
"#,
        )],
        &[(
            "Item::load",
            "a1 a2 a3 a4 a5 a6 a7 a8 a9 b1 b2 b3 b4 b5",
            "",
        )],
    );
}

#[test]
fn swift_tuples_and_callbacks() {
    check(
        &[(
            "a.swift",
            r#"class Item { func load() -> Int { 1 } }
class Other { func load() -> Int { 2 } }
func a1(p: (Int, Item)) { p.1.load() }
func a2(p: (Int, Item)) { let (n, x) = p; x.load() }
func a3(ps: [(Int, Item)]) { for (n, x) in ps { x.load() } }
func a4(p: (n: Int, x: Item)) { p.x.load() }
func a5() { let f: (Item) -> Int = { x in x.load() } }
func a6() { let f: (Item) -> Int = { $0.load() } }
func run(f: (Item) -> Int) {}
func a7() { run { $0.load() } }
func a8() { run { x in x.load() } }
func a9(ps: [(Int, Item)]) { ps.forEach { $0.1.load() } }
"#,
        )],
        &[("Item::load", "a1 a2 a3 a4 a5 a6 a7 a8 a9", "")],
    );
}

#[test]
fn cpp_tuples_and_callbacks() {
    check(
        &[(
            "a.cpp",
            r#"#include <tuple>
struct Item { int load() { return 1; } };
struct Other { int load() { return 2; } };
void a6(std::tuple<int, Item> p) { std::get<1>(p).load(); }
void a7(std::tuple<int, Item> p) { auto x = std::get<1>(p); x.load(); }
"#,
        )],
        &[("Item::load", "a6 a7", "")],
    );
}

#[test]
fn dart_tuples_and_callbacks() {
    check(
        &[(
            "a.dart",
            r#"class Item { int load() => 1; }
class Other { int load() => 2; }
void run(void Function(Item) f) {}
void a5() { run((x) => x.load()); }
void a6() { run((x) { x.load(); }); }
"#,
        )],
        &[("Item::load", "a5 a6", "")],
    );
    check(
        &[(
            "b.dart",
            r#"class Item { int load() => 1; }
class Other { int load() => 2; }
void b1(List<Item> xs) { xs.forEach((x) { x.load(); }); }
void b2(List<Item> xs) { xs.map((x) { return x.load(); }); }
void b3(Future<Item> f) { f.then((x) { x.load(); }); }
void b4(List<(int, Item)> xs) { for (final (n, x) in xs) { x.load(); } }
void b5(Map<String, Item> m) { m.forEach((k, x) { x.load(); }); }
"#,
        )],
        &[("Item::load", "b1 b2 b3 b5", "b4")],
    );
}

#[test]
fn scala_tuples_and_callbacks() {
    check(
        &[(
            "a.scala",
            r#"class Item { def load(): Int = 1 }
class Other { def load(): Int = 2 }
object U {
  def a1(p: (Int, Item)) = p._2.load()
  def a2(p: (Int, Item)) = { val (n, x) = p; x.load() }
  def a3(ps: List[(Int, Item)]) = for ((n, x) <- ps) x.load()
  def a4(ps: List[(Int, Item)]) = ps.map { case (n, x) => x.load() }
  def a5() = { val f: Item => Int = x => x.load() }
  def a6() = { val f: Item => Int = _.load() }
  def run(f: Item => Int) = 1
  def a7() = run(x => x.load())
  def a8() = run(_.load())
  def a9(ps: List[(Int, Item)]) = ps.map(_._2.load())
}
"#,
        )],
        &[("Item::load", "a1 a2 a3 a4 a5 a6 a7 a8 a9", "")],
    );
}

#[test]
fn java_tuples_and_callbacks() {
    check(
        &[(
            "a.java",
            r#"import java.util.*; import java.util.function.*;
class Item { int load() { return 1; } }
class Other { int load() { return 2; } }
interface Cb { void on(Item x); }
class A {
  void a1() { Consumer<Item> f = x -> x.load(); }
  void a2() { Function<Item, Integer> f = x -> x.load(); }
  void a3() { Cb f = x -> x.load(); }
  void run(Cb f) {}
  void a4() { run(x -> x.load()); }
  void each(Consumer<Item> f) {}
  void a5() { each(x -> x.load()); }
  void a6(Map.Entry<String, Item> e) { e.getValue().load(); }
  void a7(Map<String, Item> m) { for (Map.Entry<String, Item> e : m.entrySet()) e.getValue().load(); }
  void a8(Map<String, Item> m) { for (var e : m.entrySet()) e.getValue().load(); }
  void a9() { Consumer<Item> f = Item::load; }
  void b1() { each(Item::load); }
  void b2(Map<String, Item> m) { m.entrySet().stream().map(e -> e.getValue().load()); }
}
"#,
        )],
        &[("Item::load", "a1 a2 a3 a4 a5 a6 a7 a8 a9 b1 b2", "")],
    );
}

#[test]
fn ruby_tuples_and_callbacks() {
    check(
        &[(
            "a.rb",
            r#"class Item
  def load; 1; end
end
class Other
  def load; 2; end
end
class Shop
  def initialize; @items = [Item.new]; end
  def a1; @items.map(&:load); end
  def a2; @items.select { |x| x }.each(&:load); end
  def a3; xs = [Item.new]; xs.sum(&:load); end
  def a4; Item.new.then(&:load); end
  def a5; @items.each_with_index { |x, i| x.load }; end
  def a6; @items.first&.load; end
  def a7; n, x = 1, Item.new; x.load; end
end
"#,
        )],
        &[("Item::load", "a1 a2 a3 a4 a5 a6 a7", "")],
    );
}

#[test]
fn go_tuples_and_callbacks() {
    check(
        &[(
            "a.go",
            r#"package m
type Item struct{}
type Other struct{}
func (i *Item) load() int { return 1 }
func (i *Other) load() int { return 2 }
type Cb func(x *Item)
func two() (int, *Item) { return 1, nil }
func run(f func(*Item)) {}
func a1() { _, x := two(); x.load() }
func a2(m map[string]*Item) { if x, ok := m["a"]; ok { x.load() } }
func a3(m map[string]*Item) { for _, x := range m { x.load() } }
func a4(c chan *Item) { x := <-c; x.load() }
func a5(c chan *Item) { for x := range c { x.load() } }
func a6(c chan *Item) { select { case x := <-c: x.load() } }
func a7(o any) { if x, ok := o.(*Item); ok { x.load() } }
func a8(o any) { switch x := o.(type) { case *Item: x.load() } }
func a9(xs [3]*Item) { xs[0].load() }
func b1() { f := func() *Item { return nil }; f().load() }
func b2(xs [][]*Item) { for _, r := range xs { for _, x := range r { x.load() } } }
"#,
        )],
        &[("Item::load", "a1 a2 a3 a4 a5 a6 a7 a8 a9 b1 b2", "")],
    );
}

#[test]
fn php_tuples_and_callbacks() {
    check(
        &[(
            "a.php",
            r#"<?php
class Item { function load() { return 1; } }
class Other { function load() { return 2; } }
class Shop {
  /** @return array{int, Item} */
  function pair() { return [1, new Item]; }
  function a1() { [$n, $x] = $this->pair(); $x->load(); }
  function a2() { [$n, $x] = [1, new Item]; $x->load(); }
  /** @param array{n: int, x: Item} $p */
  function a3($p) { $p['x']->load(); }
  /** @param list<array{int, Item}> $ps */
  function a4($ps) { foreach ($ps as [$n, $x]) $x->load(); }
  function a5() { $f = fn(Item $x) => $x->load(); }
  function a6() { $x = $this->pair()[1]; $x->load(); }
}
"#,
        )],
        &[("Item::load", "a1 a2 a3 a4 a5 a6", "")],
    );
}

#[test]
fn tuples_of_other_files() {
    check(
        &[
            (
                "m.py",
                r#"class Item:
    def load(self): return 1
class Other:
    def load(self): return 2
def pair() -> tuple[int, Item]: return 1, Item()
def pairs() -> list[tuple[int, Item]]: return []
class Shop:
    both: tuple[int, Item]
    def all(self) -> dict[str, tuple[int, Item]]: return {}
"#,
            ),
            (
                "u.py",
                r#"from m import pair, pairs, Shop
def c1():
    n, x = pair()
    x.load()
def c2():
    for n, x in pairs(): x.load()
def c3(s: Shop): s.both[1].load()
def c4(s: Shop):
    for k, (n, x) in s.all().items(): x.load()
def c5(): return [x.load() for n, x in pairs()]
def c6(): pair()[1].load()
"#,
            ),
        ],
        &[("Item::load", "c1 c2 c3 c4 c5 c6", "")],
    );
}

/// The part, the class and the function that is meant, and none of another.
#[test]
fn a_part_or_a_callback_is_that_of_no_other_type() {
    check(
        &[(
            "a.ts",
            r#"export class Item { load() { return 1 } }
export class Other { load() { return 2 } }
class Shop { run(cb: (x: Item) => void) {} both: [Other, Item] = null as any }
class Bar { run(cb: (x: Other) => void) {} }
export function a(s: Shop) { s.run(x => x.load()); }
export function b(s: Bar) { s.run(x => x.load()); }
export function c(s: any) { s.run(x => x.load()); }
export function d(s: Shop) { s.both[0].load(); }
export function e(s: Shop) { s.both[1].load(); }
export function f(s: Shop) { const [x, y] = s.both; x.load(); }
function each(cb: (x: Item) => void) {}
export function g(each: any) { each(x => x.load()); }
const some = (n: number, cb: (x: Item) => void) => {};
export function h() { some(1, x => x.load()); }
"#,
        )],
        &[
            ("Item::load", "a e h", "c g"),
            ("Other::load", "b d f", "c g"),
        ],
    );
    check(
        &[(
            "a.java",
            r#"import java.util.function.*;
class Item { int load() { return 1; } }
class Other { int load() { return 2; } }
class Pair<A, B> { A first; B second; int size() { return 2; } }
class A {
  void run(Consumer<Item> f) {}
  void run(Function<Other, Integer> f) {}
  void a() { run(x -> x.load()); }
  void b() { BiFunction<Item, Other, Integer> f = (x, y) -> y.load(); }
  void c() { Supplier<Item> f = () -> new Item(); f.get().load(); }
  void d(Pair<Item, Other> p) { p.first.load(); }
  void e(Pair<Item, Other> p) { p.size(); }
}
"#,
        )],
        &[
            ("Item::load", "c d", "a"),
            ("Other::load", "b", "a"),
            ("Pair::size", "e", ""),
        ],
    );
    check(
        &[(
            "a.py",
            r#"class Item:
    def load(self): return 1
class Other:
    def load(self): return 2
def a(p: tuple[Item, Other]): p[0].load()
def b(p: tuple[Item, Other]): p[1].load()
def c(ps: list[tuple[Item, Other]]):
    for x, y in ps: y.load()
def d(ps: list[tuple[Item, Other]]):
    for p in ps: p[0].load()
def e(p: tuple[Item, Other], i: int): p[i].load()
def f(x: Item):
    x, y = Other(), x
    y.load()
"#,
        )],
        &[("Item::load", "a d f", "e"), ("Other::load", "b c", "e")],
    );
}

#[test]
fn rust_tuples_and_callbacks() {
    check(
        &[(
            "src/lib.rs",
            r##"use std::collections::{HashMap, BTreeMap};
use std::sync::mpsc;
pub struct Item { pub size: usize }
pub struct Other;
impl Item { pub fn load(&self) -> usize { self.size } }
impl Other { pub fn load(&self) -> usize { 1 } }
type Cb = Box<dyn Fn(&Item) -> usize>;
type Rows = Vec<(usize, Item)>;
fn run(f: impl Fn(&Item) -> usize) {}
fn run2<F: Fn(&Item) -> usize>(f: F) {}
fn run3<F>(f: F) where F: FnMut(usize, &Item) -> usize {}
fn pair() -> (usize, Item) { todo!() }
fn a1(p: (usize, Item)) { p.1.load(); }
fn a2(p: (usize, Item)) { let (n, x) = p; x.load(); }
fn a3(ps: Vec<(usize, Item)>) { for (n, x) in ps { x.load(); } }
fn a4(ps: &[(usize, Item)]) { ps.iter().map(|(n, x)| x.load()); }
fn a5(ps: &Rows) { ps.iter().for_each(|p| { p.1.load(); }); }
fn a6() { let (n, x) = pair(); x.load(); }
fn a7() { pair().1.load(); }
fn a8() { run(|x| x.load()); }
fn a9() { run2(|x| x.load()); }
fn b1() { run3(|n, x| x.load()); }
fn b2() { let f: Cb = Box::new(|x| x.load()); }
fn b3(m: HashMap<String, (usize, Item)>) { for (k, (n, x)) in &m { x.load(); } }
fn b4(m: BTreeMap<String, Item>) { for (i, (k, x)) in m.iter().enumerate() { x.load(); } }
fn b5(xs: Vec<Item>) { for (i, x) in xs.iter().enumerate() { x.load(); } }
fn b6(xs: Vec<Item>, ys: Vec<Other>) { for (x, y) in xs.iter().zip(ys.iter()) { x.load(); } }
fn b7(rx: mpsc::Receiver<Item>) { while let Ok(x) = rx.recv() { x.load(); } }
fn b8(p: Option<(usize, Item)>) { if let Some((n, x)) = p { x.load(); } }
fn b9(p: Result<Item, String>) { match p { Ok(x) => { x.load(); } Err(_) => {} } }
fn c1() { let x = (1, Item { size: 1 }); x.1.load(); }
fn c2() { let (n, x) = (1, Item { size: 1 }); x.load(); }
fn c3(xs: Vec<Item>) { xs.iter().fold(0, |s, x| s + x.load()); }
fn c4(xs: Vec<Item>) { xs.iter().max_by_key(|x| x.load()).unwrap().load(); }
fn c5(xs: Vec<Item>) { let mut it = xs.iter(); while let Some(x) = it.next() { x.load(); } }
fn c6(xs: Vec<Item>) { let mut it = xs.iter().peekable(); it.peek().unwrap().load(); }
fn c7(xs: Vec<Item>) { xs.windows(2).for_each(|w| { w[0].load(); }); }
fn c8(xs: Vec<Item>) { for c in xs.chunks(2) { for x in c { x.load(); } } }
fn c9(xs: Vec<Vec<Item>>) { xs.iter().flatten().for_each(|x| { x.load(); }); }
fn d1(m: HashMap<String, Item>) { m.values().for_each(|x| { x.load(); }); }
fn d2(m: &mut HashMap<String, Item>) { m.entry("a".into()).or_insert(Item { size: 1 }).load(); }
fn d3(m: HashMap<String, Item>) { let Some(x) = m.get("a") else { return }; x.load(); }
fn d4(m: HashMap<String, Item>) { m["a"].load(); }
fn d5(x: Item) { let f = |y: &Item| y.load(); f(&x); }
fn d6(x: Item) { let x = &x; let y = x; y.load(); }
fn d7(xs: [Item; 3]) { let [a, b, c] = xs; b.load(); }
fn d8(xs: &[Item]) { if let [first, ..] = xs { first.load(); } }
fn d9(xs: Vec<Item>) { let (a, b): (Vec<Item>, Vec<Item>) = xs.into_iter().partition(|x| x.load() > 1); a[0].load(); }
fn e1(xs: Vec<Item>) { let v: Vec<&Item> = xs.iter().collect(); v[0].load(); }
fn e2(xs: Vec<Item>) { let v = xs.iter().collect::<Vec<_>>(); v[0].load(); }
fn e3(xs: Vec<Option<Item>>) { xs.iter().flatten().map(|x| x.load()); xs[0].as_ref().unwrap().load(); }
fn e4(xs: Vec<Item>) { xs.iter().filter(|x| x.load() > 1).map(|x| x.load()).sum::<usize>(); }
fn e5(xs: Vec<Item>) { xs.iter().find(|x| x.size > 1).map(|x| x.load()); }
fn e6(x: std::borrow::Cow<'_, Item>) { x.load(); }
fn e7(x: &dyn AsRef<Item>) { x.as_ref().load(); }
"##,
        )],
        &[("Item::load", "a1 a2 a3 a4 a5 a6 a7 a8 a9 b1 b2 b3 b4 b5 b6 b7 b8 b9 c1 c2 c3 c4 c5 c6 c7 c8 c9 d1 d2 d3 d4 d5 d6 d7 d8 d9 e1 e2 e3 e4 e5 e6 e7", "")],
    );
}

#[test]
fn rust_callbacks_and_aliases_of_other_files() {
    check(
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/lib.rs", "pub mod shop;\npub mod uses;\n"),
            (
                "src/shop.rs",
                r##"pub struct Item { pub size: usize }
pub struct Other;
impl Item { pub fn load(&self) -> usize { self.size } }
impl Other { pub fn load(&self) -> usize { 1 } }
pub type Cb = Box<dyn Fn(&Item) -> usize + Send>;
pub type Rows = Vec<(usize, Item)>;
pub type Loop = Pool;
pub type Pool = Loop;
pub struct Shop { pub on: Cb, pub off: Option<Box<dyn Fn(&Other, &Item)>>, pub make: fn(usize) -> Item }
impl Shop {
    pub fn new(cb: impl Fn(&Item)) -> Self { todo!() }
    pub fn run<F>(&self, n: usize, f: F) where F: Fn(&Item) {}
    pub fn map<T>(&self, f: impl Fn(&Other) -> T) -> T { todo!() }
    pub fn set(&mut self, cb: Cb) {}
    pub fn with<R>(&self, f: &dyn Fn(&mut Item) -> R) -> R { todo!() }
}
pub trait Each { fn each(&self, f: &mut dyn FnMut(&Item)); }
pub fn each(xs: &[Item], f: impl for<'a> FnMut(&'a Item)) {}
pub fn make() -> impl Fn(usize) -> Item { |n| Item { size: n } }
pub struct Pool2<F: Fn(Item)> { f: F }
impl<F: Fn(Item)> Pool2<F> { pub fn new(f: F) -> Self { Self { f } } }
"##,
            ),
            (
                "src/uses.rs",
                r##"use crate::shop::{self, each, make, Cb, Each, Item, Loop, Other, Pool2, Rows, Shop};
fn a1(s: &Shop) { s.run(1, |x| { x.load(); }); }
fn a2(s: &mut Shop) { s.set(Box::new(|x| x.load())); }
fn a3() { each(&[], |x| { x.load(); }); }
fn a4() { shop::each(&[], |x| { x.load(); }); }
fn a5() { Shop::new(|x| { x.load(); }); }
fn a6() { let s = Shop { on: Box::new(|x| x.load()), off: None, make: |n| Item { size: n } }; }
fn a7(s: &mut Shop) { s.on = Box::new(|x| x.load()); }
fn a8(s: &Shop) { (s.make)(1).load(); }
fn a9() { make()(1).load(); }
fn b1() { let f = make(); f(1).load(); }
fn b2(rows: &Rows) { rows.iter().for_each(|r| { r.1.load(); }); }
fn b3(rows: &Rows) { for (n, x) in rows { x.load(); } }
fn b4(e: &dyn Each) { e.each(&mut |x| { x.load(); }); }
fn b5(s: &Shop) { s.with(&|x| x.load()); }
fn b6() { Pool2::new(|x| { x.load(); }); }
fn b7(xs: Vec<Item>) { let get = |i: usize| &xs[i]; get(0).load(); }
fn b8() -> impl Fn(&Item) -> usize { |x| x.load() }
fn b9() -> Cb { Box::new(move |x| x.load()) }
fn c1(each: impl Fn(Box<dyn Fn(&Item)>)) { each(Box::new(|x| { x.load(); })); }
fn c2(x: &dyn AsRef<Item>) { x.as_ref().load(); }
fn c3(x: impl Into<Item>) { x.into().load(); }
fn c4(s: &mut Shop) { s.off = Some(Box::new(|o, x| { x.load(); })); }
fn d1(s: &Shop) { s.map(|x| x.load()); }
fn d2(s: &mut Shop) { s.off = Some(Box::new(|x, i| { x.load(); })); }
fn d3(each: impl Fn(Box<dyn Fn(&Other)>)) { each(Box::new(|x| { x.load(); })); }
fn d4(l: Loop) { l.load(); }
fn d5(xs: Vec<Other>) { let make = |i: usize| &xs[i]; make(0).load(); }
"##,
            ),
        ],
        &[
            (
                "Item::load",
                "a1 a2 a3 a4 a5 a6 a7 a8 a9 b1 b2 b3 b4 b5 b6 b7 b8 b9 c1 c2 c3 c4",
                "",
            ),
            ("Other::load", "d1 d2 d3 d5", ""),
        ],
    );
}

/// `T` is no struct of that name, and `Some` in a pattern no variable.
#[test]
fn rust_callbacks_of_a_type_parameter() {
    check(
        &[(
            "src/lib.rs",
            r##"pub struct Item;
impl Item { pub fn load(&self) {} }
pub struct T;
pub struct Other;
impl Other { pub fn load(&self) {} }
pub struct Set<T> { all: Vec<T> }
impl<T> Set<T> {
    pub fn each<F: FnMut(&mut T)>(&mut self, f: F) {}
    pub fn both<U>(&mut self, f: impl Fn(&Item, U)) {}
    pub fn four(&self, f: fn(Other, u8, (u8, Item, Other), &Item)) {}
}
fn a(s: &mut Set<Item>) { s.each(|x| x.load()); }
fn b(s: &mut Set<Item>) { s.both(|x, y| x.load()); }
fn c(s: &mut Set<Item>) { s.both(|x, y| y.load()); }
fn d(o: Option<Item>) {
    let same = match o { Some(x) => Some(x), None => None };
    if let Some(x) = same.as_ref() { x.load(); }
}
fn e(s: &Set<Item>) { s.four(|_, _, _, x| x.load()); }
fn f(s: &Set<Item>) { s.four(|_, _, (_, x, _), _| x.load()); }
fn g(s: &Set<Item>) { s.four(|_, _, (_, .., x), _| x.load()); }
fn h(xs: Vec<Item>) { xs.iter().fold(0, |_, x| { x.load(); 0 }); }
fn i(xs: Vec<(u8, Item, Other)>) { for (_, _, x) in xs { x.load(); } }
fn j(xs: Vec<(u8, Item, Other)>) { for (_, x, ..) in xs { x.load(); } }
"##,
        )],
        &[
            ("Item::load", "b d e f h j", "a c"),
            ("Other::load", "g i", "a c"),
        ],
    );
}

/// It once ended the whole index with a stack overflow.
#[test]
fn rust_aliases_of_each_other() {
    check(
        &[(
            "src/lib.rs",
            r##"pub struct Item;
impl Item { pub fn load(&self) {} }
pub type Loop = Pool;
pub type Pool = Loop;
pub type Many<T> = Few<T>;
pub type Few<T> = Many<T>;
type Outer = Vec<Inner>;
type Inner = Option<Outer>;
fn a(l: Loop, v: Vec<Loop>, m: Many<Item>, n: Outer) {
    l.load();
    v[0].load();
    m[0].load();
    n[0].unwrap()[0].load();
    Loop::new().load();
    l.on.load();
    l.make().load();
}
fn b(i: Item) { i.load(); }
"##,
        )],
        &[("Item::load", "b", "a")],
    );
}

/// `[, box]` and `(_, box)`: what is left out counts.
#[test]
fn parts_that_are_left_out() {
    check(
        &[(
            "a.ts",
            r#"export class Item { load() { return 1 } }
export class Other { load() { return 2 } }
function p(): [Other, Item, Other] { return null as any }
function run(cb: (a: Other, b: Item) => void) {}
export function a() { const [, x] = p(); x.load(); }
export function b() { run((_, x) => x.load()); }
export function c() { const [, x, y] = p(); y.load(); }
export function d(m: Map<Other, Item>) { for (const [, x] of m) x.load(); }
export function e([, x]: [Other, Item]) { x.load(); }
"#,
        )],
        &[("Item::load", "a b d e", ""), ("Other::load", "c", "")],
    );
    check(
        &[(
            "a.kt",
            r#"class Item { fun load() = 1 }
class Other { fun load() = 2 }
fun p(): Triple<Other, Item, Other> = TODO()
fun run(cb: (Other, Item) -> Unit) {}
fun a() { val (_, x) = p(); x.load() }
fun b() { run { _, x -> x.load() } }
fun c() { val (_, _, x) = p(); x.load() }
fun d(m: Map<Other, Item>) { for ((_, x) in m) x.load() }
"#,
        )],
        &[("Item::load", "a b d", ""), ("Other::load", "c", "")],
    );
    check(
        &[(
            "a.swift",
            r#"class Item { func load() -> Int { 1 } }
class Other { func load() -> Int { 2 } }
func p() -> (Other, Item, Other) { fatalError() }
func run(_ cb: (Other, Item) -> Void) {}
func a() { let (_, x, _) = p(); x.load() }
func b() { run { _, x in x.load() } }
func c() { let (_, _, x) = p(); x.load() }
func d(m: [Other: Item]) { for (_, x) in m { x.load() } }
"#,
        )],
        &[("Item::load", "a b d", ""), ("Other::load", "c", "")],
    );
    check(
        &[(
            "a.scala",
            r#"class Item { def load() = 1 }
class Other { def load() = 2 }
object S {
def run(f: (Other, Item) => Unit) = {}
def one(f: Item => Unit) = {}
def b() = { run((_, x) => x.load()) }
def c() = { run((n, x) => x.load()) }
def d() = { run { (n, x) => x.load() } }
def e() = { one(x => x.load()) }
def f() = { run((_, x) => { x.load() }) }
def g() = { one(_.load()) }
def h(xs: List[Item]) = { xs.foldLeft(0)((_, x) => x.load()) }
def j(o: Int) = { run((n: Other, x: Item) => x.load()) }
def k(xs: List[Other]) = { xs.foldLeft(0)((_, x) => x.load()) }
def l(xs: List[Other]) = { xs.foldRight(new Item)((x, y) => { x.load(); y }) }
def i(m: Map[Other, Item]) = { m.foreach { case (_, x) => x.load() } }
}
"#,
        )],
        &[
            ("Item::load", "b c d e f g h i j", ""),
            ("Other::load", "k l", ""),
        ],
    );
    check(
        &[(
            "a.go",
            r#"package a
type Item struct{}
func (Item) load() {}
type Other struct{}
func (Other) load() {}
func p() (Other, Item, Other) { return Other{}, Item{}, Other{} }
func a() { _, x, _ := p(); x.load() }
func c() { _, _, x := p(); x.load() }
func d(m map[Other]Item) { for _, x := range m { x.load() } }
"#,
        )],
        &[("Item::load", "a d", ""), ("Other::load", "c", "")],
    );
    check(
        &[(
            "a.dart",
            r#"class Item { int load() => 1; }
class Other { int load() => 2; }
(Other, Item, Other) p() => throw 1;
void run(void Function(Other, Item) f) {}
void a() { var (_, x, _) = p(); x.load(); }
void b() { run((_, x) => x.load()); }
void c() { var (_, _, x) = p(); x.load(); }
"#,
        )],
        &[("Item::load", "a b", ""), ("Other::load", "c", "")],
    );
    check(
        &[(
            "a.php",
            r#"<?php class Item { function load() {} } class Other { function load() {} }
/** @return array{Other, Item, Other} */ function p() {}
function a() { [, $x] = p(); $x->load(); }
function c() { [, , $x] = p(); $x->load(); }
function e() { list(, $x) = p(); $x->load(); }
"#,
        )],
        &[("Item::load", "a e", ""), ("Other::load", "c", "")],
    );
    check(
        &[(
            "a.cs",
            r#"using System;
class Item { public int Load() => 1; }
class Other { public int Load() => 2; }
class S { (Other, Item, Other) P() => default; void Run(Action<Other, Item> f) {}
void A() { var (_, x, _) = P(); x.Load(); }
void B() { Run((_, x) => x.Load()); }
void C() { var (_, _, x) = P(); x.Load(); } }
"#,
        )],
        &[("Item::Load", "A B", ""), ("Other::Load", "C", "")],
    );
}
