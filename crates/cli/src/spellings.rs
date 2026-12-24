//! Places that name a definition by less or more than its name: `"run"` in
//! Python's `__all__`, `[Tag]` for C#'s `TagAttribute`, `Lid` for Elixir's
//! `App.Lid` after `alias App.Lid`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use greppy_core::Result;
use greppy_edit::verbs::Replacement;
use greppy_parser::SyntaxNode;
use greppy_store::{Node, Store};

use crate::member_rename::{lines_of, MemberRename};

const LIMIT: usize = 100_000;

/// What to change by file, beside the name itself.
pub(crate) type Others = BTreeMap<String, Vec<Replacement>>;

/// The places that `rename` finds by no name.
pub(crate) fn others(store: &Store, root: &Path, def: &Node, new: &str) -> Result<Others> {
    let old = def.name.as_str();
    let mut found = Others::new();
    let is_public = !matches!(&*def.label, "Method" | "Field");
    if def.file_path.ends_with(".py") && is_public {
        let mut files = BTreeSet::from([def.file_path.clone()]);
        for edge in store.incoming_edges(def.id, Some("IMPORTS"), LIMIT)? {
            let name = |key: &str| edge.properties.get(key).and_then(|name| name.as_str());
            if name("imported_name") == Some(old) {
                files.extend(store.get_node(edge.source_id)?.map(|node| node.file_path));
            }
        }
        for file in files {
            each_leaf(root, &file, &mut |source, leaf| {
                if text(source, leaf) == old
                    && leaf.kind() == "string_content"
                    && is_exported(source, leaf)
                {
                    let all = found.entry(file.clone()).or_default();
                    all.push((leaf.start_byte(), leaf.end_byte(), new.to_string()));
                }
            });
        }
    }
    if def.file_path.ends_with(".py") {
        // `mock.patch("shop.cart.total")`
        let mut exact: BTreeMap<(String, usize), BTreeSet<usize>> = BTreeMap::new();
        for edge in store.incoming_edges(def.id, None, LIMIT)? {
            let places = edge.properties.get(greppy_parser::reads::PLACES);
            let Some(places) = places.and_then(|places| places.as_array()) else {
                continue;
            };
            if let Some(node) = store.get_node(edge.source_id)? {
                for pair in places {
                    let at = |index: usize| pair.get(index)?.as_u64().map(|at| at as usize);
                    if let (Some(line), Some(start)) = (at(0), at(1)) {
                        let all = exact.entry((node.file_path.clone(), line)).or_default();
                        all.insert(start);
                    }
                }
            }
        }
        for (file, lines) in used_on(store, def)? {
            each_leaf(root, &file, &mut |source, leaf| {
                let line = leaf.start_position().row + 1;
                if leaf.kind() != "string_content" || !lines.contains(&line) {
                    return;
                }
                let exact = exact.get(&(file.clone(), line));
                let mut start = leaf.start_byte();
                let dotted = text(source, leaf);
                for (index, part) in dotted.split('.').enumerate() {
                    let is_meant = exact.is_none_or(|exact| exact.contains(&start));
                    if index > 0 && part == old && is_meant {
                        let all = found.entry(file.clone()).or_default();
                        all.push((start, start + part.len(), new.to_string()));
                    }
                    start += part.len() + 1;
                }
            });
        }
    }
    if let (Some(short), true) = (
        old.strip_suffix("Attribute"),
        def.file_path.ends_with(".cs"),
    ) {
        let new = new.strip_suffix("Attribute").unwrap_or(new);
        for (file, lines) in used_on(store, def)? {
            each_leaf(root, &file, &mut |source, leaf| {
                let line = leaf.start_position().row + 1;
                if text(source, leaf) == short && lines.contains(&line) && names_attribute(leaf) {
                    let all = found.entry(file.clone()).or_default();
                    all.push((leaf.start_byte(), leaf.end_byte(), new.to_string()));
                }
            });
        }
    }
    Ok(found)
}

/// The lines that use `def`, by file.
fn used_on(store: &Store, def: &Node) -> Result<BTreeMap<String, BTreeSet<usize>>> {
    let mut lines: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    for edge in store.incoming_edges(def.id, None, LIMIT)? {
        if let Some(node) = store.get_node(edge.source_id)? {
            let lines = lines.entry(node.file_path).or_default();
            lines.extend(lines_of(&edge.properties));
        }
    }
    Ok(lines)
}

/// The new name of an Elixir module in full: `Cap` is `App.Cap` for `App.Lid`.
pub(crate) fn full_name(def: &Node, new: &str) -> Option<String> {
    let (before, _) = def.name.rsplit_once('.')?;
    (is_elixir(&def.file_path) && !new.contains('.')).then(|| format!("{before}.{new}"))
}

fn is_elixir(file: &str) -> bool {
    file.ends_with(".ex") || file.ends_with(".exs")
}

/// All places of an Elixir module, whose name is one in the whole project.
pub(crate) fn module_in_elixir(
    store: &Store,
    root: &Path,
    def: &Node,
    new: &str,
) -> Result<Option<(MemberRename, Others)>> {
    let old = def.name.as_str();
    if !is_elixir(&def.file_path) || !old.starts_with(char::is_uppercase) {
        return Ok(None);
    }
    let split = |name: &str| {
        let (before, last) = name.rsplit_once('.').unwrap_or(("", name));
        (before.to_string(), last.to_string())
    };
    let ((before, last), (new_before, new_last)) = (split(old), split(new));
    let mut plan = MemberRename::default();
    let mut found = Others::new();
    let mut left = BTreeSet::new();
    for state in store.list_file_states(&def.project)? {
        let file = state.rel_path;
        if !is_elixir(&file) {
            continue;
        }
        let (mut whole, mut short) = (Vec::new(), Vec::new());
        // Whether `Lid` alone is `App.Lid` in this file.
        let mut is_short = false;
        each_leaf(root, &file, &mut |source, leaf| {
            if leaf.kind() != "alias" {
                return;
            }
            let name = text(source, leaf);
            let place = (leaf.start_byte(), leaf.end_byte());
            if name == old {
                whole.push(place);
                is_short |= is_alias(source, leaf);
                return;
            }
            let first = name.split('.').next().unwrap_or(name);
            if first != last || before.is_empty() {
                return;
            }
            match group(source, leaf) {
                // `alias App.{Lid, Box}`
                Some(group) if group == before => {
                    is_short = true;
                    if new_before == before {
                        short.push((place.0, place.0 + first.len()));
                    } else {
                        left.insert((file.clone(), leaf.start_position().row + 1));
                    }
                }
                Some(_) => {}
                None => short.push((place.0, place.0 + first.len())),
            }
        });
        if !whole.is_empty() {
            plan.scopes.insert(file.clone(), whole);
        }
        if is_short && !short.is_empty() && last != new_last {
            let all = short.into_iter();
            let all = all.map(|(start, end)| (start, end, new_last.clone()));
            found.insert(file, all.collect());
        }
    }
    if !left.is_empty() {
        let places = crate::member_rename::listed(&left);
        plan.notes
            .push(format!("still `{last}` of `{before}` in a list: {places}"));
    }
    Ok(Some((plan, found)))
}

fn text<'a>(source: &'a [u8], node: SyntaxNode<'_>) -> &'a str {
    std::str::from_utf8(&source[node.byte_range()]).unwrap_or("")
}

fn each_leaf(root: &Path, file: &str, visit: &mut dyn FnMut(&[u8], SyntaxNode<'_>)) {
    let Ok(source) = std::fs::read(root.join(file)) else {
        return;
    };
    let language = greppy_parser::language_of(Path::new(file), &source);
    let Some((_, tree)) = greppy_parser::script::code_tree(language, &source) else {
        return;
    };
    let mut cursor = tree.walk();
    loop {
        if cursor.node().child_count() == 0 {
            visit(&source, cursor.node());
        }
        if cursor.goto_first_child() || cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                return;
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

/// Whether the string stands in `__all__ = [..]` or `__all__.append(..)`.
fn is_exported(source: &[u8], string: SyntaxNode<'_>) -> bool {
    let mut around = string.parent();
    while let Some(node) = around {
        let target = match node.kind() {
            "string" | "list" | "tuple" | "argument_list" | "binary_operator"
            | "expression_list" => None,
            "assignment" | "augmented_assignment" => node.child_by_field_name("left"),
            "call" => {
                let function = node.child_by_field_name("function");
                function.and_then(|function| function.child_by_field_name("object"))
            }
            _ => return false,
        };
        if let Some(target) = target {
            return text(source, target) == "__all__";
        }
        around = node.parent();
    }
    false
}

/// Whether the name is that of an attribute, `[Tag]` or `[Shop.Tag(1)]`.
fn names_attribute(name: SyntaxNode<'_>) -> bool {
    let mut node = name;
    while let Some(around) = node.parent() {
        if around.child_by_field_name("name") != Some(node) {
            return false;
        }
        if around.kind() == "attribute" {
            return true;
        }
        node = around;
    }
    false
}

/// Whether the module is what `alias` gives its short name, with no `as:`.
fn is_alias(source: &[u8], module: SyntaxNode<'_>) -> bool {
    let arguments = module.parent().filter(|node| node.kind() == "arguments");
    let call = arguments.and_then(|arguments| arguments.parent());
    let target = call.and_then(|call| call.child_by_field_name("target"));
    target.is_some_and(|target| text(source, target) == "alias")
        && arguments.is_some_and(|arguments| arguments.named_child_count() == 1)
}

/// `App` for the `Lid` of `App.{Lid, Box}`.
fn group<'a>(source: &'a [u8], module: SyntaxNode<'_>) -> Option<&'a str> {
    let list = module.parent().filter(|node| node.kind() == "tuple")?;
    let dot = list.parent().filter(|node| node.kind() == "dot")?;
    dot.child_by_field_name("left")
        .map(|left| text(source, left))
}
