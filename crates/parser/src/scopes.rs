//! Every definition of a file under a name of its own.
//!
//! The passes name a definition after its file, its class and itself. `Meta` of
//! two models, `wrapper` of two decorators and `P` of two namespaces were one
//! entry then, and the last one replaced the others. Here each is named after
//! what it stands in: `models.py::Book::Meta`. Several of one name at one place,
//! such as overloads, are counted: `over`, `over#2`.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{json, Value};

use crate::extract::{ExtractedEdge, ExtractedNode, ExtractionResult};

/// The property of a further overload, with the name of the first one.
pub const OVERLOAD_OF: &str = "overload_of";
/// The property of an edge whose target is named in full.
pub const OWN: &str = "own";
/// The property of a use with the type that it names before: `Author` for the
/// `Meta` of `Author.Meta`.
pub const WITHIN: &str = "within";
/// Where a definition begins in its line; only the parser needs it.
pub(crate) const COLUMN: &str = "column";

/// The label of a `mod` or `namespace`: no definition of its own, but what is
/// declared in it is named after it.
const SCOPE: &str = "scope";

pub(crate) fn scope(file_path: &str, name: &str, lines: (usize, usize)) -> ExtractedNode {
    let (start, end) = (lines.0 as u32 + 1, lines.1 as u32 + 1);
    ExtractedNode {
        label: SCOPE.into(),
        name: name.replace("::", "."),
        qualified_name: format!("{file_path}::{SCOPE}::{start}:{end}:{name}"),
        file_path: file_path.to_string(),
        start_line: start,
        end_line: end,
        properties: json!({}),
    }
}

/// What is set again and again and not defined several times: the last stays.
fn is_set(label: &str) -> bool {
    matches!(
        label,
        "Variable"
            | "Field"
            | "Property"
            | "Parameter"
            | "Key"
            | "Command"
            | "Import"
            | "File"
            | "Module"
    ) || label.starts_with("Enum") && label != "Enum"
}

fn is_type(label: &str) -> bool {
    matches!(
        label,
        "Class" | "Struct" | "Interface" | "Trait" | "Enum" | "Type" | "Object" | "Protocol"
    )
}

/// Whether a name alone reaches what stands in a class around it.
fn sees_members(language: &str) -> bool {
    !matches!(
        language,
        "python" | "javascript" | "typescript" | "tsx" | "go" | "rust" | "php" | "lua"
    )
}

pub(crate) fn separate(
    language: &str,
    source: &[u8],
    file_path: &str,
    result: &mut ExtractionResult,
) {
    name_apart(language, source, file_path, result);
    result.nodes.retain(|node| node.label != SCOPE);
    let nodes = result.nodes.iter_mut().map(|node| &mut node.properties);
    let edges = result.edges.iter_mut().map(|edge| &mut edge.properties);
    for properties in nodes.chain(edges) {
        if let Some(properties) = properties.as_object_mut() {
            properties.remove(COLUMN);
        }
    }
}

fn name_apart(language: &str, source: &[u8], file_path: &str, result: &mut ExtractionResult) {
    if language == "rust" {
        paths_from_file(result);
    }
    end_with_text(source, &mut result.nodes);
    note_outer_types(source, result);
    drop_twins(result);
    if !has_twice(&result.nodes) {
        return;
    }
    join_clauses(language, source, &mut result.nodes);
    drop_repeated(&mut result.nodes);
    if !has_twice(&result.nodes) {
        return;
    }
    let names = Names::new(file_path, &result.nodes);
    names.apply(language, result);
}

/// Blank lines below a definition are not part of it.
fn end_with_text(source: &[u8], nodes: &mut [ExtractedNode]) {
    let lines: Vec<&[u8]> = source.split(|byte| *byte == b'\n').collect();
    for node in nodes {
        while node.end_line > node.start_line
            && lines
                .get(node.end_line as usize - 1)
                .is_none_or(|line| line.trim_ascii().is_empty())
        {
            node.end_line -= 1;
        }
    }
}

/// Paths are looked up from the file. `super::run` within `mod tests` of a file
/// is `self::run` there, and `inner::run` within `mod outer` is
/// `self::outer::inner::run`.
fn paths_from_file(result: &mut ExtractionResult) {
    let modules: Vec<(u32, u32, &str)> = result
        .nodes
        .iter()
        .filter(|node| node.label == SCOPE)
        .map(|node| (node.start_line, node.end_line, &*node.name))
        .collect();
    if modules.is_empty() {
        return;
    }
    let path_at = |start: u32, end: u32| {
        let mut around: Vec<_> = modules
            .iter()
            .filter(|(from, to, _)| (*from..=*to).contains(&start) && *to >= end)
            .collect();
        around.sort_by_key(|(from, to, _)| (*from, Reverse(*to)));
        around.into_iter().map(|of| of.2).collect::<Vec<_>>()
    };
    let known: HashSet<Vec<&str>> = modules
        .iter()
        .map(|(start, end, _)| path_at(*start, *end))
        .collect();
    let from_file = |path: &str, line: u32| {
        let mut module = path_at(line, line);
        if module.is_empty() {
            return None;
        }
        let mut rest = path;
        let mut relative = false;
        while let Some((first, after)) = rest.split_once("::") {
            match first {
                "self" if !relative => {}
                "super" if !module.is_empty() => {
                    module.pop();
                }
                _ => break,
            }
            relative = true;
            rest = after;
        }
        if !relative {
            let first = rest.split_once("::")?.0;
            module.push(first);
            if !known.contains(&module) {
                return None;
            }
            module.pop();
        }
        // More `super` than modules: the rest is up from the file.
        let start = if rest.starts_with("super::") {
            &[][..]
        } else {
            &["self"]
        };
        let path = start.iter().chain(&module).chain([&rest]);
        Some(path.copied().collect::<Vec<_>>().join("::"))
    };
    for edge in &mut result.edges {
        let line = edge.line;
        for key in [
            "callee_path",
            "ref_path",
            "rust_local_callee_path",
            "receiver_owner",
            "receiver_path",
        ] {
            let path = edge.properties.get(key).and_then(Value::as_str);
            if let Some(path) = path.and_then(|path| from_file(path, line)) {
                edge.properties[key] = json!(path);
            }
        }
        // `mod futures { pub use super::notify::Notified; }`
        let items = edge.properties.get_mut("imported_items");
        let Some(items) = items.and_then(Value::as_array_mut) else {
            continue;
        };
        for item in items {
            let path = item.get("path").and_then(Value::as_str).unwrap_or("");
            let all = item.get("glob").and_then(Value::as_bool) == Some(true);
            let path = match all {
                true => from_file(&format!("{path}::*"), line),
                false => from_file(path, line),
            };
            if let Some(path) = path {
                item["path"] = json!(path.trim_end_matches("::*"));
            }
        }
        let module = path_at(line, line).join("::");
        if !module.is_empty() {
            edge.properties["rust_inline_module"] = json!(module);
        }
    }
}

/// The name that `edge` uses, if it stands alone in what the passes wrote.
fn used_name(edge: &ExtractedEdge) -> Option<(&'static str, &str)> {
    let key = match &*edge.edge_type {
        "CALLS" => "callee_name",
        "USAGE" | "USES" => "ref_name",
        "TYPE_REF" => "type_name",
        _ => return None,
    };
    let paths = ["member", "ref_path", "callee_path", "ref_local_binding"];
    let form = edge.properties.get("callee_form").and_then(Value::as_str);
    let alone = form.is_none_or(|form| form == "direct")
        && paths.iter().all(|key| edge.properties.get(key).is_none());
    let name = edge.properties.get(key)?.as_str()?;
    alone.then_some((key, name))
}

/// Notes `Author` with the use of `Meta` in `Author.Meta`.
fn note_outer_types(source: &[u8], result: &mut ExtractionResult) {
    let lines: Vec<&[u8]> = source.split(|byte| *byte == b'\n').collect();
    let mut nth: HashMap<(u32, String), usize> = HashMap::new();
    for edge in &mut result.edges {
        let Some((_, name)) = used_name(edge) else {
            continue;
        };
        if name.contains(['.', ':']) {
            continue;
        }
        // Minified code has lines with thousands of names.
        let line = lines.get((edge.line as usize).wrapping_sub(1));
        let Some(line) = line.filter(|line| line.len() < 1_000) else {
            continue;
        };
        let outers = outer_types(line, name.as_bytes());
        if outers.iter().all(Option::is_none) {
            continue;
        }
        let seen = nth.entry((edge.line, name.to_string())).or_default();
        let outer = outers.get(*seen).unwrap_or(&outers[0]).map(str::to_string);
        *seen += 1;
        if let (Some(outer), true) = (outer, edge.properties.is_object()) {
            edge.properties[WITHIN] = json!(outer);
        }
    }
}

/// For each `name` in `line` the type before it.
fn outer_types<'a>(line: &'a [u8], name: &[u8]) -> Vec<Option<&'a str>> {
    let is_word = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte >= 0x80;
    let mut found = Vec::new();
    for at in 0..(line.len() + 1).saturating_sub(name.len()) {
        if !line[at..].starts_with(name) {
            continue;
        }
        let before = &line[..at];
        if before.last().is_some_and(is_word) || line.get(at + name.len()).is_some_and(is_word) {
            continue;
        }
        // `a.b()` is a call of a method of `a`, unless both name types.
        let is_type = |name: &[u8]| name.first().is_some_and(u8::is_ascii_uppercase);
        let path = before.strip_suffix(b"::");
        let outer = path
            .or_else(|| before.strip_suffix(b"."))
            .map(|before| {
                let start = before.iter().rposition(|byte| !is_word(byte));
                &before[start.map_or(0, |at| at + 1)..]
            })
            .filter(|outer| !outer.is_empty())
            .filter(|outer| path.is_some() || is_type(outer) && is_type(name));
        found.push(outer.and_then(|outer| std::str::from_utf8(outer).ok()));
    }
    found
}

fn has_twice(nodes: &[ExtractedNode]) -> bool {
    let mut seen = HashSet::with_capacity(nodes.len());
    let mut code = nodes.iter().filter(|node| !is_set(&node.label));
    if !code.all(|node| seen.insert(&*node.qualified_name)) {
        return true;
    }
    // Java's field `size` and method `size()`.
    let mut values = nodes.iter().filter(|node| is_set(&node.label));
    values.any(|node| seen.contains(&*node.qualified_name))
}

/// `f(0) -> 1; f(N) -> N` is one function, and so are the signatures before a
/// TypeScript function and the function.
fn join_clauses(language: &str, source: &[u8], nodes: &mut Vec<ExtractedNode>) {
    let clauses = matches!(language, "elixir" | "erlang" | "haskell" | "purescript");
    let signatures = matches!(language, "typescript" | "tsx" | "vue" | "svelte");
    if !clauses && !signatures {
        return;
    }
    let lines: Vec<&[u8]> = source.split(|byte| *byte == b'\n').collect();
    let line = |number: u32| lines.get(number as usize - 1).map_or(&b""[..], |line| line);
    let has_body = |node: &ExtractedNode| {
        let last = line(node.end_line.max(1)).trim_ascii_end();
        last.ends_with(b"}") || last.ends_with(b"};")
    };
    let mut order: Vec<usize> = (0..nodes.len())
        .filter(|at| matches!(&*nodes[*at].label, "Function" | "Method"))
        .collect();
    order.sort_by_key(|at| (nodes[*at].start_line, nodes[*at].end_line));
    let mut last: HashMap<String, usize> = HashMap::new();
    let mut gone = HashSet::new();
    for at in order {
        let name = nodes[at].qualified_name.clone();
        let before = last.insert(name.clone(), at);
        let Some(before) = before.filter(|before| *before != at) else {
            continue;
        };
        let (end, start) = (nodes[before].end_line, nodes[at].start_line);
        let next_to = start > 0
            && (end + 1..start).all(|number| {
                let text = line(number).trim_ascii();
                text.is_empty()
                    || [&b"%"[..], b"#", b"--", b"//", b"*", b"/*", b"@"]
                        .iter()
                        .any(|mark| text.starts_with(mark))
            });
        if next_to && (clauses || !has_body(&nodes[before])) {
            nodes[before].end_line = nodes[at].end_line.max(end);
            gone.insert(at);
            last.insert(name, before);
        }
    }
    retain(nodes, |at| !gone.contains(&at));
}

/// Some passes enter a method a second time, as a free function.
fn drop_twins(result: &mut ExtractionResult) {
    let place = |node: &ExtractedNode| (node.start_line, node.end_line);
    // Or a field a second time, as a variable.
    let fields: HashSet<(String, u32)> = result
        .nodes
        .iter()
        .filter(|node| node.label == "Field")
        .map(|node| (node.name.clone(), node.start_line))
        .collect();
    if !fields.is_empty() {
        result.nodes.retain(|node| {
            node.label != "Variable" || !fields.contains(&(node.name.clone(), node.start_line))
        });
    }
    // Rust's `type Item = u8;` in an impl, as a type that stands alone.
    let associated: HashSet<(String, u32)> = result
        .nodes
        .iter()
        .filter(|node| node.label == "AssocType")
        .map(|node| (node.name.clone(), node.start_line))
        .collect();
    if !associated.is_empty() {
        result.nodes.retain(|node| {
            node.label != "Type" || !associated.contains(&(node.name.clone(), node.start_line))
        });
    }
    let mut methods: HashMap<(u32, u32), Vec<usize>> = HashMap::new();
    for (at, node) in result.nodes.iter().enumerate() {
        if node.label == "Method" {
            methods.entry(place(node)).or_default().push(at);
        }
    }
    let mut method_of = HashMap::new();
    let mut gone = HashSet::new();
    for (at, node) in result.nodes.iter().enumerate() {
        if node.label != "Function" {
            continue;
        }
        let same = methods.get(&place(node)).into_iter().flatten();
        let method = same
            .map(|method| &result.nodes[*method])
            .find(|method| method.name == node.name);
        if let Some(method) = method {
            gone.insert(at);
            let name = (node.qualified_name.clone(), node.start_line);
            method_of.insert(name, (node.end_line, method.qualified_name.clone()));
        }
    }
    if gone.is_empty() {
        return;
    }
    retain(&mut result.nodes, |at| !gone.contains(&at));
    let mut by_name: HashMap<String, Vec<(u32, u32, String)>> = HashMap::new();
    for ((name, start), (end, method)) in method_of {
        by_name.entry(name).or_default().push((start, end, method));
    }
    for edge in &mut result.edges {
        let methods = by_name.get(&edge.source_qualified_name);
        let method = methods.and_then(|methods| {
            let mut around = methods
                .iter()
                .filter(|(start, end, _)| (*start..=*end).contains(&edge.line));
            around.next()
        });
        if let Some((_, _, method)) = method {
            edge.source_qualified_name.clone_from(method);
        }
    }
}

fn column_of(properties: &Value) -> Option<u64> {
    properties.get(COLUMN)?.as_u64()
}

/// Keeps one of several definitions of a name at the same lines.
fn drop_repeated(nodes: &mut Vec<ExtractedNode>) {
    let mut last = HashMap::new();
    for (at, node) in nodes.iter().enumerate() {
        // What is set again stays as it is: the store keeps the last.
        let again = is_set(&node.label).then_some(at);
        let place = (node.start_line, node.end_line);
        let column = column_of(&node.properties);
        last.insert((&*node.qualified_name, place, column, again), at);
    }
    let kept: HashSet<usize> = last.into_values().collect();
    retain(nodes, |at| kept.contains(&at));
}

fn retain(nodes: &mut Vec<ExtractedNode>, keep: impl Fn(usize) -> bool) {
    let mut at = 0;
    nodes.retain(|_| {
        at += 1;
        keep(at - 1)
    });
}

/// Where a definition of a name stands and is seen.
struct Place {
    lines: (u32, u32),
    column: Option<u64>,
    /// The lines of the definition around it.
    scope: Option<(u32, u32)>,
    in_type: bool,
    is_type: bool,
    name: String,
}

struct Names {
    file: String,
    /// What each node is called now, and the first overload of its name.
    new: Vec<(String, Option<String>)>,
    /// By the former qualified name.
    places: HashMap<String, Vec<Place>>,
    /// By the simple name, of those that are named after their scope.
    scoped: HashMap<String, Vec<(String, usize)>>,
}

impl Names {
    fn new(file_path: &str, nodes: &[ExtractedNode]) -> Self {
        let file = format!("{file_path}::");
        let mut order: Vec<usize> = (0..nodes.len()).collect();
        order.sort_by_key(|at| {
            let node = &nodes[*at];
            (node.start_line, Reverse(node.end_line))
        });
        let around = around(nodes, &order);
        let mut groups: HashMap<&str, Vec<usize>> = HashMap::new();
        for at in &order {
            let name = &*nodes[*at].qualified_name;
            groups.entry(name).or_default().push(*at);
        }
        let middle = |at: usize| {
            let node = &nodes[at];
            let rest = node.qualified_name.strip_prefix(&file)?;
            let middle = rest.strip_suffix(&node.name)?.strip_suffix("::")?;
            (middle != node.label && !middle.is_empty()).then_some(middle)
        };
        // Whether the members of a group stand in different definitions.
        let apart = |group: &[usize]| {
            let scopes: BTreeSet<_> = group.iter().map(|at| around[*at]).collect();
            let named = |of: &Option<usize>| of.is_some_and(|of| nodes[of].label == SCOPE);
            scopes.len() > 1 || scopes.iter().any(named)
        };
        let mut taken: HashMap<String, Option<usize>> = groups
            .iter()
            .filter(|(_, group)| group.len() == 1)
            .map(|(name, _)| ((*name).to_string(), None))
            .collect();
        let mut new: Vec<(String, Option<String>)> = vec![Default::default(); nodes.len()];
        let mut scopes = vec![None; nodes.len()];
        // A field beside a method of its name comes last, so that the method
        // keeps the name.
        let is_beside_code = |at: &usize| {
            is_set(&nodes[*at].label)
                && groups[&*nodes[*at].qualified_name]
                    .iter()
                    .any(|other| !is_set(&nodes[*other].label))
        };
        let (beside, others): (Vec<usize>, Vec<usize>) =
            order.iter().partition(|at| is_beside_code(at));
        let mut named_beside: HashMap<String, String> = HashMap::new();
        for at in others.iter().chain(&beside) {
            let node = &nodes[*at];
            let group = &groups[&*node.qualified_name];
            let mut base = node.qualified_name.clone();
            let mut scope = around[*at];
            if node.label == SCOPE {
                let outer = scope.map_or(SCOPE.to_string(), |of| {
                    path_of(&file, &nodes[of], &new[of].0)
                });
                new[*at] = (format!("{file}{outer}::{}", node.name), None);
                scopes[*at] = scope;
                continue;
            }
            if let Some(owner) = middle(*at) {
                let simple = owner.rsplit('.').next().unwrap_or(owner);
                let mut outer = scope;
                while let Some(of) = outer.filter(|of| nodes[*of].name != simple) {
                    outer = around[of];
                }
                if let Some(of) = outer {
                    scope = outer;
                    if new[of].0 != nodes[of].qualified_name {
                        base = format!(
                            "{file}{}::{}",
                            path_of(&file, &nodes[of], &new[of].0),
                            node.name
                        );
                    }
                }
            } else if let Some(of) = scope.filter(|_| apart(group)) {
                base = format!(
                    "{file}{}::{}",
                    path_of(&file, &nodes[of], &new[of].0),
                    node.name
                );
            }
            scopes[*at] = scope;
            if is_beside_code(at) {
                let name = named_beside.entry(base).or_insert_with_key(|base| {
                    (2..)
                        .map(|number| format!("{base}#{number}"))
                        .find(|name| !taken.contains_key(name))
                        .expect("an unused number")
                });
                new[*at] = (name.clone(), None);
                continue;
            }
            if is_set(&node.label) || group.len() == 1 && base == node.qualified_name {
                new[*at] = (base, None);
                continue;
            }
            let first = taken.get(&base).copied();
            let Some(first) = first else {
                taken.insert(base.clone(), Some(*at));
                new[*at] = (base, None);
                continue;
            };
            let name = (2..)
                .map(|number| format!("{base}#{number}"))
                .find(|name| !taken.contains_key(name))
                .expect("an unused number");
            taken.insert(name.clone(), Some(*at));
            let place = |of: Option<usize>| of.map(|of| &*new[of].0);
            let same_place = first.is_some_and(|first| place(scopes[first]) == place(scope));
            new[*at] = (name, same_place.then_some(base));
        }
        let mut places: HashMap<String, Vec<Place>> = HashMap::new();
        let mut scoped: HashMap<String, Vec<(String, usize)>> = HashMap::new();
        for (name, group) in groups {
            if group.len() == 1 && new[group[0]].0 == name {
                continue;
            }
            let by_scope = group.len() > 1 && middle(group[0]).is_none() && apart(&group);
            for (index, at) in group.iter().enumerate() {
                let node = &nodes[*at];
                if by_scope {
                    let same = scoped.entry(node.name.clone()).or_default();
                    same.push((name.to_string(), index));
                }
                places.entry(name.to_string()).or_default().push(Place {
                    lines: (node.start_line, node.end_line),
                    column: column_of(&node.properties),
                    scope: scopes[*at].map(|of| (nodes[of].start_line, nodes[of].end_line)),
                    in_type: scopes[*at].is_some_and(|of| is_type(&nodes[of].label)),
                    is_type: is_type(&node.label),
                    name: new[*at].0.clone(),
                });
            }
        }
        Self {
            file,
            new,
            places,
            scoped,
        }
    }

    /// The definition of `name` that a name alone on `line` means, when several
    /// stand in different scopes.
    fn seen(&self, name: &str, line: u32, types: bool, members: bool) -> Option<&Place> {
        self.scoped
            .get(name)?
            .iter()
            .map(|(former, index)| &self.places[former][*index])
            .filter(|place| place.is_type || !types)
            .filter(|place| {
                place.scope.is_none_or(|(start, end)| {
                    (start..=end).contains(&line) && (members || !place.in_type)
                })
            })
            .min_by_key(|place| place.scope.map_or(u32::MAX, |(start, end)| end - start))
    }

    /// The type or function that `Author.Meta` means.
    fn at_path(&self, path: &str, types: bool) -> Option<&Place> {
        let (outer, name) = path.rsplit_once('.')?;
        let outer = outer.rsplit('.').next().unwrap_or(outer);
        let mut found = self
            .scoped
            .get(name)?
            .iter()
            .map(|(former, index)| &self.places[former][*index])
            .filter(|place| place.is_type || !types)
            .filter(|place| {
                let within = place.name.strip_prefix(&self.file);
                let mut path = within.unwrap_or("").rsplit("::").skip(1);
                let within = path.next().unwrap_or("");
                within.rsplit('.').next() == Some(outer)
            });
        found.next().filter(|_| found.next().is_none())
    }

    fn apply(self, language: &str, result: &mut ExtractionResult) {
        let members = sees_members(language);
        for (node, (name, overload)) in result.nodes.iter_mut().zip(&self.new) {
            for key in ["bases", "members", "returns"] {
                if let Some(value) = node.properties.get_mut(key) {
                    self.name_types(value, node.start_line);
                }
            }
            if node.qualified_name != *name {
                node.qualified_name.clone_from(name);
            }
            if let Some(first) = overload {
                if !node.properties.is_object() {
                    node.properties = json!({});
                }
                node.properties[OVERLOAD_OF] = json!(first);
            }
        }
        for edge in &mut result.edges {
            let line = edge.line;
            let column = column_of(&edge.properties);
            let around = |places: &[Place]| {
                places
                    .iter()
                    .filter(|place| (place.lines.0..=place.lines.1).contains(&line))
                    .min_by_key(|place| {
                        // In one line the last that begins before it.
                        let before = place.column.filter(|begins| Some(*begins) <= column);
                        (place.lines.1 - place.lines.0, Reverse(before))
                    })
                    .or(places.first())
                    .map(|place| place.name.clone())
            };
            if let Some(places) = self.places.get(&edge.source_qualified_name) {
                if let Some(name) = around(places) {
                    edge.source_qualified_name = name;
                }
            }
            if !matches!(
                &*edge.edge_type,
                "CALLS" | "USAGE" | "USES" | "TYPE_REF" | "IMPORTS"
            ) {
                if let Some(places) = self.places.get(&edge.target_qualified_name) {
                    if let Some(name) = around(places) {
                        edge.target_qualified_name = name;
                    }
                }
                continue;
            }
            if let Some(owner) = edge.properties.pointer_mut("/member/of") {
                self.name_types(owner, line);
            }
            let within = edge.properties.get(WITHIN).and_then(Value::as_str);
            let seen = used_name(edge).and_then(|(key, name)| {
                let types = key == "type_name";
                if let Some(outer) = within {
                    return self.at_path(&format!("{outer}.{name}"), types);
                }
                self.seen(name, line, types, members || types)
                    .or_else(|| self.at_path(name, types))
            });
            if let Some(place) = seen {
                edge.target_qualified_name.clone_from(&place.name);
                edge.properties[OWN] = json!(true);
            }
        }
    }

    /// `Meta` as `Book.Meta`, wherever `value` holds the name of such a type.
    fn name_types(&self, value: &mut Value, line: u32) {
        match value {
            Value::String(name) => {
                // `[]{Meta}`: the innermost is what another file asks for.
                if let (Some(from), Some(to)) = (name.rfind('{'), name.find('}')) {
                    if from + 1 < to && !name.contains('>') {
                        let mut inner = json!(name[from + 1..to]);
                        self.name_types(&mut inner, line);
                        if let Some(inner) = inner.as_str() {
                            name.replace_range(from + 1..to, inner);
                        }
                    }
                    return;
                }
                let place = self.seen(name, line, true, true);
                let place = place.or_else(|| self.at_path(name, true));
                let path = place.and_then(|place| {
                    let path = place.name.strip_prefix(&self.file)?.replace("::", ".");
                    place.scope.is_some().then_some(path)
                });
                if let Some(path) = path {
                    *name = path;
                }
            }
            Value::Array(values) => values
                .iter_mut()
                .for_each(|value| self.name_types(value, line)),
            Value::Object(values) => values
                .values_mut()
                .for_each(|value| self.name_types(value, line)),
            _ => {}
        }
    }
}

/// The path of a definition within its file: `Book.Meta`, or `Book` for
/// `models.py::Class::Book`.
fn path_of(file: &str, node: &ExtractedNode, name: &str) -> String {
    let rest = name.strip_prefix(file).unwrap_or(name);
    let label = rest
        .strip_prefix(&*node.label)
        .and_then(|rest| rest.strip_prefix("::"));
    label.unwrap_or(rest).replace("::", ".")
}

/// The innermost definition around each node.
fn around(nodes: &[ExtractedNode], order: &[usize]) -> Vec<Option<usize>> {
    let mut around = vec![None; nodes.len()];
    let mut open: Vec<usize> = Vec::new();
    for at in order {
        let node = &nodes[*at];
        while open
            .last()
            .is_some_and(|of| nodes[*of].end_line < node.start_line)
        {
            open.pop();
        }
        around[*at] = open
            .iter()
            .rev()
            .find(|of| {
                let of = &nodes[**of];
                of.end_line >= node.end_line
                    && (of.start_line, of.end_line) != (node.start_line, node.end_line)
            })
            .copied();
        if !is_set(&node.label) {
            open.push(*at);
        }
    }
    around
}
