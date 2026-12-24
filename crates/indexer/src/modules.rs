//! Which file an import of Python, JavaScript or TypeScript means, and which
//! definition an imported name is, through `index` files and `__init__.py`.

use std::collections::HashSet;

use greppy_parser::imports::{Imports, Row};
use greppy_parser::{ExtractedEdge, Language};

use super::{navigation_label_rank, GraphIndex, Map, NodeLite};

/// How far a name is followed from one file that hands it on to the next.
const MAX_HOPS: usize = 8;
const JS_EXTENSIONS: [&str; 11] = [
    "ts", "tsx", "d.ts", "js", "jsx", "mts", "cts", "mjs", "cjs", "vue", "svelte",
];
/// What an import can bind: definitions, and values such as `export const`.
const LABELS: [&str; 9] = [
    "Function",
    "Class",
    "Interface",
    "Type",
    "Enum",
    "Struct",
    "Trait",
    "TypeAlias",
    "Variable",
];

#[derive(Default)]
pub(super) struct Modules {
    by_file: Map<String, Imports>,
    /// Module paths by their last part: `lib/api` of `lib/api.ts`, and `lib`
    /// of `lib/index.ts`.
    by_name: Map<String, Vec<(String, String)>>,
    /// Folders and files that a Python import can start with.
    python_names: HashSet<String>,
    /// The JavaScript packages of the project, by name.
    packages: Map<String, Package>,
    /// What `module_file` answered, by importer and module.
    found: std::sync::Mutex<Found>,
    /// What `named_in` answered, by module and name.
    named: std::sync::Mutex<Map<String, Map<String, Option<i64>>>>,
}

/// A `package.json`: its folder, and the files it gives for `"."` and others.
#[derive(Default)]
struct Package {
    folder: String,
    entries: Vec<(String, Vec<String>)>,
}

impl Package {
    /// More is no list of what a library offers.
    const MOST_BYTES: u64 = 1 << 20;

    fn read(root: &std::path::Path, file: &str) -> Option<(String, Self)> {
        let path = root.join(file);
        if std::fs::metadata(&path).ok()?.len() > Self::MOST_BYTES {
            return None;
        }
        let json: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        let name = json.get("name")?.as_str()?.to_string();
        let mut entries = Vec::new();
        match json.get("exports") {
            Some(serde_json::Value::Object(all)) if all.keys().any(|key| key.starts_with('.')) => {
                entries.extend(all.iter().map(|(key, value)| (key.clone(), paths(value))));
            }
            Some(only) => entries.push((".".to_string(), paths(only))),
            None => {}
        }
        for key in ["source", "module", "main", "types"] {
            if let Some(value) = json.get(key) {
                entries.push((".".to_string(), paths(value)));
            }
        }
        let folder = folder(file).to_string();
        Some((name, Self { folder, entries }))
    }

    /// Where `"./v3"` of the package may be, the most certain place first. What
    /// is built has the name of its source, next to it or in `src`.
    fn places(&self, part: &str) -> Vec<String> {
        let mut places = Vec::new();
        for (key, paths) in &self.entries {
            let rest = match key.split_once('*') {
                Some((start, end)) => part
                    .strip_prefix(start)
                    .and_then(|rest| rest.strip_suffix(end)),
                None => (key == part).then_some(""),
            };
            if let Some(rest) = rest {
                places.extend(paths.iter().map(|path| path.replace('*', rest)));
            }
        }
        let mut inside = Vec::new();
        for path in &places {
            let path = path.trim_start_matches("./");
            let path = ["dist/", "lib/", "build/", "out/", "esm/"]
                .iter()
                .find_map(|built| path.strip_prefix(built))
                .unwrap_or(path);
            inside.push(format!("./src/{path}"));
        }
        places.extend(inside);
        let part = part.trim_start_matches('.').trim_start_matches('/');
        places.extend([join("./src", part), join(".", part)]);
        places
    }
}

/// The paths in the value of an `exports` entry, whatever their conditions.
fn paths(value: &serde_json::Value) -> Vec<String> {
    match value {
        serde_json::Value::String(path) => vec![path.clone()],
        serde_json::Value::Object(conditions) => conditions.values().flat_map(paths).collect(),
        serde_json::Value::Array(several) => several.iter().flat_map(paths).collect(),
        _ => Vec::new(),
    }
}

type Found = Map<String, Map<String, Option<String>>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Python,
    Js,
}

/// Whether the file is JavaScript or TypeScript.
pub(super) fn is_js(file: &str) -> bool {
    family(file) == Some(Family::Js)
}

/// Whether this module knows the imports of the file.
pub(super) fn covers(file: &str) -> bool {
    family(file).is_some()
}

fn family(file: &str) -> Option<Family> {
    match greppy_parser::language_for_path(std::path::Path::new(file)) {
        Language::Python => Some(Family::Python),
        language if language.is_js_family() => Some(Family::Js),
        _ => None,
    }
}

pub(super) fn folder(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

fn join(folder: &str, rest: &str) -> String {
    match (folder, rest) {
        ("", rest) => rest.to_string(),
        (folder, "") => folder.to_string(),
        (folder, rest) => format!("{folder}/{rest}"),
    }
}

/// `./a/../b` seen from `folder`; `None` above the project.
pub(super) fn relative(folder: &str, path: &str) -> Option<String> {
    let mut parts: Vec<&str> = folder.split('/').filter(|part| !part.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

fn without_extension(file: &str) -> &str {
    let name = file.rsplit('/').next().unwrap_or(file);
    let extension = JS_EXTENSIONS
        .iter()
        .chain(&["py", "pyi"])
        .filter(|extension| {
            name.strip_suffix(**extension)
                .is_some_and(|stem| stem.ends_with('.'))
        })
        .map(|extension| extension.len() + 1)
        .max();
    &file[..file.len() - extension.unwrap_or(0)]
}

impl Modules {
    pub(super) fn new(
        by_file: Map<String, Imports>,
        files: &HashSet<String>,
        root: Option<&std::path::Path>,
    ) -> Self {
        let mut modules = Self {
            by_file,
            ..Self::default()
        };
        // Without an import there is nothing to look up.
        if modules.by_file.is_empty() {
            return modules;
        }
        if let Some(root) = root.filter(|_| modules.by_file.keys().any(|file| is_js(file))) {
            // Next to the sources and above them. It may be ignored by Git.
            let mut folders = HashSet::new();
            for file in modules.by_file.keys().filter(|file| is_js(file)) {
                let mut at = folder(file);
                while folders.insert(at) && !at.is_empty() {
                    at = folder(at);
                }
            }
            let mut packages: Vec<String> = folders
                .into_iter()
                .map(|folder| join(folder, "package.json"))
                .collect();
            // Of two with one name the outer one, such as a published copy.
            packages.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
            let packages = packages.into_iter();
            modules
                .packages
                .extend(packages.filter_map(|file| Package::read(root, &file)));
        }
        for file in files {
            let Some(family) = family(file) else { continue };
            let mut path = without_extension(file);
            if family == Family::Python {
                let parts = path.split('/').map(str::to_owned);
                modules.python_names.extend(parts);
                path = path.strip_suffix("/__init__").unwrap_or(path);
                modules.name(path, file);
                continue;
            }
            modules.name(path, file);
            // `lib/index.ts` is `lib`, and `ui/src/index.ts` the package `ui`.
            for folder in ["/index", "/src"] {
                let Some(shorter) = path.strip_suffix(folder) else {
                    break;
                };
                path = shorter;
                modules.name(path, file);
            }
        }
        for named in modules.by_name.values_mut() {
            named.sort_unstable();
        }
        modules
    }

    fn name(&mut self, path: &str, file: &str) {
        let last = path.rsplit('/').next().unwrap_or(path);
        self.by_name
            .entry(last.to_string())
            .or_default()
            .push((path.to_string(), file.to_string()));
    }

    /// The one file whose module path ends with `path`, or of several the one
    /// that shares most folders with `importer`.
    fn ending_with(
        &self,
        path: &str,
        importer: &str,
        accept: impl Fn(&str) -> bool,
    ) -> Option<String> {
        let last = path.rsplit('/').next()?;
        let shared = |file: &str| {
            let theirs = folder(file).split('/');
            theirs
                .zip(folder(importer).split('/'))
                .take_while(|(a, b)| a == b)
                .count()
        };
        let mut best: Option<(usize, &str)> = None;
        let mut tie = false;
        for (module, file) in self.by_name.get(last)? {
            if !is_end_of(path, module, &accept) {
                continue;
            }
            let near = shared(file);
            match best {
                Some((other, _)) if other > near => {}
                Some((other, _)) if other == near => tie = true,
                _ => (best, tie) = (Some((near, file.as_str())), false),
            }
        }
        best.filter(|_| !tie).map(|(_, file)| file.to_string())
    }

    /// The names that `file` itself uses for what it imports.
    fn row(&self, file: &str, name: &str) -> Option<&Row> {
        let mut rows = self
            .by_file
            .get(file)?
            .imports
            .iter()
            .filter(|row| row[0] == name);
        let row = rows.next()?;
        // `try: from a import x` / `except ImportError: from b import x`.
        rows.all(|other| other == row).then_some(row)
    }

    /// Whether every name of `file` is bound in it or imported.
    pub(super) fn is_module(&self, file: &str) -> bool {
        match family(file) {
            Some(Family::Python) => true,
            Some(Family::Js) => self.by_file.contains_key(file),
            None => false,
        }
    }
}

impl GraphIndex {
    /// The file that `module` means in an import of `importer`.
    fn module_file(&self, importer: &str, module: &str) -> Option<String> {
        // Every call through a module asks again.
        let known = |files: &Found| files.get(importer)?.get(module).cloned();
        if let Some(file) = self
            .modules
            .found
            .lock()
            .ok()
            .and_then(|files| known(&files))
        {
            return file;
        }
        let file = match family(importer)? {
            Family::Python => self.python_module(importer, module),
            Family::Js => self.js_module(importer, module),
        };
        if let Ok(mut files) = self.modules.found.lock() {
            files
                .entry(importer.to_string())
                .or_default()
                .insert(module.to_string(), file.clone());
        }
        file
    }

    fn js_module(&self, importer: &str, module: &str) -> Option<String> {
        let module = module.split('?').next()?;
        if !module.starts_with('.') {
            if let Some(file) = self.js_package(module) {
                return Some(file);
            }
            // `@/lib/api`, `~/lib/api` and `$lib/api` are set up in some
            // configuration, `@org/ui` in a package file, and `lib/api` is a
            // path from a base folder. A bare name is a foreign package.
            let (first, rest) = module.split_once('/')?;
            let path = without_js_extension(match first.chars().next()? {
                '@' | '~' | '#' => rest,
                '$' => &module[1..],
                _ => module,
            });
            return self.modules.ending_with(path, importer, |_| true);
        }
        self.js_file(&relative(folder(importer), module)?)
    }

    /// The file that `zod` or `zod/v3` means where the project has the package.
    fn js_package(&self, module: &str) -> Option<String> {
        let slash = match module.starts_with('@') {
            true => module.match_indices('/').nth(1),
            false => module.match_indices('/').next(),
        };
        let (name, rest) = module.split_at(slash.map_or(module.len(), |(at, _)| at));
        let package = self.modules.packages.get(name)?;
        package
            .places(&format!(".{rest}"))
            .iter()
            .filter_map(|place| relative(&package.folder, place))
            .find_map(|place| self.js_file(&place))
    }

    /// The source file at `base`, which may leave out or replace the ending.
    fn js_file(&self, base: &str) -> Option<String> {
        let base = base.to_string();
        // The project's files include its folders.
        if family(&base) == Some(Family::Js) && self.known_files.contains(&base) {
            return Some(base);
        }
        // Of `api.ts` and `api.tsx` nothing here says which one is meant.
        let one = |path: &str| {
            let mut files = JS_EXTENSIONS
                .iter()
                .map(|extension| format!("{path}.{extension}"))
                .filter(|file| self.known_files.contains(file));
            let file = files.next()?;
            Some(files.next().is_none().then_some(file))
        };
        // TypeScript writes the name of the file that it compiles to.
        let compiled = without_js_extension(&base);
        one(&base)
            .or_else(|| one(compiled).filter(|_| compiled != base))
            .or_else(|| one(&join(&base, "index")))
            .flatten()
    }

    /// Python looks in the folders it starts from. Those are no packages.
    fn is_start_of_python(&self, folder: &str) -> bool {
        !["__init__.py", "__init__.pyi"]
            .iter()
            .any(|init| self.known_files.contains(&join(folder, init)))
    }

    fn python_module(&self, importer: &str, module: &str) -> Option<String> {
        let name = module.trim_start_matches('.');
        let path = name.replace('.', "/");
        let known = |folder: &str| {
            let base = join(folder, &path);
            [
                format!("{base}.py"),
                join(&base, "__init__.py"),
                format!("{base}.pyi"),
                join(&base, "__init__.pyi"),
            ]
            .into_iter()
            .find(|file| self.known_files.contains(file))
        };
        let mut from = folder(importer);
        let dots = module.len() - name.len();
        if dots > 0 {
            for _ in 1..dots {
                from = (!from.is_empty()).then(|| folder(from))?;
            }
            return known(from);
        }
        let starts = |folder: &str| self.is_start_of_python(folder);
        loop {
            if starts(from) {
                if let Some(file) = known(from) {
                    return Some(file);
                }
            }
            if from.is_empty() {
                break;
            }
            from = folder(from);
        }
        self.modules
            .ending_with(&path, importer, |start| starts(start.trim_end_matches('/')))
    }

    /// The definition that `name` is for those who import it from `file`.
    fn exported(
        &self,
        file: &str,
        name: &str,
        labels: &[&str],
        hops: usize,
        seen: &mut HashSet<(String, String)>,
    ) -> Option<i64> {
        if hops > MAX_HOPS || !seen.insert((file.to_string(), name.to_string())) {
            return None;
        }
        // `z.int()` is the function `int`, not the method of that name above it.
        let is_inner = |node: &NodeLite| {
            let qname = self.qname_for_id(node.id).unwrap_or("");
            qname != format!("{file}::{}::{name}", node.label)
        };
        let own = self
            .defs_named(labels, name)
            .into_iter()
            .filter(|node| node.file_path == file && !node.is_local)
            .min_by_key(|node| {
                let rank = navigation_label_rank(&node.label);
                (is_inner(node), rank, self.place(node))
            });
        if let Some(own) = own {
            return Some(own.id);
        }
        let imports = self.modules.by_file.get(file)?;
        let rows = match family(file)? {
            Family::Python => &imports.imports,
            Family::Js => &imports.exports,
        };
        let mut found = HashSet::new();
        for [local, module, there] in rows {
            let there = match (local.as_str(), there.as_str()) {
                ("*", _) if name != "default" => name,
                (local, there) if local == name && !there.is_empty() => there,
                _ => continue,
            };
            let from = if module.is_empty() {
                Some(file.to_string())
            } else {
                self.module_file(file, module)
            };
            if let Some(target) =
                from.and_then(|from| self.exported(&from, there, labels, hops + 1, seen))
            {
                found.insert(target);
            }
        }
        let mut found = found.into_iter();
        found.next().filter(|_| found.next().is_none())
    }

    /// Binds what the files import to definitions, before any edge is resolved.
    pub(super) fn bind_imports(&mut self) {
        let mut bound = Vec::new();
        let mut foreign = Vec::new();
        for (file, imports) in &self.modules.by_file {
            let python = family(file) == Some(Family::Python);
            for [local, module, there] in &imports.imports {
                if local == "*" {
                    continue;
                }
                let Some(from) = self.module_file(file, module) else {
                    let first = module.split('.').next().unwrap_or("");
                    let is_foreign = match python {
                        // Although it has a `datetime.py`, `datetime` is none of its own.
                        true if first.is_empty() => false,
                        true if !self.modules.python_names.contains(first) => true,
                        true => self.is_foreign_module(file, local),
                        false => self.is_foreign_js(module),
                    };
                    if is_foreign {
                        foreign.push((file.clone(), local.clone()));
                    }
                    continue;
                };
                // `const load = require("./load")` is its default export.
                let names: &[&str] = match there.as_str() {
                    "" if python => continue,
                    "" => &["default"],
                    "default" => &["default", local],
                    there => &[there],
                };
                let target = names
                    .iter()
                    .find_map(|name| self.exported(&from, name, &LABELS, 0, &mut HashSet::new()));
                // A definition of its own is what the file means by the name.
                let own = || {
                    self.defs_named(&LABELS, local)
                        .iter()
                        .any(|node| python && &node.file_path == file)
                };
                if let Some(target) = target.filter(|_| !own()) {
                    bound.push((file.clone(), local.clone(), target));
                }
            }
            if !python {
                // `export { load } from "./api"` names `load` and binds nothing.
                let names = |name: &String| imports.imports.iter().any(|row| &row[0] == name);
                for [_, module, there] in &imports.exports {
                    if module.is_empty() || there == "*" || there == "default" || names(there) {
                        continue;
                    }
                    let target = self.module_file(file, module).and_then(|from| {
                        self.exported(&from, there, &LABELS, 0, &mut HashSet::new())
                    });
                    if let Some(target) = target {
                        bound.push((file.clone(), there.clone(), target));
                    }
                }
                continue;
            }
            // `from .a import *` binds names that no row lists.
            for row in imports.imports.iter().filter(|row| row[0] == "*") {
                if let Some(from) = self.module_file(file, &row[1]) {
                    self.import_stars_by_file
                        .entry(file.clone())
                        .or_default()
                        .push(from);
                }
            }
        }
        for (file, local, target) in bound {
            self.record_import(&file, target);
            self.import_aliases_by_file
                .entry(file)
                .or_default()
                .entry(local)
                .or_default()
                .insert(target);
        }
        for (file, local) in foreign {
            self.import_alias_sources_by_file
                .entry(file)
                .or_default()
                .entry(local)
                .or_default();
        }
    }

    /// The definition that a star import of `file` binds to `name`.
    pub(super) fn starred(&self, file: &str, name: &str, labels: &[&str]) -> Option<i64> {
        let mut found: Vec<i64> = self
            .import_stars_by_file
            .get(file)?
            .iter()
            .filter_map(|from| self.exported(from, name, labels, 0, &mut HashSet::new()))
            .collect();
        found.sort_unstable();
        found.dedup();
        match found.as_slice() {
            [target] => Some(*target),
            _ => None,
        }
    }

    /// Whether `file` imports `name` from a module that is not in the project
    /// or not found; `None` if `from x import *` may do so.
    pub(super) fn imports_unknown(&self, file: &str, name: &str) -> Option<bool> {
        let rows = self
            .modules
            .by_file
            .get(file)
            .map_or(&[][..], |own| &own.imports);
        if let Some(row) = rows.iter().find(|row| row[0] == name) {
            return Some(self.module_file(file, &row[1]).is_none());
        }
        (!rows.iter().any(|row| row[0] == "*")).then_some(false)
    }

    /// The one definition that `file` imports as `name`.
    pub(super) fn imported(&self, file: &str, name: &str) -> Option<i64> {
        let targets = self.import_aliases_by_file.get(file)?.get(name)?;
        let mut targets = targets.iter();
        targets.next().copied().filter(|_| targets.next().is_none())
    }

    /// The file in which `local` of the JavaScript or TypeScript file `file`
    /// is defined, and its name there.
    pub(super) fn origin(&self, file: &str, local: &str) -> Option<(String, String)> {
        if !is_js(file) {
            return None;
        }
        let Some([_, module, there]) = self.modules.row(file, local) else {
            return Some((file.to_string(), local.to_string()));
        };
        let (mut from, mut name) = (self.module_file(file, module)?, there.clone());
        // `export { Box } from "./box"` on the way.
        for _ in 0..8 {
            let exports = self.modules.by_file.get(&from).map(|of| &of.exports);
            let row = exports.and_then(|rows| rows.iter().find(|row| row[0] == name));
            let Some([_, module, there]) = row else { break };
            if !there.is_empty() {
                name.clone_from(there);
            }
            if module.is_empty() {
                break;
            }
            from = self.module_file(&from, module)?;
        }
        Some((from, name))
    }

    /// What `name` is in the module that `file` calls `local`.
    pub(super) fn member_of_module(&self, file: &str, local: &str, name: &str) -> Option<i64> {
        self.named_in(&self.module_called(file, local)?, name)
    }

    /// The file of the module that `file` calls `local`.
    fn module_called(&self, file: &str, local: &str) -> Option<String> {
        let [_, module, there] = self.modules.row(file, local)?;
        match (family(file)?, there.as_str()) {
            (_, "") | (Family::Js, "default") => self.module_file(file, module),
            (Family::Python, there) => {
                let dot = if module.ends_with('.') { "" } else { "." };
                self.module_file(file, &format!("{module}{dot}{there}"))
            }
            (Family::Js, there) => self.module_exported(&self.module_file(file, module)?, there),
        }
    }

    /// What those who import the module `file` find there as `name`.
    pub(super) fn named_in(&self, file: &str, name: &str) -> Option<i64> {
        let known = self.modules.named.lock().ok();
        let known = known.and_then(|named| named.get(file)?.get(name).copied());
        if let Some(known) = known {
            return known;
        }
        let found = self.exported(file, name, &LABELS, 0, &mut HashSet::new());
        if let Ok(mut named) = self.modules.named.lock() {
            let names = named.entry(file.to_string()).or_default();
            names.insert(name.to_string(), found);
        }
        found
    }

    /// What the Python `"shop.cart.Cart.total"` in a string of `file` names. `path`
    /// is what stands before `name`, nothing for a name of the file itself.
    pub(super) fn named_by_path(&self, file: &str, path: &str, name: &str) -> Option<i64> {
        if path.is_empty() {
            return self.named_in(file, name);
        }
        // `"models.Cart"` after `import shop.models as models`
        if let Some(found) = self.member_of_module(file, path, name) {
            return Some(found);
        }
        if let Some(module) = self.python_module(file, path) {
            return self.named_in(&module, name);
        }
        let (module, class) = path.rsplit_once('.')?;
        let id = self.named_in(&self.python_module(file, module)?, class)?;
        let class = self.by_id.get(&id)?;
        let real = self.qname_for_id(id)?.rsplit("::").next()?;
        super::TYPE_LABELS
            .contains(&&*class.label)
            .then(|| self.method_of(real, name, &class.file_path))?
    }

    /// What `file` finds as `name` in `module`.
    pub(super) fn exported_there(&self, file: &str, module: &str, name: &str) -> Option<i64> {
        self.named_in(&self.module_file(file, module)?, name)
    }

    /// Whether `local` of the JavaScript `file` is a module of the project, whose
    /// exports say all that it has. What a module exports by default is none, and
    /// `module.exports` may be anything.
    pub(super) fn is_module_here(&self, file: &str, local: &str) -> bool {
        let row = self.modules.row(file, local).filter(|_| is_js(file));
        row.is_some_and(|[_, _, there]| there != "default")
            && self
                .module_called(file, local)
                .and_then(|module| self.modules.by_file.get(&module))
                .is_some_and(|module| module.package == "module")
    }

    /// The files that define `name` for the modules that `file` imports whole.
    pub(super) fn files_in_modules(&self, file: &str, name: &str) -> HashSet<String> {
        let imports = self.modules.by_file.get(file);
        let whole = imports.into_iter().flat_map(|own| &own.imports);
        let whole = whole.filter(|row| row[2].is_empty() || family(file) == Some(Family::Python));
        whole
            .filter_map(|row| self.named_in(&self.module_called(file, &row[0])?, name))
            .filter_map(|id| Some(self.by_id.get(&id)?.file_path.clone()))
            .collect()
    }

    /// The type `name` of what `file` calls `module`, or nothing if that is no
    /// module or not known.
    pub(super) fn types_of_module(
        &self,
        file: &str,
        module: &str,
        name: &str,
    ) -> Option<Vec<&NodeLite>> {
        let first = module.split('.').next().unwrap_or(module);
        let steps: Vec<&str> = module.split('.').skip(1).collect();
        let from = self.module_called(file, module).or_else(|| {
            let (from, used) = self.module_below(file, first, &steps)?;
            (used == steps.len()).then_some(from)
        });
        let Some(from) = from else {
            let foreign = self.import_alias_sources_by_file.get(file);
            let is_foreign = foreign.is_some_and(|names| names.contains_key(first));
            return (is_foreign && self.imported(file, first).is_none()).then(Vec::new);
        };
        let id = self.named_in(&from, name)?;
        let found = self.by_id.get(&id)?;
        // It may have another name there.
        let real = self.qname_for_id(id)?.rsplit("::").next()?;
        let mut types = self.defs_named(&super::TYPE_LABELS, super::simple_type_name(real));
        types.retain(|node| node.file_path == found.file_path);
        (!types.is_empty()).then_some(types)
    }

    /// The module that `models.fields` is for a file with `from db import
    /// models`, and how many of the `steps` after `models` lead to it.
    pub(super) fn module_below(
        &self,
        file: &str,
        local: &str,
        steps: &[&str],
    ) -> Option<(String, usize)> {
        let mut module = self.module_called(file, local)?;
        let mut used = 0;
        for step in steps {
            let below = match family(&module)? {
                // A definition of the package comes before a file beside it.
                _ if self.named_in(&module, step).is_some() => None,
                Family::Js => self.module_exported(&module, step),
                Family::Python => {
                    let is_package = module.rsplit('/').next() == Some("__init__.py");
                    let beside = is_package
                        .then(|| self.python_module(&module, &format!(".{step}")))
                        .flatten();
                    beside.or_else(|| self.module_called(&module, step))
                }
            };
            let Some(below) = below else { break };
            module = below;
            used += 1;
        }
        (used > 0).then_some((module, used))
    }
}

impl GraphIndex {
    /// The value that `file` imports as `name`: `Some(None)` for one of the
    /// project that has no definition, or is a module.
    pub(super) fn imported_value(&self, file: &str, name: &str) -> Option<Option<i64>> {
        let [_, module, there] = self.modules.row(file, name)?;
        if there.is_empty() {
            return self.module_file(file, module).map(|_| None);
        }
        let from = self.module_file(file, module)?;
        Some(self.exported(&from, there, &["Variable"], 0, &mut HashSet::new()))
    }

    /// Whether the JavaScript `module` is a package of others: it has no path,
    /// and nothing here is called so.
    fn is_foreign_js(&self, module: &str) -> bool {
        let path = module.trim_start_matches("node:");
        let is_path = path.starts_with(['.', '/', '~', '#', '$']) || path.starts_with("@/");
        let names = path.split('/').filter(|part| !part.starts_with('@'));
        let known = |part: &str| self.modules.by_name.contains_key(part);
        let packages = &self.modules.packages;
        let is_ours = |name: &String| {
            let rest = path.strip_prefix(name.as_str());
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        !is_path && !names.into_iter().any(known) && !packages.keys().any(is_ours)
    }

    /// Whether a file here could be the Python `module`: one of several of that
    /// name, or `app/models.py` for `app.models` wherever `app` is.
    fn is_perhaps_in_project(&self, module: &str) -> bool {
        let is_known = |path: &str, accept: &dyn Fn(&str) -> bool| {
            let last = path.rsplit('/').next().unwrap_or(path);
            let named = self.modules.by_name.get(last);
            named.is_some_and(|named| named.iter().any(|(one, _)| is_end_of(path, one, accept)))
        };
        let path = module.replace('.', "/");
        let first = path.split('/').next().unwrap_or(&path);
        let is_start = |start: &str| self.is_start_of_python(start.trim_end_matches('/'));
        is_known(first, &is_start) || path != first && is_known(&path, &|_| true)
    }

    /// Whether `file` imports `name` from outside of the project.
    pub(super) fn is_foreign_module(&self, file: &str, name: &str) -> bool {
        self.modules
            .row(file, name)
            .is_some_and(|[_, module, there]| {
                let first = module.split('.').next().unwrap_or(module);
                let whole = format!("{module}.{there}");
                family(file) == Some(Family::Python)
                    && !module.starts_with('.')
                    && [first, module, &whole]
                        .iter()
                        .all(|module| self.module_file(file, module).is_none())
                    && !self.is_perhaps_in_project(module)
            })
    }

    /// The module that `file` exports as `name`: `export * as api from "./api"`,
    /// or `import * as api from "./api"; export { api }`, also further on, and
    /// behind `export * from "./index"`.
    fn module_exported(&self, file: &str, name: &str) -> Option<String> {
        self.module_exported_in(file, name, &mut HashSet::new())
    }

    fn module_exported_in(
        &self,
        file: &str,
        name: &str,
        seen: &mut HashSet<(String, String)>,
    ) -> Option<String> {
        if seen.len() > MAX_HOPS * 4 || !seen.insert((file.to_string(), name.to_string())) {
            return None;
        }
        let here = self.modules.by_file.get(file)?;
        let Some(row) = here.exports.iter().find(|row| row[0] == name) else {
            let all = here.exports.iter().filter(|row| row[0] == "*");
            let mut found = all.filter_map(|row| {
                self.module_exported_in(&self.module_file(file, &row[1])?, name, seen)
            });
            let first = found.next()?;
            return found.all(|other| other == first).then_some(first);
        };
        let local = if row[2].is_empty() { &row[0] } else { &row[2] };
        let row = match row[1].is_empty() {
            true => here.imports.iter().find(|row| &row[0] == local)?,
            false => row,
        };
        let from = self.module_file(file, &row[1])?;
        match row[2].is_empty() {
            true => Some(from),
            false => self.module_exported_in(&from, &row[2], seen),
        }
    }

    /// What the type `api.Box` of a file in TypeScript is, where `api` is a module
    /// that it imports. `None` if that is not known.
    pub(super) fn type_of_module(&self, edge: &ExtractedEdge) -> Option<Option<i64>> {
        let text = |key: &str| edge.properties.get(key).and_then(|value| value.as_str());
        let (file, local) = (&*edge.file_path, text(greppy_parser::members::MODULE)?);
        let [_, module, _] = self.modules.row(file, local)?;
        if let Some(found) = self.member_of_module(file, local, text("type_name")?) {
            return Some(Some(found));
        }
        // `React.Node`
        let is_foreign = !module.starts_with('.') && self.module_file(file, module).is_none();
        is_foreign.then_some(None)
    }
}

/// Whether `module` ends with `path`, and `accept` what comes before it.
fn is_end_of(path: &str, module: &str, accept: impl Fn(&str) -> bool) -> bool {
    let start = module.strip_suffix(path);
    start.is_some_and(|start| (start.is_empty() || start.ends_with('/')) && accept(start))
}

fn without_js_extension(path: &str) -> &str {
    ["js", "jsx", "mjs", "cjs", "ts", "tsx"]
        .iter()
        .find_map(|extension| path.strip_suffix(extension)?.strip_suffix('.'))
        .unwrap_or(path)
}
