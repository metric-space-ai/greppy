//! Whose method a call names: `s.area()` says `area`, `s: Shape` says whose.
//!
//! One pass for all languages with classes. It collects what each scope binds
//! (parameters, variables, fields, base types, declared return types) and
//! reads the type of every receiver from that. The answer is written to the
//! `member` property of the call edge:
//!
//! - `{"of": "Shape"}`: a method of `Shape`; with `"static"` the receiver is
//!   the name itself, which may also be a module, with `"implicit"` it is the
//!   `this` that the call leaves out, and with `"super"` only the bases count.
//! - `{"of": "Holder", "path": ["shape", "copy()"]}`: a method of the type of
//!   `Holder.shape.copy()`, which another file declares. `"fn"` in place of
//!   `"of"` starts from what a function returns, `shapes.build` that of the
//!   module `shapes`.
//! - `{"object": "api"}`: a member of `const api = { load() {} }`.
//! - `{}`: a value whose type the source does not tell, with `"this"` the
//!   `this` of a function that stands in no class.
//!
//! - `{"module": "shapes"}`: a name that this file does not bind to a value,
//!   so most likely an imported module; `"as"` is what the file calls it, and
//!   `"in"` the type around it, whose field it may be.
//!
//! A call without the property has no receiver. Type nodes get `bases` and `members`
//! (field types), functions and methods `returns`, so that the index can
//! follow a path.

use crate::held::{is_project_name, step_in, takes_out, Held, Ty, OPEN, PARTS, SELF};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use crate::told::Told;
use crate::up::Up;
use serde_json::{json, Value as Json};
use tree_sitter::Node;

use crate::{ExtractionResult, Language};

mod apart;

/// How deep a value is followed: `a = b`, `b = c`, `c = d()` and so on.
const MAX_DEPTH: usize = 14;
/// The longest path left to the index.
const MAX_STEPS: usize = 9;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lang {
    Python,
    Js,
    Go,
    Java,
    CSharp,
    Php,
    Ruby,
    Kotlin,
    Swift,
    Scala,
    Dart,
    Cpp,
    Zig,
}

impl Lang {
    fn of(language: Language) -> Option<Self> {
        Some(match language {
            Language::Python => Self::Python,
            Language::JavaScript | Language::TypeScript { .. } => Self::Js,
            Language::Go => Self::Go,
            Language::Java => Self::Java,
            Language::CSharp => Self::CSharp,
            Language::Php => Self::Php,
            Language::Ruby => Self::Ruby,
            Language::Kotlin => Self::Kotlin,
            Language::Swift => Self::Swift,
            Language::Scala => Self::Scala,
            Language::C | Language::Cpp => Self::Cpp,
            Language::Zig => Self::Zig,
            Language::Registered(d) if d.name == "dart" => Self::Dart,
            _ => return None,
        })
    }

    /// That of a file whose receivers were read, by its name.
    pub(crate) fn of_file(file: &str) -> Self {
        match file.rsplit('.').next().unwrap_or("") {
            "py" | "pyi" => Self::Python,
            "go" => Self::Go,
            "java" => Self::Java,
            "cs" => Self::CSharp,
            "php" => Self::Php,
            "rb" => Self::Ruby,
            "kt" | "kts" => Self::Kotlin,
            "swift" => Self::Swift,
            "scala" | "sc" => Self::Scala,
            "dart" => Self::Dart,
            "zig" => Self::Zig,
            "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" | "vue" | "svelte" => {
                Self::Js
            }
            _ => Self::Cpp,
        }
    }

    /// A variable lives in its block, not in the whole function.
    fn block_scoped(self) -> bool {
        !matches!(self, Self::Python | Self::Php | Self::Ruby)
    }

    /// Members are named without `this`.
    fn implicit_this(self) -> bool {
        !matches!(self, Self::Python | Self::Js | Self::Php | Self::Go)
    }

    /// `Shape()` makes a `Shape`.
    fn call_constructs(self) -> bool {
        matches!(
            self,
            Self::Python | Self::Kotlin | Self::Swift | Self::Scala | Self::Dart | Self::Cpp
        )
    }
}

/// Whether [`annotate`] does anything for this language.
pub fn supports(language: Language) -> bool {
    Lang::of(language).is_some()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Type,
    /// `this` is that of the scope around it.
    Function,
    /// A JavaScript `function`, which has a `this` of its own.
    OwnThis,
    Block,
}

struct Scope<'t> {
    parent: Option<usize>,
    kind: Kind,
    /// The type a type scope declares, or whose method a function defined
    /// outside of it is (`int Shape::area()`).
    owner: Option<String>,
    names: HashMap<String, Binding<'t>>,
    /// The type parameters: which one it is, and its bound.
    generics: HashMap<String, (usize, Option<Node<'t>>)>,
}

#[derive(Clone, Copy)]
enum From<'t> {
    Value,
    /// An element of the value: `for s in shapes`.
    Element,
    /// The value of an entry: `v` in `for k, v in shapes.items()`.
    Entry,
    /// One of the results of a Go call: `b` in `a, b := both()` is 1.
    Result(usize),
    /// What stands there: `b` in `const [a, b] = shapes` is 1.
    Item(usize),
    /// The same for `a, *rest = shapes`, where `shapes` is a list for sure.
    Part(usize),
    /// The parameter of a function that is called with each: `(shape, index) =>`
    /// has two, and `shape` is 0.
    Argument(usize, usize),
    /// `box` in `load().then(box => ..)`
    Awaited,
    /// `box` in `for await (const box of boxes)`
    Settled,
    /// The parameter of a function, as the type tells that it must have. The
    /// value is the function.
    Given(usize),
    /// `box` in `const { box } = shapes`
    Member(Node<'t>),
}

/// The name that a loop gives, its type, and what it goes over.
type Loop<'t> = (Option<Node<'t>>, Option<Node<'t>>, Option<Node<'t>>);

struct Binding<'t> {
    scope: usize,
    declared: Option<Node<'t>>,
    values: Vec<(Node<'t>, usize, From<'t>)>,
    opaque: bool,
    /// Python's `*args` and `**kwargs`.
    container: bool,
    /// `Box few[3]`: what is declared is the type of the elements.
    array: bool,
    /// The parameter of a test, which the fixture of its name gives.
    fixture: bool,
    /// The type that a comment tells: `/** @param Box[] $boxes */`.
    said: Option<Ty>,
}

#[derive(Default)]
struct TypeFacts {
    scopes: Vec<usize>,
    bases: Vec<String>,
    methods: HashSet<String>,
    /// What it holds, by a base such as `list[Box]` or as another name of it.
    holds: Vec<Ty>,
    /// The lines and bases of each declaration, as in `scopes`.
    declared: Vec<(u32, u32, Vec<String>)>,
}

impl TypeFacts {
    /// The scopes and bases of the declaration that is `node`, one of several
    /// of this name: what stands within it, and what stands in none of them,
    /// such as an extension.
    fn of(&self, node: &crate::ExtractedNode, all: &[(u32, u32)]) -> (Vec<usize>, Vec<String>) {
        let inside = |(start, end): (u32, u32), (from, to): (u32, u32)| from <= start && end <= to;
        let this = (node.start_line, node.end_line);
        let mut scopes = Vec::new();
        let mut bases: Vec<String> = Vec::new();
        for (scope, (start, end, own)) in self.scopes.iter().zip(&self.declared) {
            let lines = (*start, *end);
            let around = all.iter().filter(|other| inside(lines, **other));
            let nearest = around.min_by_key(|(start, end)| end - start);
            if nearest.is_none_or(|nearest| *nearest == this) {
                scopes.push(*scope);
                bases.extend(own.iter().cloned());
            }
        }
        let mut seen = HashSet::new();
        bases.retain(|base| seen.insert(base.clone()));
        (scopes, bases)
    }
}

struct Returns<'t> {
    name: String,
    owner: Option<String>,
    row: usize,
    ty: Option<Node<'t>>,
    /// The types of several results in Go.
    several: Vec<Node<'t>>,
    /// The type that a comment tells.
    said: Option<Ty>,
    /// Without a written type: what its `return` statements give.
    made: Vec<(Node<'t>, usize)>,
    /// It gives several, one after the other.
    yields: bool,
    /// `const make = Box.create;`: calling this gives it.
    called: Option<Node<'t>>,
    /// The types of its parameters in JavaScript.
    takes: Vec<Option<Node<'t>>>,
    scope: usize,
}

struct Call<'t> {
    name: String,
    /// Where the callee's name starts and where the call ends. An edge knows
    /// one of them, and no two calls of a file share either.
    at: [usize; 2],
    /// The line of the callee's name, which in a chain is not the first one.
    line: u32,
    receiver: Receiver<'t>,
    scope: usize,
}

#[derive(Clone, Copy)]
enum Receiver<'t> {
    None,
    This,
    Super,
    Value {
        node: Node<'t>,
        arrow: bool,
    },
    /// Each of what `boxes.map(&:area)` goes through.
    Each(Node<'t>),
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum Start {
    Type(Ty),
    Function(String),
    /// What a pytest fixture of this name gives.
    Fixture(String),
    /// A value that another file declares.
    Value(String),
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct Of {
    start: Start,
    path: Vec<String>,
    /// The expression is the type's name, not a value of it.
    named: bool,
    /// A step was told a type: `context.get(Box)` may give a `Box`.
    told: bool,
}

impl Of {
    fn ty(ty: Ty) -> Self {
        Self {
            start: Start::Type(ty),
            path: Vec::new(),
            named: false,
            told: false,
        }
    }

    fn known(&self) -> Option<&Ty> {
        match &self.start {
            Start::Type(ty) if self.path.is_empty() => Some(ty),
            _ => None,
        }
    }
}

struct Pass<'t, 's> {
    lang: Lang,
    language: &'static str,
    source: &'s [u8],
    scopes: Vec<Scope<'t>>,
    types: HashMap<String, TypeFacts>,
    returns: Vec<Returns<'t>>,
    /// (owner or "", name) → index into `returns`
    returns_of: HashMap<(String, String), usize>,
    /// Functions without a written result: node → index into `returns`
    untyped: HashMap<usize, usize>,
    /// What they give, once it was asked for. `None` while it is worked out:
    /// functions that call each other end there.
    made: RefCell<HashMap<usize, Option<Of>>>,
    /// The scopes of functions without a name and of comprehensions.
    inner: HashMap<usize, usize>,
    functions: HashSet<String>,
    calls: Vec<Call<'t>>,
    /// Members that are read and not called.
    reads: Vec<Call<'t>>,
    /// What this file calls an imported name: alias → its real name.
    aliases: HashMap<String, String>,
    /// Those of `aliases` that are what a JavaScript module exports as a whole.
    required: HashSet<String>,
    /// Extension functions: name, row, extended type.
    extensions: Vec<(String, usize, Node<'t>)>,
    /// (owner or "", name) → each function of that name, and its scope.
    takers: HashMap<(String, String), Vec<(Node<'t>, usize)>>,
    /// `using Fast = Table<int>`: another name of a type, its row and that type.
    /// The line, the type, and the scope of the parameters of `using List = Vec<T>`.
    same: HashMap<String, Vec<(usize, Node<'t>, usize)>>,
    /// What tests such as `isinstance(x, Box)` tell of `x`, and their scopes.
    told: HashMap<String, Vec<(Told<'t>, usize)>>,
    /// Whether comments of this file tell types.
    has_docs: bool,
}

/// Write what is known about receivers to the call edges and definitions of
/// `result`. `root` is the tree of `source`.
pub(crate) fn annotate(
    language: Language,
    source: &[u8],
    root: Node<'_>,
    result: &mut ExtractionResult,
) {
    let Some(lang) = Lang::of(language) else {
        return;
    };
    let mut pass = Pass {
        lang,
        language: language.name(),
        source,
        scopes: Vec::new(),
        types: HashMap::new(),
        returns: Vec::new(),
        returns_of: HashMap::new(),
        untyped: HashMap::new(),
        made: RefCell::default(),
        inner: HashMap::new(),
        functions: HashSet::new(),
        calls: Vec::new(),
        reads: Vec::new(),
        aliases: HashMap::new(),
        required: HashSet::new(),
        extensions: Vec::new(),
        takers: HashMap::new(),
        same: HashMap::new(),
        told: HashMap::new(),
        has_docs: matches!(language.name(), "php" | "javascript") && crate::doc::is_in(source),
    };
    // A Zig file with fields is a struct itself.
    let is_struct = lang == Lang::Zig && crate::extract::zig_file_is_struct(root);
    let name = result
        .nodes
        .iter()
        .find(|node| is_struct && node.properties["kind"].as_str() == Some("zig_file_namespace"));
    let name = name.map(|node| node.name.clone());
    pass.collect(root, name.as_deref());
    pass.write_calls(result);
    pass.write_reads(result);
    pass.write_definitions(result);
}

impl<'t> Pass<'t, '_> {
    fn text(&self, node: Node<'_>) -> &str {
        node.utf8_text(self.source).unwrap_or("")
    }

    fn open(&mut self, parent: Option<usize>, kind: Kind, owner: Option<String>) -> usize {
        self.scopes.push(Scope {
            parent,
            kind,
            owner,
            names: HashMap::new(),
            generics: HashMap::new(),
        });
        self.scopes.len() - 1
    }

    fn collect(&mut self, root: Node<'t>, struct_name: Option<&str>) {
        let file = match struct_name {
            Some(name) => {
                let file = self.open(None, Kind::Type, Some(name.to_string()));
                let facts = self.types.entry(name.to_string()).or_default();
                facts.scopes.push(file);
                let end = root.end_position().row as u32 + 1;
                facts.declared.push((1, end, Vec::new()));
                file
            }
            None => self.open(None, Kind::File, None),
        };
        let mut stack = vec![(root, file)];
        while let Some((node, outer)) = stack.pop() {
            if let Some((alias, name)) = self.import_alias(node) {
                if self.lang == Lang::Js && node.kind() == "variable_declarator" {
                    self.required.insert(alias.clone());
                }
                self.aliases.insert(alias, name);
            }
            if let Some((name, ty)) = crate::alias::of(self.language, node) {
                let (name, row) = (self.text(name).to_string(), name.start_position().row);
                // `first = boxes[0]` of Python is no type.
                if node.kind() != "assignment" || name.starts_with(char::is_uppercase) {
                    let scope = self.open(Some(outer), Kind::Type, Some(name.clone()));
                    self.name_generics(node, scope);
                    self.same.entry(name).or_default().push((row, ty, scope));
                }
            }
            // `import shop.cart`: `shop.cart.total()` is a function of `cart`.
            if self.lang == Lang::Python
                && node.kind() == "dotted_name"
                && node.up().is_some_and(|p| p.kind() == "import_statement")
                && node.named_child_count() > 1
            {
                let last = node.named_child(node.named_child_count() - 1);
                let last = last.map_or("", |last| self.text(last)).to_string();
                self.aliases.insert(self.text(node).to_string(), last);
            }
            let inner = self.enter(node, outer);
            if inner != outer && (is_lambda(node) || is_comprehension(node)) {
                self.inner.insert(node.id(), inner);
            }
            self.add_returned(node, outer);
            if self.lang == Lang::Js {
                self.add_named_lambda(node, inner);
                if node.kind() == "variable_declarator" {
                    self.add_renamed_function(node, outer);
                    self.add_wrapped_component(node, outer);
                }
            }
            self.bind(node, outer, inner);
            for told in crate::told::by(self.language, self.source, node) {
                let all = self.told.entry(told.name.clone()).or_default();
                all.push((told, inner));
            }
            if let Some((name, receiver)) = self.callee(node) {
                self.calls.push(Call {
                    name: self.text(name).to_string(),
                    at: [name.start_byte(), node.end_byte()],
                    line: name.start_position().row as u32 + 1,
                    receiver,
                    scope: inner,
                });
            }
            // `boxes.each(&:area)`
            if self.lang == Lang::Ruby && node.kind() == "block_argument" {
                let name = node.named_child(0);
                if let Some(name) = name.filter(|name| name.kind() == "simple_symbol") {
                    self.calls.push(Call {
                        name: self.text(name).trim_start_matches(':').to_string(),
                        at: [name.start_byte() + 1, name.end_byte()],
                        line: name.start_position().row as u32 + 1,
                        receiver: Receiver::Each(node),
                        scope: inner,
                    });
                }
            }
            // `new z.Box()`, where `z` is a module.
            if self.lang == Lang::Js && node.kind() == "new_expression" {
                let made = node.child_by_field_name("constructor");
                let made = made.filter(|made| made.kind() == "member_expression");
                let part = |name| made.and_then(|made| made.child_by_field_name(name));
                let module = part("object").filter(|object| {
                    let name = self.text(*object);
                    object.kind() == "identifier"
                        && (name.starts_with(char::is_lowercase) || self.aliases.contains_key(name))
                });
                if let (Some(module), Some(name)) = (module, part("property")) {
                    self.calls.push(Call {
                        name: self.text(name).to_string(),
                        at: [name.start_byte(), node.end_byte()],
                        line: name.start_position().row as u32 + 1,
                        receiver: Receiver::Value {
                            node: module,
                            arrow: false,
                        },
                        scope: inner,
                    });
                }
            }
            // `const { size, length: all } = box;`
            if self.lang == Lang::Js && matches!(node.kind(), "object" | "object_pattern") {
                let around = node.up();
                let is_open = node.kind() == "object_pattern"
                    && around.is_some_and(|around| around.child_by_field_name("type").is_none());
                let value = around
                    .filter(|around| is_open && around.kind() == "variable_declarator")
                    .and_then(|around| around.child_by_field_name("value"))
                    // `boxes.map(({ size }) => size)`
                    .or_else(|| {
                        let list = around.filter(|around| {
                            is_open
                                && matches!(
                                    around.kind(),
                                    "required_parameter" | "formal_parameters"
                                )
                        })?;
                        let list = match list.kind() {
                            "formal_parameters" => list,
                            _ => list.up()?,
                        };
                        let lambda = list.up().filter(|lambda| is_lambda(*lambda))?;
                        let taken =
                            self.lambda_argument(lambda, inner, 0, list.named_child_count());
                        taken.map(|_| node)
                    })
                    // `const box: Box = { size: 1 };`
                    .or_else(|| self.object_of(node, inner, 0).map(|_| node));
                let names = named(node)
                    .into_iter()
                    .filter_map(|part| match part.kind() {
                        "shorthand_property_identifier"
                        | "shorthand_property_identifier_pattern" => Some(part),
                        "method_definition" => part.child_by_field_name("name"),
                        "pair" | "pair_pattern" => part
                            .child_by_field_name("key")
                            .filter(|key| key.kind() == "property_identifier"),
                        "object_assignment_pattern" => part.child_by_field_name("left"),
                        _ => None,
                    });
                for name in names.filter(|_| value.is_some()) {
                    self.reads.push(Call {
                        name: self.text(name).to_string(),
                        at: [name.start_byte(), name.end_byte()],
                        line: name.start_position().row as u32 + 1,
                        receiver: self.receiver(value, node),
                        scope: inner,
                    });
                }
            }
            // `<Card title="a" />`
            if node.kind() == "jsx_attribute" && self.attribute_of(node, inner).is_some() {
                let name = node.named_child(0);
                if let Some(name) = name.filter(|name| name.kind() == "property_identifier") {
                    self.reads.push(Call {
                        name: self.text(name).to_string(),
                        at: [name.start_byte(), name.end_byte()],
                        line: name.start_position().row as u32 + 1,
                        receiver: self.receiver(Some(node), node),
                        scope: inner,
                    });
                }
            }
            // `Box{Size: 2}`
            if self.lang == Lang::Go && node.kind() == "literal_value" {
                self.read_keys(node, inner);
            }
            // `Box::area` is taken for a call.
            let access = self.access(node);
            let access = access.filter(|_| node.kind() != "method_reference");
            if let Some((receiver, name)) = access {
                let is_called = node
                    .up()
                    .and_then(|around| self.callee(around))
                    .is_some_and(|(called, _)| called.id() == name.id());
                if !is_called {
                    self.reads.push(Call {
                        name: self.text(name).to_string(),
                        at: [name.start_byte(), node.end_byte()],
                        line: name.start_position().row as u32 + 1,
                        receiver,
                        scope: inner,
                    });
                }
            }
            let first = stack.len();
            let mut cursor = node.walk();
            stack.extend(node.named_children(&mut cursor).map(|child| (child, inner)));
            stack[first..].reverse();
        }
    }

    /// The fields that `Box{Size: 2}` sets.
    fn read_keys(&mut self, literal: Node<'t>, scope: usize) {
        for pair in named(literal) {
            // A key is wrapped in an element of its own.
            let key = pair
                .named_child(0)
                .filter(|_| pair.kind() == "keyed_element" && pair.named_child_count() > 1)
                .map(|key| key.named_child(0).unwrap_or(key));
            let is_name = |key: &Node<'_>| matches!(key.kind(), "identifier" | "field_identifier");
            let Some(name) = key.filter(is_name) else {
                continue;
            };
            self.reads.push(Call {
                name: self.text(name).to_string(),
                at: [name.start_byte(), name.end_byte()],
                line: name.start_position().row as u32 + 1,
                receiver: self.receiver(Some(literal), literal),
                scope,
            });
        }
    }

    /// The type that is written for a JavaScript object, a pattern or an array:
    /// that of what it is given to, or of the function that returns it.
    fn object_type(&self, node: Node<'t>, scope: usize, depth: usize) -> Option<Ty> {
        let around = node.up().filter(|_| depth < 6)?;
        let field = |name: &str| around.child_by_field_name(name);
        let of_result = |function: Node<'t>| {
            let ty = self.type_of(function.child_by_field_name("return_type")?, scope)?;
            match ty.name.as_str() {
                "Promise" => ty.element(),
                _ => Some(ty),
            }
        };
        match around.kind() {
            "required_parameter" if field("type").is_none() => {
                self.type_of(self.component_props(around)?, scope)
            }
            "variable_declarator"
            | "public_field_definition"
            | "required_parameter"
            | "optional_parameter" => self.type_of(field("type")?, scope),
            "as_expression" | "satisfies_expression" => {
                let ty = around.named_child(1).filter(|ty| ty.id() != node.id())?;
                self.type_of(ty, scope)
            }
            "parenthesized_expression" | "ternary_expression" => {
                self.object_type(around, scope, depth + 1)
            }
            "array" => self.object_type(around, scope, depth + 1)?.element(),
            "arrow_function" => of_result(around),
            "return_statement" => {
                let mut function = around.up()?;
                while function.child_by_field_name("parameters").is_none() {
                    if function.kind() == "arrow_function" {
                        return None;
                    }
                    function = function.up()?;
                }
                of_result(function)
            }
            _ => None,
        }
    }

    /// What the keys of a JavaScript object are members of, where its type is
    /// not written: that of the parameter which takes it in `run({ wait: 2 })`,
    /// or of the member of another one in `{ far: { x: 1 } }`.
    fn object_of(&self, node: Node<'t>, scope: usize, depth: usize) -> Option<Of> {
        if let Some(ty) = self.object_type(node, scope, 0) {
            return Some(Of::ty(ty));
        }
        let around = node.up().filter(|_| depth < 6)?;
        match around.kind() {
            "parenthesized_expression" | "ternary_expression" => {
                self.object_of(around, scope, depth + 1)
            }
            "pair" if around.child_by_field_name("value") == Some(node) => {
                let key = around.child_by_field_name("key")?;
                let key = Some(key).filter(|key| key.kind() == "property_identifier")?;
                let mut of = self.object_of(around.up()?, scope, depth + 1)?;
                of.path.push(self.text(key).to_string());
                Some(of)
            }
            "arguments" => {
                let index = named(around).iter().position(|part| *part == node)?;
                self.parameter_of(around.up()?, index, scope)
            }
            // `<Card style={{ far: 1 }} />`
            "jsx_expression" => {
                let attribute = around.up().filter(|up| up.kind() == "jsx_attribute")?;
                let mut of = self.attribute_of(attribute, scope)?;
                let name = self.text(attribute.named_child(0)?);
                of.path.push(name.to_string());
                Some(of)
            }
            _ => None,
        }
    }

    /// The type of the parameter `index` of what `call` calls. A definition says
    /// it after its result, see `write_definitions`.
    fn parameter_of(&self, call: Node<'t>, index: usize, scope: usize) -> Option<Of> {
        if call.kind() == "new_expression" {
            let made = call.child_by_field_name("constructor")?;
            let mut of = Of::ty(self.type_of(made, scope)?);
            of.path.push(format!("constructor|{}()", index + 1));
            return Some(of);
        }
        let (callee, receiver) = self.callee(call)?;
        let name = self.text(callee);
        if let Receiver::None = receiver {
            // `createElement(Card, { title: "a" })`
            if let ("createElement", 1) = (name, index) {
                return self.props_of(
                    call.child_by_field_name("arguments")?.named_child(0)?,
                    scope,
                );
            }
            return self.function_of_file(name, index, scope);
        }
        if let Receiver::Value { node: object, .. } = receiver {
            if name == "createElement" && index == 1 {
                return self.props_of(
                    call.child_by_field_name("arguments")?.named_child(0)?,
                    scope,
                );
            }
            if let Some(of) = self.function_of_module(object, name, index, scope) {
                return Some(of);
            }
        }
        let mut of = self.receiver_type(receiver, scope, 0)?;
        of.path.push(format!("{name}|{}()", index + 1));
        Some(of)
    }

    fn function_of_file(&self, name: &str, index: usize, scope: usize) -> Option<Of> {
        let bound = self.lookup(name, scope);
        // A parameter or a variable of a function has the name for itself.
        if bound.is_some_and(|bound| bound.scope != 0) {
            return None;
        }
        Some(Of {
            start: Start::Function(format!("{}|{}", self.real_name(name), index + 1)),
            path: Vec::new(),
            named: false,
            told: false,
        })
    }

    /// `ui.run` of an imported module.
    fn function_of_module(
        &self,
        module: Node<'t>,
        name: &str,
        index: usize,
        scope: usize,
    ) -> Option<Of> {
        let text = self.text(module);
        let is_module = module.kind() == "identifier"
            && self.lookup(text, scope).is_none()
            && !text.starts_with(char::is_uppercase)
            && !self.types.contains_key(text);
        is_module.then(|| Of {
            start: Start::Function(format!("{text}.{name}|{}", index + 1)),
            path: Vec::new(),
            named: false,
            told: false,
        })
    }

    /// The type of the props of the component that `name` names. `<div>` is none.
    fn props_of(&self, name: Node<'t>, scope: usize) -> Option<Of> {
        match name.kind() {
            "identifier" if self.text(name).starts_with(char::is_uppercase) => {
                self.function_of_file(self.text(name), 0, scope)
            }
            "member_expression" => {
                let member = self.text(name.child_by_field_name("property")?);
                self.function_of_module(name.child_by_field_name("object")?, member, 0, scope)
            }
            _ => None,
        }
    }

    /// The type of the props of the element that has `attribute`.
    fn attribute_of(&self, attribute: Node<'t>, scope: usize) -> Option<Of> {
        self.props_of(attribute.up()?.child_by_field_name("name")?, scope)
    }

    /// `Props` for the first parameter in
    /// `const Card: React.FC<Props> = ({ title }) => ..`.
    fn component_props(&self, parameter: Node<'t>) -> Option<Node<'t>> {
        let all = parameter.up()?;
        let function = all.up().filter(|_| all.named_child(0) == Some(parameter))?;
        // `forwardRef<Element, Props>((props, ref) => ..)`
        let list = function.up().filter(|up| up.kind() == "arguments");
        if let Some(call) = list.and_then(|list| list.up()) {
            return self.wrapped_props(call);
        }
        let declared = function
            .up()
            .filter(|around| around.kind() == "variable_declarator")?;
        let ty = declared.child_by_field_name("type")?.named_child(0)?;
        let name = ty.child_by_field_name("name")?;
        let name = self.text(name).rsplit('.').next()?;
        matches!(name, "FC" | "FunctionComponent" | "VFC")
            .then(|| ty.child_by_field_name("type_arguments")?.named_child(0))?
    }

    /// The type of the Go literal `{Size: 2}`, which stands after its type or in
    /// a literal of several.
    fn literal_type(&self, literal: Node<'t>, scope: usize, depth: usize) -> Option<Ty> {
        let mut around = literal.up()?;
        if around.kind() == "composite_literal" {
            return self.type_of(around.child_by_field_name("type")?, scope);
        }
        while around.kind() != "literal_value" {
            let is_between = matches!(around.kind(), "literal_element" | "keyed_element");
            around = around.up().filter(|_| is_between)?;
        }
        if depth > 6 {
            return None;
        }
        self.literal_type(around, scope, depth + 1)?.element()
    }

    /// `import numpy as np`, `const u = require("./util")`: `u` is `util`.
    fn import_alias(&self, node: Node<'t>) -> Option<(String, String)> {
        let field = |name: &str| node.child_by_field_name(name);
        let children = || named(node);
        let (alias, name) = match (self.lang, node.kind()) {
            (Lang::Python, "aliased_import") => (field("alias")?, field("name")?),
            (Lang::Js, "import_specifier") => (field("alias")?, field("name")?),
            (Lang::Js, "namespace_import") => {
                let statement = node.up()?.up()?;
                (
                    node.named_child(0)?,
                    statement.child_by_field_name("source")?,
                )
            }
            (Lang::Js, "variable_declarator") => (field("name")?, self.required(node)?),
            (Lang::Go, "import_spec") => (field("name")?, field("path")?),
            // `const shapes = @import("shape.zig");`
            (Lang::Zig, "variable_declaration") => {
                let found = children().pop()?;
                let is_import =
                    found.kind() == "builtin_function" && self.text(found).starts_with("@import");
                let path = found.named_child(1).filter(|_| is_import)?;
                (node.named_child(0)?, path.named_child(0)?)
            }
            (Lang::CSharp, "using_directive") => (field("name")?, children().pop()?),
            (Lang::Php, "namespace_use_clause") => (
                field("alias").or_else(|| children().into_iter().nth(1))?,
                node.named_child(0)?,
            ),
            (Lang::Kotlin, "import") if children().len() == 2 => {
                (node.named_child(1)?, node.named_child(0)?)
            }
            (Lang::Scala, "arrow_renamed_identifier" | "as_renamed_identifier") => {
                (field("alias")?, field("name")?)
            }
            (Lang::Dart, "import_specification") => (
                field("alias").or_else(|| {
                    children()
                        .into_iter()
                        .find(|child| child.kind() == "identifier")
                })?,
                node.named_child(0)?,
            ),
            _ => return None,
        };
        let alias = self.text(alias);
        let is_name = |text: &str| {
            !text.is_empty()
                && text
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        };
        // The last part of a dotted name or a path, without a file extension.
        let name = self.text(name).trim_matches(|c| c == '"' || c == '\'');
        let name = name.rsplit(['/', '\\', ':']).next()?;
        let name = match name.rsplit_once('.') {
            Some((stem, "js" | "ts" | "mjs" | "cjs" | "jsx" | "tsx" | "dart" | "zig")) => stem,
            Some((_, last)) => last,
            None => name,
        };
        (is_name(alias) && is_name(name) && alias != name)
            .then(|| (alias.to_string(), name.to_string()))
    }

    /// The module of `x = require("module")`.
    fn required(&self, declarator: Node<'t>) -> Option<Node<'t>> {
        let call = declarator.child_by_field_name("value")?;
        let is_require = call.kind() == "call_expression"
            && self.text(call.child_by_field_name("function")?) == "require";
        is_require
            .then(|| call.child_by_field_name("arguments")?.named_child(0))
            .flatten()
    }

    /// The scope of what is inside `node`.
    fn enter(&mut self, node: Node<'t>, outer: usize) -> usize {
        match node.kind() {
            "class_declaration"
            | "class_definition"
            | "class"
            | "abstract_class_declaration"
            | "class_specifier"
            | "struct_specifier"
            | "struct_declaration"
            | "union_declaration"
            | "opaque_declaration"
            | "record_declaration"
            | "record_struct_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "enum_definition"
            | "object_declaration"
            | "object_definition"
            | "trait_definition"
            | "trait_declaration"
            | "protocol_declaration"
            | "mixin_declaration"
            | "companion_object"
            | "module"
            | "type_spec"
                if node.up().is_some() =>
            {
                self.enter_type(node, outer)
            }
            "extension_declaration" | "extension_type_declaration" => self.enter_type(node, outer),
            // `[]struct{ name string; box Box }`
            "struct_type" if self.lang == Lang::Go && !is_of_type_spec(node) => {
                let inner = self.open(Some(outer), Kind::Type, None);
                let facts = self.types.entry(unnamed(node)).or_default();
                facts.scopes.push(inner);
                inner
            }
            // `(props: { box: Box })`
            "object_type"
                if named(node).iter().any(|part| {
                    part.kind() == "property_signature" && !is_of_named_type(*part)
                }) =>
            {
                let inner = self.open(Some(outer), Kind::Type, None);
                self.types
                    .entry(unnamed(node))
                    .or_default()
                    .scopes
                    .push(inner);
                inner
            }
            // An object literal: `this` in its methods is the object.
            "object" if self.lang == Lang::Js => self.open(Some(outer), Kind::Type, None),
            "object_literal" | "anonymous_class" | "anonymous_object_creation_expression" => {
                self.open(Some(outer), Kind::Type, None)
            }
            "function_definition"
            | "function_declaration"
            | "method_declaration"
            | "method_definition"
            | "method"
            | "singleton_method"
            | "constructor_declaration"
            | "init_declaration"
            | "local_function_statement"
            | "secondary_constructor"
            | "generator_function_declaration"
            | "protocol_function_declaration"
            | "abstract_method_signature"
            | "method_signature"
            | "method_elem"
            | "function_signature"
            | "function_signature_item"
            | "field_declaration"
            | "destructor_declaration"
            | "operator_declaration" => {
                if matches!(node.kind(), "field_declaration") && self.cpp_function(node).is_none() {
                    return outer;
                }
                if matches!(node.kind(), "method_signature" | "function_signature")
                    && self.lang == Lang::Dart
                    && self.scopes[outer].kind == Kind::Function
                {
                    self.define(node, self.scopes[outer].parent.unwrap_or(outer), outer);
                    return outer;
                }
                let kind = if self.lang == Lang::Js
                    && matches!(
                        node.kind(),
                        "function_declaration" | "generator_function_declaration"
                    ) {
                    Kind::OwnThis
                } else {
                    Kind::Function
                };
                let owner = self
                    .cpp_function(node)
                    .and_then(|(owner, _)| owner)
                    .or_else(|| self.python_or_go_owner(node, outer));
                let inner = self.open(Some(outer), kind, owner);
                // `func (r *Repo[T]) Find() T`
                if self.lang == Lang::Go && node.kind() == "method_declaration" {
                    let receiver = node.child_by_field_name("receiver");
                    let mut ty = receiver.and_then(|list| list.named_child(0));
                    while let Some(inner) = ty.filter(|ty| ty.kind() != "generic_type") {
                        ty = inner
                            .child_by_field_name("type")
                            .or_else(|| inner.named_child(0));
                    }
                    let names = ty.and_then(|ty| ty.child_by_field_name("type_arguments"));
                    self.name_parameters(inner, names.map(named).unwrap_or_default());
                }
                // `template <typename T> T make() { … }`
                if self.lang == Lang::Cpp {
                    self.name_generics(node, inner);
                }
                self.define(node, outer, inner);
                if self.lang == Lang::Python {
                    self.bind_fixtures(node, inner);
                }
                inner
            }
            "function_expression" | "function" | "generator_function" if self.lang == Lang::Js => {
                self.open(Some(outer), Kind::OwnThis, None)
            }
            "arrow_function"
            | "lambda"
            | "lambda_expression"
            | "lambda_literal"
            | "anonymous_function"
            | "anonymous_function_creation_expression"
            | "anonymous_method_expression"
            | "function_expression"
            | "func_literal"
            | "do_block"
            | "accessor_declaration"
            | "getter"
            | "setter" => self.open(Some(outer), Kind::Function, None),
            "block" if self.lang == Lang::Ruby => self.open(Some(outer), Kind::Function, None),
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression"
                if self.lang == Lang::Python =>
            {
                self.open(Some(outer), Kind::Block, None)
            }
            "block"
            | "statement_block"
            | "compound_statement"
            | "function_body"
            | "for_statement"
            | "for_in_statement"
            | "for_range_loop"
            | "for_expression"
            | "enhanced_for_statement"
            | "foreach_statement"
            | "catch_clause"
            | "catch_block"
            | "if_statement"
            | "if_expression"
            | "while_statement"
            | "using_statement"
            | "try_with_resources_statement"
            | "case_clause"
            | "case_block"
            | "switch_case"
            | "switch_section"
            | "switch_entry"
            | "switch_block_statement_group"
            | "switch_rule"
            | "switch_expression_arm"
            | "type_switch_statement"
            | "type_case"
            | "expression_case"
            | "communication_case"
            | "default_case"
                if self.lang.block_scoped() =>
            {
                self.open(Some(outer), Kind::Block, None)
            }
            _ => outer,
        }
    }

    fn enter_type(&mut self, node: Node<'t>, outer: usize) -> usize {
        if self.lang == Lang::Go
            && !node
                .child_by_field_name("type")
                .is_some_and(|ty| matches!(ty.kind(), "struct_type" | "interface_type"))
        {
            // `type Rules map[string][]Rule`
            let part = |name| node.child_by_field_name(name);
            if let (Some(name), Some(ty)) = (part("name"), part("type")) {
                if let Some(ty) = self.type_of(ty, outer).filter(|ty| ty.arg.is_some()) {
                    let name = self.text(name).to_string();
                    self.types.entry(name).or_default().holds.push(ty);
                }
            }
            return outer;
        }
        // `extension on Shape` (Dart) adds to another type.
        if node.kind() == "extension_declaration" && self.lang == Lang::Dart {
            let target = named(node)
                .into_iter()
                .find(|child| child.kind() == "type")
                .and_then(|ty| self.type_of(ty, outer));
            return self.open(Some(outer), Kind::Type, target.map(|ty| ty.full()));
        }
        if self.lang == Lang::Zig {
            let name = crate::extract::zig_container_name(self.source, node);
            let inner = self.open(Some(outer), Kind::Type, name.map(str::to_string));
            if let Some(name) = name {
                let around = node.up().unwrap_or(node);
                let facts = self.types.entry(name.to_string()).or_default();
                facts.scopes.push(inner);
                facts.declared.push((
                    around.start_position().row as u32 + 1,
                    around.end_position().row as u32 + 1,
                    Vec::new(),
                ));
            }
            return inner;
        }
        let class = (self.lang == Lang::Js && node.kind() == "class")
            .then(|| crate::extract::js_class(node))
            .flatten();
        let lines = class.map_or(node, |(_, definition)| definition);
        let name = class
            .map(|(name, _)| name)
            .or_else(|| node.child_by_field_name("name"))
            .or_else(|| {
                named(node)
                    .into_iter()
                    .find(|child| matches!(child.kind(), "identifier" | "type_identifier"))
            })
            .and_then(|name| match class {
                Some(_) => Some(self.text(name).to_string()),
                None => self.type_of(name, outer).map(|ty| ty.name),
            })
            .filter(|_| node.kind() != "companion_object")
            // What a companion object holds is used as if it were the class's.
            .or_else(|| {
                (node.kind() == "companion_object")
                    .then(|| self.scopes[outer].owner.clone())
                    .flatten()
            });
        let inner = self.open(Some(outer), Kind::Type, name.clone());
        if let Some(name) = name {
            // `class Repo(Generic[T])`
            let supers = node.child_by_field_name("superclasses").map(named);
            for base in supers
                .filter(|_| self.lang == Lang::Python)
                .into_iter()
                .flatten()
            {
                let of = base.child_by_field_name("value");
                let of = of.map(|of| self.text(of).rsplit('.').next().unwrap_or(""));
                if matches!(of, Some("Generic" | "Protocol")) {
                    self.name_parameters(inner, named(base).split_off(1));
                }
            }
            self.name_generics(node, inner);
            let mut bases = self.bases(node, inner);
            bases.retain(|ty| ty.name != OPEN);
            let facts = self.types.entry(name).or_default();
            facts
                .holds
                .extend(bases.iter().filter(|ty| ty.arg.is_some()).cloned());
            let bases: Vec<_> = bases.iter().map(Ty::full).collect();
            facts.scopes.push(inner);
            facts.declared.push((
                lines.start_position().row as u32 + 1,
                lines.end_position().row as u32 + 1,
                bases.clone(),
            ));
            for base in bases {
                if !facts.bases.contains(&base) {
                    facts.bases.push(base);
                }
            }
            if let Some(props) = self.props_of_class(node) {
                self.declare(inner, "props", Some(props), None);
            }
        }
        inner
    }

    /// The type parameters of a class, before its bases: `Repo<T> extends Base<T>`.
    fn name_generics(&mut self, class: Node<'t>, scope: usize) {
        let template = class
            .up()
            .filter(|up| up.kind() == "template_declaration")
            .and_then(|up| up.child_by_field_name("parameters"));
        let lists = named(class).into_iter().filter(|child| {
            matches!(
                child.kind(),
                "type_parameters" | "type_parameter_list" | "class_type_parameters"
            )
        });
        for list in lists.chain(template) {
            for (place, one) in named(list).into_iter().enumerate() {
                self.name_generic(one, scope);
                // A template may take a number first.
                let first = || one.named_child(0).filter(|_| self.lang == Lang::Cpp);
                let last = one.child_by_field_name("name").or_else(first);
                let last = last.or_else(|| named(one).pop());
                let name = last.map(|name| self.text(name).to_string());
                if let Some(known) = name.and_then(|n| self.scopes[scope].generics.get_mut(&n)) {
                    known.0 = place;
                }
            }
        }
        if let Some(list) = class.child_by_field_name("type_parameters") {
            self.name_generic(list, scope);
        }
    }

    /// One type parameter; in Python their list has the same kind.
    fn name_generic(&mut self, node: Node<'t>, scope: usize) {
        let mut found = Vec::new();
        if self.lang == Lang::Python {
            // `list[Box]` has one too, which is no name of its own.
            let defines = |up: Node<'t>| up.child_by_field_name("type_parameters");
            if node.up().and_then(defines) != Some(node) {
                return;
            }
            for part in named(node) {
                let part = part.named_child(0).unwrap_or(part);
                let is_bound = part.kind() == "constrained_type";
                let name = part.named_child(0).filter(|_| is_bound).unwrap_or(part);
                found.push((name, part.named_child(1).filter(|_| is_bound)));
            }
        } else if matches!(
            node.kind(),
            "type_parameter"
                | "type_parameter_declaration"
                | "optional_type_parameter_declaration"
                | "variadic_type_parameter_declaration"
                | "class_type_parameter"
        ) {
            let field = |name: &str| node.child_by_field_name(name);
            if let Some(name) = field("name").or_else(|| node.named_child(0)) {
                // `typename T = Box` is a `Box` only where nothing else is said.
                let bound = field("constraint")
                    .or_else(|| field("bound"))
                    .or_else(|| named(node).into_iter().nth(1))
                    .filter(|_| self.lang != Lang::Cpp);
                found.push((name, bound));
            }
        }
        for (name, bound) in found {
            let name = self.text(name).to_string();
            let known = &mut self.scopes[scope].generics;
            let place = known.len();
            known.entry(name).or_insert((place, bound));
        }
    }

    /// The type parameters that stand in `Generic[T]` or a receiver of Go. The
    /// bound is that of `T = TypeVar("T", bound=Base)`.
    fn name_parameters(&mut self, scope: usize, names: Vec<Node<'t>>) {
        for (place, name) in names.into_iter().enumerate() {
            let text = self.text(name).to_string();
            let variable = self.scopes[0].names.get(&text);
            let made = variable.and_then(|variable| variable.values.first());
            let given = made.and_then(|(call, ..)| call.child_by_field_name("arguments"));
            let bound = given
                .map(named)
                .unwrap_or_default()
                .into_iter()
                .find(|part| {
                    let key = part.child_by_field_name("name");
                    key.is_some_and(|key| self.text(key) == "bound")
                });
            let bound = bound.and_then(|part| part.child_by_field_name("value"));
            self.scopes[scope].generics.insert(text, (place, bound));
        }
    }

    /// `Props` of `class Card extends React.Component<Props>`.
    fn props_of_class(&self, class: Node<'t>) -> Option<Node<'t>> {
        let part = |of: Node<'t>, kind| named(of).into_iter().find(|part| part.kind() == kind);
        let heritage = part(class, "class_heritage").filter(|_| self.lang == Lang::Js)?;
        let clause = part(heritage, "extends_clause")?;
        let base = self.text(clause.child_by_field_name("value")?);
        matches!(base.rsplit('.').next()?, "Component" | "PureComponent")
            .then(|| part(clause, "type_arguments")?.named_child(0))?
    }

    fn bases(&self, node: Node<'t>, scope: usize) -> Vec<Ty> {
        let mixed_in = self.mixed_in(node).into_iter();
        let mixed_in = mixed_in.filter_map(|name| self.open_type_of(name, scope));
        let mut bases: Vec<_> = mixed_in.collect();
        let mut stack = Vec::new();
        for child in named(node) {
            if matches!(
                child.kind(),
                "class_heritage"
                    | "extends_type_clause"
                    | "superclass"
                    | "super_interfaces"
                    | "extends_interfaces"
                    | "base_list"
                    | "base_clause"
                    | "class_interface_clause"
                    | "delegation_specifiers"
                    | "delegation_specifier"
                    | "inheritance_specifier"
                    | "extends_clause"
                    | "interfaces"
                    | "mixins"
                    | "base_class_clause"
            ) || (child.kind() == "argument_list" && self.lang == Lang::Python)
            {
                stack.push(child);
            }
        }
        stack.reverse();
        while let Some(clause) = stack.pop() {
            let mut inner = Vec::new();
            // `extends Repo<Box>`, where the arguments stand beside the name.
            if self.lang == Lang::Js && clause.kind() == "extends_clause" {
                let value = clause.child_by_field_name("value");
                let said = clause.child_by_field_name("type_arguments").map(named);
                let last = said.unwrap_or_default().into_iter().next();
                if let (Some(value), Some(last)) = (value, last) {
                    if let Some(ty) = self.open_type_of(value, scope) {
                        let held = self.open_type_of(last, scope).map(Box::new);
                        bases.push(Ty { arg: held, ..ty });
                        continue;
                    }
                }
            }
            for child in named(clause) {
                match child.kind() {
                    "arguments" | "argument_list" | "value_arguments" | "type_arguments"
                    | "access_specifier" => {}
                    "keyword_argument" => {
                        let field = |name: &str| child.child_by_field_name(name);
                        if let (Some(name), Some(value)) = (field("name"), field("value")) {
                            if self.text(name) == "metaclass" {
                                bases.extend(self.open_type_of(value, scope));
                            }
                        }
                    }
                    "extends_clause"
                    | "implements_clause"
                    | "type_list"
                    | "interface_type_list"
                    | "mixins"
                    | "constructor_invocation"
                    | "delegation_specifier"
                    | "explicit_delegation"
                    | "primary_constructor_base_type" => inner.push(child),
                    _ => bases.extend(self.open_type_of(child, scope)),
                }
            }
            stack.extend(inner.into_iter().rev());
        }
        // `interface Boxes { [name: string]: Box }`
        let body = node.child_by_field_name("body");
        for part in body
            .filter(|_| self.lang == Lang::Js)
            .map_or(Vec::new(), named)
        {
            if part.kind() == "index_signature" {
                let value = part.child_by_field_name("type");
                let value = value.and_then(|value| self.open_type_of(value, scope));
                bases.push(Ty::with("Record", value.map(Box::new)));
            }
        }
        // Go: an interface with what another one asks for.
        let interface = node.child_by_field_name("type");
        if let Some(interface) =
            interface.filter(|ty| self.lang == Lang::Go && ty.kind() == "interface_type")
        {
            for part in named(interface) {
                if part.kind() == "type_elem" && part.named_child_count() == 1 {
                    bases.extend(self.open_type_of(part, scope));
                }
            }
        }
        // Go: an embedded field.
        if let Some(fields) = node
            .child_by_field_name("type")
            .filter(|ty| self.lang == Lang::Go && ty.kind() == "struct_type")
            .and_then(|ty| ty.named_child(0))
        {
            for field in named(fields) {
                if field.child_by_field_name("name").is_none() {
                    if let Some(ty) = field.child_by_field_name("type") {
                        bases.extend(self.open_type_of(ty, scope));
                    }
                }
            }
        }
        bases
    }

    /// `use Half;` in a class of PHP, `include Half` in one of Ruby.
    fn mixed_in(&self, node: Node<'t>) -> Vec<Node<'t>> {
        let body = node.child_by_field_name("body");
        let Some(body) = body.filter(|_| matches!(self.lang, Lang::Php | Lang::Ruby)) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for part in named(body) {
            let names = match part.kind() {
                "use_declaration" => part,
                "call"
                    if part.child_by_field_name("receiver").is_none()
                        && part.child_by_field_name("method").is_some_and(|name| {
                            matches!(self.text(name), "include" | "prepend")
                        }) =>
                {
                    let Some(names) = part.child_by_field_name("arguments") else {
                        continue;
                    };
                    names
                }
                _ => continue,
            };
            let mut names = named(names);
            names.retain(|name| {
                matches!(
                    name.kind(),
                    "name" | "qualified_name" | "constant" | "scope_resolution"
                )
            });
            found.extend(names);
        }
        found
    }

    /// The owner and name of a C++ function declarator below `node`.
    fn cpp_function(&self, node: Node<'t>) -> Option<(Option<String>, Node<'t>)> {
        if self.lang != Lang::Cpp {
            return None;
        }
        let mut declarator = node.child_by_field_name("declarator")?;
        while declarator.kind() != "function_declarator" {
            declarator = declarator
                .child_by_field_name("declarator")
                .or_else(|| declarator.named_child(0))?;
        }
        let mut name = declarator.child_by_field_name("declarator")?;
        let mut owner = None;
        while name.kind() == "qualified_identifier" {
            owner = name.child_by_field_name("scope").map(|scope| {
                match scope.child_by_field_name("name") {
                    Some(template) => self.text(template).to_string(),
                    None => self.text(scope).to_string(),
                }
            });
            name = name.child_by_field_name("name")?;
        }
        Some((owner, name))
    }

    fn python_or_go_owner(&self, node: Node<'t>, outer: usize) -> Option<String> {
        if self.lang != Lang::Go || node.kind() != "method_declaration" {
            return None;
        }
        let receiver = node.child_by_field_name("receiver")?.named_child(0)?;
        self.type_of(receiver.child_by_field_name("type")?, outer)
            .map(|ty| ty.name)
    }

    /// Record a function: its name, its owner and what it returns.
    fn define(&mut self, node: Node<'t>, outer: usize, inner: usize) {
        let name = match self.cpp_function(node) {
            Some((_, name)) => Some(name),
            None => node.child_by_field_name("name"),
        };
        let Some(name) = name else { return };
        let row = name.start_position().row;
        // `operator +` is `operator+`.
        let text = match name.kind() {
            "operator_name" | "operator_cast" => crate::spec::cpp_special_name(self.source, name),
            _ => None,
        };
        let text = text.unwrap_or_else(|| self.text(name)).to_string();
        let owner = match self.scopes[inner].owner.clone() {
            Some(owner) => Some(owner),
            None if self.scopes[outer].kind == Kind::Type => match self.scopes[outer].owner.clone()
            {
                Some(owner) => Some(owner),
                None => return,
            },
            None => None,
        };
        match &owner {
            Some(owner) => {
                self.types
                    .entry(owner.clone())
                    .or_default()
                    .methods
                    .insert(text.clone());
            }
            None => {
                self.functions.insert(text.clone());
            }
        }
        if let Some(extended) = self.extended_type(node, name) {
            self.extensions.push((text.clone(), row, extended));
        }
        let key = (owner.clone().unwrap_or_default(), text.clone());
        let takers = self.takers.entry(key).or_default();
        // Dart has the signature within the function.
        let is_same = |(other, _): &(Node<'t>, usize)| other.start_byte() == node.start_byte();
        if !takers.last().is_some_and(is_same) {
            takers.push((node, inner));
        }
        let ty = ["return_type", "returns", "result", "type"]
            .into_iter()
            .find_map(|field| node.child_by_field_name(field))
            .or_else(|| match self.lang {
                // `fun f(x: Int): Shape`, `func f(x: Int) -> Shape`: the type
                // follows the parameters.
                Lang::Kotlin | Lang::Swift => named(node)
                    .into_iter()
                    .skip_while(|c| *c != name)
                    .find(|c| {
                        *c != name
                            && matches!(c.kind(), "user_type" | "nullable_type" | "optional_type")
                    }),
                _ => None,
            });
        // `auto make() -> Box &`
        let trailing = ty
            .filter(|_| self.lang == Lang::Cpp)
            .filter(|ty| ty.kind() == "placeholder_type_specifier")
            .and_then(|_| {
                let of = |node: Node<'t>, kind| named(node).into_iter().find(|c| c.kind() == kind);
                of(of(name.up()?, "trailing_return_type")?, "type_descriptor")
            });
        let ty = trailing.or(ty);
        // Go: the first of several results.
        let several = ty.filter(|ty| ty.kind() == "parameter_list");
        let several = several.map_or_else(Vec::new, result_types);
        let ty = match several.first() {
            Some(first) => Some(*first),
            None if ty.is_some_and(|ty| ty.kind() == "parameter_list") => return,
            None => ty,
        };
        let before = self.returns.len();
        self.add_result(node, text, owner, row, ty, inner);
        if let Some(added) = self.returns.get_mut(before) {
            added.several = several;
        }
    }

    fn add_result(
        &mut self,
        node: Node<'t>,
        name: String,
        owner: Option<String>,
        row: usize,
        ty: Option<Node<'t>>,
        scope: usize,
    ) {
        let mut made = Vec::new();
        if ty.is_none() {
            if !matches!(
                self.lang,
                Lang::Python | Lang::Js | Lang::Ruby | Lang::Php | Lang::Kotlin | Lang::Scala
            ) {
                return;
            }
            self.untyped.insert(node.id(), self.returns.len());
            let body = node.child_by_field_name("body");
            let body = body.or_else(|| {
                let mut children = named(node).into_iter();
                children.find(|child| child.kind() == "function_body")
            });
            made.extend(
                body.and_then(|body| self.last_value(body))
                    .map(|v| (v, scope)),
            );
        }
        let key = (owner.clone().unwrap_or_default(), name.clone());
        self.returns_of.insert(key, self.returns.len());
        self.returns.push(Returns {
            name,
            owner,
            row,
            ty,
            several: Vec::new(),
            said: self.said_of(node, "return", ""),
            made,
            yields: false,
            called: None,
            takes: self.parameter_types(node),
            scope,
        });
    }

    /// What a body gives without a `return`: `() => new Box()`, `fun f() = Box()`,
    /// the last line in Ruby and Scala.
    fn last_value(&self, body: Node<'t>) -> Option<Node<'t>> {
        let last = || named(body).pop();
        match (self.lang, body.kind()) {
            (Lang::Js, "statement_block") | (Lang::Python | Lang::Php, _) => None,
            (Lang::Js, _) => Some(body),
            (Lang::Kotlin, _) => last().filter(|_| self.text(body).starts_with('=')),
            (Lang::Ruby, "body_statement") | (Lang::Scala, "block") => last(),
            (Lang::Scala, _) => Some(body),
            _ => None,
        }
    }

    /// `return Box()`, and `yield Box()` in a fixture.
    fn add_returned(&mut self, node: Node<'t>, scope: usize) {
        let is_yield = matches!(node.kind(), "yield" | "yield_expression");
        if node.kind() != "return_statement" && node.kind() != "return" && !is_yield {
            return;
        }
        let mut around = node.up();
        while let Some(function) = around {
            if let Some(index) = self.untyped.get(&function.id()) {
                let is_generator = is_yield && !self.is_fixture(function);
                if is_generator {
                    // `yield from boxes`
                    if !matches!(self.lang, Lang::Python | Lang::Js)
                        || self.text(node).starts_with("yield from")
                        || self.text(node).starts_with("yield*")
                    {
                        return;
                    }
                    self.returns[*index].yields = true;
                }
                let mut value = node.named_child(0);
                if let Some(list) = value.filter(|value| value.kind() == "argument_list") {
                    value = list.named_child(0);
                }
                if let Some(value) = value {
                    self.returns[*index].made.push((value, scope));
                }
                return;
            }
            // A function in it, which has no name.
            if function.kind().contains("function") || function.kind().contains("lambda") {
                return;
            }
            around = function.up();
        }
    }

    /// `const make = () => new Box();`
    fn add_named_lambda(&mut self, node: Node<'t>, inner: usize) {
        if !matches!(node.kind(), "arrow_function" | "function_expression") {
            return;
        }
        let Some(around) = node.up() else { return };
        let mut owner = None;
        let name = match around.kind() {
            "variable_declarator" => around.child_by_field_name("name"),
            // `static create = () => new Box();` in a class.
            "public_field_definition" | "field_definition" => {
                let outer = self.scopes[inner].parent;
                owner = outer.and_then(|outer| self.scopes[outer].owner.clone());
                around
                    .child_by_field_name("name")
                    .or_else(|| around.child_by_field_name("property"))
                    .filter(|_| owner.is_some())
            }
            _ => None,
        };
        let is_name = |name: &Node<'_>| matches!(name.kind(), "identifier" | "property_identifier");
        if let Some(name) = name.filter(is_name) {
            let ty = node.child_by_field_name("return_type");
            let ty = ty.or_else(|| declared_result(around));
            let (text, row) = (self.text(name).to_string(), name.start_position().row);
            self.add_result(node, text, owner, row, ty, inner);
        }
    }

    /// The types of the parameters of a JavaScript function, as far as any has
    /// one. Those of components may stand elsewhere: `const Card: FC<Props>`.
    fn parameter_types(&self, function: Node<'t>) -> Vec<Option<Node<'t>>> {
        if self.lang != Lang::Js {
            return Vec::new();
        }
        let parameters = function.child_by_field_name("parameters");
        let parameters = parameters.map(named).unwrap_or_default().into_iter();
        let parameters = parameters
            .filter(|part| matches!(part.kind(), "required_parameter" | "optional_parameter"));
        let mut takes: Vec<_> = parameters
            .map(|part| {
                part.child_by_field_name("type")
                    .or_else(|| self.component_props(part))
            })
            .collect();
        while takes.last().is_some_and(Option::is_none) {
            takes.pop();
        }
        takes
    }

    /// Which type argument of `forwardRef<Element, Props>(..)` or
    /// `memo<Props>(..)` is that of the props.
    fn wrapper(&self, call: Node<'t>) -> Option<usize> {
        let called = self.text(call.child_by_field_name("function")?);
        match called.rsplit('.').next()? {
            "forwardRef" => Some(1),
            "memo" | "observer" => Some(0),
            _ => None,
        }
    }

    fn wrapped_props(&self, call: Node<'t>) -> Option<Node<'t>> {
        let index = self.wrapper(call)?;
        let types = named(call.child_by_field_name("type_arguments")?);
        types.get(index).copied()
    }

    /// `const Card = forwardRef<Element, Props>((props, ref) => ..)` and
    /// `const Card = memo((props: Props) => ..)`.
    fn add_wrapped_component(&mut self, node: Node<'t>, scope: usize) {
        let field = |name: &str| node.child_by_field_name(name);
        let call = field("value").filter(|value| value.kind() == "call_expression");
        let (Some(name), Some(call)) = (field("name"), call) else {
            return;
        };
        if self.wrapper(call).is_none() {
            return;
        }
        let inner = call
            .child_by_field_name("arguments")
            .and_then(|list| list.named_child(0));
        let takes = match (self.wrapped_props(call), inner) {
            (Some(ty), _) => vec![Some(ty)],
            (None, Some(inner)) => self.parameter_types(inner),
            _ => return,
        };
        self.returns.push(Returns {
            name: self.text(name).to_string(),
            owner: None,
            row: name.start_position().row,
            ty: None,
            made: Vec::new(),
            yields: false,
            called: None,
            takes,
            several: Vec::new(),
            said: None,
            scope,
        });
    }

    /// `const make = Box.create;` of a file is a function, too.
    fn add_renamed_function(&mut self, node: Node<'t>, scope: usize) {
        let field = |name: &str| node.child_by_field_name(name);
        let (Some(name), Some(value)) = (field("name"), field("value")) else {
            return;
        };
        let text = self.text(name).to_string();
        let is_lambda = matches!(value.kind(), "arrow_function" | "function_expression");
        if let Some(ty) = declared_result(node).filter(|_| !is_lambda) {
            self.add_result(node, text, None, name.start_position().row, Some(ty), scope);
            return;
        }
        if scope != 0 || name.kind() != "identifier" || value.kind() != "member_expression" {
            return;
        }
        let key = (String::new(), text.clone());
        self.returns_of.insert(key, self.returns.len());
        self.returns.push(Returns {
            name: text,
            owner: None,
            row: name.start_position().row,
            ty: None,
            made: Vec::new(),
            yields: false,
            called: Some(value),
            takes: Vec::new(),
            several: Vec::new(),
            said: None,
            scope,
        });
    }

    /// What calling the method that `value` names gives.
    fn result_of_named(&self, value: Node<'t>, scope: usize, depth: usize) -> Option<Of> {
        let object = value.child_by_field_name("object")?;
        let name = self.text(value.child_by_field_name("property")?);
        let of = self.infer(object, scope, depth + 1)?;
        self.step(of, format!("{name}()"), depth)
    }

    fn is_fixture(&self, function: Node<'t>) -> bool {
        let around = function
            .up()
            .filter(|up| up.kind() == "decorated_definition");
        let mut decorators = around.map(named).unwrap_or_default().into_iter();
        decorators.any(|part| part.kind() == "decorator" && self.text(part).contains("fixture"))
    }

    /// The names of the parameters that pytest fills in.
    fn bind_fixtures(&mut self, function: Node<'t>, scope: usize) {
        let name = function.child_by_field_name("name");
        let is_test = name.is_some_and(|name| self.text(name).starts_with("test"));
        if !is_test && !self.is_fixture(function) {
            return;
        }
        let parameters = function.child_by_field_name("parameters");
        for parameter in parameters.map(named).unwrap_or_default() {
            let name = self.text(parameter).to_string();
            if parameter.kind() == "identifier" && name != "self" && name != "cls" {
                self.declare(scope, &name, None, None);
                if let Some(binding) = self.scopes[scope].names.get_mut(&name) {
                    binding.fixture = true;
                }
            }
        }
    }

    /// `fun Shape.half()`, `static int Half(this Shape s)`.
    fn extended_type(&self, node: Node<'t>, name: Node<'t>) -> Option<Node<'t>> {
        match self.lang {
            Lang::Kotlin => named(node)
                .into_iter()
                .take_while(|child| *child != name)
                .find(|child| matches!(child.kind(), "user_type" | "nullable_type")),
            Lang::CSharp => {
                let first = node.child_by_field_name("parameters")?.named_child(0)?;
                let extends = named(first)
                    .into_iter()
                    .any(|child| child.kind() == "modifier" && self.text(child) == "this")
                    || self.text(first).starts_with("this ");
                extends.then(|| first.child_by_field_name("type")).flatten()
            }
            _ => None,
        }
    }

    // ---- bindings -------------------------------------------------------

    fn declare(
        &mut self,
        scope: usize,
        name: &str,
        declared: Option<Node<'t>>,
        value: Option<(Node<'t>, usize, From<'t>)>,
    ) {
        if name.is_empty() || name == "_" {
            return;
        }
        let binding = self.scopes[scope]
            .names
            .entry(name.to_string())
            .or_insert_with(|| Binding {
                scope,
                declared: None,
                values: Vec::new(),
                opaque: false,
                container: false,
                array: false,
                fixture: false,
                said: None,
            });
        if binding.declared.is_none() {
            binding.declared = declared;
        }
        match value {
            Some(value) => binding.values.push(value),
            None if declared.is_none() => binding.opaque = true,
            None => {}
        }
    }

    /// Write down what a comment tells about a name that was just declared.
    fn say(&mut self, scope: usize, name: &str, said: Option<Ty>) {
        let binding = self.scopes[scope].names.get_mut(name);
        if let (Some(binding), Some(said)) = (binding, said) {
            binding.said = Some(said);
        }
    }

    /// What the comment before `node` says of its parameter `name`, or of what
    /// it returns.
    fn said_of(&self, node: Node<'t>, tag: &str, name: &str) -> Option<Ty> {
        if !self.has_docs {
            return None;
        }
        let text = self.text(crate::doc::before(node)?);
        crate::doc::told(text, tag, name).and_then(|ty| self.told_in_text(ty, 0))
    }

    /// What a comment says, unless the source says more.
    fn better(&self, said: Option<&Ty>, ty: Option<Node<'t>>, scope: usize) -> Option<Ty> {
        let said = said?;
        let written = ty.and_then(|ty| self.type_of(ty, scope));
        let says_more = written.is_some_and(|ty| {
            let is_open = matches!(&*ty.name, "array" | "iterable" | "callable" | "Closure");
            !is_open && ty.name != "{}" && said.arg.is_none()
        });
        (!says_more).then(|| said.clone())
    }

    /// The type in a text: `"list[Box] | None"` in Python, `Box[]|null` in the
    /// comments of PHP, `Array.<Box>` in those of JavaScript.
    fn told_in_text(&self, text: &str, depth: usize) -> Option<Ty> {
        if depth > 6 {
            return None;
        }
        let deeper = |text| self.told_in_text(text, depth + 1);
        let text = text.trim().trim_start_matches(['?', '!']);
        let mut parts = crate::doc::parts(text, '|');
        parts.retain(|part| {
            !matches!(
                *part,
                "null" | "None" | "undefined" | "void" | "false" | "none"
            )
        });
        let [text] = parts.as_slice() else {
            return None;
        };
        let inner = text
            .strip_prefix('(')
            .and_then(|text| text.strip_suffix(')'));
        if let Some(inner) = inner {
            return deeper(inner);
        }
        if let Some(ty) = self.told_parts(text, depth) {
            return Some(ty);
        }
        if let Some(element) = text.strip_suffix("[]") {
            return Some(Ty::with("[]", deeper(element).map(Box::new)));
        }
        let end = text.find(['[', '<', '{', '(']).unwrap_or(text.len());
        let (name, rest) = text.split_at(end);
        let name = name
            .trim_end_matches('.')
            .rsplit(['\\', '.'])
            .next()?
            .trim();
        if !name
            .chars()
            .all(|c| c.is_alphanumeric() || "_-$".contains(c))
        {
            return None;
        }
        // `T`, `TValue`: whatever the caller says.
        let mut letters = name.chars();
        let is_upper = |letter: Option<char>| letter.is_some_and(char::is_uppercase);
        if is_upper(letters.next())
            && (name.len() == 1 || name.starts_with('T') && is_upper(letters.next()))
        {
            return None;
        }
        let rest = rest.get(1..rest.len().saturating_sub(1)).unwrap_or("");
        let given = crate::doc::parts(rest, ',');
        if self.lang == Lang::Python {
            match name {
                "Optional" | "Annotated" | "Final" | "ClassVar" => return deeper(given.first()?),
                "Union" => return deeper(&given.join("|")),
                "tuple" | "Tuple" if given.len() > 1 && given[1] != "..." => {
                    return Some(Ty::plain(name));
                }
                _ => {}
            }
        }
        let is_list = matches!(
            name,
            "array" | "Array" | "list" | "iterable" | "non-empty-array"
        ) && self.lang != Lang::Python;
        let mut ty = match (is_list, name) {
            (true, _) => Ty::plain("[]"),
            (_, "$this") => Ty::plain(SELF),
            (_, "Object") if given.len() == 2 => Ty::plain("Record"),
            _ => self.type_name(name)?,
        };
        let is_php = self.lang == Lang::Php;
        let given = if ty.is_map() || is_php {
            given.last()
        } else {
            given.first()
        };
        ty.arg = given.and_then(|given| deeper(given)).map(Box::new);
        Some(ty)
    }

    /// A parameter of a lambda, the `index`th of `count`.
    fn declare_lambda_parameter(
        &mut self,
        scope: usize,
        name: Node<'t>,
        lambda: Node<'t>,
        (index, count): (usize, usize),
    ) {
        let text = self.text(name).to_string();
        let value = self.lambda_argument(lambda, scope, index, count);
        self.declare(scope, &text, None, value);
        let said = self.said_of(lambda, "param", text.trim_start_matches('$'));
        self.say(scope, &text, said);
    }

    /// What the parameter `index` of a lambda is taken of, else the lambda, whose
    /// type may tell.
    fn lambda_argument(
        &self,
        lambda: Node<'t>,
        scope: usize,
        index: usize,
        count: usize,
    ) -> Option<(Node<'t>, usize, From<'t>)> {
        self.listed_argument(lambda, scope, index, count).or(Some((
            lambda,
            scope,
            From::Given(index),
        )))
    }

    /// The same for the list whose `map` or `forEach` it is passed to, or for the
    /// value itself with Kotlin's `let`.
    fn listed_argument(
        &self,
        lambda: Node<'t>,
        scope: usize,
        index: usize,
        count: usize,
    ) -> Option<(Node<'t>, usize, From<'t>)> {
        // `_.area()` and Dart's `(b) => b.area()` are read as a call of what
        // they begin with.
        let mut lambda = lambda;
        while let Some(around) = lambda
            .up()
            .filter(|around| around.start_byte() == lambda.start_byte())
        {
            lambda = around;
        }
        let outer = self.scopes[scope].parent.unwrap_or(scope);
        let mut call = lambda.up()?;
        for _ in 0..5 {
            // Scala's `boxes.foldLeft(0)((sum, box) => ..)`
            let first = call.child_by_field_name("function");
            let first = first.filter(|first| first.kind() == "call_expression");
            if let Some(first) = first.filter(|_| self.lang == Lang::Scala) {
                call = first;
            }
            let is_order = self.callee(call).is_some_and(|(name, before)| {
                // `sorted(Comparator.comparing(box -> box.size()))`
                self.text(name).starts_with("comparing")
                    && matches!(before, Receiver::Value { node, .. } if self.text(node) == "Comparator")
            });
            if self.callee(call).is_some() && !is_order {
                break;
            }
            call = call.up()?;
        }
        let (name, receiver) = self.callee(call)?;
        let name = self.text(name);
        let Receiver::Value { node, .. } = receiver else {
            // `sorted(boxes, key=lambda box: box.size())`
            let place = match (self.lang, name) {
                (Lang::Python, "map") => index + 1,
                (Lang::Python, "filter") => 1,
                (Lang::Python, "reduce") if index == 1 => 1,
                (Lang::Python, "sorted" | "max" | "min") => 0,
                (Lang::Php, "array_map") => index + 1,
                (
                    Lang::Php,
                    "array_filter" | "array_walk" | "array_find" | "array_any" | "array_all",
                ) if index == 0 => 0,
                (Lang::Php, "usort" | "uasort") => 0,
                (Lang::Php, "array_reduce") if index == 1 => 0,
                _ => return None,
            };
            let mut list = named(call.child_by_field_name("arguments")?);
            list.retain(|part| part.kind() != "keyword_argument");
            let list = *list.get(place)?;
            let list = list.named_child(0).filter(|_| list.kind() == "argument");
            let list = list.or_else(|| {
                named(call.child_by_field_name("arguments")?)
                    .get(place)
                    .copied()
            })?;
            return Some((list, outer, From::Element));
        };
        let (index, count) = match self.lang {
            // `forEachIndexed { index, box -> .. }`
            Lang::Kotlin if name.ends_with("Indexed") => (index.checked_sub(1)?, 1),
            _ => (index, count),
        };
        let from = match name {
            "let" | "also" | "takeIf" | "takeUnless" if self.lang == Lang::Kotlin => From::Value,
            "from" if self.lang == Lang::Js && self.text(node) == "Array" => {
                let list = call.child_by_field_name("arguments")?.named_child(0)?;
                return (index == 0).then_some((list, outer, From::Element));
            }
            "tap" | "yield_self" | "then" if self.lang == Lang::Ruby => From::Value,
            // Both are of the list.
            "sort" | "sorted" | "sort!" | "toSorted" | "sortWith" | "sortedWith" | "max"
            | "min"
                if count < 3 =>
            {
                From::Element
            }
            "reduce" | "reduceRight" | "inject" | "fold" | "foldLeft" | "foldRight"
            | "Aggregate"
                if count > 1 =>
            {
                // The element comes first from the right, but in JavaScript.
                let is_first = name.ends_with("Right") && self.lang != Lang::Js;
                (index == usize::from(!is_first)).then_some(From::Element)?
            }
            "then" | "thenAccept" | "thenApply" | "thenCompose" | "andThen" if index == 0 => {
                From::Awaited
            }
            "forEach" | "foreach" | "each" | "map" | "flatMap" | "compactMap" | "mapNotNull"
            | "filter" | "filterNot" | "find" | "findLast" | "findIndex" | "findLastIndex"
            | "some" | "every" | "any" | "all" | "none" | "first" | "firstOrNull" | "last"
            | "lastOrNull" | "single" | "sumOf" | "sumBy" | "count" | "partition" | "groupBy"
            | "groupingBy" | "associateBy" | "associateWith" | "associate" | "sortedBy"
            | "sortedByDescending" | "sortBy" | "sortByDescending" | "distinctBy" | "maxBy"
            | "minBy" | "maxByOrNull" | "minByOrNull" | "maxOf" | "minOf" | "onEach"
            | "takeWhile" | "dropWhile" | "anyMatch" | "allMatch" | "noneMatch" | "peek"
            | "mapToInt" | "mapToLong" | "mapToDouble" | "mapToObj" | "forEachOrdered"
            | "removeIf" | "removeAll" | "retainAll" | "indexOfFirst" | "indexOfLast"
            | "firstIndex" | "lastIndex" | "contains" | "allSatisfy" | "ifPresent"
            | "ifPresentOrElse" | "exists" | "forall" | "collect" | "select" | "reject"
            | "detect" | "ForEach" | "Select" | "SelectMany" | "Where" | "Any" | "All"
            | "First" | "FirstOrDefault" | "Last" | "LastOrDefault" | "Single"
            | "SingleOrDefault" | "OrderBy" | "OrderByDescending" | "ThenBy"
            | "ThenByDescending" | "GroupBy" | "Sum" | "Average" | "Max" | "Min" | "MaxBy"
            | "MinBy" | "Count" | "TakeWhile" | "SkipWhile" | "ToDictionary" | "ToLookup"
            | "Find" | "FindAll" | "FindIndex" | "Exists" | "ConvertAll" | "TrueForAll"
            | "RemoveAll" | "DistinctBy" | "where" | "firstWhere" | "lastWhere" | "singleWhere"
            | "indexWhere" | "removeWhere" | "expand" | "every?" | "any?" | "all?" | "none?"
            | "one?" | "flat_map" | "filter_map" | "each_with_index" | "each_with_object"
            | "sum" | "min_by" | "max_by" | "sort_by" | "group_by" | "find_index" | "index_by"
            | "select!" | "reject!" | "map!" | "delete_if" | "keep_if" => {
                From::Argument(index, count)
            }
            _ => return None,
        };
        Some((node, outer, from))
    }

    /// Where a name in a JavaScript pattern gets its value from.
    fn part_of_pattern(&self, name: Node<'t>, scope: usize) -> Option<(Node<'t>, usize, From<'t>)> {
        let mut part = name;
        let mut around = part.up()?;
        while matches!(
            around.kind(),
            "assignment_pattern" | "object_assignment_pattern"
        ) && around.child_by_field_name("left") == Some(part)
        {
            (part, around) = (around, around.up()?);
        }
        match around.kind() {
            // `const [first, ...rest] = boxes`
            "rest_pattern" => {
                let list = around.up().filter(|up| up.kind() == "array_pattern")?;
                Some((list, scope, From::Value))
            }
            "object_pattern" => Some((around, scope, From::Member(name))),
            "pair_pattern" => {
                let key = around.child_by_field_name("key")?;
                let key = Some(key).filter(|key| key.kind() == "property_identifier")?;
                Some((around.up()?, scope, From::Member(key)))
            }
            "array_pattern" => {
                // `[, second]` has no node for what it leaves out.
                let index = apart::commas_before(around, part);
                Some((around, scope, From::Item(index)))
            }
            _ => None,
        }
    }

    /// What a JavaScript pattern takes apart.
    fn pattern_type(&self, pattern: Node<'t>, scope: usize, depth: usize) -> Option<Of> {
        if depth > MAX_DEPTH {
            return None;
        }
        if let Some(of) = self.object_of(pattern, scope, 0) {
            return Some(of);
        }
        let around = pattern.up()?;
        let field = |name: &str| around.child_by_field_name(name);
        let (value, outer, from) = match around.kind() {
            "variable_declarator" => {
                let value = field("value")?;
                // `const [box, setBox] = useState<Box>()`
                if let Some(of) = self.state_of(value, scope, depth) {
                    return Some(of);
                }
                (value, scope, From::Value)
            }
            "for_in_statement" => (field("right")?, scope, From::Element),
            "required_parameter" | "optional_parameter" | "formal_parameters" => {
                let part = match around.kind() {
                    "formal_parameters" => pattern,
                    _ => around,
                };
                let list = part.up()?;
                let index = named(list).iter().position(|other| *other == part)?;
                let count = list.named_child_count();
                self.lambda_argument(list.up()?, scope, index, count)?
            }
            _ => self.part_of_pattern(pattern, scope)?,
        };
        self.got(value, outer, from, depth + 1)
    }

    /// A list of `Box` for `useState<Box>(..)`, whose first one is the state.
    fn state_of(&self, call: Node<'t>, scope: usize, depth: usize) -> Option<Of> {
        let (name, _) = self.callee(call)?;
        if self.text(name) != "useState" {
            return None;
        }
        let said = call.child_by_field_name("type_arguments");
        if let Some(ty) = said.and_then(|types| types.named_child(0)) {
            return Some(Of::ty(Ty::list(self.type_of(ty, scope)?)));
        }
        let first = call.child_by_field_name("arguments")?.named_child(0)?;
        let of = self.infer(first, scope, depth + 1)?;
        self.in_list(Some(of), depth)
    }

    /// Every name in a pattern, with a type that is not followed.
    fn declare_pattern(&mut self, scope: usize, pattern: Node<'t>) {
        let mut stack = vec![pattern];
        while let Some(node) = stack.pop() {
            if matches!(
                node.kind(),
                "identifier"
                    | "simple_identifier"
                    | "variable_name"
                    | "shorthand_property_identifier_pattern"
            ) {
                let name = self.text(node).to_string();
                let is_js = self.lang == Lang::Js;
                let value = match is_js {
                    true => self.part_of_pattern(node, scope),
                    false => self.place_of(node, scope),
                };
                self.declare(scope, &name, None, value);
            } else if node.kind() == "pair_pattern" {
                stack.extend(node.child_by_field_name("value"));
            } else {
                stack.extend(named(node));
            }
        }
    }

    /// The type scope whose members `scope` can reach through `this`.
    fn this_scope(&self, mut scope: usize) -> Option<usize> {
        loop {
            match self.scopes[scope].kind {
                Kind::Type => return Some(scope),
                Kind::OwnThis => return None,
                _ => scope = self.scopes[scope].parent?,
            }
        }
    }

    /// An assignment: to a variable, or to a field of `this`.
    fn assign(
        &mut self,
        scope: usize,
        left: Node<'t>,
        value: Node<'t>,
        declared: Option<Node<'t>>,
    ) {
        let from = Some((value, scope, From::Value));
        match left.kind() {
            "identifier" | "variable_name" | "simple_identifier" => {
                let name = self.text(left).to_string();
                // Where the variable was declared, else here.
                let mut at = scope;
                loop {
                    if self.scopes[at].names.contains_key(&name) {
                        return self.declare(at, &name, declared, from);
                    }
                    match self.scopes[at].parent {
                        Some(parent)
                            if self.lang.block_scoped() || self.scopes[at].kind == Kind::Block =>
                        {
                            at = parent
                        }
                        _ => break,
                    }
                }
                if !self.lang.block_scoped() {
                    self.declare(scope, &name, declared, from);
                }
            }
            // Ruby's `REGISTRY = Box.new`; `Box = Struct.new(:a)` is a type.
            "constant" if !self.text(left).contains(char::is_lowercase) => {
                let name = self.text(left).to_string();
                self.declare(scope, &name, declared, from);
            }
            "instance_variable" | "class_variable" => {
                if let Some(owner) = self.this_scope(scope) {
                    let name = self.text(left).trim_start_matches('@').to_string();
                    self.declare(owner, &name, declared, from);
                }
            }
            "directly_assignable_expression" => {
                if let Some(inner) = left.named_child(0) {
                    self.assign(scope, inner, value, declared);
                }
            }
            _ => {
                let Some((object, name)) = self.access(left) else {
                    return;
                };
                if !matches!(object, Receiver::This)
                    && !matches!(object, Receiver::Value { node, .. } if self.is_this(node))
                {
                    return;
                }
                if let Some(owner) = self.this_scope(scope) {
                    let name = self.text(name).to_string();
                    self.declare(owner, &name, declared, from);
                }
            }
        }
    }

    /// `n, self.box = 1, make()`, `n, self.box = pair`
    fn bind_parts(&mut self, scope: usize, left: Node<'t>, right: Option<Node<'t>>) {
        let parts = named(left);
        let values = right.and_then(|right| self.values_of(right));
        let values = values.filter(|values| values.len() == parts.len());
        for (index, part) in parts.into_iter().enumerate() {
            let is_name = matches!(part.kind(), "identifier" | "variable_name");
            match (&values, self.access(part)) {
                (Some(values), access) if is_name || access.is_some() => {
                    self.assign(scope, part, values[index], None);
                }
                (None, Some((object, name))) => {
                    let is_own = matches!(object, Receiver::This)
                        || matches!(object, Receiver::Value { node, .. } if self.is_this(node));
                    if let Some(owner) = self.this_scope(scope).filter(|_| is_own) {
                        let name = self.text(name).to_string();
                        let value = Some((left, scope, From::Item(index)));
                        self.declare(owner, &name, None, value);
                    }
                }
                _ => self.declare_pattern(scope, part),
            }
        }
    }

    fn bind(&mut self, node: Node<'t>, outer: usize, inner: usize) {
        let field = |name: &str| node.child_by_field_name(name);
        let text = |pass: &Self, node: Node<'t>| pass.text(node).to_string();
        let value = |node: Option<Node<'t>>| node.map(|node| (node, inner, From::Value));
        match node.kind() {
            // ---- type parameters
            "type_parameter" | "class_type_parameter" => {
                self.name_generic(node, outer);
            }
            // ---- parameters
            // `*boxes: Box`, `**boxes: Box`
            "typed_parameter"
                if node
                    .named_child(0)
                    .is_some_and(|name| name.kind().ends_with("_splat_pattern")) =>
            {
                let splat = node.named_child(0);
                if let Some(name) = splat.and_then(|splat| splat.named_child(0)) {
                    let holder = match splat.map(|splat| splat.kind()) {
                        Some("list_splat_pattern") => "[]",
                        _ => "[:]",
                    };
                    let held = field("type").and_then(|ty| self.type_of(ty, outer));
                    let name = text(self, name);
                    self.declare(outer, &name, None, None);
                    self.say(outer, &name, Some(Ty::with(holder, held.map(Box::new))));
                }
            }
            "typed_parameter" => {
                if let Some(name) = node.named_child(0) {
                    let name = text(self, name);
                    self.declare(outer, &name, field("type"), None);
                }
            }
            "default_parameter" | "typed_default_parameter" => {
                if let Some(name) = field("name") {
                    let name = text(self, name);
                    // `shape=None` says nothing about what callers pass.
                    self.declare(outer, &name, field("type"), None);
                }
            }
            "parameters"
            | "lambda_parameters"
            | "formal_parameters"
            | "inferred_parameters"
            | "method_parameters"
            | "block_parameters"
            | "lambda_function_type_parameters" => {
                let children = named(node);
                for child in &children {
                    let child = *child;
                    let lambda = node.up().filter(|up| is_lambda(*up));
                    let place = children.iter().position(|other| *other == child);
                    let place = (place.unwrap_or(0), children.len());
                    match (child.kind(), lambda) {
                        ("identifier", Some(lambda)) => {
                            self.declare_lambda_parameter(outer, child, lambda, place);
                            continue;
                        }
                        ("variable_declaration", Some(lambda))
                            if child.named_child_count() == 1 =>
                        {
                            if let Some(name) = child.named_child(0) {
                                self.declare_lambda_parameter(outer, name, lambda, place);
                            }
                            continue;
                        }
                        // `boxes.forEach { (name, box) -> .. }`
                        ("multi_variable_declaration", Some(lambda)) => {
                            let parts = named(child);
                            for (index, part) in parts.iter().enumerate() {
                                let Some(name) = part.named_child(0) else {
                                    continue;
                                };
                                let of = self.listed_argument(lambda, outer, 0, 1);
                                let of = of.filter(|_| (index, parts.len()) == (1, 2));
                                let of = of.map(|(list, scope, _)| (list, scope, From::Entry));
                                let of = of.or_else(|| self.place_of(name, outer));
                                let name = text(self, name);
                                self.declare(outer, &name, part.named_child(1), of);
                            }
                            continue;
                        }
                        _ => {}
                    }
                    match child.kind() {
                        "identifier"
                        | "object_pattern"
                        | "array_pattern"
                        | "rest_pattern"
                        | "tuple_pattern"
                        | "splat_parameter"
                        | "block_parameter"
                        | "hash_splat_parameter"
                        | "destructured_parameter" => {
                            self.declare_pattern(outer, child);
                            let function = node.up().filter(|_| child.kind() == "identifier");
                            if let Some(function) = function {
                                let name = text(self, child);
                                let said = self.said_of(function, "param", &name);
                                self.say(outer, &name, said);
                            }
                        }
                        "list_splat_pattern" | "dictionary_splat_pattern" => {
                            if let Some(name) = child.named_child(0) {
                                let name = text(self, name);
                                self.declare(outer, &name, None, None);
                                if let Some(binding) = self.scopes[outer].names.get_mut(&name) {
                                    binding.container = true;
                                }
                            }
                        }
                        // Kotlin's `{ a, b: Shape -> … }`.
                        "variable_declaration" => {
                            if let Some(name) = child.named_child(0) {
                                let name = text(self, name);
                                self.declare(outer, &name, child.named_child(1), None);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "arrow_function" | "lambda_expression" => {
                if let Some(parameter) = field("parameter").or_else(|| {
                    field("parameters").filter(|parameters| {
                        matches!(parameters.kind(), "identifier" | "implicit_parameter")
                    })
                }) {
                    if matches!(parameter.kind(), "identifier" | "implicit_parameter") {
                        self.declare_lambda_parameter(inner, parameter, node, (0, 1));
                    } else {
                        self.declare_pattern(inner, parameter);
                    }
                }
            }
            // Scala's `(name, box) => ..`
            "bindings" => {
                let children = named(node);
                let lambda = node.up().filter(|up| is_lambda(*up));
                for (place, child) in children.iter().enumerate() {
                    let Some(name) = child.child_by_field_name("name") else {
                        continue;
                    };
                    match (child.child_by_field_name("type"), lambda) {
                        (None, Some(lambda)) => {
                            let place = (place, children.len());
                            self.declare_lambda_parameter(outer, name, lambda, place);
                        }
                        (ty, _) => {
                            let name = text(self, name);
                            self.declare(outer, &name, ty, None);
                        }
                    }
                }
            }
            "lambda_literal" if self.lang == Lang::Swift && field("type").is_none() => {
                let both = self.text(node).contains("$1");
                for (index, name) in ["$0", "$1"].iter().enumerate().take(1 + usize::from(both)) {
                    let value = self.lambda_argument(node, inner, index, 1 + usize::from(both));
                    self.declare(inner, name, None, value);
                }
            }
            // Kotlin's unnamed parameter.
            "lambda_literal"
                if self.lang == Lang::Kotlin
                    && node
                        .named_child(0)
                        .is_none_or(|first| first.kind() != "lambda_parameters") =>
            {
                let value = self.lambda_argument(node, inner, 0, 1);
                self.declare(inner, "it", None, value);
            }
            "required_parameter" | "optional_parameter" if field("pattern").is_some() => {
                let pattern = field("pattern").unwrap_or(node);
                let list = node.up();
                let all = list.map(named).unwrap_or_default();
                let place = all.iter().position(|other| *other == node).unwrap_or(0);
                let lambda = list
                    .and_then(|list| list.up())
                    .filter(|around| is_lambda(*around));
                let ty = field("type").or_else(|| self.component_props(node));
                if let (Some(lambda), "identifier", None, None) =
                    (lambda, pattern.kind(), ty, field("value"))
                {
                    self.declare_lambda_parameter(outer, pattern, lambda, (place, all.len()));
                } else if pattern.kind() == "identifier" {
                    let name = text(self, pattern);
                    self.declare(outer, &name, ty, value(field("value")));
                    // `constructor(private shape: Shape)` declares a field.
                    let is_field = {
                        let mut cursor = node.walk();
                        let found = node.children(&mut cursor).any(|child| {
                            matches!(child.kind(), "accessibility_modifier" | "readonly")
                        });
                        found
                    };
                    if let Some(owner) = self.this_scope(outer).filter(|_| is_field) {
                        self.declare(owner, &name, field("type"), value(field("value")));
                    }
                } else {
                    self.declare_pattern(outer, pattern);
                }
            }
            "optional_parameter" | "keyword_parameter" if self.lang == Lang::Ruby => {
                if let Some(name) = field("name") {
                    let name = text(self, name);
                    self.declare(outer, &name, None, value(field("value")));
                }
            }
            "formal_parameter"
            | "spread_parameter"
            | "catch_formal_parameter"
            | "resource"
            | "parameter"
            | "class_parameter"
            | "simple_parameter"
            | "variadic_parameter"
            | "property_promotion_parameter"
            | "lambda_parameter"
            | "catch_declaration" => self.bind_parameter(node, outer),
            // `if (boxes.TryGetValue(key, out var box)) box.Area();`
            "declaration_expression" => {
                let call = node.up().and_then(|argument| argument.up()?.up());
                let callee = call.and_then(|call| self.callee(call));
                let value = callee.and_then(|(name, on)| match on {
                    Receiver::Value { node, .. } if self.text(name) == "TryGetValue" => {
                        Some((node, outer, From::Entry))
                    }
                    _ => None,
                });
                let declared = field("type").filter(|ty| ty.kind() != "implicit_type");
                if let Some(name) = field("name").filter(|name| name.kind() == "identifier") {
                    let name = text(self, name);
                    self.declare(outer, &name, declared, value);
                    // It is known below `if (!boxes.TryGetValue(..)) return;`, too.
                    let mut around = node.up();
                    while let Some(of) = around.filter(|of| {
                        of.kind().ends_with("expression") || of.kind().starts_with("argument")
                    }) {
                        around = of.up();
                    }
                    let is_test = around.is_some_and(|of| of.kind() == "if_statement");
                    if let Some(parent) = self.scopes[outer].parent.filter(|_| is_test) {
                        self.declare(parent, &name, declared, value);
                    }
                }
            }
            // `x is Box box`, `case Box box -> ..`, `case Pair(Box first, ..) -> ..`
            "declaration_pattern"
            | "recursive_pattern"
            | "type_pattern"
            | "record_pattern_component" => {
                let parts = named(node);
                let ty = field("type").or_else(|| parts.first().copied());
                let name = match self.lang {
                    Lang::Java => parts.get(1).copied(),
                    _ => field("name"),
                };
                if let (Some(name), Some(ty)) = (name, ty) {
                    self.bind_tested(node, outer, name, ty);
                }
            }
            "parameter_declaration"
            | "optional_parameter_declaration"
            | "variadic_parameter_declaration" => {
                if self.lang == Lang::Go {
                    let mut cursor = node.walk();
                    let names: Vec<_> = node.children_by_field_name("name", &mut cursor).collect();
                    for name in names {
                        let name = text(self, name);
                        self.declare(outer, &name, field("type"), None);
                        if let Some(binding) = self.scopes[outer].names.get_mut(&name) {
                            binding.array = node.kind() == "variadic_parameter_declaration";
                        }
                    }
                } else {
                    self.bind_declarators(node, outer, field("type"));
                }
            }
            // ---- variables and fields
            "variable_declaration" if self.lang == Lang::Zig => {
                let parts = named(node);
                let Some(name) = parts.first().filter(|name| name.kind() == "identifier") else {
                    return;
                };
                let found = parts.last().copied().filter(|found| {
                    parts.len() > 1 && Some(*found) != field("type") && !is_zig_type(*found)
                });
                let name = text(self, *name);
                match found.filter(|found| found.kind() == "builtin_function") {
                    // `const Box = @This();`
                    Some(found) if self.text(found) == "@This()" => {
                        if let Some(owner) = self.scopes[outer].owner.clone() {
                            self.aliases.insert(name, owner);
                        }
                    }
                    Some(found) if self.text(found).starts_with("@import") => {}
                    _ => {
                        // `const Box = shapes.Box;` is the type itself.
                        let same = found.filter(|found| found.kind() == "field_expression");
                        let same = same.and_then(|found| found.child_by_field_name("member"));
                        let same = same.map(|same| self.text(same).to_string());
                        match same.filter(|same| same.starts_with(char::is_uppercase)) {
                            Some(same) if name.starts_with(char::is_uppercase) => {
                                if same != name {
                                    self.aliases.insert(name, same);
                                }
                            }
                            _ if parts.last().copied().is_some_and(is_zig_type) => {}
                            _ => self.declare(outer, &name, field("type"), value(found)),
                        }
                    }
                }
            }
            "container_field" => {
                if let Some(name) = field("name") {
                    let name = text(self, name);
                    self.declare(outer, &name, field("type"), None);
                }
            }
            // `for (shapes) |shape|`, `if (found) |shape|`
            "payload" => {
                let Some(around) = node.up() else { return };
                let over: Vec<_> = named(around)
                    .into_iter()
                    .take_while(|part| *part != node)
                    .collect();
                let from = match around.kind() {
                    "for_statement" | "for_expression" => From::Element,
                    _ => From::Value,
                };
                let is_error = around.kind().starts_with("catch");
                for (index, name) in named(node).into_iter().enumerate() {
                    let over = over.get(index).filter(|_| !is_error);
                    let name = self.text(name).trim_start_matches('*').to_string();
                    self.declare(outer, &name, None, over.map(|over| (*over, outer, from)));
                }
            }
            "assignment" | "assignment_expression" | "operator_assignment" => {
                let (Some(left), right) = (
                    field("left").or_else(|| field("target")),
                    field("right").or_else(|| field("result")),
                ) else {
                    return;
                };
                let declared = field("type");
                // `copy.__class__ = self.__class__`
                if left.kind() == "attribute" && self.text(left).ends_with(".__class__") {
                    let object = left.child_by_field_name("object");
                    if let Some(object) = object.filter(|object| object.kind() == "identifier") {
                        let name = text(self, object);
                        self.declare(inner, &name, None, None);
                    }
                }
                match (right, declared) {
                    (Some(right), _) => self.assign(inner, left, right, declared),
                    // `shape: Shape` in a class body.
                    (None, Some(_)) if left.kind() == "identifier" => {
                        let name = text(self, left);
                        self.declare(inner, &name, declared, None);
                    }
                    _ => {}
                }
                if matches!(
                    left.kind(),
                    "pattern_list" | "tuple_pattern" | "left_assignment_list" | "list_literal"
                ) {
                    let parts = named(left);
                    let rest = parts
                        .iter()
                        .position(|part| part.kind() == "list_splat_pattern");
                    match (rest, right) {
                        (Some(rest), Some(right)) => {
                            for part in &parts[rest..] {
                                self.declare_pattern(inner, *part);
                            }
                            for (index, part) in parts[..rest].iter().enumerate() {
                                if part.kind() != "identifier" {
                                    self.declare_pattern(inner, *part);
                                    continue;
                                }
                                let name = text(self, *part);
                                let value = Some((right, inner, From::Part(index)));
                                self.declare(inner, &name, None, value);
                            }
                        }
                        _ => self.bind_parts(inner, left, right),
                    }
                }
            }
            "named_expression" => {
                if let (Some(name), Some(found)) = (field("name"), field("value")) {
                    self.assign(inner, name, found, None);
                }
            }
            // `switch v := x.(type)`: what `v` is, each `case` tells.
            "type_switch_statement" => {
                if let Some(name) = field("alias").and_then(|names| names.named_child(0)) {
                    let name = text(self, name);
                    self.declare(inner, &name, None, None);
                }
            }
            "short_var_declaration" | "assignment_statement" if self.lang == Lang::Go => {
                let (Some(left), Some(right)) = (field("left"), field("right")) else {
                    return;
                };
                let (left, right) = (named(left), named(right));
                for (index, name) in left.iter().enumerate() {
                    let found = right.get(index).filter(|_| left.len() == right.len());
                    let first = right.first().filter(|_| right.len() == 1);
                    let first = first.map(|call| (*call, outer, From::Result(index)));
                    let name = text(self, *name);
                    if node.kind() == "short_var_declaration" {
                        self.declare(outer, &name, None, value(found.copied()).or(first));
                    }
                }
            }
            "var_spec" | "const_spec" => {
                // `Two` after `One Kind = iota` is of the same type.
                let mut said = node;
                while said.kind() == "const_spec" && said.child_by_field_name("value").is_none() {
                    match said.prev_named_sibling() {
                        Some(before) => said = before,
                        None => break,
                    }
                }
                let field = |name: &str| said.child_by_field_name(name);
                let values = field("value").map(named).unwrap_or_default();
                let mut cursor = node.walk();
                let names: Vec<_> = node.children_by_field_name("name", &mut cursor).collect();
                for (index, name) in names.iter().enumerate() {
                    let found = values.get(index).filter(|_| names.len() == values.len());
                    let first = values.first().filter(|_| values.len() == 1);
                    let first = first.map(|call| (*call, outer, From::Result(index)));
                    let name = text(self, *name);
                    let found = value(found.copied()).or(first);
                    self.declare(outer, &name, field("type"), found);
                }
            }
            "range_clause" => {
                if let Some(left) = field("left") {
                    // The second name is the element, except over a channel.
                    let names = named(left);
                    for (index, name) in names.iter().enumerate() {
                        let name = text(self, *name);
                        let from = match (index, names.len()) {
                            (1, _) => Some(From::Entry),
                            (0, 1) => Some(From::Element),
                            _ => None,
                        };
                        let element = field("right").and_then(|right| Some((right, outer, from?)));
                        self.declare(outer, &name, None, element);
                    }
                }
            }
            // `var (n, box) = pair;`
            "variable_declarator"
                if node
                    .named_child(0)
                    .is_some_and(|name| name.kind() == "tuple_pattern") =>
            {
                if let Some(pattern) = node.named_child(0) {
                    self.declare_pattern(outer, pattern);
                }
            }
            // Dart's `final (n, box) = pair;`
            "pattern_variable_declaration" => {
                if let Some(pattern) = node.named_child(0) {
                    self.declare_pattern(outer, pattern);
                }
            }
            // Scala's `case (n, box) =>`
            "case_clause" if self.lang == Lang::Scala => {
                let pattern = field("pattern").filter(|part| part.kind() == "tuple_pattern");
                if let Some(pattern) = pattern {
                    self.declare_pattern(inner, pattern);
                }
            }
            "variable_declarator" => {
                let Some(name) = field("name") else { return };
                if self.lang == Lang::Js && self.required(node).is_some() {
                    return;
                }
                let declared = field("type").or_else(|| {
                    node.up()
                        .and_then(|parent| parent.child_by_field_name("type"))
                });
                let found = field("value").or_else(|| {
                    (self.lang == Lang::CSharp)
                        .then(|| named(node).into_iter().skip(1).last())
                        .flatten()
                });
                if name.kind() == "identifier" {
                    let name = text(self, name);
                    self.declare(outer, &name, declared, value(found));
                    let said = self.said_of(node, "type", "");
                    self.say(outer, &name, said);
                } else {
                    self.declare_pattern(outer, name);
                }
            }
            "public_field_definition" | "field_definition" | "property_signature" => {
                if let Some(name) = field("name").or_else(|| field("property")) {
                    let name = text(self, name);
                    self.declare(outer, &name, field("type"), value(field("value")));
                    let said = self.said_of(node, "type", "");
                    self.say(outer, &name, said);
                }
            }
            "property_declaration" => self.bind_property(node, outer),
            "val_definition" | "var_definition" | "val_declaration" | "var_declaration"
                if self.lang == Lang::Scala =>
            {
                if let Some(pattern) = field("pattern").or_else(|| field("name")) {
                    if pattern.kind() == "identifier" {
                        let name = text(self, pattern);
                        self.declare(outer, &name, field("type"), value(field("value")));
                    } else {
                        self.declare_pattern(outer, pattern);
                    }
                }
            }
            "typed_pattern" => {
                if let Some(name) = field("pattern") {
                    let name = text(self, name);
                    self.declare(outer, &name, field("type"), None);
                }
            }
            "initialized_variable_definition"
            | "initialized_identifier"
            | "static_final_declaration" => {
                let Some(name) = field("name") else { return };
                let mut holder = node;
                let mut declared = None;
                for _ in 0..3 {
                    declared = named(holder)
                        .into_iter()
                        .find(|child| child.kind() == "type");
                    if declared.is_some() {
                        break;
                    }
                    match holder.up() {
                        Some(parent) => holder = parent,
                        None => break,
                    }
                }
                let name = text(self, name);
                self.declare(outer, &name, declared, value(field("value")));
            }
            "declaration" if self.lang == Lang::Cpp => {
                self.bind_declarators(node, outer, field("type"))
            }
            "field_declaration" if self.lang == Lang::Cpp && self.cpp_function(node).is_none() => {
                self.bind_declarators(node, outer, field("type"));
            }
            "field_declaration" if self.lang == Lang::Go => {
                let mut cursor = node.walk();
                let names: Vec<_> = node.children_by_field_name("name", &mut cursor).collect();
                for name in names {
                    let name = text(self, name);
                    self.declare(outer, &name, field("type"), None);
                }
            }
            // ---- loops, conditions, handlers
            "for_statement"
            | "for_in_statement"
            | "enhanced_for_statement"
            | "foreach_statement"
            | "for_range_loop"
            | "for_expression"
            | "for_in_clause"
            | "enumerator"
            | "for" => self.bind_loop(node, inner),
            "if_statement" | "guard_statement" | "while_statement" if self.lang == Lang::Swift => {
                // `if let shape = found, let other = …`
                let mut cursor = node.walk();
                let children: Vec<_> = node.children(&mut cursor).collect();
                for (index, child) in children.iter().enumerate() {
                    if child.kind() != "simple_identifier" || index == 0 {
                        continue;
                    }
                    let is_let = children[index - 1].kind() == "value_binding_pattern";
                    let equals = children.get(index + 1).is_some_and(|c| c.kind() == "=");
                    if is_let && equals {
                        if let Some(found) = children.get(index + 2) {
                            let name = text(self, *child);
                            // `guard let shape = shape` names it once more.
                            if name == self.text(*found) {
                                continue;
                            }
                            self.declare(inner, &name, None, Some((*found, outer, From::Value)));
                        }
                    }
                }
            }
            "catch_clause" if self.lang == Lang::Js => {
                if let Some(parameter) = field("parameter") {
                    self.declare_pattern(inner, parameter);
                }
            }
            "catch_clause" if self.lang == Lang::Php => {
                if let Some(name) = field("name") {
                    let name = text(self, name);
                    self.declare(inner, &name, field("type"), None);
                }
            }
            "catch_block" => {
                let children = named(node);
                if let Some(name) = children.first().filter(|c| c.kind() == "identifier") {
                    let name = text(self, *name);
                    self.declare(inner, &name, children.get(1).copied(), None);
                }
            }
            "as_pattern" => {
                if let Some(alias) = field("alias") {
                    self.declare_pattern(outer, alias);
                }
            }
            // `/** @var Box $box */`
            "comment" if self.lang == Lang::Php && self.has_docs => {
                let told = crate::doc::told_with_name(self.text(node), "var");
                if let Some((name, ty)) = told {
                    let said = self.told_in_text(ty, 0);
                    let name = format!("${name}");
                    self.declare(outer, &name, None, None);
                    self.say(outer, &name, said);
                }
            }
            // `case let box as Box:`, `guard case let box as Box = any`
            "pattern" if self.lang == Lang::Swift => {
                let sign = node.next_sibling().filter(|sign| self.text(*sign) == "as");
                let ty = sign.and_then(|sign| sign.next_sibling()).filter(is_type);
                if let (Some(name), Some(ty)) = (field("bound_identifier"), ty) {
                    let name = text(self, name);
                    self.declare(outer, &name, Some(ty), None);
                }
            }
            // `case Some(box) => box.area()`
            "case_class_pattern" if self.lang == Lang::Scala => {
                let ty = field("type").map_or("", |ty| self.text(ty));
                let matched = node.up().and_then(|clause| clause.up()?.up());
                let value = matched
                    .filter(|matched| matched.kind() == "match_expression" && ty == "Some")
                    .and_then(|matched| matched.child_by_field_name("value"));
                if let Some(name) = field("pattern").filter(|name| name.kind() == "identifier") {
                    let name = text(self, name);
                    let value = value.map(|value| (value, outer, From::Element));
                    self.declare(outer, &name, None, value);
                }
            }
            // `from box in boxes select box.Area()`
            "from_clause" if self.lang == Lang::CSharp => {
                let parts = named(node);
                if let (Some(name), Some(list)) = (field("name"), parts.last()) {
                    let name = text(self, name);
                    self.declare(
                        outer,
                        &name,
                        field("type"),
                        Some((*list, outer, From::Element)),
                    );
                }
            }
            "instanceof_expression" => {
                if let (Some(name), Some(ty)) = (field("name"), field("right")) {
                    self.bind_tested(node, outer, name, ty);
                }
            }
            _ => {}
        }
    }

    /// `x instanceof Box box`: `box` is known in the statement, and below it after
    /// `if (!(x instanceof Box box)) return;`.
    fn bind_tested(&mut self, test: Node<'t>, scope: usize, name: Node<'t>, ty: Node<'t>) {
        let name = self.text(name).to_string();
        self.declare(scope, &name, Some(ty), None);
        let outer = self.scopes[scope].parent;
        if let Some(outer) = outer.filter(|_| crate::told::is_below(self.source, test)) {
            self.declare(outer, &name, Some(ty), None);
        }
    }

    fn bind_parameter(&mut self, node: Node<'t>, scope: usize) {
        let children = named(node);
        let is_name = |child: &Node<'_>| {
            matches!(
                child.kind(),
                "identifier" | "simple_identifier" | "variable_name"
            )
        };
        let (name, ty) = match self.lang {
            Lang::Kotlin => (
                children.iter().copied().find(is_name),
                children.iter().copied().find(is_type),
            ),
            // `by shape: Shape`: both the name and the type are called `name`.
            Lang::Swift => {
                let mut cursor = node.walk();
                let mut both = node.children_by_field_name("name", &mut cursor);
                (both.next(), both.next())
            }
            Lang::Dart => (
                node.child_by_field_name("name")
                    .or_else(|| children.iter().copied().find(is_name)),
                children.iter().copied().find(|c| c.kind() == "type"),
            ),
            _ => (
                node.child_by_field_name("name")
                    .or_else(|| children.iter().copied().rfind(is_name)),
                node.child_by_field_name("type")
                    .or_else(|| children.iter().copied().find(|c| c.kind() == "catch_type")),
            ),
        };
        let Some(name) = name else { return };
        let text = self.text(name).to_string();
        if ty.is_none() {
            // `boxes.map((b) => b.area())`
            let list = node.up();
            let all = list.map(named).unwrap_or_default();
            let place = all.iter().position(|other| *other == node).unwrap_or(0);
            let mut around = list;
            if self.lang == Lang::Swift {
                around = around.and_then(|parameters| parameters.up());
            }
            let lambda = around.and_then(|list| list.up());
            if let Some(lambda) = lambda.filter(|lambda| is_lambda(*lambda)) {
                return self.declare_lambda_parameter(scope, name, lambda, (place, all.len()));
            }
        }
        // `Shape... shapes` is an array.
        let is_several = matches!(node.kind(), "spread_parameter" | "variadic_parameter");
        self.declare(scope, &text, ty, None);
        if is_several && ty.is_some() {
            if let Some(binding) = self.scopes[scope].names.get_mut(&text) {
                binding.array = true;
            }
        }
        let function = node.up().and_then(|list| list.up());
        let bare = text.trim_start_matches('$');
        let said = function.and_then(|function| self.said_of(function, "param", bare));
        self.say(scope, &text, said.clone());
        if node.kind() == "property_promotion_parameter" {
            if let Some(owner) = self.this_scope(scope) {
                self.declare(owner, bare, ty, None);
                let said = self.said_of(node, "var", "").or(said);
                self.say(owner, bare, said);
            }
        }
    }

    /// C++: `const Shape &a, *b = …`.
    fn bind_declarators(&mut self, node: Node<'t>, scope: usize, ty: Option<Node<'t>>) {
        let mut cursor = node.walk();
        let declarators: Vec<_> = node
            .children_by_field_name("declarator", &mut cursor)
            .collect();
        for mut declarator in declarators {
            // `if (auto *box = find())` has its value here.
            let mut found = node
                .child_by_field_name("default_value")
                .or_else(|| node.child_by_field_name("value"));
            let mut array = false;
            let name = loop {
                match declarator.kind() {
                    "identifier" | "field_identifier" => break Some(declarator),
                    "function_declarator" if !is_object(declarator) => break None,
                    "structured_binding_declarator" => break None,
                    // `Box few[2][3]` holds arrays.
                    "array_declarator" if array => break None,
                    "array_declarator" => array = true,
                    "init_declarator" => found = declarator.child_by_field_name("value"),
                    _ => {}
                }
                match declarator
                    .child_by_field_name("declarator")
                    .or_else(|| declarator.named_child(0))
                {
                    Some(inner) => declarator = inner,
                    None => break None,
                }
            };
            match name {
                Some(name) => {
                    let name = self.text(name).to_string();
                    self.declare(scope, &name, ty, found.map(|v| (v, scope, From::Value)));
                    if let Some(binding) = self.scopes[scope].names.get_mut(&name) {
                        binding.array |= array;
                    }
                }
                None if declarator.kind() != "function_declarator" => {
                    self.declare_pattern(scope, declarator)
                }
                None => {}
            }
        }
    }

    /// `property_declaration` of Kotlin, Swift, C# and PHP.
    fn bind_property(&mut self, node: Node<'t>, scope: usize) {
        let children = named(node);
        let (name, ty, value) = match self.lang {
            Lang::Kotlin => {
                let Some(variable) = children
                    .iter()
                    .copied()
                    .find(|c| c.kind() == "variable_declaration")
                else {
                    for child in children {
                        if child.kind() == "multi_variable_declaration" {
                            self.declare_pattern(scope, child);
                        }
                    }
                    return;
                };
                let value = children
                    .iter()
                    .copied()
                    .skip_while(|c| *c != variable)
                    .skip(1)
                    .find(|c| !matches!(c.kind(), "type_constraints" | "getter" | "setter"));
                (
                    variable.named_child(0),
                    named(variable).into_iter().find(is_type),
                    value,
                )
            }
            Lang::Swift => (
                node.child_by_field_name("name")
                    .and_then(|pattern| pattern.child_by_field_name("bound_identifier")),
                children
                    .iter()
                    .copied()
                    .find(|c| c.kind() == "type_annotation"),
                node.child_by_field_name("value"),
            ),
            Lang::Php => {
                for element in &children {
                    if element.kind() == "property_element" {
                        if let Some(name) = element
                            .child_by_field_name("name")
                            .or_else(|| element.named_child(0))
                        {
                            let name = self.text(name).trim_start_matches('$').to_string();
                            let value = element
                                .child_by_field_name("default_value")
                                .map(|value| (value, scope, From::Value));
                            self.declare(scope, &name, node.child_by_field_name("type"), value);
                            let said = self.said_of(node, "var", "");
                            self.say(scope, &name, said);
                        }
                    }
                }
                return;
            }
            _ => (
                node.child_by_field_name("name"),
                node.child_by_field_name("type"),
                node.child_by_field_name("value"),
            ),
        };
        // Swift's `let (n, box) = pair`
        if let (None, Lang::Swift, Some(pattern)) =
            (name, self.lang, node.child_by_field_name("name"))
        {
            return self.declare_pattern(scope, pattern);
        }
        if let Some(name) = name {
            let name = self.text(name).to_string();
            self.declare(scope, &name, ty, value.map(|v| (v, scope, From::Value)));
        }
    }

    /// The name that a loop gives, its type, and what it goes over.
    fn loop_of(&self, node: Node<'t>) -> Option<Loop<'t>> {
        let field = |name: &str| node.child_by_field_name(name);
        Some(match (self.lang, node.kind()) {
            (Lang::Python, _) => (field("left"), None, field("right")),
            (Lang::Js, "for_in_statement") => {
                let of = field("operator").is_none_or(|operator| self.text(operator) == "of");
                (field("left"), None, field("right").filter(|_| of))
            }
            (Lang::Java, "enhanced_for_statement") => {
                (field("name"), field("type"), field("value"))
            }
            (Lang::CSharp, "foreach_statement") => (field("left"), field("type"), field("right")),
            (Lang::Cpp, "for_range_loop") => {
                let mut name = field("declarator");
                while let Some(inner) = name.filter(|n| n.kind() == "reference_declarator") {
                    name = inner.named_child(0);
                }
                (name, None, field("right"))
            }
            // `for (name, box) in boxes`
            (Lang::Swift, "for_statement")
                if field("item").is_some_and(|item| item.named_child_count() == 2) =>
            {
                (field("item"), None, field("collection"))
            }
            (Lang::Swift, "for_statement") => (
                field("item").and_then(|item| item.child_by_field_name("bound_identifier")),
                None,
                field("collection"),
            ),
            (Lang::Dart, "for_statement") => (
                field("name"),
                named(node).into_iter().find(|c| c.kind() == "type"),
                field("value"),
            ),
            (Lang::Kotlin, "for_statement") => {
                let children = named(node);
                let is_name = |c: &Node<'_>| {
                    matches!(
                        c.kind(),
                        "variable_declaration" | "multi_variable_declaration"
                    )
                };
                let at = children.iter().position(is_name)?;
                let one = Some(children[at]).filter(|c| c.kind() == "variable_declaration");
                (
                    one.map_or(Some(children[at]), |one| one.named_child(0)),
                    one.and_then(|one| one.named_child(1)),
                    children.get(at + 1).copied(),
                )
            }
            (Lang::Scala, "enumerator") => {
                let children = named(node);
                (
                    children.first().copied(),
                    None,
                    children.get(1).copied().filter(|_| children.len() == 2),
                )
            }
            (Lang::Php, "foreach_statement") => {
                let children = named(node);
                let name = children.get(1).copied();
                // `foreach ($boxes as $name => $box)`
                let pair = name.filter(|name| name.kind() == "pair");
                let value = pair.and_then(|pair| pair.named_child(1));
                (value.or(name), None, children.first().copied())
            }
            // The value stands in an `in` of its own.
            (Lang::Ruby, "for") => {
                let list = field("value").map(|list| match list.kind() {
                    "in" => list.named_child(0).unwrap_or(list),
                    _ => list,
                });
                (field("pattern"), None, list)
            }
            _ => return None,
        })
    }

    fn bind_loop(&mut self, node: Node<'t>, scope: usize) {
        let ty = node.child_by_field_name("type");
        if node.kind() == "for_range_loop"
            && ty.is_some_and(|ty| ty.kind() != "placeholder_type_specifier")
        {
            return self.bind_declarators(node, scope, ty);
        }
        let Some((name, ty, over)) = self.loop_of(node) else {
            return;
        };
        // Scala's `for (a <- as; b <- a.items)` binds for all that follows.
        let scope = if node.kind() == "enumerator" {
            self.scopes[scope].parent.map_or(scope, |_| scope)
        } else {
            scope
        };
        let Some(name) = name else { return };
        // `for box, size in zip(boxes, sizes)`
        let zipped = over.filter(|over| self.lang == Lang::Python && over.kind() == "call");
        let zipped = zipped.filter(|over| {
            let function = over.child_by_field_name("function");
            function.is_some_and(|function| self.text(function) == "zip")
        });
        if let Some(call) =
            zipped.filter(|_| matches!(name.kind(), "pattern_list" | "tuple_pattern"))
        {
            for (index, part) in named(name).into_iter().enumerate() {
                let list = self.argument(call, index);
                match (part.kind(), list) {
                    ("identifier", Some(list)) => {
                        let part = self.text(part).to_string();
                        self.declare(scope, &part, None, Some((list, scope, From::Element)));
                    }
                    _ => self.declare_pattern(scope, part),
                }
            }
            return;
        }
        if matches!(
            name.kind(),
            "identifier" | "simple_identifier" | "variable_name"
        ) {
            let name = self.text(name).to_string();
            let mut cursor = node.walk();
            let waits = node
                .children(&mut cursor)
                .any(|part| part.kind() == "await");
            let from = match waits {
                true => From::Settled,
                false => From::Element,
            };
            self.declare(scope, &name, ty, over.map(|over| (over, scope, from)));
        } else if let ([key, value], true) = (
            &*named(name),
            matches!(
                name.kind(),
                "pattern_list"
                    | "tuple_pattern"
                    | "list_literal"
                    | "array_pattern"
                    | "structured_binding_declarator"
                    | "multi_variable_declaration"
            ) || self.lang == Lang::Swift && name.kind() == "pattern",
        ) {
            self.declare_pattern(scope, *key);
            let inner = value
                .named_child(0)
                .filter(|_| value.named_child_count() == 1);
            let inner = inner.unwrap_or(*value);
            if matches!(inner.kind(), "identifier" | "simple_identifier") {
                let name = self.text(inner).to_string();
                let entry = over.map(|over| (over, scope, From::Entry));
                self.declare(scope, &name, None, entry);
            } else {
                self.declare_pattern(scope, *value);
            }
        } else {
            self.declare_pattern(scope, name);
        }
    }

    // ---- expressions ----------------------------------------------------

    fn is_this(&self, node: Node<'_>) -> bool {
        match node.kind() {
            "this" | "this_expression" | "self_expression" | "self" => true,
            "identifier" | "variable_name" | "relative_scope" | "name" => {
                matches!(
                    (self.lang, self.text(node)),
                    (Lang::Python, "self" | "cls")
                        | (Lang::Php, "$this" | "self" | "static")
                        | (Lang::Scala | Lang::Kotlin | Lang::Dart, "this")
                )
            }
            _ => false,
        }
    }

    /// `cls()`, `new this()` and `self.class.new`: one more of the own class.
    fn is_one_more(&self, node: Node<'_>) -> bool {
        let field = |name: &str| node.child_by_field_name(name).map(|part| self.text(part));
        match (self.lang, node.kind()) {
            (Lang::Python, "call") => matches!(
                field("function"),
                Some(
                    "cls"
                        | "self.__class__"
                        | "type(self)"
                        | "cls.__new__"
                        | "super().__new__"
                        | "object.__new__"
                )
            ),
            (_, "new_expression") => {
                matches!(field("constructor"), Some("this" | "this.constructor"))
            }
            (Lang::Ruby, "call") => {
                field("method") == Some("new")
                    && matches!(field("receiver"), None | Some("self.class" | "self"))
            }
            (Lang::Ruby, "identifier") => self.text(node) == "new",
            _ => false,
        }
    }

    fn is_super(&self, node: Node<'_>) -> bool {
        match node.kind() {
            "super" | "super_expression" | "base" | "base_expression" => true,
            "identifier" | "relative_scope" | "name" => matches!(
                (self.lang, self.text(node)),
                (Lang::Php, "parent") | (Lang::Scala | Lang::Kotlin | Lang::Dart, "super")
            ),
            // `super().area()`
            "call" if self.lang == Lang::Python => node
                .child_by_field_name("function")
                .is_some_and(|function| self.text(function) == "super"),
            _ => false,
        }
    }

    fn receiver(&self, node: Option<Node<'t>>, access: Node<'t>) -> Receiver<'t> {
        match node {
            Some(node) if self.is_this(node) => Receiver::This,
            Some(node) if self.is_super(node) => Receiver::Super,
            Some(node) => Receiver::Value {
                node,
                arrow: access
                    .child_by_field_name("operator")
                    .is_some_and(|operator| operator.kind() == "->"),
            },
            // `this` and `base` are no named nodes in some grammars.
            None => match access.child(0).map(|first| first.kind()) {
                Some("base" | "super") => Receiver::Super,
                _ => Receiver::This,
            },
        }
    }

    /// `q` for the value before the last `.` of `!q.ok` and `s.size + q.size`,
    /// which the Swift grammar reads as `(s.size + q).size`.
    fn last_operand(&self, object: Node<'t>) -> Node<'t> {
        let mut last = object;
        if self.lang != Lang::Swift {
            return last;
        }
        loop {
            let inner = match last.kind() {
                "additive_expression" | "multiplicative_expression" => {
                    last.child_by_field_name("rhs")
                }
                // `.zero.size` starts with a member of a type that is not written.
                "prefix_expression" if !self.text(last).starts_with('.') => {
                    last.child_by_field_name("target")
                }
                _ => None,
            };
            match inner {
                Some(inner) => last = inner,
                None => return last,
            }
        }
    }

    /// Object and member of a member access.
    fn access(&self, node: Node<'t>) -> Option<(Receiver<'t>, Node<'t>)> {
        let field = |name: &str| node.child_by_field_name(name);
        let (object, name) = match node.kind() {
            "attribute" => (field("object"), field("attribute")?),
            "member_expression" | "null_aware_member_expression" => {
                (field("object"), field("property")?)
            }
            "field_access" => (field("object"), field("field")?),
            "member_access_expression" | "nullsafe_member_access_expression" => (
                field("expression").or_else(|| field("object")),
                field("name")?,
            ),
            "selector_expression" => (field("operand"), field("field")?),
            "field_expression" if self.lang == Lang::Zig => {
                (Some(field("object")?), field("member")?)
            }
            "field_expression" => (
                field("value").or_else(|| field("argument")),
                field("field")?,
            ),
            "navigation_expression" => match field("suffix") {
                Some(suffix) => {
                    let object = field("target").map(|object| self.last_operand(object));
                    (object, suffix.child_by_field_name("suffix")?)
                }
                None => {
                    let children = named(node);
                    let name = *children.last().filter(|_| children.len() > 1)?;
                    (children.first().copied(), name)
                }
            },
            // `box.size = 1` in Dart.
            "assignable_expression" if self.lang == Lang::Dart => {
                (field("object"), field("property")?)
            }
            // `box..size = 1`
            "cascade_section" => {
                let selector = node.named_child(0)?;
                let name = selector.named_child(0)?;
                if selector.kind() != "cascade_selector" || name.kind() != "identifier" {
                    return None;
                }
                (Some(before_cascade(node)?), name)
            }
            "method_reference" => {
                let children = named(node);
                let name = *children.last().filter(|_| children.len() > 1)?;
                (children.first().copied(), name)
            }
            "conditional_access_expression" => {
                let name = named(node)
                    .into_iter()
                    .find(|child| child.kind() == "member_binding_expression")?;
                (field("condition"), name.child_by_field_name("name")?)
            }
            "scoped_property_access_expression" | "class_constant_access_expression" => {
                (field("scope"), field("name")?)
            }
            _ => return None,
        };
        Some((self.receiver(object, node), plain_name(name)))
    }

    /// The name a call names and what stands before it.
    fn callee(&self, node: Node<'t>) -> Option<(Node<'t>, Receiver<'t>)> {
        let field = |name: &str| node.child_by_field_name(name);
        match node.kind() {
            "method_invocation" => Some(match field("object") {
                Some(object) => (field("name")?, self.receiver(Some(object), node)),
                None => (field("name")?, Receiver::None),
            }),
            "member_call_expression" | "nullsafe_member_call_expression" => {
                Some((field("name")?, self.receiver(field("object"), node)))
            }
            "scoped_call_expression" => Some((field("name")?, self.receiver(field("scope"), node))),
            "function_call_expression" => Some((field("function")?, Receiver::None)),
            "call" if self.lang == Lang::Ruby => Some(match field("receiver") {
                Some(receiver) => (field("method")?, self.receiver(Some(receiver), node)),
                None => (field("method")?, Receiver::None),
            }),
            "method_reference" if self.lang == Lang::Java => {
                self.access(node).map(|(receiver, name)| (name, receiver))
            }
            "cascade_call_expression" => {
                let before = before_cascade(node.up()?)?;
                Some((field("property")?, self.receiver(Some(before), node)))
            }
            "call" | "call_expression" | "invocation_expression" => {
                let mut function = field("function").or_else(|| node.named_child(0))?;
                while matches!(
                    function.kind(),
                    "generic_function" | "instantiation_expression"
                ) {
                    function = function
                        .child_by_field_name("function")
                        .or_else(|| function.named_child(0))?;
                }
                match function.kind() {
                    "member_binding_expression" => {
                        let mut around = node.up()?;
                        while around.kind() != "conditional_access_expression" {
                            around = around.up()?;
                        }
                        let object = around.child_by_field_name("condition");
                        let name = function.child_by_field_name("name")?;
                        Some((plain_name(name), self.receiver(object, around)))
                    }
                    "qualified_identifier" => {
                        // `Shape::make()`, `ns::Shape::make()`
                        let mut scope = function.child_by_field_name("scope");
                        let mut name = function.child_by_field_name("name")?;
                        while name.kind() == "qualified_identifier" {
                            scope = name.child_by_field_name("scope");
                            name = name.child_by_field_name("name")?;
                        }
                        Some((plain_name(name), self.receiver(scope, function)))
                    }
                    _ => match self.access(function) {
                        Some((receiver, name)) => Some((name, receiver)),
                        None => Some((plain_name(function), Receiver::None)),
                    },
                }
            }
            _ => None,
        }
    }

    fn this_type(&self, scope: usize) -> Option<Of> {
        let mut at = scope;
        loop {
            let here = &self.scopes[at];
            if here.kind == Kind::OwnThis {
                return None;
            }
            if here.kind == Kind::Type || here.owner.is_some() {
                let is_first = |(place, _): &(usize, _)| *place == 0;
                let is_open = here.generics.values().any(is_first);
                let held = is_open.then(|| Box::new(Ty::plain(OPEN)));
                let name = here.owner.as_deref()?;
                return Some(Of::ty(Ty::with(name, held)));
            }
            at = here.parent?;
        }
    }

    fn super_type(&self, scope: usize) -> Option<Of> {
        let this = self.this_type(scope)?;
        let base = self.types.get(&this.known()?.name)?.bases.first()?;
        // `def manager(superclass): class Manager(superclass): …`
        if self.lang == Lang::Python && self.lookup(base, scope).is_some_and(|b| b.opaque) {
            return None;
        }
        Some(Of::ty(Ty::plain(base.clone())))
    }

    /// The member `name` that this file declares for a type.
    fn member(&self, owner: &str, name: &str) -> Option<&Binding<'t>> {
        self.types
            .get(owner)?
            .scopes
            .iter()
            .find_map(|scope| self.scopes[*scope].names.get(name))
    }

    fn lookup(&self, name: &str, scope: usize) -> Option<&Binding<'t>> {
        let mut at = scope;
        loop {
            let here = &self.scopes[at];
            if here.kind != Kind::Type || self.lang.implicit_this() {
                if let Some(binding) = here.names.get(name) {
                    return Some(binding);
                }
            }
            if self.lang.implicit_this() && here.kind == Kind::Function {
                let member = here.owner.as_deref().and_then(|o| self.member(o, name));
                if member.is_some() {
                    return member;
                }
            }
            at = here.parent?;
        }
    }

    /// `api` with `const api = { load() {} }`.
    fn is_object_named(&self, node: Node<'t>, scope: usize) -> bool {
        self.lang == Lang::Js
            && node.kind() == "identifier"
            && self.lookup(self.text(node), scope).is_some_and(|binding| {
                match binding.values.as_slice() {
                    [(value, ..)] => crate::qualified::is_object(self.source, *value),
                    _ => false,
                }
            })
    }

    fn binding_type(&self, binding: &Binding<'t>, depth: usize) -> Option<Of> {
        if depth > MAX_DEPTH {
            return None;
        }
        if binding.container {
            return Some(Of::ty(Ty::plain("{}")));
        }
        if let Some(said) = self.better(binding.said.as_ref(), binding.declared, binding.scope) {
            return Some(Of::ty(said));
        }
        if let Some(declared) = binding.declared {
            if let Some(ty) = self.type_of(declared, binding.scope) {
                if binding.array {
                    return Some(Of::ty(Ty::list(ty)));
                }
                return match self.this_type(binding.scope).as_ref().and_then(Of::known) {
                    Some(this) => Some(Of::ty(ty.of_self(this))),
                    None => (ty.name != SELF).then(|| Of::ty(ty)),
                };
            }
            if !is_inferred(self.text(declared)) {
                return None;
            }
        }
        if binding.fixture && binding.values.is_empty() {
            let name = self.name_of(binding)?;
            let start = Start::Fixture(name.to_string());
            return Some(Of {
                start,
                path: Vec::new(),
                named: false,
                told: false,
            });
        }
        if binding.opaque {
            return None;
        }
        let mut found: Option<Of> = None;
        for (value, scope, from) in &binding.values {
            if is_null(value.kind()) || self.text(*value) == "null" || self.text(*value) == "nil" {
                continue;
            }
            let of = self.got(*value, *scope, *from, depth + 1)?;
            match &found {
                Some(before) if *before != of => return None,
                _ => found = Some(of),
            }
        }
        found
    }

    fn name_of(&self, binding: &Binding<'t>) -> Option<&str> {
        let mut names = self.scopes[binding.scope].names.iter();
        let found = names.find(|(_, other)| std::ptr::eq(*other, binding));
        found.map(|(name, _)| name.as_str())
    }

    /// What `value` gives where a name gets something `from` it.
    fn got(&self, value: Node<'t>, scope: usize, from: From<'t>, depth: usize) -> Option<Of> {
        match from {
            From::Result(index) => self.result_at(value, scope, index, depth),
            From::Given(index) => self.given(value, scope, index, depth),
            From::Item(index) if self.is_apart(value) => self.item_of(value, scope, index, depth),
            _ => self.taken(self.infer(value, scope, depth)?, from, depth),
        }
    }

    /// The value itself or something in it.
    fn taken(&self, of: Of, from: From<'t>, depth: usize) -> Option<Of> {
        let step = match from {
            From::Value | From::Result(_) | From::Given(_) => {
                return Some(Of { named: false, ..of })
            }
            From::Settled => {
                let of = self.step(of, "[]".to_string(), depth)?;
                return match of.known().is_some_and(Ty::is_awaited) {
                    true => self.step(of, "await".to_string(), depth),
                    false => Some(of),
                };
            }
            From::Element => "[]".to_string(),
            From::Entry => "{}".to_string(),
            From::Item(index) => format!("[{index}]"),
            From::Part(index) => {
                of.known().and_then(Ty::element)?;
                format!("[{index}]")
            }
            From::Argument(index, count) => format!("({index}/{count})"),
            From::Awaited => "await".to_string(),
            From::Member(name) => self.text(name).to_string(),
        };
        self.step(of, step, depth)
    }

    /// A list of what `of` is, or of what nobody tells.
    fn in_list(&self, of: Option<Of>, depth: usize) -> Option<Of> {
        let of = of.filter(|of| !of.named);
        of.and_then(|of| self.step(of, "=[]".to_string(), depth))
            .or_else(|| Some(Of::ty(Ty::plain("[]"))))
    }

    fn step(&self, of: Of, name: String, depth: usize) -> Option<Of> {
        // PHP's `All::$reg`
        let name = name.trim_start_matches('$').to_string();
        // `boxes->area()` with `Box boxes[4]` is one of the first.
        let is_array = |ty: &Ty| self.lang == Lang::Cpp && ty.name == "[]" && !takes_out(&name);
        let first = of.known().filter(|ty| is_array(ty)).and_then(Ty::element);
        let of = match first.filter(|_| !name.starts_with('=')) {
            Some(first) => Of::ty(first),
            None => of,
        };
        if let Some(ty) = of.known().filter(|_| !of.named) {
            // A type of this file may have such a member of its own.
            let function = name.strip_suffix("()");
            let is_own = self
                .types
                .get(&ty.name)
                .is_some_and(|facts| match function {
                    Some(function) => facts.methods.contains(function),
                    None => true,
                });
            let held = match is_own {
                true => Held::Unknown,
                false => step_in(self.lang, ty, &name),
            };
            match held {
                Held::Type(ty) => return Some(Of::ty(ty)),
                Held::Nothing => return None,
                Held::Unknown => {}
            }
            let is_free = function.is_none_or(|function| {
                let facts = self.types.get(&ty.name);
                facts.is_none_or(|facts| !facts.methods.contains(function))
            });
            let facts = self.types.get(&ty.name).filter(|_| is_free);
            let holds = facts
                .map(|facts| facts.holds.as_slice())
                .unwrap_or_default();
            if let Some(ty) = holds
                .iter()
                .find_map(|base| match step_in(self.lang, base, &name) {
                    Held::Type(ty) => Some(ty),
                    _ => None,
                })
            {
                let receiver = of.known();
                return filled(Of::ty(ty), receiver);
            }
        }
        if let Some(ty) = of.known() {
            if let Some(function) = name.strip_suffix("()") {
                let key = (ty.name.clone(), function.to_string());
                if let Some(index) = self.returns_of.get(&key) {
                    return self.returned(*index, Some(ty), depth);
                }
                if self
                    .types
                    .get(&ty.name)
                    .is_some_and(|facts| facts.methods.contains(function))
                {
                    return None;
                }
                let member = self.member(&ty.name, function);
                if let Some(given) = member.and_then(|member| self.given_by(member)) {
                    return filled(Of::ty(given), Some(ty));
                }
            } else if let Some(member) = self.member(&ty.name, &name) {
                return self.member_binding(member, Some(ty), depth);
            } else if let Some(index) = self.returns_of.get(&(ty.name.clone(), name.clone())) {
                // A property.
                return self.returned(*index, Some(ty), depth);
            }
        }
        if of.path.len() >= MAX_STEPS {
            return None;
        }
        let mut path = of.path;
        path.push(name);
        Some(Of {
            start: of.start,
            path,
            named: false,
            told: false,
        })
    }

    /// What a function of this file is declared to return.
    /// The result `index` of a Go call, or the value itself: `b, ok := x.(Box)`.
    fn result_at(&self, call: Node<'t>, scope: usize, index: usize, depth: usize) -> Option<Of> {
        if index == 0 {
            return self.taken(self.infer(call, scope, depth)?, From::Value, depth);
        }
        let (callee, receiver) = self.callee(call)?;
        let name = self.text(callee);
        let owner = match receiver {
            Receiver::None => Some(String::new()),
            _ => {
                let of = self.receiver_type(receiver, scope, depth + 1);
                of.and_then(|of| Some(of.known()?.name.clone()))
            }
        };
        let here = owner.and_then(|owner| self.returns_of.get(&(owner, name.to_string())));
        if let Some(here) = here {
            let here = &self.returns[*here];
            return self
                .type_of(*here.several.get(index)?, here.scope)
                .map(Of::ty);
        }
        let mut of = self.infer_call(call, scope, depth)?;
        match (of.path.last_mut(), &mut of.start) {
            (Some(step), _) => *step = format!("{}|{index}()", step.strip_suffix("()")?),
            (None, Start::Function(function)) => *function = format!("{function}|{index}"),
            _ => return None,
        }
        Some(of)
    }

    /// What a member that holds a function gives: `make: () => Box`.
    fn given_by(&self, member: &Binding<'t>) -> Option<Ty> {
        let declared = member.declared?;
        let mut ty = declared;
        while matches!(ty.kind(), "type_annotation" | "parenthesized_type") {
            ty = ty.named_child(0)?;
        }
        // `Callable[[int], Box]`
        if self.lang == Lang::Python {
            let given = self
                .text(ty)
                .rsplit_once("Callable[")?
                .1
                .strip_suffix(']')?;
            let result = *crate::doc::parts(given, ',').last()?;
            return self.told_in_text(result, 0);
        }
        if ty.kind() != "function_type" {
            return None;
        }
        let result = ty
            .child_by_field_name("return_type")
            .or_else(|| ty.child_by_field_name("result"))?;
        self.open_type_of(result, member.scope)
    }

    /// The type of a member of `receiver`.
    fn member_binding(
        &self,
        member: &Binding<'t>,
        receiver: Option<&Ty>,
        depth: usize,
    ) -> Option<Of> {
        let declared = member
            .declared
            .filter(|_| !member.array && !member.container);
        let open = declared.and_then(|ty| self.open_type_of(ty, member.scope));
        let of = match open.filter(Ty::is_partly) {
            Some(open) => Of::ty(open),
            None => self.binding_type(member, depth + 1)?,
        };
        let mut at = Some(member.scope);
        let owner = std::iter::from_fn(|| {
            let here = &self.scopes[at?];
            at = here.parent;
            Some(here)
        });
        let owner = { owner }.find(|here| here.kind == Kind::Type && here.owner.is_some());
        let receiver = match owner.and_then(|here| here.owner.as_deref()) {
            Some(owner) => receiver.and_then(|ty| self.seen_as(ty, owner, 0)),
            None => receiver.cloned(),
        };
        filled(of, receiver.as_ref())
    }

    /// `ty` as the base `owner` that declares a member: a `Repo<Box>` for a
    /// `BoxRepo extends Repo<Box>`.
    fn seen_as(&self, ty: &Ty, owner: &str, depth: usize) -> Option<Ty> {
        if ty.name == owner || ty.name.is_empty() || depth > 8 {
            return Some(ty.clone());
        }
        let facts = self.types.get(&ty.name)?;
        let told = facts
            .holds
            .iter()
            .filter_map(|base| base.clone().filled(ty.arg.as_deref()));
        let plain = facts.bases.iter().map(|base| Ty::plain(base.as_str()));
        told.chain(plain)
            .find_map(|base| self.seen_as(&base, owner, depth + 1))
    }

    fn returned(&self, index: usize, receiver: Option<&Ty>, depth: usize) -> Option<Of> {
        let returns = &self.returns[index];
        let said = self.better(returns.said.as_ref(), returns.ty, returns.scope);
        let of = match (said, returns.ty) {
            (Some(said), _) => Of::ty(said),
            (None, Some(ty)) => Of::ty(self.open_type_of(ty, returns.scope)?),
            (None, None) => self.made(index, depth)?,
        };
        let of = filled(of, receiver)?;
        match (of.start, receiver) {
            (Start::Type(ty), Some(this)) => Some(Of {
                start: Start::Type(ty.of_self(this)),
                ..of
            }),
            (Start::Type(ty), None) if ty.name == SELF => None,
            (start, _) => Some(Of { start, ..of }),
        }
    }

    /// What all `return` statements of a function give.
    fn made(&self, index: usize, depth: usize) -> Option<Of> {
        const MOST: usize = 8;
        let made = &self.returns[index].made;
        if made.len() > MOST || depth > MAX_DEPTH {
            return None;
        }
        if let Some(known) = self.made.borrow().get(&index) {
            return known.clone();
        }
        self.made.borrow_mut().insert(index, None);
        let found = match self.returns[index].called {
            Some(value) => self.result_of_named(value, self.returns[index].scope, depth),
            None => self.made_by(made, depth),
        };
        let found = match self.returns[index].yields {
            true => found.and_then(|of| self.in_list(Some(of), depth)),
            false => found,
        };
        self.made.borrow_mut().insert(index, found.clone());
        found
    }

    fn made_by(&self, made: &[(Node<'t>, usize)], depth: usize) -> Option<Of> {
        let mut found: Option<Of> = None;
        for (value, scope) in made {
            if is_null(value.kind()) || matches!(self.text(*value), "null" | "nil" | "undefined") {
                continue;
            }
            // Functions that call each other end here.
            let of = match self.is_this(*value) || self.is_one_more(*value) {
                true => Of::ty(Ty::plain(SELF)),
                false => self.infer(*value, *scope, depth + 2)?,
            };
            match &found {
                _ if of.named => return None,
                Some(before) if *before != of => return None,
                _ => found = Some(of),
            }
        }
        found
    }

    /// The type that a test tells `node` to be of where it stands.
    fn told_type(&self, node: Node<'t>, scope: usize) -> Option<Ty> {
        if self.told.is_empty() {
            return None;
        }
        let name = self.text(node);
        let at = node.start_byte();
        let all = self.told.get(name)?.iter();
        let here = all.filter(|(told, _)| (told.from..told.to).contains(&at));
        let (told, tested) = here.min_by_key(|(told, _)| told.to - told.from)?;
        // `x` may be that of a function within: `all.map((x) => x.area())`.
        let bound = |scope| self.lookup(name, scope).map(|binding| binding.scope);
        if bound(scope) != bound(*tested) {
            return None;
        }
        let ty = self.type_of(told.ty, *tested)?;
        // `isinstance(x, (Box, Cup))`
        if told.ty.kind() == "tuple" {
            return None;
        }
        if ty.name.starts_with(char::is_uppercase)
            || self.types.contains_key(&ty.name)
            || !matches!(self.lang, Lang::Python | Lang::Js)
        {
            return Some(ty);
        }
        // What `isinstance(x, cls)` tells, is open.
        let is_built_in = matches!(
            &*ty.name,
            "str" | "bytes" | "int" | "float" | "bool" | "dict" | "list" | "tuple" | "set" | "{}"
        );
        is_built_in.then(|| Ty::plain("{}"))
    }

    fn infer(&self, node: Node<'t>, scope: usize, depth: usize) -> Option<Of> {
        if depth > MAX_DEPTH {
            return None;
        }
        if self.is_this(node) || self.is_one_more(node) {
            return self.this_type(scope);
        }
        if self.is_super(node) {
            return self.super_type(scope);
        }
        if let Some(ty) = self.told_type(node, scope) {
            return Some(Of::ty(ty));
        }
        let field = |name: &str| node.child_by_field_name(name);
        let kind = node.kind();
        match kind {
            // `a.b` after `import a.b`
            "attribute" if self.aliases.contains_key(self.text(node)) => Some(Of {
                start: Start::Value(self.text(node).to_string()),
                ..Of::ty(Ty::plain(""))
            }),
            "identifier"
            | "simple_identifier"
            | "variable_name"
            | "constant"
            | "name"
            | "type_identifier"
            | "namespace_identifier" => {
                let name = self.text(node);
                if let Some(binding) = self.lookup(name, scope) {
                    return self.binding_type(binding, depth + 1);
                }
                if self.lang == Lang::Ruby && name.starts_with(char::is_lowercase) {
                    return self.ruby_call(name, scope, depth);
                }
                let is_type = |name: &str| {
                    name.starts_with(char::is_uppercase) || self.types.contains_key(name)
                };
                let real = self.real_name(name);
                Some(match is_type(real) {
                    true => Of {
                        named: true,
                        ..Of::ty(Ty::plain(real))
                    },
                    false => Of {
                        start: Start::Value(name.to_string()),
                        ..Of::ty(Ty::plain(""))
                    },
                })
            }
            // `Shapes::Box.new`
            "scope_resolution" if self.lang == Lang::Ruby => {
                self.infer(field("name")?, scope, depth + 1)
            }
            "instance_variable" | "class_variable" => {
                let owner = self.this_scope(scope)?;
                let name = self.text(node).trim_start_matches('@');
                self.binding_type(self.scopes[owner].names.get(name)?, depth + 1)
            }
            "builtin_function" if self.text(node) == "@This()" => self.this_type(scope),
            // `Box{ .size = 1 }`, `shape.*`, `found orelse return`
            "struct_initializer" => {
                let ty = self.type_of(node.named_child(0)?, scope)?;
                Some(Of::ty(ty))
            }
            // `by lazy { Box() }`
            "property_delegate" => {
                let call = node.named_child(0)?;
                let is_lazy = call.kind() == "call_expression"
                    && call
                        .named_child(0)
                        .is_some_and(|name| self.text(name) == "lazy");
                self.result_of_lambda(lambda_of(call).filter(|_| is_lazy)?, depth)
            }
            // `Box{}.area()`
            "compound_literal_expression" => self.type_of(field("type")?, scope).map(Of::ty),
            // `(x := boxes[0]).area()`
            "named_expression" => self.infer(field("value")?, scope, depth + 1),
            "tuple" | "expression_list" | "tuple_expression" | "record_literal"
                if node.named_child_count() > 1 && self.values_of(node).is_some() =>
            {
                let values = self.values_of(node)?;
                self.of_values(PARTS, &values, scope, depth)
                    .or_else(|| Some(Of::ty(Ty::plain("{}"))))
            }
            // `1 to box`, `1 -> box`
            "infix_expression" if matches!(self.lang, Lang::Kotlin | Lang::Scala) => {
                let parts = named(node);
                let [first, sign, second] = parts.as_slice() else {
                    return None;
                };
                matches!(self.text(*sign), "to" | "->")
                    .then(|| self.of_values(PARTS, &[*first, *second], scope, depth))?
            }
            "tuple_expression" if self.lang == Lang::Swift && node.named_child_count() == 1 => {
                self.infer(node.named_child(0)?, scope, depth + 1)
            }
            // `(o as Box).area()` in Dart
            "type_cast_expression" => {
                let ty = node.named_child(1)?.named_child(0)?;
                self.type_of(ty, scope).map(Of::ty)
            }
            // `(*box).area()` on a smart pointer
            "pointer_expression"
                if self.lang == Lang::Cpp
                    && field("operator").is_some_and(|sign| self.text(sign) == "*") =>
            {
                let of = self.infer(field("argument")?, scope, depth + 1)?;
                match of
                    .known()
                    .filter(|ty| is_pointer(&ty.name))
                    .and_then(Ty::element)
                {
                    Some(held) => Some(Of::ty(held)),
                    None => Some(of),
                }
            }
            "dereference_expression" | "catch_expression" => {
                self.infer(node.named_child(0)?, scope, depth + 1)
            }
            // `One | Two`, `kind & 3`
            "binary_expression" if self.lang == Lang::Go => {
                let operator = self.text(field("operator")?);
                let is_value = !matches!(
                    operator,
                    "==" | "!=" | "<" | "<=" | ">" | ">=" | "&&" | "||"
                );
                let sides = [field("left"), field("right")].into_iter().flatten();
                let mut sides = sides
                    .filter(|_| is_value)
                    .filter_map(|side| self.infer(side, scope, depth + 1));
                sides.find(|of| of.known().is_none_or(|ty| ty.name != "{}"))
            }
            // `(this + coverage).area()` is what `operator+` of either side gives.
            "binary_expression"
                if self.lang == Lang::Cpp
                    && field("operator")
                        .is_some_and(|sign| matches!(self.text(sign), "+" | "-")) =>
            {
                let step = format!("operator{}()", self.text(field("operator")?));
                let sides = [field("right"), field("left")].into_iter().flatten();
                let sides = sides.filter_map(|side| self.infer(side, scope, depth + 1));
                let of = { sides }.find(|of| {
                    of.known()
                        .is_none_or(|ty| is_project_name(&ty.name) || ty.name == "[]")
                })?;
                self.step(of, step, depth)
            }
            "binary_expression" if self.lang == Lang::Zig => {
                let is_else = node
                    .child_by_field_name("operator")
                    .is_some_and(|operator| matches!(self.text(operator), "orelse" | "catch"));
                let first = node.named_child(0).filter(|_| is_else)?;
                self.infer(first, scope, depth + 1)
            }
            // `<-boxes`
            "unary_expression"
                if self.lang == Lang::Go
                    && field("operator").is_some_and(|sign| self.text(sign) == "<-") =>
            {
                let of = self.infer(field("operand")?, scope, depth + 1)?;
                self.step(of, "[]".to_string(), depth)
            }
            "spread_element"
            | "list_splat"
            | "splat_argument"
            | "parenthesized_expression"
            | "non_null_expression"
            | "postfix_expression"
            | "null_assertion_expression"
            | "unary_expression"
            | "pointer_expression"
            | "reference_expression"
            | "directly_assignable_expression"
            | "satisfies_expression"
            | "expression_list"
            | "try_expression"
            | "ref_expression" => self.infer(node.named_child(0)?, scope, depth + 1),
            "await_expression" | "await" => {
                let of = self.infer(node.named_child(0)?, scope, depth + 1)?;
                self.step(of, "await".to_string(), depth)
            }
            "ternary_expression" | "conditional_expression" => {
                let parts = named(node);
                let first = usize::from(self.lang != Lang::Python);
                let (one, other) = (*parts.get(first)?, *parts.last()?);
                if self.is_nothing(other) || self.is_nothing(one) {
                    let one = if self.is_nothing(one) { other } else { one };
                    return self.infer(one, scope, depth + 1);
                }
                let of = self.infer(one, scope, depth + 1)?;
                (self.infer(other, scope, depth + 1)? == of).then_some(of)
            }
            // `found ?? make()`, `found or make()`
            "binary_expression"
            | "binary"
            | "boolean_operator"
            | "elvis_expression"
            | "nil_coalescing_expression"
            | "if_null_expression"
                if self.is_either(node) =>
            {
                let parts = named(node);
                let (one, other) = (*parts.first()?, *parts.last()?);
                let of = self.infer(one, scope, depth + 1)?;
                let other = self.infer(other, scope, depth + 1);
                match (of.known(), other.as_ref().and_then(Of::known)) {
                    (Some(one), Some(other)) if one.name != other.name => None,
                    _ => Some(of),
                }
            }
            "as_expression"
            | "cast_expression"
            | "type_assertion"
            | "type_assertion_expression"
            | "check_expression" => {
                let ty = field("type").or_else(|| named(node).into_iter().find(is_type));
                let ty = ty.or_else(|| {
                    (kind == "as_expression")
                        .then(|| node.named_child(1))
                        .flatten()
                })?;
                self.type_of(ty, scope).map(Of::ty)
            }
            "object_pattern" | "array_pattern" if self.lang == Lang::Js => {
                self.pattern_type(node, scope, depth)
            }
            // The keys of a map are values.
            "object" if self.lang == Lang::Js => self.object_of(node, scope, 0),
            "jsx_attribute" => self.attribute_of(node, scope),
            "literal_value" => {
                let ty = self.literal_type(node, scope, 0);
                ty.filter(|ty| !matches!(&*ty.name, "[]" | "dict"))
                    .map(Of::ty)
            }
            "new_expression"
            | "object_creation_expression"
            | "instance_expression"
            | "const_object_expression"
            | "composite_literal" => {
                let ty = field("constructor")
                    .or_else(|| field("type"))
                    .or_else(|| node.named_child(0))?;
                let mut ty = self.type_of(ty, scope)?;
                if self.lang == Lang::Js && ty.arg.is_none() {
                    // `new Map<string, Box>()`, `new Set(boxes)`
                    let said = field("type_arguments").map(named).unwrap_or_default();
                    let said = if ty.is_map() {
                        said.last()
                    } else {
                        said.first()
                    };
                    let given = || field("arguments")?.named_child(0);
                    ty.arg = match said {
                        Some(said) => self.type_of(*said, scope).map(Box::new),
                        None if ty.name == "Set" => {
                            let of = given().and_then(|list| self.infer(list, scope, depth + 1));
                            of.and_then(|of| of.known()?.arg.clone())
                        }
                        None => None,
                    };
                }
                Some(Of::ty(ty))
            }
            "array"
            | "list"
            | "array_literal"
            | "list_literal"
            | "collection_literal"
            | "array_creation_expression"
            | "implicit_array_creation_expression"
            | "list_comprehension"
            | "generator_expression"
            | "set_comprehension" => {
                if is_comprehension(node) {
                    let inner = *self.inner.get(&node.id())?;
                    let of = self.infer(field("body")?, inner, depth + 1);
                    return self.in_list(of, depth);
                }
                if let [only] = self.elements(node).as_slice() {
                    // `[...boxes]`, `[make()]`
                    let of = self.infer(*only, scope, depth + 1);
                    if let Some(of) = of.filter(|of| of.known().is_none()) {
                        return match only.kind() {
                            "spread_element" | "list_splat" | "splat_argument" => {
                                let of = self.step(of, "[]".to_string(), depth);
                                self.in_list(of, depth)
                            }
                            _ => self.in_list(Some(of), depth),
                        };
                    }
                }
                // `[one(), one()]`
                let all = self.elements(node);
                if let ([first, _, ..], None) = (all.as_slice(), field("type")) {
                    let of = |node: &Node<'t>| self.infer(*node, scope, depth + 1);
                    let first = of(first).filter(|of| of.known().is_none());
                    if first.is_some() && all.len() < 9 && all.iter().all(|node| of(node) == first)
                    {
                        return self.in_list(first, depth);
                    }
                }
                let of = field("type").and_then(|ty| self.type_of(ty, scope));
                let arg = match of {
                    Some(ty) if ty.name == "[]" => ty.arg,
                    Some(ty) => Some(Box::new(ty)),
                    None => self.common_type(self.elements(node), scope, depth),
                };
                // `[1, new Box()]` is most likely taken apart.
                let is_loose = matches!(self.lang, Lang::Js | Lang::Php | Lang::Ruby);
                if is_loose && arg.is_none() && !self.has_names(node) {
                    if let Some(of) = self.of_values(PARTS, &all, scope, depth) {
                        return Some(of);
                    }
                }
                let name = "[]";
                Some(Of::ty(Ty {
                    arg,
                    ..Ty::plain(name)
                }))
            }
            // Dart reads `boxes.map((b) => b.area())` as `((b) => b).area()`.
            "function_expression" if self.lang == Lang::Dart => {
                let around = node.up().filter(|up| up.start_byte() == node.start_byte());
                around.filter(|around| around.kind() == "member_expression")?;
                let names = named(field("parameters")?);
                let body = field("body")?.named_child(0)?;
                let body = self.text(body);
                let place = names.iter().position(|name| self.text(*name) == body)?;
                let (list, _, from) = self.lambda_argument(node, scope, place, names.len())?;
                self.got(list, scope, from, depth + 1)
            }
            // Scala's `boxes.map(_.area())`
            "wildcard" if self.lang == Lang::Scala => {
                let (list, _, from) = self.lambda_argument(node, scope, 0, 1)?;
                self.got(list, scope, from, depth + 1)
            }
            // `{"a": Box()}`
            "dictionary" | "hash" | "dictionary_comprehension"
                if matches!(self.lang, Lang::Python | Lang::Ruby) =>
            {
                let (scope, pairs) = match kind {
                    "dictionary_comprehension" => {
                        (*self.inner.get(&node.id())?, vec![field("body")?])
                    }
                    _ => (scope, named(node)),
                };
                let values = pairs.iter().map(|pair| pair.child_by_field_name("value"));
                let values: Option<Vec<_>> = values.collect();
                let arg = values.and_then(|values| self.common_type(values, scope, depth));
                let name = if arg.is_some() { "[:]" } else { "{}" };
                Some(Of::ty(Ty::with(name, arg)))
            }
            "dictionary"
            | "dictionary_comprehension"
            | "set"
            | "tuple"
            | "hash"
            | "map_literal"
            | "integer"
            | "float"
            | "number"
            | "true"
            | "false"
            | "integer_literal"
            | "number_literal"
            | "regex" => Some(Of::ty(Ty::plain("{}"))),
            "call"
            | "call_expression"
            | "invocation_expression"
            | "method_invocation"
            | "member_call_expression"
            | "nullsafe_member_call_expression"
            | "scoped_call_expression"
            | "function_call_expression" => {
                // Swift's `shapes[0]`
                let suffix = node.named_child(1).filter(|_| self.lang == Lang::Swift);
                if let Some(suffix) = suffix.filter(|part| self.text(*part).starts_with('[')) {
                    let of = self.infer(node.named_child(0)?, scope, depth + 1)?;
                    return match self.text(suffix).contains("..") {
                        true => Some(of),
                        false => self.step(of, "[k]".to_string(), depth),
                    };
                }
                self.infer_call(node, scope, depth)
            }
            // `shapes[0]`
            "subscript"
            | "subscript_expression"
            | "index_expression"
            | "indexing_expression"
            | "element_access_expression"
            | "array_access"
            | "element_reference" => {
                let of = self.infer(node.named_child(0)?, scope, depth + 1)?;
                let index = node.named_child(1);
                let is_part = index.is_some_and(|index| {
                    matches!(index.kind(), "slice" | "range" | "range_expression")
                        || self.lang == Lang::Ruby && node.named_child_count() > 2
                });
                if is_part {
                    return Some(of);
                }
                let index = index.map_or("", |index| self.text(index).trim_matches(['[', ']']));
                // `$pair['box']`
                let key = index.trim_matches('\'');
                let is_key = self.lang == Lang::Php
                    && key.len() + 2 == index.len()
                    && key.chars().all(|c| c.is_alphanumeric() || c == '_');
                let step = match index.parse::<i32>() {
                    Ok(number) => format!("[{number}]"),
                    Err(_) if is_key => format!("[{key}]"),
                    Err(_) => "[k]".to_string(),
                };
                self.step(of, step, depth)
            }
            "slice_expression" => self.infer(field("operand")?, scope, depth + 1),
            _ if kind.contains("string") => Some(Of::ty(Ty::plain("String"))),
            _ => {
                let (receiver, name) = self.access(node)?;
                let of = self.receiver_type(receiver, scope, depth + 1)?;
                self.step(of, self.text(name).to_string(), depth)
            }
        }
    }

    /// What stands in `[Box(), Box()]`.
    fn elements(&self, node: Node<'t>) -> Vec<Node<'t>> {
        let mut items = named(node);
        items.retain(|item| item.kind() != "type_arguments");
        if let [inner] = items.as_slice() {
            if inner.kind() == "initializer_expression" {
                items = named(*inner);
            }
        }
        for item in &mut items {
            // PHP's `'key' => new Box()`, Kotlin's `value_argument`.
            if matches!(
                item.kind(),
                "array_element_initializer" | "value_argument" | "argument" | "list_element"
            ) {
                let last = item.named_child_count().saturating_sub(1);
                *item = item.named_child(last).unwrap_or(*item);
            }
        }
        items
    }

    /// The type that all `values` have, by their first ones.
    fn common_type(&self, values: Vec<Node<'t>>, scope: usize, depth: usize) -> Option<Box<Ty>> {
        const MOST: usize = 16;
        let mut common: Option<Ty> = None;
        for value in values.into_iter().take(MOST) {
            if is_null(value.kind()) {
                continue;
            }
            let mut of = self.infer(value, scope, depth + 1)?;
            if matches!(
                value.kind(),
                "spread_element" | "list_splat" | "splat_argument"
            ) {
                of = Of::ty(of.known()?.element()?);
            }
            // `[Box, Other]` holds the types themselves.
            let ty = of.known().filter(|_| !of.named)?;
            let common = common.get_or_insert_with(|| ty.clone());
            if common.name != ty.name {
                return None;
            }
            if common.parts != ty.parts {
                return None;
            }
            if common.arg != ty.arg {
                common.arg = None;
            }
        }
        common.filter(|ty| ty.name != "{}").map(Box::new)
    }

    /// `listOf(Box())`, `mutableListOf<Box>()`, `List.of(new Box())`.
    fn list_of(
        &self,
        node: Node<'t>,
        name: &str,
        receiver: Receiver<'t>,
        scope: usize,
        depth: usize,
    ) -> Option<Of> {
        let makes = match receiver {
            Receiver::None => match self.lang {
                Lang::Kotlin => matches!(
                    name,
                    "listOf"
                        | "mutableListOf"
                        | "arrayListOf"
                        | "arrayOf"
                        | "setOf"
                        | "mutableSetOf"
                        | "hashSetOf"
                        | "linkedSetOf"
                        | "sequenceOf"
                        | "listOfNotNull"
                ),
                Lang::Scala => matches!(
                    name,
                    "List" | "Seq" | "Vector" | "Set" | "Array" | "IndexedSeq" | "ListBuffer"
                ),
                _ => false,
            },
            Receiver::Value { node, .. } => {
                let on = self.text(node);
                self.lang == Lang::Java
                    && matches!(
                        (on, name),
                        ("List" | "Set" | "Stream", "of") | ("Arrays", "asList")
                    )
                    || self.lang == Lang::Js && (on, name) == ("Array", "of")
            }
            _ => false,
        };
        if !makes || self.types.contains_key(name) {
            return None;
        }
        let written = named(node).into_iter();
        let mut written = written.filter(|child| child.kind() == "type_arguments");
        let written = written.next_back().and_then(|types| types.named_child(0));
        let arg = match written.and_then(|ty| self.type_of(ty, scope)) {
            Some(ty) => Some(Box::new(ty)),
            None => {
                let list = node.child_by_field_name("arguments").or_else(|| {
                    let mut children = named(node).into_iter();
                    children.find(|child| child.kind() == "value_arguments")
                })?;
                self.common_type(self.elements(list), scope, depth)
            }
        };
        let name = "[]";
        Some(Of::ty(Ty {
            arg,
            ..Ty::plain(name)
        }))
    }

    /// `make` is `make()` where no variable has that name.
    fn ruby_call(&self, name: &str, scope: usize, depth: usize) -> Option<Of> {
        if let Some(this) = self.this_type(scope) {
            let methods = this.known().and_then(|ty| self.types.get(&ty.name));
            if methods.is_some_and(|facts| facts.methods.contains(name)) {
                return self.step(this, format!("{name}()"), depth);
            }
        }
        match self.returns_of.get(&(String::new(), name.to_string())) {
            Some(index) => self.returned(*index, None, depth),
            None if self.functions.contains(name) => None,
            None => Some(Of {
                start: Start::Function(name.to_string()),
                path: Vec::new(),
                named: false,
                told: false,
            }),
        }
    }

    fn infer_call(&self, node: Node<'t>, scope: usize, depth: usize) -> Option<Of> {
        // Go's `func() *Box { … }()`
        if self.lang == Lang::Go {
            let mut function = node.child_by_field_name("function")?;
            while function.kind() == "parenthesized_expression" {
                function = function.named_child(0)?;
            }
            if function.kind() == "func_literal" {
                let ty = function.child_by_field_name("result")?;
                let ty = match ty.kind() {
                    "parameter_list" => *result_types(ty).first()?,
                    _ => ty,
                };
                return self.type_of(ty, scope).map(Of::ty);
            }
        }
        let (callee, receiver) = self.callee(node)?;
        // `std::make_unique<Shape>()`, `static_cast<Shape *>(p)`.
        if self.lang == Lang::Cpp {
            let function = node.child_by_field_name("function");
            if let Some(ty) = function.and_then(|function| self.template_call(function, scope)) {
                return Some(ty);
            }
        }
        let name = self.real_name(self.text(callee));
        if let Some(of) = self.made_parts(node, name, scope, depth) {
            return Some(of);
        }
        if let Some(list) = self.list_of(node, name, receiver, scope, depth) {
            return Some(list);
        }
        if let Receiver::None = receiver {
            if self.lang == Lang::Go && name == "append" {
                let list = node.child_by_field_name("arguments")?.named_child(0)?;
                return self.infer(list, scope, depth + 1);
            }
            // `new(Shape)`, `make([]Shape, 3)`
            let is_known = self.functions.contains(name) || self.lookup(name, scope).is_some();
            if self.lang == Lang::Go && matches!(name, "new" | "make") && !is_known {
                let ty = node.child_by_field_name("arguments")?.named_child(0)?;
                return self.type_of(ty, scope).map(Of::ty);
            }
            if let Some(binding) = self.lookup(name, scope) {
                // `make().Area()` with `make func() *Box`
                if let Some(given) = self.given_by(binding) {
                    return Some(Of::ty(given));
                }
                // `make := func() *Box { .. }`
                if let ([(value, inner, From::Value)], Lang::Go) =
                    (binding.values.as_slice(), self.lang)
                {
                    let result = Some(value).filter(|value| value.kind() == "func_literal");
                    let result = result.and_then(|value| value.child_by_field_name("result"));
                    if let Some(ty) = result {
                        let first = Some(ty).filter(|ty| ty.kind() == "parameter_list");
                        let first = first.and_then(|ty| result_types(ty).first().copied());
                        return self.type_of(first.unwrap_or(ty), *inner).map(Of::ty);
                    }
                }
                // `kind()` with `kind: type[Box]`
                if self.lang == Lang::Python {
                    let of = self.binding_type(binding, depth + 1);
                    let ty = of.as_ref().and_then(Of::known);
                    if let Some(ty) = ty.filter(|ty| matches!(&*ty.name, "type" | "Type")) {
                        return ty.element().map(Of::ty);
                    }
                }
                // `boxes(0).area()`
                if self.lang == Lang::Scala {
                    let of = self.binding_type(binding, depth + 1);
                    let of = of.filter(|of| of.known().is_some_and(|ty| ty.arg.is_some()));
                    if let Some(of) = of {
                        return self.step(of, "[k]".to_string(), depth);
                    }
                }
                let [(value, _, From::Value)] = binding.values.as_slice() else {
                    return None;
                };
                let index = self.returns_of.get(&(String::new(), name.to_string()))?;
                let is_it = self.returns[*index].row == value.start_position().row
                    && matches!(
                        value.kind(),
                        "arrow_function" | "function_expression" | "member_expression"
                    );
                return is_it.then(|| self.returned(*index, None, depth))?;
            }
            if let Some(of) = self.taken_by_function(node, name, scope, depth) {
                return Some(of);
            }
            // `for index, box in enumerate(boxes)`, `sorted(boxes)`
            let same = matches!(
                name,
                "enumerate" | "sorted" | "reversed" | "list" | "tuple" | "set" | "iter"
            );
            if self.lang == Lang::Python && same && !self.functions.contains(name) {
                let list = node.child_by_field_name("arguments")?.named_child(0)?;
                let of = self.infer(list, scope, depth + 1)?;
                if of.known().is_some_and(Ty::is_map) {
                    return None;
                }
                let step = if name == "enumerate" { "=#" } else { "=[]" };
                if name != "enumerate" {
                    let of = self.step(of, "[]".to_string(), depth);
                    return self.in_list(of, depth);
                }
                return self.step(of, step.to_string(), depth);
            }
            if self.lang.implicit_this() {
                if let Some(this) = self.this_type(scope) {
                    let owner = &this.known()?.name;
                    if self
                        .types
                        .get(owner)
                        .is_some_and(|f| f.methods.contains(name))
                    {
                        return self.step(this, format!("{name}()"), depth);
                    }
                }
            }
            if let Some(index) = self.returns_of.get(&(String::new(), name.to_string())) {
                return self.returned(*index, None, depth);
            }
            if self.functions.contains(name) {
                return None;
            }
            if self.types.contains_key(name)
                || (self.lang.call_constructs() && name.starts_with(char::is_uppercase))
            {
                let part = |of: Node<'t>, kind| named(of).into_iter().find(|c| c.kind() == kind);
                let said = part(node, "type_arguments")
                    .or_else(|| part(part(node, "call_suffix")?, "type_arguments"));
                let said = said.and_then(|said| self.type_of(said.named_child(0)?, scope));
                return Some(Of::ty(Ty::with(name, said.map(Box::new))));
            }
            let is_name = !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_');
            return is_name.then(|| Of {
                start: Start::Function(name.to_string()),
                path: Vec::new(),
                named: false,
                told: false,
            });
        }
        // `shapes.NewShape()` of an imported module is a function there.
        if let Receiver::Value { node: object, .. } = receiver {
            let dotted =
                object.kind() == "attribute" && self.aliases.contains_key(self.text(object));
            if (dotted || matches!(object.kind(), "identifier" | "namespace_identifier"))
                && self.lookup(self.text(object), scope).is_none()
                && !self.text(object).starts_with(char::is_uppercase)
                && !self.types.contains_key(self.text(object))
            {
                if (self.lang, name) == (Lang::Python, "cast") {
                    return self.taken_by_function(node, name, scope, depth);
                }
                if self.lang.call_constructs() && name.starts_with(char::is_uppercase) {
                    let of = self.module_named(object);
                    return Some(Of::ty(Ty {
                        of,
                        ..Ty::plain(name)
                    }));
                }
                return Some(Of {
                    start: Start::Function(format!("{}.{name}", self.text(object))),
                    path: Vec::new(),
                    named: false,
                    told: false,
                });
            }
        }
        if let Some(of) = self.taken_by_static(node, receiver, name, scope, depth) {
            return of;
        }
        let of = self.receiver_type(receiver, scope, depth + 1)?;
        if self.lang == Lang::Ruby && name == "new" {
            return of.named.then_some(Of { named: false, ..of });
        }
        if let Some(of) = self.given_by_lambda(node, name, &of, depth) {
            return of;
        }
        let told = of.told || self.is_told_a_type(node, scope);
        let of = self.step(of, format!("{name}()"), depth)?;
        Some(Of { told, ..of })
    }

    /// The argument `index` of a call that is no lambda and no keyword.
    fn argument(&self, call: Node<'t>, index: usize) -> Option<Node<'t>> {
        let list = call.child_by_field_name("arguments")?;
        // `any(box.size for box in boxes)`
        if list.kind() == "generator_expression" {
            return (index == 0).then_some(list);
        }
        let mut list = named(list);
        list.retain(|part| part.kind() != "keyword_argument");
        let one = *list.get(index)?;
        let inner = one.named_child(0).filter(|_| one.kind() == "argument");
        Some(inner.unwrap_or(one))
    }

    /// `next(boxes)`, `max(boxes, key=..)`, `array_filter($boxes)`
    fn taken_by_function(
        &self,
        call: Node<'t>,
        name: &str,
        scope: usize,
        depth: usize,
    ) -> Option<Of> {
        if self.functions.contains(name) {
            return None;
        }
        let of = |index| self.infer(self.argument(call, index)?, scope, depth + 1);
        match (self.lang, name) {
            (Lang::Python, "next") => self.step(of(0)?, "[]".to_string(), depth),
            (Lang::Python, "max" | "min") if self.argument(call, 1).is_none() => {
                self.step(of(0)?, "[]".to_string(), depth)
            }
            (Lang::Python, "filter") => of(1),
            (Lang::Python, "cast") => {
                let ty = self.type_of(self.argument(call, 0)?, scope)?;
                Some(Of::ty(ty))
            }
            (Lang::Php, "array_filter" | "array_values" | "array_reverse" | "array_slice") => of(0),
            (Lang::Php, "end" | "reset" | "current" | "array_pop" | "array_shift") => {
                self.step(of(0)?, "[]".to_string(), depth)
            }
            (Lang::Python, "map") | (Lang::Php, "array_map") => {
                let of = self.result_of_lambda(self.argument(call, 0)?, depth);
                self.in_list(of, depth)
            }
            _ => None,
        }
    }

    /// `Object.values(boxes)`, `Array.from(boxes)`, `Promise.all(boxes)`
    fn taken_by_static(
        &self,
        call: Node<'t>,
        receiver: Receiver<'t>,
        name: &str,
        scope: usize,
        depth: usize,
    ) -> Option<Option<Of>> {
        let Receiver::Value { node: on, .. } = receiver else {
            return None;
        };
        if self.lang != Lang::Js || on.kind() != "identifier" {
            return None;
        }
        let of = || self.infer(self.argument(call, 0)?, scope, depth + 1);
        let steps: &[&str] = match (self.text(on), name) {
            ("Object", "values" | "entries") => {
                return Some(of().and_then(|of| self.step(of, format!("{name}()"), depth)));
            }
            ("Object", "freeze" | "seal") | ("Promise", "resolve") => &[],
            ("Array", "from") => match self.argument(call, 1) {
                Some(lambda) => {
                    let of = self.result_of_lambda(lambda, depth);
                    return Some(self.in_list(of, depth));
                }
                None => &["[]", "=[]"],
            },
            ("Promise", "all") => &["[]", "await", "=[]"],
            ("Promise", "race" | "any") => &["[]", "await"],
            _ => return None,
        };
        let mut steps = steps.iter();
        Some(
            of().and_then(|of| {
                steps.try_fold(of, |of, step| self.step(of, step.to_string(), depth))
            }),
        )
    }

    /// `boxes.map(box => box.copy())`: what the function gives. `None` where
    /// that says nothing about the call.
    fn given_by_lambda(
        &self,
        call: Node<'t>,
        name: &str,
        on: &Of,
        depth: usize,
    ) -> Option<Option<Of>> {
        let is_one = on
            .known()
            .is_some_and(|ty| matches!(&*ty.name, "Optional" | "Option"));
        let kind = match name {
            "map" | "mapNotNull" | "compactMap" | "mapToObj" | "Select" | "ConvertAll"
            | "collect" | "filter_map" => 'l',
            "flatMap" | "SelectMany" | "flat_map" | "expand" => 'f',
            "then" | "thenApply" | "thenCompose" => 'o',
            "let" | "run" if self.lang == Lang::Kotlin => 'o',
            _ => return None,
        };
        let on_type = on.known().map(|ty| ty.name.as_str());
        if on_type.is_some_and(|name| self.types.contains_key(name)) {
            return None;
        }
        // Another file may say that this is no list, but a type with a `map`.
        if kind != 'o' && on.known().is_none() {
            return None;
        }
        let lambda = lambda_of(call)?;
        let of = match lambda.kind() {
            // `map(Box::copy)`
            "method_reference" => {
                let (step, _) = self.callee(lambda)?;
                let of = self.taken(on.clone(), From::Element, depth);
                of.and_then(|of| self.step(of, format!("{}()", self.text(step)), depth))
            }
            // `collect(Collectors.toList())`
            _ if !is_lambda(lambda) => {
                let text = self.text(lambda);
                let is_list = [
                    "toList()",
                    "toSet()",
                    "toUnmodifiableList()",
                    "toUnmodifiableSet()",
                ];
                let is_list = is_list.iter().any(|end| text.ends_with(end));
                return (name == "collect" && is_list).then(|| Some(on.clone()));
            }
            _ => self.result_of_lambda(lambda, depth),
        };
        let of = of.filter(|of| !of.named);
        Some(match kind {
            'l' if is_one => {
                let ty = of.and_then(|of| of.known().cloned());
                Some(Of::ty(Ty::with("Optional", ty.map(Box::new))))
            }
            'l' => self.in_list(of, depth),
            _ => of,
        })
    }

    fn result_of_lambda(&self, lambda: Node<'t>, depth: usize) -> Option<Of> {
        let inner = *self.inner.get(&lambda.id())?;
        let mut body = lambda
            .child_by_field_name("body")
            .or_else(|| named(lambda).pop())?;
        for _ in 0..4 {
            let parts = named(body);
            let is_block = matches!(
                body.kind(),
                "statement_block"
                    | "block"
                    | "statements"
                    | "body_statement"
                    | "function_body"
                    | "return_statement"
                    | "block_body"
                    | "expression_statement"
                    | "control_transfer_statement"
                    | "jump_expression"
            );
            if !is_block {
                break;
            }
            // Of several statements one before the last may return as well.
            let [only] = parts.as_slice() else {
                return None;
            };
            body = *only;
        }
        self.infer(body, inner, depth + 1)
    }

    fn is_nothing(&self, node: Node<'t>) -> bool {
        is_null(node.kind()) || matches!(self.text(node), "null" | "nil" | "undefined" | "None")
    }

    /// `a ?? b`, `a || b`, `a or b`, `a ?: b`
    fn is_either(&self, node: Node<'t>) -> bool {
        let mut cursor = node.walk();
        let mut signs = node.children(&mut cursor).filter(|child| !child.is_named());
        signs.any(|sign| matches!(sign.kind(), "??" | "||" | "or" | "?:"))
            || matches!(
                node.kind(),
                "elvis_expression" | "nil_coalescing_expression"
            )
    }

    /// `get(Box)`, `getBean(Box.class)`
    fn is_told_a_type(&self, call: Node<'t>, scope: usize) -> bool {
        let list = call.child_by_field_name("arguments").map(named);
        list.unwrap_or_default().into_iter().any(|argument| {
            let name = match argument.kind() {
                "class_literal" => argument.named_child(0).unwrap_or(argument),
                _ => argument,
            };
            let text = self.text(name);
            name.named_child_count() == 0
                && text.starts_with(char::is_uppercase)
                && text.contains(char::is_lowercase)
                && self.lookup(text, scope).is_none()
        })
    }

    /// `shapes` or `lib.shapes`, if it can be a module of another file.
    fn module_named(&self, node: Node<'t>) -> Option<String> {
        let text = self.text(node);
        let is_low = |part: &str| {
            part.starts_with(|first: char| first.is_lowercase() || first == '_')
                && part.chars().all(|c| c.is_alphanumeric() || c == '_')
        };
        let first = text.split('.').next().unwrap_or(text);
        let is_module = matches!(self.lang, Lang::Python | Lang::Js)
            && text.split('.').all(is_low)
            && !matches!(first, "self" | "cls" | "this")
            && !self
                .scopes
                .iter()
                .skip(1)
                .any(|scope| scope.names.contains_key(first));
        is_module.then(|| text.to_string())
    }

    fn real_name<'n>(&'n self, name: &'n str) -> &'n str {
        self.aliases.get(name).map_or(name, String::as_str)
    }

    fn template_call(&self, function: Node<'t>, scope: usize) -> Option<Of> {
        let mut function = function;
        while function.kind() == "qualified_identifier" {
            function = function.child_by_field_name("name")?;
        }
        if function.kind() != "template_function" {
            return None;
        }
        let arg = self.type_of(
            function.child_by_field_name("arguments")?.named_child(0)?,
            scope,
        )?;
        match self.text(function.child_by_field_name("name")?) {
            "make_unique" | "make_shared" => Some(Of::ty(Ty {
                arg: Some(Box::new(arg)),
                ..Ty::plain("unique_ptr")
            })),
            "static_cast" | "dynamic_cast" | "reinterpret_cast" | "const_cast" => Some(Of::ty(arg)),
            _ => None,
        }
    }

    fn receiver_type(&self, receiver: Receiver<'t>, scope: usize, depth: usize) -> Option<Of> {
        match receiver {
            Receiver::None => None,
            Receiver::This => self.this_type(scope),
            Receiver::Super => self.super_type(scope),
            Receiver::Each(block) => {
                let (list, _, from) = self.listed_argument(block, scope, 0, 1)?;
                self.got(list, scope, from, depth + 1)
            }
            Receiver::Value { node, arrow } => {
                let of = self.infer(node, scope, depth)?;
                match of.known() {
                    // `kind.make()` with `kind: type[Box]`
                    Some(Ty {
                        name,
                        arg: Some(arg),
                        ..
                    }) if self.lang == Lang::Python && matches!(&**name, "type" | "Type") => {
                        Some(Of {
                            named: true,
                            ..Of::ty(Ty::clone(arg))
                        })
                    }
                    // `p->area()` on a smart pointer is a call on what it holds.
                    Some(Ty {
                        name,
                        arg: Some(arg),
                        ..
                    }) if arrow && is_pointer(name) => Some(Of::ty(Ty::clone(arg))),
                    _ => Some(of),
                }
            }
        }
    }

    // ---- types ----------------------------------------------------------

    fn type_of(&self, node: Node<'t>, scope: usize) -> Option<Ty> {
        let mut ty = self.written_type(node, 0)?;
        for _ in 0..4 {
            let is_cpp = self.lang == Lang::Cpp;
            let (same, inner) = match self.same.get(&ty.name).map(Vec::as_slice) {
                Some([(_, same, inner)]) => (same, inner),
                // Each class has an `item_t` of its own.
                Some(_) if is_cpp && !self.types.contains_key(&ty.name) => return None,
                _ => break,
            };
            match self.written_type(*same, 0) {
                // `typedef typename Shapes::first Shape;`
                None if is_cpp => return None,
                // `type Shape = { side: number }` has members of its own.
                Some(same) if same.name != ty.name && same.name != "{}" => {
                    let same = self.of_parameters(same, *inner, true)?;
                    ty = same.filled(ty.arg.as_deref())?;
                }
                _ => break,
            }
        }
        self.of_parameters(ty, scope, false)
    }

    /// As [`Self::type_of`], for those who know what the type around holds.
    fn open_type_of(&self, node: Node<'t>, scope: usize) -> Option<Ty> {
        let open = self.of_parameters(self.written_type(node, 0)?, scope, true);
        match open {
            Some(open) if open.is_partly() => Some(open),
            _ => self.type_of(node, scope),
        }
    }

    /// A type parameter is whatever the caller says, but at least its bound.
    fn of_parameters(&self, mut ty: Ty, scope: usize, is_open: bool) -> Option<Ty> {
        let mut at = Some(scope);
        while let Some(index) = at {
            let here = &self.scopes[index];
            if let Some((place, bound)) = here.generics.get(&ty.name) {
                let bound = bound.and_then(|bound| self.written_type(bound, 0));
                let bound = bound.filter(|bound| bound.name != ty.name);
                let is_type = here.kind == Kind::Type || self.lang == Lang::Go;
                let is_first = *place == 0 && is_type && here.owner.is_some();
                return match (is_open, is_first) {
                    (true, true) => Some(Ty::with(OPEN, bound.map(Box::new))),
                    (true, false) => bound.map(Ty::into_bound),
                    (false, _) => bound,
                };
            }
            at = here.parent;
        }
        let held = ty.arg.take();
        ty.arg = held
            .and_then(|held| self.of_parameters(*held, scope, is_open))
            .map(Box::new);
        for part in &mut ty.parts {
            let held = part.ty.take();
            part.ty = held.and_then(|held| self.of_parameters(held, scope, is_open));
        }
        Some(ty)
    }

    fn written_type(&self, node: Node<'t>, depth: usize) -> Option<Ty> {
        if depth > 6 {
            return None;
        }
        if let Some(ty) = self.written_parts(node, depth) {
            return Some(ty);
        }
        let field = |name: &str| node.child_by_field_name(name);
        if self.lang == Lang::Zig {
            match node.kind() {
                "builtin_function" if self.text(node) == "@This()" => {
                    return Some(Ty::plain(SELF));
                }
                // `shapes.Box`, `List(u8)`
                "field_expression" => return self.written_type(field("member")?, depth + 1),
                "call_expression" => {
                    let mut ty = self.written_type(field("function")?, depth + 1)?;
                    ty.arg = node
                        .named_child(1)
                        .and_then(|arg| self.written_type(arg, depth + 1))
                        .map(Box::new);
                    return Some(ty);
                }
                "error_union_type" => return self.written_type(field("ok")?, depth + 1),
                "anonymous_struct_initializer" | "struct_declaration" => return None,
                _ => {}
            }
        }
        // `{ [name: string]: Box }`
        if node.kind() == "object_type" {
            if let [only] = named(node).as_slice() {
                if only.kind() == "index_signature" {
                    let value = only.child_by_field_name("type")?;
                    let value = self.written_type(value, depth + 1);
                    return Some(Ty::with("Record", value.map(Box::new)));
                }
            }
        }
        // `typename T::item_t` is told by who uses it, but is most likely the
        // `item_t` of the project, if that has one.
        if node.kind() == "dependent_type" {
            let mut last = node.named_child(0)?;
            while last.kind() == "qualified_identifier" {
                last = last.child_by_field_name("name")?;
            }
            let last = match last.kind() {
                "dependent_name" => last.named_child(0)?,
                _ => last,
            };
            return self.written_type(last, depth + 1).map(Ty::into_bound);
        }
        if node.kind() == "channel_type" {
            let value = field("value").or_else(|| named(node).pop());
            let value = value.and_then(|value| self.written_type(value, depth + 1));
            return Some(Ty::with("chan", value.map(Box::new)));
        }
        match node.kind() {
            "type_identifier"
            | "identifier"
            | "simple_identifier"
            | "name"
            | "constant"
            | "namespace_identifier"
            | "field_identifier"
            | "property_identifier"
            | "package_identifier" => self.type_name(self.text(node)),
            // `same(): this`
            "this_type" => Some(Ty::plain(SELF)),
            "predefined_type"
            | "primitive_type"
            | "integral_type"
            | "floating_point_type"
            | "boolean_type"
            | "void_type" => self.type_name(self.text(node)),
            "user_type" => {
                let name = named(node).into_iter().rfind(|child| {
                    matches!(
                        child.kind(),
                        "identifier" | "simple_identifier" | "type_identifier"
                    )
                })?;
                let mut ty = self.type_name(self.text(name))?;
                ty.arg = self.first_argument(node, depth);
                let before = named(node)
                    .into_iter()
                    .rfind(|child| child.end_byte() <= name.start_byte())
                    .map(|outer| self.text(outer).rsplit('.').next().unwrap_or(""));
                if let Some(outer) = before
                    .filter(|outer| outer.starts_with(char::is_uppercase) && !self.is_one(&ty.name))
                {
                    ty.name = format!("{outer}.{}", ty.name);
                }
                Some(ty)
            }
            "generic_type" | "generic_name" | "template_type" | "subscript"
            | "parameterized_type" => {
                let base = field("name")
                    .or_else(|| field("type"))
                    .or_else(|| field("value"))
                    .or_else(|| node.named_child(0))?;
                let mut ty = self.written_type(base, depth + 1)?;
                // `Union[Box, None]`
                if self.lang == Lang::Python && ty.name == "Union" {
                    return self.told_in_text(self.text(node), depth);
                }
                ty.arg = self.first_argument(node, depth);
                let transparent = match self.lang {
                    Lang::Python => matches!(
                        ty.name.as_str(),
                        "Optional" | "Annotated" | "Final" | "ClassVar"
                    ),
                    Lang::Js => matches!(
                        ty.name.as_str(),
                        "Readonly" | "Partial" | "Required" | "NonNullable" | "Pick" | "Omit"
                    ),
                    _ => false,
                };
                if transparent {
                    return ty.element();
                }
                Some(ty)
            }
            "union_type" | "binary_operator" | "nullable_type" | "optional_type" => {
                let mut members = named(node)
                    .into_iter()
                    .filter(|child| !is_null(child.kind()) && !self.is_null_type(*child));
                let first = members.next()?;
                // `Shape?` parses with the `?` as no child at all.
                match members.next() {
                    None => self.written_type(first, depth + 1),
                    Some(_) => None,
                }
            }
            "qualified_type"
            | "qualified_name"
            | "scoped_type_identifier"
            | "nested_type_identifier"
            | "stable_type_identifier"
            | "qualified_identifier"
            | "attribute"
            | "member_expression"
            | "scope_resolution"
            | "nested_identifier" => {
                let last = field("name")
                    .or_else(|| field("attribute"))
                    // `new shapes.Box()`
                    .or_else(|| field("property"))
                    .or_else(|| named(node).pop())?;
                let mut ty = self.written_type(last, depth + 1)?;
                if self.lang == Lang::Go {
                    // `shop.Cart`, which another package may have, too.
                    ty.name = format!("{}.{}", self.text(field("package")?), ty.name);
                    return Some(ty);
                }
                let before = named(node).into_iter().find(|part| part.id() != last.id());
                ty.of = before.and_then(|before| self.module_named(before));
                // `Request.Builder` of another file, which has more than one.
                let outer = named(node)
                    .into_iter()
                    .find(|child| child.id() != last.id());
                let outer = outer.map(|outer| {
                    let outer = self.text(outer).trim_end_matches(['.', ':', '?', '!']);
                    outer.rsplit(['.', ':']).next().unwrap_or(outer)
                });
                if let Some(outer) = outer.filter(|outer| {
                    outer.starts_with(char::is_uppercase)
                        && outer.chars().all(|c| c.is_alphanumeric() || c == '_')
                        && ty.name.starts_with(char::is_uppercase)
                        && !(ty.arg.is_some() && (ty.is_awaited() || ty.is_map()))
                        && !self.is_one(&ty.name)
                }) {
                    ty.name = format!("{}.{}", self.real_name(outer), ty.name);
                }
                Some(ty)
            }
            "array_type" | "slice_type" | "implicit_length_array_type" => {
                let element = field("element")
                    .or_else(|| field("type"))
                    .or_else(|| field("name"))
                    .or_else(|| named(node).pop());
                Some(Ty {
                    arg: element
                        .and_then(|element| self.written_type(element, depth + 1))
                        .map(Box::new),
                    ..Ty::plain("[]")
                })
            }
            "map_type" | "dictionary_type" if matches!(self.lang, Lang::Go | Lang::Swift) => {
                Some(Ty {
                    arg: field("value")
                        .or_else(|| named(node).pop())
                        .and_then(|value| self.written_type(value, depth + 1))
                        .map(Box::new),
                    ..Ty::plain("[:]")
                })
            }
            // `{ box: Box }` has members, see `enter`.
            "object_type" | "struct_type" if self.types.contains_key(&unnamed(node)) => {
                Some(Ty::plain(unnamed(node)))
            }
            "map_type" | "dictionary_type" | "tuple_type" | "function_type" | "channel_type"
            | "object_type" => Some(Ty::plain("{}")),
            // A forward reference: `def copy(self) -> "Shape"`.
            "string" if self.lang == Lang::Python => {
                let text = self.text(node).trim_matches(|c| c == '"' || c == '\'');
                self.told_in_text(text, 0)
            }
            "implicit_type"
            | "placeholder_type_specifier"
            | "auto"
            | "function_value_parameters"
            | "type_arguments" => None,
            _ => {
                let mut ty = named(node)
                    .into_iter()
                    .take(3)
                    .find_map(|child| self.written_type(child, depth + 1))?;
                ty.arg = ty.arg.or_else(|| self.first_argument(node, depth));
                Some(ty)
            }
        }
    }

    fn is_null_type(&self, node: Node<'_>) -> bool {
        matches!(self.text(node), "null" | "undefined" | "None" | "nil")
    }

    /// The first type argument, or the last one of a map.
    fn first_argument(&self, node: Node<'t>, depth: usize) -> Option<Box<Ty>> {
        let name = Ty::plain(self.text(node).split(['<', '[']).next()?.trim());
        let is_map = name.is_map() || name.is_entry();
        let argument = named(node)
            .into_iter()
            .find(|child| {
                matches!(
                    child.kind(),
                    "type_arguments"
                        | "type_argument_list"
                        | "template_argument_list"
                        | "type_parameter"
                )
            })
            .and_then(|arguments| {
                let last = arguments.named_child_count().saturating_sub(1);
                // `tuple[Box, int]` is no list of boxes.
                let is_tuple = matches!(self.text(node).split('[').next(), Some("tuple" | "Tuple"));
                if is_tuple && last > 0 && !self.text(arguments).ends_with("...]") {
                    return None;
                }
                arguments.named_child(if is_map { last } else { 0 })
            })
            .or_else(|| node.child_by_field_name("subscript"))?;
        self.written_type(argument, depth + 1).map(Box::new)
    }

    /// Whether this file has one type `name`, so that `Outer.name` adds nothing.
    fn is_one(&self, name: &str) -> bool {
        let facts = self.types.get(name);
        facts.is_some_and(|facts| facts.scopes.len() < 2)
    }

    fn type_name(&self, name: &str) -> Option<Ty> {
        match name {
            // `typename Choose<Box>::type`
            "type" | "value_type" if self.lang == Lang::Cpp => None,
            "" | "var" | "auto" | "val" | "any" | "Any" | "AnyObject" | "unknown" | "object"
            | "Object" | "dynamic" | "mixed" | "never" | "interface" => None,
            "string" | "str" => Some(Ty::plain("String")),
            "self" | "static" | "this" | "Self" => Some(Ty::plain(SELF)),
            // `const Box = require("./shapes")`: how the class is called there,
            // the file does not say.
            _ if self.required.contains(name) => Some(Ty::plain(name)),
            _ => Some(Ty::plain(self.real_name(name))),
        }
    }

    // ---- results --------------------------------------------------------

    /// What to write to the edge of a call; `None` leaves it alone.
    fn verdict(&self, call: &Call<'t>) -> Option<Json> {
        let mut implicit = false;
        let of = match call.receiver {
            Receiver::None => {
                if !self.lang.implicit_this() || self.lookup(&call.name, call.scope).is_some() {
                    return None;
                }
                // The nearest type around the call that has such a method, else
                // the nearest one, which may inherit it.
                if self.lang.call_constructs() && call.name.starts_with(char::is_uppercase) {
                    return None;
                }
                let mut at = Some(call.scope);
                let mut nearest = None;
                let mut declares = false;
                while let Some(scope) = at {
                    let here = &self.scopes[scope];
                    if let Some((owner, facts)) = here
                        .owner
                        .as_ref()
                        .and_then(|owner| Some((owner, self.types.get(owner)?)))
                    {
                        if facts.methods.contains(&call.name) {
                            nearest = Some(owner);
                            declares = true;
                            break;
                        }
                        nearest = nearest.or(Some(owner));
                    }
                    at = here.parent;
                }
                if !declares && (self.lang == Lang::Zig || self.functions.contains(&call.name)) {
                    return None;
                }
                implicit = true;
                Of::ty(Ty::plain(nearest?.clone()))
            }
            Receiver::Value { node, .. } => {
                // `z.ZodCatch.create()`: a class of an imported module.
                let class = self.access(node).filter(|(object, name)| {
                    self.text(*name).starts_with(char::is_uppercase)
                        && matches!(object, Receiver::Value { node, .. }
                            if plain_name(*node).id() == node.id()
                                && node.named_child_count() == 0
                                && self.lookup(self.text(*node), call.scope).is_none())
                });
                let class = class.filter(|_| self.lang != Lang::Go);
                // `reg.run()` may be a function of the module `reg` as well.
                let is_global = |of: &Of| matches!(of.start, Start::Value(_));
                match self.receiver_type(call.receiver, call.scope, 0) {
                    Some(of) if !is_global(&of) || (class.is_none() && !of.path.is_empty()) => of,
                    _ => {
                        let module = matches!(
                            node.kind(),
                            "identifier"
                                | "simple_identifier"
                                | "constant"
                                | "namespace_identifier"
                        ) && self.lookup(self.text(node), call.scope).is_none();
                        if let Some((object, name)) = class {
                            let of = match object {
                                Receiver::Value { node, .. } => self.module_named(node),
                                _ => None,
                            };
                            let ty = Ty {
                                of,
                                ..Ty::plain(self.text(name))
                            };
                            return Some(json!({ "of": ty.full(), "static": true }));
                        }
                        let name = self.text(node);
                        let dotted = node.kind() == "attribute" && self.aliases.contains_key(name);
                        return Some(if module || dotted {
                            let real = self.real_name(name);
                            let mut member = json!({ "module": real });
                            if real != name {
                                member["as"] = json!(name);
                            }
                            // Or a field that another file declares.
                            let this = self
                                .lang
                                .implicit_this()
                                .then(|| self.this_type(call.scope));
                            if let Some(this) = this.flatten().as_ref().and_then(Of::known) {
                                member["in"] = json!(this.name);
                            }
                            member
                        } else if self.is_object_named(node, call.scope) {
                            json!({ "object": name })
                        } else {
                            json!({})
                        });
                    }
                }
            }
            Receiver::Each(_) => match self.receiver_type(call.receiver, call.scope, 0) {
                Some(of) => of,
                None => return Some(json!({})),
            },
            Receiver::Super => {
                let this = self.this_type(call.scope)?;
                return Some(json!({ "of": this.known()?.name, "super": true }));
            }
            Receiver::This => match self.this_type(call.scope) {
                Some(of) => of,
                None => return Some(json!({ "this": true })),
            },
        };
        // Within the type itself nobody says what `T` is.
        let of = match of.start {
            Start::Type(ty) => match ty.bounded() {
                Some(ty) => Of {
                    start: Start::Type(ty),
                    ..of
                },
                None => return Some(json!({})),
            },
            start => Of { start, ..of },
        };
        let mut member = serde_json::Map::new();
        // What a method of a `Stream<Box>` gives may be a `Box`.
        let holds = matches!(&of.start, Start::Type(ty) if ty.holds());
        if !of.path.is_empty() && (holds || of.told) {
            member.insert("holds".into(), json!(true));
        }
        match of.start {
            Start::Type(ty) => {
                let held = ty.written().filter(|_| !of.path.is_empty());
                member.insert("of".into(), json!(held.unwrap_or_else(|| ty.full())))
            }
            Start::Function(name) => member.insert("fn".into(), json!(name)),
            Start::Fixture(name) => member.insert("fixture".into(), json!(name)),
            Start::Value(name) => member.insert("value".into(), json!(name)),
        };
        if !of.path.is_empty() {
            member.insert("path".into(), json!(of.path));
        }
        if of.named {
            member.insert("static".into(), json!(true));
        }
        if implicit {
            member.insert("implicit".into(), json!(true));
        }
        Some(Json::Object(member))
    }

    fn write_calls(&self, result: &mut ExtractionResult) {
        let mut verdicts: HashMap<(usize, &str), Json> = HashMap::new();
        let mut lines = HashMap::new();
        let mut starts = HashMap::new();
        for call in &self.calls {
            lines.extend(call.at.map(|at| ((at, call.name.as_str()), call.line)));
            starts.extend(call.at.map(|at| ((at, call.name.as_str()), call.at[0])));
            if let Some(verdict) = self.verdict(call) {
                for at in call.at {
                    verdicts.insert((at, call.name.as_str()), verdict.clone());
                }
            }
        }
        for edge in &mut result.edges {
            let Some(at) = edge
                .properties
                .as_object_mut()
                .and_then(|properties| properties.remove("at"))
                .and_then(|at| at.as_u64())
            else {
                continue;
            };
            let Some(name) = edge.properties.get("callee_name").and_then(Json::as_str) else {
                continue;
            };
            let key = (at as usize, name);
            if let Some(line) = lines.get(&key) {
                edge.line = *line;
            }
            let start = starts.get(&key).copied();
            let start =
                start.filter(|start| crate::reads::is_one_of_several(self.source, *start, name));
            if let Some(member) = verdicts.get(&key) {
                edge.properties["member"] = member.clone();
            }
            // Which of `a.size() + b.size()` it is.
            if let Some(start) = start {
                edge.properties[crate::reads::PLACES] = json!([[edge.line, start]]);
            }
        }
    }

    /// Reads of members whose owner the file tells. What it does not tell stays
    /// with the passes that go by names.
    fn write_reads(&self, result: &mut ExtractionResult) {
        for read in &self.reads {
            // `this.size` of a class that has no method `size` and gets none.
            let only_field = match (read.receiver, self.this_type(read.scope)) {
                (Receiver::This, Some(this)) => {
                    let facts = this.known().and_then(|ty| self.types.get(&ty.name));
                    facts.is_some_and(|facts| {
                        facts.bases.is_empty() && !facts.methods.contains(&read.name)
                    })
                }
                _ => false,
            };
            let member = self.verdict(read).unwrap_or_default();
            let text = |key: &str| member.get(key).and_then(Json::as_str);
            let has_path = member.get("path").is_some();
            let is_told = match text("of") {
                // `String.Empty` is not of the project, which is worth to know
                // where a name alone counts as a member.
                Some(owner) => {
                    let is_static = member.get("static").is_some();
                    has_path
                        || is_project_name(owner)
                        || is_static && self.lang.implicit_this()
                        || owner == "{}" && self.is_of_unnamed(read)
                }
                None => ["fn", "fixture", "value"]
                    .iter()
                    .any(|key| text(key).is_some()),
            };
            // Of a class that takes its own fields for granted, `other.size` is
            // no `size`.
            if is_told || self.lang.implicit_this() {
                result.reads.push(crate::reads::Read {
                    line: read.line,
                    start: read.at[0],
                    name: read.name.clone(),
                    member: is_told.then_some(member),
                    only_field,
                });
            }
        }
    }

    /// `test.size` with `tests := []struct{ size int }{ .. }`, which is no
    /// `size` of the project.
    fn is_of_unnamed(&self, read: &Call<'t>) -> bool {
        let of = self.receiver_type(read.receiver, read.scope, 0);
        let ty = of.as_ref().and_then(Of::known);
        ty.is_some_and(|ty| self.member(&ty.name, &read.name).is_some())
    }

    fn write_definitions(&self, result: &mut ExtractionResult) {
        let mut returns: HashMap<&str, Vec<(usize, String)>> = HashMap::new();
        for (index, found) in self.returns.iter().enumerate() {
            let of = match (
                self.better(found.said.as_ref(), found.ty, found.scope),
                found.ty,
            ) {
                (Some(said), _) => Some(Of::ty(said)),
                (None, Some(ty)) => self.open_type_of(ty, found.scope).map(Of::ty),
                (None, None) => self.made(index, 0),
            };
            let mut result = of.and_then(written).unwrap_or_default();
            // `Box|error`
            for ty in found.several.iter().skip(1) {
                let ty = self.type_of(*ty, found.scope).map(Of::ty);
                result.push('|');
                result.push_str(&ty.and_then(written).unwrap_or_default());
            }
            // `Box|Opts` for `run(o: Opts): Box`
            for ty in &found.takes {
                let ty = ty.and_then(|ty| self.type_of(ty, found.scope)).map(Of::ty);
                result.push('|');
                result.push_str(&ty.and_then(written).unwrap_or_default());
            }
            if result.trim_matches('|').is_empty() {
                continue;
            }
            if found.owner.as_deref() != Some("") {
                let lines = returns.entry(found.name.as_str()).or_default();
                lines.push((found.row + 1, result));
            }
        }
        for (name, value) in &self.scopes[0].names {
            let of = self.binding_type(value, 0).filter(|of| !of.named);
            if let Some(ty) = of.and_then(written) {
                result.globals.insert(name.clone(), format!("={ty}"));
            }
        }
        // `type Rows = Box[]`
        for (name, all) in &self.same {
            for (row, ty, scope) in all {
                let ty = self.open_type_of(*ty, *scope).filter(Ty::holds);
                if let Some(ty) = ty.and_then(|ty| ty.written()) {
                    result.held.push((name.clone(), *row as u32 + 1, ty));
                }
            }
        }
        let mut extends: HashMap<&str, Vec<(usize, String)>> = HashMap::new();
        for (name, row, ty) in &self.extensions {
            if let Some(ty) = self.type_of(*ty, 0) {
                extends.entry(name).or_default().push((row + 1, ty.name));
            }
        }
        let mut places: HashMap<String, Vec<(u32, u32)>> = HashMap::new();
        for node in &result.nodes {
            if self.types.contains_key(&node.name) && is_type_label(&node.label) {
                let places = places.entry(node.name.clone()).or_default();
                places.push((node.start_line, node.end_line));
            }
        }
        for node in &mut result.nodes {
            match node.label.as_str() {
                "Function" | "Method" | "Variable" => {
                    for (facts, property) in [(&returns, "returns"), (&extends, "extends")] {
                        let found = facts.get(node.name.as_str()).and_then(|found| {
                            found.iter().find(|(line, _)| {
                                (node.start_line as usize..=node.end_line as usize).contains(line)
                            })
                        });
                        if let (Some((_, ty)), true) = (found, node.properties.is_object()) {
                            node.properties[property] = json!(ty);
                        }
                    }
                }
                label if is_type_label(label) => {
                    let Some(facts) = self.types.get(&node.name) else {
                        continue;
                    };
                    if !node.properties.is_object() {
                        continue;
                    }
                    let (scopes, bases) = facts.of(node, &places[&node.name]);
                    let mut bases = bases;
                    bases.extend(facts.holds.iter().filter_map(Ty::written));
                    if !bases.is_empty() {
                        node.properties["bases"] = json!(bases);
                    }
                    let mut members = serde_json::Map::new();
                    for scope in scopes {
                        for (name, binding) in &self.scopes[scope].names {
                            let this = Ty::with("", Some(Box::new(Ty::plain(OPEN))));
                            let of = self.member_binding(binding, Some(&this), 0);
                            let of = of.filter(|of| !of.named);
                            if let Some(ty) = of.and_then(written) {
                                members.insert(name.clone(), json!(ty));
                            }
                            let given = self.given_by(binding);
                            if let Some(ty) = given.and_then(|ty| ty.written()) {
                                members.insert(format!("{name}()"), json!(ty));
                            }
                        }
                    }
                    if !members.is_empty() {
                        // Sorted, so that the same source gives the same node.
                        let mut sorted: Vec<_> = members.into_iter().collect();
                        sorted.sort_by(|a, b| a.0.cmp(&b.0));
                        node.properties["members"] = Json::Object(sorted.into_iter().collect());
                    }
                }
                _ => {}
            }
        }
    }
}

/// Whether `Box buffer (size);` in the body of a function makes a `Box`, which
/// the grammar takes for the declaration of a function.
fn is_object(declarator: Node<'_>) -> bool {
    let body = declarator.up().and_then(|declaration| declaration.up());
    let given = declarator.child_by_field_name("parameters").map(named);
    let given = given.filter(|given| !given.is_empty()).unwrap_or_default();
    let is_name = |given: &Node<'_>| {
        let ty = given.child_by_field_name("type");
        given.named_child_count() == 1 && ty.is_some_and(|ty| ty.kind() == "type_identifier")
    };
    body.is_some_and(|body| body.kind() == "compound_statement")
        && !given.is_empty()
        && given.iter().all(is_name)
}

/// `Box` for `make: (size: number) => Box` in TypeScript.
fn declared_result(declarator: Node<'_>) -> Option<Node<'_>> {
    let ty = declarator.child_by_field_name("type")?;
    let function = named(ty)
        .into_iter()
        .find(|ty| ty.kind() == "function_type")?;
    function.child_by_field_name("return_type")
}

/// The types in `(a, b Box, err error)`, one for each result.
fn result_types(list: Node<'_>) -> Vec<Node<'_>> {
    let mut found = Vec::new();
    for part in named(list) {
        if let Some(ty) = part.child_by_field_name("type") {
            let names = part
                .children_by_field_name("name", &mut part.walk())
                .count();
            found.extend(std::iter::repeat_n(ty, names.max(1)));
        }
    }
    found
}

/// A result as a definition says it: `Box`, or for one that another file knows
/// the way to it: `App>client()`, `make()>first`, `@app>client()`.
fn written(of: Of) -> Option<String> {
    let start = match of.start {
        Start::Type(ty) => ty.written()?,
        Start::Function(name) => format!("{name}()"),
        Start::Fixture(name) => format!("@{name}"),
        Start::Value(name) => format!("*{name}"),
    };
    let mut result = start;
    for step in of.path {
        result.push('>');
        result.push_str(&step);
    }
    Some(result)
}

fn is_type_label(label: &str) -> bool {
    matches!(
        label,
        "Class" | "Interface" | "Struct" | "Trait" | "Enum" | "Type"
    )
}

/// The value whose members the `..size` at `section` and those before it name.
fn before_cascade(section: Node<'_>) -> Option<Node<'_>> {
    let mut before = section.prev_named_sibling()?;
    while before.kind() == "cascade_section" {
        before = before.prev_named_sibling()?;
    }
    Some(before)
}

/// Types of C++ that give what they hold by `->` and `*`.
fn is_pointer(name: &str) -> bool {
    name.ends_with("_ptr") || name == "optional"
}

/// The value of `const Box = struct { … }`.
fn is_zig_type(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "struct_declaration"
            | "enum_declaration"
            | "union_declaration"
            | "opaque_declaration"
            | "error_set_declaration"
    )
}

/// A function without a name.
fn is_lambda(node: Node<'_>) -> bool {
    match node.kind() {
        "arrow_function"
        | "lambda"
        | "lambda_expression"
        | "lambda_literal"
        | "anonymous_function"
        | "anonymous_function_creation_expression"
        | "anonymous_method_expression"
        | "function_expression"
        | "func_literal"
        | "do_block" => true,
        // Ruby's `{ |box| .. }`
        "block" => node.up().is_some_and(|up| up.kind() == "call"),
        _ => false,
    }
}

fn is_comprehension(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression"
    )
}

/// The function that `call` is given last.
fn lambda_of(call: Node<'_>) -> Option<Node<'_>> {
    let mut at = call
        .child_by_field_name("block")
        .or_else(|| named(call).pop())?;
    for _ in 0..6 {
        let is_list = matches!(
            at.kind(),
            "arguments"
                | "argument_list"
                | "argument"
                | "value_arguments"
                | "value_argument"
                | "call_suffix"
                | "annotated_lambda"
        );
        if !is_list {
            break;
        }
        at = named(at).pop()?;
    }
    Some(at)
}

/// `of` with what the type `receiver` holds for its type parameter.
fn filled(of: Of, receiver: Option<&Ty>) -> Option<Of> {
    match of.start {
        Start::Type(ty) if ty.is_open() => {
            let held = receiver.and_then(|receiver| receiver.arg.as_deref());
            let start = Start::Type(ty.filled(held)?);
            Some(Of { start, ..of })
        }
        _ => Some(of),
    }
}

/// The `struct` of `type Box struct { .. }`.
fn is_of_type_spec(ty: Node<'_>) -> bool {
    ty.up().is_some_and(|around| around.kind() == "type_spec")
}

/// What `{ box: Box }` is called, which has no name in the source.
fn unnamed(ty: Node<'_>) -> String {
    format!("{{}}{}", ty.start_byte())
}

/// Whether a member that TypeScript declares is one of an interface or of
/// `type Boxes = { box: Box }`.
fn is_of_named_type(member: Node<'_>) -> bool {
    let around = member.up().and_then(|body| body.up());
    around.is_some_and(|around| {
        matches!(
            around.kind(),
            "interface_declaration" | "type_alias_declaration"
        )
    })
}

fn is_inferred(ty: &str) -> bool {
    ty.contains("auto") || matches!(ty, "var" | "val")
}

fn is_null(kind: &str) -> bool {
    matches!(
        kind,
        "null" | "none" | "nil" | "null_literal" | "nil_literal" | "undefined" | "nullptr"
    )
}

fn is_type(node: &Node<'_>) -> bool {
    matches!(
        node.kind(),
        "user_type"
            | "nullable_type"
            | "optional_type"
            | "type_annotation"
            | "type_identifier"
            | "generic_type"
            | "array_type"
            | "function_type"
            | "union_type"
            | "predefined_type"
            | "not_nullable_type"
            | "type"
    )
}

/// The identifier of a generic name: `parse` of `parse<int>`.
fn plain_name(node: Node<'_>) -> Node<'_> {
    match node.kind() {
        "generic_name" | "template_method" | "template_function" => node
            .child_by_field_name("name")
            .or_else(|| node.named_child(0))
            .unwrap_or(node),
        _ => node,
    }
}

pub(crate) fn named(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|child| !child.is_extra())
        .collect()
}
