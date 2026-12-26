//! Names used as a value: the function in `items.map(half)`, the handler in
//! `route("/", index)`, the constant in `wait(LIMIT)`.
//!
//! The passes of the single languages mostly note calls and types, and what
//! stands among the arguments of a call passed unseen. One pass for all of
//! them: every name that is neither bound around it, nor a member, a label or
//! a definition, is a use of what the index knows by that name.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use crate::up::Up;
use serde_json::json;
use tree_sitter::Node;

use crate::extract::{ExtractedEdge, ExtractionResult};

/// The property of a use of which the source says only that it is a member of
/// something: `half` in `x.half`.
pub const ACCESS: &str = "access";

/// What a kind of node means here. Grammars differ in the words they use, not
/// in what they say with them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Other,
    /// A name.
    Name,
    /// A name with a sign that belongs to it: `:half`.
    Symbol,
    /// A quoted text, which in PHP may name a function.
    Text,
    /// Has names of its own: a function.
    Scope,
    /// Binds the names in it.
    Binder,
    /// `x.half`: only what stands first is a value.
    Member,
    /// What stands first is called, the rest are arguments.
    Call,
    Assignment,
    /// A form of a Lisp, whose first word says what it is.
    List,
    /// `half[x]`: both are values.
    Element,
    /// `half:` in `each(half: 1)`.
    Label,
    /// Erlang's atoms: words that stand for themselves.
    Word,
    /// Holds no value: an import, a type, a comment.
    Skip,
}

struct Frame {
    class: Class,
    field: Option<&'static str>,
    /// Which of the named children of its parent it is.
    index: usize,
    kind: &'static str,
    /// The first word of a Lisp form.
    head: Range<usize>,
}

/// Languages whose files are lists of commands or data: a word in them is no
/// name of a value.
const WITHOUT: &[&str] = &[
    "bash",
    "zsh",
    "powershell",
    "tcl",
    "hcl",
    "make",
    "cmake",
    "sql",
    "purescript",
    "verilog",
    "html",
    "css",
    "scss",
    "json",
    "yaml",
    "toml",
    "markdown",
    "dockerfile",
    "xml",
];

fn class(language: &str, kind: &str) -> Class {
    let has = |part: &str| kind.contains(part);
    let ends = |part: &str| kind.ends_with(part);
    match (language, kind) {
        ("php", "name") | ("gdscript", "name") | ("haskell", "variable") => return Class::Name,
        ("erlang", "atom") => return Class::Word,
        ("php", "string_content") => return Class::Text,
        ("groovy", "type_identifier") => return Class::Binder,
        ("ocaml", "let_binding")
        | ("ocaml", "fun_expression")
        | ("elm", "value_declaration")
        | ("fsharp", "function_or_value_defn")
        | ("fsharp", "fun_expression")
        | ("haskell", "bind") => return Class::Scope,
        ("fsharp", "identifier_pattern") => return Class::Other,
        // `(value: string) => void` binds `value` for itself.
        ("typescript" | "tsx", "function_type" | "constructor_type") => return Class::Scope,
        ("swift", "init_declaration" | "subscript_declaration") => return Class::Scope,
        ("clojure", "list_lit") | ("scheme" | "racket" | "commonlisp", "list") => {
            return Class::List
        }
        _ => {}
    }
    match kind {
        "identifier"
        | "simple_identifier"
        | "shorthand_property_identifier"
        | "value_name"
        | "constant"
        | "sym_lit"
        | "symbol"
        | "lower_case_identifier" => return Class::Name,
        "simple_symbol" => return Class::Symbol,
        "infix_expression"
        | "do_block"
        | "block_argument"
        | "method_proc"
        | "value_expr"
        | "variable_expression" => return Class::Other,
        "payload"
        | "object_pattern"
        | "shorthand_field_identifier"
        | "signature"
        | "foreach_type"
        | "function_declaration_left"
        | "value_declaration_left" => return Class::Binder,
        "attribute"
        | "field_expression"
        | "dot"
        | "dot_expression"
        | "dot_index_expression"
        | "method_index_expression"
        | "extract_operator"
        | "property_expression"
        | "select_expression"
        | "long_identifier"
        | "value_qid" => return Class::Member,
        "enumerator" | "short_var_declaration" | "range_clause" => return Class::Assignment,
        "variable_name"
        | "use_declaration"
        | "using_directive"
        | "namespace_use_declaration"
        | "package_declaration"
        | "package_clause"
        | "export_clause"
        | "global_statement"
        | "nonlocal_statement" => return Class::Skip,
        _ => {}
    }
    if has("subscript")
        || matches!(
            kind,
            "array_access" | "element_access_expression" | "element_reference" | "index_expression"
        )
    {
        return Class::Element;
    }
    if ends("label") && !has("switch") && !has("case") {
        return Class::Label;
    }
    if has("import")
        || has("comment")
        || has("scoped")
        || has("qualified")
        || kind == "scope_resolution"
        || ends("type_arguments")
        || ends("type_annotation")
        || ends("type_identifier")
        || ends("_type") && !has("lambda")
    {
        return Class::Skip;
    }
    if has("param") || has("pattern") || has("binding") || ends("declarator") {
        return Class::Binder;
    }
    if has("member") || has("navigation_expression") || has("selector") || has("field_access") {
        return Class::Member;
    }
    let calls = (has("call") || has("invocation")) && !has("argument");
    let function = [
        "function",
        "method",
        "lambda",
        "closure",
        "func_literal",
        "constructor",
    ]
    .iter()
    .any(|word| has(word));
    let part = ["type", "signature", "body", "name", "reference"]
        .iter()
        .any(|word| has(word));
    if function && !calls && !part {
        return Class::Scope;
    }
    if calls && !has("reference") || kind == "application_expression" || kind == "new_expression" {
        return Class::Call;
    }
    if has("assign") {
        return Class::Assignment;
    }
    Class::Other
}

/// The property of a function that is a member of an object of JavaScript.
pub const KEY: &str = "key";

struct Use {
    name: Range<usize>,
    line: u32,
    scope: usize,
    /// `half` in `half.size()`.
    owner: bool,
    /// Only a function: the text alone would not say that it is one.
    function: bool,
}

/// Add the uses in the tree of `source` that `result` has not got.
pub(crate) fn add(
    language: &str,
    source: &[u8],
    root: Node<'_>,
    file_path: &str,
    result: &mut ExtractionResult,
) {
    if WITHOUT.contains(&language) {
        return;
    }
    let modules = result.imports.imports.iter();
    let modules = modules.filter(|row| row[2].is_empty());
    let mut pass = Pass {
        language,
        source,
        modules: modules.map(|row| row[0].clone()).collect(),
        classes: HashMap::new(),
        frames: Vec::new(),
        scopes: vec![Vec::new()],
        parents: vec![0],
        uses: Vec::new(),
        calls: Vec::new(),
        others: Vec::new(),
        members: Vec::new(),
        outside: Vec::new(),
        parameters: HashSet::new(),
        keys: HashSet::new(),
        apart: None,
    };
    pass.walk(root);
    pass.write(file_path, result);
}

/// Where a file writes a name and means a variable or a parameter of a
/// function by it.
#[derive(Default)]
pub struct Locals {
    pub sites: Vec<(usize, usize)>,
    /// Those of `sites` that are also the name of a member: `{ size }`.
    pub shorthand: Vec<usize>,
    /// The starts of those that name what a file or a module has: `{ run }` with
    /// a function `run` in JavaScript.
    pub open_shorthand: Vec<usize>,
    /// What is called with a parameter of that name: functions, and types by
    /// their constructor.
    pub takers: Vec<String>,
    /// `size` in `Box(size: 1)`, with what is called.
    pub labels: Vec<((usize, usize), String)>,
}

/// The places of `name` in the code of `tree` that mean a local variable, if it
/// is not the one that is defined at one of `own`.
pub fn locals(
    language: crate::Language,
    source: &[u8],
    tree: &tree_sitter::Tree,
    name: &str,
    own: &[(usize, usize)],
) -> Locals {
    let mut found = Locals::default();
    if WITHOUT.contains(&language.name()) || name.is_empty() {
        return found;
    }
    crate::up::remember(tree);
    let mut pass = Pass {
        language: language.name(),
        source,
        modules: HashSet::new(),
        classes: HashMap::new(),
        frames: Vec::new(),
        scopes: vec![Vec::new()],
        parents: vec![0],
        uses: Vec::new(),
        calls: Vec::new(),
        others: Vec::new(),
        members: Vec::new(),
        outside: Vec::new(),
        parameters: HashSet::new(),
        keys: HashSet::new(),
        apart: Some(Apart::default()),
    };
    pass.walk(tree.root_node());
    let is_name = |range: &Range<usize>| source.get(range.clone()) == Some(name.as_bytes());
    let place = |range: &Range<usize>| (range.start, range.end);
    let apart = pass.apart.take().unwrap_or_default();
    // Where each scope binds the name, which code that is for, and whether
    // another one is meant than the one at `own`.
    let root = tree.root_node();
    let bound: Vec<Vec<(Range<usize>, bool)>> = pass
        .scopes
        .iter()
        .map(|names| {
            let names = names.iter().filter(|(range, _)| is_name(range));
            let names: Vec<_> = names.map(|(range, _)| range).collect();
            let another = !names.iter().any(|range| own.contains(&place(range)));
            let covered = |range: &Range<usize>| match apart.parameters.contains(&range.start) {
                true => 0..usize::MAX,
                false => covers(pass.language, root, range),
            };
            names
                .into_iter()
                .map(|range| (covered(range), another))
                .collect()
        })
        .collect();
    let is_local = |at: usize, mut scope: usize| {
        while scope != 0 {
            if let Some((_, another)) = bound[scope].iter().find(|(range, _)| range.contains(&at)) {
                return *another;
            }
            scope = pass.parents[scope];
        }
        false
    };
    for (scope, names) in pass.scopes.iter().enumerate().skip(1) {
        if bound[scope].iter().any(|(_, another)| *another) {
            let names = names.iter().filter(|(range, _)| is_name(range));
            found.sites.extend(names.map(|(range, _)| place(range)));
            found.takers.extend(apart.heads[scope].iter().cloned());
        }
    }
    // In these a method and a variable of one name do not hide each other.
    let calls = match pass.language {
        "java" | "php" | "ruby" => &[][..],
        _ => &pass.calls,
    };
    for item in pass.uses.iter().chain(calls) {
        // `a.size` and `Box { size: 1 }` among the tokens of a macro.
        let before = source[..item.name.start].trim_ascii_end();
        let after = source[item.name.end..].trim_ascii_start();
        let member = before.ends_with(b".") && !before.ends_with(b"..")
            || pass.language == "rust" && after.starts_with(b":") && !after.starts_with(b"::");
        if is_name(&item.name) && !item.function && !member && is_local(item.name.start, item.scope)
        {
            found.sites.push(place(&item.name));
        }
    }
    let loose = apart.loose.iter().filter(|range| is_name(range));
    let loose = loose.map(place).filter(|site| !own.contains(site));
    found.sites.extend(loose);
    found.sites.sort_unstable();
    found.sites.dedup();
    let is_shorthand = |(start, end): &(usize, usize)| {
        root.descendant_for_byte_range(*start, *end)
            .is_some_and(|node| {
                node.kind().starts_with("shorthand_")
                    || node
                        .up()
                        .is_some_and(|around| around.kind() == "shorthand_field_initializer")
            })
    };
    let shorthand = found.sites.iter().filter(|site| is_shorthand(site));
    found.shorthand = shorthand.map(|(start, _)| *start).collect();
    crate::up::each(root, &mut |node| {
        if node.kind() == "shorthand_property_identifier"
            && is_name(&node.byte_range())
            && !found.shorthand.contains(&node.start_byte())
        {
            found.open_shorthand.push(node.start_byte());
        }
    });
    let labels = apart.labels.into_iter().filter(|(range, _)| is_name(range));
    found.labels = labels
        .map(|(range, called)| (place(&range), called))
        .collect();
    found
}

/// Whether `node` is a part of the name of a constructor in Dart, which starts
/// with the name of its class.
fn is_constructor_name(node: Node<'_>) -> bool {
    node.up()
        .is_some_and(|of| of.kind().ends_with("constructor_signature"))
}

/// The code in which a variable of a function that is bound at `name` is meant.
/// `let run = run(1); run + 2`: only the last one.
fn covers(language: &str, root: Node<'_>, name: &Range<usize>) -> Range<usize> {
    // Whether the value it gets may name the variable itself.
    let sees_itself = match language {
        "rust" | "go" | "kotlin" | "swift" | "lua" | "elixir" | "zig" => false,
        "c" | "cpp" | "java" | "csharp" | "dart" | "scala" => true,
        // A name is that of the whole block or function in these.
        "javascript" | "typescript" | "tsx" => true,
        _ => return 0..usize::MAX,
    };
    let is_js = matches!(language, "javascript" | "typescript" | "tsx");
    let Some(mut node) = root.descendant_for_byte_range(name.start, name.end) else {
        return 0..usize::MAX;
    };
    while let Some(around) = node.up() {
        let kind = around.kind();
        if is_js && kind == "variable_declaration" {
            // `var` is of the whole function.
            return 0..usize::MAX;
        }
        let holds = kind.contains("block")
            || kind.ends_with("body")
            || matches!(
                kind,
                "statements" | "statement_list" | "compound_statement" | "chunk"
            );
        if holds {
            let from = match sees_itself {
                _ if is_js => around.start_byte(),
                true => name.end,
                false => node.end_byte(),
            };
            return from..around.end_byte();
        }
        let controls = kind.split('_').any(|word| {
            matches!(
                word,
                "for"
                    | "foreach"
                    | "while"
                    | "if"
                    | "catch"
                    | "try"
                    | "using"
                    | "switch"
                    | "match"
                    | "when"
                    | "case"
                    | "arm"
            )
        });
        if controls && !kind.ends_with("pattern") {
            // `for run in run(1) { … }`: what comes after the value.
            let mut cursor = around.walk();
            let mut parts = Vec::new();
            if cursor.goto_first_child() {
                loop {
                    let part = cursor.node();
                    if part.is_named() && part.start_byte() >= node.end_byte() {
                        parts.push((part, cursor.field_name()));
                    }
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
            let is_value = |(_, field): &&(Node<'_>, Option<&str>)| {
                matches!(field, Some("right" | "value" | "collection" | "iterable"))
            };
            let is_arm = kind.contains("arm") || kind.contains("case") || kind.contains("when");
            let next = match parts.iter().find(|part| is_arm || !is_value(part)) {
                // Kotlin's grammar has no names for the parts.
                Some((_, None)) if kind.starts_with("for") => parts.last(),
                next => next,
            };
            let from = match next {
                // `if let run = run(1), run > 2` in Swift.
                Some((part, Some("condition"))) if language == "swift" => part.end_byte(),
                _ => next.map_or(name.end, |(part, _)| part.start_byte()),
            };
            let other = parts
                .iter()
                .find(|(_, field)| language == "rust" && *field == Some("alternative"));
            let body = parts
                .iter()
                .find(|(part, _)| language == "swift" && part.kind() == "statements");
            let to = match other {
                Some((part, _)) => part.start_byte(),
                _ if body.is_some() => body.map_or(0, |(part, _)| part.end_byte()),
                // Go's `for run := 0; run < 3; run++` has the block beside it.
                _ if kind == "for_clause" => around.up().map_or(0, |all| all.end_byte()),
                _ => around.end_byte(),
            };
            return from..to;
        }
        node = around;
    }
    0..usize::MAX
}

/// The name of the function `node` of JavaScript as a member of an object, which
/// nobody can use without the object, and the line that its definition starts in.
fn key_of(language: &str, source: &[u8], node: Node<'_>) -> Option<(u32, Range<usize>)> {
    if !matches!(language, "javascript" | "typescript" | "tsx") {
        return None;
    }
    let around = node.up()?;
    let (definition, name) = match (node.kind(), around.kind()) {
        ("method_definition", "object") => (node, node.child_by_field_name("name")?),
        ("method_definition", _) => return None,
        (_, "pair") => (around, around.child_by_field_name("key")?),
        (_, "assignment_expression") => {
            let member = around.child_by_field_name("left")?;
            let object = member.child_by_field_name("object")?;
            // `window.run = function () {}` makes `run()` known everywhere.
            if [&b"window"[..], b"globalThis", b"global", b"self"]
                .contains(&&source[object.byte_range()])
            {
                return None;
            }
            (around, member.child_by_field_name("property")?)
        }
        _ => return None,
    };
    Some((
        definition.start_position().row as u32 + 1,
        name.byte_range(),
    ))
}

/// What only [`locals`] asks for.
#[derive(Default)]
struct Apart {
    /// Parameters of a function without a body.
    loose: Vec<Range<usize>>,
    /// Where the other parameters start.
    parameters: HashSet<usize>,
    /// What the function of each scope is called by.
    heads: Vec<Vec<String>>,
    labels: Vec<(Range<usize>, String)>,
}

/// The last name in `node` that is not among type arguments: `Box` in
/// `new shop.Box<Item>`.
fn last_name(source: &[u8], node: Node<'_>) -> Option<String> {
    let text = std::str::from_utf8(source.get(node.byte_range())?).ok()?;
    let text = text.split(['<', '(', '[', '{']).next()?.trim_end();
    let name = text.rsplit(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'));
    name.into_iter()
        .next()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

/// The name that a definition of any language has.
fn name_of(node: Node<'_>) -> Option<Node<'_>> {
    let named = node.child_by_field_name("name");
    let signature = || node.child_by_field_name("signature").and_then(name_of);
    named.or_else(signature).or_else(|| {
        let mut cursor = node.walk();
        let found = node.named_children(&mut cursor).find(|child| {
            child.kind().ends_with("identifier") || child.kind().ends_with("signature")
        });
        match found {
            Some(child) if child.kind().ends_with("signature") => name_of(child),
            found => found,
        }
    })
}

/// What the function `node` is called by; a constructor by its type.
fn called_by(source: &[u8], node: Node<'_>) -> Vec<String> {
    let mut names: Vec<_> = name_of(node)
        .and_then(|name| last_name(source, name))
        .into_iter()
        .collect();
    let builds = ["constructor", "init"]
        .iter()
        .any(|word| node.kind().contains(word))
        || names.iter().any(|name| {
            matches!(
                &**name,
                "__init__" | "__new__" | "__construct" | "constructor" | "init" | "initialize"
            )
        });
    if builds {
        let mut around = node.up();
        while let Some(ty) = around {
            let is_type = ["class", "struct", "record", "object", "enum", "actor"]
                .iter()
                .any(|word| ty.kind().contains(word));
            if is_type && !ty.kind().contains("body") {
                names.extend(name_of(ty).and_then(|name| last_name(source, name)));
                break;
            }
            around = ty.up();
        }
    }
    names
}

struct Pass<'s> {
    language: &'s str,
    source: &'s [u8],
    /// What this file calls the modules that it imports.
    modules: HashSet<String>,
    classes: HashMap<u16, Class>,
    frames: Vec<Frame>,
    /// The names each scope binds; the first is the file.
    scopes: Vec<Vec<(Range<usize>, u32)>>,
    parents: Vec<usize>,
    uses: Vec<Use>,
    /// What is called by its name alone.
    calls: Vec<Use>,
    /// Where a name is written that is no use of a definition.
    others: Vec<(Range<usize>, u32)>,
    /// `half` in `x.half`: other passes know more of it.
    members: Vec<(Range<usize>, u32)>,
    /// `total` in a scope with `global total` or `nonlocal total`.
    outside: Vec<(usize, Range<usize>)>,
    /// Where the parameters start whose function has the same name.
    parameters: HashSet<usize>,
    /// `load` in `{ load() {} }` and `api.load = () => {}` of JavaScript, and
    /// the line that it starts in.
    keys: HashSet<(u32, Range<usize>)>,
    apart: Option<Apart>,
}

impl Pass<'_> {
    fn walk(&mut self, root: Node<'_>) {
        let mut cursor = root.walk();
        let mut scope = 0;
        let mut index = vec![0];
        loop {
            let node = cursor.node();
            let mut descend = false;
            if node.is_named() {
                let class = *self
                    .classes
                    .entry(node.kind_id())
                    .or_insert_with(|| class(self.language, node.kind()));
                let class = self.class_here(node, class);
                let frame = Frame {
                    class,
                    field: cursor.field_name(),
                    index: *index.last().unwrap_or(&0),
                    kind: node.kind(),
                    head: match (class, node.named_child(0)) {
                        (Class::List, Some(head)) => head.byte_range(),
                        _ => 0..0,
                    },
                };
                match class {
                    Class::Name | Class::Symbol | Class::Text | Class::Word => {
                        self.name(node, &frame, scope);
                    }
                    Class::Binder if node.child_count() == 0 => self.name(node, &frame, scope),
                    Class::Skip => {
                        let kind = node.kind();
                        if self.language == "python"
                            && matches!(kind, "global_statement" | "nonlocal_statement")
                        {
                            let mut names = node.walk();
                            let names = node.named_children(&mut names);
                            let names = names.map(|name| (scope, name.byte_range()));
                            self.outside.extend(names);
                        }
                    }
                    _ => descend = true,
                }
                if descend && cursor.goto_first_child() {
                    if self.has_scope(&frame) {
                        self.keys.extend(key_of(self.language, self.source, node));
                        self.scopes.push(Vec::new());
                        self.parents.push(scope);
                        scope = self.scopes.len() - 1;
                        if let Some(apart) = &mut self.apart {
                            apart.heads.resize(scope, Vec::new());
                            apart.heads.push(called_by(self.source, node));
                        }
                    }
                    self.frames.push(frame);
                    index.push(0);
                    continue;
                }
            }
            loop {
                if cursor.node().is_named() {
                    if let Some(index) = index.last_mut() {
                        *index += 1;
                    }
                }
                if cursor.goto_next_sibling() {
                    break;
                }
                if !cursor.goto_parent() {
                    return;
                }
                index.pop();
                if self
                    .frames
                    .pop()
                    .is_some_and(|frame| self.has_scope(&frame))
                {
                    scope = self.parents[scope];
                }
            }
        }
    }

    fn has_scope(&self, frame: &Frame) -> bool {
        let head = std::str::from_utf8(&self.source[frame.head.clone()]).unwrap_or("");
        frame.class == Class::Scope
            || frame.class == Class::List
                && (makes_function(head) || defines_name(head) || binds_names(head))
    }

    /// The kind says less than the sign or the word in some grammars.
    fn class_here(&self, node: Node<'_>, class: Class) -> Class {
        match (self.language, node.kind()) {
            ("elixir" | "r", "binary_operator") => {
                let sign = node
                    .child_by_field_name("operator")
                    .map(|sign| self.text(sign));
                match sign {
                    Some("=" | "<-" | "<<-") => Class::Assignment,
                    _ => class,
                }
            }
            ("elixir", "call") if self.elixir_definition(node) => Class::Scope,
            // A constant, not the name of one.
            ("gleam", "constant") => Class::Other,
            ("julia", "assignment")
                if node
                    .named_child(0)
                    .is_some_and(|left| left.kind() == "call_expression") =>
            {
                Class::Scope
            }
            _ => class,
        }
    }

    fn elixir_definition(&self, call: Node<'_>) -> bool {
        call.child_by_field_name("target").is_some_and(|target| {
            matches!(
                self.text(target),
                "def" | "defp" | "defmacro" | "defmacrop" | "defguard" | "defguardp"
            )
        })
    }

    fn text(&self, node: Node<'_>) -> &str {
        std::str::from_utf8(&self.source[node.byte_range()]).unwrap_or("")
    }

    fn name(&mut self, node: Node<'_>, own: &Frame, scope: usize) {
        let mut name = node.byte_range();
        let line = node.start_position().row as u32 + 1;
        let parent = self.frames.last().map_or("", |frame| frame.kind);
        let owner = own.index == 0
            && self
                .frames
                .last()
                .is_some_and(|frame| frame.class == Class::Member);
        let function = match own.class {
            Class::Symbol => {
                name.start += 1;
                self.names_a_method(node)
            }
            Class::Text => {
                let argument = self.frames.iter().rev().nth(1);
                argument.is_some_and(|frame| frame.kind == "argument")
            }
            _ => false,
        };
        if function {
            self.uses.push(Use {
                name,
                line,
                scope,
                owner,
                function,
            });
            return;
        }
        match own.class {
            Class::Symbol | Class::Text => return,
            Class::Word => {
                if parent.contains("clause") || !parent.contains("fun") {
                    self.others.push((name, line));
                } else {
                    // `fun half/1`
                    self.uses.push(Use {
                        name,
                        line,
                        scope,
                        owner,
                        function: true,
                    });
                }
                return;
            }
            _ => {}
        }
        let role = match self.role(node, own) {
            // `total = 2` after `global total`.
            Role::Bound if self.is_outside(node, scope) => Role::Value,
            // `factory Box.of(int size)` in Dart
            Role::Bound | Role::Defined if is_constructor_name(node) => Role::None,
            role => role,
        };
        if let (Some(_), Role::Label) = (&self.apart, &role) {
            let called = self.called_with(node).unwrap_or_default();
            if let Some(apart) = &mut self.apart {
                apart.labels.push((name.clone(), called));
            }
        }
        match role {
            // `const { load } = await import("./api")` names what is there.
            Role::Bound if self.apart.is_none() && self.is_the_same(node) => {}
            Role::Bound if self.is_fixture(node) => {
                if self.apart.is_none() {
                    self.scopes[scope].push((name.clone(), line));
                }
                self.uses.push(Use {
                    name,
                    line,
                    scope,
                    owner,
                    function: true,
                });
            }
            // Dart's `Box({this.size})`.
            Role::Bound if self.apart.is_some() && self.source[..name.start].ends_with(b".") => {}
            Role::Bound => {
                self.others.push((name.clone(), line));
                if self.language == "dart" {
                    // `(half) => f(half)` is read as `((half) => f)(half)`.
                    let lambda = |frame: &Frame| frame.kind == "function_expression";
                    if self.frames.iter().any(lambda) {
                        self.scopes[self.parents[scope]].push((name.clone(), line));
                    }
                }
                let mut frames = self.frames.iter().rev();
                let is_parameter = frames
                    .find(|frame| frame.kind.contains("param"))
                    .is_some_and(|frame| !frame.kind.contains("catch"));
                if is_parameter && self.apart.is_none() {
                    self.parameters.insert(name.start);
                }
                match &mut self.apart {
                    Some(apart) if scope == 0 && is_parameter => apart.loose.push(name),
                    apart => {
                        if let Some(apart) = apart.as_mut().filter(|_| is_parameter) {
                            apart.parameters.insert(name.start);
                        }
                        self.scopes[scope].push((name, line));
                    }
                }
            }
            Role::Defined if self.apart.is_some() => {}
            // The name of a function belongs to the scope around it.
            Role::Defined => {
                self.others.push((name.clone(), line));
                self.scopes[self.parents[scope]].push((name, line));
            }
            Role::Value => self.uses.push(Use {
                name,
                line,
                scope,
                owner,
                function,
            }),
            Role::Called => self.calls.push(Use {
                name,
                line,
                scope,
                owner,
                function,
            }),
            Role::Label => self.others.push((name, line)),
            Role::Member => self.members.push((name, line)),
            Role::None => {}
        }
    }

    fn is_outside(&self, node: Node<'_>, scope: usize) -> bool {
        self.outside.iter().any(|(of, name)| {
            *of == scope && self.source[name.clone()] == *self.text(node).as_bytes()
        })
    }

    /// `Box` for `size` in `Box(size: 1)`.
    fn called_with(&self, label: Node<'_>) -> Option<String> {
        let mut around = label.up();
        for _ in 0..6 {
            let call = around?;
            let kind = call.kind();
            if class(self.language, kind) == Class::Call && !kind.contains("suffix")
                || kind.contains("creation")
                || kind.contains("constructor_invocation")
            {
                let called = ["function", "constructor", "type", "method", "name"]
                    .iter()
                    .find_map(|field| call.child_by_field_name(field))
                    .or_else(|| call.named_child(0))?;
                return last_name(self.source, called);
            }
            around = call.up();
        }
        None
    }

    /// Or `const load = api.load`, the same under the same name.
    fn is_the_same(&self, name: Node<'_>) -> bool {
        let mut node = Some(name);
        for _ in 0..4 {
            node = node.and_then(|node| node.up());
            let right = node.and_then(|node| {
                node.child_by_field_name("value")
                    .or_else(|| node.child_by_field_name("right"))
            });
            let Some(right) = right else { continue };
            let text = self.text(right);
            let text = text.strip_prefix("await ").unwrap_or(text);
            let member = text.strip_suffix(self.text(name)).unwrap_or("");
            let path = |part: &str| {
                part.chars()
                    .all(|c| c.is_alphanumeric() || "_$.".contains(c))
            };
            return text.starts_with("import(")
                || text.starts_with("require(")
                || self.modules.contains(text)
                || member.ends_with('.') && path(member);
        }
        false
    }

    /// pytest hands a test and a fixture what the fixtures named by their
    /// parameters return.
    fn is_fixture(&self, parameter: Node<'_>) -> bool {
        if self.language != "python" {
            return false;
        }
        let list = parameter.up().filter(|list| list.kind() == "parameters");
        let Some(function) = list.and_then(|list| list.up()) else {
            return false;
        };
        let name = function.child_by_field_name("name");
        let around = function
            .up()
            .filter(|around| around.kind() == "decorated_definition");
        let mut decorators = around.map(crate::receivers::named).unwrap_or_default();
        decorators.retain(|part| part.kind() == "decorator");
        let decorators: Vec<_> = decorators.iter().map(|part| self.text(*part)).collect();
        let is_test = name.is_some_and(|name| self.text(name).starts_with("test_"));
        if !is_test && !decorators.iter().any(|text| text.contains("fixture")) {
            return false;
        }
        // `@mock.patch("shop.total")` fills in the first ones, and
        // `parametrize("total, size", ..)` those that it names.
        let word = self.text(parameter);
        let is_named = |text: &&str| {
            let names = text.split(['"', '\'']).nth(1).unwrap_or("");
            text.contains("parametrize(") && names.split(',').any(|name| name.trim() == word)
        };
        let mocks = decorators.iter().filter(|text| {
            (text.contains("patch(") || text.contains("patch.object(")) && !text.contains("new=")
        });
        let before = list.map(crate::receivers::named).unwrap_or_default();
        let before = before.iter().take_while(|other| **other != parameter);
        let before = before.filter(|other| self.text(**other) != "self").count();
        before >= mocks.count() && !decorators.iter().any(is_named)
    }

    fn role(&self, node: Node<'_>, own: &Frame) -> Role {
        if own.class == Class::Binder && self.language == "groovy" {
            // An untyped parameter is read as a type.
            let parameter = self.frames.iter().any(|frame| frame.kind.contains("param"));
            return if parameter { Role::Bound } else { Role::None };
        }
        if node.kind() == "shorthand_field_identifier" {
            return Role::Bound;
        }
        // `if let half = …` in Swift.
        if own.field == Some("bound_identifier") {
            return Role::Bound;
        }
        let mut child = own;
        // `half.size()`: the name is a value whatever is done with the member.
        let mut owner = false;
        let has_receiver = node.up().is_some_and(|call| {
            ["object", "receiver"]
                .iter()
                .any(|field| call.child_by_field_name(field).is_some())
        });
        let called = if has_receiver {
            Role::None
        } else {
            Role::Called
        };
        let of_owner = |owner: bool, role: Role| if owner { Role::Value } else { role };
        for (depth, frame) in self.frames.iter().rev().enumerate() {
            let (first, direct) = (child.index == 0, depth == 0);
            let field = child
                .field
                .filter(|_| self.language != "clojure")
                .unwrap_or("");
            let kind = frame.kind;
            // `<Box/>` is no definition of `Box`, and has a use of its own.
            if kind.starts_with("jsx_") && field == "name" {
                return Role::None;
            }
            match frame.class {
                Class::Label => return Role::Label,
                Class::Element => return Role::Value,
                Class::Member => {
                    let member = matches!(field, "member" | "property" | "field" | "suffix");
                    if !first || member {
                        return Role::Member;
                    }
                    // `Module.half` in one node, and `half` alone in the same.
                    owner |= child_has_sibling(node, depth);
                    child = frame;
                    continue;
                }
                Class::List => match self.lisp(depth, child.index, own.index) {
                    Some(role) => return role,
                    None => {
                        child = frame;
                        continue;
                    }
                },
                _ => {}
            }
            // Without a declaration before it `half = 2` binds only here.
            let declares = frame.class != Class::Assignment
                || matches!(
                    kind,
                    "enumerator" | "short_var_declaration" | "range_clause"
                )
                || kind.contains("declaration")
                || matches!(
                    self.language,
                    "python" | "ruby" | "julia" | "r" | "elixir" | "crystal" | "matlab"
                );
            let around = self.frames.iter().rev().nth(depth + 1);
            let assigned = if around.is_some_and(|frame| frame.kind.contains("argument")) {
                // Scala's `each(half = 1)`.
                Role::Label
            } else if declares {
                Role::Bound
            } else {
                Role::Value
            };
            let labelled = kind.contains("argument")
                || kind.contains("named")
                || kind.contains("field") && !kind.contains("declaration")
                || kind == "pair";
            match field {
                "value" | "default" | "default_value" | "body" | "right" | "initializer"
                | "arguments" | "argument" | "condition" | "object" | "receiver" | "operand"
                | "rhs" | "expression" => return Role::Value,
                "key" => return Role::Label,
                "type" | "return_type" | "alias" | "superclass" | "superclasses" | "suffix" => {
                    return Role::None
                }
                "method" if kind == "method_proc" => return Role::Value,
                "function" | "constructor" | "macro" | "target" => {
                    let around = self.frames.iter().rev().skip(depth + 1);
                    if self.is_definition(frame, around) {
                        return Role::Defined;
                    }
                    return of_owner(owner, called);
                }
                "method" | "name" if frame.class == Class::Call => return of_owner(owner, called),
                "method" => return Role::None,
                "name" if matches!(kind, "value_expr" | "variable_expression") => {}
                // Haskell's `module M (half) where`.
                "variable" if kind == "export" => return Role::Value,
                "declarator" if kind == "type_definition" => return Role::None,
                "name" if labelled => return Role::Label,
                "name" | "pattern" if frame.class == Class::Scope => return Role::Defined,
                "name" | "pattern" | "declarator" | "parameters" | "parameter" | "variable"
                | "universal" => return Role::Bound,
                "left" | "lhs"
                    if frame.class == Class::Assignment
                        || !kind.contains("binary") && !kind.contains("infix") =>
                {
                    return of_owner(owner, assigned)
                }
                _ => {}
            }
            match frame.class {
                Class::Binder if first && kind.ends_with("declaration_left") => {
                    return Role::Defined
                }
                Class::Binder => return Role::Bound,
                Class::Scope if direct && !kind.contains("expression") => {
                    return if kind.contains("arrow") {
                        Role::Bound
                    } else {
                        Role::Defined
                    };
                }
                Class::Scope if first && kind.contains("arrow") => return Role::Bound,
                Class::Scope => return Role::Value,
                Class::Assignment if first => return of_owner(owner, assigned),
                Class::Call => {
                    let around = self.frames.iter().rev().skip(depth + 1);
                    if self.is_definition(frame, around) {
                        return if first { Role::Defined } else { Role::Bound };
                    }
                    return if first {
                        of_owner(owner, called)
                    } else {
                        Role::Value
                    };
                }
                _ => {}
            }
            if direct && first && node.next_named_sibling().is_some() {
                // `each(on = half)` in Kotlin and Julia.
                if matches!(kind, "value_argument" | "named_argument") {
                    return Role::Label;
                }
                if kind.ends_with("variable_declaration") {
                    return Role::Bound;
                }
            }
            if kind.ends_with("variable_declaration") && first {
                return Role::Bound;
            }
            if kind.ends_with("block")
                || kind.ends_with("statement")
                || kind.ends_with("statements")
            {
                return Role::Value;
            }
            child = frame;
        }
        Role::Value
    }

    /// `run(x)` in `def run(x) do` and in Julia's `run(x) = x`.
    fn is_definition<'f>(&self, call: &Frame, mut around: impl Iterator<Item = &'f Frame>) -> bool {
        match self.language {
            "julia" => around.next().is_some_and(|frame| {
                frame.kind == "signature"
                    || call.index == 0 && frame.class == Class::Scope && frame.kind == "assignment"
            }),
            "elixir" => around
                .find(|frame| frame.kind != "binary_operator" && frame.kind != "arguments")
                .is_some_and(|frame| frame.class == Class::Scope && frame.kind == "call"),
            _ => false,
        }
    }

    /// The place `index` of the form that is the frame at `depth`, or nothing
    /// if the forms around it decide.
    fn lisp(&self, depth: usize, index: usize, own: usize) -> Option<Role> {
        let at = |depth: usize| self.frames.iter().rev().nth(depth);
        let head = |depth: usize| {
            let frame = at(depth).filter(|frame| frame.class == Class::List)?;
            std::str::from_utf8(&self.source[frame.head.clone()]).ok()
        };
        let child = |depth: usize| at(depth).map_or(0, |frame| frame.index);
        let this = head(depth).unwrap_or("");
        if index == 0 {
            // `(half x)` in `(define (half x) …)`, `(x y)` in `(lambda (x y) …)`
            // and `(x 2)` in `(let ((x 2)) …)`.
            let around = head(depth + 1).unwrap_or("");
            let second = child(depth) == 1;
            if second && around == "define" {
                return Some(Role::Defined);
            }
            if second && (makes_function(around) || binds_names(around)) {
                return Some(Role::Bound);
            }
            if child(depth + 1) == 1 && head(depth + 2).is_some_and(binds_names) {
                return Some(Role::Bound);
            }
            return Some(Role::Called);
        }
        if index == 1 && defines_name(this) {
            return Some(Role::Defined);
        }
        let around = head(depth + 1).unwrap_or("");
        if child(depth) == 1 && (makes_function(around) || around == "define") {
            return Some(Role::Bound);
        }
        // Clojure's `[x y]` of a function and `[x 2, y 3]` of a `let`.
        let vector = depth.checked_sub(1).and_then(at);
        if let Some(vector) = vector.filter(|frame| frame.kind == "vec_lit") {
            let place = depth.checked_sub(2).and_then(at).map(|frame| frame.index);
            if makes_function(this) {
                return Some(Role::Bound);
            }
            if binds_names(this) && vector.index == 1 {
                let place = place.unwrap_or(own);
                return Some(if place % 2 == 0 {
                    Role::Bound
                } else {
                    Role::Value
                });
            }
        }
        Some(Role::Value)
    }

    /// Ruby's `method(:half)`, and Rails' `before_action :login`.
    fn names_a_method(&self, node: Node<'_>) -> bool {
        let Some(call) = node.up().and_then(|arguments| arguments.up()) else {
            return false;
        };
        let Some(called) = call.child_by_field_name("method") else {
            return false;
        };
        let called = std::str::from_utf8(&self.source[called.byte_range()]).unwrap_or("");
        matches!(
            called,
            "method" | "send" | "public_send" | "__send__" | "helper_method" | "validate"
        ) || ["before_", "after_", "around_"]
            .iter()
            .any(|start| called.starts_with(start))
    }

    fn write(self, file_path: &str, result: &mut ExtractionResult) {
        let text =
            |range: &Range<usize>| std::str::from_utf8(&self.source[range.clone()]).unwrap_or("");
        for (line, name) in &self.keys {
            let is_key = |node: &&mut crate::ExtractedNode| {
                node.label == "Function" && node.start_line == *line && node.name == text(name)
            };
            for node in result.nodes.iter_mut().filter(is_key) {
                node.properties[KEY] = json!(true);
            }
        }
        let mut definitions: Vec<_> = result
            .nodes
            .iter()
            .filter(|node| holds_code(&node.label))
            .map(|node| (node.start_line, node.end_line, &*node.qualified_name))
            .collect();
        // Of two definitions around a line the later one is the inner one.
        definitions.sort_by_key(|(start, end, _)| (*start, std::cmp::Reverse(*end)));
        let nested: HashSet<(u32, &str)> = result
            .nodes
            .iter()
            .filter(|node| holds_code(&node.label))
            .map(|node| (node.start_line, &*node.name))
            .collect();
        // Name → where the scope binds it first. A function in a function is a
        // definition, and an import in one names what it imports.
        let bound: Vec<HashMap<&str, usize>> = self
            .scopes
            .iter()
            .map(|names| {
                let mut first = HashMap::new();
                for (range, line) in names {
                    let name = text(range);
                    // `def half(half):` has both in one line.
                    if !nested.contains(&(*line, name)) || self.parameters.contains(&range.start) {
                        let at = first.entry(name).or_insert(range.start);
                        *at = (*at).min(range.start);
                    }
                }
                first
            })
            .collect();
        let defined: HashSet<&str> = result
            .nodes
            .iter()
            .filter(|node| node.properties.get(KEY).is_none())
            .map(|node| &*node.name)
            .collect();
        let named_here: HashSet<(u32, &str)> = result
            .nodes
            .iter()
            .map(|node| (node.start_line, &*node.name))
            .collect();
        // A use is local when a scope around it binds the name; what the file
        // itself binds is a definition if the index knows it as one.
        let local = |item: &Use| {
            let name = text(&item.name);
            let mut scope = item.scope;
            while scope != 0 {
                if bound[scope].contains_key(name) {
                    return true;
                }
                scope = self.parents[scope];
            }
            bound[0].contains_key(name) && !defined.contains(name)
        };
        let (locals, uses): (Vec<_>, Vec<_>) = self
            .uses
            .iter()
            .partition(|item| !item.function && local(item));
        let members: HashSet<(u32, &str)> = self
            .members
            .iter()
            .map(|(name, line)| (*line, text(name)))
            .collect();
        // Here a name alone is never a member of a class.
        let bare = matches!(
            self.language,
            "python" | "javascript" | "typescript" | "tsx" | "go" | "rust" | "c" | "lua" | "php"
        );
        let uses_here: HashSet<(u32, &str)> = uses
            .iter()
            .map(|item| (item.line, text(&item.name)))
            .collect();
        let names_here: HashSet<(u32, &str)> = uses
            .iter()
            .filter(|item| !item.function)
            .map(|item| (item.line, text(&item.name)))
            .collect();
        // What stands before a name in the tokens of a Rust macro.
        let mut paths: HashMap<(u32, &str), Option<String>> = HashMap::new();
        if self.language == "rust" {
            for item in &uses {
                let path = rust_path_to(self.source, &item.name);
                let place = (item.line, text(&item.name));
                let known = paths.entry(place).or_insert_with(|| path.clone());
                if *known != path {
                    *known = None;
                }
            }
        }
        // In these, a method and a variable of one name do not hide each other.
        let apart = matches!(self.language, "java" | "php" | "ruby");
        // `let half = half(2)` still calls the function.
        let calls_local = |item: &&Use| {
            let name = text(&item.name);
            let before = |scope: usize| {
                bound[scope].get(name).is_some_and(|at| {
                    *at < item.name.start && self.source[*at..item.name.start].contains(&b'\n')
                })
            };
            let mut scope = item.scope;
            while scope != 0 && !apart {
                if before(scope) {
                    return true;
                }
                scope = self.parents[scope];
            }
            false
        };
        let (no_calls, calls): (Vec<_>, Vec<_>) = self.calls.iter().partition(calls_local);
        let no_use: HashSet<(u32, &str)> = self
            .others
            .iter()
            .map(|(name, line)| (*line, text(name)))
            .chain(
                locals
                    .iter()
                    .chain(&no_calls)
                    .map(|item| (item.line, text(&item.name)))
                    // `this.half = half`
                    .filter(|place| !members.contains(place)),
            )
            .filter(|place| !uses_here.contains(place))
            .collect();
        let calls_here: HashSet<(u32, &str)> = calls
            .iter()
            .map(|item| (item.line, text(&item.name)))
            .collect();
        let no_call: HashSet<(u32, &str)> = self
            .others
            .iter()
            .map(|(name, line)| (*line, text(name)))
            .chain(no_calls.iter().map(|item| (item.line, text(&item.name))))
            .filter(|place| !calls_here.contains(place) && !uses_here.contains(place))
            .collect();
        // `half` in `x.half` and `x->half`, and in C's `{ .half = 1 }`.
        let mut owned_names: HashMap<u32, HashSet<String>> = HashMap::new();
        let written = result.edges.iter();
        let written = written.filter(|edge| matches!(&*edge.edge_type, "USAGE" | "USES"));
        let lines_used: HashSet<u32> = written.map(|edge| edge.line).collect();
        let lines = self.source.split(|byte| *byte == b'\n');
        for (line, text) in (1..).zip(lines) {
            if lines_used.contains(&line) {
                let names = names_with_owner(text);
                if !names.is_empty() {
                    owned_names.insert(line, names);
                }
            }
        }
        result.edges.retain_mut(|edge| {
            // Only what was read from the name alone; a receiver, a field
            // access and a path say more.
            let (key, wrong) = match &*edge.edge_type {
                "USAGE" | "USES" => ("ref_name", &no_use),
                "CALLS" => ("callee_name", &no_call),
                _ => return true,
            };
            let plain = edge.properties.as_object().is_some_and(|properties| {
                properties.keys().all(|key| {
                    matches!(
                        &**key,
                        "ref_name"
                            | "line"
                            | "preserve_reference_kind"
                            | "callee_name"
                            | "callee_text"
                            | crate::reads::PLACES
                    )
                })
            });
            let name = edge.properties.get(key).and_then(|name| name.as_str());
            let place = (edge.line, name.unwrap_or(""));
            if plain && wrong.contains(&place) {
                return false;
            }
            if plain && edge.edge_type != "CALLS" && !names_here.contains(&place) {
                let owned = owned_names.get(&edge.line);
                if owned.is_some_and(|names| names.contains(name.unwrap_or(""))) {
                    edge.properties[ACCESS] = json!(true);
                }
            }
            let name = edge.properties.get(key).and_then(|name| name.as_str());
            let place = (edge.line, name.unwrap_or(""));
            let alone = names_here.contains(&place) && !members.contains(&place);
            if plain && bare && edge.edge_type == "USAGE" && alone {
                match paths.get(&place).cloned().flatten() {
                    Some(path) => edge.properties["ref_path"] = json!(path),
                    None => edge.properties["bare"] = json!(true),
                }
            }
            true
        });
        let mut seen: HashSet<(u32, &str)> = result
            .edges
            .iter()
            .filter_map(|edge| {
                let key = match &*edge.edge_type {
                    "CALLS" => "callee_name",
                    "USAGE" | "USES" => "ref_name",
                    _ => return None,
                };
                Some((edge.line, edge.properties.get(key)?.as_str()?))
            })
            .collect();
        let mut edges = Vec::new();
        for item in uses {
            let name = text(&item.name);
            let is_name = name.chars().any(char::is_alphabetic)
                && name
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '-' | '?' | '!'));
            if item.owner && self.modules.contains(name) {
                continue;
            }
            if !is_name
                || named_here.contains(&(item.line, name))
                    && !is_after_name(self.language, self.source, &item.name)
            {
                continue;
            }
            if !seen.insert((item.line, name)) {
                continue;
            }
            let after = definitions.partition_point(|(start, ..)| *start <= item.line);
            let around = definitions[..after]
                .iter()
                .rev()
                .find(|(_, end, _)| *end >= item.line);
            let mut properties = json!({ "ref_name": name });
            if item.function {
                properties["ref_function"] = json!(true);
            }
            if let Some(path) = paths.get(&(item.line, name)).cloned().flatten() {
                properties["ref_path"] = json!(path);
            } else if bare && !item.function {
                properties["bare"] = json!(true);
            }
            // These two languages keep uses of values and of types apart.
            let apart = matches!(self.language, "kotlin" | "ruby");
            if apart {
                properties["preserve_reference_kind"] = json!(true);
            }
            edges.push(ExtractedEdge {
                edge_type: if apart { "USES" } else { "USAGE" }.into(),
                source_qualified_name: around.map_or_else(
                    || format!("{file_path}::__file__"),
                    |(_, _, name)| (*name).to_string(),
                ),
                target_qualified_name: format!("{file_path}::__ref__::{name}"),
                file_path: file_path.to_string(),
                line: item.line,
                properties,
            });
        }
        result.edges.extend(edges);
    }
}

/// Whether the line has the name at `place` before it, too, as in
/// `class Box(val next: Box)`, where the first one is the definition. Grammars of
/// C take the last name of a `typedef` for a use.
pub(crate) fn is_after_name(language: &str, source: &[u8], place: &Range<usize>) -> bool {
    let line = source[..place.start]
        .iter()
        .rposition(|byte| *byte == b'\n');
    let before = &source[line.map_or(0, |at| at + 1)..place.start];
    let is_part =
        |byte: &u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || *byte >= 0x80;
    !matches!(language, "c" | "cpp" | "objc")
        && before
            .split(|byte| !is_part(byte))
            .any(|word| word == &source[place.clone()])
}

/// `mpsc::channel` for the `channel` at `name`, and nothing for a name alone or
/// behind `Vec::<u8>::`.
fn rust_path_to(source: &[u8], name: &Range<usize>) -> Option<String> {
    let is_part = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte >= 0x80;
    let mut start = name.start;
    while let Some(before) = source[..start].strip_suffix(b"::") {
        let first = before.iter().rposition(|byte| !is_part(byte));
        let first = first.map_or(0, |at| at + 1);
        if first == before.len() {
            return None;
        }
        start = first;
    }
    let path = source.get(start..name.end).filter(|_| start < name.start)?;
    std::str::from_utf8(path).ok().map(str::to_string)
}

/// The names in `line` that stand behind a dot or an arrow.
fn names_with_owner(line: &[u8]) -> HashSet<String> {
    let line = String::from_utf8_lossy(line);
    let mut names = HashSet::new();
    let signs = [".", "->"].iter();
    for (at, sign) in signs.flat_map(|sign| line.match_indices(sign)) {
        let after = line[at + sign.len()..].trim_start();
        let is_part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$');
        let end = after.find(|c| !is_part(c)).unwrap_or(after.len());
        if end > 0 {
            names.insert(after[..end].to_string());
        }
    }
    names
}

/// Whether something follows the part of `node`'s ancestor that is `depth`
/// steps above it.
fn child_has_sibling(node: Node<'_>, depth: usize) -> bool {
    let mut part = node;
    for _ in 0..depth {
        let Some(parent) = part.up() else {
            return false;
        };
        part = parent;
    }
    part.next_named_sibling().is_some()
}

enum Role {
    /// Another name with the same letters.
    Bound,
    /// The same of the function that the innermost scope is.
    Defined,
    Label,
    Value,
    Called,
    /// `half` in `x.half`.
    Member,
    /// No name of its own: a member, a type.
    None,
}

fn makes_function(head: &str) -> bool {
    matches!(
        head,
        "defn" | "defn-" | "defmacro" | "defmethod" | "fn" | "lambda" | "λ" | "defun"
    )
}

fn defines_name(head: &str) -> bool {
    head.starts_with("def")
}

fn binds_names(head: &str) -> bool {
    let plain = head.trim_end_matches('*');
    matches!(
        plain,
        "let"
            | "letrec"
            | "loop"
            | "for"
            | "doseq"
            | "when-let"
            | "if-let"
            | "when-some"
            | "if-some"
            | "binding"
            | "with-open"
            | "for/list"
            | "dolist"
    )
}

pub(crate) fn holds_code(label: &str) -> bool {
    !matches!(
        label,
        "File"
            | "Module"
            | "Variable"
            | "Field"
            | "Property"
            | "Parameter"
            | "EnumMember"
            | "EnumVariant"
            | "Import"
            | "Const"
    )
}
