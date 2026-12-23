//! Validation views of C and C++ source for a parser without a preprocessor.
//!
//! The grammars read `JNIEXPORT jint JNICALL f(void)`, `Q_OBJECT`,
//! `list_for_each(p, h) { … }` or a function whose head stands in both branches
//! of an `#ifdef` as errors, and valid files were refused. When the plain
//! parse reports an error, the source is looked at again with each branch of
//! its conditionals chosen in turn and with macros replaced by what they
//! stand for. The text keeps its length and its line breaks, so that every
//! position stays the one in the file, and unbalanced brackets, missing
//! operands and missing semicolons after ordinary code stay errors.

use std::collections::HashSet;

/// More branches than this in one conditional are not looked at one by one.
const MAX_VARIANTS: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Word,
    Number,
    Text,
    Punct,
}

#[derive(Clone, Copy, Debug)]
struct Token {
    kind: Kind,
    start: usize,
    end: usize,
}

/// What the innermost open brace holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// File, namespace or `extern "C"`: declarations.
    Declarations,
    /// Body of a struct, union or class.
    Members,
    Enumerators,
    Code,
}

/// The views of `source`, one per branch of its conditionals.
pub fn views(source: &[u8]) -> Vec<Vec<u8>> {
    let directives = directives(source);
    if !conditionals_match(&directives) {
        return vec![source.to_vec()];
    }
    let defined = defined_macros(source, &directives);
    let variants = branch_count(&directives).clamp(1, MAX_VARIANTS);
    let mut views = Vec::with_capacity(variants);
    for variant in 0..variants {
        let mut view = source.to_vec();
        choose_branch(source, &directives, variant, &mut view);
        if !replace_macros(&mut view, &defined) {
            return vec![source.to_vec()];
        }
        if !views.contains(&view) {
            views.push(view);
        }
    }
    views
}

fn blank(view: &mut [u8], start: usize, end: usize) {
    for byte in &mut view[start..end] {
        if !matches!(*byte, b'\n' | b'\r') {
            *byte = b' ';
        }
    }
}

/// Put `text` at `start` and blank the rest up to `end`.
fn put(view: &mut [u8], start: usize, end: usize, text: &[u8]) -> bool {
    if view[start..end].contains(&b'\n') {
        // Keep the lines: the text has to fit before the first break.
        let line = view[start..end]
            .iter()
            .position(|byte| matches!(byte, b'\n' | b'\r'))
            .unwrap_or(end - start);
        if text.len() > line {
            return false;
        }
    }
    if text.len() > end - start {
        return false;
    }
    blank(view, start, end);
    view[start..start + text.len()].copy_from_slice(text);
    true
}

fn word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80
}

/// Tokens outside comments and preprocessor lines.
fn tokens(source: &[u8]) -> Vec<Token> {
    let mut out = Vec::new();
    let mut at = 0;
    let mut line_start = true;
    while at < source.len() {
        let byte = source[at];
        let start = at;
        if byte == b'\n' {
            line_start = true;
            at += 1;
            continue;
        }
        if byte.is_ascii_whitespace() {
            at += 1;
            continue;
        }
        if source[at..].starts_with(b"//") {
            at = line_end(source, at);
            continue;
        }
        if source[at..].starts_with(b"/*") {
            at = find(source, at + 2, b"*/").map_or(source.len(), |end| end + 2);
            continue;
        }
        if byte == b'#' && line_start {
            at = line_end(source, at);
            continue;
        }
        line_start = false;
        let kind = if byte == b'"' || byte == b'\'' {
            at = quoted_end(source, at);
            Kind::Text
        } else if byte.is_ascii_digit() {
            while at < source.len()
                && (word_byte(source[at])
                    || source[at] == b'.'
                    || (source[at] == b'\''
                        && source.get(at + 1).is_some_and(u8::is_ascii_alphanumeric)))
            {
                at += 1;
            }
            Kind::Number
        } else if word_byte(byte) {
            while at < source.len() && word_byte(source[at]) {
                at += 1;
            }
            if source.get(at) == Some(&b'"') && source[start..at].ends_with(b"R") {
                at = raw_string_end(source, at);
                Kind::Text
            } else if matches!(source.get(at), Some(b'"' | b'\''))
                && matches!(&source[start..at], b"L" | b"u" | b"U" | b"u8")
            {
                at = quoted_end(source, at);
                Kind::Text
            } else {
                Kind::Word
            }
        } else {
            at += if source[at..].starts_with(b"::") || source[at..].starts_with(b"->") {
                2
            } else {
                1
            };
            Kind::Punct
        };
        out.push(Token {
            kind,
            start,
            end: at.min(source.len()),
        });
    }
    out
}

fn find(source: &[u8], from: usize, what: &[u8]) -> Option<usize> {
    source
        .get(from..)?
        .windows(what.len())
        .position(|window| window == what)
        .map(|at| from + at)
}

/// The end of a line whose break is not escaped, and outside a comment that
/// began in it.
fn line_end(source: &[u8], mut at: usize) -> usize {
    let comment = source[at..].starts_with(b"//");
    while at < source.len() && source[at] != b'\n' {
        if !comment && source[at..].starts_with(b"/*") {
            match find(source, at + 2, b"*/") {
                Some(end) => at = end + 2,
                None => return source.len(),
            }
            continue;
        }
        if source[at] == b'\\' {
            at += if source[at + 1..].starts_with(b"\r\n") {
                3
            } else {
                2
            };
            continue;
        }
        at += 1;
    }
    at.min(source.len())
}

fn quoted_end(source: &[u8], start: usize) -> usize {
    let quote = source[start];
    let mut at = start + 1;
    while at < source.len() {
        match source[at] {
            b'\\' => at += 2,
            b'\n' => return at,
            byte if byte == quote => return at + 1,
            _ => at += 1,
        }
    }
    source.len()
}

fn raw_string_end(source: &[u8], quote: usize) -> usize {
    let Some(open) = find(source, quote, b"(") else {
        return quoted_end(source, quote);
    };
    let mut close = vec![b')'];
    close.extend_from_slice(&source[quote + 1..open]);
    close.push(b'"');
    find(source, open, &close).map_or(source.len(), |end| end + close.len())
}

struct Directive {
    start: usize,
    end: usize,
    name: Vec<u8>,
}

fn directives(source: &[u8]) -> Vec<Directive> {
    let mut out = Vec::new();
    let mut at = 0;
    let mut line_start = true;
    while at < source.len() {
        let byte = source[at];
        if byte == b'\n' {
            line_start = true;
            at += 1;
        } else if byte.is_ascii_whitespace() {
            at += 1;
        } else if source[at..].starts_with(b"//") {
            at = line_end(source, at);
        } else if source[at..].starts_with(b"/*") {
            at = find(source, at + 2, b"*/").map_or(source.len(), |end| end + 2);
        } else if byte == b'#' && line_start {
            let end = line_end(source, at);
            let name = source[at + 1..end]
                .iter()
                .skip_while(|byte| byte.is_ascii_whitespace())
                .take_while(|byte| byte.is_ascii_alphabetic())
                .copied()
                .collect();
            out.push(Directive {
                start: at,
                end,
                name,
            });
            at = end;
        } else if byte == b'"' || byte == b'\'' {
            let after_digit = byte == b'\'' && at > 0 && source[at - 1].is_ascii_alphanumeric();
            at = if after_digit {
                at + 1
            } else if byte == b'"' && at > 0 && source[at - 1] == b'R' {
                raw_string_end(source, at)
            } else {
                quoted_end(source, at)
            };
            line_start = false;
        } else {
            line_start = false;
            at += 1;
        }
    }
    out
}

/// Whether every `#if` has its `#endif` and every branch its `#if`.
fn conditionals_match(directives: &[Directive]) -> bool {
    // Whether the branch that is open at each level was an `#else`.
    let mut open: Vec<bool> = Vec::new();
    for directive in directives {
        match directive.name.as_slice() {
            b"if" | b"ifdef" | b"ifndef" => open.push(false),
            b"elif" | b"elifdef" | b"elifndef" | b"else" => match open.last_mut() {
                Some(last) if !*last => *last = directive.name == b"else",
                _ => return false,
            },
            b"endif" if open.pop().is_none() => return false,
            _ => {}
        }
    }
    open.is_empty()
}

/// Names defined here, and whether the text behind them ends a statement.
fn defined_macros(
    source: &[u8],
    directives: &[Directive],
) -> std::collections::HashMap<Vec<u8>, bool> {
    let mut out = std::collections::HashMap::new();
    for directive in directives.iter().filter(|line| line.name == b"define") {
        let text = &source[directive.start..directive.end];
        let Some(at) = find(text, 0, b"define") else {
            continue;
        };
        let rest = text[at + 6..].trim_ascii_start();
        let name: Vec<u8> = rest
            .iter()
            .take_while(|byte| word_byte(**byte))
            .copied()
            .collect();
        let ends = matches!(rest.trim_ascii_end().last(), Some(b';' | b'}'));
        if !name.is_empty() {
            out.insert(name, ends);
        }
    }
    out
}

/// How many ways through the conditionals there are: the most branches one of
/// them has, counting the empty one of an `#if` without `#else`.
fn branch_count(directives: &[Directive]) -> usize {
    let mut most = 0;
    let mut open: Vec<(usize, bool)> = Vec::new();
    for directive in directives {
        match directive.name.as_slice() {
            b"if" | b"ifdef" | b"ifndef" => open.push((1, false)),
            b"elif" | b"elifdef" | b"elifndef" => {
                if let Some(last) = open.last_mut() {
                    last.0 += 1;
                }
            }
            b"else" => {
                if let Some(last) = open.last_mut() {
                    last.0 += 1;
                    last.1 = true;
                }
            }
            b"endif" => {
                if let Some((branches, has_else)) = open.pop() {
                    most = most.max(branches + usize::from(!has_else));
                }
            }
            _ => {}
        }
    }
    most
}

/// Leave branch `variant` of every conditional, or its last one where it has
/// fewer. A conditional around the whole file, an include guard, stays.
/// `#ifndef __cplusplus` goes with the second branch of `#ifdef __cplusplus`.
fn choose_branch(source: &[u8], directives: &[Directive], variant: usize, view: &mut [u8]) {
    struct Open {
        branches: Vec<(usize, usize)>,
        from: usize,
        has_else: bool,
        first: usize,
        not_cplusplus: bool,
    }
    let mut open: Vec<Open> = Vec::new();
    for directive in directives {
        match directive.name.as_slice() {
            b"if" | b"ifdef" | b"ifndef" => open.push(Open {
                branches: Vec::new(),
                from: directive.end,
                has_else: false,
                first: directive.start,
                not_cplusplus: not_cplusplus(&source[directive.start..directive.end]),
            }),
            b"elif" | b"elifdef" | b"elifndef" | b"else" => {
                if let Some(last) = open.last_mut() {
                    last.branches.push((last.from, directive.start));
                    last.from = directive.end;
                    last.has_else |= directive.name == b"else";
                }
            }
            b"endif" => {
                let Some(mut done) = open.pop() else {
                    continue;
                };
                done.branches.push((done.from, directive.start));
                let guard = done.branches.len() == 1
                    && open.is_empty()
                    && only_blank(source, 0, done.first)
                    && only_blank(source, directive.end, source.len());
                let last = if done.has_else {
                    done.branches.len() - 1
                } else {
                    done.branches.len()
                };
                let chosen = if guard {
                    0
                } else if done.not_cplusplus {
                    usize::from(variant == 0).min(last)
                } else {
                    variant.min(last)
                };
                for (index, (from, to)) in done.branches.iter().enumerate() {
                    if index != chosen {
                        blank(view, *from, *to);
                    }
                }
            }
            _ => {}
        }
    }
    for directive in directives {
        blank(view, directive.start, directive.end);
    }
}

fn not_cplusplus(line: &[u8]) -> bool {
    let line: Vec<u8> = line
        .iter()
        .filter(|byte| !byte.is_ascii_whitespace())
        .copied()
        .collect();
    matches!(
        line.as_slice(),
        b"#ifndef__cplusplus" | b"#if!defined(__cplusplus)" | b"#if!defined__cplusplus"
    )
}

fn only_blank(source: &[u8], from: usize, to: usize) -> bool {
    let text = &source[from..to];
    tokens(text).is_empty()
        && directives(text)
            .iter()
            .all(|line| matches!(line.name.as_slice(), b"pragma" | b"include"))
}

const TYPE_WORDS: &[&[u8]] = &[
    b"void",
    b"char",
    b"short",
    b"int",
    b"long",
    b"float",
    b"double",
    b"signed",
    b"unsigned",
    b"_Bool",
    b"bool",
    b"auto",
    b"wchar_t",
    b"struct",
    b"union",
    b"enum",
    b"class",
    b"typename",
];
const QUALIFIERS: &[&[u8]] = &[
    b"const",
    b"volatile",
    b"static",
    b"extern",
    b"inline",
    b"register",
    b"restrict",
    b"virtual",
    b"explicit",
    b"friend",
    b"constexpr",
    b"consteval",
    b"constinit",
    b"mutable",
    b"typedef",
    b"thread_local",
    b"_Thread_local",
    b"_Noreturn",
    b"__inline",
    b"__inline__",
    b"__restrict",
    b"__thread",
    b"__extension__",
];
const STATEMENT_WORDS: &[&[u8]] = &[
    b"return",
    b"if",
    b"else",
    b"for",
    b"while",
    b"do",
    b"switch",
    b"case",
    b"default",
    b"goto",
    b"break",
    b"continue",
    b"sizeof",
    b"new",
    b"delete",
    b"throw",
    b"using",
    b"namespace",
    b"template",
    b"operator",
    b"public",
    b"private",
    b"protected",
    b"try",
    b"catch",
    b"co_await",
    b"co_return",
    b"co_yield",
    b"requires",
    b"concept",
    b"static_assert",
    b"_Static_assert",
    b"alignof",
    b"decltype",
    b"noexcept",
    b"final",
    b"override",
    b"asm",
    b"__asm__",
    b"__asm",
    b"alignas",
    b"_Alignas",
    b"_Generic",
    b"_Atomic",
    b"__attribute__",
    b"__declspec",
];
const ATTRIBUTES: &[&[u8]] = &[b"__attribute__", b"__attribute", b"__declspec"];
/// Macros of common headers whose names do not look like one.
const KNOWN_BARE: &[&[u8]] = &[
    b"IN",
    b"PyObject_HEAD",
    b"PyObject_VAR_HEAD",
    b"Py_BEGIN_ALLOW_THREADS",
    b"Py_END_ALLOW_THREADS",
];
const TAKES_TYPES: &[&[u8]] = &[
    b"container_of",
    b"offsetof",
    b"list_entry",
    b"list_first_entry",
    b"rb_entry",
    b"typeof_member",
    b"sizeof_field",
];

fn is(set: &[&[u8]], word: &[u8]) -> bool {
    set.contains(&word)
}

struct Reader<'a> {
    source: Vec<u8>,
    tokens: Vec<Token>,
    defined: &'a std::collections::HashMap<Vec<u8>, bool>,
    /// Index of the bracket that belongs to each bracket.
    partner: Vec<Option<usize>>,
}

impl Reader<'_> {
    fn text(&self, index: usize) -> &[u8] {
        self.tokens
            .get(index)
            .map_or(b"", |token| &self.source[token.start..token.end])
    }

    fn word(&self, index: usize) -> bool {
        self.tokens
            .get(index)
            .is_some_and(|token| token.kind == Kind::Word)
    }

    fn is_macro(&self, index: usize) -> bool {
        if !self.word(index) {
            return false;
        }
        let word = self.text(index);
        self.defined.contains_key(word) || self.looks_like_macro(index)
    }

    /// `API_EXPORT`, `__init`, `Q_OBJECT`: names C code gives to macros.
    fn looks_like_macro(&self, index: usize) -> bool {
        let word = self.text(index);
        if is(TYPE_WORDS, word) || is(QUALIFIERS, word) || is(STATEMENT_WORDS, word) {
            return false;
        }
        is(KNOWN_BARE, word)
            || (word.len() > 2
                && word.iter().any(u8::is_ascii_uppercase)
                && !word.iter().any(u8::is_ascii_lowercase))
            || (word.starts_with(b"__") && word.len() > 3)
    }

    /// The index behind `( … )`, or behind the name alone.
    fn behind_arguments(&self, name: usize) -> Option<usize> {
        if self.text(name + 1) == b"(" {
            self.partner[name + 1].map(|close| close + 1)
        } else {
            None
        }
    }

    fn plain_name(&self, index: usize) -> bool {
        let word = self.text(index);
        self.word(index)
            && !is(TYPE_WORDS, word)
            && !is(QUALIFIERS, word)
            && !is(STATEMENT_WORDS, word)
    }
}

fn partners(source: &[u8], tokens: &[Token]) -> Vec<Option<usize>> {
    let mut out = vec![None; tokens.len()];
    let mut open: Vec<(usize, u8)> = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if token.kind != Kind::Punct {
            continue;
        }
        match source[token.start] {
            byte @ (b'(' | b'[' | b'{') => open.push((index, byte)),
            byte @ (b')' | b']' | b'}') => {
                let wanted = match byte {
                    b')' => b'(',
                    b']' => b'[',
                    _ => b'{',
                };
                if open.last().is_some_and(|(_, opened)| *opened == wanted) {
                    let (start, _) = open.pop().expect("an open bracket");
                    out[start] = Some(index);
                    out[index] = Some(start);
                } else {
                    // Unbalanced: leave everything from here on alone.
                    return out;
                }
            }
            _ => {}
        }
    }
    out
}

/// False where the parser would accept what no compiler does: a linkage block
/// inside a function or a class.
fn replace_macros(view: &mut [u8], defined: &std::collections::HashMap<Vec<u8>, bool>) -> bool {
    let source = view.to_vec();
    let tokens = tokens(&source);
    let partner = partners(&source, &tokens);
    let reader = Reader {
        source,
        tokens,
        defined,
        partner,
    };
    let mut scopes = vec![Scope::Declarations];
    // The first token of the running declaration or statement.
    let mut begin = 0;
    let mut gone: HashSet<usize> = HashSet::new();
    let mut index = 0;
    while index < reader.tokens.len() {
        let scope = *scopes.last().unwrap_or(&Scope::Code);
        let text = reader.text(index);
        let token = reader.tokens[index];
        if token.kind == Kind::Punct {
            match text {
                // `void f(Options o = {});`, which the C++ grammar lacks.
                b"{" if index > 0
                    && reader.text(index - 1) == b"="
                    && in_parameters(&reader, begin, index) =>
                {
                    if let Some(close) = reader.partner[index] {
                        put(view, token.start, reader.tokens[close].end, b"0");
                        index = close + 1;
                        continue;
                    }
                }
                // `void f(bool * = nullptr);`
                b"=" if index > 0
                    && matches!(reader.text(index - 1), b"*" | b"&")
                    && matches!(reader.text(index + 2), b"," | b")")
                    && in_parameters(&reader, begin, index) =>
                {
                    blank(view, token.start, reader.tokens[index + 1].end);
                    index += 2;
                    continue;
                }
                // `enum : uint32_t { A };`
                b":" if index > 0 && reader.text(index - 1) == b"enum" => {
                    let brace = (index + 1..reader.tokens.len().min(index + 8))
                        .find(|at| !reader.word(*at) && reader.text(*at) != b"::")
                        .filter(|at| *at > index + 1 && reader.text(*at) == b"{");
                    if let Some(brace) = brace {
                        blank(view, token.start, reader.tokens[brace].start);
                        index = brace;
                        continue;
                    }
                }
                b"{" => {
                    scopes.push(scope_of(&reader, begin, index));
                    begin = index + 1;
                }
                b"}" => {
                    if scopes.len() > 1 {
                        scopes.pop();
                    }
                    begin = index + 1;
                }
                b";" => begin = index + 1,
                b"," if scope == Scope::Enumerators => begin = index + 1,
                b":" if index > begin && access_label(&reader, begin, index) => {
                    if reader.text(begin) == b"signals" {
                        let start = reader.tokens[begin].start;
                        view[start..start + 7].copy_from_slice(b"public ");
                    } else if reader.text(begin) == b"Q_SIGNALS" {
                        let first = reader.tokens[begin];
                        put(view, first.start, first.end, b"public");
                    } else if index - begin == 2 {
                        let second = reader.tokens[begin + 1];
                        blank(view, second.start, second.end);
                    }
                    begin = index + 1;
                }
                _ => {}
            }
            index += 1;
            continue;
        }
        if token.kind != Kind::Word {
            index += 1;
            continue;
        }
        if text == b"extern"
            && matches!(scope, Scope::Code | Scope::Members)
            && reader
                .tokens
                .get(index + 1)
                .is_some_and(|next| next.kind == Kind::Text)
        {
            return false;
        }
        // `"%" PRIu64`: a string goes on in a macro.
        if index > 0
            && (reader.is_macro(index) || text.starts_with(b"PRI") || text.starts_with(b"SCN"))
            && reader.tokens[index - 1].kind == Kind::Text
            && matches!(reader.text(index + 1), b"," | b")" | b";")
        {
            blank(view, token.start, token.end);
            index += 1;
            continue;
        }
        // `uint16_t : 3;`, a bit field without a name.
        if scope == Scope::Members
            && index == begin
            && reader.text(index + 1) == b":"
            && reader.text(index + 3) == b";"
        {
            blank(view, token.start, reader.tokens[index + 3].end);
            index += 4;
            begin = index;
            continue;
        }
        if text == b"decltype"
            && reader.text(index + 2) == b"auto"
            && reader.text(index + 3) == b")"
            && put(view, token.start, reader.tokens[index + 3].end, b"auto")
        {
            index += 4;
            continue;
        }
        // `extern template class Pass<Loop>;`
        if text == b"extern" && reader.text(index + 1) == b"template" {
            // The grammar knows an explicit instantiation of functions only.
            let end = (index..reader.tokens.len()).find(|at| reader.text(*at) == b";");
            if let Some(end) = end {
                blank(view, token.start, reader.tokens[end].start);
                index = end;
                continue;
            }
        }
        let behind = reader.behind_arguments(index);
        if scope != Scope::Code && scope != Scope::Enumerators && index > begin {
            if let Some(end) = trailing_attribute(&reader, begin, index) {
                blank(view, token.start, reader.tokens[end - 1].end);
                index = end;
                continue;
            }
        }
        if text == b"template" && index == begin {
            if let Some(end) = template_end(&reader, index) {
                begin = end;
                index = end;
                continue;
            }
        }
        if let (true, Some(behind)) = (is(ATTRIBUTES, text), behind) {
            blank(view, token.start, reader.tokens[behind - 1].end);
            if index == begin {
                begin = behind;
            }
            index = behind;
            continue;
        }
        let previous = index
            .checked_sub(1)
            .map_or(&b""[..], |before| reader.text(before));
        let member = matches!(previous, b"." | b"->" | b"::");

        if let Some(behind) = behind.filter(|_| !member) {
            let end = reader.tokens[behind - 1].end;
            let next = reader.text(behind);
            // A loop macro: `list_for_each(p, h) use(p);`.
            if scope == Scope::Code
                && loops(text)
                && next != b";"
                && put(view, token.start, end, b"if(1)")
            {
                begin = behind;
                index = behind;
                continue;
            }
            if matches!(text, b"typeof" | b"__typeof__" | b"__typeof")
                && put(view, token.start, end, b"int")
            {
                index = behind;
                continue;
            }
            if next == b"{" && reader.text(begin) == b"namespace" && index > begin {
                blank(view, token.start, end);
                index = behind;
                continue;
            }
            // `Py_DEPRECATED(3.7) PyAPI_FUNC(void) f(void);`: nothing but a
            // macro is called where a declaration begins.
            let called = scope == Scope::Declarations
                && reader.word(behind)
                && !is(AFTER_PARAMETERS, next)
                && !is(STATEMENT_WORDS, text)
                && !is(TYPE_WORDS, text);
            if index == begin && (called || reader.is_macro(index)) {
                if next == b"{" {
                    // `TEST(Suite, Name) {`, `SYSCALL_DEFINE1(…) {`.
                    let head: &[u8] = if scope == Scope::Code {
                        b"if(1)"
                    } else {
                        b"int f()"
                    };
                    if put(view, token.start, end, head) {
                        index = behind;
                        continue;
                    }
                } else if next == b"("
                    && scope != Scope::Code
                    && reader.partner[behind]
                        .is_some_and(|close| matches!(reader.text(close + 1), b"{" | b";"))
                {
                    // `JNI(void, run)(JNIEnv *env) {` names a function.
                    let name: &[u8] = if end - token.start >= 5 {
                        b"int f"
                    } else {
                        b"T f"
                    };
                    if put(view, token.start, end, name) {
                        index = behind;
                        continue;
                    }
                } else if reader.word(behind)
                    && reader.plain_name(behind)
                    && (matches!(reader.text(behind + 1), b";" | b"=" | b"," | b"[")
                        || (scope != Scope::Code && names_function(&reader, behind)))
                {
                    // `VEC(int) items;` and `PyAPI_FUNC(void) f(void);` are types.
                    if put(view, token.start, end, b"int") {
                        index = behind;
                        continue;
                    }
                } else if ends_itself(&reader, index, behind, scope) {
                    blank(view, token.start, end);
                    begin = behind;
                    index = behind;
                    continue;
                }
            }
            // Types as arguments: `NEW(struct item)`, `container_of(p, …)`.
            if (reader.is_macro(index) || is(TAKES_TYPES, text)) && !declares(&reader, index, begin)
            {
                name_types(&reader, view, index + 1, behind - 1);
            }
        } else if !member && reader.is_macro(index) && !gone.contains(&index) {
            let next = reader.text(index + 1);
            let alone = index == begin
                && (index + 1 == reader.tokens.len()
                    || matches!(next, b"}" | b"@")
                    || (scope != Scope::Code && matches!(next, b"~" | b"-"))
                    || (next == b"[" && reader.text(index + 2) == b"[")
                    || matches!(
                        next,
                        b"public"
                            | b"private"
                            | b"protected"
                            | b"signals"
                            | b"explicit"
                            | b"virtual"
                            | b"friend"
                            | b"static"
                            | b"template"
                            | b"using"
                            | b"typedef"
                    )
                    || (reader.word(index + 1) && spare(&reader, begin, index)));
            let inside = index != begin
                && (reader.word(index + 1)
                    || (scope != Scope::Code
                        && matches!(next, b";" | b"{" | b":" | b"=")
                        && reader.word(index - 1)))
                && spare(&reader, begin, index);
            // `typedef int (WINAPI *run)(void);`
            let inside = inside
                || (next == b"*"
                    && previous == b"("
                    && index >= begin + 2
                    && reader.partner[index - 1]
                        .is_some_and(|close| reader.text(close + 1) == b"(")
                    && (scope != Scope::Code || reader.text(begin) == b"typedef"));
            // `G_BEGIN_IGNORE` on a line of its own.
            let alone = alone
                || (index == begin
                    && scope != Scope::Code
                    && alone_on_line(&reader, index)
                    && reader.word(index + 1)
                    && (!reader.plain_name(index + 1) || reader.is_macro(index + 1)));
            // `Q_OBJECT` before `Q_PROPERTY(…)`.
            let alone = alone
                || (index == begin
                    && scope == Scope::Members
                    && reader.is_macro(index + 1)
                    && reader
                        .behind_arguments(index + 1)
                        .is_some_and(|behind| ends_itself(&reader, index + 1, behind, scope)));
            // `int f(IN char *b, int a __unused)`.
            let inside = inside
                || (scope != Scope::Code
                    && parameter_start(&reader, begin, index)
                        .is_some_and(|start| spare(&reader, start, index)));
            if (alone || inside || before_body(&reader, begin, index))
                && scope != Scope::Enumerators
            {
                blank(view, token.start, token.end);
                gone.insert(index);
                if index == begin {
                    begin = index + 1;
                }
            }
        }
        index += 1;
    }
    true
}

fn loops(word: &[u8]) -> bool {
    let lower = word.to_ascii_lowercase();
    find(&lower, 0, b"foreach").is_some() || find(&lower, 0, b"for_each").is_some()
}

fn access_label(reader: &Reader<'_>, begin: usize, colon: usize) -> bool {
    match colon - begin {
        1 => matches!(
            reader.text(begin),
            b"signals" | b"Q_SIGNALS" | b"public" | b"private" | b"protected"
        ),
        2 => {
            matches!(reader.text(begin), b"public" | b"private" | b"protected")
                && matches!(reader.text(begin + 1), b"slots" | b"Q_SLOTS")
        }
        _ => false,
    }
}

fn scope_of(reader: &Reader<'_>, begin: usize, brace: usize) -> Scope {
    if reader.text(begin) == b"namespace" {
        return Scope::Declarations;
    }
    if brace > begin && matches!(reader.text(brace - 1), b")" | b"=" | b"," | b"(") {
        return Scope::Code;
    }
    let mut parens = 0usize;
    let mut found = None;
    for index in begin..brace {
        match reader.text(index) {
            b"(" => parens += 1,
            b")" => parens = parens.saturating_sub(1),
            b"=" if parens == 0 => return Scope::Code,
            b"enum" if parens == 0 => return Scope::Enumerators,
            b"struct" | b"class" | b"union" if parens == 0 => found = Some(Scope::Members),
            b"namespace" => return Scope::Declarations,
            b"extern"
                if reader
                    .tokens
                    .get(index + 1)
                    .is_some_and(|token| token.kind == Kind::Text)
                    && index + 2 == brace =>
            {
                return Scope::Declarations
            }
            _ => {}
        }
    }
    // `struct item *f(void) {` ends with a bracket and was code above.
    found.unwrap_or(Scope::Code)
}

/// `f(void);` or `f(void) {` begins at `name`.
fn names_function(reader: &Reader<'_>, name: usize) -> bool {
    !reader.is_macro(name)
        && reader.behind_arguments(name).is_some_and(|behind| {
            matches!(reader.text(behind), b";" | b"{")
                || trailing_attribute(reader, name.saturating_sub(1), behind).is_some()
        })
}

/// Whether a macro call without a semicolon stands for whole declarations.
fn ends_itself(reader: &Reader<'_>, name: usize, behind: usize, scope: Scope) -> bool {
    let continues = matches!(
        reader.text(behind),
        b";" | b","
            | b")"
            | b"]"
            | b"="
            | b"."
            | b"->"
            | b"["
            | b"("
            | b"{"
            | b"?"
            | b":"
            | b"+"
            | b"-"
            | b"*"
            | b"/"
            | b"%"
            | b"<"
            | b">"
            | b"&"
            | b"|"
            | b"^"
            | b"!"
    );
    let objective_c = reader.text(behind) == b"-" && scope == Scope::Declarations;
    let attribute = reader.text(behind) == b"[" && reader.text(behind + 1) == b"[";
    if continues && !objective_c && !attribute {
        return false;
    }
    match scope {
        // In code a missing semicolon is the likelier explanation, unless the
        // macro is defined here and brings its own.
        Scope::Code => reader.defined.get(reader.text(name)) == Some(&true),
        _ => true,
    }
}

/// Whether the declaration that begins at `begin` has one name more than a
/// type and what it declares, so that the macro at `index` is an addition:
/// `static int __init setup(void)`, `API_EXPORT int f(void)`.
fn spare(reader: &Reader<'_>, begin: usize, index: usize) -> bool {
    let mut names = 0;
    let mut macros_before = 0;
    let mut typed = false;
    let mut tagged = false;
    let mut at = begin;
    while at < reader.tokens.len() {
        let word = reader.text(at);
        if reader.word(at) {
            if at > begin && reader.text(at - 1) == b"::" {
                // Part of the name before it.
            } else if matches!(word, b"struct" | b"class" | b"union" | b"enum") {
                tagged = true;
            } else if is(TYPE_WORDS, word) {
                typed = true;
            } else if word == b"operator" && at > index {
                // `API Flags operator&(Flags a);` names an operator.
                names += 1;
                break;
            } else if is(STATEMENT_WORDS, word) {
                if at < index || !matches!(word, b"final" | b"operator") {
                    // `API public:` or `return MACRO x`.
                    if at < index {
                        return false;
                    }
                    break;
                }
                break;
            } else if !is(QUALIFIERS, word) {
                names += 1;
                if at < index && reader.is_macro(at) {
                    macros_before += 1;
                }
            }
        } else if word == b"(" && at > begin && is(STATEMENT_WORDS, reader.text(at - 1)) {
            match reader.partner[at] {
                Some(close) => at = close,
                None => return false,
            }
        } else if word == b"::" {
            // `const ::a::b x;` begins a name of its own.
            if at == begin || is(QUALIFIERS, reader.text(at - 1)) {
                names += 1;
            }
        } else if word == b"<" && at > index {
            match angle_end(reader, at) {
                Some(end) => at = end - 1,
                None => break,
            }
        } else if !matches!(word, b"*" | b"&") {
            break;
        }
        at += 1;
    }
    if at <= index {
        return false;
    }
    let ending = reader.text(at);
    if matches!(ending, b"." | b"->" | b"+" | b"-" | b"/" | b"?" | b"<") {
        return false;
    }
    let body = matches!(ending, b"{" | b":");
    // `struct TAG name;` has two names, `struct NAME {` has one.
    let needed = if tagged {
        if body {
            1
        } else {
            2
        }
    } else if typed {
        1
    } else {
        2
    };
    names - macros_before > needed || (names > needed && macros_before == 0)
}

/// Words that may stand behind a parameter list without being a macro.
const AFTER_PARAMETERS: &[&[u8]] = &[
    b"const",
    b"volatile",
    b"noexcept",
    b"override",
    b"final",
    b"throw",
    b"requires",
    b"try",
    b"mutable",
    b"constexpr",
    b"consteval",
    b"asm",
    b"__asm__",
    b"__asm",
];

/// `int f(void) G_GNUC_MALLOC G_GNUC_ALLOC_SIZE(1);`: the end of the macro at
/// `index` when only macros stand between a declarator and its end.
fn trailing_attribute(reader: &Reader<'_>, begin: usize, index: usize) -> Option<usize> {
    let mut at = index;
    let mut first = None;
    loop {
        let word = reader.text(at);
        if !reader.word(at) {
            break;
        }
        let behind = reader.behind_arguments(at).unwrap_or(at + 1);
        if is(AFTER_PARAMETERS, word) {
            if at == index {
                return None;
            }
        } else if behind == at + 1 && !reader.is_macro(at) {
            return None;
        }
        first = first.or(Some(behind));
        at = behind;
    }
    if !matches!(reader.text(at), b";" | b"{" | b"," | b":") {
        return None;
    }
    // What stands before has to be a declarator of its own.
    let mut open = index;
    loop {
        let last = open.checked_sub(1).filter(|last| *last > begin)?;
        match reader.text(last) {
            b")" | b"]" => {
                open = reader.partner[last]?;
                if open > 0 && matches!(reader.text(open - 1), b"decltype" | b"alignas") {
                    return None;
                }
                return (open > begin && (reader.word(open - 1) || reader.text(open - 1) == b")"))
                    .then_some(first?);
            }
            word if is(AFTER_PARAMETERS, word) => open = last,
            _ if reader.is_macro(last) => open = last,
            _ => return None,
        }
    }
}

/// Whether the token at `index` is the only one on its line.
fn alone_on_line(reader: &Reader<'_>, index: usize) -> bool {
    let broken = |from: usize, to: usize| reader.source[from..to].contains(&b'\n');
    let token = reader.tokens[index];
    (index == 0 || broken(reader.tokens[index - 1].end, token.start))
        && reader
            .tokens
            .get(index + 1)
            .is_none_or(|next| broken(token.end, next.start))
}

/// The token behind `template <…>`.
fn template_end(reader: &Reader<'_>, template: usize) -> Option<usize> {
    (reader.text(template + 1) == b"<").then(|| angle_end(reader, template + 1))?
}

/// The token behind the angle brackets that open at `open`.
fn angle_end(reader: &Reader<'_>, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut at = open;
    while at < reader.tokens.len() {
        match reader.text(at) {
            b"<" => depth += 1,
            b">" => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(at + 1);
                }
            }
            b"(" | b"{" | b"[" => at = reader.partner[at]?,
            b";" | b")" | b"}" => return None,
            _ => {}
        }
        at += 1;
    }
    None
}

/// Whether `index` stands directly in the parentheses behind a name.
fn in_parameters(reader: &Reader<'_>, begin: usize, index: usize) -> bool {
    let mut at = index;
    while at > begin {
        match reader.text(at - 1) {
            b"(" => {
                return at >= 2 && reader.word(at - 2) && !is(STATEMENT_WORDS, reader.text(at - 2))
            }
            b")" | b"]" | b"}" => match reader.partner[at - 1] {
                Some(open) => at = open,
                None => return false,
            },
            b"{" | b";" => return false,
            _ => at -= 1,
        }
    }
    false
}

/// The first token of the parameter that holds `index`.
fn parameter_start(reader: &Reader<'_>, begin: usize, index: usize) -> Option<usize> {
    let mut at = index;
    while at > begin {
        match reader.text(at - 1) {
            b"," => return Some(at),
            b"(" => return (at >= 2 && reader.word(at - 2)).then_some(at),
            b")" | b"]" => at = reader.partner[at - 1]?,
            b"=" | b"{" | b"}" | b";" => return None,
            _ => at -= 1,
        }
    }
    None
}

/// `void f(void) NOEXCEPT {`: a macro between a head and its body.
fn before_body(reader: &Reader<'_>, begin: usize, index: usize) -> bool {
    index > begin
        && reader.text(index - 1) == b")"
        && matches!(reader.text(index + 1), b"{" | b";")
        && reader.partner[index - 1].is_some_and(|open| open > begin + 1 && reader.word(open - 1))
}

/// `API(int) f(void)`, `void name(struct item)`: the call declares something.
fn declares(reader: &Reader<'_>, name: usize, begin: usize) -> bool {
    name > begin && reader.word(name - 1) && !is(STATEMENT_WORDS, reader.text(name - 1))
}

/// Put a name where an argument is nothing but a type.
fn name_types(reader: &Reader<'_>, view: &mut [u8], open: usize, close: usize) {
    let mut from = open + 1;
    let mut depth = 0usize;
    for at in open + 1..=close {
        let text = reader.text(at);
        match text {
            b"(" | b"[" | b"{" => depth += 1,
            b")" | b"]" | b"}" if at < close => depth = depth.saturating_sub(1),
            _ => {}
        }
        if at == close || (depth == 0 && text == b",") {
            let argument = from..at;
            let typed = argument
                .clone()
                .any(|index| is(TYPE_WORDS, reader.text(index)));
            if typed
                && argument.clone().all(|index| {
                    reader.word(index) || matches!(reader.text(index), b"*" | b"&" | b"::")
                })
            {
                let start = reader.tokens[from].start;
                let end = reader.tokens[at - 1].end;
                put(view, start, end, b"x");
            }
            from = at + 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::txn::{syntax_counts, syntax_language_for_edit};
    use greppy_parser::Language;
    use std::path::Path;

    fn clean(name: &str, source: &str) -> bool {
        let language = syntax_language_for_edit(Path::new(name), b"", source.as_bytes());
        let counts = syntax_counts(language, source.as_bytes()).unwrap();
        counts.errors == 0 && counts.missing == 0
    }

    fn explain(name: &str, source: &str) -> String {
        let language = syntax_language_for_edit(Path::new(name), b"", source.as_bytes());
        let first = crate::txn::first_syntax_diagnostic(language, source.as_bytes());
        let views: Vec<_> = super::views(source.as_bytes())
            .into_iter()
            .map(|view| String::from_utf8_lossy(&view).into_owned())
            .collect();
        format!(
            "{name} as {}: {first:?}\n{}",
            language.name(),
            views.join("\n~~\n")
        )
    }

    #[test]
    fn common_macros_are_valid_c_and_cpp() {
        let mut failures = Vec::new();
        for (name, source) in [
            ("test.cpp", "TEST(Foo, Bar) {\n  EXPECT_EQ(1, 1);\n}\nTEST_F(Fix, Baz) { ASSERT_TRUE(x) << \"no\"; }\n"),
            ("jni.c", "JNIEXPORT jint JNICALL Java_a_b_c(JNIEnv *env, jobject o) { return 0; }\n"),
            ("qt.h", "#pragma once\nclass W : public QWidget {\n  Q_OBJECT\npublic:\n  explicit W(QWidget *p = nullptr);\nsignals:\n  void changed(int v);\npublic slots:\n  void set(int v);\n};\n"),
            ("fields.c", "#define FIELDS(X) X(int, a) X(char, b)\n#define DECL(t, n) t n;\nstruct s { FIELDS(DECL) };\n"),
            ("colors.c", "#define COLORS(X) X(RED) X(GREEN)\n#define E(n) n,\nenum c { COLORS(E) COUNT };\n"),
            ("paste.c", "#define JNI(ret, name) JNIEXPORT ret JNICALL Java_a_##name\nJNI(void, run)(void *env) { }\n"),
            ("py.c", "typedef struct { PyObject_HEAD\n  int x; } Foo;\nPyMODINIT_FUNC PyInit_foo(void) { return 0; }\n"),
            ("module.c", "static int __init foo_init(void) { return 0; }\nstatic void __exit foo_exit(void) { }\nmodule_init(foo_init);\nMODULE_LICENSE(\"GPL\");\nstatic DEFINE_MUTEX(lock);\n"),
            ("list.c", "void f(struct list_head *h) {\n  struct item *p;\n  list_for_each_entry(p, h, node) {\n    use(p);\n  }\n  list_for_each(p, h)\n    use(p);\n}\n"),
            ("call.c", "SYSCALL_DEFINE3(read, unsigned int, fd, char __user *, buf, size_t, count)\n{\n  return ksys_read(fd, buf, count);\n}\n"),
            ("attr.c", "#define API __attribute__((visibility(\"default\")))\nAPI int f(void);\nAPI int f(void) { return 1; }\n"),
            ("api.cpp", "class MYLIB_API Foo : public Bar {\npublic:\n  MYLIB_API int f();\n};\nMYLIB_API int g() { return 1; }\n"),
            ("unreal.h", "#pragma once\nUCLASS(Blueprintable)\nclass GAME_API AFoo : public AActor {\n  GENERATED_BODY()\npublic:\n  UPROPERTY(EditAnywhere, Category=\"x\")\n  int32 Health;\n  UFUNCTION(BlueprintCallable)\n  void Hit(int32 D);\n};\n"),
            ("space.cpp", "NAMESPACE_BEGIN(foo)\nint f() { return 1; }\nNAMESPACE_END(foo)\n"),
            ("loop.cpp", "void f(QList<int> l) {\n  foreach (int x, l) { use(x); }\n  Q_FOREACH (int y, l) use(y);\n  BOOST_FOREACH(int z, l) { use(z); }\n}\n"),
            ("both.c", "int f(int a) {\n#ifdef X\n  if (a) {\n#else\n  if (!a) {\n#endif\n    return 1;\n  }\n  return 0;\n}\n"),
            ("else.c", "void f(void) {\n#ifdef A\n  if (x)\n    a();\n  else\n#endif\n    b();\n}\n"),
            ("member.c", "struct s { int a; };\nstruct s *g(int *p) { return container_of(p, struct s, a); }\n"),
            ("type.c", "typeof(1) q;\n#define NEW(T) ((T *)malloc(sizeof(T)))\nvoid f(void) { struct s *p = NEW(struct s); int *q = NEW(int); }\n"),
            ("queue.c", "VEC(int) v;\nTAILQ_HEAD(head, entry) h;\nstruct entry { int v; TAILQ_ENTRY(entry) link; };\nvoid f(void) { struct entry *e; TAILQ_FOREACH(e, &h, link) { use(e); } }\n"),
            ("meta.h", "#pragma once\nclass W : public QObject {\n  Q_OBJECT\n  Q_PROPERTY(int v READ v WRITE setV NOTIFY changed)\n  Q_DISABLE_COPY(W)\n  explicit W();\n  Q_INVOKABLE void go();\nQ_SIGNALS:\n  void changed();\nprivate Q_SLOTS:\n  void on();\n};\n"),
            ("std.cpp", "template <typename T> _GLIBCXX_NODISCARD constexpr T f(T a) _GLIBCXX_NOEXCEPT { return a; }\n_LIBCPP_BEGIN_NAMESPACE_STD\nstruct x { int a; };\n_LIBCPP_END_NAMESPACE_STD\n"),
            ("zephyr.c", "static const struct device *d = DEVICE_DT_GET(DT_NODELABEL(uart0));\nK_THREAD_STACK_DEFINE(stack, 1024);\nK_MUTEX_DEFINE(m);\nstatic ALWAYS_INLINE void f(void) { ARG_UNUSED(d); }\n"),
            ("catch.cpp", "TEST_CASE(\"adds\", \"[math]\") {\n  SECTION(\"one\") {\n    REQUIRE(add(1, 2) == 3);\n  }\n}\nBENCHMARK(BM_add)->Range(1, 8);\n"),
            ("glib.c", "G_DEFINE_TYPE(Foo, foo, G_TYPE_OBJECT)\nG_BEGIN_DECLS\nstatic void foo_init(Foo *f) { }\nG_END_DECLS\n"),
            ("printf.c", "#include <inttypes.h>\nvoid f(uint64_t v) { printf(\"%\" PRIu64 \"\\n\", v); }\n"),
            ("asm.c", "static inline void nop(void) { __asm__ volatile(\"nop\" ::: \"memory\"); }\nstatic int v __attribute__((unused)) = 1;\n__declspec(dllexport) int g(void);\n"),
            ("params.c", "int f(int a __unused, IN char *b, OUT char *c) { return 0; }\nint g(const char *__restrict p);\n"),
            ("table.c", "#ifdef A\nstatic int f(int a)\n#else\nint f(int a, int b)\n#endif\n{ return a; }\nstatic const int t[] = {\n#include \"t.inc\"\n#ifdef B\n  1,\n#endif\n  2 };\n"),
            ("cond.c", "int f(int a) {\n  return a\n#ifdef X\n    + 1\n#endif\n    ;\n}\nint g(int a) {\n  if (a\n#ifdef Y\n      && h()\n#endif\n  ) return 1;\n  return 0;\n}\n"),
            ("vis.cpp", "namespace std _GLIBCXX_VISIBILITY(default)\n{\nint a;\n}\n"),
            ("attrs.h", "gpointer g_alloc (gsize n) G_GNUC_MALLOC G_GNUC_ALLOC_SIZE(1);\nextern int getopt (int c, char *const *v) __THROW __nonnull ((2, 3));\nint show(const char *f, ...) _chk_fmt (1, 2);\nstruct b { int v[4] __API_ALIGN; };\ntypedef struct _S S API_DEPRECATED;\n"),
            ("callback.c", "typedef BOOL (PASCAL *RUN)(int a);\ntypedef void (XMLCDECL *warn) (void *ctx, ...);\n"),
            ("since.h", "Py_DEPRECATED(3.7) PyAPI_FUNC(void) PyOS_AfterFork(void);\nPyAPI_FUNC(int) PyOS_x(void);\nG_GNUC_BEGIN_IGNORE_DEPRECATIONS\nstatic inline int f(void) { return 1; }\n__END_DECLS\n"),
            ("final.cpp", "class U_I18N_API StringSearch U_FINAL : public SearchIterator {\n  StringSearch() PROTOBUF_ALWAYS_INLINE;\n  int size() const Q_DECL_NOTHROW;\n};\n"),
            ("defaults.cpp", "struct O { int a; };\nvoid f(O o = {}, O p = {1}, bool * /*fast*/ = nullptr);\nenum : unsigned { A = 1 };\ntemplate <class T> class P {};\nextern template class P<int>;\n"),
            ("both.h", "#ifndef A_H\n#define A_H\n# ifdef __cplusplus\nextern \"C\" {\n# endif\nDECLARE_ITEM(A)\nDECLARE_ITEM(B)\nAPI int f(void);\n# if !defined(__cplusplus)\nint g(int restrict);\n# endif\n# ifdef __cplusplus\n}\n# endif\n#endif\n"),
            ("files.h", "extern FILE *open_it (FILE *f, const char *n) __THROW;\nint i2d_fp(BIO *b, const REQ *a);\n"),
            ("space2.cpp", "namespace std _GLIBCXX_VISIBILITY(default)\n{\n_GLIBCXX_BEGIN_NAMESPACE_VERSION\nnamespace filesystem\n{\n  _GLIBCXX14_CONSTEXPR int traits<char>::length() { return 0; }\n  inline _GLIBCXX_CONSTEXPR Flags operator&(Flags a, Flags b);\n  V8_EXPORT std::unique_ptr<v8::Platform> make(int n = 0);\n  extern PB_EXPORT const ::PB_NS::internal::Table table;\n}\n_GLIBCXX_END_NAMESPACE_VERSION\n}\n"),
            ("bits.cpp", "struct s { unsigned a : 2; uint16_t : 3; };\ntemplate <class T>\ndecltype(auto) go(T t) { return error(\"at 0x%\" PRIx64, t); }\n"),
            ("windows.c", "DWORD WINAPI run(LPVOID p) { HANDLE h = open(p); return 0; }\nBOOL ok;\nFILE *f(void);\n"),
        ] {
            if !clean(name, source) {
                failures.push(explain(name, source));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n----\n"));
    }

    #[test]
    fn broken_c_and_cpp_stay_refused() {
        let mut failures = Vec::new();
        for (name, source) in [
            ("a.c", "int f(void) { return 0;\n"),
            ("b.c", "API int v = ;\n"),
            ("c.cpp", "TEST(Foo, Bar) {\n  EXPECT_EQ(1, 1;\n}\n"),
            ("d.c", "#define D(t,n) t n;\nstruct s { D(int, a };\n"),
            ("e.cpp", "class API A { public: int f( { return 1; } };\n"),
            ("f.c", "JNI(void, run)(void *env { }\n"),
            ("g.c", "int f(int a) { if (a { return 1; } return 0; }\n"),
            ("h.h", "class W { Q_OBJECT public: void f(; };\n"),
            ("i.c", "struct s { int a }\nint b;\n"),
            ("j.c", "int g(void) { foo() bar(); }\n"),
            ("o.c", "#ifdef A\nint a;\n"),
            ("p.c", "int a;\n#endif\nAPI int f(void);\n"),
            ("q.cpp", "class W { Q_OBJECT\npublic\n  void f(); };\n"),
            ("r.c", "int f(int a, ) { return 0; }\n"),
            ("s.c", "int f(int a __unused int b) { return 0; }\n"),
            ("t.c", "static int v __attribute__((unused) = 1;\n"),
            ("u.cpp", "template <typename T API T f(T a);\n"),
            ("v.c", "int f(void) foo;\n"),
            ("w.c", "int f(void) G_MALLOC int g(void);\n"),
            ("x.cpp", "void f(O o = {);\n"),
            ("y.cpp", "void f() { int a = {; }\n"),
            ("z.cpp", "enum : { A };\n"),
            // A missing semicolon after a macro in code.
            (
                "k.cpp",
                "TEST(A, B) {\n  EXPECT_EQ(1, 1)\n  EXPECT_EQ(2, 2);\n}\n",
            ),
            // Every branch is checked.
            (
                "l.c",
                "int f(void) {\n#ifdef X\n  return 1;\n#else\n  return (2;\n#endif\n}\n",
            ),
            (
                "m.c",
                "int f(void) {\n#ifdef X\n  return (1;\n#else\n  return 2;\n#endif\n}\n",
            ),
            (
                "n.c",
                "#if A\nint a;\n#elif B\nint b = ;\n#else\nint c;\n#endif\n",
            ),
        ] {
            if clean(name, source) {
                failures.push(explain(name, source));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n----\n"));
    }

    #[test]
    fn a_view_keeps_length_and_lines() {
        let source =
            b"#if A\nAPI int f(\n  void);\n#else\nLIST(a,\n b) x;\n#endif\n// \xc3\xa4\nQ_OBJECT\n";
        for view in super::views(source) {
            assert_eq!(view.len(), source.len());
            let breaks = |text: &[u8]| -> Vec<usize> {
                (0..text.len()).filter(|at| text[*at] == b'\n').collect()
            };
            assert_eq!(breaks(&view), breaks(source));
        }
        for odd in [
            &b""[..],
            b"#",
            b"\"",
            b"'\\",
            b"#define",
            b"R\"(",
            b"/*",
            b"M(",
            b")",
            b"\\",
        ] {
            super::views(odd);
        }
        assert_eq!(syntax_counts(Language::C, b"int a;\n").unwrap().errors, 0);
    }
}
