//! Calls and uses in languages whose grammar has no call to query for: build
//! rules, tables, hardware modules, Terraform blocks and PureScript.

use crate::extract::{ExtractedEdge, ExtractedNode, ExtractionResult};
use crate::up::Up;
use tree_sitter::Node;

pub(crate) fn covers(language: &str) -> bool {
    matches!(language, "hcl" | "make" | "purescript" | "sql" | "verilog")
}

pub(crate) fn add(
    language: &str,
    source: &[u8],
    root: Node<'_>,
    file_path: &str,
    result: &mut ExtractionResult,
) {
    if language == "hcl" {
        // Every block was named after its type: all resources `resource`.
        result.nodes.retain(|node| node.label != "Block");
    }
    let mut pass = Pass {
        source,
        file_path,
        result,
    };
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match (language, node.kind()) {
            ("make", "prerequisites") => pass.prerequisites(node),
            ("sql", "object_reference") => pass.table(node),
            ("verilog", "module_declaration") => pass.whole_module(node),
            ("verilog", "module_instantiation") => {
                if let Some(name) = node.child_by_field_name("instance_type") {
                    pass.call(name);
                }
            }
            ("hcl", "block") => pass.block(node),
            ("hcl", "variable_expr") => pass.address(node),
            ("purescript", "exp_name") => pass.purescript_name(node),
            _ => {}
        }
        stack.extend(node.named_children(&mut node.walk()));
    }
}

struct Pass<'a, 'b> {
    source: &'a [u8],
    file_path: &'b str,
    result: &'b mut ExtractionResult,
}

impl<'a> Pass<'a, '_> {
    fn text(&self, node: Node<'_>) -> &'a str {
        std::str::from_utf8(&self.source[node.byte_range()]).unwrap_or("")
    }

    fn edge(&mut self, kind: &str, key: &str, node: Node<'_>) {
        self.named_edge(kind, key, self.text(node), node);
    }

    fn named_edge(&mut self, kind: &str, key: &str, name: &str, node: Node<'_>) {
        if name.is_empty() {
            return;
        }
        let place = if kind == "CALLS" { "callee" } else { "ref" };
        self.result.edges.push(ExtractedEdge {
            edge_type: kind.into(),
            source_qualified_name: format!("{}::__file__", self.file_path),
            target_qualified_name: format!("{}::__{place}__::{name}", self.file_path),
            file_path: self.file_path.to_string(),
            line: line(node),
            properties: serde_json::json!({ key: name }),
        });
    }

    fn call(&mut self, name: Node<'_>) {
        self.edge("CALLS", "callee_name", name);
    }

    fn usage(&mut self, name: Node<'_>) {
        self.edge("USAGE", "ref_name", name);
    }

    /// `app: lib`: the target `app` uses the target `lib`.
    fn prerequisites(&mut self, node: Node<'_>) {
        // `.PHONY: test` only says what `test` is.
        if node
            .up()
            .is_some_and(|rule| self.text(rule).starts_with('.'))
        {
            return;
        }
        for name in node.named_children(&mut node.walk()) {
            if name.kind() == "word" {
                self.usage(name);
            }
        }
    }

    /// A table or view named anywhere but where it is created; a function that
    /// is called has its own query.
    fn table(&mut self, node: Node<'_>) {
        let Some(parent) = node.up() else { return };
        let first = parent
            .named_children(&mut parent.walk())
            .find(|child| child.kind() == "object_reference");
        let created = parent.kind().starts_with("create_") && first == Some(node);
        if created || parent.kind() == "invocation" || parent.kind() == "field" {
            return;
        }
        let name = node
            .child_by_field_name("name")
            .filter(|name| name.kind() == "identifier");
        if let Some(name) = name {
            self.usage(name);
        }
    }

    /// The definition was the header alone, and what it uses stands below it.
    fn whole_module(&mut self, node: Node<'_>) {
        let start = line(node);
        let end = node.end_position().row as u32 + 1;
        for module in &mut self.result.nodes {
            if module.label == "Class" && module.start_line == start {
                module.end_line = end;
            }
        }
    }

    /// `resource "aws_s3_bucket" "logs" {`: `aws_s3_bucket.logs`, the name by
    /// which the rest of the module refers to it. Blocks within a block are
    /// settings of it.
    fn block(&mut self, node: Node<'_>) {
        let nested = node
            .up()
            .and_then(|body| body.up())
            .is_some_and(|around| around.kind() == "block");
        let Some(kind) = node.named_child(0).filter(|_| !nested) else {
            return;
        };
        let kind = self.text(kind);
        let labels: Vec<_> = node
            .named_children(&mut node.walk())
            .filter(|child| child.kind() == "string_lit")
            .map(|label| self.text(label).trim_matches('"'))
            .collect();
        let address = if labels.is_empty() {
            kind.to_string()
        } else {
            labels.join(".")
        };
        let mut define = |label: &str, name: &str, kind: &str, address: &str, node: Node<'_>| {
            self.result.nodes.push(ExtractedNode {
                label: label.into(),
                name: name.to_string(),
                qualified_name: format!("{}::{kind}::{address}", self.file_path),
                file_path: self.file_path.to_string(),
                start_line: line(node),
                end_line: node.end_position().row as u32 + 1,
                properties: serde_json::json!({}),
            });
        };
        let name = match kind {
            "resource" => address.clone(),
            "variable" => format!("var.{address}"),
            _ if labels.is_empty() => address.clone(),
            _ => format!("{kind}.{address}"),
        };
        define("Block", &name, kind, &address, node);
        if kind != "locals" {
            return;
        }
        let body = node
            .named_children(&mut node.walk())
            .find(|child| child.kind() == "body");
        for value in body.iter().flat_map(|body| {
            body.named_children(&mut body.walk())
                .filter(|child| child.kind() == "attribute")
                .collect::<Vec<_>>()
        }) {
            if let Some(name) = value.named_child(0) {
                let name = std::str::from_utf8(&self.source[name.byte_range()]).unwrap_or("");
                define("Variable", &format!("local.{name}"), "local", name, value);
            }
        }
    }

    /// `var.region`, `module.net.id`, `data.aws_ami.base.id`, `aws_vpc.main.id`.
    fn address(&mut self, node: Node<'_>) {
        let first = self.text(node);
        let rest = match first {
            "each" | "count" | "self" | "path" | "terraform" => return,
            "data" => 2,
            _ => 1,
        };
        let mut name = first.to_string();
        let mut next = node.next_named_sibling();
        for _ in 0..rest {
            let part = next.filter(|part| part.kind() == "get_attr");
            let Some(attribute) = part.and_then(|part| part.named_child(0)) else {
                return;
            };
            name = format!("{name}.{}", self.text(attribute));
            next = part.and_then(|part| part.next_named_sibling());
        }
        self.named_edge("USAGE", "ref_name", &name, node);
    }

    fn purescript_name(&mut self, node: Node<'_>) {
        let Some(name) = node
            .named_children(&mut node.walk())
            .filter(|name| name.kind() == "variable")
            .last()
        else {
            return;
        };
        let applied = node.up().is_some_and(|parent| {
            parent.kind() == "exp_apply" && parent.named_child(0) == Some(node)
        });
        if applied {
            self.call(name);
        } else {
            self.usage(name);
        }
    }
}

fn line(node: Node<'_>) -> u32 {
    node.start_position().row as u32 + 1
}

#[cfg(test)]
mod tests {
    use crate::{extract, language_for_path};

    fn edges(file: &str, source: &str) -> Vec<(String, String, u32)> {
        let language = language_for_path(std::path::Path::new(file));
        let result = extract(language, source.as_bytes(), file).unwrap();
        let mut edges: Vec<_> = result
            .edges
            .iter()
            .filter(|edge| matches!(&*edge.edge_type, "CALLS" | "USAGE"))
            .map(|edge| {
                let last = |name: &str| name.rsplit("::").next().unwrap_or("").to_string();
                (
                    last(&edge.source_qualified_name),
                    last(&edge.target_qualified_name),
                    edge.line,
                )
            })
            .collect();
        edges.sort();
        edges
    }

    fn edge(from: &str, to: &str, line: u32) -> (String, String, u32) {
        (from.into(), to.into(), line)
    }

    #[test]
    fn a_target_uses_its_prerequisites() {
        let source = ".PHONY: app\nlib:\n\tcc\napp: lib\n\tld\n";
        assert_eq!(edges("Makefile", source), [edge("app", "lib", 4)]);
    }

    #[test]
    fn a_view_uses_its_tables() {
        let source = "CREATE TABLE users (id int);\nCREATE VIEW names AS\nSELECT id FROM users;\n";
        assert_eq!(edges("a.sql", source), [edge("names", "users", 3)]);
    }

    #[test]
    fn a_hardware_module_calls_what_it_places() {
        let source =
            "module adder(input a);\nendmodule\nmodule top();\n  adder one(1);\nendmodule\n";
        assert_eq!(edges("a.sv", source), [edge("top", "adder", 4)]);
    }

    #[test]
    fn terraform_blocks_have_their_own_names() {
        let source = "variable \"region\" {}\nlocals {\n  zone = var.region\n}\nresource \"aws_vpc\" \"main\" {\n  az = local.zone\n  lifecycle {}\n}\noutput \"id\" { value = aws_vpc.main.id }\n";
        assert_eq!(
            edges("a.tf", source),
            [
                edge("aws_vpc.main", "local.zone", 6),
                edge("id", "aws_vpc.main", 9),
                edge("locals", "var.region", 3),
            ]
        );
    }

    #[test]
    fn purescript_functions_call_each_other() {
        let source = "module A where\nhalf :: Int -> Int\nhalf a = a\nrun :: Int\nrun = half 1\n";
        assert!(edges("A.purs", source).contains(&edge("run", "half", 5)));
    }
}
