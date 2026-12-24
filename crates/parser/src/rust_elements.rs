//! What a Rust list, map or `Option` holds, where the source says it: the `b`
//! of `for b in &boxes`, `boxes.iter().map(|b| …)` and `if let Some(b) = …`,
//! and `boxes[0]`. The types are those that parameters, fields, `let` and the
//! functions of the file are declared with.

use std::collections::HashMap;

use serde_json::Value as Json;
use tree_sitter::Node;

use crate::extract::{enclosing_impl_type, rust_holds_another, rust_receiver_type_owner};
use crate::up::{by_name, Up};

const MAX_DEPTH: usize = 12;
/// Of a way, which may lead through a whole function.
const MAX_WAY_DEPTH: usize = 48;

#[derive(Clone)]
enum Ty<'t> {
    One(Node<'t>),
    /// A type that a literal names.
    Named(String),
    /// `Vec<T>`, `[T]`, an iterator, and the `Option<T>` that these give: the
    /// steps between them (`first`, `next`, `iter`) keep the `T`.
    Many(Box<Ty<'t>>),
    /// What is declared as `Option<T>` or `Result<T, _>`. `extract` decides
    /// about a `Some(…)` of it, with a look at what else `Some` may be here.
    Option(Box<Ty<'t>>),
    /// A map or its entries, or what `enumerate` gives, with no type for the key.
    Pairs(Option<Node<'t>>, Box<Ty<'t>>),
    /// The way to a value, for [`chain`].
    Way(Vec<String>),
}

/// The type of `value` as the owner of its methods.
pub(crate) fn owner(source: &[u8], value: Node<'_>) -> Option<String> {
    let pass = Pass {
        source,
        ways: false,
    };
    match pass.value(value, 0)? {
        Ty::One(ty) => rust_receiver_type_owner(source, ty, value).filter(|name| {
            // `x.as_ref()` of `x: &dyn AsRef<Box>` is a `Box`.
            value.kind() != "call_expression" || !matches!(&**name, "AsRef" | "AsMut" | "Borrow")
        }),
        Ty::Named(name) => Some(name),
        Ty::Many(_) | Ty::Option(_) | Ty::Pairs(..) | Ty::Way(_) => None,
    }
}

/// The path to [`owner`], where the type is written with one.
pub(crate) fn owner_path(source: &[u8], value: Node<'_>) -> Option<String> {
    let pass = Pass {
        source,
        ways: false,
    };
    match pass.value(value, 0)? {
        Ty::One(ty) => crate::extract::rust_receiver_type_path(source, ty),
        _ => None,
    }
}

/// The way to `value`, for the index, which knows the types of all files: a
/// type as it is written, or `path()` for what a function gives, and then one
/// step after the other:
///
/// - `name` a field, or a place in a tuple; `name()` a method, `name(|)` one
///   that is given a closure
/// - `*` an element of a list, a map or an `Option`; `[]` what an index gives
/// - `?` what `?`, `Some(…)` and `Ok(…)` take out, `!` what `Err(…)` does
/// - `+Vec` a list of it, and so on
/// - `run(#1|0)` what the first parameter of the function gets that the method
///   `run` takes as its second argument, `self` being the first; `*map(#1|0)`
///   likewise, or an element of a list, `takes 0 run` the type of the function
///   that the function `run` takes first and `run(#1)` that of a method, `|0` what the first parameter of a
///   function gets, `()` what it gives
/// - `const NAME` what another file declares, `variant Kind::One` the values in
///   a variant, and after U+001F the ways to the
///   parts of a tuple, or to the other side of `zip()`, as JSON
pub(crate) fn chain(source: &[u8], value: Node<'_>) -> Option<Vec<String>> {
    way(Pass { source, ways: true }.value(value, 0)?)
}

/// [`chain`] of the receiver that ends before `end` in the tokens of a macro.
pub(crate) fn chain_of_tokens(
    source: &[u8],
    tokens: &[Node<'_>],
    end: usize,
) -> Option<Vec<String>> {
    way_of_tokens(source, tokens, end, 0)
}

fn way_of_tokens(
    source: &[u8],
    tokens: &[Node<'_>],
    end: usize,
    depth: usize,
) -> Option<Vec<String>> {
    if depth > MAX_WAY_DEPTH {
        return None;
    }
    let pass = Pass { source, ways: true };
    let mut steps = Vec::new();
    let mut at = end;
    loop {
        at = at.checked_sub(1)?;
        let token = tokens[at];
        let text = pass.text(token);
        let before = at.checked_sub(1).map_or("", |at| pass.text(tokens[at]));
        let is_call = token.kind() == "token_tree" && text.starts_with('(');
        match token.kind() {
            _ if text == "?" => steps.push("?".to_string()),
            "token_tree" if text.starts_with('[') => steps.push("[]".to_string()),
            "token_tree" if is_call => {
                at = at.checked_sub(1)?;
                let name = pass.text(tokens[at]);
                if tokens[at].kind() != "identifier" {
                    return None;
                }
                let before = at.checked_sub(1).map_or("", |at| pass.text(tokens[at]));
                if before != "." {
                    let mut path = name.to_string();
                    while at >= 2 && pass.text(tokens[at - 1]) == "::" {
                        at -= 2;
                        path = format!("{}::{path}", pass.text(tokens[at]));
                    }
                    let is_path = path
                        .chars()
                        .all(|c| c.is_alphanumeric() || "_:".contains(c));
                    if !is_path
                        || at
                            .checked_sub(1)
                            .is_some_and(|at| pass.text(tokens[at]) == ">")
                    {
                        return None;
                    }
                    steps.push(format!("{}()", pass.with_self(token, &path)));
                    break;
                }
                let closure = text[1..].trim_start().starts_with(['|', 'm']);
                steps.push(format!("{name}{}", if closure { "(|)" } else { "()" }));
                at -= 1;
            }
            "identifier" | "self" | "integer_literal" if before == "." => {
                steps.push(text.to_string());
                at -= 1;
            }
            // `Dot { hue: 1 }.paint()`
            "token_tree" if text.starts_with('{') && is_type_name(before) => {
                steps.push(pass.with_self(token, before));
                break;
            }
            "identifier" if before != "::" && is_type_name(text) => {
                steps.push(pass.with_self(token, text));
                break;
            }
            "identifier" | "self" if before != "::" => {
                let start = match pass.closure_in_tokens(token, text, depth) {
                    Some(start) => start?,
                    None => way(pass.value(token, depth + 1)?)?,
                };
                steps.extend(start.into_iter().rev());
                break;
            }
            _ => return None,
        }
    }
    steps.reverse();
    way(Ty::Way(steps))
}

/// `Can`, and no `CAN` or `can`.
pub(crate) fn is_type_name(name: &str) -> bool {
    name.starts_with(char::is_uppercase) && name.contains(char::is_lowercase)
}

fn around<'t>(node: Node<'t>) -> Vec<Node<'t>> {
    (0..node.child_count())
        .filter_map(|at| node.child(at))
        .collect()
}

/// Nobody writes more steps than that, and the index follows them all.
const MAX_STEPS: usize = 16;

fn way(ty: Ty<'_>) -> Option<Vec<String>> {
    match ty {
        Ty::Way(steps) if steps.len() <= MAX_STEPS && steps[0] != "_" => Some(steps),
        _ => None,
    }
}

struct Pass<'s> {
    source: &'s [u8],
    /// Write down ways instead of looking types up in this file.
    ways: bool,
}

/// Whether the closure that `method` is given gets the elements one by one.
fn asks_elements(method: &str) -> bool {
    matches!(
        method,
        "map"
            | "for_each"
            | "try_for_each"
            | "filter"
            | "filter_map"
            | "flat_map"
            | "find"
            | "find_map"
            | "any"
            | "all"
            | "position"
            | "rposition"
            | "partition"
            | "inspect"
            | "skip_while"
            | "take_while"
            | "map_while"
            | "max_by_key"
            | "min_by_key"
            | "sort_by_key"
            | "sort_by_cached_key"
            | "sort_unstable_by_key"
            | "max_by"
            | "min_by"
            | "sort_by"
            | "sort_unstable_by"
            | "dedup_by_key"
            | "dedup_by"
            | "retain"
            | "retain_mut"
            | "and_then"
            | "is_some_and"
            | "is_none_or"
            | "is_ok_and"
            | "map_or"
            | "map_or_else"
            | "and_modify"
    )
}

/// A tuple by the ways to its parts.
fn tuple<'t>(parts: Vec<Option<Vec<String>>>) -> Option<Ty<'t>> {
    let is_known = parts.iter().any(Option::is_some);
    let parts = serde_json::to_string(&parts).ok().filter(|_| is_known)?;
    Some(Ty::Way(vec![format!("\u{1f}{parts}")]))
}

impl<'t> Ty<'t> {
    fn then(self, step: impl Into<String>) -> Self {
        match self {
            Ty::Way(mut steps) => {
                steps.push(step.into());
                Ty::Way(steps)
            }
            ty => ty,
        }
    }
}

fn named<'t>(node: Node<'t>) -> Vec<Node<'t>> {
    let mut cursor = node.walk();
    let children = node.named_children(&mut cursor);
    children.filter(|child| !child.is_extra()).collect()
}

fn field<'t>(node: Node<'t>, name: &str) -> Option<Node<'t>> {
    node.child_by_field_name(name)
}

impl Pass<'_> {
    fn text(&self, node: Node<'_>) -> &str {
        std::str::from_utf8(&self.source[node.byte_range()]).unwrap_or("")
    }

    /// The way to a value that a macro is given as `tokens`.
    fn way_of_part(&self, tokens: &[Node<'_>], depth: usize) -> Option<Vec<String>> {
        let mut tokens = tokens;
        while let [first, rest @ ..] = tokens {
            if !matches!(self.text(*first), "&" | "mut" | "*") {
                break;
            }
            tokens = rest;
        }
        match tokens {
            // `Shape { … }`
            [name, body] if self.text(*body).starts_with('{') => {
                let name = self.text(*name);
                let is_type = name.starts_with(char::is_uppercase);
                is_type.then(|| vec![self.with_self(*body, name)])
            }
            [all] if all.kind() == "token_tree" && self.text(*all).starts_with('(') => {
                let mut inside = around(*all);
                inside.pop();
                let inside: Vec<_> = inside.into_iter().skip(1).collect();
                let parts = inside.split(|token| self.text(*token) == ",");
                let parts = parts.filter(|part| !part.is_empty());
                let parts = parts.map(|part| self.way_of_part(part, depth + 1));
                way(tuple(parts.collect())?)
            }
            _ => way_of_tokens(self.source, tokens, tokens.len(), depth + 1),
        }
    }

    /// The `h` in `assert!(hits.iter().all(|h| h.id > 0))`, if a closure in the
    /// macro binds the name.
    fn closure_in_tokens(
        &self,
        name: Node<'_>,
        wanted: &str,
        depth: usize,
    ) -> Option<Option<Vec<String>>> {
        let mut tree = name.up()?;
        while tree.kind() == "token_tree" {
            let inside = around(tree);
            let bars = |token: &&Node<'_>| self.text(**token) == "|";
            let starts = inside.iter().take(3).position(|token| bars(&token));
            let ends = starts.and_then(|start| {
                let after = inside
                    .iter()
                    .skip(start + 1)
                    .position(|token| bars(&token))?;
                Some((start + 1, start + 1 + after))
            });
            let up = tree.up()?;
            if let Some((from, to)) = ends {
                let given = &inside[from..to];
                let binds = |token: &Node<'_>| {
                    let words = self.text(*token);
                    let mut words = words.split(|c: char| !c.is_alphanumeric() && c != '_');
                    words.any(|word| word == wanted)
                };
                if given.iter().any(binds) {
                    let tokens = around(up);
                    let at = tokens.iter().position(|token| *token == tree)?;
                    return Some(self.given_to_closure(&tokens, at, given, wanted, depth));
                }
            }
            tree = up;
        }
        None
    }

    fn given_to_closure(
        &self,
        tokens: &[Node<'_>],
        at: usize,
        given: &[Node<'_>],
        wanted: &str,
        depth: usize,
    ) -> Option<Vec<String>> {
        let method = self.text(*tokens.get(at.checked_sub(1)?)?);
        let end = at.checked_sub(2)?;
        if self.text(tokens[end]) != "." || !asks_elements(method) {
            return None;
        }
        let mut way = way_of_tokens(self.source, tokens, end, depth + 1)?;
        way.push("*".to_string());
        let given: Vec<_> = given
            .iter()
            .filter(|token| !matches!(self.text(**token), "&" | "mut" | "ref"))
            .collect();
        let [one] = given.as_slice() else {
            // Both that `sort_by` compares.
            let alike = given.iter().any(|token| self.text(**token) == wanted);
            return (alike && method.contains("_by") && given.len() == 3).then_some(way);
        };
        if self.text(**one) != wanted {
            let inside = around(**one);
            let place = inside
                .iter()
                .position(|token| self.text(*token) == wanted)?;
            let commas = inside[..place].iter();
            let commas = commas.filter(|token| self.text(**token) == ",");
            way.push(commas.count().to_string());
        }
        Some(way)
    }

    /// `Self` by its name.
    fn with_self(&self, at: Node<'_>, text: &str) -> String {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let is_part = |c: char| c.is_alphanumeric() || c == '_';
        if !text.split(|c| !is_part(c)).any(|word| word == "Self") {
            return text;
        }
        match enclosing_impl_type(self.source, at) {
            Some(own) => text.replace("Self", own),
            None => text,
        }
    }

    fn of_type<'t>(&self, at: Node<'_>, text: &str) -> Ty<'t> {
        Ty::Way(vec![self.with_self(at, text)])
    }

    fn written<'t>(&self, ty: Node<'t>) -> Option<Ty<'t>> {
        if self.ways {
            return Some(self.of_type(ty, self.text(ty)));
        }
        match ty.kind() {
            "reference_type" => self.written(field(ty, "type")?),
            "array_type" => {
                let element = self.written(field(ty, "element")?)?;
                Some(Ty::Many(Box::new(element)))
            }
            "generic_type" => {
                let name = self.text(field(ty, "type")?);
                let mut arguments = named(field(ty, "type_arguments")?);
                arguments.retain(|argument| argument.kind() != "lifetime");
                let first = *arguments.first()?;
                if self.is_struct(ty, name) {
                    return Some(Ty::One(ty));
                }
                match name.rsplit("::").next()? {
                    "Box" | "Arc" | "Rc" | "Pin" | "Cow" => self.written(first),
                    "Vec" | "VecDeque" | "HashSet" | "BTreeSet" | "BinaryHeap" | "IndexSet"
                    | "LinkedList" | "SmallVec" => Some(Ty::Many(Box::new(self.written(first)?))),
                    "Option" | "Result" => Some(Ty::Option(Box::new(self.written(first)?))),
                    "HashMap" | "BTreeMap" | "IndexMap" | "FxHashMap" | "AHashMap" => {
                        let value = self.written(*arguments.get(1)?)?;
                        Some(Ty::Pairs(Some(first), Box::new(value)))
                    }
                    _ => Some(Ty::One(ty)),
                }
            }
            "type_identifier" | "scoped_type_identifier" | "tuple_type" | "dynamic_type" => {
                Some(Ty::One(ty))
            }
            _ => None,
        }
    }

    /// What a loop over it or `?` gives.
    fn element<'t>(&self, ty: Ty<'t>) -> Option<Ty<'t>> {
        match ty {
            Ty::Many(element) | Ty::Option(element) => Some(*element),
            pairs @ Ty::Pairs(..) => Some(pairs),
            way @ Ty::Way(_) => Some(way.then("*")),
            _ => None,
        }
    }

    /// What the last line of a block, one side of an `if` or an arm of a
    /// `match` gives.
    fn result<'t>(&self, node: Node<'t>, depth: usize) -> Option<Ty<'t>> {
        if depth > MAX_WAY_DEPTH {
            return None;
        }
        match node.kind() {
            "block" | "unsafe_block" | "else_clause" => {
                let last = named(node).pop()?;
                match last.kind() {
                    "expression_statement" if self.text(last).ends_with(';') => None,
                    "expression_statement" => self.result(last.named_child(0)?, depth + 1),
                    _ => self.result(last, depth + 1),
                }
            }
            "if_expression" => {
                let sides = ["consequence", "alternative"];
                let mut sides = sides.into_iter().filter_map(|side| field(node, side));
                sides.find_map(|side| self.result(side, depth + 1))
            }
            "match_expression" => {
                let arms = named(field(node, "body")?);
                let mut values = arms.into_iter().filter_map(|arm| field(arm, "value"));
                values.find_map(|value| self.result(value, depth + 1))
            }
            _ => self.value(node, depth + 1),
        }
    }

    /// [`Self::value`] of what only a way can say something about.
    fn way_of<'t>(&self, node: Node<'t>, depth: usize) -> Option<Ty<'t>> {
        let deeper = |node: Node<'t>| self.value(node, depth + 1);
        let foreign = |name: &str| Some(Ty::Way(vec![name.to_string()]));
        match node.kind() {
            "self" => Some(Ty::Way(vec![
                enclosing_impl_type(self.source, node)?.to_string()
            ])),
            // The place in a macro where `self` stands.
            "identifier" if self.text(node) == "self" => {
                Some(Ty::Way(vec![
                    enclosing_impl_type(self.source, node)?.to_string()
                ]))
            }
            "identifier" => match self.binding(node, depth + 1) {
                Some(ty) => Some(ty),
                None => {
                    let name = self.text(node);
                    let is_constant = name.starts_with(char::is_uppercase);
                    let key = format!("const {name}");
                    let found = match is_constant {
                        true => by_name(node, &key, |root| items(self.source, root)),
                        false => Vec::new(),
                    };
                    if let [constant] = &*found {
                        return self.written(field(*constant, "type")?);
                    }
                    // `thread_local!` is not parsed.
                    let access = node.up().and_then(|access| field(access, "field"));
                    let is_local =
                        is_constant && access.is_some_and(|field| self.text(field) == "with");
                    let name = self.text(node);
                    match () {
                        _ if is_local => foreign("std::LocalKey"),
                        _ if is_constant && !name.contains(char::is_lowercase) => {
                            Some(Ty::Way(vec![format!("const {name}")]))
                        }
                        _ => None,
                    }
                }
            },
            "try_expression" => Some(deeper(node.named_child(0)?)?.then("?")),
            "index_expression" => Some(deeper(node.named_child(0)?)?.then(
                match node.named_child(1)?.kind() {
                    "range_expression" => "[..]",
                    _ => "[]",
                },
            )),
            "field_expression" => {
                let object = deeper(field(node, "value")?)?;
                let name = self.text(field(node, "field")?);
                // `struct Kid(Child)`, whose `0` is no definition of its own.
                if let (Ok(at), Ty::Way(steps)) = (name.parse::<usize>(), &object) {
                    let ty = steps[0].trim_start_matches('&').trim_start_matches("mut ");
                    let key = format!("struct {}", ty.trim_end_matches("()"));
                    let found = by_name(node, &key, |root| items(self.source, root));
                    if let ([item], 1) = (&*found, steps.len()) {
                        let parts = named(field(*item, "body")?).into_iter();
                        let mut types = parts.filter(|part| {
                            !matches!(part.kind(), "visibility_modifier" | "attribute_item")
                        });
                        return self.written(types.nth(at)?);
                    }
                }
                Some(object.then(name))
            }
            "array_expression" => {
                let first = named(node).into_iter().next()?;
                Some(deeper(first)?.then("+Vec"))
            }
            "tuple_expression" => {
                let parts = named(node).into_iter().map(|part| way(deeper(part)?));
                tuple(parts.collect())
            }
            "scoped_identifier" => {
                let path = self.text(node);
                let name = path.rsplit("::").next().unwrap_or(path);
                let is_constant = name.len() > 1 && !name.contains(char::is_lowercase);
                is_constant.then(|| Ty::Way(vec![format!("const {path}")]))
            }
            "struct_expression" => {
                let name = field(node, "name")?;
                Some(self.of_type(node, self.text(name)))
            }
            "type_cast_expression" => self.written(field(node, "type")?),
            "string_literal" | "raw_string_literal" => foreign("str"),
            "integer_literal" => foreign("u64"),
            "float_literal" => foreign("f64"),
            "boolean_literal" | "binary_expression" => foreign("bool"),
            "char_literal" => foreign("char"),
            "macro_invocation" => match self.text(field(node, "macro")?) {
                "format" | "concat" | "env" | "stringify" => foreign("String"),
                "vec" => {
                    let mut inside = around(named(node).pop()?);
                    inside.pop();
                    let first: Vec<_> = inside.into_iter().skip(1).collect();
                    let first = first.split(|token| matches!(self.text(*token), "," | ";"));
                    let first = self.way_of_part(first.into_iter().next()?, depth)?;
                    Some(Ty::Way(first).then("+Vec"))
                }
                _ => None,
            },
            "block" | "unsafe_block" | "if_expression" | "match_expression" => {
                self.result(node, depth + 1)
            }
            "call_expression" => self.way_of_call(node, depth),
            "closure_expression" => {
                let ty = field(node, "return_type").map(|ty| self.written(ty));
                let gives = ty.unwrap_or_else(|| self.result(field(node, "body")?, depth + 1));
                Some(gives?.then("+Fn"))
            }
            _ => None,
        }
    }

    fn way_of_call<'t>(&self, node: Node<'t>, depth: usize) -> Option<Ty<'t>> {
        let mut function = field(node, "function")?;
        let arguments = field(node, "arguments").map(named).unwrap_or_default();
        let told = match function.kind() {
            "generic_function" => {
                let told = field(function, "type_arguments")?;
                function = field(function, "function")?;
                named(told).into_iter().next()
            }
            _ => None,
        };
        if function.kind() == "field_expression" {
            let method = self.text(field(function, "field")?);
            // `text.parse::<Shape>()`
            if let (Some(told), true) = (told, method != "collect") {
                return Some(self.written(told)?.then("+Result"));
            }
            let object = || self.value(field(function, "value")?, depth + 1);
            if let ("zip", [other]) = (method, &*arguments) {
                let other = way(self.value(*other, depth + 1)?)?;
                let other = serde_json::to_string(&other).ok()?;
                return Some(object()?.then(format!("zip()\u{1f}{other}")));
            }
            let closure = arguments
                .iter()
                .find(|one| one.kind() == "closure_expression");
            let Some(closure) = closure else {
                return Some(object()?.then(format!("{method}()")));
            };
            // `boxes.iter().map(|b| b.lid())` holds what `b.lid()` gives.
            let gives = || {
                let ty = field(*closure, "return_type").map(|ty| self.written(ty));
                ty.unwrap_or_else(|| self.result(field(*closure, "body")?, depth + 1))
            };
            return Some(match method {
                // Of an `Option` or a list, which the next step tells.
                "map" => gives()?.then("+Iter"),
                "query_map" => gives()?.then("+Iter").then("+Result"),
                "query_row" => match gives() {
                    Some(given) => given.then("+Result"),
                    None => Ty::Way(vec!["std::Result".to_string()]),
                },
                "and_then" | "then" | "flat_map" | "filter_map" | "find_map" | "map_or"
                | "map_or_else" => match (gives()?, method) {
                    (given, "then") => given.then("+Option"),
                    (given, "flat_map" | "filter_map") => given.then("*").then("+Iter"),
                    (given, _) => given,
                },
                _ => object()?.then(format!("{method}(|)")),
            });
        }
        // `(self.make)(1)`, or `make(1)` where it is a variable.
        let variable = match function.kind() {
            "parenthesized_expression" | "call_expression" => {
                Some(self.value(function, depth + 1)?)
            }
            "identifier" if !is_type_name(self.text(function)) => self.binding(function, depth + 1),
            _ => None,
        };
        if let Some(variable) = variable {
            return Some(variable.then("()"));
        }
        let first = || self.value(*arguments.first()?, depth + 1);
        let path = self.text(function);
        let (owner, name) = path.rsplit_once("::").unwrap_or(("", path));
        let owner = owner.split("::<").next().unwrap_or(owner);
        match (owner.rsplit("::").next().unwrap_or(owner), name) {
            ("", "Some") => return Some(first()?.then("+Option")),
            ("", "Ok") => return Some(first()?.then("+Result")),
            ("Arc" | "Rc" | "Box", "new" | "clone" | "from" | "pin")
            | ("mem", "take" | "replace")
            | ("cmp", "max" | "min") => return first(),
            ("Mutex" | "RwLock" | "RefCell" | "Cell" | "OnceLock" | "Cow", "new" | "from") => {
                let owner = owner.rsplit("::").next().unwrap_or(owner);
                return Some(first()?.then(format!("+{owner}")));
            }
            _ => {}
        }
        // `<Shape as Area>::new()`
        if path.contains('<') && !path.contains("::<") {
            return None;
        }
        let plain = match owner.is_empty() {
            true => name.to_string(),
            false => format!("{owner}::{name}"),
        };
        Some(Ty::Way(vec![format!("{}()", self.with_self(node, &plain))]))
    }

    fn value<'t>(&self, node: Node<'t>, depth: usize) -> Option<Ty<'t>> {
        if depth > if self.ways { MAX_WAY_DEPTH } else { MAX_DEPTH } {
            return None;
        }
        let deeper = |node: Node<'t>| self.value(node, depth + 1);
        match node.kind() {
            "reference_expression"
            | "parenthesized_expression"
            | "unary_expression"
            | "await_expression"
                if self.ways =>
            {
                deeper(field(node, "value").or_else(|| node.named_child(0))?)
            }
            _ if self.ways => self.way_of(node, depth),
            "identifier" => self.binding(node, depth + 1),
            "reference_expression" => deeper(field(node, "value")?),
            "parenthesized_expression" | "unary_expression" | "await_expression" => {
                deeper(node.named_child(0)?)
            }
            "try_expression" => self.element(deeper(node.named_child(0)?)?),
            "index_expression" => {
                let list = deeper(node.named_child(0)?)?;
                match (list, node.named_child(1)?.kind()) {
                    (list, "range_expression") => Some(list),
                    (Ty::Many(element), _) => Some(*element),
                    (Ty::Pairs(Some(_), value), _) => Some(*value),
                    _ => None,
                }
            }
            "field_expression" => {
                let name = self.text(field(node, "field")?);
                let object = field(node, "value")?;
                let owner = match object.kind() {
                    "self" => enclosing_impl_type(self.source, node)?.to_string(),
                    _ => match deeper(object)? {
                        Ty::One(ty) if ty.kind() == "tuple_type" => {
                            let at: usize = name.parse().ok()?;
                            return self.written(*named(ty).get(at)?);
                        }
                        Ty::One(ty) => rust_receiver_type_owner(self.source, ty, node)?,
                        Ty::Named(name) => name,
                        _ => return None,
                    },
                };
                self.field_type(node, &owner, name)
            }
            "array_expression" => {
                let first = named(node).into_iter().next()?;
                let made = self.made(first).or_else(|| deeper(first))?;
                Some(Ty::Many(Box::new(made)))
            }
            // `vec![Shape::new(1), …]`; its content is not parsed.
            "macro_invocation" if self.text(field(node, "macro")?) == "vec" => {
                let content = named(node).pop()?;
                let text = self.text(content).get(1..)?.trim_start();
                let end = text.find(|c: char| !c.is_alphanumeric() && c != '_')?;
                let (name, rest) = text.split_at(end);
                let is_made = rest.starts_with("::new(")
                    || rest.starts_with('(')
                    || rest.trim_start().starts_with('{');
                let is_made = is_made && name.starts_with(char::is_uppercase);
                // `vec![Unit, Unit]`
                let is_made = is_made || self.is_struct(node, name);
                is_made.then(|| Ty::Many(Box::new(Ty::Named(name.to_string()))))
            }
            "call_expression" => self.call(node, depth),
            _ => None,
        }
    }

    /// `Shape { … }`, `Shape::new(…)`
    fn made<'t>(&self, node: Node<'t>) -> Option<Ty<'t>> {
        let name = match node.kind() {
            "struct_expression" => self.text(field(node, "name")?),
            "call_expression" => self.text(field(node, "function")?).strip_suffix("::new")?,
            _ => return None,
        };
        let is_name = name.starts_with(char::is_uppercase) && !name.contains([':', '<']);
        is_name.then(|| Ty::Named(name.to_string()))
    }

    fn call<'t>(&self, node: Node<'t>, depth: usize) -> Option<Ty<'t>> {
        let function = field(node, "function")?;
        if function.kind() != "field_expression" {
            let text = self.text(function);
            let (owner, name) = match text.rsplit_once("::") {
                Some(("Self", name)) => {
                    let owner = enclosing_impl_type(self.source, node)?;
                    (Some(owner.to_string()), name)
                }
                Some((owner, name)) if !owner.contains([':', '<']) => (Some(owner.into()), name),
                Some(_) => return None,
                None => (None, text),
            };
            return self.returned(node, owner.as_deref(), name);
        }
        let object = field(function, "value")?;
        let method = self.text(field(function, "field")?);
        let object = match object.kind() {
            "self" => {
                let owner = enclosing_impl_type(self.source, node)?;
                return self.returned(node, Some(owner), method);
            }
            _ => self.value(object, depth + 1)?,
        };
        match (object, method) {
            // A `RefCell` gives what it holds, which the way to it tells.
            (Ty::One(ty), "borrow" | "borrow_mut")
                if rust_receiver_type_owner(self.source, ty, node)
                    .is_some_and(|owner| rust_holds_another(&owner)) =>
            {
                None
            }
            (ty, "clone" | "as_ref" | "as_mut" | "borrow" | "borrow_mut" | "to_owned") => Some(ty),
            (
                ty @ (Ty::Many(_) | Ty::Option(_) | Ty::Pairs(..)),
                "iter" | "iter_mut" | "into_iter" | "drain" | "filter" | "skip" | "take" | "rev"
                | "step_by" | "chain" | "peekable" | "cloned" | "copied" | "collect" | "as_slice"
                | "as_deref" | "as_deref_mut" | "to_vec" | "skip_while" | "take_while" | "inspect"
                | "by_ref" | "fuse" | "ok" | "sorted" | "or" | "or_else" | "ok_or" | "ok_or_else"
                | "map_err" | "context" | "with_context",
            ) => Some(ty),
            (
                Ty::Many(element),
                "first" | "last" | "first_mut" | "last_mut" | "get" | "get_mut" | "next"
                | "next_back" | "peek" | "pop" | "pop_front" | "pop_back" | "front" | "back"
                | "nth" | "find" | "max_by_key" | "min_by_key" | "max_by" | "min_by" | "max"
                | "min" | "split_first",
            ) => Some(Ty::Many(element)),
            (
                Ty::Many(element) | Ty::Option(element),
                "unwrap" | "expect" | "unwrap_or" | "unwrap_or_else" | "unwrap_or_default"
                | "remove" | "swap_remove" | "get_or_insert_with" | "insert",
            ) => Some(*element),
            // `boxes.iter().flat_map(|row| row.iter())`
            (Ty::Many(element), "flatten") => match *element {
                Ty::Many(inner) | Ty::Option(inner) => Some(Ty::Many(inner)),
                _ => None,
            },
            (Ty::Many(_) | Ty::Option(_), "flat_map" | "map" | "and_then" | "filter_map") => {
                let closure = field(node, "arguments")?.named_child(0)?;
                let body = field(closure, "body").filter(|body| body.kind() != "block")?;
                let made = self.value(body, depth + 1)?;
                match (method, made) {
                    ("map", made) => Some(Ty::Many(Box::new(made))),
                    (_, Ty::Many(inner) | Ty::Option(inner)) => Some(Ty::Many(inner)),
                    _ => None,
                }
            }
            (Ty::Many(element), "enumerate") => Some(Ty::Pairs(None, element)),
            (
                Ty::Pairs(Some(_), value),
                "get" | "get_mut" | "remove" | "values" | "values_mut" | "into_values",
            ) => Some(Ty::Many(value)),
            (Ty::Pairs(Some(_), value), "entry") => Some(Ty::Many(value)),
            (Ty::Many(value), "or_default" | "or_insert" | "or_insert_with") => Some(*value),
            (Ty::One(ty), _) => {
                let owner = rust_receiver_type_owner(self.source, ty, node)?;
                self.returned(node, Some(&owner), method)
            }
            (Ty::Named(owner), _) => self.returned(node, Some(&owner), method),
            _ => None,
        }
    }

    /// The type of what `name` binds where it stands.
    fn binding<'t>(&self, name: Node<'t>, depth: usize) -> Option<Ty<'t>> {
        let wanted = self.text(name);
        let (mut below, mut at) = (name, name.up());
        while let Some(node) = at {
            // An outer `None`: this binds the name to something unknown.
            let found = match node.kind() {
                "block" | "source_file" | "declaration_list" => self.before(below, wanted, depth),
                "for_expression" if field(node, "body") == Some(below) => {
                    let element = |value| self.element(self.value(value, depth + 1)?);
                    self.bound(field(node, "pattern")?, wanted, || {
                        element(field(node, "value")?)
                    })
                }
                "closure_expression" if field(node, "body") == Some(below) => {
                    self.parameter(node, wanted, depth)
                }
                "if_expression" | "while_expression" => {
                    let condition = field(node, "condition")?;
                    match field(node, "alternative") == Some(below) || condition == below {
                        true => None,
                        false => self.conditions(condition, None, wanted, depth),
                    }
                }
                "let_chain" => self.conditions(node, Some(below), wanted, depth),
                "match_arm" => {
                    let value = node.up().and_then(|body| body.up());
                    let value = value.and_then(|matched| field(matched, "value"));
                    self.bound(field(node, "pattern")?, wanted, || {
                        self.value(value?, depth + 1)
                    })
                }
                "function_item" => {
                    let parameters = named(field(node, "parameters")?);
                    return parameters.into_iter().find_map(|parameter| {
                        let pattern = field(parameter, "pattern")?;
                        self.bound(pattern, wanted, || self.written(field(parameter, "type")?))
                    })?;
                }
                _ => None,
            };
            if let Some(ty) = found {
                return ty;
            }
            below = node;
            at = node.up();
        }
        None
    }

    /// By the nearest `let` before `node`.
    fn before<'t>(&self, node: Node<'t>, name: &str, depth: usize) -> Option<Option<Ty<'t>>> {
        let mut before = node.prev_named_sibling();
        while let Some(line) = before {
            if line.kind() == "let_declaration" {
                let found = self.bound(field(line, "pattern")?, name, || {
                    let value = || self.value(field(line, "value")?, depth + 1);
                    match field(line, "type").filter(|ty| !self.text(*ty).contains('_')) {
                        Some(ty) => self.written(ty),
                        None => match value() {
                            Some(Ty::Way(steps)) => self.filled(line, name, steps, depth),
                            ty => ty,
                        },
                    }
                });
                if found.is_some() {
                    return found;
                }
            }
            before = line.prev_named_sibling();
        }
        // An item of the block has the name before and after its own line.
        let block = node.up().filter(|block| block.kind() == "block")?;
        let is_item = |item: &Node<'t>| {
            let its = field(*item, "name").map(|its| self.text(its));
            item.kind().ends_with("_item") && its == Some(name)
        };
        let item = named(block).into_iter().find(is_item)?;
        // One that follows hides an outer name, but is no proof of its type.
        let is_known = self.ways && item.start_byte() < node.start_byte();
        let ty = field(item, "type").filter(|_| is_known);
        Some(ty.and_then(|ty| self.written(ty)))
    }

    /// `let mut all = Vec::new();` holds what the first `all.push(…)` gives it.
    fn filled<'t>(
        &self,
        line: Node<'t>,
        name: &str,
        steps: Vec<String>,
        depth: usize,
    ) -> Option<Ty<'t>> {
        let [start] = &*steps else {
            return Some(Ty::Way(steps));
        };
        let (ty, made) = start.rsplit_once("::").unwrap_or(("", ""));
        let is_empty = matches!(made, "new()" | "with_capacity()" | "default()");
        let ty = ty.rsplit("::").next().unwrap_or(ty).to_string();
        let (method, at) = match ty.as_str() {
            "Vec" | "BinaryHeap" => ("push", 0),
            "VecDeque" => ("push_back", 0),
            "HashSet" | "BTreeSet" => ("insert", 0),
            "HashMap" | "BTreeMap" => ("insert", 1),
            _ => return Some(Ty::Way(steps)),
        };
        if !is_empty {
            return Some(Ty::Way(steps));
        }
        let mut open = Vec::new();
        let mut after = line.next_named_sibling();
        while let Some(line) = after {
            open.push(line);
            after = line.next_named_sibling();
        }
        open.reverse();
        while let Some(node) = open.pop() {
            let call = field(node, "function").filter(|_| node.kind() == "call_expression");
            let is_fill = call.is_some_and(|call| {
                call.kind() == "field_expression"
                    && field(call, "value").is_some_and(|value| self.text(value) == name)
                    && field(call, "field").is_some_and(|field| self.text(field) == method)
            });
            if is_fill {
                let arguments = named(field(node, "arguments")?);
                let value = self.value(*arguments.get(at)?, depth + 1);
                return Some(match value {
                    Some(value) if at == 1 => value.then("+Values"),
                    Some(value) => value.then(format!("+{ty}")),
                    None => Ty::Way(steps),
                });
            }
            let mut inside = named(node);
            inside.reverse();
            open.extend(inside);
        }
        Some(Ty::Way(steps))
    }

    /// By the `let Some(x) = …` of a condition, up to `end`.
    fn conditions<'t>(
        &self,
        condition: Node<'t>,
        end: Option<Node<'t>>,
        name: &str,
        depth: usize,
    ) -> Option<Option<Ty<'t>>> {
        let all = match condition.kind() {
            "let_chain" => named(condition),
            _ => vec![condition],
        };
        let before = all.into_iter().take_while(|one| Some(*one) != end);
        let lets = before.filter(|one| one.kind() == "let_condition");
        let mut found = lets.filter_map(|one| {
            self.bound(field(one, "pattern")?, name, || {
                self.value(field(one, "value")?, depth + 1)
            })
        });
        found.next()
    }

    /// The parameter of a closure that a list or an `Option` calls.
    fn parameter<'t>(&self, closure: Node<'t>, name: &str, depth: usize) -> Option<Option<Ty<'t>>> {
        let list = field(closure, "parameters")?;
        let parameter = named(list).into_iter().find(|parameter| {
            let pattern = field(*parameter, "pattern").unwrap_or(*parameter);
            self.bound(pattern, name, || None).is_some()
        })?;
        // `_` has no node of its own that is named.
        let commas = around(list).into_iter().filter(|part| part.kind() == ",");
        let (before, after): (Vec<_>, Vec<_>) =
            commas.partition(|comma| comma.start_byte() < parameter.start_byte());
        let (at, is_last) = (before.len(), after.is_empty());
        if let (Some(pattern), Some(ty)) = (field(parameter, "pattern"), field(parameter, "type")) {
            return self.bound(pattern, name, || self.written(ty));
        }
        self.bound(parameter, name, || {
            if self.ways {
                if let Some(wanted) = self.wanted(closure, depth) {
                    return Some(wanted?.then(format!("|{at}")));
                }
            }
            let call = closure.up()?.up()?;
            let function = field(call, "function")?;
            let object = field(function, "value")?;
            let method = self.text(field(function, "field")?);
            let folds = method == "fold" && is_last;
            let place = named(closure.up()?)
                .iter()
                .position(|one| *one == closure)?
                + 1;
            let of_error = matches!(
                method,
                "map_err" | "unwrap_or_else" | "or_else" | "is_err_and"
            );
            if self.ways && of_error {
                return Some(self.value(object, depth + 1)?.then("!"));
            }
            let is_asked = asks_elements(method) || folds;
            if self.ways {
                let star = if is_asked { "*" } else { "" };
                let step = format!("{star}{method}(#{place}|{at})");
                return Some(self.value(object, depth + 1)?.then(step));
            }
            if !is_asked {
                return None;
            }
            self.element(self.value(object, depth + 1)?)
        })
    }

    /// The type that the place of `closure` asks for, if it is one that says
    /// so: `let f: Cb = Box::new(|x| …)`, `Shop { on: |x| … }`, `run(|x| …)`.
    /// `None` is the argument of a method.
    fn wanted<'t>(&self, closure: Node<'t>, depth: usize) -> Option<Option<Ty<'t>>> {
        let mut value = closure;
        let mut around = value.up()?;
        let mut within = 0;
        let ty = loop {
            match around.kind() {
                "parenthesized_expression" | "reference_expression" => {}
                "let_declaration" => {
                    break field(around, "type").and_then(|ty| self.written(ty));
                }
                "field_initializer" => {
                    let name = field(around, "field").map(|name| self.text(name))?;
                    let ty = field(around.up()?.up()?, "name")?;
                    break Some(self.of_type(ty, self.text(ty)).then(name));
                }
                "assignment_expression" => {
                    break field(around, "left").and_then(|left| self.value(left, depth + 1));
                }
                "block" => {
                    let function = around.up().filter(|up| up.kind() == "function_item")?;
                    if named(around).last() != Some(&value) {
                        return None;
                    }
                    let ty = field(function, "return_type");
                    break ty.and_then(|ty| self.written(ty));
                }
                "arguments" => {
                    let call = around.up()?;
                    let mut function = field(call, "function")?;
                    if function.kind() == "generic_function" {
                        function = field(function, "function")?;
                    }
                    let at = named(around).iter().position(|one| *one == value)?;
                    if function.kind() == "field_expression" {
                        if value == closure {
                            return None;
                        }
                        // `shop.set(Box::new(|x| …))`
                        let object = self.value(field(function, "value")?, depth + 1);
                        let method = self.text(field(function, "field")?);
                        break object.map(|object| object.then(format!("{method}(#{})", at + 1)));
                    }
                    let path = self.text(function);
                    match path {
                        "Some" => within += 1,
                        "Box::new" | "Arc::new" | "Rc::new" => {}
                        _ => {
                            let variable = match function.kind() {
                                "identifier" if !is_type_name(path) => {
                                    self.binding(function, depth + 1)
                                }
                                _ => None,
                            };
                            if let Some(variable) = variable {
                                break Some(variable.then(format!("|{at}")));
                            }
                            if path.contains(['<', '(']) {
                                return Some(None);
                            }
                            let path = self.with_self(call, path);
                            break Some(Ty::Way(vec![format!("takes {at} {path}")]));
                        }
                    }
                    value = call;
                    around = call.up()?;
                    continue;
                }
                _ => return None,
            }
            value = around;
            around = around.up()?;
        };
        Some(ty.map(|ty| (0..within).fold(ty, |ty, _| ty.then("?"))))
    }

    /// The type of `name` in `pattern`, if it is there, and `None` in it if
    /// the pattern takes it out of something unknown.
    fn bound<'t>(
        &self,
        pattern: Node<'t>,
        name: &str,
        ty: impl FnOnce() -> Option<Ty<'t>>,
    ) -> Option<Option<Ty<'t>>> {
        if !self.binds(pattern, name) {
            return None;
        }
        // Some patterns name the type themselves.
        let unknown = || self.ways.then(|| Ty::Way(vec!["_".to_string()]));
        let ty = ty().or_else(unknown);
        Some(ty.and_then(|ty| self.matched(pattern, name, ty)))
    }

    fn binds(&self, pattern: Node<'_>, name: &str) -> bool {
        match pattern.kind() {
            "identifier" | "shorthand_field_identifier" => self.text(pattern) == name,
            _ => named(pattern)
                .into_iter()
                .any(|part| self.binds(part, name)),
        }
    }

    fn matched<'t>(&self, pattern: Node<'t>, name: &str, ty: Ty<'t>) -> Option<Ty<'t>> {
        let parts = named(pattern);
        let holding = || parts.iter().position(|part| self.binds(*part, name));
        match pattern.kind() {
            "identifier" => Some(ty),
            "mut_pattern" | "ref_pattern" | "reference_pattern" | "match_pattern"
            | "closure_parameters" => self.matched(parts[holding()?], name, ty),
            "tuple_struct_pattern" => {
                let kind = self.text(field(pattern, "type")?);
                let some = matches!(kind, "Some" | "Ok");
                match ty {
                    // `Backend::Cpu(model)`
                    Ty::Way(_) if !matches!(kind, "Some" | "Ok" | "Err") => {
                        let part = parts[holding()?];
                        let mut cursor = pattern.walk();
                        let before = pattern.children(&mut cursor);
                        let before = before.take_while(|child| *child != part);
                        let at = before.filter(|child| child.kind() == ",").count();
                        let variant = format!("variant {}", self.with_self(pattern, kind));
                        self.matched(part, name, Ty::Way(vec![variant, at.to_string()]))
                    }
                    way @ Ty::Way(_) if parts.len() == 2 => {
                        let step = match kind {
                            "Some" | "Ok" => "?",
                            "Err" => "!",
                            _ => return None,
                        };
                        self.matched(parts[1], name, way.then(step))
                    }
                    Ty::Many(inner) if some && parts.len() == 2 => {
                        self.matched(parts[1], name, *inner)
                    }
                    _ => None,
                }
            }
            "tuple_pattern" => {
                let part = parts[holding()?];
                // `_` is no node of its own.
                let mut cursor = pattern.walk();
                let before = pattern.children(&mut cursor);
                let before = before.take_while(|child| *child != part);
                let ty = match (ty, before.filter(|child| child.kind() == ",").count()) {
                    (way @ Ty::Way(_), at) => way.then(at.to_string()),
                    (Ty::Pairs(key, _), 0) => self.written(key?)?,
                    (Ty::Pairs(_, value), 1) => *value,
                    (Ty::One(tuple), at) if tuple.kind() == "tuple_type" => {
                        self.written(*named(tuple).get(at)?)?
                    }
                    _ => return None,
                };
                self.matched(part, name, ty)
            }
            // `Shape { wide, tall: height }`
            "struct_pattern" if self.ways => {
                let part = parts[holding()?];
                if part.kind() != "field_pattern" {
                    return None;
                }
                let of = self.of_type(pattern, self.text(field(pattern, "type")?));
                let its = of.then(self.text(field(part, "name")?));
                match field(part, "pattern") {
                    Some(inner) => self.matched(inner, name, its),
                    None => Some(its),
                }
            }
            "slice_pattern" if self.ways => self.matched(parts[holding()?], name, ty.then("[]")),
            "captured_pattern" if self.ways => match parts.first() {
                Some(first) if self.text(*first) == name => Some(ty),
                _ => self.matched(parts[holding()?], name, ty),
            },
            _ => None,
        }
    }

    /// Whether this file has a struct `name`.
    fn is_struct(&self, at: Node<'_>, name: &str) -> bool {
        let name = format!("struct {name}");
        !by_name(at, &name, |root| items(self.source, root)).is_empty()
    }

    fn field_type<'t>(&self, at: Node<'t>, owner: &str, name: &str) -> Option<Ty<'t>> {
        let found = by_name(at, &format!("struct {owner}"), |root| {
            items(self.source, root)
        });
        let [item] = &*found else { return None };
        let declared = named(field(*item, "body")?)
            .into_iter()
            .find(|part| field(*part, "name").is_some_and(|its| self.text(its) == name))?;
        self.written(field(declared, "type")?)
    }

    /// What the function of this file is declared to return.
    fn returned<'t>(&self, at: Node<'t>, owner: Option<&str>, name: &str) -> Option<Ty<'t>> {
        let key = format!("fn {}::{name}", owner.unwrap_or_default());
        let found = by_name(at, &key, |root| items(self.source, root));
        let [function] = &*found else { return None };
        let ty = field(*function, "return_type")?;
        match self.text(ty) == "Self" {
            true => Some(Ty::Named(owner?.to_string())),
            false => self.written(ty),
        }
    }
}

/// `text` with `_` for each of the type parameters `open`.
fn without(text: &str, open: &[&str]) -> String {
    let is_part = |c: char| c.is_alphanumeric() || c == '_';
    let mut known = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(is_part) {
        let (before, word) = rest.split_at(start);
        let (word, after) = word.split_at(word.find(|c| !is_part(c)).unwrap_or(word.len()));
        known.push_str(before);
        known.push_str(if open.contains(&word) { "_" } else { word });
        rest = after;
    }
    known + rest
}

/// The types of the functions that `function` takes, by their places with
/// `self`: `{"1": "Fn(&Box)"}` of `fn run<F: Fn(&Box)>(&self, f: F)`.
pub(crate) fn takes(source: &[u8], function: Node<'_>) -> serde_json::Map<String, Json> {
    let pass = Pass { source, ways: true };
    let is_function = |text: &str| {
        ["Fn(", "FnMut(", "FnOnce(", "fn("]
            .iter()
            .any(|name| text.contains(name))
    };
    // `T: Fn(&Box)` of the function and of the `impl` around it.
    let mut open: Vec<&str> = Vec::new();
    let mut bounds: Vec<(&str, &str)> = Vec::new();
    let around = function.up().and_then(|body| body.up());
    for item in [Some(function), around].into_iter().flatten() {
        let parameters = field(item, "type_parameters").map(named);
        let names = parameters.iter().flatten();
        open.extend(names.filter_map(|one| Some(pass.text(field(*one, "name")?))));
        let wheres = named(item)
            .into_iter()
            .find(|part| part.kind() == "where_clause")
            .map(named);
        for part in parameters.into_iter().chain(wheres).flatten() {
            let name = field(part, "name").or_else(|| field(part, "left"));
            let (Some(name), Some(all)) = (name, field(part, "bounds")) else {
                continue;
            };
            let mut all = named(all).into_iter().map(|bound| pass.text(bound));
            if let Some(bound) = all.find(|bound| is_function(bound)) {
                bounds.push((pass.text(name), bound));
            }
        }
    }
    let mut found = serde_json::Map::new();
    let parameters = field(function, "parameters").map(named).unwrap_or_default();
    let parameters = parameters
        .into_iter()
        .filter(|one| matches!(one.kind(), "parameter" | "self_parameter"));
    for (at, parameter) in parameters.enumerate() {
        let Some(ty) = field(parameter, "type").map(|ty| pass.text(ty)) else {
            continue;
        };
        let bare = ty.trim_start_matches('&').trim_start_matches("mut ").trim();
        let bound = bounds.iter().find(|(name, _)| *name == bare);
        let ty = bound.map_or(ty, |(_, bound)| bound);
        // `type Cb = Box<dyn Fn(&Box)>;` of this file.
        let alias = || {
            let key = format!("type {bare}");
            let of = by_name(function, &key, |root| items(source, root));
            let of = of.first().and_then(|alias| field(*alias, "type"))?;
            Some(pass.text(of))
        };
        if is_function(ty) || alias().is_some_and(is_function) {
            found.insert(at.to_string(), without(ty, &open).into());
        }
    }
    found
}

/// `struct Name`, `fn Owner::name`, `fn ::name` and, for what the file imports
/// from the standard library, `std name`, with those of its inline modules.
fn items<'t>(source: &[u8], root: Node<'t>) -> HashMap<String, Vec<Node<'t>>> {
    let pass = Pass {
        source,
        ways: false,
    };
    let mut found: HashMap<String, Vec<Node<'t>>> = HashMap::new();
    let mut add = |key: String, node| found.entry(key).or_default().push(node);
    let mut all = named(root);
    let mut next = 0;
    while let Some(item) = all.get(next).copied() {
        next += 1;
        let name = field(item, "name").map_or("", |name| pass.text(name));
        let body = field(item, "body").map(named).unwrap_or_default();
        match item.kind() {
            "mod_item" => all.extend(body),
            "struct_item" => add(format!("struct {name}"), item),
            "type_item" => add(format!("type {name}"), item),
            "const_item" | "static_item" => add(format!("const {name}"), item),
            "function_item" => add(format!("fn ::{name}"), item),
            "impl_item" => {
                let ty = field(item, "type").map_or("", |ty| pass.text(ty));
                let owner = ty.split('<').next().unwrap_or(ty);
                for function in body {
                    if let ("function_item", Some(name)) =
                        (function.kind(), field(function, "name"))
                    {
                        add(format!("fn {owner}::{}", pass.text(name)), function);
                    }
                }
            }
            "use_declaration" => {
                let path = field(item, "argument").map_or("", |path| pass.text(path));
                for name in std_names(path) {
                    add(format!("std {name}"), item);
                }
            }
            _ => {}
        }
    }
    found
}

/// The names that `std::{fs, io::{self, Read}}` brings in.
fn std_names(path: &str) -> Vec<&str> {
    let path = path.trim_start_matches("::");
    if !is_std(path.split("::").next().unwrap_or("")) {
        return Vec::new();
    }
    let is_part = |c: char| c.is_alphanumeric() || c == '_';
    let mut names = Vec::new();
    let mut rest = path;
    while let Some(start) = rest.find(is_part) {
        rest = &rest[start..];
        let (name, after) = rest.split_at(rest.find(|c| !is_part(c)).unwrap_or(rest.len()));
        rest = after;
        let inside = after.trim_start().strip_prefix("::").map(str::trim_start);
        let itself = inside
            .and_then(|inside| inside.strip_prefix('{'))
            .is_some_and(|inside| inside.split([',', '}']).any(|one| one.trim() == "self"));
        if inside.is_none() || itself {
            names.push(name);
        }
    }
    names
}

fn is_std(name: &str) -> bool {
    matches!(name, "std" | "core" | "alloc")
}

/// `fs::File` after `use std::fs`: a type of the standard library, which no
/// type of the project with that name is.
pub(crate) fn is_std_path(source: &[u8], at: Node<'_>, path: &str) -> bool {
    let Some((first, _)) = path.trim_start_matches("::").split_once("::") else {
        return false;
    };
    is_std(first) || !by_name(at, &format!("std {first}"), |root| items(source, root)).is_empty()
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_names_of_an_import_from_std() {
        let names = super::std_names;
        assert_eq!(names("std::fs"), ["fs"]);
        assert_eq!(names("std::sync::Arc"), ["Arc"]);
        assert_eq!(
            names("std::{fs, io::{self, Read}}"),
            ["fs", "io", "self", "Read"]
        );
        assert_eq!(names("crate::fs"), Vec::<&str>::new());
    }
}
