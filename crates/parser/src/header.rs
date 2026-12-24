//! The language of a `.h` file. C, C++ and Objective-C share that name, and only
//! the text says which it is. Read as C, a class has no methods and a namespace
//! is a function.

use std::path::Path;

use crate::language::{language_for_path, Language};

/// The language of the file at `path` with the text `source`.
pub fn language_of(path: &Path, source: &[u8]) -> Language {
    as_written(language_for_path(path), path, source)
}

pub(crate) fn as_written(language: Language, path: &Path, source: &[u8]) -> Language {
    if language != Language::C || path.extension().is_none_or(|end| end != "h") {
        return language;
    }
    let mut in_comment = false;
    for line in source.split(|byte| *byte == b'\n') {
        let line = line.trim_ascii();
        if in_comment {
            in_comment = !contains(line, b"*/");
            continue;
        }
        if line.starts_with(b"/*") && !contains(line, b"*/") {
            in_comment = true;
            continue;
        }
        if is_objc(line) {
            return language_for_path(Path::new("header.m"));
        }
        if is_cpp(line) || uses_std(line) {
            return Language::Cpp;
        }
    }
    language
}

fn contains(line: &[u8], what: &[u8]) -> bool {
    place_of(line, what).is_some()
}

fn place_of(line: &[u8], what: &[u8]) -> Option<usize> {
    line.windows(what.len()).position(|part| part == what)
}

fn is_objc(line: &[u8]) -> bool {
    [&b"@interface "[..], b"@protocol ", b"@class ", b"@import "]
        .iter()
        .any(|word| line.starts_with(word))
}

/// `std::string name;`, but not in a comment.
fn uses_std(line: &[u8]) -> bool {
    let std = place_of(line, b"std::");
    std.is_some_and(|at| !contains(&line[..at], b"//") && !contains(&line[..at], b"/*"))
}

fn is_cpp(line: &[u8]) -> bool {
    let Some(first) = line.first() else {
        return false;
    };
    if !b"cnptuv".contains(first) {
        return false;
    }
    let after = |word: &[u8]| line.strip_prefix(word).map(|rest| rest.trim_ascii());
    let is_name = |byte: &u8| byte.is_ascii_alphanumeric() || b"_:".contains(byte);
    // `namespace a::b {`, and `class API Box : public Base` with what follows
    // on the next line. Words of a sentence end otherwise.
    if let Some(rest) = after(b"namespace ") {
        return rest.first() == Some(&b'{')
            || rest.ends_with(b"{")
            || rest.ends_with(b"}")
            || rest.iter().all(is_name);
    }
    if line == b"namespace{" || line == b"namespace" {
        return true;
    }
    if let Some(rest) = after(b"class ") {
        return rest.iter().all(is_name)
            || rest.ends_with(b" final")
            || rest.ends_with(b"{")
            || rest.ends_with(b";")
            || rest.ends_with(b"}")
            || contains(rest, b": public ");
    }
    if let Some(rest) = after(b"template") {
        return rest.first() == Some(&b'<');
    }
    if let Some(rest) = after(b"using ") {
        return rest.ends_with(b";")
            && (contains(rest, b"=") || contains(rest, b"namespace ") || contains(rest, b"::"));
    }
    if line.starts_with(b"virtual ") {
        return contains(line, b"(");
    }
    [&b"public"[..], b"protected", b"private"]
        .iter()
        .any(|word| after(word).is_some_and(|rest| rest == b":"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_is_read_as_what_it_holds() {
        let of = |text: &str| language_of(Path::new("shop/box.h"), text.as_bytes()).name();
        for cpp in [
            "#pragma once\nnamespace shop {\nint area();\n}\n",
            "class Box;\n",
            "class API Box final\n    : public Base {\n",
            "class Box\n{\n};\n",
            "struct Box {\n public:\n  int area();\n};\n",
            "template <typename T>\nT twice(T v);\n",
            "using Text = std::string;\n",
            "namespace shop { struct Box { Box(); }; }\n",
            "struct Box {\n  Box(int a);\n  std::string name;\n};\n",
        ] {
            assert_eq!(of(cpp), "cpp", "{cpp}");
        }
        for c in [
            "#ifdef __cplusplus\nextern \"C\" {\n#endif\nint area(int x);\n",
            "/*\nclass of service;\nnamespace {\n*/\nint area(int x);\n",
            "// class Box;\nstruct box { int class; };\n",
            "/* as std::sort */\nint area(int x); // no std::string\n",
            "int private;\nint namespace_of(int x);\n",
        ] {
            assert_eq!(of(c), "c", "{c}");
        }
        assert_eq!(
            of("#import <a.h>\n@interface Box : NSObject\n@end\n"),
            "objc"
        );
        let cpp = b"namespace shop {}\n";
        assert_eq!(language_of(Path::new("box.c"), cpp), Language::C);
    }
}
