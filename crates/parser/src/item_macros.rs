//! Rust items that a macro only passes on: `cfg_rt! { pub fn spawn() {} }`,
//! `pin_project! { struct Sleep {} }`, `cfg_if! { if #[cfg(unix)] { mod a; } }`.
//! The grammar has nothing but tokens there. Without the macro around them, all
//! passes find them where they stand in the file.

use std::ops::Range;

use tree_sitter::Node;

use crate::extract::ExtractedEdge;
use crate::Language;

/// So deep may such macros stand in one another.
const DEEPEST: usize = 8;

pub(crate) struct Opened {
    /// The source with `cfg_rt!{}` and blanks for these macros: every byte
    /// stays at its place.
    pub(crate) source: Vec<u8>,
    /// The names and lines of those that had no room for the second brace.
    macros: Vec<(String, u32)>,
    count: usize,
    /// Leave those in place.
    only_with_room: bool,
}

/// The tree of `source` without macros around items, for what writes at the
/// places of names.
pub(crate) fn tree(source: &[u8]) -> greppy_core::Result<tree_sitter::Tree> {
    match may_have(source) {
        true => {
            let tree = crate::parse(Language::Rust, source)?;
            match opened(source, &tree, true) {
                Some(opened) => crate::parse(Language::Rust, &opened.source),
                None => Ok(tree),
            }
        }
        false => crate::parse(Language::Rust, source),
    }
}

/// `source` without the macros around items, if there are any.
pub(crate) fn open(source: &[u8]) -> Option<Opened> {
    let has_some = may_have(source);
    let tree = has_some.then(|| crate::parse_once(Language::Rust, source).ok())??;
    opened(source, &tree, false)
}

fn may_have(source: &[u8]) -> bool {
    let calls = |at: usize| {
        let rest = source[at + 1..].trim_ascii_start();
        rest.first() == Some(&b'{')
    };
    let mut marks = (0..source.len()).filter(|at| source[*at] == b'!');
    marks.any(calls)
}

fn opened(source: &[u8], tree: &tree_sitter::Tree, only_with_room: bool) -> Option<Opened> {
    let mut opened = Opened {
        source: source.to_vec(),
        macros: Vec::new(),
        count: 0,
        only_with_room,
    };
    opened.within(tree.root_node(), 0, 0);
    (opened.count > 0).then_some(opened)
}

impl Opened {
    /// Open the macros among the items of `list`, whose tree begins at `start`
    /// of the file.
    fn within(&mut self, list: Node<'_>, start: usize, depth: usize) {
        for item in list.named_children(&mut list.walk()) {
            match item.kind() {
                "mod_item" | "impl_item" | "trait_item" => {
                    if let Some(body) = item.child_by_field_name("body") {
                        self.within(body, start, depth);
                    }
                }
                "macro_invocation" => self.open(item, start, depth),
                "expression_statement" => {
                    let call = item.named_child(0);
                    if let Some(call) = call.filter(|call| call.kind() == "macro_invocation") {
                        self.open(call, start, depth);
                    }
                }
                _ => {}
            }
        }
    }

    fn open(&mut self, call: Node<'_>, start: usize, depth: usize) {
        let tokens = call
            .named_children(&mut call.walk())
            .find(|child| child.kind() == "token_tree");
        let (Some(name), Some(tokens)) = (call.child_by_field_name("macro"), tokens) else {
            return;
        };
        let name = name.child_by_field_name("name").unwrap_or(name);
        // `start` is below zero for a list that begins the file.
        let place = |of: Range<usize>| start.wrapping_add(of.start)..start.wrapping_add(of.end);
        let (outer, inner) = (place(call.byte_range()), place(tokens.byte_range()));
        if depth == DEEPEST || self.source[inner.start] != b'{' || inner.len() < 2 {
            return;
        }
        let has_room = matches!(self.source[inner.start - 1], b' ' | b'\t');
        if self.only_with_room && !has_room {
            return;
        }
        let Ok(name_text) = std::str::from_utf8(&self.source[place(name.byte_range())]) else {
            return;
        };
        let name_text = name_text.to_string();
        // The bodies of `if #[cfg(a)] { … } else { … }`, or the only one.
        let bodies: Vec<Range<usize>> = match &*name_text {
            "cfg_if" => tokens
                .named_children(&mut tokens.walk())
                .filter(|child| child.kind() == "token_tree")
                .map(|child| place(child.byte_range()))
                .filter(|body| self.source[body.start] == b'{' && body.len() > 1)
                .collect(),
            _ => vec![inner.clone()],
        };
        let bodies: Vec<_> = bodies.iter().map(|of| of.start + 1..of.end - 1).collect();
        if name_text == "lazy_static" {
            self.without_ref(&bodies[0]);
        }
        let trees: Vec<_> = bodies
            .iter()
            .filter_map(|body| items(&self.source[body.clone()]))
            .collect();
        if bodies.is_empty() || trees.len() < bodies.len() {
            return;
        }
        self.count += 1;
        // `cfg_rt! {` has the room of `cfg_rt!{}`.
        let mut at = outer.start;
        if has_room {
            self.source[inner.start - 1] = b'{';
            self.source[inner.start] = b'}';
            at = inner.start + 1;
        } else {
            let line = self.source[..place(name.byte_range()).start].iter();
            let line = line.filter(|byte| **byte == b'\n').count() as u32 + 1;
            self.macros.push((name_text, line));
        }
        for body in &bodies {
            self.blank(at..body.start);
            at = body.end;
        }
        let semicolon = self.source.get(outer.end) == Some(&b';');
        self.blank(at..outer.end + usize::from(semicolon));
        for (body, (tree, before)) in bodies.iter().zip(&trees) {
            let list = tree.root_node().named_child(0);
            if let Some(list) = list.and_then(|item| item.child_by_field_name("body")) {
                self.within(list, body.start.wrapping_sub(*before), depth + 1);
            }
        }
    }

    fn blank(&mut self, range: Range<usize>) {
        for byte in &mut self.source[range] {
            if !matches!(*byte, b'\n' | b'\r') {
                *byte = b' ';
            }
        }
    }

    /// `static ref NAMES: T = …;` of `lazy_static!` as `static     NAMES`.
    fn without_ref(&mut self, body: &Range<usize>) {
        const START: &[u8] = b"static ref ";
        for at in body.clone() {
            if self.source[at..body.end].starts_with(START) {
                self.blank(at + 7..at + START.len());
            }
        }
    }

    /// The uses of the macros that the source no longer has.
    pub(crate) fn uses<'a>(
        &'a self,
        file_path: &'a str,
    ) -> impl Iterator<Item = ExtractedEdge> + 'a {
        self.macros.iter().map(move |(name, line)| ExtractedEdge {
            edge_type: "USAGE".into(),
            source_qualified_name: format!("{file_path}::__file__"),
            target_qualified_name: format!("{file_path}::__ref__::{name}"),
            file_path: file_path.to_string(),
            line: *line,
            properties: serde_json::json!({ "ref_name": name, "rust_macro": true }),
        })
    }
}

/// The tree of `body` if it has items and nothing else, and how far they stand
/// behind their place in it.
fn items(body: &[u8]) -> Option<(tree_sitter::Tree, usize)> {
    // Methods are items only within something.
    const BEFORE: &[u8] = b"impl X {";
    let source = [BEFORE, body, b"\n}"].concat();
    let tree = crate::parse(Language::Rust, &source).ok()?;
    let root = tree.root_node();
    if root.has_error() || root.named_child_count() != 1 {
        return None;
    }
    let list = root.named_child(0)?.child_by_field_name("body")?;
    let mut cursor = list.walk();
    let mut has_item = false;
    for item in list.named_children(&mut cursor) {
        match item.kind() {
            "line_comment" | "block_comment" | "attribute_item" | "inner_attribute_item" => {}
            "function_item"
            | "function_signature_item"
            | "struct_item"
            | "enum_item"
            | "union_item"
            | "impl_item"
            | "trait_item"
            | "mod_item"
            | "foreign_mod_item"
            | "use_declaration"
            | "extern_crate_declaration"
            | "const_item"
            | "static_item"
            | "type_item"
            | "associated_type"
            | "macro_definition"
            | "macro_invocation" => has_item = true,
            _ => return None,
        }
    }
    drop(cursor);
    has_item.then_some((tree, BEFORE.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opened_text(source: &str) -> Option<(String, Vec<(String, u32)>)> {
        let opened = open(source.as_bytes());
        crate::forget_tree();
        let opened = opened?;
        Some((String::from_utf8(opened.source).unwrap(), opened.macros))
    }

    #[test]
    fn items_stand_without_their_macro() {
        let source = "cfg_rt! {\n    pub fn a() {}\n    cfg_x! { mod b; }\n}\nfn c() {}\n";
        let (text, macros) = opened_text(source).unwrap();
        assert_eq!(
            text,
            "cfg_rt!{}\n    pub fn a() {}\n    cfg_x!{} mod b;  \n \nfn c() {}\n"
        );
        assert_eq!(macros, []);
        let (text, macros) = opened_text(&source.replace("cfg_x! {", "cfg_x!{")).unwrap();
        assert!(text.contains("\n            mod b;  \n"), "{text}");
        assert_eq!(macros, [("cfg_x".into(), 3)]);

        let source = "impl T {\n    cfg_a! { pub fn m(&self) {} }\n}\n";
        let (text, _) = opened_text(source).unwrap();
        assert_eq!(text, "impl T {\n    cfg_a!{} pub fn m(&self) {}  \n}\n");

        let source = "cfg_if::cfg_if! {\n    if #[cfg(unix)] {\n        mod u;\n    } else {\n        mod w;\n    }\n}\n";
        let (text, _) = opened_text(source).unwrap();
        let words: Vec<_> = text.split_whitespace().collect();
        assert_eq!(words, ["cfg_if::cfg_if!{}", "mod", "u;", "mod", "w;"]);
        assert_eq!(text.len(), source.len());
        assert_eq!(text.find("mod w"), source.find("mod w"));

        let source = "lazy_static! {\n    static ref NAMES: Vec<u8> = Vec::new();\n}\n";
        let (text, _) = opened_text(source).unwrap();
        assert!(text.contains("static     NAMES: Vec<u8>"), "{text}");
    }

    #[test]
    fn other_macros_stay() {
        for source in [
            "fn a() { let x = !{ 1 }; }\n",
            "fn a() {\n    select! { x = b() => {} }\n    cfg! { fn c() {} }\n}\n",
            "inventory::submit! { Spec { name: 1 } }\n",
            "delegate! { Iter<T> => T, impl<T: Send> }\n",
            "macro_rules! cfg_rt { ($($i:item)*) => { $($i)* } }\n",
            "bitflags! { pub struct F: u32 { const A = 1; } }\n",
            "vec_of!(fn a() {});\n",
            "nothing! {}\n",
        ] {
            assert_eq!(opened_text(source), None, "{source}");
        }
    }
}
