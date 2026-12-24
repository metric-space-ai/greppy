//! What a file reads from a value whose type it tells: `box.size`, where `size`
//! is a getter, a property or a field of the type of `box`. As a call, such a
//! read says whose member it means, and not only how that is called.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};
use tree_sitter::Node;

use crate::extract::{ExtractedEdge, ExtractionResult};
use crate::up::Up;

/// Set where only the member of the type that was found can be meant, for no
/// other pass has noted the name.
pub const READ: &str = "read";

/// Pairs of a line and the byte at which the name starts, for a line that has
/// the name several times: `a.size + b.size`.
pub const PLACES: &str = "places";

/// Lines that are longer are not looked through for each of their names.
const MAX_LINE: usize = 2_000;

/// A member that is read, and what is known of the value before it.
#[derive(Debug, Clone)]
pub struct Read {
    pub(crate) line: u32,
    /// The byte at which the name starts.
    pub(crate) start: usize,
    pub(crate) name: String,
    /// Nothing, if the file does not tell the type.
    pub(crate) member: Option<Value>,
    /// It is a field of the class around it, if that has one of the name.
    pub(crate) only_field: bool,
}

/// Endings of file names, which are no names of a module.
const FILES: [&str; 14] = [
    "py", "html", "txt", "json", "css", "js", "md", "xml", "po", "mo", "png", "jpg", "yml", "gz",
];

/// Python names functions and classes in strings, too: `"shop.cart.total"` for
/// `mock.patch` or a setting, `__all__ = ["total"]`, and `up: "Cart | None"`.
pub(crate) fn in_strings(source: &[u8], root: Node<'_>, result: &mut ExtractionResult) {
    let mut found = Vec::new();
    crate::members::each(root, &mut |node| {
        for (start, name, before) in names_in_string(source, node) {
            let line = source[node.start_byte()..start].iter();
            let line = line.filter(|byte| **byte == b'\n').count();
            found.push(Read {
                line: (node.start_position().row + line) as u32 + 1,
                start,
                name: name.to_string(),
                member: Some(json!({ "dotted": before })),
                only_field: false,
            });
        }
    });
    result.reads.extend(found);
}

/// The names that the Python string with the text `node` has of definitions:
/// where each starts, and the path before it.
pub fn names_in_string<'a>(source: &'a [u8], node: Node<'_>) -> Vec<(usize, &'a str, &'a str)> {
    let mut found = Vec::new();
    if node.kind() != "string_content" || node.end_byte() - node.start_byte() > 200 {
        return found;
    }
    let Ok(text) = std::str::from_utf8(&source[node.byte_range()]) else {
        return found;
    };
    let from = node.start_byte();
    if is_annotation(source, node) {
        let is_part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '.');
        let mut at = 0;
        // What stands in quotes in it is a value of a `Literal`.
        for (index, code) in text.split(['"', '\'']).enumerate() {
            let mut start = at;
            for path in code.split(|c| !is_part(c)).filter(|_| index % 2 == 0) {
                let (before, name) = path.rsplit_once('.').unwrap_or(("", path));
                let is_name = name.starts_with(|c: char| c.is_alphabetic() || c == '_');
                if is_name && !BUILT_IN.contains(&name) {
                    found.push((from + start + path.len() - name.len(), name, before));
                }
                start += path.len();
                start += code[start - at..].chars().next().map_or(0, char::len_utf8);
            }
            at += code.len() + 1;
        }
        return found;
    }
    let is_name = |part: &str| {
        !part.starts_with(|first: char| first.is_ascii_digit())
            && !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    if !text.split('.').all(is_name) || node.up().is_none_or(|up| up.named_child_count() > 3) {
        return found;
    }
    let Some((path, last)) = text.rsplit_once('.') else {
        if is_exported(source, node) {
            found.push((from, text, ""));
        }
        return found;
    };
    if FILES.contains(&last) {
        return found;
    }
    found.push((from + path.len() + 1, last, path));
    // The class of `"shop.cart.Cart.total"`
    if let Some((module, class)) = path.rsplit_once('.') {
        if class.starts_with(|first: char| first.is_ascii_uppercase()) {
            found.push((from + module.len() + 1, class, module));
        }
    }
    found
}

/// Types that no project defines.
const BUILT_IN: [&str; 14] = [
    "None", "str", "int", "float", "bool", "bytes", "list", "dict", "set", "tuple", "type",
    "object", "Any", "Optional",
];

/// Whether the string is read as a type: `up: "Cart"`, `cast("Cart", x)`, or the
/// class that `ForeignKey("Cart")` of an ORM leads to.
fn is_annotation(source: &[u8], string: Node<'_>) -> bool {
    let text = |node: Node<'_>| std::str::from_utf8(&source[node.byte_range()]).unwrap_or("");
    let last = |node: Node<'_>| text(node).rsplit('.').next().unwrap_or("").to_string();
    let Some(whole) = string.up().filter(|whole| whole.kind() == "string") else {
        return false;
    };
    let (mut inner, mut around) = (whole, whole.up());
    while let Some(node) = around {
        match node.kind() {
            "type" if node.up().is_some_and(|up| up.kind() != "type_parameter") => return true,
            "argument_list" if inner == whole && node.named_child(0) == Some(whole) => {
                let called = node
                    .up()
                    .and_then(|call| call.child_by_field_name("function"));
                return called.is_some_and(|called| {
                    matches!(
                        &*last(called),
                        "cast"
                            | "ForeignKey"
                            | "OneToOneField"
                            | "ManyToManyField"
                            | "relationship"
                    )
                });
            }
            "keyword_argument" => {
                let name = node.child_by_field_name("name");
                return name.is_some_and(|name| text(name) == "bound");
            }
            "generic_type" | "subscript" => {
                let of = node.named_child(0);
                if of.is_some_and(|of| matches!(&*last(of), "Literal" | "Annotated")) {
                    return false;
                }
            }
            "type"
            | "type_parameter"
            | "binary_operator"
            | "union_type"
            | "list"
            | "tuple"
            | "parenthesized_expression"
            | "expression" => {}
            _ => return false,
        }
        (inner, around) = (node, node.up());
    }
    false
}

/// Whether the string stands in `__all__ = [..]` of a file.
fn is_exported(source: &[u8], string: Node<'_>) -> bool {
    let mut around = string.up();
    while let Some(node) = around {
        match node.kind() {
            "string" | "list" | "tuple" => around = node.up(),
            "assignment" | "augmented_assignment" => {
                let left = node.child_by_field_name("left");
                return left.is_some_and(|left| &source[left.byte_range()] == b"__all__");
            }
            _ => return false,
        }
    }
    false
}

/// Write the reads of `result` to its uses, and add those that it has not got.
pub(crate) fn enter(language: &str, source: &[u8], file_path: &str, result: &mut ExtractionResult) {
    let mut reads = std::mem::take(&mut result.reads);
    if reads.iter().any(|read| read.only_field) {
        let nodes = || result.nodes.iter();
        let types: HashSet<&str> = nodes()
            .filter(|node| crate::members::is_type(&node.label))
            .map(|node| &*node.name)
            .collect();
        // Swift and Scala have variables in their classes.
        let is_field = |node: &&crate::extract::ExtractedNode| {
            let mut path = node.qualified_name.rsplit("::").skip(1);
            node.label == "Field"
                || node.label == "Variable" && path.next().is_some_and(|of| types.contains(of))
        };
        let fields: HashSet<&str> = nodes().filter(is_field).map(|node| &*node.name).collect();
        reads.retain(|read| !read.only_field || fields.contains(&*read.name));
    }
    if reads.is_empty() {
        return;
    }
    let mut in_line: HashMap<(u32, &str), usize> = HashMap::new();
    for read in &reads {
        *in_line.entry((read.line, &read.name)).or_default() += 1;
    }
    let lines: Vec<&[u8]> = source.split(|byte| *byte == b'\n').collect();
    // `length + other.length`: which use is which, the line does not tell.
    let is_alone = |line: u32, name: &str| {
        let text = lines.get(line as usize - 1).copied().unwrap_or_default();
        in_line.get(&(line, name)) >= Some(&mentions(text, name.as_bytes(), None))
    };
    let mut known: HashMap<(u32, &str), Vec<usize>> = HashMap::new();
    for (at, edge) in result.edges.iter().enumerate() {
        let is_use = matches!(&*edge.edge_type, "USAGE" | "USES");
        let has = |key: &str| edge.properties.get(key).is_some();
        let name = edge.properties.get("ref_name").and_then(Value::as_str);
        if let Some(name) = name.filter(|_| is_use && !has("bare") && !has("member")) {
            known.entry((edge.line, name)).or_default().push(at);
        }
    }
    let mut definitions: Vec<_> = result
        .nodes
        .iter()
        .filter(|node| crate::values::holds_code(&node.label))
        .map(|node| (node.start_line, node.end_line, &*node.qualified_name))
        .collect();
    definitions.sort_by_key(|(start, end, _)| (*start, std::cmp::Reverse(*end)));
    let mut places: HashMap<(u32, &str), Vec<&Read>> = HashMap::new();
    for read in &reads {
        let all = places.entry((read.line, &*read.name)).or_default();
        all.push(read);
    }
    let places_of = |read: &Read| {
        let all = &places[&(read.line, &*read.name)];
        let same = all.iter().filter(|other| other.member == read.member);
        is_one_of_several(source, read.start, &read.name).then(|| {
            let places = same.map(|other| json!([read.line, other.start]));
            Value::Array(places.collect())
        })
    };
    let mut seen: HashMap<(u32, &str), Vec<&Option<Value>>> = HashMap::new();
    let (mut told, mut added) = (Vec::new(), Vec::new());
    for read in &reads {
        let key = (read.line, &*read.name);
        let before = seen.entry(key).or_default();
        if before.contains(&&read.member) {
            continue;
        }
        let uses = known.get(&key).filter(|_| is_alone(read.line, &read.name));
        if let Some(at) = uses.and_then(|uses| uses.get(before.len())) {
            let member = read.member.clone().unwrap_or_else(|| json!({}));
            told.push((*at, member, places_of(read)));
            before.push(&read.member);
            continue;
        }
        before.push(&read.member);
        let Some(member) = &read.member else {
            continue;
        };
        let after = definitions.partition_point(|(start, ..)| *start <= read.line);
        let around = definitions[..after]
            .iter()
            .rev()
            .find(|(_, end, _)| *end >= read.line);
        let mut properties = json!({ "ref_name": read.name, "member": member });
        properties[READ] = json!(true);
        if let Some(places) = places_of(read) {
            properties[PLACES] = places;
        }
        // Kotlin keeps the kinds of its uses apart.
        let edge_type = match language {
            "kotlin" => {
                properties["preserve_reference_kind"] = json!(true);
                "USES"
            }
            _ => "USAGE",
        };
        added.push(ExtractedEdge {
            edge_type: edge_type.into(),
            source_qualified_name: around.map_or_else(
                || format!("{file_path}::__file__"),
                |(_, _, name)| (*name).to_string(),
            ),
            target_qualified_name: format!("{file_path}::__ref__::{}", read.name),
            file_path: file_path.to_string(),
            line: read.line,
            properties,
        });
    }
    for (at, member, places) in told {
        result.edges[at].properties["member"] = member;
        if let Some(places) = places {
            result.edges[at].properties[PLACES] = places;
        }
    }
    result.edges.extend(added);
}

/// Whether the line that has `name` at the byte `start` has it more than once.
pub(crate) fn is_one_of_several(source: &[u8], start: usize, name: &str) -> bool {
    let is_end = |byte: &u8| *byte == b'\n';
    let before = &source[start.saturating_sub(MAX_LINE)..start];
    let after = &source[start..source.len().min(start + MAX_LINE)];
    let first = before.iter().rposition(is_end);
    let last = after.iter().position(is_end);
    let from = start - before.len() + first.map_or(0, |at| at + 1);
    let to = start + last.unwrap_or(after.len());
    mentions(&source[from..to], name.as_bytes(), None) > 1
}

/// How often `name` stands in `line` as a word, after `sign` if there is one.
pub(crate) fn mentions(line: &[u8], name: &[u8], sign: Option<u8>) -> usize {
    let is_part = |byte: Option<&u8>| {
        byte.is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte >= 0x80)
    };
    let starts = line.windows(name.len().max(1)).enumerate();
    starts
        .filter(|(at, word)| {
            let before = at.checked_sub(1).and_then(|before| line.get(before));
            *word == name
                && !is_part(before)
                && (sign.is_none() || before == sign.as_ref())
                && !is_part(line.get(at + name.len()))
        })
        .count()
}
