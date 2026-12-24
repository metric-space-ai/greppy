//! `y.size`, where nothing says what `y` is, and more than one type has a
//! `size`. The index does not record that, so that a common name does not fill
//! it. Whoever asks for the uses of a field is told of them.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use greppy_store::{Node, Store};

use crate::member_rename::{language_family, resolved_lines, Line};
use crate::Result;

/// So many lines are listed. Of more there is only the number.
const LISTED: usize = 5;
/// In so many files what the source does tell of a read is looked up.
const FILES: usize = 200;

/// The lines with a use of a member that has the name of one of `targets`, if
/// they are fields, of which the graph does not know whose it is.
pub(crate) fn of(
    store: &Store,
    root: &Path,
    targets: &[i64],
    matches: impl Fn(&str) -> bool,
) -> Result<Vec<(String, usize)>> {
    let mut nodes = Vec::new();
    for id in targets {
        nodes.extend(store.get_node(*id)?);
    }
    let Some(field) = nodes.first().filter(|node| node.label == "Field") else {
        return Ok(Vec::new());
    };
    // Rust reads have candidates of their own.
    if field.file_path.ends_with(".rs") {
        return Ok(Vec::new());
    }
    let family = language_family(&field.file_path);
    let same: Vec<Node> = store
        .list_nodes_by_name(&field.project, &field.name, 4096)?
        .into_iter()
        .filter(|node| language_family(&node.file_path) == family)
        .collect();
    let mut known: HashSet<Line> = resolved_lines(store, &same, true)?;
    known.extend(
        same.iter()
            .map(|node| (node.file_path.clone(), node.start_line.max(1) as usize)),
    );
    let mut open = BTreeSet::new();
    let mut files = 0;
    for state in store.list_file_states(&field.project)? {
        let path = state.rel_path.as_str();
        if language_family(path) != family || !matches(path) {
            continue;
        }
        let Ok(source) = std::fs::read(root.join(path)) else {
            continue;
        };
        let mut lines = reads(&source, field.name.as_bytes());
        lines.retain(|line| !known.contains(&(path.to_string(), *line)));
        if lines.is_empty() {
            continue;
        }
        files += 1;
        if files <= FILES {
            // `os.path.size`: of another type, as the source says.
            for edge in store.list_raw_edges_for_file(&field.project, path)? {
                let text = |key: &str| edge.properties.get(key).and_then(|v| v.as_str());
                let member = edge.properties.get("member");
                let is_told = member.and_then(|member| member.get("of")).is_some();
                if is_told && text("ref_name") == Some(&*field.name) {
                    for line in crate::member_rename::lines_of(&edge.properties) {
                        lines.remove(&line);
                    }
                }
            }
        }
        open.extend(lines.into_iter().map(|line| (path.to_string(), line)));
    }
    Ok(open.into_iter().collect())
}

/// The lines that read or set `.name`. A call is one of a method.
fn reads(source: &[u8], name: &[u8]) -> BTreeSet<usize> {
    let is_word = |byte: Option<&u8>| {
        byte.is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$'))
    };
    let mut found = BTreeSet::new();
    for (at, line) in source.split(|byte| *byte == b'\n').enumerate() {
        let text = line.trim_ascii_start();
        let is_comment = [&b"//"[..], b"#", b"*", b"/*"]
            .iter()
            .any(|start| text.starts_with(start) && !text.starts_with(b"#{"));
        if name.is_empty() || line.len() > 2000 || is_comment {
            continue;
        }
        let mut words = line.windows(name.len()).enumerate();
        let is_read = words.any(|(from, word)| {
            let (before, after) = (&line[..from], &line[from + name.len()..]);
            let owner = before
                .strip_suffix(b"?.")
                .or_else(|| before.strip_suffix(b"."))
                .or_else(|| before.strip_suffix(b"->"));
            word == name
                && !is_word(after.first())
                && !after.trim_ascii_start().starts_with(b"(")
                && owner.is_some_and(|owner| {
                    is_word(owner.last()) || matches!(owner.last(), Some(b')' | b']' | b'!'))
                })
        });
        if is_read {
            found.insert(at + 1);
        }
    }
    found
}

pub(crate) fn print(open: &[(String, usize)], name: &str) {
    if open.len() > LISTED {
        println!(
            "+ {} lines read `.{name}` of a value whose type is not proven — greppy search-pattern --fixed '.{name}'",
            open.len()
        );
        return;
    }
    for (file, line) in open {
        println!("possible use: {file}:{line} — receiver type not proven");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_read_is_of_a_member_and_no_call() {
        let source = b"a.size\nsize\na.size()\na.sizes\nb->size = 1;\n// a.size\nc()?.size;\nx = 'the.size'\n1.size\n...size\n";
        let lines: Vec<_> = super::reads(source, b"size").into_iter().collect();
        assert_eq!(lines, [1, 5, 7, 8, 9]);
    }
}
