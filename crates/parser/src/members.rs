//! Constants of a type and members of an enum, and who names them: `LIMIT` in
//! `Conf.LIMIT`, `One` in `Kind::One`, `MAX` in `conf.MAX`.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::up::Up;
use serde_json::json;
use tree_sitter::Node;

use crate::extract::{node_text, ExtractedEdge, ExtractedNode, ExtractionResult};
use crate::scopes::WITHIN;

/// Set where nothing but the member of the type before the name can be meant.
/// `false` where another pass took the name for one that stands alone.
pub const STATIC: &str = "static";
/// The module that the name before the member stands for.
pub const MODULE: &str = "module";

pub(crate) fn is_type(label: &str) -> bool {
    matches!(
        label,
        "Class" | "Struct" | "Interface" | "Enum" | "Trait" | "Type" | "Object" | "Record"
    )
}

/// The types of a file, by their lines.
struct Types {
    file: String,
    /// Start, end, path within the file, and whether it is a type.
    spans: Vec<(u32, u32, String, bool)>,
}

impl Types {
    fn of(file_path: &str, result: &ExtractionResult) -> Self {
        let file = format!("{file_path}::");
        let mut spans: Vec<_> = result
            .nodes
            .iter()
            .filter(|node| crate::values::holds_code(&node.label))
            .map(|node| {
                let rest = node.qualified_name.strip_prefix(&file).unwrap_or("");
                let path = rest
                    .strip_prefix(&*node.label)
                    .and_then(|rest| rest.strip_prefix("::"))
                    .unwrap_or(rest)
                    .to_string();
                (node.start_line, node.end_line, path, is_type(&node.label))
            })
            .collect();
        spans.sort_by_key(|(start, end, ..)| (*start, std::cmp::Reverse(*end)));
        Self { file, spans }
    }

    fn around(&self, line: u32, any: bool) -> Option<&str> {
        let after = self.spans.partition_point(|(start, ..)| *start <= line);
        let mut around = self.spans[..after]
            .iter()
            .rev()
            .filter(|(_, end, ..)| *end >= line)
            .filter(|(.., is_type)| any || *is_type);
        around
            .next()
            .filter(|(.., is_type)| *is_type)
            .map(|(_, _, path, _)| &**path)
    }

    /// The innermost definition, if it is a type.
    fn directly(&self, line: u32) -> Option<&str> {
        self.around(line, true)
    }

    fn outer(&self, line: u32) -> Option<&str> {
        self.around(line, false)
    }

    /// The type that stands on this line alone, with all it has.
    fn on(&self, line: u32) -> Option<&str> {
        let mut on = self
            .spans
            .iter()
            .filter(|(start, end, _, is_type)| *is_type && (*start, *end) == (line, line));
        let one = on.next().filter(|_| on.next().is_none())?;
        Some(&one.2)
    }
}

/// Whether the object type is what `type Box = Lid & { size: number }` defines.
pub fn is_named_type(object: Node<'_>) -> bool {
    let mut around = object.up();
    while let Some(node) = around {
        match node.kind() {
            "type_alias_declaration" => return true,
            "union_type" | "intersection_type" | "parenthesized_type" => around = node.up(),
            _ => return false,
        }
    }
    false
}

/// The names that `node` gives to members of the type around it.
fn defined<'t>(language: &str, source: &[u8], node: Node<'t>) -> Vec<(&'static str, Node<'t>)> {
    let around = |kind: &str| node.up().filter(|around| around.kind() == kind);
    let first = |kind: &str| {
        let mut cursor = node.walk();
        let mut parts = node.named_children(&mut cursor);
        parts.find(|part| part.kind() == kind)
    };
    let field =
        |label, name: Option<Node<'t>>| name.map(|name| (label, name)).into_iter().collect();
    let has = |word: &str| {
        node.children(&mut node.walk())
            .any(|part| node_text(source, part) == word)
    };
    match (language, node.kind()) {
        ("typescript" | "tsx" | "javascript", "public_field_definition" | "field_definition") => {
            let name = node.child_by_field_name("name");
            field("Field", name.or(node.child_by_field_name("property")))
        }
        ("typescript" | "tsx", "property_signature")
            if around("interface_body").is_some()
                || around("object_type").is_some_and(is_named_type) =>
        {
            field("Field", node.child_by_field_name("name"))
        }
        // `constructor(private size: number)`
        ("typescript" | "tsx", "required_parameter" | "optional_parameter")
            if first("accessibility_modifier").is_some() || has("readonly") =>
        {
            field("Field", node.child_by_field_name("pattern"))
        }
        ("go", "field_declaration") => node
            .children_by_field_name("name", &mut node.walk())
            .map(|name| ("Field", name))
            .collect(),
        ("python", "assignment") => {
            let name = node
                .child_by_field_name("left")
                .filter(|name| name.kind() == "identifier");
            let class = node
                .up()
                .and_then(|statement| statement.up())
                .and_then(|block| block.up())
                .filter(|class| class.kind() == "class_definition");
            let is_enum = class
                .and_then(|class| class.child_by_field_name("superclasses"))
                .is_some_and(|bases| node_text(source, bases).contains("Enum"));
            // `__slots__` and the like say something of the class and are no fields.
            let name =
                name.filter(|name| class.is_some() && !node_text(source, *name).starts_with("__"));
            field(if is_enum { "Variable" } else { "Field" }, name)
        }
        ("kotlin", "enum_entry") => field("Variable", node.named_child(0)),
        // `func area() -> Int` in a protocol
        ("swift", "protocol_function_declaration") => {
            field("Method", node.child_by_field_name("name"))
        }
        // `var size: Int { get }`
        ("swift", "protocol_property_declaration") => {
            let pattern = node.child_by_field_name("name");
            let name = pattern.and_then(|pattern| pattern.child_by_field_name("bound_identifier"));
            field("Variable", name)
        }
        // `virtual int area() const = 0;`, of which there is no other definition.
        ("cpp" | "cuda", "field_declaration") => {
            let declarator = node.child_by_field_name("declarator");
            let mut function = declarator;
            while let Some(inner) = function.filter(|part| part.kind() != "function_declarator") {
                function = inner.child_by_field_name("declarator").or_else(|| {
                    inner
                        .named_child(0)
                        .filter(|_| inner.kind() == "reference_declarator")
                });
            }
            let is_open = node
                .child_by_field_name("default_value")
                .is_some_and(|value| node_text(source, value) == "0");
            let name = function.and_then(|function| function.child_by_field_name("declarator"));
            field("Method", name.filter(|_| is_open))
        }
        ("swift", "enum_entry") => node
            .children_by_field_name("name", &mut node.walk())
            .filter(|name| name.kind() == "simple_identifier")
            .map(|name| ("Variable", name))
            .collect(),
        ("php", "const_element") => field("Field", node.named_child(0)),
        ("php", "property_element" | "property_promotion_parameter") => {
            let variable = node.child_by_field_name("name");
            field(
                "Field",
                variable.and_then(|variable| variable.named_child(0)),
            )
        }
        ("php", "enum_case") => field("Variable", node.child_by_field_name("name")),
        ("scala", "simple_enum_case" | "full_enum_case") => {
            field("Variable", node.child_by_field_name("name"))
        }
        ("kotlin", "class_parameter") if has("val") || has("var") => field(
            "Field",
            first("identifier").or_else(|| first("simple_identifier")),
        ),
        ("scala", "class_parameter") => {
            let is_case = || {
                let class = around("class_parameters").and_then(|all| all.up());
                class.is_some_and(|class| {
                    let mut cursor = class.walk();
                    let mut parts = class.children(&mut cursor);
                    parts.any(|part| part.kind() == "case")
                })
            };
            let is_field = has("val") || has("var") || is_case();
            field(
                "Field",
                node.child_by_field_name("name").filter(|_| is_field),
            )
        }
        // `record Row(int cell)`
        ("java" | "csharp", "formal_parameter" | "parameter")
            if node
                .up()
                .and_then(|all| all.up())
                .is_some_and(|record| record.kind() == "record_declaration") =>
        {
            field("Field", node.child_by_field_name("name"))
        }
        // `attr_reader :size` defines the method `size`.
        ("ruby", "call") if is_attribute(source, node) => {
            let names = node.child_by_field_name("arguments");
            names.map_or_else(Vec::new, |names| {
                let mut cursor = names.walk();
                let names = names.named_children(&mut cursor);
                names
                    .filter(|name| name.kind() == "simple_symbol")
                    .map(|name| ("Method", name))
                    .collect()
            })
        }
        ("dart", "initialized_identifier")
            if around("initialized_identifier_list")
                .and_then(|list| list.up())
                .and_then(|declaration| declaration.up())
                .is_some_and(|member| member.kind() == "class_member") =>
        {
            field("Field", node.child_by_field_name("name"))
        }
        ("dart", "static_final_declaration") => field("Field", node.child_by_field_name("name")),
        _ => Vec::new(),
    }
}

fn is_attribute(source: &[u8], call: Node<'_>) -> bool {
    let method = call.child_by_field_name("method");
    call.child_by_field_name("receiver").is_none()
        && method.is_some_and(|method| {
            matches!(
                node_text(source, method),
                "attr_reader" | "attr_writer" | "attr_accessor"
            )
        })
}

fn is_constant(name: &str) -> bool {
    name.chars().any(char::is_uppercase) && !name.chars().any(char::is_lowercase)
}

/// Whether a type has the value `name` that is declared on `line`:
/// `struct Mug { let rim = 1; func f() { } }`.
fn is_in_body(source: &[u8], root: Node<'_>, name: &str, line: u32) -> bool {
    let mut found = false;
    each(root, &mut |node| {
        let is_value = matches!(
            node.kind(),
            "property_declaration"
                | "val_definition"
                | "var_definition"
                | "val_declaration"
                | "var_declaration"
        );
        if is_value
            && node.start_position().row as u32 + 1 == line
            && node.up().is_some_and(|body| body.kind().ends_with("_body"))
        {
            let before = node_text(source, node).split('=').next().unwrap_or("");
            let mut words = before.split(|c: char| !c.is_alphanumeric() && c != '_');
            found |= words.any(|word| word == name);
        }
    });
    found
}

/// Add the members, and name what other passes entered without its type after
/// it.
pub(crate) fn define(
    language: &str,
    source: &[u8],
    root: Node<'_>,
    file_path: &str,
    result: &mut ExtractionResult,
) {
    let renames = matches!(language, "kotlin" | "ruby" | "scala" | "swift");
    let has_records =
        matches!(language, "java" | "csharp") && source.windows(7).any(|word| word == b"record ");
    let has_open =
        matches!(language, "cpp" | "cuda") && source.windows(8).any(|word| word == b"virtual ");
    let adds = renames
        || has_records
        || has_open
        || matches!(
            language,
            "dart" | "go" | "javascript" | "php" | "python" | "tsx" | "typescript"
        );
    if !adds {
        return;
    }
    let types = Types::of(file_path, result);
    if !types.spans.iter().any(|(.., is_type)| *is_type) {
        return;
    }
    if renames {
        let mut new: HashMap<String, Vec<(u32, u32, String)>> = HashMap::new();
        for node in &mut result.nodes {
            let plain = format!("{file_path}::Variable::{}", node.name);
            if node.label != "Variable" || node.qualified_name != plain {
                continue;
            }
            let on_line = || {
                let path = types.on(node.start_line)?;
                is_in_body(source, root, &node.name, node.start_line).then_some(path)
            };
            if let Some(path) = types.directly(node.start_line).or_else(on_line) {
                node.qualified_name = format!("{}{path}::{}", types.file, node.name);
                let place = (node.start_line, node.end_line, node.qualified_name.clone());
                new.entry(plain).or_default().push(place);
            }
        }
        for edge in &mut result.edges {
            let places = new.get(&edge.source_qualified_name);
            let place = places.and_then(|places| {
                let mut places = places.iter();
                places.find(|(start, end, _)| (*start..=*end).contains(&edge.line))
            });
            if let Some((_, _, name)) = place {
                edge.source_qualified_name.clone_from(name);
            }
        }
    }
    let known: HashSet<(&str, u32)> = result
        .nodes
        .iter()
        .map(|node| (&*node.name, node.start_line))
        .collect();
    // `record Row(int cell) { public int cell() { .. } }`
    let own: HashSet<&str> = match has_records || has_open {
        true => {
            let methods = result.nodes.iter().filter(|node| node.label != "Field");
            methods.map(|node| &*node.qualified_name).collect()
        }
        false => HashSet::new(),
    };
    let mut added = Vec::new();
    each(root, &mut |node| {
        for (label, name) in defined(language, source, node) {
            let line = match label {
                "Method" => name.start_position().row,
                _ => node.start_position().row,
            } as u32
                + 1;
            let name = node_text(source, name).trim_start_matches(':');
            if name.is_empty() || known.contains(&(name, line)) {
                continue;
            }
            if let Some(path) = types.outer(line) {
                let qualified_name = format!("{}{path}::{name}", types.file);
                if own.contains(&*qualified_name) {
                    continue;
                }
                added.push(ExtractedNode {
                    label: label.into(),
                    name: name.to_string(),
                    qualified_name,
                    file_path: file_path.to_string(),
                    start_line: line,
                    end_line: crate::last_line(node),
                    properties: json!({}),
                });
            }
        }
    });
    result.nodes.extend(added);
    if crate::attributes::covers(language) {
        let path = |line| types.outer(line);
        crate::attributes::define(language, source, root, file_path, path, result);
    }
}

pub(crate) fn each<'t>(root: Node<'t>, visit: &mut impl FnMut(Node<'t>)) {
    let mut cursor = root.walk();
    loop {
        if cursor.node().is_named() {
            visit(cursor.node());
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

/// The name before the last and the last one in `a.Conf.LIMIT`.
fn access<'t>(node: Node<'t>) -> Option<(Node<'t>, Node<'t>)> {
    if !is_access(node.kind()) || node.named_child_count() < 2 {
        return None;
    }
    let last = |node: Node<'t>| {
        let mut node = node;
        while node.named_child_count() > 0 {
            node = node.named_child(node.named_child_count() - 1)?;
        }
        Some(node)
    };
    let (owner, member) = (node.named_child(0)?, node.named_child(1)?);
    if is_access(member.kind()) {
        // C++'s `a::(b::C)`
        return None;
    }
    let plain = owner.named_child_count() == 0 || is_access(owner.kind());
    let single = member.named_child_count() < 2;
    let owner = last(owner).filter(|_| plain && single)?;
    Some((owner, last(member)?))
}

fn is_access(kind: &str) -> bool {
    matches!(
        kind,
        "attribute"
            | "class_constant_access_expression"
            | "field_access"
            | "field_expression"
            | "member_access_expression"
            | "member_expression"
            | "navigation_expression"
            | "qualified_identifier"
            | "qualified_type"
            | "scope_resolution"
            | "scoped_property_access_expression"
            | "selector_expression"
    )
}

fn accesses_members(language: &str) -> bool {
    matches!(
        language,
        "cpp"
            | "csharp"
            | "dart"
            | "go"
            | "java"
            | "javascript"
            | "kotlin"
            | "php"
            | "python"
            | "ruby"
            | "scala"
            | "swift"
            | "tsx"
            | "typescript"
            | "zig"
    )
}

/// Add who names a member by its type or module.
pub(crate) fn add_uses(
    language: &str,
    source: &[u8],
    root: Node<'_>,
    file_path: &str,
    result: &mut ExtractionResult,
) {
    if !accesses_members(language) {
        return;
    }
    let types = Types::of(file_path, result);
    let mut modules: HashMap<String, String> = result
        .imports
        .imports
        .iter()
        .map(|row| (row[0].clone(), row[0].clone()))
        .collect();
    let mut found: Vec<(u32, String, &str, String)> = Vec::new();
    // `api.Box` and `Box` by line and name: which module has the type, if all of
    // the line say the same.
    let mut types_of: HashMap<(u32, String), Option<String>> = HashMap::new();
    let is_typescript = matches!(language, "typescript" | "tsx");
    each(root, &mut |node| {
        if is_typescript && node.kind() == "type_identifier" {
            let path = node.up().filter(|up| up.kind() == "nested_type_identifier");
            let module = path.and_then(|path| path.child_by_field_name("module"));
            let module = module.map(|module| node_text(source, module).to_string());
            let module = module.filter(|module| modules.contains_key(module));
            let place = (
                node.start_position().row as u32 + 1,
                node_text(source, node).to_string(),
            );
            let known = types_of.entry(place).or_insert_with(|| module.clone());
            if *known != module {
                *known = None;
            }
        }
        if node.kind() == "import_spec" && language == "go" {
            let path = node.child_by_field_name("path");
            let path = path.map_or("", |path| node_text(source, path).trim_matches('"'));
            let last = crate::visible::go_package(path);
            let name = node.child_by_field_name("name");
            let name = name.map_or(last, |name| node_text(source, name));
            modules.insert(name.to_string(), last.to_string());
            return;
        }
        let Some((owner, member)) = access(node) else {
            return;
        };
        let called = node.up().is_some_and(|call| {
            (call.kind().contains("call") || call.kind().contains("invocation"))
                && call.named_child(0) == Some(node)
        });
        if called {
            return;
        }
        let (owner, member) = (node_text(source, owner), node_text(source, member));
        let line = node.start_position().row as u32 + 1;
        let is_self = matches!(owner, "self" | "cls" | "this" | "static" | "Self" | "@");
        let is_name = |name: &str| {
            name.chars().any(char::is_alphabetic)
                && name.chars().all(|c| c.is_alphanumeric() || c == '_')
        };
        if !is_name(member) {
            return;
        }
        if is_self {
            if let Some(path) = types.outer(line).filter(|_| is_constant(member)) {
                found.push((line, member.to_string(), WITHIN, path.replace("::", ".")));
            }
        } else if let Some(module) = modules
            .get(owner)
            .filter(|_| language != "go" || member.starts_with(char::is_uppercase))
            .filter(|_| !owner.starts_with(char::is_uppercase))
        {
            found.push((line, member.to_string(), MODULE, module.clone()));
        } else if owner.starts_with(char::is_uppercase) && is_name(owner) {
            found.push((line, member.to_string(), WITHIN, owner.to_string()));
        } else if language == "cpp" && node.kind() == "qualified_identifier" && owner != "std" {
            found.push((line, member.to_string(), "", String::new()));
        }
    });
    for edge in &mut result.edges {
        let name = edge.properties.get("type_name").and_then(|v| v.as_str());
        let Some(name) = name.filter(|_| is_typescript && edge.edge_type == "TYPE_REF") else {
            continue;
        };
        if let Some(Some(module)) = types_of.get(&(edge.line, name.to_string())) {
            edge.properties[MODULE] = json!(module);
        }
    }
    if found.is_empty() {
        return;
    }
    // Python and JavaScript name modules in upper case, too: `import Conf`.
    // `a.Box` and `b.Box` may stand on one line.
    let mut by_place: HashMap<(u32, String), VecDeque<(&str, String)>> = HashMap::new();
    for (line, member, how, owner) in found {
        let place = by_place.entry((line, member)).or_default();
        place.push_back((how, owner));
    }
    let mut marked = HashSet::new();
    let mark = |properties: &mut serde_json::Value, how: &str, owner: &str, only: bool| match how {
        "" => {}
        how => {
            properties[how] = json!(owner);
            properties[STATIC] = json!(only);
        }
    };
    for edge in &mut result.edges {
        let key = match &*edge.edge_type {
            "USAGE" | "USES" => "ref_name",
            "CALLS" => "callee_name",
            _ => continue,
        };
        let Some(name) = edge.properties.get(key).and_then(|name| name.as_str()) else {
            continue;
        };
        let place = (edge.line, name.to_string());
        let next = by_place.get_mut(&place).and_then(VecDeque::pop_front);
        if let Some((how, owner)) = next {
            if edge.edge_type != "CALLS" {
                mark(&mut edge.properties, how, &owner, false);
            }
            marked.insert((place, owner));
        }
    }
    let definitions = {
        let mut all: Vec<_> = result
            .nodes
            .iter()
            .filter(|node| crate::values::holds_code(&node.label))
            .map(|node| (node.start_line, node.end_line, &*node.qualified_name))
            .collect();
        all.sort_by_key(|(start, end, _)| (*start, std::cmp::Reverse(*end)));
        all
    };
    let mut places: Vec<_> = by_place
        .into_iter()
        .flat_map(|(place, all)| all.into_iter().map(move |one| (place.clone(), one)))
        .filter(|(place, (_, owner))| !marked.contains(&(place.clone(), owner.clone())))
        .collect();
    places.sort();
    places.dedup();
    let mut edges = Vec::new();
    for ((line, name), (how, owner)) in places {
        let after = definitions.partition_point(|(start, ..)| *start <= line);
        let around = definitions[..after]
            .iter()
            .rev()
            .find(|(_, end, _)| *end >= line);
        let mut properties = json!({ "ref_name": name });
        mark(&mut properties, how, &owner, true);
        let apart = matches!(language, "kotlin" | "ruby");
        if apart {
            properties["preserve_reference_kind"] = json!(true);
        }
        edges.push(ExtractedEdge {
            edge_type: if apart { "USES" } else { "USAGE" }.into(),
            source_qualified_name: around.map_or_else(
                || format!("{file_path}::__file__"),
                |(_, _, name)| (*name).to_string(),
            ),
            target_qualified_name: format!("{file_path}::__ref__::{name}"),
            file_path: file_path.to_string(),
            line,
            properties,
        });
    }
    result.edges.extend(edges);
}
