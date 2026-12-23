//! The package of a file and what it imports, in the languages other than
//! Python, JavaScript, TypeScript and Rust. The index decides by it which of
//! several definitions of one name a file means.
//!
//! The rows are those of [`crate::imports`]: (name here, module, name there).
//! `*` stands for all names of the module. An import of a file or a module that
//! binds no single name leaves both names empty.

use crate::imports::{Imports, Row};

/// Languages in which a file says which package it is of, and in which the
/// import of a name says where the name is from.
pub fn has_packages(language: &str) -> bool {
    matches!(
        language,
        "java" | "kotlin" | "groovy" | "scala" | "csharp" | "php"
    )
}

pub(crate) fn of(language: &str, source: &[u8]) -> Imports {
    let mut found = Imports::default();
    let Some(words) = words(language) else {
        return found;
    };
    let mut in_block = false;
    let text = String::from_utf8_lossy(source);
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let line = line.trim();
        if in_block {
            // `import (` of Go, one path on each line.
            in_block = !line.starts_with(')');
            found.imports.extend(go_import(line));
            continue;
        }
        let Some((word, rest)) = words.iter().find_map(|word| {
            let rest = match word.strip_prefix('…') {
                Some(word) => &line[line.find(word)? + word.len()..],
                None => line.strip_prefix(word)?,
            };
            Some((*word, rest.trim()))
        }) else {
            continue;
        };
        if matches!(word, "package " | "namespace ") {
            if found.package.is_empty() && has_packages(language) {
                let end = rest.find([';', '{', ' ']).unwrap_or(rest.len());
                found.package = dotted(&rest[..end]);
            }
        } else if language == "go" && rest.starts_with('(') {
            in_block = true;
        } else if language == "go" {
            found.imports.extend(go_import(rest));
        } else if let Some(file) = quoted(rest) {
            found.imports.push(path(file));
        } else if has_packages(language) && !matches!(word, "require" | "include") {
            // `import a.{` goes on to its `}`. A class that takes in a trait in
            // PHP, `use A {`, names no package before the brace.
            let start = rest.split_once('{');
            let is_open = start.is_some_and(|(before, names)| {
                before.trim_end().ends_with(['.', '\\']) && !names.contains('}')
            });
            if is_open {
                let mut whole = without_comment(rest).to_string();
                for line in lines.by_ref() {
                    whole.push(' ');
                    whole.push_str(without_comment(line));
                    if line.contains('}') {
                        break;
                    }
                }
                names(language, &whole, &mut found.imports);
            } else {
                names(language, rest, &mut found.imports);
            }
        } else {
            modules(rest, &mut found.imports);
        }
    }
    found.imports.sort_unstable();
    found.imports.dedup();
    found
}

/// What an import begins with; after `…` it may stand anywhere in the line.
fn words(language: &str) -> Option<&'static [&'static str]> {
    Some(match language {
        "java" | "kotlin" | "groovy" | "scala" => &["package ", "import "],
        "csharp" => &["namespace ", "global using ", "using "],
        "php" => &["namespace ", "use ", "require", "include"],
        "c" | "cpp" | "objc" | "cuda" | "glsl" | "hlsl" => {
            &["#include", "# include", "#import", "import "]
        }
        "go" | "protobuf" | "solidity" | "d" | "haskell" | "purescript" | "elm" => &["import "],
        "dart" => &["import ", "export ", "part "],
        "lua" | "luau" => &["…require"],
        "ruby" | "crystal" => &["require_relative", "require", "load "],
        "bash" => &["source ", ". "],
        "r" => &["…source("],
        "zig" => &["…@import("],
        "julia" => &["include(", "using ", "import "],
        "elixir" => &["alias ", "import ", "use ", "require "],
        "ocaml" | "fsharp" => &["open "],
        "erlang" => &["-include(", "-include_lib(", "-import("],
        "fortran" => &["use ", "USE ", "include "],
        "make" => &["include ", "-include "],
        "nix" => &["…import "],
        _ => return None,
    })
}

fn row(here: &str, module: &str, there: &str) -> Row {
    [here.into(), module.into(), there.into()]
}

fn path(file: &str) -> Row {
    row("", file, "")
}

/// The package of an import path: `chroma` for `github.com/a/chroma/v2`, and
/// `yaml` for `gopkg.in/yaml.v3`.
pub fn go_package(path: &str) -> &str {
    let is_version = |text: &str| {
        let number = text.strip_prefix('v').unwrap_or("");
        !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
    };
    let mut parts = path.rsplit('/').skip_while(|part| is_version(part));
    let last = parts.next().unwrap_or(path);
    match last.rsplit_once('.') {
        Some((name, version)) if is_version(version) => name,
        _ => last,
    }
}

/// `q "m/shop"`: `q` is the package.
fn go_import(line: &str) -> Option<Row> {
    let module = quoted(line)?;
    let name = line.split('"').next().unwrap_or("").trim();
    let name = match name {
        "" => go_package(module),
        name => name,
    };
    Some(row(name, module, ""))
}

/// What stands in quotes or in `<>`.
fn quoted(text: &str) -> Option<&str> {
    let start = text.find(['"', '\'', '<'])?;
    let close = match text.as_bytes()[start] {
        b'<' => '>',
        quote => quote as char,
    };
    let (inside, _) = text[start + 1..].split_once(close)?;
    (!inside.is_empty()).then_some(inside)
}

/// `App\Shop` and `App::Shop` as `App.Shop`.
fn dotted(name: &str) -> String {
    let name = name.trim().trim_matches(['\\', ';', '`']);
    name.replace("::", ".").replace(['\\', '/'], ".")
}

fn without_comment(line: &str) -> &str {
    line.split("//").next().unwrap_or("").trim()
}

/// `static a.b.C.half;`, `a.b.*`, `a.b.{C, D => E}`, `X = a.b.C`.
fn names(language: &str, text: &str, rows: &mut Vec<Row>) {
    let text = without_comment(text);
    let text = text.trim_end_matches(';').trim();
    let mut rest = text;
    for word in ["static ", "function ", "const ", "given "] {
        rest = rest.strip_prefix(word).unwrap_or(rest).trim();
    }
    let using = rest.split_once('=').filter(|_| !rest.contains('{'));
    if let Some((alias, name)) = using {
        let name = dotted(name);
        let (module, there) = name.rsplit_once('.').unwrap_or(("", &name));
        rows.push(row(alias.trim(), module, there));
        return;
    }
    let (before, inside) = match rest.split_once('{') {
        Some((before, inside)) => (dotted(before), inside.trim_end_matches('}')),
        None => (String::new(), rest),
    };
    let before = before.trim_end_matches('.');
    for item in inside.split(',') {
        let item = item.trim();
        let alias = [" as ", " => "]
            .iter()
            .find_map(|word| item.split_once(word));
        let (name, here) = alias.map_or((item, None), |(name, here)| (name, Some(here.trim())));
        let mut name = dotted(name);
        if name.is_empty() {
            continue;
        }
        if !before.is_empty() {
            name = format!("{before}.{name}");
        }
        let (module, there) = name.rsplit_once('.').unwrap_or(("", &name));
        if matches!(there, "*" | "_") {
            rows.push(row("*", module, "*"));
            continue;
        }
        if language == "csharp" {
            // `using P;` opens a namespace, `using static P.Box;` a class.
            rows.push(row("*", &name, "*"));
        } else {
            rows.push(row(here.unwrap_or(there), module, there));
        }
    }
}

/// `P.A (half)`, `qualified P.B as B`, `P.{A, B}`, `.P: half`, `m, only: x`.
fn modules(text: &str, rows: &mut Vec<Row>) {
    let text = text.trim_start_matches("qualified ").trim();
    let end = text
        .find([' ', '(', ',', ':', ';', ')', '{'])
        .unwrap_or(text.len());
    let module = dotted(text[..end].trim_start_matches('.'));
    let module = module.trim_end_matches('.');
    if module.is_empty() {
        return;
    }
    let several = text[end..].strip_prefix('{');
    let Some(several) = several.and_then(|inside| inside.split('}').next()) else {
        rows.push(path(&module.replace('.', "/")));
        return;
    };
    for item in several.split(',') {
        let whole = format!("{module}.{}", item.trim());
        rows.push(path(&whole.replace('.', "/")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(language: &str, source: &str) -> Vec<String> {
        let found = of(language, source.as_bytes());
        let rows = found.imports.iter().map(|row| row.join("|"));
        std::iter::once(found.package.clone()).chain(rows).collect()
    }

    #[test]
    fn packages_and_the_names_they_import() {
        let java = "package a.b;\nimport p.Box;\nimport p.*;\nimport static p.Box.half;\n";
        assert_eq!(
            rows("java", java),
            ["a.b", "*|p|*", "Box|p|Box", "half|p.Box|half"]
        );
        let php = "<?php\nnamespace App\\R;\nuse App\\P\\{A, B as C};\nuse function App\\P\\half;\nrequire \"p/a.php\";\n";
        assert_eq!(
            rows("php", php),
            [
                "App.R",
                "|p/a.php|",
                "A|App.P|A",
                "C|App.P|B",
                "half|App.P|half"
            ]
        );
        let scala = "package a\nimport p.{A, B => C}\nimport p._\n";
        assert_eq!(rows("scala", scala), ["a", "*|p|*", "A|p|A", "C|p|B"]);
        let scala = "package a\nimport p.{ // both\n  A,\n  B => C, // so called\n}\nclass D\n";
        assert_eq!(rows("scala", scala), ["a", "A|p|A", "C|p|B"]);
        let php = "<?php\nnamespace N;\nuse P\\{\n  A,\n  B as C,\n};\nclass D {\n  use T {\n    a as b;\n  }\n}\n";
        assert_eq!(rows("php", php), ["N", "A|P|A", "C|P|B"]);
        let kotlin = "package a\nimport p.Box as Kiste\nimport p.half\n";
        assert_eq!(rows("kotlin", kotlin), ["a", "Kiste|p|Box", "half|p|half"]);
        let csharp = "using P.Sub;\nusing X = P.Box;\nnamespace R {\n";
        assert_eq!(rows("csharp", csharp), ["R", "*|P.Sub|*", "X|P|Box"]);
    }

    #[test]
    fn a_go_package_is_named_without_its_version() {
        assert_eq!(go_package("github.com/a/chroma/v2"), "chroma");
        assert_eq!(go_package("gopkg.in/yaml.v3"), "yaml");
        assert_eq!(go_package("m/shop"), "shop");
    }

    #[test]
    fn files_and_modules() {
        let one = |language: &str, source: &str| rows(language, source)[1..].join(" ");
        assert_eq!(
            one("go", "import (\n\tq \"m/q\"\n\t\"m/p\"\n)\n"),
            "p|m/p| q|m/q|"
        );
        assert_eq!(
            one("cpp", "#include \"../a.h\"\n#include <b.h>\n"),
            "|../a.h| |b.h|"
        );
        assert_eq!(one("elixir", "  alias P.{A, B}\n"), "|P/A| |P/B|");
        assert_eq!(one("haskell", "import qualified P.B as B\n"), "|P/B|");
        assert_eq!(one("lua", "local a = require(\"p.a\")\n"), "|p.a|");
        assert_eq!(one("zig", "const a = @import(\"p/a.zig\");\n"), "|p/a.zig|");
    }
}
