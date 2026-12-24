//! Scripts without a file extension: their first line names the interpreter.

use crate::Language;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

#[derive(Default)]
struct Scripts {
    root: Option<PathBuf>,
    seen: HashMap<PathBuf, Option<Language>>,
}

fn scripts() -> &'static Mutex<Scripts> {
    static SCRIPTS: OnceLock<Mutex<Scripts>> = OnceLock::new();
    SCRIPTS.get_or_init(Mutex::default)
}

/// The directory that relative paths belong to. The graph holds paths relative
/// to the repository, and a name such as `bin/release` does not say more.
pub fn set_root(root: &Path) {
    let mut scripts = scripts().lock().unwrap_or_else(PoisonError::into_inner);
    if scripts.root.as_deref() != Some(root) {
        scripts.root = Some(root.to_path_buf());
    }
    // A file may have changed since an earlier run in the same process.
    scripts.seen.clear();
}

pub(crate) fn language_of(path: &Path) -> Option<Language> {
    let mut scripts = scripts().lock().unwrap_or_else(PoisonError::into_inner);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        scripts.root.as_ref()?.join(path)
    };
    if let Some(known) = scripts.seen.get(&path) {
        return *known;
    }
    let language = read_first_line(&path).and_then(|line| language_of_line(&line));
    scripts.seen.insert(path, language);
    language
}

fn read_first_line(path: &Path) -> Option<Vec<u8>> {
    // Never open a pipe or a device: that may wait forever.
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut first = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(256)
        .read_to_end(&mut first)
        .ok()?;
    first
        .split(|byte| *byte == b'\n')
        .next()
        .map(<[u8]>::to_vec)
}

fn language_of_line(line: &[u8]) -> Option<Language> {
    let line = std::str::from_utf8(line.strip_prefix(b"#!")?).ok()?;
    let mut words = line
        .split_whitespace()
        .map(|word| word.rsplit('/').next().unwrap_or(word));
    let mut program = words.next()?;
    if program == "env" {
        program = words.find(|word| !word.starts_with('-') && !word.contains('='))?;
    }
    // `python3.12` and `ruby2.7` are python and ruby.
    let program = program.trim_end_matches(|ch: char| ch.is_ascii_digit() || ch == '.');
    Some(match program {
        "sh" | "bash" | "dash" | "ash" | "ksh" | "zsh" | "bats" => Language::Bash,
        "python" | "pypy" | "uv" => Language::Python,
        "ruby" => Language::Ruby,
        "node" | "nodejs" => Language::JavaScript,
        "deno" | "bun" | "tsx" | "ts-node" => Language::TypeScript { tsx: false },
        "php" => Language::Php,
        "lua" | "luajit" => Language::Lua,
        "Rscript" => Language::R,
        _ => return None,
    })
}

/// The tree that holds the definitions of a file, and its language: in a
/// component that of the script, whose bytes stand where they do in the file.
///
/// The last trees are kept: a rename asks for that of the same file dozens of
/// times.
pub fn code_tree(language: Language, source: &[u8]) -> Option<(Language, tree_sitter::Tree)> {
    let is_it = |known: &KnownTree| known.asked == language && known.source == source;
    let known = TREES.with_borrow_mut(|trees| {
        let known = trees.remove(trees.iter().position(is_it)?)?;
        let found = (known.language, known.tree.clone());
        trees.push_front(known);
        Some(found)
    });
    if known.is_some() {
        return known;
    }
    let (found, tree) = parse_code(language, source)?;
    TREES.with_borrow_mut(|trees| {
        trees.push_front(KnownTree {
            asked: language,
            source: source.to_vec(),
            language: found,
            tree: tree.clone(),
        });
        let mut size = 0;
        trees.retain(|known| {
            size += known.source.len();
            size <= KEPT_SOURCE
        });
    });
    Some((found, tree))
}

/// How much source the trees may be kept of; they take some ten times as much.
const KEPT_SOURCE: usize = 4 << 20;

struct KnownTree {
    asked: Language,
    source: Vec<u8>,
    language: Language,
    tree: tree_sitter::Tree,
}

thread_local! {
    static TREES: RefCell<VecDeque<KnownTree>> = const { RefCell::new(VecDeque::new()) };
}

fn parse_code(language: Language, source: &[u8]) -> Option<(Language, tree_sitter::Tree)> {
    let script = language
        .holds_script()
        .then(|| component_script(source))
        .flatten();
    match script {
        Some(script) => {
            let tree = crate::parse(script.language, &script.code).ok()?;
            Some((script.language, tree))
        }
        None if language == Language::Rust => {
            Some((language, crate::item_macros::tree(source).ok()?))
        }
        None => Some((language, crate::parse(language, source).ok()?)),
    }
}

/// The `<script>` parts of a component, everything else blanked out: every line
/// and column stays where it is in the file.
pub struct ComponentScript {
    pub language: Language,
    pub code: Vec<u8>,
    outside_markup: Vec<std::ops::Range<usize>>,
}

pub fn component_script(source: &[u8]) -> Option<ComponentScript> {
    let find = |from: usize, text: &[u8]| {
        source[from..]
            .windows(text.len())
            .position(|bytes| bytes.eq_ignore_ascii_case(text))
            .map(|at| from + at)
    };
    let mut parts = Vec::new();
    let mut language = Language::JavaScript;
    let mut at = 0;
    while let Some(open) = find(at, b"<script") {
        let Some(start) = find(open, b">").map(|end| end + 1) else {
            break;
        };
        let end = find(start, b"</script").unwrap_or(source.len());
        let head = String::from_utf8_lossy(&source[open..start]).to_ascii_lowercase();
        let value = head.split("lang=").nth(1).unwrap_or("");
        let value = value.trim_start_matches(['"', '\'']);
        if value.starts_with("ts") || value.starts_with("typescript") {
            language = Language::TypeScript {
                tsx: value.starts_with("tsx"),
            };
        }
        parts.push(start..end);
        at = end;
    }
    if parts.is_empty() {
        return None;
    }
    let mut code: Vec<u8> = source
        .iter()
        .map(|byte| if *byte == b'\n' { b'\n' } else { b' ' })
        .collect();
    for part in &parts {
        code[part.clone()].copy_from_slice(&source[part.clone()]);
    }
    // CSS has names and braces of its own.
    let mut at = 0;
    while let Some(open) = find(at, b"<style") {
        at = find(open, b"</style").unwrap_or(source.len());
        parts.push(open..at);
    }
    Some(ComponentScript {
        language,
        code,
        outside_markup: parts,
    })
}

impl ComponentScript {
    /// Whether the byte stands in the script or in the styles.
    pub(crate) fn is_outside_markup(&self, at: usize) -> bool {
        self.outside_markup.iter().any(|part| part.contains(&at))
    }

    /// Names in the expressions of the markup, with the byte each starts at: `{{ total }}`,
    /// `@click="save"`, `:items="rows"`, `{total}` and `on:click={save}`.
    pub fn names_in_markup<'a>(&self, source: &'a [u8]) -> Vec<(usize, &'a str)> {
        let mut names = Vec::new();
        let (mut depth, mut quoted) = (0usize, None);
        let mut at = 0;
        while at < source.len() {
            if let Some(part) = self.outside_markup.iter().find(|part| part.contains(&at)) {
                (at, depth, quoted) = (part.end, 0, None);
                continue;
            }
            let byte = source[at];
            match byte {
                b'{' => depth += 1,
                b'}' => depth = depth.saturating_sub(1),
                // A bound attribute: its value is an expression.
                b'"' | b'\''
                    if quoted.is_none() && depth == 0 && at > 0 && source[at - 1] == b'=' =>
                {
                    let name = source[..at - 1]
                        .rsplit(|byte| byte.is_ascii_whitespace())
                        .next()
                        .unwrap_or_default();
                    if name.starts_with(b"@") || name.starts_with(b":") || name.starts_with(b"v-") {
                        quoted = Some(byte);
                    }
                }
                _ if quoted == Some(byte) => quoted = None,
                // A text in an expression: `t('total')`.
                b'"' | b'\'' | b'`' if depth > 0 || quoted.is_some() => {
                    let text = source[at + 1..].iter().position(|b| *b == byte);
                    at = text.map_or(source.len(), |length| at + length + 2);
                    continue;
                }
                _ if (byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'$'))
                    && (depth > 0 || quoted.is_some()) =>
                {
                    let length = source[at..]
                        .iter()
                        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$'))
                        .count();
                    // `row.total` and the key in `{ total: 1 }` are other totals.
                    let before = source[..at].trim_ascii_end();
                    let key = source.get(at + length) == Some(&b':')
                        && (before.ends_with(b"{") || before.ends_with(b","));
                    if !before.ends_with(b".") && !key {
                        names
                            .extend(std::str::from_utf8(&source[at..at + length]).map(|n| (at, n)));
                    }
                    at += length;
                    continue;
                }
                _ => {}
            }
            at += 1;
        }
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_line_names_the_language() {
        for (line, language) in [
            ("#!/bin/sh", Some("bash")),
            ("#!/usr/bin/env python3", Some("python")),
            ("#! /usr/bin/python3.12 -u", Some("python")),
            (
                "#!/usr/bin/env -S FOO=1 node --no-warnings",
                Some("javascript"),
            ),
            ("#!/usr/bin/env -S uv run --script", Some("python")),
            ("#!/usr/bin/awk -f", None),
            ("python", None),
        ] {
            let found = language_of_line(line.as_bytes()).map(Language::name);
            assert_eq!(found, language, "{line}");
        }
    }

    #[test]
    fn components_give_their_script_and_the_names_their_markup_uses() {
        let vue = r#"<template>
  <button @click="save" :rows="rows" title="save">{{ total(1) + row.total }}</button>
</template>
<script setup lang="ts">
function save(a: number) {}
</script>
<style>p { color: red }</style>"#;
        let result = crate::extract(
            crate::language_for_path(Path::new("A.vue")),
            vue.as_bytes(),
            "A.vue",
        )
        .unwrap();
        let save = result
            .nodes
            .iter()
            .find(|node| node.name == "save")
            .unwrap();
        assert_eq!((&*save.label, save.start_line), ("Function", 5));
        assert!(result.edges.iter().any(|edge| edge.edge_type == "USAGE"
            && edge.line == 2
            && edge.properties["ref_name"] == "save"));
        let script = component_script(vue.as_bytes()).unwrap();
        assert_eq!(script.language, Language::TypeScript { tsx: false });
        let names = script.names_in_markup(vue.as_bytes());
        let expected = ["save", "rows", "total", "row"];
        assert_eq!(
            names[..4].iter().map(|(_, n)| *n).collect::<Vec<_>>(),
            expected
        );
        assert!(names.iter().all(|(at, name)| vue[*at..].starts_with(name)));
        assert!(component_script(b"<p>{total}</p>").is_none());
    }

    #[test]
    fn a_script_is_known_by_its_full_path() {
        let dir = std::env::temp_dir().join(format!("greppy-script-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("release"), "#!/usr/bin/env python3\nprint()\n").unwrap();
        std::fs::write(dir.join("LICENSE"), "MIT\n").unwrap();
        let name = |file: &str| crate::language_for_path(&dir.join(file)).name();
        assert_eq!(name("release"), "python");
        assert_eq!(name("LICENSE"), "no file extension");
        assert_eq!(name("absent"), "no file extension");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn styles_texts_and_keys_are_no_names_of_the_markup() {
        let vue = "<p :class=\"{ total: total }\">{{ t('total') + row.total + total }}</p>\n\
                   <script>function total() {}</script>\n<style>p { total: 1 }</style>\n";
        let script = component_script(vue.as_bytes()).unwrap();
        let names = script.names_in_markup(vue.as_bytes());
        let uses: Vec<_> = names.iter().filter(|(_, name)| *name == "total").collect();
        assert_eq!(uses.len(), 2, "{names:?}");
    }
}
