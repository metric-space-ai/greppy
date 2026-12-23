//! Which paths a command was asked about.

/// How the callers here pass on a path that is already relative to the top.
pub const TOP_LITERAL: &str = ":(top,literal)";

/// Path arguments of a command. Empty means every path.
#[derive(Default)]
pub struct Pathspecs {
    include: Vec<Pattern>,
    exclude: Vec<Pattern>,
}

struct Pattern {
    /// Relative to the top of the work tree, `/` as separator.
    text: Vec<u8>,
    kind: Kind,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Literal,
    /// `*` matches `/`, as in a plain path argument.
    Loose,
    /// `:(glob)`: `*` stays within one directory, `**/` spans several.
    Glob,
}

impl Pathspecs {
    /// `prefix` is the current directory inside the work tree, `""` or `dir/`.
    pub fn new(args: &[String], prefix: &str, literal: bool) -> Self {
        let mut specs = Self::default();
        for arg in args {
            let mut text = arg.as_str();
            let mut kind = if literal { Kind::Literal } else { Kind::Loose };
            let (mut exclude, mut top) = (false, false);
            if let Some(rest) = text.strip_prefix(TOP_LITERAL) {
                (text, kind, top) = (rest, Kind::Literal, true);
            } else if !literal {
                if let Some((magic, rest)) = text
                    .strip_prefix(":(")
                    .and_then(|rest| rest.split_once(')'))
                {
                    text = rest;
                    for word in magic.split(',') {
                        match word {
                            "glob" => kind = Kind::Glob,
                            "literal" => kind = Kind::Literal,
                            "exclude" => exclude = true,
                            "top" => top = true,
                            _ => {}
                        }
                    }
                } else if let Some(rest) = text.strip_prefix(":!").or(text.strip_prefix(":^")) {
                    (text, exclude) = (rest, true);
                } else if let Some(rest) = text.strip_prefix(":/") {
                    (text, top) = (rest, true);
                }
            }
            if kind == Kind::Loose && !text.contains(['*', '?', '[', '\\']) {
                kind = Kind::Literal;
            }
            let pattern = Pattern {
                text: resolve(if top { "" } else { prefix }, text).into_bytes(),
                kind,
            };
            if exclude {
                specs.exclude.push(pattern);
            } else {
                specs.include.push(pattern);
            }
        }
        specs
    }

    pub fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }

    pub fn matches(&self, path: &[u8]) -> bool {
        (self.include.is_empty() || self.include.iter().any(|pattern| pattern.matches(path)))
            && !self.exclude.iter().any(|pattern| pattern.matches(path))
    }

    /// Whether something below `directory` (without trailing slash) can match.
    pub fn reaches_into(&self, directory: &[u8]) -> bool {
        self.include.is_empty()
            || self.include.iter().any(|pattern| {
                pattern.kind != Kind::Literal
                    || pattern.matches(directory)
                    || is_below(&pattern.text, directory)
            })
    }

    /// The paths, when each argument names exactly one.
    pub fn literal_paths(&self) -> Option<Vec<&[u8]>> {
        (self.exclude.is_empty() && !self.include.is_empty())
            .then(|| {
                self.include
                    .iter()
                    .map(|pattern| (pattern.kind == Kind::Literal).then_some(&pattern.text[..]))
                    .collect()
            })
            .flatten()
    }
}

impl Pattern {
    fn matches(&self, path: &[u8]) -> bool {
        let path = path.strip_suffix(b"/").unwrap_or(path);
        self.text.is_empty()
            || path == self.text
            || is_below(path, &self.text)
            || (self.kind != Kind::Literal && wildcard(&self.text, path, self.kind == Kind::Glob))
    }
}

fn is_below(path: &[u8], directory: &[u8]) -> bool {
    path.strip_prefix(directory)
        .is_some_and(|rest| rest.starts_with(b"/"))
}

/// Join and drop `.` and `..`.
pub fn resolve(prefix: &str, text: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in prefix.split('/').chain(text.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// Shell-style match of the whole path. With `within`, `*` and `?` stop at `/`.
fn wildcard(pattern: &[u8], path: &[u8], within: bool) -> bool {
    let Some((&first, rest)) = pattern.split_first() else {
        return path.is_empty();
    };
    match first {
        b'*' => {
            if within && rest.starts_with(b"*/") {
                // `**/` also matches no directory at all.
                let rest = &rest[2..];
                return wildcard(rest, path, within)
                    || path.iter().enumerate().any(|(at, byte)| {
                        *byte == b'/' && wildcard(rest, &path[at + 1..], within)
                    });
            }
            let (rest, within_star) = match rest.strip_prefix(b"*") {
                Some(rest) => (rest, false),
                None => (rest, within),
            };
            (0..=path.len())
                .take_while(|end| !within_star || !path[..*end].contains(&b'/'))
                .any(|end| wildcard(rest, &path[end..], within))
        }
        b'?' => path
            .split_first()
            .is_some_and(|(byte, path)| (!within || *byte != b'/') && wildcard(rest, path, within)),
        b'[' => {
            let Some((&byte, path)) = path.split_first() else {
                return false;
            };
            match class(rest, byte) {
                Some((hit, rest)) => hit && wildcard(rest, path, within),
                None => byte == b'[' && wildcard(rest, path, within),
            }
        }
        b'\\' if !rest.is_empty() => {
            path.first() == Some(&rest[0]) && wildcard(&rest[1..], &path[1..], within)
        }
        byte => path.first() == Some(&byte) && wildcard(rest, &path[1..], within),
    }
}

/// `[abc]`, `[a-z]`, `[!x]` after the opening bracket: hit, and what follows.
fn class(pattern: &[u8], byte: u8) -> Option<(bool, &[u8])> {
    let negated = matches!(pattern.first(), Some(b'!' | b'^'));
    let body = &pattern[usize::from(negated)..];
    // A `]` in first position is a member.
    let end = 1 + body.get(1..)?.iter().position(|byte| *byte == b']')?;
    let (members, mut at, mut hit) = (&body[..end], 0, false);
    while at < members.len() {
        if members.get(at + 1) == Some(&b'-') && at + 2 < members.len() {
            hit |= (members[at]..=members[at + 2]).contains(&byte);
            at += 3;
        } else {
            hit |= members[at] == byte;
            at += 1;
        }
    }
    Some((hit != negated, &body[end + 1..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(spec: &str, path: &str) -> bool {
        Pathspecs::new(&[spec.to_owned()], "", false).matches(path.as_bytes())
    }

    #[test]
    fn plain_arguments_name_files_directories_and_patterns() {
        assert!(hit("src", "src/a/b.rs") && hit("src/", "src/a") && hit(".", "any/thing"));
        assert!(!hit("src", "srcs/a"));
        assert!(hit("*.rs", "src/a.rs") && hit("s?c/[a-c].rs", "src/b.rs"));
        assert!(!hit("[!a-c].rs", "b.rs"));
        assert!(hit(":(glob)**/.gitattributes", ".gitattributes"));
        assert!(hit(":(glob)**/.gitattributes", "a/b/.gitattributes"));
        assert!(!hit(":(glob)*.rs", "src/a.rs"));
        // An odd file name still names itself.
        assert!(hit("app/[id]/page.tsx", "app/[id]/page.tsx"));
        assert!(hit(":(literal)a*b", "a*b") && !hit(":(literal)a*b", "axb"));
    }

    #[test]
    fn arguments_are_relative_to_the_current_directory() {
        let specs = Pathspecs::new(&["../x.rs".into(), ":!x.rs/y".into()], "a/b/", false);
        assert!(specs.matches(b"a/x.rs") && !specs.matches(b"x.rs"));
        assert!(specs.reaches_into(b"a") && !specs.reaches_into(b"b"));
    }
}
