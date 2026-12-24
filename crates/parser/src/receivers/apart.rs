//! What stands where a value is taken apart, `n, box = pair`, and what a
//! function without types gets that is handed to one which says so:
//! `run(cb: (box: Box) => void)`.

use tree_sitter::Node;

use super::{is_lambda, is_type, lambda_of, named, From, Lang, Of, Pass, Receiver, MAX_DEPTH};
use crate::held::{Part, Ty, PARTS};
use crate::up::Up;

/// The most values of a literal that is taken for a tuple.
const MOST: usize = 8;

/// A type as written, and the scope that it stands in.
type Written<'t> = (Node<'t>, usize);

impl<'t> Pass<'t, '_> {
    // ---- types of several parts -------------------------------------------

    /// `(int, Box)`, `tuple[int, Box]`, `Pair<Int, Box>`.
    pub(super) fn written_parts(&self, node: Node<'t>, depth: usize) -> Option<Ty> {
        let (name, parts) = match node.kind() {
            "tuple_type" | "record_type" => (PARTS, named(node)),
            "generic_type" | "generic_name" | "template_type" | "user_type" | "subscript" => {
                let text = self.text(node);
                let name = text.split(['<', '[']).next()?.trim();
                let name = name.rsplit(['.', ':']).next()?;
                let (name, is_it) = match self.lang {
                    Lang::Python => (PARTS, matches!(name, "tuple" | "Tuple")),
                    Lang::CSharp => (name, matches!(name, "Tuple" | "ValueTuple")),
                    Lang::Kotlin => (name, matches!(name, "Pair" | "Triple")),
                    Lang::Cpp => (name, matches!(name, "pair" | "tuple")),
                    _ => return None,
                };
                if !is_it || text.ends_with("...]") || self.types.contains_key(name) {
                    return None;
                }
                (name, self.type_arguments(node))
            }
            _ => return None,
        };
        // Swift's and Scala's `(Box)` is a `Box`.
        if let ([only], Lang::Swift | Lang::Scala) = (parts.as_slice(), self.lang) {
            return self.part_of_type(*only, depth).ty;
        }
        if parts.iter().any(|part| part.kind() == "rest_type") {
            return None;
        }
        let parts = parts.into_iter().map(|part| self.part_of_type(part, depth));
        Ty::of_parts(name, parts.collect())
    }

    pub(super) fn type_arguments(&self, node: Node<'t>) -> Vec<Node<'t>> {
        let list = named(node).into_iter().find(|child| {
            matches!(
                child.kind(),
                "type_arguments"
                    | "type_argument_list"
                    | "template_argument_list"
                    | "type_parameter"
            )
        });
        match list {
            Some(list) => named(list),
            None => {
                let mut cursor = node.walk();
                let list = node.children_by_field_name("subscript", &mut cursor);
                list.collect()
            }
        }
    }

    /// `Box`, or `box: Box` with its name.
    fn part_of_type(&self, part: Node<'t>, depth: usize) -> Part {
        let part = match part.kind() {
            "record_type_named_field" => part.named_child(0).unwrap_or(part),
            _ => part,
        };
        let field = |name: &str| part.child_by_field_name(name);
        let (name, ty) = match part.kind() {
            // TypeScript's `[n: number, box: Box]`
            "required_parameter" | "optional_parameter" => (None, field("type")),
            "tuple_element" | "typed_identifier" => (field("name"), field("type")),
            "tuple_type_item" => {
                let all = named(part);
                let name = all.first().filter(|_| all.len() > 1).copied();
                (name, all.last().copied())
            }
            "record_type_field" => (None, field("type")),
            _ => (None, Some(part)),
        };
        Part {
            name: name.map_or(String::new(), |name| self.text(name).to_string()),
            ty: ty.and_then(|ty| self.written_type(ty, depth + 1)),
        }
    }

    /// The same in a text: `tuple[int, Box]`, `array{n: int, box: Box}` of a
    /// comment in PHP and `[number, Box]` of one in JavaScript.
    pub(super) fn told_parts(&self, text: &str, depth: usize) -> Option<Ty> {
        let inner = match self.lang {
            Lang::Python => {
                let text = text.rsplit("yping.").next()?;
                let rest = text
                    .strip_prefix("tuple[")
                    .or(text.strip_prefix("Tuple["))?;
                rest.strip_suffix(']').filter(|rest| !rest.ends_with("..."))
            }
            Lang::Php => text.strip_prefix("array{")?.strip_suffix('}'),
            Lang::Js => text.strip_prefix('[')?.strip_suffix(']'),
            _ => None,
        }?;
        let parts = crate::doc::parts(inner, ',').into_iter().map(|part| {
            let is_name = |name: &&str| {
                name.chars()
                    .all(|c| c.is_alphanumeric() || "_?".contains(c))
            };
            let both = part.split_once(':').filter(|(name, _)| is_name(name));
            let (name, ty) = both.unwrap_or(("", part));
            Part {
                name: name.trim_end_matches('?').to_string(),
                ty: self.told_in_text(ty, depth + 1),
            }
        });
        Ty::of_parts(PARTS, parts.collect())
    }

    /// `(1, Box())`
    pub(super) fn of_values(
        &self,
        name: &str,
        values: &[Node<'t>],
        scope: usize,
        depth: usize,
    ) -> Option<Of> {
        if !(2..=MOST).contains(&values.len()) {
            return None;
        }
        let parts = values.iter().map(|value| {
            let of = self.infer(*value, scope, depth + 1).filter(|of| !of.named);
            Part {
                name: String::new(),
                ty: of.as_ref().and_then(Of::known).cloned(),
            }
        });
        Ty::of_parts(name, parts.collect()).map(Of::ty)
    }

    /// `Pair(1, box)`, `std::make_pair(1, box)`, `zip(names, boxes)`, and
    /// `std::get<1>(pair)`, which takes one out again.
    pub(super) fn made_parts(
        &self,
        call: Node<'t>,
        name: &str,
        scope: usize,
        depth: usize,
    ) -> Option<Of> {
        if self.functions.contains(name) || self.types.contains_key(name) {
            return None;
        }
        let values = || {
            let list = call.child_by_field_name("arguments").or_else(|| {
                let mut children = named(call).into_iter();
                children.find(|child| child.kind() == "value_arguments")
            });
            list.map(|list| self.elements(list)).unwrap_or_default()
        };
        match (self.lang, name) {
            (Lang::Kotlin, "Pair" | "Triple") => self.of_values(name, &values(), scope, depth),
            (Lang::Cpp, "make_pair" | "make_tuple") => {
                self.of_values(&name[5..], &values(), scope, depth)
            }
            (Lang::Python, "zip") => {
                let parts = values().into_iter().map(|list| {
                    let of = self.got(list, scope, From::Element, depth + 1);
                    Part {
                        name: String::new(),
                        ty: of.as_ref().and_then(Of::known).cloned(),
                    }
                });
                let pair = Ty::of_parts(PARTS, parts.collect())?;
                Some(Of::ty(Ty::list(pair)))
            }
            (Lang::Cpp, "get") => {
                let function = self.text(call.child_by_field_name("function")?);
                let which = function.strip_suffix('>')?.rsplit_once("get<")?.1;
                which.parse::<usize>().ok()?;
                let of = self.infer(*values().first()?, scope, depth + 1)?;
                self.step(of, format!("[{which}]"), depth)
            }
            _ => None,
        }
    }

    // ---- patterns ----------------------------------------------------------

    /// Whether `node` names the parts of a value one after the other. Those of
    /// JavaScript are in `part_of_pattern`.
    pub(super) fn is_apart(&self, node: Node<'t>) -> bool {
        match node.kind() {
            "pattern_list"
            | "left_assignment_list"
            | "list_literal"
            | "tuple_pattern"
            | "multi_variable_declaration"
            | "structured_binding_declarator"
            | "destructured_parameter" => self.lang != Lang::Js,
            "record_pattern" => self.lang == Lang::Dart,
            "pattern" => self.lang == Lang::Swift && node.named_child_count() > 1,
            _ => false,
        }
    }

    /// The place of `name` in the pattern around it.
    pub(super) fn place_of(
        &self,
        name: Node<'t>,
        scope: usize,
    ) -> Option<(Node<'t>, usize, From<'t>)> {
        let mut part = name;
        let mut around = part.up()?;
        while !self.is_apart(around) {
            if !matches!(
                around.kind(),
                "variable_declaration" | "constant_pattern" | "variable_pattern" | "pattern"
            ) {
                return None;
            }
            (part, around) = (around, around.up()?);
        }
        let parts = named(around);
        let index = parts.iter().position(|other| *other == part)?;
        // After `*rest` nobody counts, and `['n' => $n]` has names.
        let is_open =
            |part: &Node<'_>| part.kind().contains("splat") || part.kind().contains("rest");
        let commas = commas_before(around, part);
        let is_counted = parts[index].kind() == "tuple_pattern" || commas >= index;
        if parts[..=index].iter().any(is_open) || !is_counted || self.has_names(around) {
            return None;
        }
        // `[, $box] = $pair`
        let index = match self.lang {
            Lang::Php => commas,
            _ => index,
        };
        Some((around, scope, From::Item(index)))
    }

    /// PHP's `['n' => $n, 'box' => $box] = $pair`
    pub(super) fn has_names(&self, pattern: Node<'t>) -> bool {
        let mut cursor = pattern.walk();
        let mut parts = pattern.children(&mut cursor);
        self.lang == Lang::Php && parts.any(|part| part.kind() == "=>")
    }

    /// What the name number `index` of a pattern gets.
    pub(super) fn item_of(
        &self,
        pattern: Node<'t>,
        scope: usize,
        index: usize,
        depth: usize,
    ) -> Option<Of> {
        if depth > MAX_DEPTH {
            return None;
        }
        let step = format!("[{index}]");
        if let Some((outer, _, From::Item(place))) = self.place_of(pattern, scope) {
            let of = self.item_of(outer, scope, place, depth + 1)?;
            return self.step(of, step, depth);
        }
        let around = pattern.up()?;
        let count = named(pattern).len();
        let field = |name: &str| around.child_by_field_name(name);
        let last = || named(around).pop().filter(|last| *last != pattern);
        let (value, outer, from) = match around.kind() {
            "assignment" | "assignment_expression" => (field("right")?, scope, From::Value),
            "variable_declarator" | "pattern_variable_declaration" => (last()?, scope, From::Value),
            "init_declarator" | "val_definition" | "var_definition" => {
                (field("value")?, scope, From::Value)
            }
            "property_declaration" => (field("value").or_else(last)?, scope, From::Value),
            "lambda_parameters"
            | "lambda_function_type_parameters"
            | "parameters"
            | "block_parameters" => {
                let all = named(around);
                let place = all.iter().position(|other| *other == pattern)?;
                let mut lambda = around.up()?;
                while !is_lambda(lambda) {
                    lambda = lambda.up()?;
                }
                self.lambda_argument(lambda, scope, place, all.len())?
            }
            // `boxes.map { case (n, box) => .. }`, `pair match { case (n, box) => .. }`
            "case_clause" => {
                let block = around.up()?;
                let holder = block.up()?;
                match holder.kind() {
                    "match_expression" => {
                        (holder.child_by_field_name("value")?, scope, From::Value)
                    }
                    _ => {
                        let (list, _, from) = self.lambda_argument(block, scope, 0, 1)?;
                        (list, scope, from)
                    }
                }
            }
            _ => {
                let (_, _, over) = self.loop_of(around)?;
                if (index, count) == (1, 2) {
                    return self.got(over?, scope, From::Entry, depth + 1);
                }
                (over?, scope, From::Element)
            }
        };
        if let (From::Value, Some(values)) = (from, self.values_of(value)) {
            if values.len() == count {
                return self.got(values[index], outer, From::Value, depth + 1);
            }
        }
        let of = self.got(value, outer, from, depth + 1)?;
        self.step(of, step, depth)
    }

    /// The values that `1, Box()` lists.
    pub(super) fn values_of(&self, value: Node<'t>) -> Option<Vec<Node<'t>>> {
        let is_list = match self.lang {
            Lang::Python => matches!(value.kind(), "expression_list" | "tuple" | "list"),
            Lang::Ruby => matches!(value.kind(), "right_assignment_list" | "array"),
            Lang::Php => value.kind() == "array_creation_expression" && !self.has_names(value),
            Lang::Scala | Lang::CSharp => value.kind() == "tuple_expression",
            Lang::Swift => value.kind() == "tuple_expression" && value.named_child_count() > 1,
            Lang::Dart => value.kind() == "record_literal",
            _ => false,
        };
        let values = is_list.then(|| self.elements(value))?;
        let is_open = values.iter().any(|value| value.kind().contains("splat"));
        (!is_open).then_some(values)
    }

    // ---- functions that are handed over -------------------------------------

    /// The parameter `index` of a function without types, where the type of what
    /// it is given to tells: `const cb: (box: Box) => void = (box) => box.area()`.
    pub(super) fn given(
        &self,
        lambda: Node<'t>,
        scope: usize,
        index: usize,
        depth: usize,
    ) -> Option<Of> {
        if depth > MAX_DEPTH {
            return None;
        }
        let wanted = self.wanted(lambda, scope, depth)?;
        let (ty, scope) = self.handed_to(wanted, index, 0)?;
        self.type_of(ty, scope).map(Of::ty)
    }

    /// The type that `lambda` must have where it stands.
    fn wanted(&self, lambda: Node<'t>, scope: usize, depth: usize) -> Option<Written<'t>> {
        let mut value = lambda;
        let mut around = value.up()?;
        // Dart reads `(box) => box.area()` as a call of what it begins with, and
        // Scala's `_.area()` begins with the parameter.
        while matches!(self.lang, Lang::Dart | Lang::Scala)
            && around.start_byte() == value.start_byte()
            && matches!(
                around.kind(),
                "member_expression" | "call_expression" | "field_expression"
            )
        {
            (value, around) = (around, around.up()?);
        }
        while matches!(
            around.kind(),
            "parenthesized_expression" | "annotated_lambda" | "argument" | "value_argument"
        ) {
            (value, around) = (around, around.up()?);
        }
        let field = |name: &str| around.child_by_field_name(name);
        let typed = |node: Node<'t>| {
            let mut children = named(node).into_iter();
            children.find(|child| is_type(child))
        };
        let ty = match around.kind() {
            "variable_declarator" => field("type").or_else(|| {
                let declaration = around.up()?;
                declaration.child_by_field_name("type")
            }),
            "public_field_definition" | "val_definition" | "var_definition" => field("type"),
            "required_parameter" | "optional_parameter" => field("type"),
            "property_declaration" => match self.lang {
                Lang::Kotlin => {
                    let mut children = named(around).into_iter();
                    children
                        .find(|child| child.kind() == "variable_declaration")
                        .and_then(typed)
                }
                _ => field("type").or_else(|| typed(around)),
            },
            "initialized_variable_definition" => typed(around),
            // `(): Cb => x => ..`, `return x => ..`
            "arrow_function" if field("body") == Some(value) => field("return_type"),
            "return_statement" => {
                let mut function = around.up()?;
                while !function.kind().contains("function")
                    && !function.kind().starts_with("method")
                {
                    function = function.up()?;
                }
                function.child_by_field_name("return_type")
            }
            _ => return self.wanted_by_call(value, around, scope, depth),
        };
        Some((ty?, scope))
    }

    /// The type of the parameter that takes `value` in `run(1, value)`.
    fn wanted_by_call(
        &self,
        value: Node<'t>,
        around: Node<'t>,
        scope: usize,
        depth: usize,
    ) -> Option<Written<'t>> {
        let mut call = around;
        for _ in 0..3 {
            if self.callee(call).is_some() {
                break;
            }
            call = call.up()?;
        }
        let (name, receiver) = self.callee(call)?;
        let name = self.text(name);
        // `run(1) { .. }` hands the last one over.
        let is_last = lambda_of(call).is_some_and(|lambda| {
            lambda.start_byte() >= value.start_byte() && lambda.end_byte() <= value.end_byte()
        }) && !self.text(around).starts_with('(');
        let place = named(around).iter().position(|other| *other == value);
        let owner = match receiver {
            Receiver::Value { node, .. } => {
                let of = self.infer(node, scope, depth + 1)?;
                of.known()?.name.clone()
            }
            Receiver::Super | Receiver::Each(_) => return None,
            Receiver::This => self.this_type(scope)?.known()?.name.clone(),
            Receiver::None => {
                let this = self.this_type(scope);
                let this = this.as_ref().and_then(Of::known);
                let this = this.filter(|ty| {
                    let facts = self.types.get(&ty.name);
                    self.lang.implicit_this()
                        && facts.is_some_and(|facts| facts.methods.contains(name))
                });
                this.map_or(String::new(), |ty| ty.name.clone())
            }
        };
        let at = |count: usize| match is_last {
            true => count.checked_sub(1),
            false => place,
        };
        // A variable hides the function of its name, unless it holds that.
        let variable = Some(name).filter(|_| owner.is_empty());
        let variable = variable.and_then(|name| self.lookup(name, scope));
        let is_hidden = variable.is_some_and(|variable| {
            !matches!(variable.values.as_slice(), [(value, _, From::Value)] if is_lambda(*value))
        });
        let functions = self.takers.get(&(owner.clone(), name.to_string()));
        if let Some(functions) = functions.filter(|_| !is_hidden) {
            // Of two with that name the arguments tell, which nobody reads here.
            let [(function, scope)] = functions.as_slice() else {
                return None;
            };
            let parameters = self.parameters_of(*function);
            let ty = *parameters.get(at(parameters.len())?)?;
            return Some((ty?, *scope));
        }
        // `const run = (cb: Cb) => cb(box)`
        if let Some([(value, scope, From::Value)]) =
            variable.map(|variable| variable.values.as_slice())
        {
            if is_lambda(*value) {
                let parameters = self.parameters_of(*value);
                let ty = *parameters.get(at(parameters.len())?)?;
                return Some((ty?, *scope));
            }
        }
        // `on: (cb: Cb) => void`
        let member = match owner.is_empty() {
            true => variable,
            false => self.member(&owner, name),
        }?;
        self.handed_to((member.declared?, member.scope), at(1)?, 0)
    }

    /// The types of the parameters of a function.
    fn parameters_of(&self, function: Node<'t>) -> Vec<Option<Node<'t>>> {
        let function = function
            .child_by_field_name("signature")
            .unwrap_or(function);
        let list = function.child_by_field_name("parameters").or_else(|| {
            let mut children = named(function).into_iter();
            children.find(|child| child.kind() == "function_value_parameters")
        });
        let mut parameters = named(list.unwrap_or(function));
        parameters.retain(|part| {
            part.kind().contains("parameter") && !part.kind().starts_with("type_")
                || part.kind() == "identifier"
        });
        let mut types: Vec<_> = parameters
            .into_iter()
            .map(|part| self.type_in(part))
            .collect();
        // Python's `self`
        if self.lang == Lang::Python && !types.is_empty() {
            let is_method = function.up().and_then(|up| up.up()?.up());
            let is_method = is_method.is_some_and(|up| {
                up.kind() == "class_definition" || up.kind() == "decorated_definition"
            });
            let first = function
                .child_by_field_name("parameters")
                .and_then(|list| list.named_child(0));
            if is_method && first.is_some_and(|first| matches!(self.text(first), "self" | "cls")) {
                types.remove(0);
            }
        }
        types
    }

    /// The type that stands in a parameter.
    fn type_in(&self, part: Node<'t>) -> Option<Node<'t>> {
        let mut children = named(part).into_iter();
        match self.lang {
            // `by shape: Shape`: the last one is the type, or its default.
            Lang::Swift => children
                .skip(1)
                .find(|child| !child.kind().ends_with("identifier")),
            Lang::Dart => children.find(|child| child.kind() == "type"),
            Lang::Kotlin => children.find(is_type),
            _ => part.child_by_field_name("type"),
        }
    }

    /// The type of the parameter `index` of the function type `wanted`.
    fn handed_to(&self, wanted: Written<'t>, index: usize, depth: usize) -> Option<Written<'t>> {
        if depth > 6 {
            return None;
        }
        let (ty, scope) = wanted;
        let field = |name: &str| ty.child_by_field_name(name);
        let deeper = |ty: Node<'t>| self.handed_to((ty, scope), index, depth + 1);
        match ty.kind() {
            "type_annotation" | "type" | "parenthesized_type" | "nullable_type"
            | "optional_type" | "type_projection" | "not_nullable_type" => {
                named(ty).into_iter().find_map(deeper)
            }
            // `((box: Box) => void) | undefined`
            "union_type" => named(ty).into_iter().find_map(deeper),
            "function_type" => {
                let list = field("parameters")
                    .or_else(|| field("params"))
                    .or_else(|| field("parameter_types"))
                    .or_else(|| {
                        let mut children = named(ty).into_iter();
                        children.find(|child| {
                            matches!(
                                child.kind(),
                                "function_type_parameters" | "parameter_type_list"
                            )
                        })
                    })?;
                let mut part = *named(list).get(index)?;
                if matches!(self.lang, Lang::Js | Lang::Dart) {
                    if part.kind() == "normal_parameter_type" {
                        part = part.named_child(0)?;
                    }
                    let inner = part.child_by_field_name("type");
                    return Some((inner.or(Some(part).filter(is_type))?, scope));
                }
                let last = named(part).pop();
                let is_named = matches!(part.kind(), "tuple_type_item" | "parameter");
                Some((last.filter(|_| is_named).unwrap_or(part), scope))
            }
            "generic_type" | "generic_name" | "subscript" => {
                let given = self.type_arguments(ty);
                let name = self.text(ty).split(['<', '[']).next()?.trim();
                let name = name.rsplit('.').next()?;
                let place = match (self.lang, name) {
                    (Lang::Python, "Callable") => {
                        let list = self.within(given.first().copied()?);
                        return Some((*named(list).get(index)?, scope));
                    }
                    (Lang::CSharp, "Action") => index,
                    (Lang::CSharp, "Func") => Some(index).filter(|at| at + 1 < given.len())?,
                    (Lang::CSharp, "Predicate" | "Comparison" | "Converter") => 0,
                    (Lang::CSharp, "EventHandler") => index.checked_sub(1)?,
                    (
                        Lang::Java,
                        "UnaryOperator" | "BinaryOperator" | "Comparator" | "IntFunction",
                    ) => 0,
                    (Lang::Java, "Supplier" | "Callable") => return None,
                    (Lang::Java, name)
                        if ["Consumer", "Predicate", "Function"]
                            .iter()
                            .any(|end| name.ends_with(end)) =>
                    {
                        index
                    }
                    _ => return self.parameter_of_named(name, index, depth),
                };
                Some((*given.get(place)?, scope))
            }
            // Dart wraps a function type once more.
            _ if ty.kind().ends_with("identifier") || ty.kind() == "user_type" => {
                self.parameter_of_named(self.text(ty), index, depth)
            }
            _ => None,
        }
    }

    /// The list in `[Box, int]` where a type stands.
    fn within(&self, node: Node<'t>) -> Node<'t> {
        let mut node = node;
        while node.kind() != "list" {
            match node.named_child(0) {
                Some(inner) => node = inner,
                None => break,
            }
        }
        node
    }

    /// The same for `type Cb = (box: Box) => void` and `interface Cb { void
    /// on(Box box); }` of the file.
    fn parameter_of_named(&self, name: &str, index: usize, depth: usize) -> Option<Written<'t>> {
        if let Some([(_, ty, scope)]) = self.same.get(name).map(Vec::as_slice) {
            return self.handed_to((*ty, *scope), index, depth + 1);
        }
        if !matches!(self.lang, Lang::Java | Lang::Kotlin) {
            return None;
        }
        let methods = &self.types.get(name)?.methods;
        let method = methods.iter().next().filter(|_| methods.len() == 1)?;
        let functions = self.takers.get(&(name.to_string(), method.clone()))?;
        let [(function, scope)] = functions.as_slice() else {
            return None;
        };
        // One with a body is no such interface.
        if function.child_by_field_name("body").is_some() {
            return None;
        }
        Some(((*self.parameters_of(*function).get(index)?)?, *scope))
    }
}

/// How many parts of `list` stand before `part`, with those that are left out.
pub(super) fn commas_before(list: Node<'_>, part: Node<'_>) -> usize {
    let mut cursor = list.walk();
    let before = list.children(&mut cursor);
    let before = before.take_while(|other| other.start_byte() < part.start_byte());
    before.filter(|other| other.kind() == ",").count()
}
