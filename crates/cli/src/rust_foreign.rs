//! Rust names of the standard library and of other crates that the project does
//! not have, told by the imports of their file.

use greppy_indexer::foreign::ForeignCrates;
use greppy_parser::{SyntaxNode, SyntaxTree};

const STANDARD: [&str; 5] = ["std", "core", "alloc", "::std", "::core"];
const MAX_NAMES: usize = 4096;

/// Whether the name at `site` is one of another crate: `channel` in
/// `mpsc::channel()` below `use std::sync::mpsc;`. What no import tells is not.
pub(crate) fn names_foreign(
    tree: &SyntaxTree,
    source: &[u8],
    site: (usize, usize),
    crates: &ForeignCrates,
) -> bool {
    // `loom::std` in tokio: which one is meant is hard to tell.
    let has = |module: &[u8]| source.windows(module.len()).any(|bytes| bytes == module);
    if [&b"mod std"[..], b"mod core", b"mod alloc"]
        .into_iter()
        .any(has)
    {
        return false;
    }
    let is_foreign = |name: &str, is_import: bool| {
        STANDARD.contains(&name)
            || crates.has(name, is_import) && !has(format!("mod {name}").as_bytes())
    };
    let is_import = |name: &str| is_foreign(name, true);
    let text = |node: SyntaxNode| std::str::from_utf8(&source[node.byte_range()]).unwrap_or("");
    let Some(name) = tree.root_node().descendant_for_byte_range(site.0, site.1) else {
        return false;
    };
    if let Some(root) = root_of_import(name) {
        return is_import(text(root));
    }
    let start = start_of_path(name);
    let is_alone = start == name;
    let segment = text(start);
    if !is_alone && is_foreign(segment, false) {
        return true;
    }
    let mut around = name.parent();
    while let Some(scope) = around {
        if matches!(scope.kind(), "block" | "declaration_list" | "source_file") {
            let mut cursor = scope.walk();
            let imports = scope.named_children(&mut cursor);
            let mut bound = Imports::default();
            for import in imports.filter(|item| item.kind() == "use_declaration") {
                if let Some(path) = import.child_by_field_name("argument") {
                    bindings(path, None, segment, (&text, &is_import), &mut bound);
                }
            }
            if !bound.named.is_empty() {
                return bound.named.iter().all(|is_foreign| *is_foreign);
            }
            let of_module = scope.parent().is_none_or(|of| of.kind() == "mod_item");
            // `use super::*;` in `mod tests { .. }`: what stands around it.
            let of_outer =
                of_module && bound.has_all_of_outer && scope.kind() == "declaration_list";
            if bound.has_all_of_some || of_module && !of_outer {
                return false;
            }
        }
        around = scope.parent();
    }
    false
}

/// `std` for a name in `use std::sync::{mpsc, Arc}`, and `None` elsewhere.
fn root_of_import(name: SyntaxNode) -> Option<SyntaxNode> {
    let mut first = name;
    let mut around = name;
    loop {
        match around.kind() {
            "use_declaration" => break,
            "block" | "source_file" | "declaration_list" => return None,
            "scoped_use_list" | "scoped_identifier" => {
                first = around.child_by_field_name("path").unwrap_or(first);
            }
            _ => {}
        }
        around = around.parent()?;
    }
    Some(first_segment(first))
}

/// `mpsc` for `channel` in `mpsc::channel`, in a macro as well.
fn start_of_path(name: SyntaxNode) -> SyntaxNode {
    let mut start = name;
    while let Some(path) = start.parent() {
        let is_end = path.child_by_field_name("name") == Some(start);
        if !path.kind().starts_with("scoped_") || !is_end {
            break;
        }
        let Some(before) = path.child_by_field_name("path") else {
            return path;
        };
        return first_segment(before);
    }
    while let Some(before) = start.prev_sibling().filter(|colons| colons.kind() == "::") {
        match before.prev_sibling() {
            Some(segment) if segment.kind() == "identifier" => start = segment,
            _ => return before,
        }
    }
    start
}

fn first_segment(mut path: SyntaxNode) -> SyntaxNode {
    while path.kind().starts_with("scoped_") {
        match path.child_by_field_name("path") {
            Some(before) => path = before,
            None => break,
        }
    }
    path
}

#[derive(Default)]
struct Imports {
    /// Whether each import of the name is one of another crate.
    named: Vec<bool>,
    /// `use wire::*;`, which may have the name or not.
    has_all_of_some: bool,
    /// `use super::*;`
    has_all_of_outer: bool,
}

/// The text of a name, and whether it is that of another crate.
type Tell<'f, 'a> = (
    &'f dyn Fn(SyntaxNode<'a>) -> &'a str,
    &'f dyn Fn(&str) -> bool,
);

fn bindings<'a>(
    path: SyntaxNode<'a>,
    root: Option<bool>,
    wanted: &str,
    tell: Tell<'_, 'a>,
    bound: &mut Imports,
) {
    let (text, is_foreign) = tell;
    let foreign = |path| root.unwrap_or_else(|| is_foreign(text(first_segment(path))));
    match path.kind() {
        "scoped_use_list" => {
            let before = path.child_by_field_name("path");
            let root = before.map(foreign).or(root);
            if let Some(list) = path.child_by_field_name("list") {
                bindings(list, root, wanted, tell, bound);
            }
        }
        "use_list" => {
            let mut cursor = path.walk();
            for item in path.named_children(&mut cursor).take(MAX_NAMES) {
                bindings(item, root, wanted, tell, bound);
            }
        }
        "use_as_clause" => {
            if path.child_by_field_name("alias").map(text) == Some(wanted) {
                bound
                    .named
                    .extend(path.child_by_field_name("path").map(foreign));
            }
        }
        "use_wildcard" if text(path) == "super::*" && root.is_none() => {
            bound.has_all_of_outer = true;
        }
        "use_wildcard" => bound.has_all_of_some = true,
        _ => {
            let name = path.child_by_field_name("name").unwrap_or(path);
            if text(name) == wanted {
                bound.named.push(foreign(path));
            }
        }
    }
}
