//! What stands beside the functions and types of a file, constants, variables
//! and aliases, and where a type is named: in a signature, among the arguments
//! of a generic, in a cast.
//!
//! As [`crate::values`] for values, these fill in what the pass of the single
//! language has not noted.

use std::collections::{HashMap, HashSet};

use crate::up::Up;
use serde_json::json;
use tree_sitter::Node;

use crate::extract::{node_text, ExtractedEdge, ExtractedNode, ExtractionResult};

/// Kinds that hold more of the file's own definitions.
fn holds_definitions(kind: &str) -> bool {
    kind.starts_with("preproc_if")
        || kind.starts_with("preproc_el")
        || matches!(
            kind,
            "const_declaration"
                | "declaration_expression"
                | "declaration_list"
                | "expressions"
                | "linkage_specification"
                | "module_defn"
                | "module_definition"
                | "named_module"
                | "namespace"
                | "namespace_definition"
                | "template_declaration"
                | "var_declaration"
                | "var_spec_list"
        )
}

/// Languages that name these by a query of their own are not in here.
fn defines_here(language: &str) -> bool {
    matches!(
        language,
        "c" | "cpp"
            | "crystal"
            | "cuda"
            | "d"
            | "fsharp"
            | "gdscript"
            | "gleam"
            | "glsl"
            | "go"
            | "hlsl"
            | "julia"
            | "objc"
    )
}

/// Add the constants, variables and aliases of the file itself.
pub(crate) fn define(
    language: &str,
    source: &[u8],
    root: Node<'_>,
    file_path: &str,
    result: &mut ExtractionResult,
) {
    if !defines_here(language) {
        return;
    }
    let mut found: Vec<(&str, Node<'_>, Node<'_>)> = Vec::new();
    let mut open = vec![root];
    while let Some(around) = open.pop() {
        for node in around.named_children(&mut around.walk()) {
            let kind = node.kind();
            if holds_definitions(kind) {
                open.push(node);
                continue;
            }
            let mut names = Vec::new();
            let mut label = "Variable";
            match (language, kind) {
                ("go", "const_spec" | "var_spec") => {
                    names.extend(node.children_by_field_name("name", &mut node.walk()));
                }
                (_, "declaration") if language != "d" => {
                    let external = node
                        .named_children(&mut node.walk())
                        .any(|part| node_text(source, part) == "extern");
                    for declarator in node.children_by_field_name("declarator", &mut node.walk()) {
                        if !external || declarator.kind() == "init_declarator" {
                            names.extend(declared(declarator, "identifier"));
                        }
                    }
                }
                (_, "type_definition") if language != "fsharp" && language != "gleam" => {
                    label = "Type";
                    for declarator in node.children_by_field_name("declarator", &mut node.walk()) {
                        names.extend(declared(declarator, "type_identifier"));
                    }
                }
                ("cpp" | "cuda", "alias_declaration") => {
                    label = "Type";
                    names.extend(node.child_by_field_name("name"));
                }
                ("crystal", "const_assign") => names.extend(node.child_by_field_name("lhs")),
                ("d", "variable_declaration") => {
                    let declarators = node.named_children(&mut node.walk()).collect::<Vec<_>>();
                    let declarators = declarators
                        .iter()
                        .filter(|part| part.kind() == "declarator");
                    names.extend(declarators.filter_map(|part| part.named_child(0)));
                }
                ("fsharp", "function_or_value_defn") => {
                    let left = node
                        .named_child(0)
                        .filter(|left| left.kind() == "value_declaration_left");
                    names.extend(left.and_then(|left| only_name(left)));
                }
                ("julia", "const_statement") => {
                    names.extend(node.named_child(0).and_then(|value| value.named_child(0)));
                }
                ("gleam", "constant") => names.extend(node.child_by_field_name("name")),
                ("gdscript", "enum_definition") => {
                    label = "Enum";
                    names.extend(node.child_by_field_name("name"));
                }
                _ => {}
            }
            found.extend(names.into_iter().map(|name| (label, name, node)));
        }
    }
    let known: HashSet<(&str, Option<u32>)> = result
        .nodes
        .iter()
        .flat_map(|node| [(&*node.name, None), (&*node.name, Some(node.start_line))])
        .collect();
    let mut added = Vec::new();
    for (label, name, node) in found {
        let name = node_text(source, name);
        let is_name = name.chars().any(char::is_alphabetic)
            && name.chars().all(|c| c.is_alphanumeric() || c == '_');
        let line = node.start_position().row as u32 + 1;
        // `typedef struct Vec Vec;`
        let place = (label == "Variable").then_some(line);
        if !is_name || known.contains(&(name, place)) {
            continue;
        }
        added.push(ExtractedNode {
            label: label.into(),
            name: name.to_string(),
            qualified_name: format!("{file_path}::{label}::{name}"),
            file_path: file_path.to_string(),
            start_line: line,
            end_line: crate::last_line(node),
            properties: json!({}),
        });
    }
    result.nodes.extend(added);
}

/// The name in `*limits[3] = {1}`. A prototype declares, and defines nothing.
fn declared<'t>(declarator: Node<'t>, name: &str) -> Option<Node<'t>> {
    let mut node = declarator;
    for _ in 0..12 {
        if node.kind() == name {
            return Some(node);
        }
        let inner = node.child_by_field_name("declarator");
        if node.kind() == "function_declarator"
            && inner.is_none_or(|inner| inner.kind() != "parenthesized_declarator")
        {
            return None;
        }
        node = match node.kind() {
            "parenthesized_declarator" | "reference_declarator" => node.named_child(0)?,
            _ => inner?,
        };
    }
    None
}

/// The name in `left` when there is only one.
fn only_name(left: Node<'_>) -> Option<Node<'_>> {
    let mut node = left;
    while node.named_child_count() == 1 {
        node = node.named_child(0)?;
    }
    (node.kind() == "identifier").then_some(node)
}

/// How a use of the name `node` is entered, if it is one of a type here.
fn use_of(language: &str, source: &[u8], node: Node<'_>, known: &HashSet<&str>) -> Option<Use> {
    let kind = node.kind();
    let parent = node.up()?;
    let around = parent.kind();
    let is_field = |field: &str| parent.child_by_field_name(field) == Some(node);
    let is_later = || parent.named_child(0) != Some(node);
    let of_type = match (language, kind) {
        ("python" | "ruby" | "rust" | "php", _) => false,
        (_, "type_identifier") => {
            // `typedef int Low, *Pointer;`
            let named = around == "type_definition" && !is_field("type")
                || crate::extract::c_defines_type(node);
            !named && !around.ends_with("declarator") && !around.contains("type_parameter")
        }
        ("cpp" | "cuda", "namespace_identifier") => is_field("scope"),
        // `@Mark`, `@shop.Mark`, `[Mark]`
        ("java" | "groovy" | "csharp", "identifier") if is_in_annotation(node) => true,
        ("csharp", "identifier") => {
            is_field("type")
                || is_field("returns")
                || matches!(
                    around,
                    "array_type"
                        | "base_list"
                        | "constant_pattern"
                        | "nullable_type"
                        | "type_argument_list"
                        | "type_parameter_constraint"
                        | "typeof_expression"
                )
                || around == "as_expression" && is_later()
                || around == "member_access_expression"
                    && is_field("expression")
                    && node_text(source, node).starts_with(char::is_uppercase)
        }
        ("d" | "gdscript", "identifier") => around == "type",
        ("julia", "identifier") => {
            matches!(around, "typed_expression" | "typed_parameter") && is_later()
                || around.starts_with("parametrized_type")
        }
        ("kotlin", "identifier") => {
            around == "user_type"
                && node
                    .next_named_sibling()
                    .is_none_or(|next| next.kind() != "identifier")
        }
        ("haskell", "name") => !around.contains("import"),
        ("elm", "upper_case_identifier") => {
            parent.up().is_some_and(|of| of.kind() == "type_ref")
                && node.next_named_sibling().is_none()
        }
        ("crystal", "constant") => true,
        _ => false,
    };
    if of_type {
        return Some(Use::Type);
    }
    let of_name = match (language, kind) {
        ("elixir", "alias") => {
            let call = parent.up().filter(|_| around == "arguments");
            let target = call.and_then(|call| call.child_by_field_name("target"));
            let target = target.map_or("", |target| node_text(source, target));
            !matches!(target, "defmodule" | "alias" | "import" | "require" | "use")
        }
        // A constant as well: `const plain = Mark(0);`
        ("dart", "identifier") => is_in_annotation(node),
        ("erlang", "atom") => around == "record_name",
        ("erlang", "var") => around == "macro_call_expr",
        ("protobuf", "identifier") => {
            around == "message_or_enum_type" && node.next_named_sibling().is_none()
        }
        ("graphql", "name") => around == "named_type",
        ("prisma", "identifier") => around == "column_type",
        ("vhdl", "identifier") => {
            around == "name"
                && parent.up().is_some_and(|of| {
                    ["entity", "component"]
                        .iter()
                        .any(|field| of.child_by_field_name(field) == Some(parent))
                })
        }
        ("bash" | "zsh", "variable_name") => {
            around.ends_with("expansion") && known.contains(node_text(source, node))
        }
        _ => false,
    };
    of_name.then_some(Use::Name)
}

/// Whether `node` is the name of an annotation, and not what comes before it.
fn is_in_annotation(node: Node<'_>) -> bool {
    let mut name = node;
    let mut around = node.up();
    while let Some(path) = around.filter(|around| {
        matches!(
            around.kind(),
            "scoped_identifier" | "qualified_name" | "qualified"
        )
    }) {
        let count = path.named_child_count();
        if path.named_child(count.saturating_sub(1)) != Some(name) {
            return false;
        }
        (name, around) = (path, path.up());
    }
    around.is_some_and(|around| {
        matches!(
            around.kind(),
            "annotation" | "marker_annotation" | "attribute"
        ) && around.child_by_field_name("name") == Some(name)
    })
}

enum Use {
    Type,
    Name,
}

/// Add the uses of types that `result` has not got.
pub(crate) fn add_uses(
    language: &str,
    source: &[u8],
    root: Node<'_>,
    file_path: &str,
    result: &mut ExtractionResult,
) {
    let known: HashSet<&str> = result.nodes.iter().map(|node| &*node.name).collect();
    // `const Box: Make<Box> = ..`: the second one is the `interface Box`.
    let has_values = matches!(language, "typescript" | "tsx");
    let is_value = |node: &&ExtractedNode| has_values && node.label == "Variable";
    let place = |node: &'_ ExtractedNode| (node.start_line, node.name.clone());
    let values: HashSet<(u32, String)> = result.nodes.iter().filter(is_value).map(place).collect();
    let named: HashSet<(u32, &str)> = result
        .nodes
        .iter()
        .filter(|node| !is_value(node))
        .map(|node| (node.start_line, &*node.name))
        .collect();
    let mut seen: HashSet<(u32, &str)> = HashSet::new();
    for edge in &result.edges {
        for key in ["type_name", "ref_name", "callee_name"] {
            if let Some(name) = edge.properties.get(key).and_then(|name| name.as_str()) {
                seen.insert((edge.line, name));
            }
        }
    }
    let modules = if language == "elixir" {
        elixir_aliases(source, root)
    } else {
        HashMap::new()
    };
    let mut definitions: Vec<_> = result
        .nodes
        .iter()
        .filter(|node| crate::values::holds_code(&node.label))
        .map(|node| (node.start_line, node.end_line, &*node.qualified_name))
        .collect();
    definitions.sort_by_key(|(start, end, _)| (*start, std::cmp::Reverse(*end)));
    let mut edges = Vec::new();
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if node.is_named() && node.named_child_count() == 0 {
            let name = node_text(source, node);
            let line = node.start_position().row as u32 + 1;
            let used = use_of(language, source, node, &known);
            let is_itself = |used: &Use| {
                matches!(used, Use::Name) && has_values && values.contains(&(line, name.into()))
            };
            if let Some(used) = used.filter(|used| !is_itself(used)) {
                let (first, rest) = name.split_once('.').unwrap_or((name, ""));
                let full = modules.get(first).map(|module| match rest {
                    "" => module.clone(),
                    rest => format!("{module}.{rest}"),
                });
                let after = definitions.partition_point(|(start, ..)| *start <= line);
                let around = definitions[..after]
                    .iter()
                    .rev()
                    .find(|(_, end, _)| *end >= line);
                let mut add = |name: &str| {
                    let (edge_type, key) = match used {
                        Use::Type => ("TYPE_REF", "type_name"),
                        Use::Name => ("USAGE", "ref_name"),
                    };
                    let mut properties = json!({ key: name });
                    if language == "kotlin" {
                        properties["preserve_reference_kind"] = json!(true);
                    }
                    edges.push(ExtractedEdge {
                        edge_type: edge_type.into(),
                        source_qualified_name: around.map_or_else(
                            || format!("{file_path}::__file__"),
                            |(_, _, name)| (*name).to_string(),
                        ),
                        target_qualified_name: format!("{file_path}::__ref__::{name}"),
                        file_path: file_path.to_string(),
                        line,
                        properties,
                    });
                };
                let is_definition = named.contains(&(line, name))
                    && !(matches!(used, Use::Type)
                        && crate::values::is_after_name(language, source, &node.byte_range()));
                if !name.is_empty() && !is_definition && seen.insert((line, name)) {
                    add(full.as_deref().unwrap_or(name));
                }
                // `[Mark]` is short for `[MarkAttribute]`.
                if language == "csharp" && !name.ends_with("Attribute") && is_in_annotation(node) {
                    add(&format!("{name}Attribute"));
                }
            }
        }
        if cursor.goto_first_child() || cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                result.edges.extend(edges);
                return;
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

/// `Box` → `Shop.Box` after `alias Shop.Box`, `alias Shop.{Box, Low}` or
/// `alias Shop.Case, as: Box`.
fn elixir_aliases(source: &[u8], root: Node<'_>) -> HashMap<String, String> {
    let mut aliases = HashMap::new();
    let mut open = vec![root];
    while let Some(node) = open.pop() {
        open.extend(node.named_children(&mut node.walk()));
        let target = node.child_by_field_name("target");
        if node.kind() != "call" || target.map(|target| node_text(source, target)) != Some("alias")
        {
            continue;
        }
        let text = node_text(source, node).trim_start_matches("alias").trim();
        let (modules, name) = match text.split_once(", as:") {
            Some((module, name)) => (module, Some(name.trim())),
            None => (text, None),
        };
        let (start, ends) = match modules.split_once(".{") {
            Some((start, ends)) => (Some(start), ends.trim_end_matches('}')),
            None => (None, modules),
        };
        for end in ends.split(',').map(str::trim).filter(|end| !end.is_empty()) {
            let module = start.map_or(end.to_string(), |start| format!("{start}.{end}"));
            let last = end.rsplit('.').next().unwrap_or(end);
            aliases.insert(name.unwrap_or(last).to_string(), module);
        }
    }
    aliases
}
