//! Other names of a type: `using Fast = Table<int>`, `type Fast = Table`. The
//! definition of such a name says in `bases` which type it is, so that a call
//! on a `Fast` leads to the methods of `Table`.

use serde_json::json;
use tree_sitter::Node;

use crate::extract::{node_text, rust_receiver_type_owner};
use crate::up::Up;
use crate::{ExtractedNode, ExtractionResult};

/// The new name and the type that it stands for.
pub(crate) fn of<'t>(language: &str, node: Node<'t>) -> Option<(Node<'t>, Node<'t>)> {
    let field = |name: &str| node.child_by_field_name(name);
    let children = || {
        let mut cursor = node.walk();
        node.named_children(&mut cursor).collect::<Vec<_>>()
    };
    match (language, node.kind()) {
        (_, "alias_declaration") => {
            let ty = field("type")?;
            Some((field("name")?, ty.child_by_field_name("type")?))
        }
        // `typedef Table Fast;`, `typedef struct table { .. } Table;`
        ("c" | "cpp" | "cuda", "type_definition") => {
            let mut name = field("declarator")?;
            while name.kind() == "pointer_declarator" {
                name = name.child_by_field_name("declarator")?;
            }
            let ty = field("type").filter(|_| name.kind() == "type_identifier")?;
            let is_record =
                ty.kind().ends_with("_specifier") && ty.kind() != "sized_type_specifier";
            match is_record {
                true => Some((name, ty.child_by_field_name("name")?)),
                false => Some((name, ty)),
            }
        }
        ("scala", "type_definition") | ("go", "type_alias") | ("rust", "type_item") => {
            Some((field("name")?, field("type")?))
        }
        (_, "type_alias_declaration") => Some((field("name")?, field("value")?)),
        ("kotlin" | "dart", "type_alias") | ("swift", "typealias_declaration") => {
            let children = children();
            let is_name = |child: &Node<'_>| {
                matches!(
                    child.kind(),
                    "type_identifier" | "identifier" | "simple_identifier"
                )
            };
            let name = children.iter().position(is_name)?;
            let ty = *children.last().filter(|_| name + 1 < children.len())?;
            Some((children[name], ty))
        }
        ("python", "type_alias_statement") => Some((
            field("left")?.named_child(0)?,
            field("right")?.named_child(0)?,
        )),
        // `Rows = list[Box]`, `Rows: TypeAlias = "list[Box]"`
        ("python", "assignment") => {
            let (name, ty) = (field("left")?, field("right")?);
            let is_name = |node: &Node<'_>| node.kind() == "identifier";
            let is_outside = node.up()?.up()?.kind() == "module";
            let holds = ty.child_by_field_name("value").filter(|_| is_outside)?;
            (is_name(&name)
                && ty.kind() == "subscript"
                && (is_name(&holds) || holds.kind() == "attribute"))
                .then_some((name, ty))
        }
        _ => None,
    }
}

/// Say of every such name in the file what it stands for, and define those
/// that are no definitions yet.
pub(crate) fn define(
    language: &str,
    source: &[u8],
    root: Node<'_>,
    file_path: &str,
    result: &mut ExtractionResult,
) {
    let words: &[&str] = match language {
        "c" => &["typedef "],
        "cpp" | "cuda" => &["using ", "typedef "],
        "swift" | "kotlin" => &["typealias "],
        "dart" => &["typedef "],
        "scala" | "go" | "rust" | "python" | "typescript" => &["type "],
        _ => return,
    };
    // Only where such a word is: a walk over all nodes takes as long as the
    // rest of the reading of a file.
    let text = std::str::from_utf8(source).unwrap_or("");
    let mut found = Vec::new();
    for (at, word) in words.iter().flat_map(|word| text.match_indices(word)) {
        let line = &text[text[..at].rfind('\n').map_or(0, |end| end + 1)..at];
        let is_here = match language {
            "python" => line.trim().is_empty(),
            _ => !line.contains("//") && !line.trim_start().starts_with('*'),
        };
        if !is_here {
            continue;
        }
        let mut near = root.descendant_for_byte_range(at, at + word.len() - 1);
        for _ in 0..3 {
            let Some(node) = near else { break };
            if node.kind() == "type_declaration" {
                // `type (` of Go holds several.
                found.extend(node.named_children(&mut node.walk()));
            }
            found.push(node);
            near = node.up().filter(|up| up.start_byte() + 64 > at);
        }
    }
    found.sort_by_key(|node| (node.start_byte(), node.id()));
    found.dedup_by_key(|node| node.id());
    for node in found {
        let Some((name, ty)) = of(language, node) else {
            continue;
        };
        let name = node_text(source, name);
        let mut bases: Vec<String> = match language {
            // `type Shared = Arc<Table>` has the methods of a `Table`.
            "rust" => rust_receiver_type_owner(source, ty, ty)
                .into_iter()
                .collect(),
            "typescript" => joined(source, ty),
            _ => base(node_text(source, ty))
                .map(str::to_string)
                .into_iter()
                .collect(),
        };
        bases.retain(|base| base != name);
        let line = node.start_position().row as u32 + 1;
        let held = result.held.iter();
        let held = held.filter(|(of, at, _)| of == name && *at == line);
        bases.extend(held.map(|(_, _, ty)| ty.clone()));
        let known = result
            .nodes
            .iter_mut()
            .find(|known| known.name == name && known.start_line == line);
        match known {
            Some(known) if known.properties.is_object() && !bases.is_empty() => {
                known.properties["bases"] = json!(bases);
            }
            None if matches!(language, "go" | "swift" | "dart" | "python") => {
                result.nodes.push(ExtractedNode {
                    label: "Type".into(),
                    name: name.to_string(),
                    qualified_name: format!("{file_path}::Type::{name}"),
                    file_path: file_path.to_string(),
                    start_line: line,
                    end_line: crate::last_line(node),
                    properties: match bases.is_empty() {
                        false => json!({ "bases": bases }),
                        true => json!({}),
                    },
                });
            }
            _ => {}
        }
    }
}

/// The types whose members a TypeScript type has: `Box` and `Lid` of
/// `Readonly<Box> & Lid`, and of `Box | Lid | null`.
fn joined(source: &[u8], ty: Node<'_>) -> Vec<String> {
    let parts = || {
        let mut cursor = ty.walk();
        let parts = ty.named_children(&mut cursor).collect::<Vec<_>>();
        parts.into_iter()
    };
    match ty.kind() {
        "literal_type" => Vec::new(),
        "union_type" | "intersection_type" | "parenthesized_type" => {
            parts().flat_map(|part| joined(source, part)).collect()
        }
        "generic_type" => {
            let name = ty.child_by_field_name("name");
            let name = name.map_or("", |name| node_text(source, name));
            let keeps = matches!(
                name,
                "Readonly" | "Partial" | "Required" | "NonNullable" | "Omit" | "Pick"
            );
            let first = ty
                .child_by_field_name("type_arguments")
                .and_then(|arguments| arguments.named_child(0));
            match first.filter(|_| keeps) {
                Some(first) => joined(source, first),
                None => base(name).map(str::to_string).into_iter().collect(),
            }
        }
        _ => {
            let base = base(node_text(source, ty)).map(str::to_string);
            base.into_iter().collect()
        }
    }
}

/// `Table` of `shop::Table<int>`; of a list, a union or a function nothing.
fn base(ty: &str) -> Option<&str> {
    let ty = ty.trim();
    let is_path = |c: char| c.is_alphanumeric() || matches!(c, '_' | '.' | ':');
    let (path, rest) = ty.split_at(ty.find(|c| !is_path(c)).unwrap_or(ty.len()));
    let is_type = rest.is_empty()
        || rest.starts_with('<') && rest.ends_with('>')
        || rest.starts_with('[') && rest.ends_with(']') && rest.len() > 2;
    let name = path.rsplit([':', '.']).next()?;
    (is_type && !name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_type_behind_a_name() {
        assert_eq!(super::base("shop::Table<int>"), Some("Table"));
        assert_eq!(super::base("shop.Table[Int]"), Some("Table"));
        assert_eq!(super::base("Table"), Some("Table"));
        assert_eq!(super::base("Table[]"), None);
        assert_eq!(super::base("A | B"), None);
        assert_eq!(super::base("(a: A) => B"), None);
    }
}
