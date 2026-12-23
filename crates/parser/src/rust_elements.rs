//! What a Rust list, map or `Option` holds, where the source says it: the `b`
//! of `for b in &boxes`, `boxes.iter().map(|b| …)` and `if let Some(b) = …`,
//! and `boxes[0]`. The types are those that parameters, fields, `let` and the
//! functions of the file are declared with.

use std::collections::HashMap;

use tree_sitter::Node;

use crate::extract::{enclosing_impl_type, rust_receiver_type_owner};
use crate::up::{by_name, Up};

const MAX_DEPTH: usize = 12;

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
}

/// The type of `value` as the owner of its methods.
pub(crate) fn owner(source: &[u8], value: Node<'_>) -> Option<String> {
    match (Pass { source }).value(value, 0)? {
        Ty::One(ty) => rust_receiver_type_owner(source, ty, value),
        Ty::Named(name) => Some(name),
        Ty::Many(_) | Ty::Option(_) | Ty::Pairs(..) => None,
    }
}

struct Pass<'s> {
    source: &'s [u8],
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

    fn written<'t>(&self, ty: Node<'t>) -> Option<Ty<'t>> {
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
            _ => None,
        }
    }

    fn value<'t>(&self, node: Node<'t>, depth: usize) -> Option<Ty<'t>> {
        if depth > MAX_DEPTH {
            return None;
        }
        let deeper = |node: Node<'t>| self.value(node, depth + 1);
        match node.kind() {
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
                        None => value(),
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
        let is_item = |item: Node<'t>| {
            let its = field(item, "name").map(|its| self.text(its));
            item.kind().ends_with("_item") && its == Some(name)
        };
        named(block).into_iter().any(is_item).then_some(None)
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
        let parameters = named(field(closure, "parameters")?);
        let count = parameters.len();
        let (at, parameter) = parameters.into_iter().enumerate().find(|(_, parameter)| {
            let pattern = field(*parameter, "pattern").unwrap_or(*parameter);
            self.bound(pattern, name, || None).is_some()
        })?;
        if let (Some(pattern), Some(ty)) = (field(parameter, "pattern"), field(parameter, "type")) {
            return self.bound(pattern, name, || self.written(ty));
        }
        self.bound(parameter, name, || {
            let call = closure.up()?.up()?;
            let function = field(call, "function")?;
            let object = field(function, "value")?;
            let of_all = matches!(
                self.text(field(function, "field")?),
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
                    | "retain"
                    | "retain_mut"
                    | "and_then"
                    | "is_some_and"
                    | "is_none_or"
                    | "is_ok_and"
                    | "map_or"
                    | "map_or_else"
                    | "and_modify"
            );
            let folds = self.text(field(function, "field")?) == "fold" && at + 1 == count;
            if !of_all && !folds {
                return None;
            }
            self.element(self.value(object, depth + 1)?)
        })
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
        Some(ty().and_then(|ty| self.matched(pattern, name, ty)))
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
                let some = matches!(self.text(field(pattern, "type")?), "Some" | "Ok");
                match ty {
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
                    (Ty::Pairs(key, _), 0) => self.written(key?)?,
                    (Ty::Pairs(_, value), 1) => *value,
                    (Ty::One(tuple), at) if tuple.kind() == "tuple_type" => {
                        self.written(*named(tuple).get(at)?)?
                    }
                    _ => return None,
                };
                self.matched(part, name, ty)
            }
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

/// `struct Name`, `fn Owner::name`, `fn ::name` and, for what the file imports
/// from the standard library, `std name`, with those of its inline modules.
fn items<'t>(source: &[u8], root: Node<'t>) -> HashMap<String, Vec<Node<'t>>> {
    let pass = Pass { source };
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
