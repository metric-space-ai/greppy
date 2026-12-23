//! Names of definitions that share their name: `over`, `over#2`, `Book.Meta`.

use greppy_core::Result;
use greppy_search::graph::SearchGraphRow;
use greppy_store::{Node, Store};

/// The name that `node` shares with its overloads: the one of the first.
pub(crate) fn family(node: &Node) -> &str {
    let first = node.properties.get(greppy_parser::scopes::OVERLOAD_OF);
    let first = first.and_then(|first| first.as_str());
    first.unwrap_or(&node.qualified_name)
}

/// Whether `nodes` are the overloads of one name.
pub(crate) fn are_overloads(nodes: &[Node]) -> bool {
    nodes.len() > 1 && nodes.iter().all(|node| family(node) == family(&nodes[0]))
}

/// `ids` with all overloads of each: a call is known by its name alone, and so
/// is entered with the first of them.
pub(crate) fn with_overloads(store: &Store, ids: Vec<i64>) -> Result<Vec<i64>> {
    let mut all = ids.clone();
    let mut seen = std::collections::HashSet::new();
    for id in ids {
        let Some(node) = store.get_node(id)? else {
            continue;
        };
        if !matches!(&*node.label, "Function" | "Method") {
            continue;
        }
        let first = family(&node);
        if !seen.insert(first.to_string()) {
            continue;
        }
        if first != node.qualified_name {
            let first = store.get_node_by_qname(&node.project, first)?;
            all.extend(first.map(|node| node.id));
        }
        for number in 2.. {
            let name = format!("{first}#{number}");
            let Some(other) = store.get_node_by_qname(&node.project, &name)? else {
                break;
            };
            if family(&other) == first {
                all.push(other.id);
            }
        }
    }
    all.sort_unstable();
    all.dedup();
    Ok(all)
}

/// `over#2` as `over` and `#2`.
pub(crate) fn split_number(symbol: &str) -> Option<(&str, &str)> {
    let at = symbol.rfind('#')?;
    let number = &symbol[at + 1..];
    let counts = !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit());
    (counts && at > 0).then(|| symbol.split_at(at))
}

/// Of the rows named `member` those that stand in `owner`, a path such as
/// `Author.Meta` or `com.google.JsonReader`. The more of it fits, the better:
/// only the best remain.
pub(crate) fn standing_in<'a>(
    store: &Store,
    rows: &[&'a SearchGraphRow],
    owner: &str,
) -> Result<Vec<&'a SearchGraphRow>> {
    let wanted = path_of(owner);
    let best = |fits: Vec<usize>| {
        let most = fits.iter().copied().max().unwrap_or(0);
        rows.iter()
            .zip(fits)
            .filter(|(_, fit)| most > 0 && *fit == most)
            .map(|(row, _)| *row)
            .collect::<Vec<_>>()
    };
    let owners = |row: &'a SearchGraphRow| owners(&row.qualified_name, &row.file_path, &row.label);
    let named = best(rows.iter().map(|row| fits(&owners(row), &wanted)).collect());
    if !named.is_empty() {
        return Ok(named);
    }
    // `Outer.Inner`, where the file has one `Inner` that is named without.
    let Some(last) = wanted.last() else {
        return Ok(Vec::new());
    };
    let mut inside = Vec::new();
    for row in rows {
        let around = store.list_nodes_by_name(&row.project, last, 1_000)?;
        let stands = around.iter().any(|node| {
            node.id != row.id
                && node.file_path == row.file_path
                && !matches!(&*node.label, "Module" | "File" | "Variable" | "Field")
                && (node.start_line..=node.end_line).contains(&row.start_line)
                && node.end_line >= row.end_line
                && (node.start_line, node.end_line) != (row.start_line, row.end_line)
        });
        inside.push(usize::from(stands));
    }
    Ok(best(inside))
}

/// What a definition stands in by its qualified name: `Author`, `Meta` for
/// `models.py::Author.Meta::label`, and nothing for `models.py::Class::Author`.
pub(crate) fn owners<'a>(name: &'a str, file: &str, label: &str) -> Vec<&'a str> {
    let rest = name.strip_prefix(file);
    let rest = rest.and_then(|rest| rest.strip_prefix("::"));
    let before = rest.unwrap_or(name).rsplit_once("::");
    let owners = before.map_or("", |(owners, _)| owners);
    if owners == label {
        return Vec::new();
    }
    path_of(owners)
}

fn path_of(owner: &str) -> Vec<&str> {
    owner
        .split("::")
        .flat_map(|part| part.split('.'))
        .map(|part| split_number(part).map_or(part, |(name, _)| name))
        .filter(|part| !part.is_empty())
        .collect()
}

fn fits(has: &[&str], wanted: &[&str]) -> usize {
    has.iter()
        .rev()
        .zip(wanted.iter().rev())
        .take_while(|(has, wanted)| has.eq_ignore_ascii_case(wanted))
        .count()
}
