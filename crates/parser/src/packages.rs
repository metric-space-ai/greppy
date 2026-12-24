//! Names that are only a part of the path of a package or module: `text` in
//! `app.text.Box`. They use no definition that happens to be called the same.

use std::collections::HashSet;

use tree_sitter::Node;

use crate::extract::{ExtractedEdge, ExtractionResult};
use crate::up::{each, Up};

/// Remove the uses that are such a part.
pub(crate) fn leave_out(
    language: &str,
    source: &[u8],
    root: Node<'_>,
    result: &mut ExtractionResult,
) {
    if !matches!(
        language,
        "cpp" | "csharp" | "dart" | "go" | "java" | "python" | "scala" | "swift"
    ) {
        return;
    }
    let text = |node: Node<'_>| node.utf8_text(source).unwrap_or("");
    // Only what an edge names is asked about.
    let wanted: HashSet<(u32, &str)> = result
        .edges
        .iter()
        .filter_map(|edge| Some((edge.line, edge.properties.get(name_key(edge)?)?.as_str()?)))
        .collect();
    if wanted.is_empty() {
        return;
    }
    let mut names = Vec::new();
    let mut bound = HashSet::new();
    each(root, &mut |node| {
        if node.named_child_count() == 0 {
            let place = (node.start_position().row as u32 + 1, text(node));
            if wanted.contains(&place) {
                names.push((place, node));
            }
            return;
        }
        match (language, node.kind()) {
            // `import Foundation`, `import 'dart:io' as io;`
            ("swift", "import_declaration") => {
                let name = node.named_child(node.named_child_count() - 1);
                bound.extend(name.map(text));
            }
            ("dart", "import_specification") => {
                let mut cursor = node.walk();
                let parts: Vec<_> = node.children(&mut cursor).collect();
                let alias = parts.windows(2).find(|pair| pair[0].kind() == "as");
                bound.extend(alias.map(|pair| text(pair[1])));
            }
            ("python", "import_statement") => {
                let mut cursor = node.walk();
                let plain = node.named_children(&mut cursor);
                bound.extend(plain.filter(|name| name.kind() == "dotted_name").map(text));
            }
            _ => {}
        }
    });
    let mut parts: HashSet<(u32, &str)> = HashSet::new();
    let mut others: HashSet<(u32, &str)> = HashSet::new();
    for (place, name) in names {
        if is_part(language, source, name, &bound) {
            parts.insert(place);
        } else {
            others.insert(place);
        }
    }
    // Which of two uses in one line is which, an edge does not tell.
    parts.retain(|place| !others.contains(place));
    if parts.is_empty() {
        return;
    }
    let parts: HashSet<(u32, String)> = parts
        .into_iter()
        .map(|(line, name)| (line, name.to_string()))
        .collect();
    result.edges.retain(|edge| {
        let Some(key) = name_key(edge) else {
            return true;
        };
        let name = edge.properties.get(key).and_then(|name| name.as_str());
        name.is_none_or(|name| !parts.contains(&(edge.line, name.to_string())))
    });
}

/// Under which key a use has the name of what it uses.
fn name_key(edge: &ExtractedEdge) -> Option<&'static str> {
    match &*edge.edge_type {
        "USAGE" | "USES" => Some("ref_name"),
        "TYPE_REF" => Some("type_name"),
        _ => None,
    }
}

fn is_part(language: &str, source: &[u8], name: Node<'_>, bound: &HashSet<&str>) -> bool {
    let text = name.utf8_text(source).unwrap_or("");
    let is_low = text.starts_with(char::is_lowercase);
    let Some(parent) = name.up() else {
        return false;
    };
    // `text` stands before `Box` in `app.text.Box`, whose inner path it ends.
    let is_before = || {
        name.next_named_sibling().is_some()
            || parent.next_named_sibling().is_some()
                && parent.up().is_some_and(|outer| {
                    outer.kind() == parent.kind() || outer.kind() == "stable_type_identifier"
                })
    };
    let within = |kinds: &[&str]| {
        let mut around = Some(parent);
        for _ in 0..8 {
            let Some(node) = around else { return false };
            if kinds.contains(&node.kind()) {
                return true;
            }
            around = node.up();
        }
        false
    };
    match language {
        "go" => parent.kind() == "package_clause",
        // A type within a type has a capital before the dot.
        "java" => is_low && parent.kind() == "scoped_type_identifier" && is_before(),
        "scala" => {
            parent.kind() == "package_identifier"
                || is_low
                    && is_before()
                    && matches!(
                        parent.kind(),
                        "stable_type_identifier" | "stable_identifier"
                    )
                    && within(&["stable_type_identifier"])
        }
        // `using namespace app::detail;`
        "cpp" => {
            let mut around = parent;
            while matches!(
                around.kind(),
                "qualified_identifier" | "nested_namespace_specifier"
            ) {
                let Some(outer) = around.up() else { break };
                around = outer;
            }
            let mut cursor = around.walk();
            around.kind() == "using_declaration"
                && around
                    .children(&mut cursor)
                    .any(|part| part.kind() == "namespace")
        }
        // `string.Empty`
        "csharp" => {
            parent.kind() == "member_access_expression"
                && parent
                    .child_by_field_name("expression")
                    .is_some_and(|owner| owner.kind() == "predefined_type")
        }
        // The prefix of `Foundation.exit(1)`
        "swift" => bound.contains(text) && parent.kind() == "navigation_expression" && is_before(),
        "dart" => bound.contains(text) && !matches!(parent.kind(), "import_specification"),
        // `path` in `os.path.sep`, where `os` or `os.path` is imported.
        "python" => {
            parent.kind() == "attribute"
                && parent.child_by_field_name("attribute") == Some(name)
                && parent.up().is_some_and(|outer| {
                    outer.kind() == "attribute"
                        && outer.child_by_field_name("object") == Some(parent)
                })
                && bound.contains(parent.utf8_text(source).unwrap_or(""))
        }
        _ => false,
    }
}
