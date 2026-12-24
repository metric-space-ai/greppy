//! Attributes that no declaration names: `self.size = 1` in Python,
//! `this.size = 1` in JavaScript and `@size = 1` in Ruby. The first assignment
//! in a class defines them.

use std::collections::{HashMap, HashSet};

use serde_json::json;
use tree_sitter::Node;

use crate::extract::{node_text, ExtractedEdge, ExtractedNode, ExtractionResult};
use crate::scopes::OWN;
use crate::up::Up;

/// An attribute that is written or, in Ruby, read.
struct Mention<'t> {
    name: &'t str,
    node: Node<'t>,
    is_written: bool,
    /// Whether the method around it makes the object.
    makes: bool,
}

pub(crate) fn covers(language: &str) -> bool {
    matches!(language, "javascript" | "python" | "ruby")
}

/// `path` says which type of the file is around a line.
pub(crate) fn define<'p>(
    language: &str,
    source: &[u8],
    root: Node<'_>,
    file_path: &str,
    path: impl Fn(u32) -> Option<&'p str>,
    result: &mut ExtractionResult,
) {
    let mut of_class: Vec<(Node<'_>, Vec<Mention<'_>>)> = Vec::new();
    let mut place: HashMap<usize, usize> = HashMap::new();
    crate::members::each(root, &mut |node| {
        if let Some((class, mention)) = mentioned(language, source, node) {
            let at = *place.entry(class.id()).or_insert_with(|| {
                of_class.push((class, Vec::new()));
                of_class.len() - 1
            });
            of_class[at].1.push(mention);
        }
    });
    if of_class.is_empty() {
        return;
    }
    let known: HashSet<String> = result
        .nodes
        .iter()
        .map(|node| node.qualified_name.clone())
        .collect();
    let mut members: HashMap<String, HashSet<&str>> = HashMap::new();
    let mut added = Vec::new();
    for (class, mentions) in &of_class {
        let line = |node: Node<'_>| node.start_position().row as u32 + 1;
        let Some(path) = path(line(mentions[0].node)) else {
            continue;
        };
        let bases = bases(language, source, *class);
        let own = members.entry(path.to_string()).or_default();
        let mut first: HashMap<&str, &Mention<'_>> = HashMap::new();
        for mention in mentions.iter().filter(|mention| mention.is_written) {
            // What a class of another file has is not to be told from here.
            if (bases.is_empty() || mention.makes) && own.insert(mention.name) {
                first.insert(mention.name, mention);
            }
        }
        let mut defined: Vec<_> = first.into_values().collect();
        defined.sort_unstable_by_key(|mention| mention.node.start_byte());
        for mention in defined {
            let qualified_name = format!("{file_path}::{path}::{}", mention.name);
            let inherited = bases
                .iter()
                .any(|base| known.contains(&format!("{file_path}::{base}::{}", mention.name)));
            if known.contains(&qualified_name) || inherited {
                continue;
            }
            added.push(ExtractedNode {
                label: "Field".into(),
                name: mention.name.to_string(),
                qualified_name,
                file_path: file_path.to_string(),
                start_line: line(mention.node),
                end_line: line(mention.node),
                properties: json!({ "attribute": true }),
            });
        }
    }
    if language == "ruby" {
        uses(file_path, &of_class, &added, result);
    }
    result.nodes.extend(added);
}

/// `self.size = 1` defines `size` and is no use of it.
pub(crate) fn leave_out(language: &str, source: &[u8], result: &mut ExtractionResult) {
    if !covers(language) {
        return;
    }
    let is_attribute = |node: &&ExtractedNode| node.properties.get("attribute").is_some();
    let attributes = result.nodes.iter().filter(is_attribute);
    // With how many other objects have one of the name in the line.
    let mut others: HashMap<(u32, String), usize> = attributes
        .map(|node| ((node.start_line, node.name.clone()), 0))
        .collect();
    if others.is_empty() {
        return;
    }
    let lines: Vec<&[u8]> = source.split(|byte| *byte == b'\n').collect();
    for ((line, name), count) in &mut others {
        let line = lines.get(*line as usize - 1).copied().unwrap_or_default();
        *count = crate::reads::mentions(line, name.as_bytes(), Some(b'.')).saturating_sub(1);
    }
    let mut kept: HashMap<(u32, String), usize> = HashMap::new();
    // The one on the left comes first and goes.
    result.edges.reverse();
    result.edges.retain(|edge| {
        let has = |key: &str| edge.properties.get(key).is_some();
        let name = edge.properties.get("ref_name");
        let Some(name) = name.and_then(|name| name.as_str()).filter(|_| !has("bare")) else {
            return true;
        };
        let key = (edge.line, name.to_string());
        let Some(others) = others.get(&key) else {
            return true;
        };
        let kept = kept.entry(key).or_default();
        *kept += 1;
        *kept <= *others && !has(crate::reads::READ)
    });
    result.edges.reverse();
}

/// Ruby has no other way to an attribute than its name in the class.
fn uses(
    file_path: &str,
    of_class: &[(Node<'_>, Vec<Mention<'_>>)],
    added: &[ExtractedNode],
    result: &mut ExtractionResult,
) {
    let mut definitions: Vec<_> = result
        .nodes
        .iter()
        .filter(|node| crate::values::holds_code(&node.label))
        .map(|node| (node.start_line, node.end_line, &*node.qualified_name))
        .collect();
    definitions.sort_by_key(|(start, end, _)| (*start, std::cmp::Reverse(*end)));
    let mut edges = Vec::new();
    for (class, mentions) in of_class {
        let (from, to) = (class.start_position().row, class.end_position().row);
        let fields: HashMap<&str, &ExtractedNode> = added
            .iter()
            .filter(|node| (from..=to).contains(&(node.start_line as usize - 1)))
            .map(|node| (&*node.name, node))
            .collect();
        for mention in mentions {
            let line = mention.node.start_position().row as u32 + 1;
            let Some(field) = fields.get(mention.name) else {
                continue;
            };
            if field.start_line == line {
                continue;
            }
            let after = definitions.partition_point(|(start, ..)| *start <= line);
            let around = definitions[..after]
                .iter()
                .rev()
                .find(|(_, end, _)| *end >= line);
            edges.push(ExtractedEdge {
                edge_type: "USAGE".into(),
                source_qualified_name: around.map_or_else(
                    || format!("{file_path}::__file__"),
                    |(_, _, name)| (*name).to_string(),
                ),
                target_qualified_name: field.qualified_name.clone(),
                file_path: file_path.to_string(),
                line,
                properties: json!({ "ref_name": mention.name, OWN: true }),
            });
        }
    }
    result.edges.extend(edges);
}

/// The attribute that `node` is and the class that it is in.
fn mentioned<'t>(
    language: &str,
    source: &'t [u8],
    node: Node<'t>,
) -> Option<(Node<'t>, Mention<'t>)> {
    let field = |name| node.child_by_field_name(name);
    let name = match (language, node.kind()) {
        ("python", "attribute") => field("attribute")?,
        ("javascript", "member_expression") => field("property")?,
        ("ruby", "instance_variable") => node,
        _ => return None,
    };
    let object = field("object");
    let is_written = is_assigned(node);
    let is_ruby = language == "ruby";
    if !is_ruby && !is_written || name.kind() == "private_property_identifier" {
        return None;
    }
    // The outermost function that stands in the class itself.
    let mut method = None;
    let mut around = node.up();
    let class = loop {
        let at = around?;
        match (language, at.kind()) {
            ("python", "function_definition") => method = Some(at),
            ("javascript", "method_definition") => method = Some(at),
            // This has its own `this`.
            (
                "javascript",
                "function_expression"
                | "function_declaration"
                | "generator_function"
                | "generator_function_declaration",
            ) => return None,
            ("ruby", "method") => method = Some(at),
            // `@size` of the class and not of its objects.
            ("ruby", "singleton_method" | "singleton_class") => return None,
            ("python", "class_definition")
            | ("javascript", "class_declaration" | "class")
            | ("ruby", "class" | "module") => break at,
            _ => {}
        }
        around = at.up();
    };
    let method = method?;
    match language {
        "python" => {
            let mut first = method.child_by_field_name("parameters")?.named_child(0)?;
            if first.kind() == "typed_parameter" {
                first = first.named_child(0)?;
            }
            let object = object.filter(|object| object.kind() == "identifier")?;
            if first.kind() != "identifier" || node_text(source, first) != node_text(source, object)
            {
                return None;
            }
        }
        "javascript" if object?.kind() != "this" => return None,
        _ => {}
    }
    let maker = method.child_by_field_name("name")?;
    let makes = matches!(
        node_text(source, maker),
        "__init__" | "constructor" | "initialize"
    );
    let name = node_text(source, name);
    let mention = Mention {
        name,
        node,
        is_written,
        makes,
    };
    (!name.starts_with("__")).then_some((class, mention))
}

/// Whether `node` is what an assignment writes, alone or as one of several.
fn is_assigned(node: Node<'_>) -> bool {
    let mut part = node;
    while let Some(around) = part.up() {
        match around.kind() {
            "pattern_list" | "tuple_pattern" | "left_assignment_list" => part = around,
            "assignment" | "assignment_expression" | "operator_assignment" => {
                return around.child_by_field_name("left") == Some(part);
            }
            _ => return false,
        }
    }
    false
}

/// The names of the classes that `class` extends.
fn bases<'t>(language: &str, source: &'t [u8], class: Node<'t>) -> Vec<&'t str> {
    let all = match language {
        "python" => class.child_by_field_name("superclasses"),
        "ruby" => class.child_by_field_name("superclass"),
        _ => {
            let mut cursor = class.walk();
            let mut parts = class.named_children(&mut cursor);
            parts.find(|part| part.kind() == "class_heritage")
        }
    };
    let mut names = Vec::new();
    if let Some(all) = all {
        let mut cursor = all.walk();
        for base in all.named_children(&mut cursor) {
            let name = node_text(source, base);
            if base.kind() != "keyword_argument" && name != "object" {
                names.push(name.rsplit(['.', ':']).next().unwrap_or(name));
            }
        }
    }
    names
}
