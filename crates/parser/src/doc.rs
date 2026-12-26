//! Types that a comment tells: `/** @param Box[] $boxes */` in PHP and
//! `/** @param {Box[]} boxes */` in JavaScript, where the source has none.

use tree_sitter::Node;

use crate::up::Up;

/// Whether a file has such comments at all.
pub(crate) fn is_in(source: &[u8]) -> bool {
    let text = std::str::from_utf8(source).unwrap_or("");
    let tags = ["@param", "@return", "@var", "@type"];
    text.contains("/**") && tags.iter().any(|tag| text.contains(tag))
}

/// The comment that stands before the declaration that `node` is, or is the
/// value of.
pub(crate) fn before(node: Node<'_>) -> Option<Node<'_>> {
    let mut at = node;
    loop {
        let around = at.up();
        let is_value = around.is_some_and(|around| {
            matches!(
                around.kind(),
                "variable_declarator" | "assignment_expression"
            )
        });
        if let Some(before) = at.prev_named_sibling().filter(|_| !is_value) {
            return Some(before).filter(|before| before.kind() == "comment");
        }
        at = around.filter(|around| {
            is_value
                || matches!(
                    around.kind(),
                    "lexical_declaration"
                        | "variable_declaration"
                        | "export_statement"
                        | "expression_statement"
                )
        })?;
    }
}

/// The type after `@tag`, for a parameter the one of `name`.
pub(crate) fn told<'s>(comment: &'s str, tag: &str, name: &str) -> Option<&'s str> {
    let mut all = all(comment, tag);
    let found = all.find(|(_, of)| name.is_empty() || *of == name);
    found.map(|(ty, _)| ty)
}

/// `box` and `Box` of `/** @var Box $box */`.
pub(crate) fn told_with_name<'s>(comment: &'s str, tag: &str) -> Option<(&'s str, &'s str)> {
    let found = all(comment, tag).next();
    found
        .filter(|(_, name)| !name.is_empty())
        .map(|(ty, name)| (name, ty))
}

/// The types after each `@tag`, with the names that follow them.
fn all<'s>(comment: &'s str, tag: &str) -> impl Iterator<Item = (&'s str, &'s str)> {
    let comment = comment.strip_prefix("/**").unwrap_or("");
    let comment = comment.trim_end_matches('/').trim_end_matches('*');
    let tag = format!("@{tag}");
    let places: Vec<_> = comment.match_indices(&tag).collect();
    places.into_iter().filter_map(move |(at, _)| {
        let rest = &comment[at + tag.len()..];
        // `@returns`
        let rest = rest.strip_prefix('s').unwrap_or(rest);
        let line = rest.lines().next()?;
        let line = line
            .strip_prefix(char::is_whitespace)?
            .trim_start_matches(char::is_whitespace);
        let end = end_of_type(line);
        let (ty, rest) = line.split_at(end);
        // JavaScript has the type in braces.
        let braced = ty.strip_prefix('{').and_then(|ty| ty.strip_suffix('}'));
        let ty = braced.unwrap_or(ty);
        let name = rest.split_whitespace().next().unwrap_or("");
        let name = match braced {
            // `@param {Box} [box=none]`
            Some(_) => name.trim_start_matches('['),
            // `@param Box &...$boxes`
            None => name
                .trim_start_matches(['&', '.'])
                .strip_prefix('$')
                .unwrap_or(""),
        };
        let end = name.find(|c: char| !c.is_alphanumeric() && c != '_' && c != '$');
        let name = &name[..end.unwrap_or(name.len())];
        (!ty.is_empty()).then_some((ty, name))
    })
}

/// Where the first blank is that stands in no brackets.
fn end_of_type(line: &str) -> usize {
    let mut depth = 0usize;
    for (at, letter) in line.char_indices() {
        match letter {
            '<' | '[' | '{' | '(' => depth += 1,
            '>' | ']' | '}' | ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 && letter.is_whitespace() => return at,
            _ => {}
        }
    }
    line.len()
}

/// The parts of `text` between the `sign`s that stand in no brackets.
pub(crate) fn parts(text: &str, sign: char) -> Vec<&str> {
    let (mut depth, mut from) = (0usize, 0);
    let mut parts = Vec::new();
    for (at, letter) in text.char_indices() {
        match letter {
            '<' | '[' | '{' | '(' => depth += 1,
            '>' | ']' | '}' | ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 && letter == sign => {
                parts.push(text[from..at].trim());
                from = at + letter.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(text[from..].trim());
    parts.retain(|part| !part.is_empty());
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_comment_tells_types_and_names() {
        let php = "/**\n * @param Box[] $boxes  all of them\n * @param array<string, Box> &$by\n * @return Box|null\n */";
        assert_eq!(told(php, "param", "boxes"), Some("Box[]"));
        assert_eq!(told(php, "param", "by"), Some("array<string, Box>"));
        assert_eq!(told(php, "param", "other"), None);
        assert_eq!(told(php, "return", ""), Some("Box|null"));
        let js = "/** @param {Array.<Box>} [boxes=none] @returns {Promise<Box>} */";
        assert_eq!(told(js, "param", "boxes"), Some("Array.<Box>"));
        assert_eq!(told(js, "return", ""), Some("Promise<Box>"));
        assert_eq!(
            told_with_name("/** @var Box $box */", "var"),
            Some(("box", "Box"))
        );
        assert_eq!(told_with_name("/** @var Box */", "var"), None);
        assert_eq!(told("// @var Box", "var", ""), None);
    }

    #[test]
    fn parts_are_those_outside_of_brackets() {
        assert_eq!(parts("a, b<c, d>, e", ','), ["a", "b<c, d>", "e"]);
        assert_eq!(parts("", ','), Vec::<&str>::new());
    }
}
