//! Searches the lines of source files for a pattern, as `grep -E` and `grep -F`
//! read it, without needing a `grep` on the machine.

use super::{query_progress, source_text, Error, Result};
use greppy_search::CodeHit;
use std::path::Path;

/// The matching lines of `paths` under `root`, in that order. Files that are
/// gone or no text are passed over.
pub(crate) fn lines(
    query: &str,
    root: &Path,
    paths: &[String],
    fixed: bool,
    ignore_case: bool,
    progress: Option<&query_progress::LocalQueryProgress>,
) -> Result<Vec<CodeHit>> {
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let expression = if fixed {
        regex::escape(query)
    } else {
        match translated(query) {
            Some(expression) => expression,
            None => return with_grep(query, root, paths, ignore_case),
        }
    };
    let pattern = regex::RegexBuilder::new(&expression)
        .case_insensitive(ignore_case)
        .multi_line(true)
        .crlf(true)
        .build()
        .map_err(|error| Error::Invalid(format!("not a regular expression: {error}")))?;
    let mut hits = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        if let Some(progress) = progress.filter(|_| index % 128 == 0) {
            progress.completed(index);
        }
        let Ok(bytes) = std::fs::read(root.join(path)) else {
            continue;
        };
        let Ok(text) = source_text::decode_text(bytes) else {
            continue;
        };
        // Whatever matches in one line matches in the whole as well.
        if !pattern.is_match(&text) {
            continue;
        }
        for (index, line) in text.lines().enumerate() {
            if pattern.is_match(line) {
                hits.push(CodeHit {
                    location: format!("{path}:{}", index + 1),
                    snippet: line.to_owned(),
                    rank: 0.0,
                });
            }
        }
    }
    if let Some(progress) = progress {
        progress.completed(paths.len());
    }
    Ok(hits)
}

/// `query` as the regex crate reads it. What only one of the two knows keeps
/// its meaning: `foo {` and `[[]` of grep, `\d` and `(?:…)` of the other.
/// Nothing for a back reference, which this engine does not have.
fn translated(query: &str) -> Option<String> {
    let mut out = String::with_capacity(query.len() + 8);
    let mut rest = query.chars().peekable();
    let mut repeatable = false;
    while let Some(c) = rest.next() {
        let after_an_atom = std::mem::replace(&mut repeatable, true);
        match c {
            '\\' => match rest.next() {
                Some('1'..='9') => return None,
                Some('<') => out.push_str(r"\b{start}"),
                Some('>') => out.push_str(r"\b{end}"),
                // The text here is one line.
                Some('`' | 'A') => out.push('^'),
                Some('\'' | 'z') => out.push('$'),
                Some(c) if c.is_ascii_alphabetic() && !"wWsSbBdDnrtfvaxuUpP".contains(c) => {
                    out.push(c);
                }
                Some(c) if !c.is_ascii() => out.push(c),
                Some(c) => out.extend(['\\', c]),
                None => out.push('\\'),
            },
            '[' => bracket(&mut rest, &mut out),
            '{' => match interval(&mut rest).filter(|_| after_an_atom) {
                Some(interval) => out.push_str(&interval),
                None => out.push_str(r"\{"),
            },
            '}' => out.push_str(r"\}"),
            '*' | '+' if !after_an_atom => repeatable = false,
            '(' | '|' | '^' => {
                out.push(c);
                repeatable = false;
                // `(?:` and the like
                if c == '(' && rest.peek() == Some(&'?') {
                    out.extend(rest.next());
                }
            }
            _ => out.push(c),
        }
    }
    Some(out)
}

/// `{2}`, `{2,}`, `{,3}` or `{2,3}` after its opening brace; reads nothing else.
fn interval(rest: &mut std::iter::Peekable<std::str::Chars>) -> Option<String> {
    let inside: String = rest.clone().take_while(|c| *c != '}').collect();
    let (from, to) = inside.split_once(',').unwrap_or((&inside, "0"));
    let is_number = |text: &str| text.chars().all(|c| c.is_ascii_digit());
    let is_closed = rest.clone().nth(inside.chars().count()) == Some('}');
    if !is_closed || !is_number(from) || !is_number(to) || inside.is_empty() || inside == "," {
        return None;
    }
    rest.nth(inside.chars().count());
    let zero = if from.is_empty() { "0" } else { "" };
    Some(format!("{{{zero}{inside}}}"))
}

/// The rest of `[…]`. In it `[`, `&&`, `~~` and `--` are plain characters.
fn bracket(rest: &mut std::iter::Peekable<std::str::Chars>, out: &mut String) {
    out.push('[');
    if rest.peek() == Some(&'^') {
        out.extend(rest.next());
    }
    if rest.peek() == Some(&']') {
        rest.next();
        out.push_str(r"\]");
    }
    let mut before = None;
    while let Some(c) = rest.next() {
        match c {
            ']' => {
                out.push(']');
                return;
            }
            '[' if rest.peek() == Some(&':') => {
                out.push('[');
                for c in rest.by_ref() {
                    out.push(c);
                    if c == ']' {
                        break;
                    }
                }
            }
            '[' => out.push_str(r"\["),
            '\\' => {
                out.push('\\');
                out.push(rest.next().unwrap_or('\\'));
            }
            '&' | '~' | '-' if before == Some(c) => out.extend(['\\', c]),
            _ => out.push(c),
        }
        before = Some(c);
    }
}

/// For a back reference, where a `grep` is installed.
fn with_grep(
    query: &str,
    root: &Path,
    paths: &[String],
    ignore_case: bool,
) -> Result<Vec<CodeHit>> {
    let mut hits = Vec::new();
    for chunk in paths.chunks(128) {
        let output = std::process::Command::new("grep")
            .arg(if ignore_case { "-HnIsEi" } else { "-HnIsE" })
            .args(["--", query])
            .args(chunk)
            .current_dir(root)
            .output()
            .map_err(|_| {
                Error::Invalid("back references like \\1 need `grep`, which is not here".into())
            })?;
        let failed = !matches!(output.status.code(), Some(0 | 1));
        if failed && !output.stderr.is_empty() {
            let why = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(Error::Invalid(why));
        }
        let said = source_text::decode(output.stdout);
        hits.extend(said.lines().filter_map(|line| {
            let (file, rest) = line.split_once(':')?;
            let (number, content) = rest.split_once(':')?;
            Some(CodeHit {
                location: format!("{file}:{number}"),
                snippet: content.to_owned(),
                rank: 0.0,
            })
        }));
    }
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "fn main() {\n  let x = a[0];\nfoo foo\nfoobar\nA&&B\nx{2}\naa\n\
        tab\there\n]\n-- end\n*star\n(paren)\nGR\u{d6}SSE\ncall(1, 2)\n\n";

    fn found(query: &str, fixed: bool, ignore_case: bool) -> Vec<String> {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), TEXT).unwrap();
        lines(
            query,
            root.path(),
            &["a.txt".into()],
            fixed,
            ignore_case,
            None,
        )
        .unwrap()
        .into_iter()
        .map(|hit| hit.location.replace("a.txt:", ""))
        .collect()
    }

    /// Asks the real `grep` the same, where it knows the pattern.
    #[test]
    #[cfg(target_os = "linux")]
    fn patterns_match_what_grep_matches() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), TEXT).unwrap();
        for query in [
            r"fn main\(\) {",
            "main.*{$",
            r"\<foo\>",
            r"foo\>",
            r"\bfoo\b",
            "^foo",
            "foo$",
            "[[]",
            "[]]",
            "[^]a-z ]",
            "[]a]{2}",
            "a{2}",
            "a{2,}",
            "^a{,2}$",
            "x{a",
            r"x\{2\}",
            "[&&]",
            "--",
            "[+--]",
            "[[:upper:]]+",
            "[[:space:]]$|^[[:digit:]]",
            r"\(paren\)",
            "(foo|aa)+$",
            "^$",
            "*star",
            r"\*star",
            r"call\([0-9], [0-9]\)",
            r"(foo) \1",
            r"\w+\[",
            r"end\'",
        ] {
            for ignore_case in [false, true] {
                let output = std::process::Command::new("grep")
                    .arg(if ignore_case { "-nEi" } else { "-nE" })
                    .args(["--", query, "a.txt"])
                    .env("LC_ALL", "C.UTF-8")
                    .current_dir(root.path())
                    .output()
                    .unwrap();
                let expected: Vec<String> = String::from_utf8(output.stdout)
                    .unwrap()
                    .lines()
                    .map(|line| line.split(':').next().unwrap().to_owned())
                    .collect();
                assert_eq!(
                    found(query, false, ignore_case),
                    expected,
                    "{query} {ignore_case}"
                );
            }
        }
    }

    #[test]
    fn more_than_grep_knows_and_plain_text() {
        assert_eq!(found(r"call\(\d, \d\)", false, false), ["14"]);
        assert_eq!(found(r"(?i)FOOBAR", false, false), ["4"]);
        assert_eq!(found(r"foo(?:bar)", false, false), ["4"]);
        assert_eq!(found(r"[\d]\]", false, false), ["2"]);
        assert_eq!(found("größe", false, true), Vec::<String>::new());
        assert_eq!(found("grÖsse", false, true), ["13"]);
        assert_eq!(found("a[0]", true, false), ["2"]);
        assert_eq!(found("FN MAIN() {", true, true), ["1"]);
        assert_eq!(found(r"foobar\z|\Aaa", false, false), ["4", "7"]);
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("w.txt"), "one\r\ntwo\r\n").unwrap();
        let hits = lines("two$", root.path(), &["w.txt".into()], false, false, None).unwrap();
        assert_eq!(
            (hits[0].location.as_str(), hits[0].snippet.as_str()),
            ("w.txt:2", "two")
        );
        let wrong = lines("func (", Path::new("/"), &["x".into()], false, false, None);
        assert!(matches!(wrong, Err(Error::Invalid(_))));
    }
}
