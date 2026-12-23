//! What a renaming touches. For a method in the languages with classes: its
//! declarations in the type, its bases and its subclasses, and the calls that
//! the graph resolved to one of those. For a function or a type: its definition
//! and the uses that the graph resolved to it. A definition of the same name
//! elsewhere stays, and what the source leaves open is reported, not guessed.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use greppy_core::Result;
use greppy_edit::verbs::{rename_definition_sites, rename_identifier_sites};
use greppy_store::{Node, Store};

use crate::{line_range_to_bytes, EditRefusal, EditResult};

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
    /// Places that may mean the method and keep the old name.
    pub notes: Vec<String>,
}

type Line = (String, usize);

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
    let Some(owner) = selected.first().and_then(owner_of) else {
        return Ok(None);
    };
    if !selected.iter().all(|def| {
        def.label == "Method" && supported(&def.file_path) && owner_of(def) == Some(owner)
    }) {
        return Ok(None);
    }
    let project = &selected[0].project;
    let methods = store
        .list_nodes_by_name(project, name, LIMIT)?
        .into_iter()
        .filter(|node| matches!(node.label.as_str(), "Method" | "Function"))
        .collect::<Vec<_>>();
    let family = match family(store, project, selected, owner, &methods)? {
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

    let plan = places(store, root, &methods, &family, name, symbol)?;
    Ok(Some(plan.map(|(mut plan, possible)| {
        plan.note(name, "receiver type not proven", &possible);
        plan
    })))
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
            Language::Rust | Language::C | Language::Cpp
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
                "Function" | "Method" | "Variable" | "Field" | "Target" | "Table" | "View"
            ) || TYPES.contains(&node.label.as_str())
        })
        .filter(|node| language_family(&node.file_path) == language)
        .collect::<Vec<_>>();
    // One definition can have several nodes: a class and its constructor.
    let scope = |node: &Node| node.qualified_name.rsplit("::").nth(1).map(str::to_owned);
    let place = scope(first);
    let same = definitions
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
    if !alone && definitions.iter().all(|node| same.contains(&node.id)) {
        return Ok(None);
    }
    let (mut plan, mut possible) = match places(store, root, &definitions, &same, name, symbol)? {
        Ok(found) => found,
        Err(refusal) => return Ok(Some(Err(refusal))),
    };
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
    let resolved = resolved_lines(store, &definitions)?;
    possible.extend(open.into_iter().filter(|line| !resolved.contains(line)));
    plan.note(name, "not proven to be this one", &possible);
    Ok(Some(Ok(plan)))
}

/// The lines of all uses that the graph resolved to one of `definitions`.
fn resolved_lines(store: &Store, definitions: &[Node]) -> Result<HashSet<Line>> {
    let mut lines = HashSet::new();
    for definition in definitions {
        for edge in store.incoming_edges(definition.id, None, LIMIT)? {
            if edge.edge_type == "POSSIBLE_CALLS" {
                continue;
            }
            if let Some(source) = store.get_node(edge.source_id)? {
                lines.extend(lines_of(&edge.properties).map(|l| (source.file_path.clone(), l)));
            }
        }
    }
    Ok(lines)
}

fn line_at(source: &[u8], byte: usize) -> usize {
    1 + source[..byte].iter().filter(|byte| **byte == b'\n').count()
}

impl MemberRename {
    fn note(&mut self, name: &str, why: &str, places: &BTreeSet<Line>) {
        if places.is_empty() {
            return;
        }
        let listed = places
            .iter()
            .take(MAX_LISTED)
            .map(|(path, line)| format!("{path}:{line}"))
            .collect::<Vec<_>>()
            .join(" ");
        let more = match places.len().saturating_sub(MAX_LISTED) {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        self.notes
            .push(format!("still `{name}`, {why}: {listed}{more}"));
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
                    other.extend(lines_of(&edge.properties).map(|l| (source.file_path.clone(), l)));
                    continue;
                }
                _ => continue,
            };
            let Some(source) = store.get_node(edge.source_id)? else {
                continue;
            };
            target.extend(lines_of(&edge.properties).map(|l| (source.file_path.clone(), l)));
        }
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
        let site = rename_definition_sites(file, &source, span, name)
            .and_then(|sites| sites.first().copied())
            .or_else(|| {
                let line = line_range_to_bytes(&source, start, start);
                rename_identifier_sites(file, &source, &[line], name)?
                    .first()
                    .copied()
            });
        let Some(site) = site else {
            return Ok(Err(unreadable(path)));
        };
        plan.scopes.entry(path.clone()).or_default().push(site);
    }
    for (path, line) in &meant {
        let Some(source) = content(path) else {
            return Ok(Err(unreadable(path)));
        };
        let file = Path::new(path);
        let range = line_range_to_bytes(&source, *line, *line);
        let (Some(mut sites), Some(definitions)) = (
            rename_identifier_sites(file, &source, &[range], name),
            rename_definition_sites(file, &source, range, name),
        ) else {
            return Ok(Err(unreadable(path)));
        };
        sites.retain(|site| !definitions.contains(site));
        let here = (path.clone(), *line);
        if sites.len() > 1 && (other.contains(&here) || possible.contains(&here)) {
            return Ok(Err(EditRefusal::new(
                "ambiguous_reference",
                format!(
                    "{path}:{line} calls `{name}` of several types, `{symbol}` among them; put the calls on lines of their own — nothing written"
                ),
                12,
            )));
        }
        plan.scopes.entry(path.clone()).or_default().extend(sites);
    }

    // What else has the old name in the files that change.
    for (path, spans) in &plan.scopes {
        let Some(source) = content(path) else {
            continue;
        };
        let file = Path::new(path);
        let all = [(0, usize::MAX)];
        let definitions = rename_definition_sites(file, &source, all[0], name).unwrap_or_default();
        for site in rename_identifier_sites(file, &source, &all, name).unwrap_or_default() {
            let here = (path.clone(), line_at(&source, site.0));
            if !spans.contains(&site) && !definitions.contains(&site) && !other.contains(&here) {
                possible.insert(here);
            }
        }
    }
    possible.retain(|line| !meant.contains(line));
    Ok(Ok((plan, possible)))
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
    for label in TYPES {
        for ty in store.list_nodes_by_label(project, label, LIMIT)? {
            if family(&ty.file_path) != language {
                continue;
            }
            *declared.entry(ty.name.clone()).or_default() += 1;
            // Of several types with the selected name only the one that is
            // meant counts.
            if ty.name == owner && !files.contains(ty.file_path.as_str()) {
                continue;
            }
            let own = ty.properties.get("bases").and_then(|b| b.as_array());
            for base in own.into_iter().flatten().filter_map(|base| base.as_str()) {
                let base = simple(base).to_string();
                bases.entry(ty.name.clone()).or_default().push(base.clone());
                subtypes.entry(base).or_default().push(ty.name.clone());
            }
        }
    }
    let declares = |ty: &str| methods.iter().any(|method| owner_of(method) == Some(ty));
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
    let mut roots = reach(vec![owner.to_string()], &bases);
    roots.retain(|ty| ty == owner || declares(ty));
    let types = reach(roots.into_iter().collect(), &subtypes);
    let mut ids = selected.iter().map(|def| def.id).collect::<HashSet<_>>();
    let unique_owner = declared.get(owner).copied().unwrap_or(0) < 2;
    for method in methods {
        let Some(ty) = owner_of(method).filter(|ty| types.contains(*ty)) else {
            continue;
        };
        if family(&method.file_path) != language {
            continue;
        }
        if ty == owner {
            if unique_owner || files.contains(method.file_path.as_str()) {
                ids.insert(method.id);
            }
        } else if declared.get(ty).copied().unwrap_or(0) > 1 {
            return Ok(Err(ty.to_string()));
        } else {
            ids.insert(method.id);
        }
    }
    Ok(Ok(ids))
}

/// JavaScript and TypeScript call each other; other languages do not.
fn language_family(path: &str) -> String {
    match greppy_parser::language_for_path(Path::new(path)) {
        language if language.is_js_family() => "javascript".into(),
        language => language.name().to_string(),
    }
}
