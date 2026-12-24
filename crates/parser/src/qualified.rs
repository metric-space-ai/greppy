//! Names that are written with their module: `Box.area`, or `O.area` after
//! `alias App.Other, as: O`. The passes of these languages note only `area`,
//! and some nothing at all. Here the use gets the module in full, and every
//! definition the module it stands in, so that the index can bring together the
//! two of several that have one name.

use std::collections::HashMap;

use serde_json::json;
use tree_sitter::Node;

use crate::extract::{ExtractedEdge, ExtractionResult};
use crate::imports::Row;
use crate::up::Up;

/// The property of a use with the module that it is written with.
pub const BEFORE: &str = "before";
/// The property of a definition with the module it stands in.
pub const MODULE: &str = "module";

fn separators(language: &str) -> Option<&'static [&'static str]> {
    Some(match language {
        "elixir" | "haskell" | "purescript" | "elm" | "ocaml" | "fsharp" | "julia" | "d"
        | "gdscript" => &["."],
        "crystal" => &[".", "::"],
        "clojure" => &["/"],
        "php" => &["\\"],
        "cpp" => &["::"],
        // Only what stands in `namespace Box {}` or `const Box = {}`; the index
        // follows the import of `Box`.
        "javascript" | "typescript" => &[],
        // Only `import a.other.area as b`.
        "kotlin" | "scala" | "groovy" => &[],
        _ => return None,
    })
}

#[derive(Default)]
struct Names {
    /// What a module is called in this file, and what it is.
    modules: HashMap<String, String>,
    /// What a single name of a module is called here: `b` for `a.other`, `area`.
    single: HashMap<String, (String, String)>,
}

struct Use {
    line: u32,
    module: String,
    name: String,
    /// As it is written.
    text: String,
    called: bool,
}

pub(crate) fn add(
    language: &str,
    source: &[u8],
    root: Node<'_>,
    file_path: &str,
    result: &mut ExtractionResult,
) {
    let Some(separators) = separators(language) else {
        return;
    };
    let text = String::from_utf8_lossy(source);
    let imports = crate::visible::of(language, source);
    let names = names(language, &text, &imports.imports);
    let mut declared: Vec<(u32, u32, String)> = Vec::new();
    let mut leaves = Vec::new();
    let mut open = vec![root];
    while let Some(node) = open.pop() {
        // `module Box exposing (area)` defines `area` and does not use it.
        if matches!((language, node.kind()), ("elm", "module_declaration")) {
            let lines = node.start_position().row as u32 + 1..=crate::last_line(node);
            let is_use = |edge: &ExtractedEdge| edge.edge_type == "USAGE";
            let edges = &mut result.edges;
            edges.retain(|edge| !(is_use(edge) && lines.contains(&edge.line)));
        }
        if let Some(name) = declares(language, source, node) {
            let whole = matches!(node.kind(), "header" | "module_declaration" | "module_def")
                && language != "crystal"
                || matches!(node.kind(), "class_name_statement" | "list_lit");
            let around = if whole { root } else { node };
            // Two modules of a file may each have an `area`.
            // `module Box` at the top of an F# file is the file itself.
            let is_file = whole || node.kind() == "named_module";
            if !is_file && matches!(language, "ocaml" | "fsharp" | "julia") {
                let lines = around.start_position().row..crate::last_line(around) as usize - 1;
                let scope = crate::scopes::scope(file_path, &name, (lines.start, lines.end));
                result.nodes.push(scope);
            }
            let start = around.start_position().row as u32 + 1;
            declared.push((start, crate::last_line(around), name));
        }
        if node.child_count() == 0 && !separators.is_empty() {
            if let Some(before) = before(language, source, node.start_byte(), separators) {
                leaves.push((node, before));
            }
        }
        let first = open.len();
        open.extend(node.children(&mut node.walk()));
        open[first..].reverse();
    }
    declared.sort_by_key(|(start, end, _)| (*start, std::cmp::Reverse(*end)));
    let file = match language {
        "ocaml" => file_module(file_path),
        "php" | "kotlin" | "scala" | "groovy" => imports.package.clone(),
        _ => String::new(),
    };
    let module_at = |start: u32, end: u32| {
        let around = declared.iter();
        let around = around.filter(|(from, to, _)| *from <= start && end <= *to);
        let parts = std::iter::once(&*file).chain(around.map(|(_, _, name)| &**name));
        let parts: Vec<_> = parts.filter(|part| !part.is_empty()).collect();
        parts.join(".")
    };
    for node in &mut result.nodes {
        let itself = declared
            .iter()
            .any(|(start, _, name)| *start == node.start_line && node.name == *name);
        if matches!(&*node.label, "File" | "Module" | "Import" | "Field") || itself {
            continue;
        }
        let module = module_at(node.start_line, node.end_line);
        if !module.is_empty() && node.properties.is_object() {
            node.properties[MODULE] = json!(module);
        }
    }
    let uses = leaves.into_iter().filter_map(|(node, before)| {
        let line = node.start_position().row as u32 + 1;
        let name = std::str::from_utf8(&source[node.byte_range()]).ok()?;
        let own = || module_at(line, line);
        // `use function App\Other\area;` names all in full.
        if language == "php" && is_in(node, "namespace_use_declaration") {
            let module = before.trim_start_matches('\\').replace('\\', ".");
            return Some(Use {
                line,
                module,
                name: name.to_string(),
                text: format!("{before}.{name}"),
                called: false,
            });
        }
        Some(Use {
            line,
            module: names.module(language, before, own)?,
            name: name.to_string(),
            text: format!("{before}.{name}"),
            called: is_called(node),
        })
    });
    let uses: Vec<_> = uses.collect();
    write(file_path, language != "cpp", uses, &names, result);
}

fn is_in(node: Node<'_>, kind: &str) -> bool {
    std::iter::successors(node.up(), |node| node.up()).any(|node| node.kind() == kind)
}

/// `App.Box` in `defmodule App.Box do`.
fn declares(language: &str, source: &[u8], node: Node<'_>) -> Option<String> {
    let text = |node: Node<'_>| std::str::from_utf8(&source[node.byte_range()]).ok();
    let field = |name: &str| node.child_by_field_name(name);
    let name = match (language, node.kind()) {
        ("elixir", "call") => {
            let word = text(field("target")?)?;
            matches!(word, "defmodule" | "defprotocol").then_some(())?;
            node.named_child(1)?.named_child(0)?
        }
        ("haskell" | "purescript", "header") => field("module")?,
        ("purescript", "module") => field("name")?,
        ("elm", "module_declaration") => field("name").or_else(|| node.named_child(1))?,
        ("ocaml", "module_binding") => {
            let body = field("body")?;
            matches!(body.kind(), "structure" | "functor").then_some(())?;
            node.named_child(0)?
        }
        ("fsharp", "namespace" | "named_module") => field("name")?,
        ("fsharp", "module_defn") => {
            if field("block").is_some_and(|block| block.kind() == "long_identifier_or_op") {
                return None;
            }
            node.named_child(0)?
        }
        ("cpp", "namespace_definition") => field("name")?,
        ("typescript", "internal_module" | "module") => field("name")?,
        ("javascript" | "typescript", "variable_declarator") => {
            is_object(source, field("value")?).then_some(())?;
            field("name")?
        }
        ("julia", "module_definition") => field("name")?,
        ("crystal", "module_def" | "class_def" | "struct_def" | "enum_def" | "lib_def") => {
            field("name")?
        }
        ("d", "module_def" | "module_declaration") => {
            let line = text(node)?.lines().next()?;
            let name = line.trim().strip_prefix("module ")?;
            return Some(name.trim_end_matches(';').trim().to_string());
        }
        ("gdscript", "class_name_statement") => field("name").or_else(|| node.named_child(0))?,
        ("gdscript", "class_definition") => field("name")?,
        ("clojure", "list_lit") => {
            (text(node.named_child(0)?)? == "ns").then_some(())?;
            node.named_child(1)?
        }
        _ => return None,
    };
    Some(text(name)?.trim().replace("::", "."))
}

/// `{ … }` of JavaScript, also in `{ … } as const` and `Object.freeze({ … })`.
pub(crate) fn is_object(source: &[u8], mut value: Node<'_>) -> bool {
    loop {
        let inner = match value.kind() {
            "object" => return true,
            "as_expression" | "satisfies_expression" | "parenthesized_expression" => {
                value.named_child(0)
            }
            "call_expression" => {
                let called = value.child_by_field_name("function");
                let called = called.and_then(|called| source.get(called.byte_range()));
                let arguments = value.child_by_field_name("arguments");
                arguments
                    .filter(|_| called == Some(b"Object.freeze"))
                    .and_then(|arguments| arguments.named_child(0))
            }
            _ => None,
        };
        let Some(inner) = inner else { return false };
        value = inner;
    }
}

/// `Box` for `lib/box.ml`.
fn file_module(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    let stem = name.split('.').next().unwrap_or(name);
    let mut letters = stem.chars();
    let first = letters.next().map(|first| first.to_ascii_uppercase());
    first.into_iter().chain(letters).collect()
}

/// `A.Box` before the name that starts at `start`.
fn before<'a>(
    language: &str,
    source: &'a [u8],
    start: usize,
    separators: &[&str],
) -> Option<&'a str> {
    let is_word = |byte: u8| {
        byte.is_ascii_alphanumeric()
            || byte == b'_'
            || byte >= 0x80
            || language == "clojure" && b".-*!?<>+=".contains(&byte)
            || language == "haskell" && byte == b'\''
    };
    let (mut at, mut end) = (start, start);
    while let Some(separator) = separators
        .iter()
        .find(|separator| source[..at].ends_with(separator.as_bytes()))
    {
        let close = at - separator.len();
        let word = source[..close].iter().rposition(|byte| !is_word(*byte));
        let word = word.map_or(0, |at| at + 1);
        end = if at == start { close } else { end };
        if word == close {
            // PHP's `\App\Box`; else what is before has no name.
            at = if language == "php" {
                close
            } else {
                return None;
            };
            break;
        }
        at = word;
    }
    // `:lists` is a module of Erlang.
    if language == "elixir" && at > 0 && source[at - 1] == b':' {
        at -= 1;
    }
    let text = std::str::from_utf8(source.get(at..end)?).ok()?;
    (!text.is_empty()).then_some(text)
}

impl Names {
    /// The module `text` in full; none if it is a value.
    fn module(&self, language: &str, text: &str, own: impl Fn() -> String) -> Option<String> {
        let text = text.replace("::", ".").replace('\\', ".");
        if let Some(module) = self.modules.get(&text) {
            return Some(module.clone());
        }
        if text == "__MODULE__" {
            return Some(own());
        }
        if let Some(whole) = text.strip_prefix(['.', ':']) {
            return Some(whole.to_string());
        }
        let (first, rest) = text.split_once('.').unwrap_or((&text, ""));
        if let Some(module) = self.modules.get(first) {
            return Some(match rest {
                "" => module.clone(),
                rest => format!("{module}.{rest}"),
            });
        }
        match language {
            "clojure" | "cpp" => Some(text),
            "php" => Some(match own() {
                own if own.is_empty() => text,
                own => format!("{own}.{text}"),
            }),
            "d" => None,
            _ => text.starts_with(char::is_uppercase).then_some(text),
        }
    }
}

/// What the modules and single names of others are called in this file.
fn names(language: &str, text: &str, imports: &[Row]) -> Names {
    let mut names = Names::default();
    if matches!(language, "php" | "kotlin" | "scala" | "groovy") {
        for [here, module, there] in imports {
            if there.is_empty() || there == "*" || here == "*" {
                continue;
            }
            if language == "php" || here != there {
                let single = (module.clone(), there.clone());
                names.single.insert(here.clone(), single);
            }
            if language == "php" {
                let whole = format!("{module}.{there}");
                let whole = whole.trim_start_matches('.').to_string();
                names.modules.insert(here.clone(), whole);
            }
        }
        return names;
    }
    if language == "clojure" {
        required(text, &mut names);
        return names;
    }
    let mut from = 0;
    for line in text.split_inclusive('\n') {
        let start = from;
        from += line.len();
        let line = line.trim();
        let word = |word: &str| line.strip_prefix(word).map(str::trim);
        match language {
            "elixir" => {
                let Some(rest) = word("alias ").or_else(|| word("require ")) else {
                    continue;
                };
                // `alias App.{` may go on below.
                let open = rest.ends_with('{') || rest.contains('{') && !rest.contains('}');
                let rest = match open {
                    true => text[start..].split('}').next().unwrap_or(rest).trim(),
                    false => rest,
                };
                let rest = rest.trim_start_matches("alias ").trim();
                names.elixir_alias(rest);
            }
            "haskell" | "purescript" | "elm" => {
                let Some(rest) = word("import ") else {
                    continue;
                };
                let rest = rest.trim_start_matches("qualified ").trim();
                let end = rest.find([' ', '(']).unwrap_or(rest.len());
                let (module, rest) = rest.split_at(end);
                let before_list = rest.split('(').next().unwrap_or("");
                if let Some((_, alias)) = before_list.split_once(" as ") {
                    let alias = alias.split_whitespace().next().unwrap_or("");
                    names.modules.insert(alias.into(), module.into());
                }
            }
            "cpp" => {
                let alias = word("namespace ").and_then(|rest| rest.split_once('='));
                if let Some((alias, module)) = alias {
                    let module = module.trim().trim_end_matches(';').trim();
                    let module = module.trim_start_matches("::").replace("::", ".");
                    names.modules.insert(alias.trim().into(), module);
                }
            }
            "ocaml" | "fsharp" | "crystal" | "julia" => {
                let words: &[&str] = match language {
                    "crystal" => &["alias "],
                    "julia" => &["const ", "import "],
                    _ => &["module ", "let module "],
                };
                let Some(rest) = words.iter().find_map(|start| word(start)) else {
                    continue;
                };
                let two = match rest.split_once(" as ") {
                    Some((module, alias)) => Some((alias, module)),
                    None => rest.split_once('='),
                };
                let Some((alias, module)) = two else {
                    continue;
                };
                let module = module.trim().trim_end_matches(" in").replace("::", ".");
                let (alias, module) = (alias.trim(), module.trim_start_matches('.'));
                let is_path = |text: &str| {
                    text.starts_with(char::is_uppercase)
                        && text
                            .chars()
                            .all(|c| c.is_alphanumeric() || "_.'".contains(c))
                };
                if is_path(alias) && is_path(module) {
                    names.modules.insert(alias.into(), module.into());
                }
            }
            "gdscript" => {
                let Some((name, path)) = line.split_once("preload(") else {
                    continue;
                };
                let name = name
                    .trim_start_matches("const ")
                    .split([' ', ':', '='])
                    .next();
                let path = path.trim_start_matches(['"', '\'']);
                let path = path.split(['"', '\'']).next().unwrap_or("");
                let path = path.strip_prefix("res://").unwrap_or(path);
                if let (Some(name), Some(stem)) = (name, path.strip_suffix(".gd")) {
                    names.modules.insert(name.into(), stem.replace('/', "."));
                }
            }
            "d" => {
                let rest = line.strip_prefix("public ").unwrap_or(line);
                let rest = rest.strip_prefix("static ").unwrap_or(rest);
                let Some(rest) = rest.strip_prefix("import ") else {
                    continue;
                };
                for item in rest.split([':', ';']).next().unwrap_or("").split(',') {
                    let (alias, module) = item.split_once('=').unwrap_or((item, item));
                    let (alias, module) = (alias.trim(), module.trim());
                    names.modules.insert(alias.into(), module.into());
                }
            }
            _ => {}
        }
    }
    names
}

/// `[a.box :as b :refer [area]]` of Clojure, wherever it stands.
fn required(text: &str, names: &mut Names) {
    for part in text.split('[').skip(1) {
        let mut words = part.split([' ', '\n', '\t', ',', ']', ')']);
        let module = words.next().unwrap_or("");
        let mut words = words.filter(|word| !word.is_empty());
        while let Some(word) = words.next() {
            if matches!(word, ":as" | ":as-alias") {
                let alias = words.next().unwrap_or("");
                names.modules.insert(alias.into(), module.into());
            }
        }
    }
    for (at, _) in text.match_indices(":refer [") {
        let module = text[..at].rsplit('[').next().unwrap_or("");
        let module = module.split_whitespace().next().unwrap_or("");
        let list = text[at + ":refer [".len()..].split(']').next();
        for name in list.unwrap_or("").split_whitespace() {
            let single = (module.to_string(), name.to_string());
            names.single.insert(name.into(), single);
        }
    }
}

impl Names {
    /// `App.Box`, `App.Box, as: B`, `App.{Box, Shop.Cart}`.
    fn elixir_alias(&mut self, text: &str) {
        let last = |module: &str| module.rsplit('.').next().unwrap_or(module).to_string();
        if let Some((around, inside)) = text.split_once('{') {
            for item in inside.split([',', '\n', '}']) {
                let item = item.trim();
                if item.starts_with(char::is_uppercase) {
                    self.modules.insert(last(item), format!("{around}{item}"));
                }
            }
            return;
        }
        let end = text.find([',', ' ']).unwrap_or(text.len());
        let (module, rest) = text.split_at(end);
        let alias = rest.split_once("as:").map(|(_, alias)| alias.trim());
        let alias = alias.map_or_else(|| last(module), str::to_string);
        self.modules.insert(alias, module.to_string());
    }
}

/// Whether the name is what a call calls, and not handed on.
fn is_called(name: Node<'_>) -> bool {
    let mut node = name;
    while let Some(around) = node.up() {
        let calls = ["call", "appl", "list_lit"];
        if calls.iter().any(|kind| around.kind().contains(kind))
            && around.named_child(0).map(|first| first.id()) == Some(node.id())
        {
            return true;
        }
        let ends = around.end_byte() == node.end_byte();
        // `Box.area(1)` is `Box` and `area(1)` in some grammars, and in others
        // a call has fields for both.
        if !ends && !around.kind().contains("call") {
            return false;
        }
        if !ends {
            let method = around.child_by_field_name("method");
            return method.map(|method| method.id()) == Some(node.id());
        }
        node = around;
    }
    false
}

/// Notes the modules with the uses that the passes found, and adds the others.
fn write(
    file_path: &str,
    adds: bool,
    uses: Vec<Use>,
    names: &Names,
    result: &mut ExtractionResult,
) {
    fn name_key(edge: &ExtractedEdge) -> Option<&'static str> {
        match &*edge.edge_type {
            "CALLS" => Some("callee_name"),
            "USAGE" | "USES" => Some("ref_name"),
            _ => None,
        }
    }
    let mut by_line: HashMap<u32, Vec<usize>> = HashMap::new();
    for (at, edge) in result.edges.iter().enumerate() {
        if name_key(edge).is_some() {
            by_line.entry(edge.line).or_default().push(at);
        }
    }
    let file = format!("{file_path}::__file__");
    let mut added = Vec::new();
    for found in uses {
        let ends = |text: &str| {
            let rest = text.strip_suffix(&*found.name);
            rest.is_some_and(|rest| rest.is_empty() || rest.ends_with(['.', '/', ':', '\\']))
        };
        let first = found.text.split('.').next().unwrap_or("");
        let mut noted = false;
        for at in by_line.get(&found.line).into_iter().flatten() {
            let edge = &mut result.edges[*at];
            let Some(key) = name_key(edge) else { continue };
            let text = edge.properties[key].as_str().unwrap_or("");
            let is_call = edge.edge_type == "CALLS";
            // The pass of D takes `box` in `box.area(1)` for the function.
            let is_it = ends(text) || is_call && found.called && text == first;
            if !is_it || edge.properties.get(BEFORE).is_some() {
                continue;
            }
            edge.properties[key] = json!(found.name);
            edge.properties[BEFORE] = json!(found.module);
            if is_call == found.called {
                noted = true;
                break;
            }
        }
        if noted || !adds {
            continue;
        }
        let properties = match found.called {
            true => json!({ "callee_name": found.name, "callee_text": found.text }),
            false => json!({ "ref_name": found.name }),
        };
        let mut edge = ExtractedEdge {
            edge_type: if found.called { "CALLS" } else { "USAGE" }.into(),
            source_qualified_name: file.clone(),
            target_qualified_name: format!("{file_path}::__ref__::{}", found.name),
            file_path: file_path.to_string(),
            line: found.line,
            properties,
        };
        edge.properties[BEFORE] = json!(found.module);
        added.push(edge);
    }
    for edge in &mut result.edges {
        let Some(key) = name_key(edge).filter(|_| edge.properties.get(BEFORE).is_none()) else {
            continue;
        };
        if edge.properties.get("member").is_some() {
            continue;
        }
        let single = edge.properties[key].as_str();
        if let Some((module, name)) = single.and_then(|name| names.single.get(name)) {
            edge.properties[key] = json!(name);
            edge.properties[BEFORE] = json!(module);
        }
    }
    result.edges.extend(added);
}
