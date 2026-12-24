//! `Card.vue` and `Card.svelte` are the component `Card`. Nothing in them says
//! so, and it has no definition in them: it is the whole file.

use std::collections::HashSet;

use crate::extract::{ExtractedEdge, ExtractedNode, ExtractionResult};
use crate::script::ComponentScript;

/// Adds the component to what the script and the markup of `file` gave. What
/// they use outside of every function is used by the component.
pub(crate) fn enter(
    source: &[u8],
    script: Option<&ComponentScript>,
    file: &str,
    result: &mut ExtractionResult,
) {
    let name = file
        .rsplit('/')
        .next()
        .and_then(|name| name.split('.').next());
    let Some(name) = name.filter(|name| !name.is_empty()) else {
        return;
    };
    let own = format!("{file}::Class::{name}");
    let module = format!("{file}::__file__");
    let markup = format!("{file}::Element::");
    let imported = |name: &str| result.imports.imports.iter().any(|row| row[0] == name);
    let mut line = 1;
    let mut counted = 0;
    let mut used = Vec::new();
    for (at, tag) in tags(source) {
        line += source[counted..at].iter().filter(|b| **b == b'\n').count() as u32;
        counted = at;
        if script.is_some_and(|script| script.is_outside_markup(at)) {
            continue;
        }
        // Vue knows `<shop-card>` as `ShopCard`, too.
        let pascal = pascal_case(tag);
        let is_component = tag.starts_with(|first: char| first.is_ascii_uppercase())
            || (tag.contains('-') && imported(&pascal));
        if is_component {
            used.push((line, pascal));
        }
    }
    // `<Card/>` in the markup uses a component and defines nothing.
    let tags: HashSet<(u32, &str)> = used
        .iter()
        .map(|(line, tag)| (*line, tag.as_str()))
        .collect();
    let is_use = |node: &ExtractedNode| {
        node.label == "Element" && tags.contains(&(node.start_line, &*pascal_case(&node.name)))
    };
    let gone: HashSet<String> = result
        .nodes
        .iter()
        .filter(|node| is_use(node))
        .map(|node| node.qualified_name.clone())
        .collect();
    let kept: HashSet<String> = result
        .nodes
        .iter()
        .filter(|node| !is_use(node))
        .map(|node| node.qualified_name.clone())
        .collect();
    result.nodes.retain(|node| !is_use(node));
    result.edges.retain(|edge| {
        !gone.contains(&edge.target_qualified_name) || kept.contains(&edge.target_qualified_name)
    });
    for edge in &mut result.edges {
        let source = &edge.source_qualified_name;
        let is_of_file = *source == module || source.starts_with(&markup);
        if is_of_file && !matches!(&*edge.edge_type, "IMPORTS" | "DEFINES") {
            edge.source_qualified_name.clone_from(&own);
        }
    }
    let mut seen = HashSet::new();
    for (line, tag) in &used {
        if seen.insert((line, tag)) {
            result.edges.push(ExtractedEdge {
                edge_type: "USAGE".into(),
                source_qualified_name: own.clone(),
                target_qualified_name: format!("{file}::__ref__::{tag}"),
                file_path: file.into(),
                line: *line,
                properties: serde_json::json!({ "ref_name": tag, "jsx_component": true }),
            });
        }
    }
    let ends_line = source.last().is_none_or(|last| *last == b'\n');
    let lines = source.iter().filter(|byte| **byte == b'\n').count() + usize::from(!ends_line);
    result.nodes.push(ExtractedNode {
        label: "Class".into(),
        name: name.into(),
        qualified_name: own.clone(),
        file_path: file.into(),
        start_line: 1,
        end_line: lines.max(1) as u32,
        properties: serde_json::json!({ "component": true }),
    });
    result.edges.push(ExtractedEdge {
        edge_type: "DEFINES".into(),
        source_qualified_name: module,
        target_qualified_name: own,
        file_path: file.into(),
        line: 1,
        properties: serde_json::json!({}),
    });
    // It is what `import Card from "./Card.vue"` gives.
    let exports = &mut result.imports.exports;
    exports.retain(|row| row[0] != "default");
    exports.push(["default".into(), String::new(), name.into()]);
}

/// The names of all opening tags, and where each starts.
fn tags(source: &[u8]) -> impl Iterator<Item = (usize, &str)> + '_ {
    source.windows(2).enumerate().filter_map(|(at, bytes)| {
        if bytes[0] != b'<' || !bytes[1].is_ascii_alphabetic() {
            return None;
        }
        let rest = &source[at + 1..];
        let is_name = |byte: &&u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_');
        let length = rest.iter().take_while(is_name).count();
        // `<ui.Card>` is of another module, `<svelte:head>` of the language.
        let ends = rest.get(length);
        let is_whole =
            ends.is_none_or(|end| end.is_ascii_whitespace() || matches!(end, b'/' | b'>'));
        let name = std::str::from_utf8(&rest[..length]).ok()?;
        is_whole.then_some((at + 1, name))
    })
}

fn pascal_case(tag: &str) -> String {
    if !tag.contains('-') {
        return tag.to_string();
    }
    tag.split('-')
        .flat_map(|part| {
            let first = part.chars().next().map(|first| first.to_ascii_uppercase());
            first.into_iter().chain(part.chars().skip(1))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[test]
    fn the_file_is_the_component() {
        let source = "<template>\n  <Card title=\"a\" /><shop-item/><b-c/>\n  <p @click=\"pick\"/>\n</template>\n\
                      <script setup>\nimport Card from './Card.vue'\nimport ShopItem from './ShopItem.vue'\n\
                      function pick() { return 1 }\nconst s = '<Other/>'\n</script>\n";
        let language = crate::language_for_path(Path::new("ui/Page.vue"));
        let found = crate::extract(language, source.as_bytes(), "ui/Page.vue").unwrap();
        let of_component = |kind: &str| {
            let edges = found.edges.iter().filter(|edge| {
                edge.source_qualified_name == "ui/Page.vue::Class::Page" && edge.edge_type == kind
            });
            let mut names: Vec<_> = edges
                .filter_map(|edge| edge.properties["ref_name"].as_str().map(|n| (edge.line, n)))
                .collect();
            names.sort();
            names
        };
        assert_eq!(
            of_component("USAGE"),
            [(2, "Card"), (2, "ShopItem"), (3, "pick")]
        );
        let page = found
            .nodes
            .iter()
            .find(|node| node.label == "Class")
            .unwrap();
        assert_eq!((page.start_line, page.end_line), (1, 10));
        let elements = found.nodes.iter().filter(|node| node.label == "Element");
        assert!(
            elements.clone().all(|node| node.name != "Card"),
            "{elements:?}"
        );
        assert!(found
            .imports
            .exports
            .contains(&["default".into(), "".into(), "Page".into()]));
    }
}
