//! What the names that a Python, JavaScript or TypeScript file imports stand
//! for, as rows of (name here, module, name there). A module as a whole has no
//! name there, `*` stands for all names, and an empty module is this file.

use tree_sitter::Node;

use crate::up::Up;

pub type Row = [String; 3];

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Imports {
    /// The names this file can use.
    pub imports: Vec<Row>,
    /// The names others can import from this file without a definition of that
    /// name in it. In Python these are the imported ones.
    pub exports: Vec<Row>,
    /// What the file says it is part of: `com.shop.cart`.
    pub package: String,
}

impl Imports {
    pub fn is_empty(&self) -> bool {
        self.imports.is_empty() && self.exports.is_empty() && self.package.is_empty()
    }
}

fn row(here: &str, module: &str, there: &str) -> Row {
    [here.into(), module.into(), there.into()]
}

fn text<'a>(source: &'a [u8], node: Node<'_>) -> &'a str {
    std::str::from_utf8(&source[node.byte_range()]).unwrap_or("")
}

fn string<'a>(source: &'a [u8], node: Node<'_>) -> &'a str {
    text(source, node).trim_matches(['"', '\'', '`'])
}

fn named<'t>(node: Node<'t>) -> Vec<Node<'t>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

pub fn python(root: Node<'_>, source: &[u8]) -> Imports {
    let mut out = Imports::default();
    let mut nodes = vec![root];
    while let Some(node) = nodes.pop() {
        match node.kind() {
            "import_statement" => {
                for item in named(node) {
                    let (name, alias) = python_name(item, source);
                    out.imports.push(row(alias.unwrap_or(name), name, ""));
                }
            }
            "import_from_statement" => {
                let Some(from) = node.child_by_field_name("module_name") else {
                    continue;
                };
                let module = text(source, from);
                for item in named(node).into_iter().filter(|item| *item != from) {
                    if item.kind() == "wildcard_import" {
                        out.imports.push(row("*", module, "*"));
                    } else {
                        let (name, alias) = python_name(item, source);
                        out.imports.push(row(alias.unwrap_or(name), module, name));
                    }
                }
            }
            // Statements hold statements; no expression holds an import.
            kind if kind == "module"
                || kind == "block"
                || kind.ends_with("_statement")
                || kind.ends_with("_definition")
                || kind.ends_with("_clause") =>
            {
                nodes.extend(named(node).into_iter().rev());
            }
            _ => {}
        }
    }
    out
}

fn python_name<'a>(item: Node<'_>, source: &'a [u8]) -> (&'a str, Option<&'a str>) {
    let field = |name| item.child_by_field_name(name).map(|n| text(source, n));
    match item.kind() {
        "aliased_import" => (field("name").unwrap_or(""), field("alias")),
        _ => (text(source, item), None),
    }
}

pub fn javascript(root: Node<'_>, source: &[u8]) -> Imports {
    let mut out = Imports::default();
    let mut local_exports = Vec::new();
    let has = |word: &[u8]| source.windows(word.len()).any(|bytes| bytes == word);
    // `import` and `export` stand at the top; `require` and `import()` anywhere.
    let deep = has(b"require(") || has(b"import(") || has(b"module.exports");
    let mut nodes = vec![root];
    while let Some(node) = nodes.pop() {
        match node.kind() {
            "import_statement" => {
                let module = node.child_by_field_name("source");
                if let Some(module) = module.map(|module| string(source, module)) {
                    import_clause(node, source, module, &mut out.imports);
                }
                continue;
            }
            "export_statement" => {
                // A file without imports is a module by that, too.
                out.package = "module".into();
                export(node, source, &mut out.exports, &mut local_exports);
            }
            "variable_declarator" => {
                let module = node
                    .child_by_field_name("value")
                    .and_then(|value| loaded_module(value, source));
                if let (Some(module), Some(name)) = (module, node.child_by_field_name("name")) {
                    destructure(name, source, module, &mut out.imports);
                }
            }
            "assignment_expression" => common_js_export(node, source, &mut local_exports),
            _ => {}
        }
        if deep || node.kind() == "program" {
            nodes.extend(named(node).into_iter().rev());
        }
    }
    for (here, local) in local_exports {
        // `import { load } from "./api"; export { load }`
        let imported = out.imports.iter().find(|row| row[0] == local);
        out.exports.push(match imported {
            Some([_, module, there]) => row(here, module, there),
            None if here == local => continue,
            None => row(here, "", local),
        });
    }
    out
}

/// The names in `export { load, save as store } from "./api"`: the line of
/// each, its module and its name there.
pub(crate) fn reexports(root: Node<'_>, source: &[u8]) -> Vec<(u32, Row)> {
    let mut out = Vec::new();
    for statement in named(root) {
        let module = statement
            .child_by_field_name("source")
            .filter(|_| statement.kind() == "export_statement");
        let Some(module) = module else { continue };
        let clauses = named(statement)
            .into_iter()
            .filter(|part| part.kind() == "export_clause");
        for item in clauses.flat_map(named) {
            if let Some((name, here)) = specifier(item, source) {
                let line = item.start_position().row as u32 + 1;
                out.push((line, row(here, string(source, module), name)));
            }
        }
    }
    out
}

fn import_clause(statement: Node<'_>, source: &[u8], module: &str, out: &mut Vec<Row>) {
    let mut nodes = named(statement);
    while let Some(node) = nodes.pop() {
        match node.kind() {
            "import_clause" => {
                for part in named(node) {
                    if part.kind() == "identifier" {
                        out.push(row(text(source, part), module, "default"));
                    } else {
                        nodes.push(part);
                    }
                }
            }
            "namespace_import" => {
                if let Some(name) = node.named_child(0) {
                    out.push(row(text(source, name), module, ""));
                }
            }
            "named_imports" => out.extend(
                named(node)
                    .into_iter()
                    .filter_map(|item| specifier(item, source))
                    .map(|(name, alias)| row(alias, module, name)),
            ),
            _ => {}
        }
    }
}

/// `load as fetchAll`: the name there and the name here.
fn specifier<'a>(item: Node<'_>, source: &'a [u8]) -> Option<(&'a str, &'a str)> {
    let name = string(source, item.child_by_field_name("name")?);
    let alias = item.child_by_field_name("alias");
    Some((name, alias.map_or(name, |alias| string(source, alias))))
}

fn export<'a>(
    node: Node<'_>,
    source: &'a [u8],
    out: &mut Vec<Row>,
    local: &mut Vec<(&'a str, &'a str)>,
) {
    let module = node
        .child_by_field_name("source")
        .map(|module| string(source, module));
    let mut cursor = node.walk();
    let mut default = false;
    for part in node.children(&mut cursor) {
        match (part.kind(), module) {
            ("*", Some(module)) => out.push(row("*", module, "*")),
            ("namespace_export", Some(module)) => {
                if let Some(name) = part.named_child(0) {
                    out.push(row(string(source, name), module, ""));
                }
            }
            ("export_clause", _) => {
                for (name, here) in named(part)
                    .into_iter()
                    .filter_map(|item| specifier(item, source))
                {
                    match module {
                        Some(module) => out.push(row(here, module, name)),
                        None => local.push((here, name)),
                    }
                }
            }
            ("default", _) => default = true,
            ("identifier", _) if default => local.push(("default", text(source, part))),
            _ if default => {
                if let Some(name) = part.child_by_field_name("name") {
                    local.push(("default", text(source, name)));
                }
            }
            _ => {}
        }
    }
}

/// The module of `require("m")`, `import("m")` and `await import("m")`.
fn loaded_module<'a>(value: Node<'_>, source: &'a [u8]) -> Option<&'a str> {
    let call = match value.kind() {
        "await_expression" => value.named_child(0)?,
        _ => value,
    };
    let function = call.child_by_field_name("function")?;
    let module = call.child_by_field_name("arguments")?.named_child(0)?;
    (matches!(text(source, function), "require" | "import") && module.kind() == "string")
        .then(|| string(source, module))
}

/// Property of a use: the module whose default export it is.
pub const LOADS: &str = "loads";

/// The module of `() => import("./Card.vue")` and `lazy(() => import("./card"))`:
/// whoever loads it so means what it exports by default. What `await` and
/// `.then()` take from it is named there.
pub(crate) fn loaded_later<'a>(node: Node<'_>, source: &'a [u8]) -> Option<&'a str> {
    if node.kind() != "call_expression" || node.child_by_field_name("function")?.kind() != "import"
    {
        return None;
    }
    let module = loaded_module(node, source)?;
    let is_whole = !matches!(
        node.up()?.kind(),
        "await_expression" | "member_expression" | "variable_declarator" | "expression_statement"
    );
    (is_whole && module.starts_with(['.', '@', '~', '#'])).then_some(module)
}

/// Whether `const { run } = require("./run")` only gives names to what is
/// defined elsewhere, as an `import` does. `const fs = require("fs")` is all
/// that the project has of `fs`.
pub(crate) fn is_import(declarator: Node<'_>, source: &[u8]) -> bool {
    let field = |name| declarator.child_by_field_name(name);
    let module = field("value").and_then(|value| loaded_module(value, source));
    module.is_some_and(|module| {
        module.starts_with('.') || field("name").is_some_and(|name| name.kind() == "object_pattern")
    })
}

fn destructure(name: Node<'_>, source: &[u8], module: &str, out: &mut Vec<Row>) {
    if name.kind() == "identifier" {
        out.push(row(text(source, name), module, ""));
        return;
    }
    if name.kind() != "object_pattern" {
        return;
    }
    for part in named(name) {
        match part.kind() {
            "shorthand_property_identifier_pattern" => {
                out.push(row(text(source, part), module, text(source, part)));
            }
            "pair_pattern" => {
                let field = |name| part.child_by_field_name(name);
                if let (Some(key), Some(value)) = (field("key"), field("value")) {
                    if value.kind() == "identifier" {
                        out.push(row(text(source, value), module, string(source, key)));
                    }
                }
            }
            _ => {}
        }
    }
}

/// `module.exports = load`, `module.exports = { load, all: loadAll }` and
/// `exports.all = loadAll`.
fn common_js_export<'a>(node: Node<'_>, source: &'a [u8], local: &mut Vec<(&'a str, &'a str)>) {
    let field = |name| node.child_by_field_name(name);
    let (Some(left), Some(right)) = (field("left"), field("right")) else {
        return;
    };
    let left = text(source, left);
    if left == "module.exports" {
        if right.kind() == "object" {
            for part in named(right) {
                let field = |name| part.child_by_field_name(name);
                if part.kind() == "shorthand_property_identifier" {
                    local.push((text(source, part), text(source, part)));
                } else if let (Some(key), Some(value)) = (field("key"), field("value")) {
                    if value.kind() == "identifier" {
                        local.push((string(source, key), text(source, value)));
                    }
                }
            }
        } else if right.kind() == "identifier" {
            local.push(("default", text(source, right)));
        } else if let Some(name) = right.child_by_field_name("name") {
            local.push(("default", text(source, name)));
        }
    } else if let Some(name) = left
        .strip_prefix("module.exports.")
        .or_else(|| left.strip_prefix("exports."))
    {
        if right.kind() == "identifier" && !name.contains('.') {
            local.push((name, text(source, right)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Language;

    fn of(language: Language, source: &str) -> (String, String) {
        let tree = crate::parse(language, source.as_bytes()).unwrap();
        let read = if language == Language::Python {
            python
        } else {
            javascript
        };
        let found = read(tree.root_node(), source.as_bytes());
        let list = |rows: Vec<Row>| {
            rows.iter()
                .map(|row| row.join("|"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        (list(found.imports), list(found.exports))
    }

    #[test]
    fn python_rows() {
        let source = "import shop.a, b as c\nfrom .a import (\n    work,\n    Cart as C,\n)\n\
                      from . import d\ndef f():\n    try:\n        from x import *\n    \
                      except ImportError:\n        from y import z\n";
        let (imports, _) = of(Language::Python, source);
        assert_eq!(
            imports,
            "shop.a|shop.a| c|b| work|.a|work C|.a|Cart d|.|d *|x|* z|y|z"
        );
    }

    #[test]
    fn javascript_rows() {
        let source = "import main, { load as l, type T } from './api'\nimport * as api from './api'\n\
                      export { l, l as again, own as other, own }\nexport { a, b as c } from './m'\n\
                      export * from './all'\nexport * as ns from './ns'\n\
                      export default function start() {}\n\
                      async function f() { const { x, y: z } = await import('./late') }\n";
        for tsx in [false, true] {
            let (imports, exports) = of(Language::TypeScript { tsx }, source);
            assert_eq!(
                imports,
                "main|./api|default l|./api|load T|./api|T api|./api| x|./late|x z|./late|y"
            );
            assert_eq!(
                exports,
                "a|./m|a c|./m|b *|./all|* ns|./ns| l|./api|load again|./api|load \
                 other||own default||start"
            );
        }
        let source = "const api = require('./api'), { load } = require('./m')\n\
                      module.exports = { load, all: own }\nexports.more = own\n";
        let (imports, exports) = of(Language::JavaScript, source);
        assert_eq!(imports, "api|./api| load|./m|load");
        assert_eq!(exports, "load|./m|load all||own more||own");
    }
}
