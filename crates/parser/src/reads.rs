//! What a file reads from a value whose type it tells: `box.size`, where `size`
//! is a getter, a property or a field of the type of `box`. As a call, such a
//! read says whose member it means, and not only how that is called.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::extract::{ExtractedEdge, ExtractionResult};

/// Set where only the member of the type that was found can be meant, for no
/// other pass has noted the name.
pub const READ: &str = "read";

/// A member that is read, and what is known of the value before it.
#[derive(Debug, Clone)]
pub struct Read {
    pub(crate) line: u32,
    pub(crate) name: String,
    /// Nothing, if the file does not tell the type.
    pub(crate) member: Option<Value>,
    /// It is a field of the class around it, if that has one of the name.
    pub(crate) only_field: bool,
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
            told.push((*at, read.member.clone().unwrap_or_else(|| json!({}))));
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
    for (at, member) in told {
        result.edges[at].properties["member"] = member;
    }
    result.edges.extend(added);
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
