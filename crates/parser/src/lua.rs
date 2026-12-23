//! Lua modules: `function M.run()`, `function M:walk()` and who calls them.
//!
//! A table is class and module in one. What a file puts into it belongs to it
//! as a method, and a call through it, through `self` or through what
//! `require` returned says whose method it means. The `member` of a call reads
//! as in [`crate::receivers`].

use std::collections::{HashMap, HashSet};

use serde_json::json;
use tree_sitter::Node;

use crate::extract::{node_text, ExtractionResult};
use crate::scopes::OWN;

/// `M` and `run` for `M.run` and `M:run`.
fn split(name: &str) -> Option<(&str, &str)> {
    let at = name.rfind(['.', ':'])?;
    let (table, name) = (&name[..at], &name[at + 1..]);
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let plain = |text: &str| {
        !text.is_empty()
            && text
                .split(['.', ':'])
                .all(|part| !part.is_empty() && part.chars().all(is_word))
    };
    (plain(table) && plain(name)).then_some((table, name))
}

pub(crate) fn tables(
    source: &[u8],
    root: Node<'_>,
    file_path: &str,
    result: &mut ExtractionResult,
) {
    let free = format!("{file_path}::Function::");
    let own = |table: &str, name: &str| format!("{file_path}::{}::{name}", table.replace(':', "."));
    // `self.on = function() end` within `M:new` is of `M`, too.
    let mut around: Vec<(u32, u32, String)> = Vec::new();
    for node in &result.nodes {
        if let Some((table, _)) = split(&node.name).filter(|(table, _)| *table != "self") {
            around.push((node.start_line, node.end_line, table.to_string()));
        }
    }
    let table_at = |line: u32| {
        let near = around
            .iter()
            .filter(|(start, end, _)| (*start..=*end).contains(&line))
            .min_by_key(|(start, end, _)| end - start);
        near.map(|(_, _, table)| table.clone())
    };
    let mut renamed: HashMap<String, String> = HashMap::new();
    let mut defined = HashSet::new();
    for node in &mut result.nodes {
        if node.label != "Function" {
            continue;
        }
        let Some((table, name)) = split(&node.name) else {
            continue;
        };
        let table = match table {
            "self" => table_at(node.start_line),
            table => Some(table.to_string()),
        };
        let Some(table) = table else {
            continue;
        };
        let new = own(&table, name);
        let name = name.to_string();
        renamed.insert(node.qualified_name.clone(), new.clone());
        node.label = "Method".into();
        node.name = name;
        node.qualified_name.clone_from(&new);
        defined.insert(new);
    }
    let modules = required(source, root);
    for edge in &mut result.edges {
        if let Some(new) = renamed.get(&edge.source_qualified_name) {
            edge.source_qualified_name.clone_from(new);
        }
        if edge.edge_type != "CALLS" {
            continue;
        }
        let callee = edge.properties.get("callee_name");
        let Some((table, name)) = callee.and_then(|name| split(name.as_str()?)) else {
            continue;
        };
        let owner = match table {
            "self" => table_at(edge.line),
            table => Some(table.to_string()),
        };
        let target = owner
            .map(|owner| own(&owner, name))
            .filter(|target| defined.contains(target));
        let module = modules.get(table);
        let name = name.to_string();
        edge.target_qualified_name = format!("{free}{name}");
        if let Some(target) = target {
            edge.target_qualified_name = target;
            edge.properties[OWN] = json!(true);
        } else if let Some(module) = module {
            edge.properties["member"] = json!({ "module": module });
        } else {
            edge.properties["member"] = json!({});
        }
        edge.properties["callee_name"] = json!(name);
    }
}

/// What the file calls each module: `util` is `lib.util` after
/// `local util = require("lib.util")`.
fn required(source: &[u8], root: Node<'_>) -> HashMap<String, String> {
    let mut modules = HashMap::new();
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        pending.extend(node.named_children(&mut node.walk()));
        if node.kind() != "assignment_statement" {
            continue;
        }
        let (Some(names), Some(values)) = (node.named_child(0), node.named_child(1)) else {
            continue;
        };
        for index in 0..names.named_child_count().min(values.named_child_count()) {
            let (Some(name), Some(value)) = (names.named_child(index), values.named_child(index))
            else {
                continue;
            };
            let call = node_text(source, value);
            let Some(argument) = call.strip_prefix("require") else {
                continue;
            };
            let quotes = |c: char| c.is_whitespace() || matches!(c, '(' | ')' | '"' | '\'');
            let module = argument.trim_matches(quotes);
            if !module.is_empty() && !module.contains(['"', '\'', '(', ' ']) {
                let name = node_text(source, name).to_string();
                modules.insert(name, module.replace('/', "."));
            }
        }
    }
    modules
}
