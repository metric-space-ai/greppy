//! Which of several definitions of one name a file means, by its imports and
//! by what it is part of: a package, or a folder where the folder is the unit.
//! Python, JavaScript, TypeScript and Rust have rules of their own.

use std::cell::RefCell;
use std::collections::HashSet;

use greppy_parser::imports::{Imports, Row};
use greppy_parser::visible::{go_package, has_packages};

use super::{modules, resolution_language_family, GraphIndex, Map, NodeLite};

/// How many files deep an `#include` is followed.
const MAX_INCLUDES: usize = 2_000;
/// With more methods of one name, as `String()`, who implements an interface
/// says nothing any more.
const MAX_IMPLEMENTERS: usize = 256;

#[derive(Default)]
pub(super) struct Visible {
    by_file: Map<String, Imports>,
    /// Files by their name without the folder, for `#include "lib/a.h"`.
    by_name: Map<String, Vec<String>>,
    /// The name of the Go module that the project is.
    go_module: Option<String>,
}

impl Visible {
    pub(super) fn new(
        by_file: Map<String, Imports>,
        files: &HashSet<String>,
        root: Option<&std::path::Path>,
    ) -> Self {
        let mut by_name: Map<String, Vec<String>> = Map::default();
        for file in files.iter().filter(|file| is_c(file)) {
            let name = file.rsplit('/').next().unwrap_or(file);
            by_name.entry(name.into()).or_default().push(file.clone());
        }
        let go = files.iter().any(|file| file.ends_with(".go"));
        let module = root.filter(|_| go).and_then(|root| {
            let text = std::fs::read_to_string(root.join("go.mod")).ok()?;
            let line = text.lines().find_map(|line| line.strip_prefix("module "))?;
            Some(line.trim().trim_matches('"').to_string())
        });
        Self {
            by_file,
            by_name,
            go_module: module,
        }
    }

    fn rows(&self, file: &str) -> &[Row] {
        self.by_file.get(file).map_or(&[], |own| &own.imports)
    }

    pub(super) fn package(&self, file: &str) -> &str {
        self.by_file.get(file).map_or("", |own| &own.package)
    }

    /// `Box` for `X`, after `using X = P.Box`.
    pub(super) fn name_there<'a>(&'a self, file: &str, name: &'a str) -> &'a str {
        let rows = self.rows(file).iter();
        let mut rows = rows.filter(|row| row[0] == name && row[2] != "*" && !row[2].is_empty());
        rows.next().map_or(name, |row| &row[2])
    }

    /// `import static p.Box.half`, `import static p.Box.*`, `using static P.Box`
    pub(super) fn imports_member(&self, file: &str, owner: &str, name: &str) -> bool {
        self.rows(file).iter().any(|[local, module, _]| {
            let last = module.rsplit(['.', '\\', ' ']).next();
            (local == name || local == "*") && last == Some(owner)
        })
    }

    /// The folder of a Go package of this project.
    fn go_folder<'a>(&self, path: &'a str) -> Option<&'a str> {
        let rest = path.strip_prefix(self.go_module.as_deref()?)?;
        let inside = rest.is_empty() || rest.starts_with('/');
        inside.then(|| rest.trim_start_matches('/'))
    }

    /// The files that `file` includes, and those that they include.
    fn included(&self, file: &str) -> HashSet<String> {
        let mut found = HashSet::new();
        let mut open = vec![file.to_string()];
        while let Some(from) = open.pop() {
            for [_, path, _] in self.rows(&from) {
                let near = modules::relative(modules::folder(&from), path);
                let name = path.rsplit('/').next().unwrap_or(path);
                let files = self.by_name.get(name).map_or(&[][..], Vec::as_slice);
                let near = files.iter().find(|file| Some(*file) == near.as_ref());
                let ends = |file: &&String| {
                    let start = file.strip_suffix(path.trim_start_matches("../"));
                    start.is_some_and(|start| start.is_empty() || start.ends_with('/'))
                };
                let mut far = files.iter().filter(ends);
                let one = near.or_else(|| far.next().filter(|_| far.next().is_none()));
                if let Some(one) = one {
                    if found.len() < MAX_INCLUDES && found.insert(one.clone()) {
                        open.push(one.clone());
                    }
                }
            }
        }
        found
    }
}

pub(super) fn is_c(file: &str) -> bool {
    matches!(
        resolution_language_family(file),
        "c" | "objc" | "cuda" | "glsl"
    )
}

/// `p/a` of `p/a.zig`, and of `p.a` where a module is written with dots.
fn module_path(language: &str, module: &str) -> String {
    let module = module.rsplit(':').next().unwrap_or(module);
    if matches!(language, "lua" | "d") && !module.contains('/') {
        return module.replace('.', "/");
    }
    without_extension(module).to_string()
}

fn without_extension(path: &str) -> &str {
    match path.rsplit_once('.') {
        Some((stem, end)) if !end.contains('/') && !stem.is_empty() && !stem.ends_with('/') => stem,
        _ => path,
    }
}

/// How many parts two paths have in common at their end. `BoxItem` is
/// `box_item`.
fn common_end(a: &str, b: &str) -> usize {
    let same = |(a, b): &(&str, &str)| {
        let letters = |text: &str| {
            let letters = text.chars().filter(|c| !matches!(c, '_' | '-'));
            letters.flat_map(char::to_lowercase).collect::<String>()
        };
        a == b || letters(a) == letters(b)
    };
    a.rsplit('/').zip(b.rsplit('/')).take_while(same).count()
}

fn common_start(a: &str, b: &str) -> usize {
    a.split('/')
        .zip(b.split('/'))
        .take_while(|(a, b)| a == b)
        .count()
}

/// Whether `package` holds the module or type `module`: `p` does `p.Box`.
fn holds(package: &str, module: &str) -> bool {
    let rest = module.strip_prefix(package);
    !package.is_empty() && rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        || package.is_empty() && !module.contains('.')
}

impl GraphIndex {
    /// Of `candidates`, all called `name` and none of them in `file`, those
    /// that `file` can mean. All of them, if nothing tells; none, if it says
    /// that the name is from elsewhere.
    pub(super) fn visible<'a>(
        &self,
        file: &str,
        name: &str,
        mut candidates: Vec<&'a NodeLite>,
    ) -> Vec<&'a NodeLite> {
        candidates.retain(|node| !node.is_local);
        let language = resolution_language_family(file);
        if candidates.is_empty() || matches!(language, "python" | "javascript" | "rust") {
            return candidates;
        }
        if has_packages(language) {
            return self.visible_in_package(language, file, name, candidates);
        }
        let folder = modules::folder(file);
        let here = |node: &&NodeLite| modules::folder(&node.file_path) == folder;
        if language == "hcl" {
            return candidates.into_iter().filter(here).collect();
        }
        if candidates.len() < 2 {
            return candidates;
        }
        let rows = self.visible.rows(file);
        let paths: Vec<_> = rows
            .iter()
            .map(|row| module_path(language, &row[1]))
            .collect();
        let exact: HashSet<_> = paths
            .iter()
            .filter_map(|path| modules::relative(folder, path))
            .collect();
        let named = |node: &&NodeLite| exact.contains(without_extension(&node.file_path));
        let reached = match is_c(file) {
            true => self.reached(file, &candidates),
            false => Vec::new(),
        };
        if language != "go" && candidates.iter().any(&named) {
            // `#import "Box.h"` is not the `Box.m` beside it.
            let mut both = reached;
            both.retain(&named);
            if both.is_empty() {
                both = candidates.into_iter().filter(named).collect();
            }
            return nearest(file, both);
        }
        if !reached.is_empty() {
            return nearest(file, reached);
        }
        let by_folder = matches!(language, "go" | "swift" | "r" | "protobuf") || is_c(file);
        if by_folder && candidates.iter().any(here) {
            return candidates.into_iter().filter(here).collect();
        }
        if language == "go" {
            let folders = rows
                .iter()
                .filter_map(|row| self.visible.go_folder(&row[1]));
            let folders: HashSet<_> = folders.collect();
            let imported = |node: &&NodeLite| folders.contains(modules::folder(&node.file_path));
            if candidates.iter().any(imported) {
                return candidates.into_iter().filter(imported).collect();
            }
        }
        let fits: Vec<usize> = candidates
            .iter()
            .map(|node| {
                let own = match language {
                    "go" => modules::folder(&node.file_path),
                    _ => without_extension(&node.file_path),
                };
                let fits = paths.iter().map(|path| common_end(path, own));
                fits.max().unwrap_or(0)
            })
            .collect();
        let most = fits.iter().copied().max().unwrap_or(0);
        if most > 0 {
            let fitting = candidates.into_iter().zip(fits);
            let fitting = fitting.filter(|(_, fit)| *fit == most);
            return nearest(file, fitting.map(|(node, _)| node).collect());
        }
        // One module of Swift has many folders, and so has a package of R.
        if matches!(language, "swift" | "r") {
            return nearest(file, candidates);
        }
        candidates
    }

    /// Whether `file` says of which package its `name` is.
    pub(super) fn names_a_package(&self, file: &str, name: &str) -> bool {
        has_packages(resolution_language_family(file))
            && self.visible.rows(file).iter().any(|row| row[0] == name)
    }

    /// The definition that `import a.Item` means: the one of the package `a`,
    /// or in the type `a.Item` for `import static a.Item.run`.
    pub(super) fn imported_from_package(&self, file: &str, name: &str) -> Option<i64> {
        let row = self.visible.rows(file).iter().find(|row| row[0] == name)?;
        let (module, there) = (&row[1], &row[2]);
        let language = resolution_language_family(file);
        let nodes = self.defs_named(&greppy_resolver::IMPORTABLE_LABELS, there);
        let mut nodes = nodes.into_iter().filter(|node| {
            node.family == language && self.visible.package(&node.file_path) == module
        });
        if let Some(only) = nodes.next() {
            return nodes.next().is_none().then_some(only.id);
        }
        let (package, owner) = module.rsplit_once('.')?;
        let owners = self.defs_named(&super::TYPE_LABELS, owner).into_iter();
        let mut members = owners
            .filter(|node| node.family == language)
            .filter(|node| self.visible.package(&node.file_path) == package)
            .filter_map(|node| {
                let member = self.by_qname(&format!("{}::{owner}::{there}", node.file_path));
                member.or_else(|| {
                    let mut nested = self.defs_named(&super::TYPE_LABELS, there).into_iter();
                    nested.find(|nested| nested.file_path == node.file_path)
                })
            });
        let only = members.next()?;
        members.next().is_none().then_some(only.id)
    }

    fn visible_in_package<'a>(
        &self,
        language: &str,
        file: &str,
        name: &str,
        candidates: Vec<&'a NodeLite>,
    ) -> Vec<&'a NodeLite> {
        let rows = self.visible.rows(file);
        let there = self.visible.name_there(file, name);
        let of = |node: &NodeLite| self.visible.package(&node.file_path);
        let mut imported = rows
            .iter()
            .filter(|row| row[2] == there && (row[0] == name || row[0] == there))
            .peekable();
        if imported.peek().is_some() {
            let modules: Vec<_> = imported.map(|row| row[1].as_str()).collect();
            let from = |node: &&NodeLite| modules.iter().any(|module| holds(of(node), module));
            return nearest(file, candidates.into_iter().filter(from).collect());
        }
        if candidates.len() < 2 {
            return candidates;
        }
        // Its own package; in C# also those around it.
        let mut package = Some(self.visible.package(file));
        while let Some(own) = package {
            if candidates.iter().any(|node| of(node) == own) {
                let same = candidates.into_iter().filter(|node| of(node) == own);
                return nearest(file, same.collect());
            }
            package = match own.rsplit_once('.') {
                Some((around, _)) if language == "csharp" => Some(around),
                _ => None,
            };
        }
        let starred = |node: &&NodeLite| {
            let mut stars = rows.iter().filter(|row| row[0] == "*");
            stars.any(|row| holds(of(node), &row[1]))
        };
        if candidates.iter().any(starred) {
            return nearest(file, candidates.into_iter().filter(starred).collect());
        }
        candidates
    }

    /// Of `nodes` those in the module that `file` calls `local`; its own name
    /// is `module`.
    pub(super) fn in_module<'a>(
        &self,
        file: &str,
        local: &str,
        module: &str,
        mut nodes: Vec<&'a NodeLite>,
    ) -> Vec<&'a NodeLite> {
        let paths: Vec<_> = self
            .visible
            .rows(file)
            .iter()
            .filter(|row| row[0] == local || go_package(&row[1]) == module)
            .map(|row| &*row[1])
            .collect();
        let folder = paths.iter().find_map(|path| self.visible.go_folder(path));
        if let Some(folder) = folder.filter(|_| file.ends_with(".go")) {
            nodes.retain(|node| modules::folder(&node.file_path) == folder);
            return nodes;
        }
        nodes.retain(|node| super::names_module(&node.file_path, module));
        if nodes.len() < 2 || paths.is_empty() {
            return nodes;
        }
        // `a/util` and `b/util`.
        let fit = |node: &NodeLite| {
            let folder = modules::folder(&node.file_path);
            paths.iter().map(|path| common_end(path, folder)).max()
        };
        let most = nodes.iter().map(|node| fit(node)).max();
        nodes.retain(|node| Some(fit(node)) == most);
        nodes
    }

    /// The types that `strings.Builder` in a Go file can be.
    pub(super) fn types_of_package(&self, file: &str, package: &str, name: &str) -> Vec<&NodeLite> {
        let types = self.defs_named(&super::TYPE_LABELS, name).into_iter();
        let types = types.filter(NodeLite::seen_from(file)).collect();
        self.in_module(file, package, package, types)
    }

    /// Whether `owner` is a type of a package or module from outside of the
    /// project.
    pub(super) fn is_from_outside(&self, file: &str, owner: &str) -> bool {
        if super::modules::covers(file) {
            let Some((module, name)) = owner.rsplit_once('.') else {
                return false;
            };
            let types = self.types_of_module(file, module, name);
            return types.is_some_and(|types| types.is_empty());
        }
        let Some((package, _)) = owner.split_once('.').filter(|_| file.ends_with(".go")) else {
            return false;
        };
        let mut rows = self.visible.rows(file).iter();
        let path = rows.find(|row| row[0] == package).map(|row| &row[1]);
        self.visible.go_module.is_some()
            && path.is_some_and(|path| self.visible.go_folder(path).is_none())
    }

    /// The methods `name` of the types that have all that the Go interface asks
    /// for. No type says so itself.
    pub(super) fn implementers(&self, interface: &NodeLite, name: &str) -> Vec<i64> {
        let methods = self.defs_named(&["Method"], name);
        let interface_name = |node: &NodeLite| {
            let rest = self.qname_for_id(node.id)?.strip_prefix(&*node.file_path)?;
            let (owner, _) = rest.strip_prefix("::")?.rsplit_once("::")?;
            Some(owner.to_string())
        };
        if interface.family != "go" || methods.len() > MAX_IMPLEMENTERS {
            return Vec::new();
        }
        let needed = self.asked_for(interface);
        let is_type = |node: &&&NodeLite| {
            let Some(owner) = interface_name(node) else {
                return false;
            };
            let itself = format!("{}::Interface::{owner}", node.file_path);
            let folder = modules::folder(&node.file_path);
            self.by_qname(&itself).is_none()
                && needed.iter().all(|method| {
                    self.methods_declared_by(&owner, method, &node.file_path)
                        .iter()
                        .any(|other| modules::folder(&other.file_path) == folder)
                })
        };
        methods.iter().filter(is_type).map(|node| node.id).collect()
    }

    /// The Go interface whose method `name` a value of `ty` has: `ty` itself, or
    /// `Store` in `type Server struct { Store }`.
    pub(super) fn interface_with<'a>(
        &'a self,
        ty: &'a NodeLite,
        name: &str,
        depth: usize,
    ) -> Option<&'a NodeLite> {
        if ty.label == "Interface" {
            return self.asked_for(ty).contains(name).then_some(ty);
        }
        let owner = self.qname_for_id(ty.id)?.rsplit("::").next()?;
        let own = self.methods_declared_by(owner, name, &ty.file_path);
        if depth > 4 || !own.is_empty() {
            return None;
        }
        let bases = &self.type_facts.get(&ty.id)?.bases;
        bases.iter().find_map(|base| {
            let [base] = self.types_named(base, &ty.file_path)[..] else {
                return None;
            };
            self.interface_with(base, name, depth + 1)
        })
    }

    /// The methods of a Go interface with those of the interfaces in it.
    fn asked_for(&self, interface: &NodeLite) -> HashSet<String> {
        let mut found = HashSet::new();
        let mut seen = HashSet::new();
        let mut open = vec![interface];
        while let Some(interface) = open.pop() {
            if !seen.insert(interface.id) {
                continue;
            }
            let whole = self.qname_for_id(interface.id).unwrap_or("");
            let name = whole.rsplit("::").next().unwrap_or("");
            let methods = self.methods_by_owner.get(name).into_iter().flatten();
            for (method, ids) in methods {
                let mut nodes = ids.iter().filter_map(|id| self.by_id.get(id));
                if nodes.any(|node| node.file_path == interface.file_path) {
                    found.insert(method.clone());
                }
            }
            let facts = self.type_facts.get(&interface.id);
            for base in facts.iter().flat_map(|facts| &facts.bases) {
                open.extend(self.types_named(base, &interface.file_path));
            }
        }
        found
    }

    /// The candidates in files that `file` includes.
    fn reached<'a>(&self, file: &str, candidates: &[&'a NodeLite]) -> Vec<&'a NodeLite> {
        self.with_included(file, |files| {
            let reached = candidates.iter();
            let reached = reached.filter(|node| files.contains(&node.file_path));
            reached.copied().collect()
        })
    }

    /// Whether `file` includes `source`, or `a.hpp` for `a.cpp`.
    pub(super) fn includes_header_of(&self, file: &str, source: &str) -> bool {
        let stem = without_extension(source);
        self.with_included(file, |files| {
            files.contains(source) || files.iter().any(|one| without_extension(one) == stem)
        })
    }

    fn with_included<T>(&self, file: &str, ask: impl FnOnce(&HashSet<String>) -> T) -> T {
        thread_local! {
            // The edges come file by file.
            static LAST: RefCell<(String, HashSet<String>)> = RefCell::default();
        }
        LAST.with(|last| {
            let mut last = last.borrow_mut();
            if last.0 != file {
                *last = (file.to_string(), self.visible.included(file));
            }
            ask(&last.1)
        })
    }
}

/// Those that share the most folders with `file`.
pub(super) fn nearest<'a>(file: &str, mut nodes: Vec<&'a NodeLite>) -> Vec<&'a NodeLite> {
    let near =
        |node: &NodeLite| common_start(modules::folder(file), modules::folder(&node.file_path));
    let most = nodes.iter().map(|node| near(node)).max();
    nodes.retain(|node| Some(near(node)) == most);
    nodes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_compared_from_their_end() {
        assert_eq!(common_end("m/g/p", "src/g/p"), 2);
        assert_eq!(common_end("P/BoxItem", "lib/p/box_item"), 2);
        assert_eq!(common_end("p/a", "p/b"), 0);
        assert_eq!(module_path("lua", "p.a"), "p/a");
        assert_eq!(module_path("dart", "package:x/p/b.dart"), "x/p/b");
        assert_eq!(module_path("c", "../inc/a.h"), "../inc/a");
    }

    #[test]
    fn a_package_holds_its_types_and_not_its_namesakes() {
        assert!(holds("com.p", "com.p"));
        assert!(holds("com.p", "com.p.Box"));
        assert!(!holds("com.p", "com.pq"));
        assert!(!holds("", "com.p"));
    }
}
