//! What a renaming touches. For a method in the languages with classes: its
//! declarations in the type, its bases and its subclasses, and the calls that
//! the graph resolved to one of those. For a function or a type: its definition
//! and the uses that the graph resolved to it. A definition of the same name
//! elsewhere stays, and what the source leaves open is reported, not guessed.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use greppy_core::Result;
use greppy_edit::verbs::{
    constructor_sites, definition_site, is_static_function, key_sites, local_sites,
    outside_constructors, overload_sites, own_export_sites, prototype_sites,
    rename_definition_sites, rename_identifier_sites,
};
use greppy_parser::script::code_tree;
use greppy_parser::{SyntaxNode, SyntaxTree};
use greppy_store::{Node, Store};

use crate::rust_foreign::names_foreign;
use crate::{line_range_to_bytes, overloads, EditRefusal, EditResult};

const LIMIT: usize = 100_000;
const TYPES: [&str; 7] = [
    "Class",
    "Interface",
    "Struct",
    "Enum",
    "Trait",
    "Object",
    "Type",
];
/// How many places a note lists by line.
const MAX_LISTED: usize = 12;

#[derive(Default)]
pub(crate) struct MemberRename {
    pub scopes: BTreeMap<String, Vec<(usize, usize)>>,
    /// The lines of which the graph says where in them the uses are.
    exact: HashSet<Line>,
    /// `{ size }`, where the variable keeps its name and the field does not.
    pub keys: BTreeMap<String, Vec<usize>>,
    /// Places that may mean the method and keep the old name.
    pub notes: Vec<String>,
}

pub(crate) type Line = (String, usize);

/// The plan for `selected`, or `None` if it is not a method of a language
/// whose calls the graph resolves by the type of their receiver.
pub(crate) fn plan(
    store: &Store,
    root: &Path,
    selected: &[Node],
    name: &str,
    symbol: &str,
) -> Result<Option<EditResult<MemberRename>>> {
    let supported = |path: &str| {
        let language = greppy_parser::language_for_path(Path::new(path));
        greppy_parser::receivers::supports(language)
    };
    let Some(owner) = selected.first().and_then(full_owner_of) else {
        return Ok(None);
    };
    if !selected
        .iter()
        .all(|def| def.label == "Method" && supported(&def.file_path))
    {
        return Ok(None);
    }
    // `a.java::value` names it in an interface and in the class that has it.
    let mut selected = selected;
    if !selected.iter().all(|def| full_owner_of(def) == Some(owner)) {
        let related = family(store, &selected[0].project, &selected[..1], owner, selected)?;
        if !related.is_ok_and(|ids| selected.iter().all(|def| ids.contains(&def.id))) {
            return Ok(None);
        }
        selected = &selected[..1];
    }
    let project = &selected[0].project;
    let mut methods = store.list_nodes_by_name(project, name, LIMIT)?;
    methods.retain(|node| {
        matches!(node.label.as_str(), "Method" | "Function")
            || (one_name_for_all(&node.file_path) && is_of_type(store, node).unwrap_or(false))
    });
    let mut family = match family(store, project, selected, owner, &methods)? {
        Ok(family) => family,
        Err(several) => {
            return Ok(Some(Err(EditRefusal::new(
                "ambiguous_symbol",
                format!(
                    "`{symbol}` belongs to a hierarchy with `{several}`, and the project has several types of that name — nothing written"
                ),
                12,
            ))))
        }
    };

    let (with, asked) = crate::go_interfaces::with_one_name(store, root, &selected[0])?;
    family.extend(with.iter().map(|method| method.id));
    let (mut plan, mut possible) = match places(store, root, &methods, &family, name, symbol)? {
        Ok(found) => found,
        Err(refusal) => return Ok(Some(Err(refusal))),
    };
    if !asked.is_empty() {
        let lines = asked.iter().filter(|method| !family.contains(&method.id));
        let lines: BTreeSet<Line> = lines
            .map(|method| (method.file_path.clone(), method.start_line.max(1) as usize))
            .collect();
        plan.note(name, "of an interface that needs both alike", &lines);
        possible.retain(|line| !lines.contains(line));
    }
    possible.extend(unseen_members(store, root, selected, &plan, name)?);
    plan.note(name, "receiver type not proven", &possible);
    Ok(Some(Ok(plan)))
}

/// `attr_reader :size` is the method `size` and reads `@size`: neither can get
/// another name alone.
pub(crate) fn tied_in_ruby(store: &Store, root: &Path, def: &Node) -> Result<Option<EditRefusal>> {
    if !def.file_path.ends_with(".rb") {
        return Ok(None);
    }
    let method = def.name.trim_start_matches('@');
    let Some(class) = def.qualified_name.strip_suffix(&*def.name) else {
        return Ok(None);
    };
    let nodes = store.list_nodes_by_name(&def.project, method, LIMIT)?;
    let of_class = |node: &&Node| node.qualified_name == format!("{class}{method}");
    let Some(reader) = nodes.iter().find(of_class) else {
        return Ok(None);
    };
    let source = std::fs::read_to_string(root.join(&reader.file_path)).unwrap_or_default();
    let line = source.lines().nth(reader.start_line.max(1) as usize - 1);
    let Some(line) = line.map(str::trim).filter(|line| line.starts_with("attr_")) else {
        return Ok(None);
    };
    Ok(Some(EditRefusal::new(
        "unresolved_reference",
        format!(
            "`{line}` at {}:{} makes the method `{method}` of `@{method}`, so both have to change \
             together — nothing written\nnext: change them in one `greppy patch`; \
             the places are in `greppy who-calls {method}` and `greppy who-calls @{method}`",
            reader.file_path, reader.start_line
        ),
        12,
    )))
}

/// Places in files that stay as they are where a member of the name is used but
/// the parser saw no call, as with `item.total` in Scala.
fn unseen_members(
    store: &Store,
    root: &Path,
    selected: &[Node],
    plan: &MemberRename,
    name: &str,
) -> Result<Vec<Line>> {
    let project = &selected[0].project;
    let language = language_family(&selected[0].file_path);
    let mut found = Vec::new();
    for state in store.list_file_states(project)? {
        let path = state.rel_path.as_str();
        if plan.scopes.contains_key(path) || language_family(path) != language {
            continue;
        }
        let Ok(source) = std::fs::read(root.join(path)) else {
            continue;
        };
        let member = |start: usize| is_member(path, &source, start);
        if !source
            .windows(name.len())
            .enumerate()
            .any(|(at, word)| word == name.as_bytes() && member(at))
        {
            continue;
        }
        let sites = rename_identifier_sites(Path::new(path), &source, &[(0, usize::MAX)], name);
        let mut lines = sites
            .unwrap_or_default()
            .into_iter()
            .filter(|(start, _)| member(*start))
            .map(|(start, _)| line_at(&source, start))
            .collect::<BTreeSet<_>>();
        if lines.is_empty() {
            continue;
        }
        for edge in store.list_raw_edges_for_file(project, path)? {
            let named = ["callee_name", "ref_name", "imported_name"]
                .iter()
                .any(|key| {
                    let value = edge.properties.get(*key).and_then(|value| value.as_str());
                    value.is_some_and(|value| value.ends_with(name))
                });
            if named {
                lines_of(&edge.properties).for_each(|line| {
                    lines.remove(&line);
                });
            }
        }
        found.extend(lines.into_iter().map(|line| (path.to_string(), line)));
    }
    Ok(found)
}

/// The addresses of `selected`, if they are definitions that have nothing but
/// their name in common.
pub(crate) fn unrelated(store: &Store, selected: &[Node]) -> Result<Option<Vec<String>>> {
    // A type and its `impl`, constructor or namespace stand at one place, and
    // so do the overloads of a function.
    let place = |def: &Node| {
        let mut path = overloads::owners(&def.qualified_name, &def.file_path, &def.label)
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        if path.last() == Some(&def.name) {
            path.pop();
        }
        (def.file_path.clone(), path)
    };
    let mut places = BTreeMap::new();
    for def in selected.iter().filter(|def| def.label != "Impl") {
        places.entry(place(def)).or_insert(def);
    }
    if places.len() < 2 {
        return Ok(None);
    }
    let first = &selected[0];
    if let Some(owner) = full_owner_of(first) {
        if selected.iter().all(|def| def.label == "Method") {
            let related = family(store, &first.project, &selected[..1], owner, selected)?;
            if related.is_ok_and(|ids| selected.iter().all(|def| ids.contains(&def.id))) {
                return Ok(None);
            }
        }
    }
    let names = places.values().map(|def| def.qualified_name.clone());
    Ok(Some(names.collect()))
}

/// The plan for the function or type `selected`, or `None` if it is a method or
/// the project has no other definition of that name; with `alone` then too.
pub(crate) fn plan_free(
    store: &Store,
    root: &Path,
    selected: &[Node],
    name: &str,
    symbol: &str,
    alone: bool,
) -> Result<Option<EditResult<MemberRename>>> {
    use greppy_parser::Language;
    let Some(first) = selected.first() else {
        return Ok(None);
    };
    let (file, language) = (&first.file_path, language_family(&first.file_path));
    let exact = |path: &str| {
        !matches!(
            greppy_parser::language_for_path(Path::new(path)),
            Language::Rust
        )
    };
    if !exact(file)
        || !selected.iter().all(|def| {
            &def.file_path == file && (def.label != "Method" || owner_of(def) == Some(name))
        })
    {
        return Ok(None);
    }
    let definitions = store
        .list_nodes_by_name(&first.project, name, LIMIT)?
        .into_iter()
        .filter(|node| {
            matches!(
                node.label.as_str(),
                "Function"
                    | "Method"
                    | "Variable"
                    | "Field"
                    | "Macro"
                    | "Target"
                    | "Table"
                    | "View"
            ) || TYPES.contains(&node.label.as_str())
        })
        .filter(|node| language_family(&node.file_path) == language)
        .collect::<Vec<_>>();
    // One definition can have several nodes: a class and its constructor.
    let scope = |node: &Node| node.qualified_name.rsplit("::").nth(1).map(str::to_owned);
    let place = scope(first);
    let mut same = definitions
        .iter()
        .filter(|node| {
            &node.file_path == file
                && (owner_of(node) == Some(name)
                    || node.start_line == first.start_line
                    || (scope(node) == place && node.label == first.label))
        })
        .map(|node| node.id)
        .chain(selected.iter().map(|def| def.id))
        .collect::<HashSet<_>>();
    // What a subclass sets anew is the same field.
    let mut is_inherited = false;
    let owner = full_owner_of(first);
    if let Some(owner) = owner.filter(|_| is_of_type(store, first).unwrap_or(false)) {
        let mut fields = definitions.clone();
        fields.retain(|field| match &*field.label {
            "Method" => one_name_for_all(&field.file_path),
            _ => is_of_type(store, field).unwrap_or(false),
        });
        let ids = family(store, &first.project, selected, owner, &fields)?;
        for id in ids.unwrap_or_default() {
            is_inherited |= same.insert(id);
        }
    }
    let is_c = matches!(
        greppy_parser::language_for_path(Path::new(file)),
        Language::C | Language::Cpp
    );
    if is_c && TYPES.contains(&&*first.label) {
        same.extend(constructors_in_c(store, first, &definitions)?);
    }
    // `other.size` may be the field of a type that is not in the project.
    let is_sure = is_c || first.label != "Field" && !is_inherited;
    if !alone && is_sure && definitions.iter().all(|node| same.contains(&node.id)) {
        return Ok(None);
    }
    let (mut plan, mut possible) = match places(store, root, &definitions, &same, name, symbol)? {
        Ok(found) => found,
        Err(refusal) => return Ok(Some(Err(refusal))),
    };
    // `export { Card };` names the `Card` of this file, if it has only one.
    let here = |def: &&Node| &def.file_path == file && !same.contains(&def.id);
    if !definitions.iter().any(|def| here(&def)) {
        let source = std::fs::read(root.join(file)).unwrap_or_default();
        for site in own_export_sites(Path::new(file), &source, name) {
            possible.remove(&(file.clone(), line_at(&source, site.0)));
            plan.scopes.entry(file.clone()).or_default().push(site);
        }
    }
    if is_c {
        let others: Vec<_> = definitions
            .iter()
            .filter(|def| !same.contains(&def.id))
            .collect();
        add_in_c(store, root, first, &others, &mut plan, &mut possible)?;
    }
    // A use in another file that the graph could not resolve.
    let mut defined = definitions
        .iter()
        .map(|node| node.file_path.as_str())
        .collect::<HashSet<_>>();
    defined.extend(plan.scopes.keys().map(String::as_str));
    let mut open = Vec::new();
    for state in store.list_file_states(&first.project)? {
        let path = state.rel_path.as_str();
        if defined.contains(path) || language_family(path) != language {
            continue;
        }
        let Ok(source) = std::fs::read(root.join(path)) else {
            continue;
        };
        if !source
            .windows(name.len())
            .any(|word| word == name.as_bytes())
        {
            continue;
        }
        let sites = rename_identifier_sites(Path::new(path), &source, &[(0, usize::MAX)], name);
        for (start, _) in sites.unwrap_or_default() {
            open.push((path.to_string(), line_at(&source, start)));
        }
    }
    if first.label == "Field" {
        let files = open.iter().map(|(path, _)| path.clone());
        let files = files.chain(plan.scopes.keys().cloned()).collect();
        let is_only = definitions.iter().all(|def| same.contains(&def.id));
        add_unowned(store, root, first, files, is_only, &mut plan, &mut possible)?;
        let line = |path: &str, start: usize| {
            let source = std::fs::read(root.join(path)).unwrap_or_default();
            (path.to_string(), line_at(&source, start))
        };
        let known: HashSet<Line> = plan
            .scopes
            .iter()
            .filter(|(path, _)| open.iter().any(|(open, _)| open == *path))
            .flat_map(|(path, sites)| sites.iter().map(|site| line(path, site.0)))
            .collect();
        open.retain(|place| !known.contains(place));
    }
    let resolved = resolved_lines(store, &definitions, false)?;
    possible.extend(open.into_iter().filter(|line| !resolved.contains(line)));
    for other in definitions.iter().filter(|def| !same.contains(&def.id)) {
        let line = other.start_line.max(1) as usize;
        possible.remove(&(other.file_path.clone(), line));
    }
    plan.note(name, "not proven to be this one", &possible);
    let mut set = BTreeSet::new();
    for def in definitions.iter().filter(|def| same.contains(&def.id)) {
        // `refine({ when: (a) => a > 1 })` defines what a field has to be.
        for edge in store.outgoing_edges(def.id, Some("USAGE"), LIMIT)? {
            let is_here = lines_of(&edge.properties).any(|line| line as i64 == def.start_line);
            let field = definitions.iter().find(|field| field.id == edge.target_id);
            let field = field.filter(|field| is_here && !same.contains(&field.id));
            if let Some(field) = field.filter(|field| field.label == "Field") {
                set.insert((field.file_path.clone(), field.start_line.max(1) as usize));
            }
        }
    }
    plan.note(name, "the field that this one sets", &set);
    Ok(Some(Ok(plan)))
}

/// The namespace of a definition in C++: `shop` for `int shop::total(int v)` and
/// `shop::Box::Box()`, and for what stands in `namespace shop { .. }`.
fn space_in_c(def: &Node) -> String {
    let owner = full_owner_of(def).filter(|owner| *owner != def.label);
    let owner = match &*def.label {
        "Method" => owner.and_then(|owner| Some(owner.rsplit_once('.')?.0)),
        _ => owner,
    };
    let module = def.properties.get("module").and_then(|name| name.as_str());
    module.or(owner).unwrap_or("").to_string()
}

/// `Box::Box(..) { .. }` of the class `def`, which may stand in another file.
fn constructors_in_c(store: &Store, def: &Node, all: &[Node]) -> Result<Vec<i64>> {
    let own = space_in_c(def);
    let users = |def: &Node| -> Result<HashSet<String>> {
        let mut files = HashSet::from([def.file_path.clone()]);
        for edge in store.incoming_edges(def.id, None, LIMIT)? {
            files.extend(store.get_node(edge.source_id)?.map(|node| node.file_path));
        }
        Ok(files)
    };
    // Two programs of a project may have a class of the name each.
    let mut others = HashSet::new();
    for other in all {
        if other.id != def.id && TYPES.contains(&&*other.label) && space_in_c(other) == own {
            others.extend(users(other)?);
        }
    }
    let known = users(def)?;
    let is_its = |node: &&Node| {
        node.label == "Method"
            && owner_of(node) == Some(&def.name)
            && space_in_c(node) == own
            && (others.is_empty()
                || known.contains(&node.file_path) && !others.contains(&node.file_path))
    };
    Ok(all.iter().filter(is_its).map(|node| node.id).collect())
}

/// Add the places in C and C++ that have the name of `def` and no use in the
/// graph: the prototypes of a function, and the constructors of a class that
/// stand outside of it.
fn add_in_c(
    store: &Store,
    root: &Path,
    def: &Node,
    others: &[&Node],
    plan: &mut MemberRename,
    possible: &mut BTreeSet<Line>,
) -> Result<()> {
    let name = def.name.as_str();
    let is_type = TYPES.contains(&&*def.label);
    let is_static = |def: &Node| {
        let source = std::fs::read(root.join(&def.file_path)).unwrap_or_default();
        let (start, end) = (def.start_line.max(1) as usize, def.end_line.max(1) as usize);
        let span = line_range_to_bytes(&source, start, end);
        is_static_function(Path::new(&def.file_path), &source, span)
    };
    let own = space_in_c(def);
    // One of its name and namespace that others see is the one of a prototype.
    let is_one = def.label == "Function"
        && !is_static(def)
        && !others.iter().any(|other| {
            other.label == "Function" && space_in_c(other) == own && !is_static(other)
        });
    if !is_one && !is_type {
        return Ok(());
    }
    let others: Vec<Node> = others.iter().map(|def| (*def).clone()).collect();
    let of_others = resolved_lines(store, &others, false)?;
    for state in store.list_file_states(&def.project)? {
        let path = state.rel_path;
        if language_family(&path) != language_family(&def.file_path) {
            continue;
        }
        let Ok(source) = std::fs::read(root.join(&path)) else {
            continue;
        };
        let word = |word: &[u8]| word == name.as_bytes();
        if !source.windows(name.len()).any(word) {
            continue;
        }
        let file = Path::new(&path);
        let mut found = Vec::new();
        if is_one {
            let all = prototype_sites(file, &source, name).into_iter();
            found.extend(all.filter(|(_, of)| *of == own).map(|(site, _)| site));
        }
        if is_type {
            let known = plan.scopes.get(&path).cloned().unwrap_or_default();
            let is_alone = !known.is_empty()
                && !others.iter().any(|other| other.file_path == path)
                && !of_others.iter().any(|(file, _)| *file == path);
            for (scope, named) in outside_constructors(file, &source, name) {
                if is_alone || known.contains(&scope) {
                    found.extend([scope, named]);
                }
            }
        }
        if found.is_empty() {
            continue;
        }
        let sites = plan.scopes.entry(path.clone()).or_default();
        for site in found {
            if !sites.contains(&site) {
                sites.push(site);
            }
        }
        // What is left on a line keeps the line open.
        let all = rename_identifier_sites(file, &source, &[(0, usize::MAX)], name);
        let left: HashSet<usize> = all
            .unwrap_or_default()
            .iter()
            .filter(|site| !sites.contains(site))
            .map(|site| line_at(&source, site.0))
            .collect();
        possible.retain(|(file, line)| *file != path || left.contains(line));
    }
    Ok(())
}

/// Whether a type has a value or a method of a name, not both, so that one can
/// fulfil the other: `size = 1` in Dart what `int get size;` asks for.
fn one_name_for_all(path: &str) -> bool {
    let language = greppy_parser::language_for_path(Path::new(path));
    language.is_js_family() || matches!(language.name(), "dart" | "python" | "scala" | "swift")
}

/// Whether `node` is a value that a type declares. In Swift that is a
/// `Variable`, as is one that stands in no type.
fn is_of_type(store: &Store, node: &Node) -> Result<bool> {
    let Some(owner) = full_owner_of(node).filter(|_| node.label == "Variable") else {
        return Ok(node.label == "Field");
    };
    let around = store.list_nodes_by_name(&node.project, simple(owner), LIMIT)?;
    Ok(around.iter().any(|ty| {
        ty.file_path == node.file_path
            && TYPES.contains(&&*ty.label)
            && ty.start_line <= node.start_line
            && node.end_line <= ty.end_line
    }))
}

/// Add the places that name the field `field` with no value before it: `size` in
/// the class itself, and `Box(size: 1)`.
fn add_unowned(
    store: &Store,
    root: &Path,
    field: &Node,
    files: BTreeSet<String>,
    is_only: bool,
    plan: &mut MemberRename,
    possible: &mut BTreeSet<Line>,
) -> Result<()> {
    let Some(owner) = owner_of(field) else {
        return Ok(());
    };
    let types = store.list_nodes_by_name(&field.project, owner, LIMIT)?;
    let types: Vec<_> = types
        .iter()
        .filter(|node| TYPES.contains(&&*node.label))
        .filter(|node| language_family(&node.file_path) == language_family(&field.file_path))
        .collect();
    let around = types.iter().filter(|ty| {
        ty.file_path == field.file_path && (ty.start_line..=ty.end_line).contains(&field.start_line)
    });
    let around: Vec<_> = around.map(|ty| (ty.start_line, ty.end_line)).collect();
    let locals = |path: &str, source: &[u8]| {
        let own = plan.scopes.get(path).map_or(&[][..], Vec::as_slice);
        let own = if path == field.file_path { own } else { &[] };
        local_sites(Path::new(path), source, &field.name, own)
    };
    let source = std::fs::read(root.join(&field.file_path)).unwrap_or_default();
    // `Box(size: 1)` is a parameter of its constructor, if that has one.
    let is_named = types.len() == 1
        && !(locals(&field.file_path, &source).takers.iter()).any(|taker| taker == owner);
    let mut found = Vec::new();
    for path in files {
        let Ok(source) = std::fs::read(root.join(&path)) else {
            continue;
        };
        let file = Path::new(&path);
        let all = [(0, usize::MAX)];
        let sites = rename_identifier_sites(file, &source, &all, &field.name).unwrap_or_default();
        let locals = locals(&path, &source);
        let keys = key_sites(file, &source, &sites);
        for site in sites {
            let label = locals.labels.iter().find(|(at, _)| *at == site);
            let line = line_at(&source, site.0) as i64;
            let is_meant = match label {
                Some((_, called)) => is_named && (called == owner || is_only && called == "copy"),
                None => {
                    path == field.file_path
                        && !field.file_path.ends_with(".py")
                        && around
                            .iter()
                            .any(|(start, end)| (*start..=*end).contains(&line))
                        && (!is_member(&path, &source, site.0)
                            // `Box({this.size = 0})`
                            || path.ends_with(".dart") && source[..site.0].ends_with(b"this."))
                        && !locals.sites.contains(&site)
                        && !keys.contains(&site)
                }
            };
            if is_meant {
                found.push((path.clone(), site));
            }
        }
    }
    for (path, site) in found {
        let sites = plan.scopes.entry(path.clone()).or_default();
        if !sites.contains(&site) {
            sites.push(site);
        }
        let source = std::fs::read(root.join(&path)).unwrap_or_default();
        let line = line_at(&source, site.0);
        let range = line_range_to_bytes(&source, line, line);
        let on_line = rename_identifier_sites(Path::new(&path), &source, &[range], &field.name);
        if on_line
            .unwrap_or_default()
            .iter()
            .all(|site| sites.contains(site))
        {
            possible.remove(&(path, line));
        }
    }
    Ok(())
}

/// Why there is no plan for a Rust name.
pub(crate) enum Open {
    /// The graph does not know what these places mean.
    At(BTreeSet<Line>),
    Never(EditRefusal),
}

pub(crate) fn unproven(name: &str, symbol: &str, places: &BTreeSet<Line>) -> String {
    format!(
        "`{name}` is not proven to be or not to be `{symbol}` at {} — nothing written",
        listed(places)
    )
}

/// `const EDGE` and `type Ink` in a trait or an `impl`.
fn is_associated(node: &Node) -> bool {
    matches!(node.label.as_str(), "AssocConst" | "AssocType")
}

/// The other methods that have to keep the name of one.
enum OfTrait {
    /// It is of no trait.
    None,
    /// What the trait declares, and what the types make of it.
    All(Vec<i64>),
    /// This trait is not in the project, or there are several of that name.
    Unknown(String),
}

fn with_the_trait(store: &Store, selected: &[Node], methods: &[Node]) -> Result<OfTrait> {
    let of_trait = |def: &Node| {
        let name = def.properties.get("rust_trait_impl")?.as_str()?;
        Some(name.to_owned())
    };
    let project = &selected[0].project;
    let is_trait = |name: &str| -> Result<usize> {
        let types = store.list_nodes_by_name(project, name, LIMIT)?;
        let traits = types
            .iter()
            .filter(|ty| ty.file_path.ends_with(".rs"))
            .filter(|ty| matches!(ty.label.as_str(), "Interface" | "Trait"));
        Ok(traits.count())
    };
    let name = match selected.iter().find_map(of_trait) {
        Some(name) => name,
        None => match full_owner_of(&selected[0]) {
            Some(owner) if is_trait(owner)? > 0 => owner.to_owned(),
            _ => return Ok(OfTrait::None),
        },
    };
    // `impl Draw for Dot` beside `impl Dot`, both with a `paint`.
    let is_of = |def: &Node| match of_trait(def) {
        Some(of) => of == name,
        None => full_owner_of(def) == Some(&*name),
    };
    if is_trait(&name)? != 1 || !selected.iter().all(is_of) {
        return Ok(OfTrait::Unknown(name));
    }
    let all = methods.iter().filter(|def| is_of(def)).map(|def| def.id);
    Ok(OfTrait::All(all.collect()))
}

/// The plan for the Rust function, method or type `selected`, if the graph knows
/// for every place in the project that has its name whether it is meant. `Err`
/// has the places that it does not know, or why nobody can do it.
pub(crate) fn plan_rust(
    store: &Store,
    root: &Path,
    selected: &[Node],
    name: &str,
    symbol: &str,
) -> Result<Option<std::result::Result<MemberRename, Open>>> {
    let Some(first) = selected.first() else {
        return Ok(None);
    };
    let is_rust = |path: &str| path.ends_with(".rs");
    let known = |node: &Node| {
        TYPES.contains(&node.label.as_str())
            || matches!(node.label.as_str(), "Function" | "Method" | "Impl")
            || is_associated(node)
    };
    if !is_rust(&first.file_path)
        || !selected
            .iter()
            .all(|def| def.file_path == first.file_path && known(def))
    {
        return Ok(None);
    }
    let definitions = store
        .list_nodes_by_name(&first.project, name, LIMIT)?
        .into_iter()
        .filter(|node| is_rust(&node.file_path) && known(node))
        .collect::<Vec<_>>();
    let mut ids = selected.iter().map(|def| def.id).collect::<HashSet<_>>();
    let mut is_of_trait = false;
    if first.label == "Method" || is_associated(first) {
        match with_the_trait(store, selected, &definitions)? {
            OfTrait::None => {}
            OfTrait::All(all) => {
                is_of_trait = true;
                ids.extend(all);
            }
            OfTrait::Unknown(of) => {
                return Ok(Some(Err(Open::Never(EditRefusal::new(
                    "unresolved_reference_identity",
                    format!("`{symbol}` has the name that `{of}` asks for — nothing written"),
                    12,
                )))));
            }
        }
    }
    // A use that nobody can say the place of.
    for id in &ids {
        let uses = store.incoming_edges(*id, None, LIMIT)?;
        if uses.iter().any(|edge| {
            matches!(edge.edge_type.as_str(), "CALLS" | "USAGE" | "USES")
                && lines_of(&edge.properties).next().is_none()
        }) {
            return Ok(None);
        }
    }
    let (plan, possible) = match places(store, root, &definitions, &ids, name, symbol)? {
        Ok(found) => found,
        Err(refusal) if is_of_trait => return Ok(Some(Err(Open::Never(refusal)))),
        Err(_) => return Ok(None),
    };
    let mut open = possible;
    let others = definitions
        .iter()
        .filter(|def| !ids.contains(&def.id))
        .cloned()
        .collect::<Vec<_>>();
    let others = resolved_lines(store, &others, false)?;
    // `Flag::Arg` beside a type `Arg`.
    let variants = store
        .list_nodes_by_name(&first.project, name, LIMIT)?
        .into_iter()
        .filter(|node| is_rust(&node.file_path) && node.label == "EnumVariant")
        .collect::<Vec<_>>();
    let variants = resolved_lines(store, &variants, false)?;
    let is_value = matches!(&*first.label, "Function" | "Method" | "AssocConst");
    // From the disk: a file that came after the index has uses, too.
    let Ok(files) = greppy_discover::walk(root) else {
        return Ok(None);
    };
    let paths = files.iter().map(|entry| entry.rel_path.as_str());
    let crates = greppy_indexer::foreign::foreign_crates(root, paths);
    for entry in &files {
        let path = entry.rel_path.as_str();
        if !is_rust(path) {
            continue;
        }
        let Ok(source) = std::fs::read(root.join(path)) else {
            return Ok(None);
        };
        if !source
            .windows(name.len())
            .any(|word| word == name.as_bytes())
        {
            continue;
        }
        let (file, all) = (Path::new(path), (0, usize::MAX));
        let (Some(sites), Some(defined)) = (
            rename_identifier_sites(file, &source, &[all], name),
            rename_definition_sites(file, &source, all, name),
        ) else {
            return Ok(None);
        };
        let planned = plan.scopes.get(path).map(Vec::as_slice).unwrap_or(&[]);
        let fields = key_sites(file, &source, &sites);
        let locals = local_sites(file, &source, name, planned).sites;
        // The parameter of a closure stays unproven.
        let is_local =
            |site: &(usize, usize)| locals.contains(site) && !in_closure_over(&source, name, *site);
        let tree = code_tree(greppy_parser::Language::Rust, &source).map(|(_, tree)| tree);
        // The only one of the name in `use a::{\n    b,\n    Name,\n};`, whose
        // import stands with the first line.
        let all_sites = sites.clone();
        let is_other_import = |site: &(usize, usize)| {
            let import = tree.as_ref().and_then(|tree| import_around(tree, *site));
            import.is_some_and(|import| {
                let first = line_at(&source, import.start);
                let last = line_at(&source, import.end);
                let of_name = all_sites.iter().filter(|site| import.contains(&site.0));
                of_name.count() == 1
                    && (first..=last).any(|line| others.contains(&(path.to_string(), line)))
            })
        };
        let is_elsewhere = |site: &(usize, usize)| {
            let before = source[..site.0].trim_ascii_end();
            let called_on = before.ends_with(b".") && !before.ends_with(b"..");
            let of_enum = before.ends_with(b"::")
                && variants.contains(&(path.to_string(), line_at(&source, site.0)));
            // `command.spawn()` is never the function `spawn`.
            !planned.contains(site)
                && (called_on && first.label != "Method" || of_enum || is_other_import(site))
                || tree.as_ref().is_some_and(|tree| {
                    is_value && leads_on(tree, *site)
                        || !planned.contains(site)
                            && !is_value
                            && is_of_type_parameter(tree, &source, *site, name)
                        || !planned.contains(site) && names_foreign(tree, &source, *site, &crates)
                })
        };
        let (elsewhere, sites): (Vec<_>, Vec<_>) = sites.into_iter().partition(is_elsewhere);
        for (start, _) in elsewhere {
            let line = line_at(&source, start);
            if !sites.iter().any(|site| line_at(&source, site.0) == line) {
                open.remove(&(path.to_string(), line));
            }
        }
        let mut on_line: BTreeMap<usize, Vec<(usize, usize)>> = BTreeMap::new();
        for site in sites.iter().copied() {
            let line = line_at(&source, site.0);
            // A field or a constant of the name is a definition of its own.
            let another = defined.contains(&site) || fields.contains(&site) || is_local(&site);
            if planned.contains(&site) {
                on_line.entry(line).or_default().push(site);
                if first.label == "Function"
                    && !defined.contains(&site)
                    && tree
                        .as_ref()
                        .is_none_or(|tree| rebound(tree, &source, site, name))
                {
                    open.insert((path.to_string(), line));
                }
            } else if !another && !others.contains(&(path.to_string(), line)) {
                open.insert((path.to_string(), line));
            }
        }
        on_line.retain(|line, sites| {
            sites.len() > 1 && !plan.exact.contains(&(path.to_string(), *line))
        });
        for (line, sites) in on_line {
            if !alike(store, &first.project, path, &source, line, &sites, name)? {
                open.insert((path.to_string(), line));
            }
        }
    }
    Ok(Some(match open.is_empty() {
        true => Ok(plan),
        // The trait and its types only go together, which nobody checks later.
        false if is_of_trait => Err(Open::Never(EditRefusal::new(
            "unresolved_reference_identity",
            unproven(name, symbol, &open),
            12,
        ))),
        false => Err(Open::At(open)),
    }))
}

/// Whether the Rust name at `site` is the `Item` of `fn first<Item>() -> Item`.
fn is_of_type_parameter(
    tree: &greppy_parser::SyntaxTree,
    source: &[u8],
    site: (usize, usize),
    name: &str,
) -> bool {
    let mut around = tree.root_node().descendant_for_byte_range(site.0, site.1);
    if around.is_some_and(|name| !starts_path(name)) {
        return false;
    }
    while let Some(node) = around {
        if let Some(parameters) = node.child_by_field_name("type_parameters") {
            let mut all = (0..parameters.named_child_count())
                .filter_map(|at| parameters.named_child(at))
                .filter_map(|parameter| parameter.child_by_field_name("name"));
            if all.any(|parameter| source.get(parameter.byte_range()) == Some(name.as_bytes())) {
                return true;
            }
        }
        around = node.parent();
    }
    false
}

/// Whether nothing of a path stands before `name`.
fn starts_path(name: greppy_parser::SyntaxNode) -> bool {
    name.prev_sibling()
        .is_none_or(|before| before.kind() != "::")
}

/// The bytes of the `use` that the Rust name at `site` stands in.
fn import_around(
    tree: &greppy_parser::SyntaxTree,
    site: (usize, usize),
) -> Option<std::ops::Range<usize>> {
    let mut node = tree.root_node().descendant_for_byte_range(site.0, site.1)?;
    while node.kind() != "use_declaration" {
        node = node.parent()?;
    }
    Some(node.byte_range())
}

/// Whether more of a path follows the Rust name at `site`: `greet` in
/// `crate::greet::Host` is a module, and no function.
fn leads_on(tree: &greppy_parser::SyntaxTree, site: (usize, usize)) -> bool {
    let mut node = tree.root_node().descendant_for_byte_range(site.0, site.1);
    while let Some((name, path)) = node.and_then(|name| Some((name, name.parent()?))) {
        if !path.kind().starts_with("scoped_") {
            return false;
        }
        if path.child_by_field_name("path") == Some(name) {
            return true;
        }
        node = Some(path);
    }
    false
}

/// Whether the Rust name at `site` stands in a closure that has a parameter of
/// that name.
fn in_closure_over(source: &[u8], name: &str, site: (usize, usize)) -> bool {
    let Some((_, tree)) = code_tree(greppy_parser::Language::Rust, source) else {
        return true;
    };
    let mut around = tree.root_node().descendant_for_byte_range(site.0, site.1);
    while let Some(node) = around {
        let parameters = node
            .child_by_field_name("parameters")
            .filter(|_| node.kind() == "closure_expression");
        if let Some(parameters) = parameters {
            let text = String::from_utf8_lossy(&source[parameters.byte_range()]).into_owned();
            let mut words = text.split(|c: char| !c.is_alphanumeric() && c != '_');
            if words.any(|word| word == name) {
                return true;
            }
        }
        around = node.parent();
    }
    false
}

/// Whether the Rust name at `site` may be a variable: a pattern around it has
/// the name, or a block takes in all of some module.
fn rebound(tree: &SyntaxTree, source: &[u8], site: (usize, usize), name: &str) -> bool {
    let has = |node: Option<SyntaxNode>, wanted: &dyn Fn(SyntaxNode) -> bool| {
        let mut stack = node.into_iter().collect::<Vec<_>>();
        while let Some(node) = stack.pop() {
            if wanted(node) {
                return true;
            }
            // `if is_open(door)` behind the pattern of a match arm binds nothing.
            let guard = (node.kind() == "match_pattern")
                .then(|| node.child_by_field_name("condition"))
                .flatten();
            let parts = (0..node.named_child_count()).filter_map(|at| node.named_child(at));
            stack.extend(parts.filter(|part| Some(*part) != guard));
        }
        false
    };
    let binds = |pattern: Option<SyntaxNode>| {
        has(pattern, &|node| {
            node.kind() == "identifier"
                && source.get(node.byte_range()) == Some(name.as_bytes())
                && node
                    .parent()
                    .is_none_or(|of| of.kind() != "scoped_identifier")
        })
    };
    let mut below = tree.root_node().descendant_for_byte_range(site.0, site.1);
    while let Some(node) = below {
        let bound = match node.kind() {
            "closure_expression" => binds(node.child_by_field_name("parameters")),
            "function_item" => {
                let parameters = node.child_by_field_name("parameters");
                parameters.is_some_and(|parameters| {
                    (0..parameters.named_child_count())
                        .filter_map(|at| parameters.named_child(at))
                        .any(|parameter| binds(parameter.child_by_field_name("pattern")))
                })
            }
            "for_expression" | "match_arm" => binds(node.child_by_field_name("pattern")),
            "if_expression" | "while_expression" => {
                has(node.child_by_field_name("condition"), &|part| {
                    part.kind() == "let_condition" && binds(part.child_by_field_name("pattern"))
                })
            }
            "let_declaration" => node
                .child_by_field_name("pattern")
                .filter(|pattern| pattern.byte_range().contains(&site.0))
                .is_some_and(|pattern| binds(Some(pattern))),
            "block" => (0..node.named_child_count())
                .filter_map(|at| node.named_child(at))
                .any(|part| match part.kind() {
                    "let_declaration" => {
                        part.end_byte() <= site.0 && binds(part.child_by_field_name("pattern"))
                    }
                    "use_declaration" => has(Some(part), &|part| part.kind() == "use_wildcard"),
                    _ => false,
                }),
            _ => false,
        };
        if bound {
            return true;
        }
        below = node.parent();
    }
    false
}

/// Whether the uses that share a line are written alike or have receivers of
/// one type: the graph has a line for each of its uses, not a column.
fn alike(
    store: &Store,
    project: &str,
    path: &str,
    source: &[u8],
    line: usize,
    sites: &[(usize, usize)],
    name: &str,
) -> Result<bool> {
    let part = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b':' | b'.');
    let before = sites.iter().map(|(start, _)| {
        let from = source[..*start].iter().rposition(|byte| !part(*byte));
        &source[from.map_or(0, |at| at + 1)..*start]
    });
    let before = before.collect::<BTreeSet<_>>();
    if before.len() == 1 && before.iter().all(|path| !path.ends_with(b".")) {
        return Ok(true);
    }
    let calls = store.list_raw_edges_for_file(project, path)?;
    let owners = calls
        .iter()
        .filter(|call| {
            let called = call.properties.get("callee_name").and_then(|v| v.as_str());
            called == Some(name) && lines_of(&call.properties).any(|l| l == line)
        })
        .map(|call| call.properties.get("receiver_owner"))
        .collect::<Vec<_>>();
    Ok(owners.len() == sites.len()
        && owners[0].is_some()
        && owners.iter().all(|owner| owner == &owners[0]))
}

/// The lines of all uses that the graph resolved to one of `definitions`, and
/// with `possible` of those that it takes for possible.
pub(crate) fn resolved_lines(
    store: &Store,
    definitions: &[Node],
    possible: bool,
) -> Result<HashSet<Line>> {
    let mut lines = HashSet::new();
    for definition in definitions {
        for edge in store.incoming_edges(definition.id, None, LIMIT)? {
            if edge.edge_type == "POSSIBLE_CALLS" && !possible {
                continue;
            }
            if let Some(source) = store.get_node(edge.source_id)? {
                lines.extend(lines_of(&edge.properties).map(|l| (source.file_path.clone(), l)));
            }
        }
    }
    Ok(lines)
}

/// The bytes of a line, and of the rest of a Rust `use` that starts on it.
fn line_or_use(path: &str, source: &[u8], line: usize) -> (usize, usize) {
    let (start, end) = line_range_to_bytes(source, line, line);
    let text = String::from_utf8_lossy(&source[start..end]);
    let mut words = text.trim_start().split([' ', '(']);
    let statement = path.ends_with(".rs")
        && match words.next() {
            Some("use") => true,
            Some("pub") => words.any(|word| word == "use"),
            _ => false,
        };
    if !statement || text.contains(';') {
        return (start, end);
    }
    let rest = source[end..].iter().position(|byte| *byte == b';');
    (start, rest.map_or(end, |at| end + at))
}

/// Whether the name at `start` is that of a member: `item.total`. In PHP and C
/// an arrow leads to it, elsewhere to the type of a result.
fn is_member(path: &str, source: &[u8], start: usize) -> bool {
    let before = source[..start].trim_ascii_end();
    before.ends_with(b".")
        || (before.ends_with(b"->")
            && matches!(&*language_family(path), "php" | "c" | "cpp" | "objc"))
}

fn line_at(source: &[u8], byte: usize) -> usize {
    1 + source[..byte].iter().filter(|byte| **byte == b'\n').count()
}

impl MemberRename {
    fn note(&mut self, name: &str, why: &str, places: &BTreeSet<Line>) {
        if places.is_empty() {
            return;
        }
        self.notes
            .push(format!("still `{name}`, {why}: {}", listed(places)));
    }
}

/// The first places, and how many more there are.
pub(crate) fn listed(places: &BTreeSet<Line>) -> String {
    let listed = places
        .iter()
        .take(MAX_LISTED)
        .map(|(path, line)| format!("{path}:{line}"))
        .collect::<Vec<_>>()
        .join(" ");
    match places.len().saturating_sub(MAX_LISTED) {
        0 => listed,
        more => format!("{listed} and {more} more"),
    }
}

/// Which of the names in a line are meant, for the lines that have several and
/// where all edges tell.
#[derive(Default)]
struct Places {
    known: HashMap<Line, HashSet<usize>>,
    unknown: HashSet<Line>,
}

impl Places {
    fn add(&mut self, path: &str, properties: &serde_json::Value) {
        let places = properties.get(greppy_parser::reads::PLACES);
        let places = places.and_then(|places| places.as_array());
        let mut told = HashSet::new();
        for pair in places.into_iter().flatten() {
            let at = |index: usize| Some(pair.get(index)?.as_u64()? as usize);
            if let (Some(line), Some(start)) = (at(0), at(1)) {
                told.insert(line);
                let known = self.known.entry((path.to_string(), line)).or_default();
                known.insert(start);
            }
        }
        let open = lines_of(properties).filter(|line| !told.contains(line));
        self.unknown
            .extend(open.map(|line| (path.to_string(), line)));
    }

    fn on(&self, line: &Line) -> Option<&HashSet<usize>> {
        self.known
            .get(line)
            .filter(|_| !self.unknown.contains(line))
    }
}

/// The definitions in `family`, the uses resolved to them, and the lines that
/// may name them and stay.
#[allow(clippy::type_complexity)]
fn places(
    store: &Store,
    root: &Path,
    methods: &[Node],
    family: &HashSet<i64>,
    name: &str,
    symbol: &str,
) -> Result<EditResult<(MemberRename, BTreeSet<Line>)>> {
    // Lines that name one of the methods, and lines that name another one.
    let mut meant: BTreeSet<Line> = BTreeSet::new();
    let mut possible: BTreeSet<Line> = BTreeSet::new();
    let mut other: HashSet<Line> = HashSet::new();
    let mut meant_at = Places::default();
    let (mut others_at, mut possible_at) = (Places::default(), Places::default());
    for method in methods {
        let in_family = family.contains(&method.id);
        for edge in store.incoming_edges(method.id, None, LIMIT)? {
            let target = match edge.edge_type.as_str() {
                "CALLS" | "USAGE" | "USES" | "TYPE_REF" | "IMPORTS" if in_family => &mut meant,
                "POSSIBLE_CALLS" if in_family => &mut possible,
                "CALLS" | "USAGE" | "USES" | "TYPE_REF" | "IMPORTS" => {
                    let Some(source) = store.get_node(edge.source_id)? else {
                        continue;
                    };
                    others_at.add(&source.file_path, &edge.properties);
                    other.extend(lines_of(&edge.properties).map(|l| (source.file_path.clone(), l)));
                    continue;
                }
                _ => continue,
            };
            let Some(source) = store.get_node(edge.source_id)? else {
                continue;
            };
            let places = match &*edge.edge_type {
                "POSSIBLE_CALLS" => &mut possible_at,
                _ => &mut meant_at,
            };
            places.add(&source.file_path, &edge.properties);
            target.extend(lines_of(&edge.properties).map(|l| (source.file_path.clone(), l)));
        }
    }

    // `Item(total=1)` names the field.
    let of_data = methods
        .iter()
        .any(|def| family.contains(&def.id) && matches!(def.label.as_str(), "Variable" | "Field"));
    let is_free = !methods
        .iter()
        .any(|def| family.contains(&def.id) && def.label == "Method");
    // `{ run }` has the member as its key, and as its value what else has the
    // name here.
    let mut is_owned = !is_free;
    for def in methods.iter().filter(|def| family.contains(&def.id)) {
        is_owned |= is_of_type(store, def)?;
    }
    let mut plan = MemberRename::default();
    let mut contents: HashMap<String, Vec<u8>> = HashMap::new();
    let mut content = |path: &str| -> Option<Vec<u8>> {
        if !contents.contains_key(path) {
            contents.insert(path.to_string(), std::fs::read(root.join(path)).ok()?);
        }
        contents.get(path).cloned()
    };
    let unreadable = |path: &str| {
        EditRefusal::new(
            "unresolved_reference",
            format!("cannot read or parse {path} to rename `{symbol}` — nothing written"),
            12,
        )
    };
    for method in methods {
        let (path, start) = (&method.file_path, method.start_line.max(1) as usize);
        if !family.contains(&method.id) {
            continue;
        }
        let Some(source) = content(path) else {
            return Ok(Err(unreadable(path)));
        };
        let file = Path::new(path);
        let span = line_range_to_bytes(&source, start, method.end_line.max(1) as usize);
        let line = line_range_to_bytes(&source, start, start);
        let Some(site) = definition_site(file, &source, line, span, name) else {
            return Ok(Err(unreadable(path)));
        };
        let sites = plan.scopes.entry(path.clone()).or_default();
        sites.push(site);
        // A constructor has the name of its type.
        let builds = match TYPES.contains(&&*method.label) {
            true => constructor_sites(file, &source, span, name),
            false => Vec::new(),
        };
        for other in overload_sites(file, &source, site)
            .into_iter()
            .chain(builds)
        {
            if !sites.contains(&other) {
                sites.push(other);
            }
        }
    }
    let defined = plan.scopes.clone();
    let own = |path: &str| defined.get(path).map(Vec::as_slice).unwrap_or(&[]);
    let mut known: HashMap<String, std::rc::Rc<greppy_parser::Locals>> = HashMap::new();
    let mut locals = |path: &str, source: &[u8]| {
        let found = known.entry(path.to_string()).or_insert_with(|| {
            std::rc::Rc::new(local_sites(Path::new(path), source, name, own(path)))
        });
        found.clone()
    };
    for (path, line) in &meant {
        let Some(source) = content(path) else {
            return Ok(Err(unreadable(path)));
        };
        let file = Path::new(path);
        let range = line_or_use(path, &source, *line);
        let (Some(mut sites), Some(definitions)) = (
            rename_identifier_sites(file, &source, &[range], name),
            rename_definition_sites(file, &source, range, name),
        ) else {
            return Ok(Err(unreadable(path)));
        };
        sites.retain(|site| !definitions.contains(site));
        // `this.size = size` with a parameter `size`.
        let (locals, own) = (locals(path, &source), own(path));
        let is_other = |site: &(usize, usize)| {
            let label = |(at, called): &(_, String)| at == site && locals.takers.contains(called);
            !own.contains(site) && (locals.sites.contains(site) || locals.labels.iter().any(label))
        };
        let is_key = |site: &&(usize, usize)| {
            (of_data || is_owned) && locals.shorthand.contains(&site.0)
                || is_owned && locals.open_shorthand.contains(&site.0)
        };
        let swapped: Vec<_> = sites.iter().filter(is_key).copied().collect();
        if sites.iter().any(|site| !is_other(site)) || !swapped.is_empty() {
            sites.retain(|site| !is_other(site) || swapped.contains(site));
            let keys = plan.keys.entry(path.clone()).or_default();
            keys.extend(swapped.iter().map(|(start, _)| *start));
        }
        if sites.len() > 1 && !of_data {
            let keys = key_sites(file, &source, &sites);
            if keys.len() < sites.len() {
                sites.retain(|site| !keys.contains(site));
            }
            // `run(task.run)`: the bare name is the one that the file knows.
            let bare = |site: &(usize, usize)| !is_member(path, &source, site.0);
            if is_free && sites.iter().any(bare) {
                sites.retain(bare);
            }
        }
        let here = (path.clone(), *line);
        let mut is_open = false;
        if let Some(at) = meant_at.on(&here) {
            plan.exact.insert(here.clone());
            sites.retain(|site| at.contains(&site.0));
        } else {
            for (lines, places) in [
                (other.contains(&here), &others_at),
                (possible.contains(&here), &possible_at),
            ] {
                let is_both =
                    |site: &(usize, usize)| !is_owned && locals.open_shorthand.contains(&site.0);
                match places.on(&here) {
                    Some(at) => sites.retain(|site| !at.contains(&site.0) || is_both(site)),
                    None => is_open |= lines,
                }
            }
        }
        if sites.len() > 1 && is_open {
            return Ok(Err(EditRefusal::new(
                "ambiguous_reference",
                format!(
                    "{path}:{line} calls `{name}` of several types, `{symbol}` among them; put the calls on lines of their own — nothing written"
                ),
                12,
            )));
        }
        // The line may have an alias of it.
        if !sites.is_empty() {
            plan.scopes.entry(path.clone()).or_default().extend(sites);
        }
    }

    // Lines that read a field of the name, which is another one.
    let mut read: HashSet<Line> = HashSet::new();
    if let Some(first) = methods.first() {
        for value in store.list_nodes_by_name(&first.project, name, LIMIT)? {
            if !matches!(&*value.label, "Field" | "Variable") || family.contains(&value.id) {
                continue;
            }
            for edge in store.incoming_edges(value.id, None, LIMIT)? {
                if let Some(source) = store.get_node(edge.source_id)? {
                    let lines = lines_of(&edge.properties);
                    read.extend(lines.map(|line| (source.file_path.clone(), line)));
                }
            }
        }
    }
    // What else has the old name in the files that change.
    let mut left = BTreeSet::new();
    for (path, spans) in &plan.scopes {
        let Some(source) = content(path) else {
            continue;
        };
        let file = Path::new(path);
        let all = [(0, usize::MAX)];
        // Of what the graph knows: what else looks like one is told. In Rust that
        // is `mod greet;`, and nothing else.
        let in_file = methods.iter().filter(|def| &def.file_path == path);
        let first = in_file.filter_map(|def| {
            let (start, end) = (def.start_line.max(1) as usize, def.end_line.max(1) as usize);
            let span = line_range_to_bytes(&source, start, end);
            let line = line_range_to_bytes(&source, start, start);
            definition_site(file, &source, line, span, name)
        });
        let definitions: Vec<_> = match path.ends_with(".rs") {
            true => rename_definition_sites(file, &source, all[0], name).unwrap_or_default(),
            false => first.collect(),
        };
        let sites = rename_identifier_sites(file, &source, &all, name).unwrap_or_default();
        let keys = if of_data {
            Vec::new()
        } else {
            key_sites(file, &source, &sites)
        };
        let locals = locals(path, &source);
        for site in sites {
            let label = |(at, called): &(_, String)| *at == site && locals.takers.contains(called);
            // `({ size }) => size`: a variable, and a field of who knows what.
            let is_field = of_data && locals.shorthand.contains(&site.0);
            if locals.sites.contains(&site) && !is_field || locals.labels.iter().any(label) {
                continue;
            }
            let here = (path.clone(), line_at(&source, site.0));
            let stays =
                !spans.contains(&site) && !definitions.contains(&site) && !keys.contains(&site);
            let is_other = match others_at.on(&here) {
                Some(at) => at.contains(&site.0),
                None => other.contains(&here),
            };
            if stays && !is_other && !read.contains(&here) {
                left.insert(here);
            }
        }
    }
    possible.retain(|line| !meant.contains(line));
    possible.extend(left);
    Ok(Ok((plan, possible)))
}

/// The places in `scopes` that mean the definition `selected`, the only one of
/// its name, and not a parameter or a variable of some function. `None` if no
/// function has such a variable, or if another file may mean the definition.
#[allow(clippy::type_complexity)]
pub(crate) fn without_locals(
    root: &Path,
    scopes: &BTreeMap<String, Vec<(usize, usize)>>,
    selected: &[Node],
    name: &str,
) -> Option<(
    BTreeMap<String, Vec<(usize, usize)>>,
    BTreeMap<String, Vec<usize>>,
)> {
    let first = selected.first()?;
    let family = language_family(&first.file_path);
    let of_data = selected
        .iter()
        .any(|def| matches!(def.label.as_str(), "Variable" | "Field"));
    let mut files = Vec::new();
    for entry in &greppy_discover::walk(root).ok()? {
        let path = entry.rel_path.as_str();
        if language_family(path) != family && !scopes.contains_key(path) {
            continue;
        }
        let source = std::fs::read(root.join(path)).ok()?;
        let has = |word: &[u8]| word == name.as_bytes();
        if !source.windows(name.len()).any(has) {
            continue;
        }
        let file = Path::new(path);
        let mut own = Vec::new();
        for def in selected.iter().filter(|def| def.file_path == path) {
            let (start, end) = (def.start_line.max(1) as usize, def.end_line.max(1) as usize);
            let span = line_range_to_bytes(&source, start, end);
            let line = line_range_to_bytes(&source, start, start);
            // Without it the definition would stay, and all others change.
            own.push(definition_site(file, &source, line, span, name)?);
        }
        let locals = local_sites(file, &source, name, &own);
        let sites = rename_identifier_sites(file, &source, &[(0, usize::MAX)], name)?;
        files.push((path.to_string(), sites, locals));
    }
    if files.iter().all(|(_, _, locals)| locals.sites.is_empty()) {
        return None;
    }
    let takers: HashSet<&str> = files
        .iter()
        .flat_map(|(_, _, locals)| locals.takers.iter().map(String::as_str))
        .collect();
    let (mut places, mut keys) = (BTreeMap::new(), BTreeMap::new());
    for (path, sites, locals) in &files {
        let is_label = |site: &(usize, usize)| {
            let label = |(at, called): &((usize, usize), String)| {
                at == site && (!of_data || takers.contains(called.as_str()))
            };
            locals.labels.iter().any(label)
        };
        let is_key = |site: &(usize, usize)| of_data && locals.shorthand.contains(&site.0);
        let meant: Vec<_> = sites
            .iter()
            .filter(|site| is_key(site) || !locals.sites.contains(site) && !is_label(site))
            .copied()
            .collect();
        if meant.is_empty() {
            continue;
        }
        let spans = scopes.get(path)?;
        let covered = |site: &(usize, usize)| {
            let within = |(start, end): &(usize, usize)| *start <= site.0 && site.1 <= *end;
            spans.iter().any(within)
        };
        if !meant.iter().all(covered) {
            return None;
        }
        let shorthand: Vec<usize> = locals
            .shorthand
            .iter()
            .copied()
            .filter(|_| of_data)
            .collect();
        if !shorthand.is_empty() {
            keys.insert(path.clone(), shorthand);
        }
        places.insert(path.clone(), meant);
    }
    Some((places, keys))
}

pub(crate) fn lines_of(properties: &serde_json::Value) -> impl Iterator<Item = usize> + '_ {
    let several = properties.get("lines").and_then(|lines| lines.as_array());
    let one = properties.get("line").filter(|_| several.is_none());
    several
        .into_iter()
        .flatten()
        .chain(one)
        .filter_map(|line| line.as_u64())
        .map(|line| line as usize)
}

/// `Shape` of `a.ts::Shape::area`.
fn owner_of(node: &Node) -> Option<&str> {
    let mut segments = node.qualified_name.rsplit("::");
    segments.next()?;
    Some(simple(segments.next()?))
}

/// The type of `node` as [`owner_of`] has it, but in full where the project has
/// several of that name: `Author.Meta`.
fn full_owner_of(node: &Node) -> Option<&str> {
    node.qualified_name.rsplit("::").nth(1)
}

fn simple(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

/// The methods that must keep one name: those of the selected type, of the
/// bases that declare it, and of everything that extends one of them. `Err`
/// names a type in between that the project declares more than once.
fn family(
    store: &Store,
    project: &str,
    selected: &[Node],
    owner: &str,
    methods: &[Node],
) -> Result<std::result::Result<HashSet<i64>, String>> {
    let mut declared: HashMap<String, usize> = HashMap::new();
    let mut bases: HashMap<String, Vec<String>> = HashMap::new();
    let mut subtypes: HashMap<String, Vec<String>> = HashMap::new();
    let files = selected
        .iter()
        .map(|def| def.file_path.as_str())
        .collect::<HashSet<_>>();
    let family = |path: &str| language_family(path);
    let language = family(&selected[0].file_path);
    let mut types = Vec::new();
    for label in TYPES {
        let of_label = store.list_nodes_by_label(project, label, LIMIT)?;
        types.extend(of_label.into_iter().filter_map(|ty| {
            let rest = ty.qualified_name.strip_prefix(&*ty.file_path)?;
            let label = rest.strip_prefix("::")?.strip_prefix(&*ty.label);
            let name = label.and_then(|name| name.strip_prefix("::"));
            let path = name.unwrap_or(&rest[2..]).replace("::", ".");
            (family(&ty.file_path) == language).then_some((path, ty))
        }));
    }
    for (name, _) in &types {
        *declared.entry(name.clone()).or_default() += 1;
    }
    let owner_of = |node: &Node| {
        let owner = full_owner_of(node)?;
        let known = declared.contains_key(owner);
        Some(if known { owner } else { simple(owner) }.to_string())
    };
    let owner = &*owner_of(&selected[0]).unwrap_or_else(|| owner.to_string());
    for (name, ty) in &types {
        // Of several types with the selected name only the one that is
        // meant counts.
        if name == owner && !files.contains(ty.file_path.as_str()) {
            continue;
        }
        let own = ty.properties.get("bases").and_then(|b| b.as_array());
        for base in own.into_iter().flatten().filter_map(|base| base.as_str()) {
            // `[]{Box}` says what it holds, and is no type.
            if base.contains('{') {
                continue;
            }
            let known = declared.contains_key(base);
            let base = if known { base } else { simple(base) }.to_string();
            bases.entry(name.clone()).or_default().push(base.clone());
            subtypes.entry(base).or_default().push(name.clone());
        }
    }
    let declares = |ty: &str| {
        methods
            .iter()
            .any(|method| owner_of(method).as_deref() == Some(ty))
    };
    let reach = |from: Vec<String>, next: &HashMap<String, Vec<String>>| {
        let mut seen = from.iter().cloned().collect::<HashSet<_>>();
        let mut stack = from;
        while let Some(ty) = stack.pop() {
            for other in next.get(&ty).into_iter().flatten() {
                if seen.insert(other.clone()) {
                    stack.push(other.clone());
                }
            }
        }
        seen
    };
    // A type can fulfil several that know nothing of each other.
    let mut types = HashSet::from([owner.to_string()]);
    loop {
        let mut roots = reach(types.iter().cloned().collect(), &bases);
        roots.retain(|ty| types.contains(ty) || declares(ty));
        let all = reach(roots.into_iter().collect(), &subtypes);
        if all.len() == types.len() {
            break;
        }
        types = all;
    }
    let mut ids = selected.iter().map(|def| def.id).collect::<HashSet<_>>();
    let unique_owner = declared.get(owner).copied().unwrap_or(0) < 2;
    for method in methods {
        let Some(ty) = owner_of(method).filter(|ty| types.contains(ty)) else {
            continue;
        };
        if family(&method.file_path) != language {
            continue;
        }
        if ty == owner {
            if unique_owner || files.contains(method.file_path.as_str()) {
                ids.insert(method.id);
            }
        } else if declared.get(&ty).copied().unwrap_or(0) > 1 {
            return Ok(Err(ty));
        } else {
            ids.insert(method.id);
        }
    }
    Ok(Ok(ids))
}

/// JavaScript and TypeScript call each other; other languages do not.
pub(crate) fn language_family(path: &str) -> String {
    match greppy_parser::language_for_path(Path::new(path)) {
        language if language.is_js_family() => "javascript".into(),
        // A header is of all of them.
        language if matches!(language.name(), "c" | "cpp" | "objc" | "cuda") => "c".into(),
        language => language.name().to_string(),
    }
}
