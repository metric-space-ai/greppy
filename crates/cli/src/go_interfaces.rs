//! Which Go methods must have one name because a type fulfils an interface. No
//! type says so itself: it has all methods of the interface.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use greppy_core::Result;
use greppy_parser::SyntaxNode;
use greppy_store::{Node, Store};

const LIMIT: usize = 200_000;

/// Methods that the standard library looks for: who has them need not have them
/// for the interface of the project.
const FOR_OTHERS: [&str; 16] = [
    "Close",
    "Error",
    "Format",
    "GoString",
    "Is",
    "Len",
    "Less",
    "MarshalJSON",
    "MarshalText",
    "Read",
    "ServeHTTP",
    "String",
    "Swap",
    "UnmarshalJSON",
    "Unwrap",
    "Write",
];

/// The folder of a type and its name.
type Owner = (String, String);

struct Methods<'a> {
    root: &'a Path,
    of: HashMap<Owner, BTreeMap<String, Node>>,
    /// Interfaces and structs with the types that they embed.
    types: HashMap<Owner, Node>,
    signatures: HashMap<i64, Option<String>>,
}

/// What else is to be renamed with the method `selected`, and what fulfils an
/// interface no longer if it alone is.
pub(crate) fn with_one_name(
    store: &Store,
    root: &Path,
    selected: &Node,
) -> Result<(Vec<Node>, Vec<Node>)> {
    let nothing = (Vec::new(), Vec::new());
    if !selected.file_path.ends_with(".go") {
        return Ok(nothing);
    }
    let Some(own) = owner_of(selected) else {
        return Ok(nothing);
    };
    let mut all = Methods {
        root,
        of: HashMap::new(),
        types: HashMap::new(),
        signatures: HashMap::new(),
    };
    for node in store.list_nodes_by_label(&selected.project, "Method", LIMIT)? {
        if let Some(owner) = owner_of(&node).filter(|_| node.file_path.ends_with(".go")) {
            let methods = all.of.entry(owner).or_default();
            methods.insert(node.name.clone(), node);
        }
    }
    let mut interfaces = Vec::new();
    for label in ["Interface", "Struct", "Class", "Type"] {
        for node in store.list_nodes_by_label(&selected.project, label, LIMIT)? {
            if !node.file_path.ends_with(".go") {
                continue;
            }
            let owner = (folder(&node.file_path), node.name.clone());
            if label == "Interface" {
                interfaces.push(owner.clone());
            }
            all.types.insert(owner, node);
        }
    }
    let name = selected.name.as_str();
    // An interface that only embeds another one gets its methods with that.
    interfaces.retain(|owner| all.of.get(owner).is_some_and(|own| own.contains_key(name)));
    let types: Vec<Owner> = all
        .of
        .iter()
        .filter(|(owner, methods)| methods.contains_key(name) && !interfaces.contains(owner))
        .map(|(owner, _)| owner.clone())
        .collect();
    let fulfils = |all: &mut Methods<'_>, ty: &Owner, interface: &Owner| {
        let asked = all.asked_for(interface, 0)?;
        for method in &asked {
            let found = all.method(ty, &method.name, 0)?;
            let signature = all.signature(method)?;
            if all.signature(&found)? != signature {
                return None;
            }
        }
        (!asked.is_empty()).then_some(())
    };
    let node = |all: &Methods<'_>, owner: &Owner| all.of[owner][name].clone();
    if !interfaces.contains(&own) {
        let mut asking = Vec::new();
        for interface in &interfaces {
            if fulfils(&mut all, &own, interface).is_some() {
                asking.push(node(&all, interface));
            }
        }
        return Ok((Vec::new(), asking));
    }
    if FOR_OTHERS.contains(&name) {
        let mut left = Vec::new();
        for ty in &types {
            if fulfils(&mut all, ty, &own).is_some() {
                left.push(node(&all, ty));
            }
        }
        return Ok((Vec::new(), left));
    }
    let mut seen = HashSet::from([own.clone()]);
    let mut open = vec![own];
    let mut found = Vec::new();
    while let Some(interface) = open.pop() {
        for ty in &types {
            if seen.contains(ty) || fulfils(&mut all, ty, &interface).is_none() {
                continue;
            }
            seen.insert(ty.clone());
            found.push(node(&all, ty));
            for other in &interfaces {
                if !seen.contains(other) && fulfils(&mut all, ty, other).is_some() {
                    seen.insert(other.clone());
                    found.push(node(&all, other));
                    open.push(other.clone());
                }
            }
        }
    }
    Ok((found, Vec::new()))
}

impl Methods<'_> {
    fn embedded(&self, owner: &Owner) -> Vec<String> {
        let bases = self
            .types
            .get(owner)
            .and_then(|ty| ty.properties.get("bases"));
        let bases = bases.and_then(|bases| bases.as_array());
        let names = bases.into_iter().flatten().filter_map(|base| base.as_str());
        // `Store{Item}` is only what the `Store` beside it holds.
        let names = names.filter(|name| !name.contains('{'));
        names.map(str::to_string).collect()
    }

    /// The methods of an interface; nothing if it embeds one that is not here.
    fn asked_for(&self, interface: &Owner, depth: usize) -> Option<Vec<Node>> {
        let own = self.of.get(interface).into_iter().flatten();
        let mut all: Vec<Node> = own.map(|(_, node)| node.clone()).collect();
        for base in self.embedded(interface) {
            let base = (interface.0.clone(), base);
            if depth > 8 || !self.types.contains_key(&base) {
                return None;
            }
            all.extend(self.asked_for(&base, depth + 1)?);
        }
        Some(all)
    }

    /// The method of a type, or that of a type which it embeds.
    fn method(&self, ty: &Owner, name: &str, depth: usize) -> Option<Node> {
        if let Some(node) = self.of.get(ty).and_then(|methods| methods.get(name)) {
            return Some(node.clone());
        }
        let bases = self.embedded(ty);
        let mut bases = bases.into_iter().filter(|_| depth < 8);
        bases.find_map(|base| self.method(&(ty.0.clone(), base), name, depth + 1))
    }

    /// The types that a method takes and gives.
    fn signature(&mut self, method: &Node) -> Option<String> {
        if let Some(known) = self.signatures.get(&method.id) {
            return known.clone();
        }
        let source = std::fs::read(self.root.join(&method.file_path)).ok()?;
        let language = greppy_parser::language_of(Path::new(&method.file_path), &source);
        let (_, tree) = greppy_parser::script::code_tree(language, &source)?;
        let mut open = vec![tree.root_node()];
        let mut found = None;
        while let Some(node) = open.pop() {
            let lines = node.start_position().row as i64 + 1..=node.end_position().row as i64 + 1;
            if !lines.contains(&method.start_line) {
                continue;
            }
            let is_it = node.kind().starts_with("method_")
                && node
                    .child_by_field_name("name")
                    .is_some_and(|name| source[name.byte_range()] == *method.name.as_bytes());
            if is_it && node.start_position().row as i64 + 1 == method.start_line {
                let part = |field| node.child_by_field_name(field);
                let takes = part("parameters").map(|all| types_in(&source, all));
                let gives = part("result").map(|all| types_in(&source, all));
                found = Some(format!(
                    "({}) ({})",
                    takes.unwrap_or_default(),
                    gives.unwrap_or_default()
                ));
                break;
            }
            let mut cursor = node.walk();
            open.extend(node.named_children(&mut cursor));
        }
        self.signatures.insert(method.id, found.clone());
        found
    }
}

/// `int, string, string` of `(n int, a, b string)`, without the packages.
fn types_in(source: &[u8], all: SyntaxNode<'_>) -> String {
    let text = |node: SyntaxNode<'_>| {
        let text = String::from_utf8_lossy(&source[node.byte_range()]).into_owned();
        let text: String = text.split_whitespace().collect();
        let mut plain = String::new();
        for part in text.split_inclusive(|c: char| !c.is_alphanumeric() && c != '_') {
            // `store.Row` is `Row` in its package.
            let is_package = part.len() > 1 && part.ends_with('.');
            plain.push_str(if is_package { "" } else { part });
        }
        plain
    };
    if all.kind() != "parameter_list" {
        return text(all);
    }
    let mut types = Vec::new();
    let mut cursor = all.walk();
    for part in all.named_children(&mut cursor) {
        let Some(ty) = part.child_by_field_name("type") else {
            continue;
        };
        let mut names = part.walk();
        let count = part.children_by_field_name("name", &mut names).count();
        let several = match part.kind() {
            "variadic_parameter_declaration" => "...",
            _ => "",
        };
        for _ in 0..count.max(1) {
            types.push(format!("{several}{}", text(ty)));
        }
    }
    types.join(",")
}

fn folder(path: &str) -> String {
    path.rsplit_once('/')
        .map_or("", |(folder, _)| folder)
        .to_string()
}

/// `("store", "mem")` of `store/a.go::mem::Get`.
fn owner_of(method: &Node) -> Option<Owner> {
    let rest = method.qualified_name.strip_prefix(&*method.file_path)?;
    let (owner, _) = rest.strip_prefix("::")?.rsplit_once("::")?;
    Some((folder(&method.file_path), owner.to_string()))
}
