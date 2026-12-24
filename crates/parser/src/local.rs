//! Which definitions stand in the body of a function. No other file can mean
//! them by their name.

use std::collections::HashSet;

use tree_sitter::Node;

use crate::extract::ExtractionResult;

/// Languages in which what a function defines is its own. In others, as Bash,
/// Lua, PHP and Ruby, it is there for all once the function ran.
fn covers(language: &str) -> bool {
    matches!(
        language,
        "python"
            | "javascript"
            | "typescript"
            | "tsx"
            | "rust"
            | "java"
            | "kotlin"
            | "scala"
            | "csharp"
            | "go"
            | "cpp"
            | "swift"
            | "dart"
    )
}

/// Write `local` to the definitions within a function.
pub(crate) fn mark(language: &str, root: Node<'_>, source: &[u8], result: &mut ExtractionResult) {
    if !covers(language) {
        return;
    }
    let mut bodies = Vec::new();
    outer_bodies(root, &mut bodies);
    let source = String::from_utf8_lossy(source);
    let given_away = given_away(&source);
    for node in &mut result.nodes {
        let before = bodies.partition_point(|(start, _)| *start < node.start_line);
        let inside = bodies[..before]
            .last()
            .is_some_and(|(_, end)| node.end_line <= *end);
        if inside && node.properties.is_object() && !given_away.contains(node.name.as_str()) {
            node.properties["local"] = serde_json::json!(true);
        }
    }
}

/// What others find as a member of something: `clear` in `wrapper.clear = clear`,
/// or `show` in `window.show = show` of the function around a script.
fn given_away(source: &str) -> HashSet<&str> {
    let is_name = |letter: char| letter.is_alphanumeric() || matches!(letter, '_' | '$');
    let mut found = HashSet::new();
    for (at, sign) in source.match_indices(" = ") {
        let (before, after) = (&source[..at], &source[at + sign.len()..]);
        let name = &after[..after.find(|letter| !is_name(letter)).unwrap_or(after.len())];
        let member = before
            .strip_suffix(name)
            .is_some_and(|rest| rest.ends_with('.'));
        if !name.is_empty() && member && !after[name.len()..].starts_with(['.', '(', '[']) {
            found.insert(name);
        }
    }
    found
}

/// The lines of the functions that are in no other one: from the line above the
/// first that can only be of the body, to the last. They come in order.
fn outer_bodies(root: Node<'_>, found: &mut Vec<(u32, u32)>) {
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        // Of two `if (…) {` for one `}`, in the halves of an `#ifdef`, the
        // function seems to go on to the end of the file.
        let body = body_of(node).filter(|_| !node.has_error());
        if let Some(body) = body {
            let (start, end) = (body.start_position().row, body.end_position().row);
            // A body without a brace begins with its first statement.
            let starts_below = start > node.start_position().row && body.kind() == "block";
            let brace = body.child(0).is_some_and(|first| first.kind() == "{");
            let above = start as u32 + u32::from(!starts_below || brace);
            if end as u32 + 1 > above {
                found.push((above, end as u32 + 1));
            }
        }
        if body.is_none() && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

fn body_of(node: Node<'_>) -> Option<Node<'_>> {
    let is_function = matches!(
        node.kind(),
        "function_definition"
            | "function_declaration"
            | "function_item"
            | "function_expression"
            | "function"
            | "generator_function"
            | "generator_function_declaration"
            | "arrow_function"
            | "method_definition"
            | "method_declaration"
            | "constructor_declaration"
            | "closure_expression"
            | "lambda_expression"
            | "lambda_literal"
            | "func_literal"
            | "local_function_statement"
            | "anonymous_method_expression"
            | "init_declaration"
            | "secondary_constructor"
    );
    if !is_function {
        return None;
    }
    let is_body = |child: &Node<'_>| {
        matches!(
            child.kind(),
            "block" | "statement_block" | "compound_statement" | "function_body" | "statements"
        )
    };
    let last = node.named_child(node.named_child_count().checked_sub(1)?);
    node.child_by_field_name("body").or(last.filter(is_body))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[test]
    fn what_a_function_defines_is_its_own() {
        // `In…` stands in a function, `Out…` does not.
        for (file, source) in [
            ("a.py", "class Out1:\n    def out2(self):\n        class In1:\n            def in2(self):\n                pass\n        return In1\ndef out3(): return 1\ndef out4():\n    def in3():\n        pass\n"),
            ("a.ts", "export function out1() {\n  type In1 = string;\n  return 1;\n}\ntest('x', () => {\n  class In2 {}\n  function in3() {}\n});\nexport class Out2 {}\nexport const out3 = () => {\n  interface In4 {}\n};\n"),
            ("a.rs", "fn out1() {\n    struct In1;\n    fn in2() {}\n}\nmod m {\n    pub struct Out2;\n    impl Out2 {\n        fn out3() {}\n    }\n}\n"),
            ("A.java", "class Out1 {\n  void out2() {\n    class In1 {}\n  }\n  static class Out3 {}\n}\n"),
            ("A.cs", "class Out1 {\n  void Out2()\n  {\n    int In1() { return 1; }\n  }\n  class Out3 {}\n}\n"),
            ("a.kt", "class Out1 {\n  fun out2() {\n    class In1\n    fun in2() = 1\n  }\n  class Out3\n}\n"),
            ("a.scala", "object Out1 {\n  def out2(): Int = {\n    def in1() = 1\n    in1()\n  }\n  class Out3\n}\n"),
            ("a.go", "package a\nfunc Out1() {\n\ttype In1 struct{}\n}\ntype Out2 struct{}\n"),
            ("a.cpp", "int out1()\n{\n  struct In1 { int in2() { return 1; } };\n  return 1;\n}\nstruct Out2 {\n  void out3() {}\n};\n"),
            ("a.swift", "func out1() {\n  struct In1 {}\n  func in2() {}\n}\nstruct Out2 {\n  func out3() {}\n}\n"),
            ("a.dart", "int out1() {\n  int in1() { return 1; }\n  return in1();\n}\nclass Out2 {\n  int out3() { return 1; }\n}\n"),
            ("b.py", "def deco1(f):\n    def out1():\n        pass\n    def in1():\n        pass\n    f.out1 = out1\n    f.in1 = in1.now\n    return f\n"),
            ("b.js", "(function() {\n  function out1() {}\n  function in1() {}\n  window.out1 = out1;\n})();\n"),
            ("b.cpp", "void out1() {\n#ifdef A\n  if (a) {\n#else\n  if (b) {\n#endif\n  }\n}\nstruct Out2 {};\nvoid out3() {\n  struct In1 {};\n}\n"),
            // There it is for all.
            ("a.sh", "out1() {\n  out2() {\n    echo\n  }\n}\n"),
            ("a.php", "<?php\nfunction out1() {\n  function out2() {}\n}\n"),
        ] {
            let language = crate::language_for_path(Path::new(file));
            let found = crate::extract::extract(language, source.as_bytes(), file).unwrap();
            let mut seen = 0;
            for node in &found.nodes {
                let name = node.name.to_lowercase();
                let is_in = name.starts_with("in") && name.len() == 3;
                if !is_in && !name.starts_with("out") {
                    continue;
                }
                seen += 1;
                let local = node.properties.get("local").is_some();
                assert_eq!(local, is_in, "{file}: {} {}", node.label, node.name);
            }
            assert!(seen > 1, "{file}");
        }
    }
}
