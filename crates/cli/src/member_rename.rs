//! What renaming a method touches in the languages with classes: its
//! declarations in the type, its bases and its subclasses, and the calls that
//! the graph resolved to one of those. A method of the same name of another
//! type stays, and what the source leaves open is reported instead of guessed.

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

    // Lines that name one of the methods, and lines that name another one.
    let mut meant: BTreeSet<Line> = BTreeSet::new();
    let mut possible: BTreeSet<Line> = BTreeSet::new();
    let mut other: HashSet<Line> = HashSet::new();
    for method in &methods {
        let in_family = family.contains(&method.id);
        for edge in store.incoming_edges(method.id, None, LIMIT)? {
            let target = match edge.edge_type.as_str() {
                "CALLS" | "USAGE" | "USES" if in_family => &mut meant,
                "POSSIBLE_CALLS" if in_family => &mut possible,
                "CALLS" | "USAGE" | "USES" => {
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
    for method in &methods {
        let (path, start) = (&method.file_path, method.start_line.max(1) as usize);
        if !family.contains(&method.id) {
            continue;
        }
        let Some(source) = content(path) else {
            return Ok(Some(Err(unreadable(path))));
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
            return Ok(Some(Err(unreadable(path))));
        };
        plan.scopes.entry(path.clone()).or_default().push(site);
    }
    for (path, line) in &meant {
        let Some(source) = content(path) else {
            return Ok(Some(Err(unreadable(path))));
        };
        let file = Path::new(path);
        let range = line_range_to_bytes(&source, *line, *line);
        let (Some(mut sites), Some(definitions)) = (
            rename_identifier_sites(file, &source, &[range], name),
            rename_definition_sites(file, &source, range, name),
        ) else {
            return Ok(Some(Err(unreadable(path))));
        };
        sites.retain(|site| !definitions.contains(site));
        let here = (path.clone(), *line);
        if sites.len() > 1 && (other.contains(&here) || possible.contains(&here)) {
            return Ok(Some(Err(EditRefusal::new(
                "ambiguous_reference",
                format!(
                    "{path}:{line} calls `{name}` of several types, `{symbol}` among them; put the calls on lines of their own — nothing written"
                ),
                12,
            ))));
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
            let line = 1 + source[..site.0]
                .iter()
                .filter(|byte| **byte == b'\n')
                .count();
            let here = (path.clone(), line);
            if !spans.contains(&site) && !definitions.contains(&site) && !other.contains(&here) {
                possible.insert(here);
            }
        }
    }
    possible.retain(|line| !meant.contains(line));
    if !possible.is_empty() {
        let listed = possible
            .iter()
            .take(MAX_LISTED)
            .map(|(path, line)| format!("{path}:{line}"))
            .collect::<Vec<_>>()
            .join(" ");
        let more = match possible.len().saturating_sub(MAX_LISTED) {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        plan.notes.push(format!(
            "still `{name}`, receiver type not proven: {listed}{more}"
        ));
    }
    Ok(Some(Ok(plan)))
}

fn lines_of(properties: &serde_json::Value) -> impl Iterator<Item = usize> + '_ {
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
        greppy_parser::Language::TypeScript { .. } => "javascript".into(),
        language => language.name().to_string(),
    }
}
