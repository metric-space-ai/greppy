//! Where a test tells the type of a value: `x` is a `Box` in what stands under
//! `if isinstance(x, Box):`, right of `x instanceof Box &&`, and below
//! `if (x !is Box) return`.

use tree_sitter::Node;

use crate::up::Up;

/// From `from` to `to` the value written as `name` is of the type `ty`.
pub(crate) struct Told<'t> {
    pub(crate) name: String,
    pub(crate) from: usize,
    pub(crate) to: usize,
    pub(crate) ty: Node<'t>,
}

/// What `node` tells, if it is such a test.
pub(crate) fn by<'t>(language: &str, source: &[u8], node: Node<'t>) -> Vec<Told<'t>> {
    let field = |name: &str| node.child_by_field_name(name);
    let text = |node: Node<'_>| node.utf8_text(source).unwrap_or("");
    // The value, the type and whether it is or is not of it.
    let test = match (language, node.kind()) {
        ("python", "call") if field("function").is_some_and(|f| text(f) == "isinstance") => {
            let arguments = field("arguments");
            let argument = |at| arguments.and_then(|list| list.named_child(at));
            argument(0).zip(argument(1)).map(|(x, ty)| (x, ty, true))
        }
        ("ruby", "call")
            if field("method").is_some_and(|m| matches!(text(m), "is_a?" | "kind_of?")) =>
        {
            let ty = field("arguments").and_then(|list| list.named_child(0));
            field("receiver").zip(ty).map(|(x, ty)| (x, ty, true))
        }
        ("javascript" | "typescript" | "tsx" | "php", "binary_expression")
            if sign(node) == Some("instanceof") =>
        {
            let sides = field("left").zip(field("right"));
            sides.map(|(x, ty)| (x, ty, true))
        }
        ("kotlin", "is_expression") => {
            let sides = field("left").zip(field("right"));
            sides.map(|(x, ty)| (x, ty, sign(node) != Some("!is")))
        }
        ("dart", "type_test_expression") => {
            let ty = node.named_child(1).and_then(|test| test.named_child(1));
            let is = node.named_child(1).and_then(|test| test.named_child(0));
            let is = is.is_some_and(|is| !text(is).ends_with('!'));
            node.named_child(0).zip(ty).map(|(x, ty)| (x, ty, is))
        }
        // `when (x) { is Cup -> x.area() }`
        ("kotlin", "when_entry") => {
            let subject = node.up().and_then(|when| when.named_child(0));
            let subject = subject.filter(|subject| subject.kind() == "when_subject");
            let subject = subject.and_then(|subject| subject.named_child(0));
            let test = only(node, "condition").filter(|test| test.kind() == "type_test");
            let test = test.filter(|test| text(*test).starts_with("is"));
            let ty = test.and_then(|test| test.named_child(0));
            return one(source, subject, ty, node);
        }
        ("ruby", "when") => {
            let subject = node.up().and_then(|case| case.child_by_field_name("value"));
            let ty = only(node, "pattern").and_then(|pattern| pattern.named_child(0));
            return one(source, subject, ty, node);
        }
        // `switch v := x.(type) { case Cup: v.Area() }`
        ("go", "type_case") => {
            let subject = node.up().and_then(|all| all.child_by_field_name("alias"));
            let subject = subject.and_then(|names| names.named_child(0));
            return one(source, subject, only(node, "type"), node);
        }
        ("python", "case_clause") => {
            let subject = node.up().and_then(|body| body.up());
            let subject = subject.and_then(|all| all.child_by_field_name("subject"));
            let pattern = node.named_child(0).and_then(|case| case.named_child(0));
            let pattern = pattern.filter(|pattern| pattern.kind() == "class_pattern");
            let ty = pattern.and_then(|pattern| pattern.named_child(0));
            return one(source, subject, ty, node);
        }
        _ => None,
    };
    let Some((value, ty, is)) = test else {
        return Vec::new();
    };
    let places = places(source, node, is);
    let places = places.into_iter().map(|(from, to)| (value, ty, from, to));
    places.filter_map(|place| told(source, place)).collect()
}

fn one<'t>(
    source: &[u8],
    value: Option<Node<'t>>,
    ty: Option<Node<'t>>,
    of: Node<'t>,
) -> Vec<Told<'t>> {
    let both = value.zip(ty);
    let told = both.and_then(|(value, ty)| told(source, (value, ty, ty.end_byte(), of.end_byte())));
    told.into_iter().collect()
}

/// The only child with this field name.
fn only<'t>(node: Node<'t>, field: &str) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    let mut all = node.children_by_field_name(field, &mut cursor);
    all.next().filter(|_| all.next().is_none())
}

/// The sign between the two sides of an expression.
fn sign<'t>(node: Node<'t>) -> Option<&'t str> {
    let mut cursor = node.walk();
    let mut parts = node.children(&mut cursor);
    parts.find(|part| !part.is_named()).map(|part| part.kind())
}

fn told<'t>(
    source: &[u8],
    (value, ty, from, to): (Node<'t>, Node<'t>, usize, usize),
) -> Option<Told<'t>> {
    let name = value.utf8_text(source).ok()?;
    let is_path = |c: char| c.is_alphanumeric() || matches!(c, '_' | '.' | '$' | '@');
    if name.is_empty() || !name.chars().all(is_path) {
        return None;
    }
    // `x = other` ends it.
    let text = std::str::from_utf8(source.get(from..to)?).ok()?;
    let is_set = |at: usize| {
        let (before, after) = (&text[..at], text[at + name.len()..].trim_start());
        !before.ends_with(is_path)
            && (after.starts_with(":=")
                || after.starts_with('=')
                    && !after.starts_with("==")
                    && !after.starts_with("=>")
                    && !after.starts_with("=~")
                || before.ends_with("for ") && after.starts_with("in "))
    };
    let mut places = text.match_indices(name).map(|(at, _)| at);
    let to = places.find(|at| is_set(*at)).map_or(to, |at| from + at);
    let name = name.to_string();
    Some(Told { name, from, to, ty }).filter(|told| told.from < told.to)
}

/// Whether the test `node` is true in what stands below the statement around it.
pub(crate) fn is_below(source: &[u8], node: Node<'_>) -> bool {
    let mut around = node.up();
    while let Some(of) = around.filter(|of| of.kind() != "if_statement") {
        if of.kind().ends_with("block") {
            return false;
        }
        around = of.up();
    }
    around.is_some_and(|of| {
        let places = places(source, node, true);
        places.iter().any(|(from, _)| *from >= of.end_byte())
    })
}

/// Where the test `node` is known to be true, with `is` false to be not.
fn places(source: &[u8], node: Node<'_>, mut is: bool) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut test = node;
    while let Some(around) = test.up() {
        let kind = around.kind();
        match kind {
            "parenthesized_expression"
            | "parenthesized_statements"
            | "condition_clause"
            | "is_pattern_expression" => {}
            "not_operator" | "negated_pattern" => is = !is,
            "unary_expression" | "unary_op_expression" | "prefix_expression" | "unary" => {
                if !matches!(source.get(around.start_byte()), Some(b'!' | b'n')) {
                    break;
                }
                is = !is;
            }
            "boolean_operator"
            | "binary_expression"
            | "binary"
            | "logical_and_expression"
            | "logical_or_expression" => {
                let is_and = match sign(around) {
                    Some("&&" | "and") => true,
                    Some("||" | "or") => false,
                    _ if kind == "logical_and_expression" => true,
                    _ if kind == "logical_or_expression" => false,
                    _ => break,
                };
                if is_and != is {
                    break;
                }
                found.push((test.end_byte(), around.end_byte()));
            }
            // `[x.area() for x in all if isinstance(x, Box)]`
            "if_clause" => {
                let all = around.up().filter(|_| is);
                found.extend(all.map(|all| (all.start_byte(), all.end_byte())));
                break;
            }
            "when_entry" if is => {
                found.push((test.end_byte(), around.end_byte()));
                break;
            }
            "assert_statement" => {
                let block = around.up().filter(|_| is);
                found.extend(block.map(|block| (around.end_byte(), block.end_byte())));
                break;
            }
            "if_statement"
            | "if_expression"
            | "elif_clause"
            | "elsif"
            | "else_if_clause"
            | "while_statement"
            | "while_expression"
            | "ternary_expression"
            | "conditional_expression"
            | "conditional"
            | "if"
            | "unless"
            | "while"
            | "if_modifier"
            | "unless_modifier" => {
                if kind.starts_with("unless") {
                    is = !is;
                }
                found.extend(branch(source, test, around, is));
                break;
            }
            _ => break,
        }
        test = around;
    }
    found
}

/// The part of `around` that runs if `test` is true, with `is` false if it is
/// not. That may be all that follows.
fn branch(source: &[u8], test: Node<'_>, around: Node<'_>, is: bool) -> Option<(usize, usize)> {
    let range = |node: Node<'_>| (node.start_byte(), node.end_byte());
    let parts = crate::receivers::named(around);
    let at = parts.iter().position(|part| *part == test)?;
    // `x.area() if isinstance(x, Box) else 0`, `x.area if x.is_a?(Box)`
    let (then, other) = match parts.first() {
        Some(first) if at == 1 && parts.len() < 4 => (*first, parts.get(2).copied()),
        _ => {
            let then = around
                .child_by_field_name("consequence")
                .or_else(|| around.child_by_field_name("body"))
                .or_else(|| parts.get(at + 1).copied())?;
            let rest = parts
                .iter()
                .find(|part| part.start_byte() >= then.end_byte());
            (then, rest.copied())
        }
    };
    if is {
        return Some(range(then));
    }
    if let Some(other) = other {
        return Some((other.start_byte(), around.end_byte()));
    }
    let outer = around.up()?;
    if matches!(around.kind(), "elif_clause" | "elsif") {
        return Some((around.end_byte(), outer.end_byte()));
    }
    let is_loop = around.kind().starts_with("while");
    (!is_loop && leaves(source, then)).then(|| (around.end_byte(), outer.end_byte()))
}

/// Whether what follows `node` does not run after it.
fn leaves(source: &[u8], node: Node<'_>) -> bool {
    let kind = node.kind();
    if [
        "return", "raise", "throw", "continue", "break", "next", "jump",
    ]
    .iter()
    .any(|word| kind.starts_with(word))
    {
        return true;
    }
    if kind == "call" {
        return source[node.start_byte()..].starts_with(b"raise");
    }
    let is_around = matches!(
        kind,
        "block"
            | "statement_block"
            | "compound_statement"
            | "then"
            | "expression_statement"
            | "statements"
            | "control_structure_body"
    );
    let last = crate::receivers::named(node).pop().filter(|_| is_around);
    last.is_some_and(|last| leaves(source, last))
}
