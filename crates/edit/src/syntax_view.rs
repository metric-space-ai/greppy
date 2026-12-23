//! Valid source that the bundled grammars do not know, rewritten for the
//! syntax check only: every view has the length and the lines of the original,
//! and it is asked for only after the original failed to parse.

use std::borrow::Cow;

use greppy_parser::Language;

/// Whether the grammar of `language` is good enough to refuse an edit.
///
/// Measured on files that are in use: these grammars reject between a tenth
/// and three quarters of them, because the language has dialects (SQL, make),
/// a preprocessor (GLSL) or a syntax that commands define (Tcl, Scheme).
pub fn refuses_edits(language: Language) -> bool {
    !matches!(
        language.name(),
        "sql"
            | "make"
            | "powershell"
            | "tcl"
            | "scheme"
            | "glsl"
            | "groovy"
            | "d"
            | "verilog"
            | "systemverilog"
    )
}

/// The view for the check, or the source itself where nothing is known.
pub(crate) fn view(language: Language, source: &[u8]) -> Cow<'_, [u8]> {
    let rewrite = match language.name() {
        "css" => css,
        "javascript" | "typescript" | "tsx" => script,
        "rust" => rust,
        "bash" => bash,
        _ => return Cow::Borrowed(source),
    };
    if greppy_parser::parse(language, source).is_ok_and(|tree| !tree.root_node().has_error()) {
        return Cow::Borrowed(source);
    }
    let mut view = source.to_vec();
    rewrite(source, &mut view);
    Cow::Owned(view)
}

fn blank(view: &mut [u8], start: usize, end: usize) {
    for byte in &mut view[start..end] {
        if !matches!(*byte, b'\n' | b'\r') {
            *byte = b' ';
        }
    }
}

/// Write `text` at `start` and blanks up to `end`, if it fits on one line.
fn put(view: &mut [u8], start: usize, end: usize, text: &[u8]) -> bool {
    if end - start < text.len() || view[start..start + text.len()].contains(&b'\n') {
        return false;
    }
    blank(view, start, end);
    view[start..start + text.len()].copy_from_slice(text);
    true
}

fn is_name(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || byte >= 0x80
}

fn skip_space(source: &[u8], mut at: usize) -> usize {
    while source.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    at
}

fn name_end(source: &[u8], mut at: usize) -> usize {
    while source.get(at).copied().is_some_and(is_name) {
        at += 1;
    }
    at
}

/// The end of the comment or string that starts at `at`.
fn skip_text(source: &[u8], at: usize, line_comments: bool) -> Option<usize> {
    let rest = &source[at..];
    if rest.starts_with(b"/*") {
        let end = rest[2..].windows(2).position(|two| two == b"*/");
        return Some(end.map_or(source.len(), |end| at + end + 4));
    }
    if line_comments && rest.starts_with(b"//") {
        let end = rest.iter().position(|byte| *byte == b'\n');
        return Some(end.map_or(source.len(), |end| at + end));
    }
    if matches!(rest.first(), Some(b'"' | b'\'')) {
        let mut end = at + 1;
        while end < source.len() && source[end] != rest[0] && source[end] != b'\n' {
            end += 1 + usize::from(source[end] == b'\\');
        }
        return Some((end + 1).min(source.len()));
    }
    None
}

/// The position behind the bracket that closes the one at `open`.
fn bracket_end(source: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut at = open;
    while at < source.len() {
        if let Some(end) = skip_text(source, at, false) {
            at = end;
            continue;
        }
        match source[at] {
            b'(' | b'{' | b'[' => depth += 1,
            b')' | b'}' | b']' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(at + 1);
                }
            }
            _ => {}
        }
        at += 1;
    }
    None
}

fn css(source: &[u8], view: &mut [u8]) {
    let mut at = 0;
    // The last byte that is neither space nor comment.
    let mut last = b'{';
    let mut depth = 0usize;
    while at < source.len() {
        if source[at].is_ascii_whitespace() {
            at += 1;
            continue;
        }
        if let Some(end) = skip_text(source, at, false) {
            if !source[at..].starts_with(b"/*") {
                last = b'"';
                // `[href$=".pdf" i]`
                let flag = skip_space(source, end);
                if matches!(source.get(flag), Some(b'i' | b's' | b'I' | b'S'))
                    && source.get(skip_space(source, flag + 1)) == Some(&b']')
                {
                    blank(view, flag, flag + 1);
                }
            }
            at = end;
            continue;
        }
        if source[at] == b'(' {
            function(source, view, at);
        }
        let begins = matches!(last, b'{' | b'}' | b';');
        last = source[at];
        match source[at] {
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            b';' if begins && depth > 0 => blank(view, at, at + 1),
            // `> .child {`, a nested rule that starts with its combinator.
            b'>' | b'+' | b'~' if begins && depth > 0 => {
                blank(view, at, at + 1);
                last = b';';
            }
            // `.md\:flex`
            b'\\' if source.get(at + 1).is_some_and(u8::is_ascii_graphic) => {
                view[at..at + 2].fill(b'x');
                at += 1;
            }
            // `*zoom: 1`
            b'*' if begins
                && depth > 0
                && source.get(at + 1).is_some_and(u8::is_ascii_alphabetic)
                && source[name_end(source, at + 1)..].starts_with(b":") =>
            {
                blank(view, at, at + 1);
            }
            b'-' if begins && source[at..].starts_with(b"--") => {
                at = custom_property(source, view, at);
                last = b'-';
                continue;
            }
            b'@' if begins => {
                at = at_rule(source, view, at);
                last = b'@';
                continue;
            }
            // `.dark &`
            b'&' if !begins => view[at] = b'a',
            // `shade(@theme_bg_color, 0.99)`
            b'@' if depth > 0 => blank(view, at, at + 1),
            _ => {}
        }
        at += 1;
    }
}

/// `url(./a.png)` and `var(--x,)`.
fn function(source: &[u8], view: &mut [u8], open: usize) {
    let Some(end) = bracket_end(source, open) else {
        return;
    };
    let inside = &source[open + 1..end - 1];
    if source[..open].ends_with(b"url") {
        let plain = |byte: &u8| byte.is_ascii_graphic() && !matches!(byte, b'"' | b'\'' | b'(');
        if !inside.is_empty() && inside.iter().all(plain) {
            view[open + 1..end - 1].fill(b'x');
        }
    } else if source[..open].ends_with(b"var") {
        let value = inside.trim_ascii_end();
        if value.starts_with(b"--") && value.ends_with(b",") {
            blank(view, open + value.len(), open + 1 + value.len());
        }
    }
}

/// `--x:;` and `--x: {…}`: a custom property takes any balanced value.
fn custom_property(source: &[u8], view: &mut [u8], start: usize) -> usize {
    let mut colon = start;
    while let Some(byte) = source.get(colon) {
        if *byte == b'\\' && source.get(colon + 1).is_some_and(u8::is_ascii_graphic) {
            view[colon..colon + 2].fill(b'x');
            colon += 1;
        } else if !is_name(*byte) && *byte != b'-' {
            break;
        }
        colon += 1;
    }
    let colon = skip_space(source, colon);
    if source.get(colon) != Some(&b':') {
        return start + 2;
    }
    let value = skip_space(source, colon + 1);
    match source.get(value) {
        Some(b';') => blank(view, start, value + 1),
        Some(b'}') => blank(view, start, value),
        Some(b'{') => {
            let Some(end) = bracket_end(source, value) else {
                return value;
            };
            if matches!(source.get(skip_space(source, end)), Some(b';' | b'}')) {
                put(view, value, end, b"1");
                return end;
            }
        }
        _ => {}
    }
    value
}

fn at_rule(source: &[u8], view: &mut [u8], start: usize) -> usize {
    let mut name = start + 1;
    while source
        .get(name)
        .is_some_and(|byte| is_name(*byte) || *byte == b'-')
    {
        name += 1;
    }
    let mut end = name;
    while end < source.len() && !matches!(source[end], b';' | b'{' | b'}') {
        if let Some(text) = skip_text(source, end, false) {
            end = text;
        } else if source[end] == b'(' {
            match bracket_end(source, end) {
                Some(close) => end = close,
                None => return name,
            }
        } else if matches!(source[end], b')' | b']') {
            return name;
        } else {
            end += 1;
        }
    }
    let first = skip_space(source, name);
    match &source[start + 1..name] {
        b"media" | b"container" | b"custom-media" => {
            for open in (name..end).filter(|at| source[*at] == b'(') {
                let close = bracket_end(source, open);
                if let Some(close) = close.filter(|close| is_range(&source[open + 1..*close - 1])) {
                    put(view, open + 1, close - 1, b"a:1");
                }
            }
        }
        b"page" => blank(view, name, end),
        // `@layer theme.dark {`
        b"layer" => {
            for at in (name..end).filter(|at| source[*at] == b'.') {
                view[at] = b'x';
            }
        }
        b"import" => {
            let address = match source.get(first) {
                Some(b'"' | b'\'') => skip_text(source, first, false),
                _ => (first..end)
                    .find(|at| source[*at] == b'(')
                    .and_then(|open| bracket_end(source, open)),
            };
            if let Some(address) = address.filter(|address| *address <= end) {
                blank(view, address, end);
            }
        }
        b"charset" | b"namespace" | b"property" | b"supports" | b"keyframes" | b"font-face"
        | b"scope" => {}
        // A statement of a tool: `@custom-variant dark (&:where(.dark *));`
        _ if source.get(end) == Some(&b';') && first < end => {
            put(view, first, end, b"a");
        }
        _ => {}
    }
    end
}

/// `400px <= width <= 700px`
fn is_range(condition: &[u8]) -> bool {
    let mut operands = vec![false];
    let mut at = 0;
    while at < condition.len() {
        match condition[at] {
            b'<' | b'>' | b'=' => {
                at += usize::from(condition[at] != b'=' && condition.get(at + 1) == Some(&b'='));
                operands.push(false);
            }
            b':' | b';' | b'{' | b'}' | b'"' | b'\'' => return false,
            byte if !byte.is_ascii_whitespace() => *operands.last_mut().unwrap() = true,
            _ => {}
        }
        at += 1;
    }
    matches!(operands.len(), 2 | 3) && operands.iter().all(|operand| *operand)
}

/// JavaScript and TypeScript.
fn script(source: &[u8], view: &mut [u8]) {
    let mut at = 0;
    while at < source.len() {
        if let Some(end) = skip_text(source, at, true) {
            at = end;
            continue;
        }
        if !is_name(source[at]) {
            at += 1;
            continue;
        }
        let end = name_end(source, at);
        let word = &source[at..end];
        let next = skip_space(source, end);
        if (word == b"import" || word == b"export") && (at == 0 || source[at - 1] != b'.') {
            let mut open = next;
            // `import React, { … }`, `import type { … }`, `import defer * as x`
            if let Some(end) = import_type(source, next).filter(|_| word == b"import") {
                view[at..end].fill(b'x');
                at = end;
                continue;
            }
            if source[open..].starts_with(b"defer") && word == b"import" {
                let star = skip_space(source, open + 5);
                if source.get(star) == Some(&b'*') {
                    blank(view, open, open + 5);
                }
            }
            while source
                .get(open)
                .is_some_and(|byte| is_name(*byte) || *byte == b',' || byte.is_ascii_whitespace())
            {
                open += 1;
            }
            let close = (source.get(open) == Some(&b'{'))
                .then(|| bracket_end(source, open))
                .flatten();
            if let Some(close) = close {
                specifiers(source, view, open + 1, close - 1, word == b"import");
                at = close;
                continue;
            }
        } else if word == b"accessor"
            && source.get(next).copied().is_some_and(is_name)
            && source[end..next].iter().all(|byte| *byte != b'\n')
        {
            blank(view, at, end);
        } else if matches!(word, b"interface" | b"type" | b"class") {
            let open = name_end(source, next);
            if open > next && source.get(open) == Some(&b'<') {
                variance(source, view, open);
            }
        }
        at = end;
    }
}

/// The end of `("module")` in `import("module").Name<string>`.
fn import_type(source: &[u8], open: usize) -> Option<usize> {
    if source.get(open) != Some(&b'(') {
        return None;
    }
    let text = skip_space(source, open + 1);
    let end = skip_space(source, skip_text(source, text, true)?);
    let name = end + 2;
    let generic = source.get(name_end(source, name.min(source.len()))) == Some(&b'<');
    (source[end..].starts_with(b").") && !source[open..end].contains(&b'\n') && generic)
        .then_some(end + 1)
}

/// `interface Store<in out T>`: `in` and `out` before a parameter.
fn variance(source: &[u8], view: &mut [u8], open: usize) {
    let mut depth = 0usize;
    let mut begins = false;
    let mut at = open;
    while at < source.len() && !matches!(source[at], b'{' | b'}' | b';' | b'(') {
        match source[at] {
            b'<' => depth += 1,
            b'>' if depth <= 1 => return,
            b'>' => depth -= 1,
            byte if is_name(byte) => {
                let end = name_end(source, at);
                let more = source.get(skip_space(source, end)).copied();
                let marks = begins && more.is_some_and(is_name);
                if marks && matches!(&source[at..end], b"in" | b"out") {
                    blank(view, at, end);
                } else {
                    begins = false;
                }
                at = end;
                continue;
            }
            _ => {}
        }
        if !source[at].is_ascii_whitespace() {
            begins = depth == 1 && matches!(source[at], b'<' | b',');
        }
        at += 1;
    }
}

const RESERVED: &[&[u8]] = &[
    b"break",
    b"case",
    b"catch",
    b"class",
    b"const",
    b"continue",
    b"debugger",
    b"delete",
    b"do",
    b"else",
    b"enum",
    b"export",
    b"extends",
    b"false",
    b"finally",
    b"for",
    b"function",
    b"if",
    b"import",
    b"in",
    b"instanceof",
    b"new",
    b"null",
    b"return",
    b"super",
    b"switch",
    b"this",
    b"throw",
    b"true",
    b"try",
    b"typeof",
    b"var",
    b"void",
    b"while",
    b"with",
    b"yield",
    b"let",
    b"static",
];

/// Every word names an export: `import { catch as c }`, `export { a as in }`.
/// What the module itself calls it stays as it is, and stays checked.
fn specifiers(source: &[u8], view: &mut [u8], start: usize, end: usize, import: bool) {
    let from = source[skip_space(source, end + 1).min(source.len())..].starts_with(b"from");
    let mut at = start;
    let mut renamed = false;
    while at < end {
        if let Some(text) = skip_text(source, at, true) {
            at = text;
            continue;
        }
        if !is_name(source[at]) {
            renamed &= source[at] != b',';
            at += 1;
            continue;
        }
        let stop = name_end(source, at);
        let word = &source[at..stop];
        if word == b"as" && !renamed {
            renamed = true;
        } else if RESERVED.contains(&word) {
            let before_as = {
                let next = skip_space(source, stop);
                source[next..].starts_with(b"as") && !is_name(source[(next + 2).min(end)])
            };
            let names_export = match (import, renamed) {
                (true, renamed) => !renamed && before_as,
                (false, true) => true,
                (false, false) => from,
            };
            if names_export {
                view[at..stop].fill(b'x');
            }
        }
        at = stop;
    }
}

fn rust(source: &[u8], view: &mut [u8]) {
    // The end of the `extern "C" { … }` block around the position.
    let mut foreign = 0;
    let mut at = 0;
    while at < source.len() {
        // A quote alone begins a lifetime as well.
        let text = (source[at] != b'\'').then(|| skip_text(source, at, true));
        if let Some(end) = text.flatten() {
            at = end;
            continue;
        }
        if !is_name(source[at]) {
            at += 1;
            continue;
        }
        let end = name_end(source, at);
        let next = skip_space(source, end);
        match &source[at..end] {
            b"extern" => {
                let abi = match source.get(next) {
                    Some(b'"') => skip_text(source, next, false).unwrap_or(next),
                    _ => next,
                };
                let open = skip_space(source, abi);
                if source.get(open) == Some(&b'{') {
                    foreign = bracket_end(source, open).unwrap_or(0);
                    at = open + 1;
                    continue;
                }
            }
            // `type Opaque;` declares a foreign type.
            b"type" if at < foreign => {
                let name = name_end(source, next);
                if name > next && source.get(skip_space(source, name)) == Some(&b';') {
                    view[at..end].copy_from_slice(b"use ");
                }
            }
            b"safe"
                if at < foreign
                    && (source[next..].starts_with(b"fn ")
                        || source[next..].starts_with(b"static ")) =>
            {
                blank(view, at, end);
            }
            _ => {}
        }
        at = end;
    }
}

/// `${detail:+ ($detail)}` and `${bar:i++%${#bar}:1}`: any text may stand in an
/// expansion. A command in it stays, and stays checked.
fn bash(source: &[u8], view: &mut [u8]) {
    let mut at = 0;
    while at + 1 < source.len() {
        if source[at] == b'\\' {
            at += 2;
            continue;
        }
        if !source[at..].starts_with(b"${") {
            at += 1;
            continue;
        }
        let mut depth = 0usize;
        let mut end = at + 1;
        let closed = loop {
            match source.get(end) {
                None | Some(b'\n' | b'"' | b'\'' | b'`' | b'\\') => break false,
                Some(b'$') if source.get(end + 1) == Some(&b'(') => break false,
                Some(b'{') => depth += 1,
                Some(b'}') => {
                    depth -= 1;
                    if depth == 0 {
                        break true;
                    }
                }
                _ => {}
            }
            end += 1;
        };
        let name = name_end(source, at + 2);
        if closed && name > at + 2 && source[name] == b':' {
            view[at + 1..=end].fill(b'x');
            at = end + 1;
        } else {
            at += 2;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::txn::syntax_counts;

    fn failures(file: &str, source: &str) -> usize {
        let language = greppy_parser::language_for_path(std::path::Path::new(file));
        let counts = syntax_counts(language, source.as_bytes()).unwrap();
        counts.errors + counts.missing
    }

    #[test]
    fn valid_source_the_grammars_do_not_know_is_accepted() {
        for (file, source) in [
            ("a.css", "@media (400px <= width <= 700px) { a { color: red } }"),
            ("a.css", "@container (width<=760px){a{color:red}}"),
            ("a.css", "@container card (inline-size > 30em) { a { color: red } }"),
            ("a.css", ".a { color: red; @media (width > 1px) { color: blue } }"),
            ("a.css", ".a { &:hover { color: red } .b & { top: 0 } > .c { color: green } + .d { top: 0 } }"),
            ("a.css", ":root{--empty:;--json:{a:b};--x: {};--y:1px solid}"),
            ("a.css", "@import url(\"theme.css\") layer(theme) supports(display: grid) screen;\na{top:0}"),
            ("a.css", "@custom-variant dark (&:where(.dark, .dark *));\na{top:0}"),
            ("a.css", "a[href^='http' i],a[data-x]{color:red;;}\n@page :first{margin:1in}"),
            ("a.css", "a{*zoom:1;_height:1px}"),
            ("a.css", ":root{--a\\.b: rgba(1, 2, 3, .8);--c:var(--a,)}\n@layer rdg.Cell{.md\\:x{top:0}}"),
            ("a.css", "a{b:url(./a.png);c:url(data:image/svg+xml;charset=utf8,%3Csvg)}"),
            ("gtk.css", "@define-color fg #fcfcfc;\na{color:shade(@fg, 0.99)}"),
            ("a.mjs", "import { in as ii, catch as c } from \"x\";\nexport { a as catch, b as default } from \"x\";"),
            ("a.js", "const a = 1; export { a as in };"),
            ("a.ts", "class A { static accessor z = 1 }\ninterface J<in out T, out K extends in_> { a: T }\ntype I = import(\"x\").Y<string>;"),
            ("a.rs", "#[wasm_bindgen]\nextern \"C\" {\n    #[wasm_bindgen(extends = Object)]\n    pub type Event;\n    safe fn g();\n}"),
            ("a.sh", "#!/bin/bash\nprintf '%s' \"${detail:+ ($detail)}\" >&2\necho \"${sp:i++%${#sp}:1}\""),
        ] {
            assert_eq!(failures(file, source), 0, "{file}: {source}");
        }
    }

    #[test]
    fn broken_source_is_still_refused() {
        for (file, source) in [
            ("a.css", "@media (width >= ) { a { color: red } }"),
            ("a.css", "@media (width >= 600px { a { color: red } }"),
            ("a.css", "@container (width<=760px){a{color:red}"),
            ("a.css", ".a { > .c { color: green } "),
            ("a.css", ":root{--json:{a:b;top:0}"),
            ("a.css", "a{b:url(./a.png;c:1}"),
            ("a.css", "a{b:calc(1px,;c:1}"),
            ("a.css", "@custom-variant dark (&:where(.dark);\na{top:0}"),
            ("a.mjs", "import { a as in } from \"x\";"),
            ("a.mjs", "import { catch } from \"x\";"),
            ("a.js", "export { in as a };"),
            ("a.js", "import { in as a from \"x\";"),
            ("a.ts", "class A { static accessor z = ; }"),
            ("a.rs", "type Event;\nextern \"C\" { fn g() }"),
            ("a.rs", "extern \"C\" { pub type ; }"),
            ("a.sh", "echo \"${detail:+ ($detail)\" >&2\nif x; then"),
            ("a.sh", "echo \"${a:-$(b (}\""),
        ] {
            assert!(failures(file, source) > 0, "{file}: {source}");
        }
    }

    #[test]
    fn a_view_keeps_length_and_lines() {
        for (file, source) in [
            (
                "a.css",
                "@media (\nwidth\n>\n1px) {\n--x:{\n}\n;; > a {}\n@foo\na;\n@page\n:x{",
            ),
            (
                "a.ts",
                "import {\nin\nas\nx } from 'y'; class A { accessor z; ",
            ),
            ("a.rs", "extern \"C\" { type\nX\n; safe fn f(); "),
            ("a.sh", "${a: (b)} ${a:\n"),
            ("a.css", "@"),
            ("a.css", "--"),
            ("a.js", "export {"),
            ("a.js", "import { in as"),
            ("a.rs", "extern"),
            ("a.sh", "${"),
        ] {
            let language = greppy_parser::language_for_path(std::path::Path::new(file));
            let view = super::view(language, source.as_bytes());
            assert_eq!(view.len(), source.len());
            let lines = |text: &[u8]| -> Vec<usize> {
                (0..text.len()).filter(|at| text[*at] == b'\n').collect()
            };
            assert_eq!(lines(&view), lines(source.as_bytes()), "{source}");
        }
    }
}
