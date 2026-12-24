//! Types that hold others: what a list, a map, an `Optional` or a `Promise`
//! gives. Both this crate, within a file, and the indexer, across files, ask
//! here, so that `shop.items.first()` means the same in either place.
//!
//! A type is written `Box`, one with what it holds `[]{Box}`, `Map{[]{Box}}`.
//! Beside the names of members there are steps that no source can hold:
//!
//! - `[]`: what a loop over the value gives;
//! - `[1]`, `[k]`: what stands there;
//! - `{}`: the value of an entry, as `v` in `for k, v in boxes.items()`;
//! - `(0/2)`: the first of two parameters of a function given to `forEach`;
//! - `=[]`, `=#`: a list of the value, and the list with its numbers;
//! - `await`.

use crate::receivers::Lang;

/// The name of the type of one entry of a map.
pub(crate) const ENTRY: &str = "[=]";

/// The first type parameter of the type around.
pub(crate) const OPEN: &str = "$";

/// The type of the value whose method it is.
pub(crate) const SELF: &str = "Self";

/// Before the bound of a type parameter that nobody told.
pub const AT_LEAST: &str = "~";

/// A type as written, without its namespace. `arg` is its first type argument,
/// for a map the last.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub(crate) struct Ty {
    pub name: String,
    pub arg: Option<Box<Ty>>,
    /// The module before the name in Python and JavaScript: `shapes.Box`.
    pub of: Option<String>,
    /// All that is known is the bound of a type parameter: `~Base`. The value
    /// may have members that `Base` has not.
    pub at_least: bool,
}

impl Ty {
    pub fn plain(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    /// `name` with `arg` in it.
    pub fn with(name: &str, arg: Option<Box<Ty>>) -> Self {
        Self {
            arg,
            ..Self::plain(name)
        }
    }

    /// The name with the module, for those who look it up in other files.
    pub fn full(&self) -> String {
        let mark = if self.at_least { AT_LEAST } else { "" };
        // No other file knows what `{ box: Box }` of this one is.
        if self.name.starts_with("{}") {
            return format!("{mark}{{}}");
        }
        match &self.of {
            Some(module) => format!("{mark}{module}.{}", self.name),
            None => format!("{mark}{}", self.name),
        }
    }

    /// The full name and what it holds, where that may be of a project.
    pub fn written(&self) -> Option<String> {
        match self.arg.as_ref().and_then(|arg| arg.written()) {
            Some(arg) => Some(format!("{}{{{arg}}}", self.full())),
            None => is_project_name(&self.name).then(|| self.full()),
        }
    }

    fn read(text: &str) -> Self {
        if let Some(text) = text.strip_prefix(AT_LEAST) {
            return Self::read(text).into_bound();
        }
        match split(text) {
            (name, Some(arg)) => Self::with(name, Some(Box::new(Self::read(arg)))),
            (name, None) => Self::plain(name),
        }
    }

    /// A list of `element`.
    pub fn list(element: Ty) -> Self {
        Self::with("[]", Some(Box::new(element)))
    }

    pub fn element(&self) -> Option<Ty> {
        self.arg.as_deref().cloned()
    }

    pub fn is_map(&self) -> bool {
        self.name.contains("Map")
            || self.name.ends_with("Dictionary")
            || matches!(
                self.name.as_str(),
                "[:]"
                    | "dict"
                    | "Dict"
                    | "defaultdict"
                    | "OrderedDict"
                    | "Mapping"
                    | "MutableMapping"
                    | "Record"
                    | "map"
                    | "unordered_map"
            )
    }

    fn is_entry(&self) -> bool {
        matches!(&*self.name, ENTRY | "Entry" | "Map.Entry" | "KeyValuePair")
    }

    /// Whether what it is depends on the type that has it, as `T[]` of a
    /// `Page<T>` does. That `T` is `$`, and holds its bound.
    pub fn is_open(&self) -> bool {
        self.name == OPEN || self.arg.as_ref().is_some_and(|arg| arg.is_open())
    }

    /// Whether it says less within the type that has it than elsewhere.
    pub fn is_partly(&self) -> bool {
        self.at_least || self.is_open() || self.arg.as_ref().is_some_and(|arg| arg.is_partly())
    }

    /// `Box[]` for `$[]` of a `Page<Box>`.
    pub fn filled(self, with: Option<&Ty>) -> Option<Ty> {
        if self.name == OPEN {
            return match with {
                Some(with) if with.name != OPEN => Some(with.clone()),
                Some(_) => Some(self),
                None => self.element().map(Ty::into_bound),
            };
        }
        let arg = self.arg.and_then(|arg| arg.filled(with)).map(Box::new);
        Some(Ty { arg, ..self })
    }

    pub fn into_bound(self) -> Ty {
        Ty {
            at_least: true,
            ..self
        }
    }

    /// `Base[]` for the `T[]` of a `Page<T extends Base>`, within `Page`.
    pub fn bounded(self) -> Option<Ty> {
        if self.name == OPEN {
            return self.element();
        }
        let arg = self.arg.and_then(|arg| arg.bounded()).map(Box::new);
        Some(Ty { arg, ..self })
    }

    /// `Caught<Box>` for the `Caught<this>` that a `Box` gives.
    pub fn of_self(self, this: &Ty) -> Ty {
        const DEEPEST: usize = 6;
        if self.name == SELF {
            return this.clone();
        }
        let arg = self.arg.map(|arg| arg.of_self(this));
        let arg = arg.filter(|arg| arg.depth() < DEEPEST).map(Box::new);
        Ty { arg, ..self }
    }

    fn depth(&self) -> usize {
        self.arg.as_ref().map_or(0, |arg| 1 + arg.depth())
    }

    /// One that is waited for.
    pub fn is_awaited(&self) -> bool {
        matches!(
            &*self.name,
            "Promise"
                | "PromiseLike"
                | "Future"
                | "FutureOr"
                | "CompletableFuture"
                | "CompletionStage"
                | "Task"
                | "ValueTask"
                | "Awaitable"
                | "Coroutine"
                | "Deferred"
        )
    }
}

/// What a step gives.
pub(crate) enum Held {
    Type(Ty),
    /// Nothing that can be told, such as the key of a map.
    Nothing,
    /// No step that this module knows.
    Unknown,
}

/// Whether `step` is one of those that no source can hold, and takes something
/// out of what comes before it.
pub fn takes_out(step: &str) -> bool {
    step.starts_with(['[', '(']) || step == "{}"
}

/// `Map{Box}` as its name and what it holds.
pub fn split(ty: &str) -> (&str, Option<&str>) {
    let held = ty.split_once('{').filter(|(name, _)| !name.is_empty());
    let held = held.and_then(|(name, rest)| Some((name, rest.strip_suffix('}')?)));
    match held.filter(|(_, held)| !held.is_empty()) {
        Some((name, held)) => (name, Some(held)),
        None => (ty, None),
    }
}

/// `[]{Box}` for the `[]{$}` of a type that holds `Box`.
pub fn fill(ty: String, held: Option<&str>) -> Option<String> {
    if !ty.contains(OPEN) {
        return Some(ty);
    }
    Ty::read(&ty).filled(held.map(Ty::read).as_ref())?.written()
}

/// `Caught{Box}` for the `Caught{Self}` that a `Box` gives.
pub fn of_self(ty: String, this: &str) -> Option<String> {
    if !ty.contains(SELF) {
        return Some(ty);
    }
    Ty::read(&ty).of_self(&Ty::read(this)).written()
}

/// The type of `ty.step` in a file of the name `file`, where `ty` is none of
/// the project's own.
pub fn step_of(file: &str, ty: &str, step: &str) -> Option<String> {
    match step_in(Lang::of_file(file), &Ty::read(ty), step) {
        Held::Type(ty) => ty.written(),
        _ => None,
    }
}

pub(crate) fn step_in(lang: Lang, ty: &Ty, step: &str) -> Held {
    // Of a `T extends Boxes` its bound tells.
    if ty.name == OPEN {
        return match ty.element() {
            Some(bound) => step_in(lang, &bound.into_bound(), step),
            None => Held::Unknown,
        };
    }
    match step_of_known(lang, ty, step) {
        // What is in a list of at least `Base` is at least a `Base`.
        Held::Type(found) if ty.at_least => Held::Type(found.into_bound()),
        held => held,
    }
}

fn step_of_known(lang: Lang, ty: &Ty, step: &str) -> Held {
    match step {
        "=[]" => return Held::Type(Ty::list(ty.clone())),
        "=#" => {
            return ty
                .arg
                .clone()
                .map_or(Held::Nothing, |arg| Held::Type(Ty::with("[:]", Some(arg))))
        }
        "await" => {
            return match ty.is_awaited() {
                true => ty.element().map_or(Held::Nothing, Held::Type),
                false => Held::Type(ty.clone()),
            }
        }
        _ => {}
    }
    let Some(element) = ty.element() else {
        return Held::Unknown;
    };
    let entry = || Ty::with(ENTRY, ty.arg.clone());
    let list = || Held::Type(Ty::with("[]", ty.arg.clone()));
    let same = || Held::Type(ty.clone());
    if ty.is_entry() {
        return match step {
            "Value" | "value" | "getValue()" | "second" | "_2" | "[1]" | "{}" => {
                Held::Type(element)
            }
            "Key" | "key" | "getKey()" | "first" | "_1" | "[0]" => Held::Nothing,
            _ => Held::Unknown,
        };
    }
    if takes_out(step) {
        return match (step, ty.is_map()) {
            // `for (var entry in boxes) entry.Value.Area();`
            ("[]" | "(0/1)", true) if has_entries(lang) => Held::Type(entry()),
            ("(0/1)" | "(0/2)" | "(0/3)", true) if lang == Lang::Js => Held::Type(element),
            ("(1/2)", true) if lang != Lang::Js => Held::Type(element),
            // `for i := range boxes` counts, except over a channel.
            ("[]", _) if lang == Lang::Go => match &*ty.name {
                "chan" => Held::Type(element),
                _ => Held::Nothing,
            },
            ("[]", true) if lang == Lang::Js => Held::Type(entry()),
            ("[]", true) => Held::Nothing,
            (_, true) if step.starts_with('(') => Held::Nothing,
            ("{}", true) => Held::Type(element),
            // Go's `for i, box := range boxes`, and a list of entries.
            ("{}", false) if lang == Lang::Go => Held::Type(element),
            ("{}", false) if element.is_entry() => {
                element.element().map_or(Held::Nothing, Held::Type)
            }
            ("{}", false) => Held::Nothing,
            (_, false) if step.starts_with('(') && !step.starts_with("(0/") => Held::Nothing,
            _ => Held::Type(element),
        };
    }
    let (name, is_called) = match step.strip_suffix("()") {
        Some(name) => (name, true),
        None => (step, false),
    };
    if ty.is_map() {
        match name {
            // `boxes.a` with `boxes: Record<string, Box>`
            _ if lang == Lang::Js && !is_called && ty.name == "Record" => {
                return Held::Type(element)
            }
            "values" | "Values" => return list(),
            // `for (var entry : boxes.entrySet()) entry.getValue().area();`
            "entrySet" => return Held::Type(Ty::list(entry())),
            "entries" if lang == Lang::Js => return Held::Type(Ty::list(entry())),
            "items" | "entries" | "iteritems" => return same(),
            "find" | "begin" if lang == Lang::Cpp => return Held::Type(entry()),
            "keys" | "Keys" | "keySet" | "first" | "last" | "find" | "single" => {
                return Held::Nothing
            }
            _ => {}
        }
    }
    if !is_called {
        return match name {
            "first" | "last" | "head" | "single" | "firstOrNull" | "lastOrNull" | "min" | "max" => {
                Held::Type(element)
            }
            // Scala's `found.get.area()`
            "get" if lang == Lang::Scala => Held::Type(element),
            "tail" | "init" | "reversed" | "lazy" | "reverse" | "sorted" | "indexed" => same(),
            // `useRef<Box>()`, `ref(box)`, `Task<Box>`
            "current" | "value" | "Value" if ty.name.contains("Ref") || is_cell(&ty.name) => {
                Held::Type(element)
            }
            "Result" if ty.is_awaited() => Held::Type(element),
            _ => Held::Unknown,
        };
    }
    let optional = || Held::Type(Ty::with("Optional", ty.arg.clone()));
    match name {
        "value" | "value_or" if lang == Lang::Cpp && ty.name == "optional" => Held::Type(element),
        "get" if lang == Lang::Cpp && ty.name.ends_with("_ptr") => Held::Type(element),
        "get" if lang == Lang::Scala && ty.is_map() => {
            Held::Type(Ty::with("Option", ty.arg.clone()))
        }
        // Java's `Stream` answers with an `Optional`.
        "findFirst" | "findAny" if lang == Lang::Java => optional(),
        "max" | "min" | "reduce" if lang == Lang::Java => optional(),
        "peek" if ty.name.ends_with("Stream") => same(),
        "find" if lang == Lang::Scala => Held::Type(Ty::with("Option", ty.arg.clone())),
        "headOption" | "lastOption" => Held::Type(Ty::with("Option", ty.arg.clone())),
        "enumerated" | "withIndex" | "zipWithIndex" => Held::Type(Ty::with("[:]", ty.arg.clone())),
        "entries" if lang == Lang::Js => Held::Type(Ty::list(entry())),
        // `{ value, done }`
        "next" if lang == Lang::Js => Held::Unknown,
        "stream" | "parallelStream" => Held::Type(Ty::with("Stream", ty.arg.clone())),
        "filter" | "filterNot" | "sorted" | "sortedBy" | "sortedWith" | "sortedByDescending"
        | "toList" | "toMutableList" | "toArray" | "toSeq" | "toVector" | "reversed"
        | "reverse" | "slice" | "take" | "takeLast" | "takeWhile" | "drop" | "dropLast"
        | "dropWhile" | "distinct" | "distinctBy" | "asSequence" | "asIterable" | "iterator"
        | "listIterator" | "limit" | "skip" | "subList" | "shuffled" | "onEach" | "also"
        | "apply" | "Where" | "OrderBy" | "OrderByDescending" | "ThenBy" | "ThenByDescending"
        | "ToList" | "ToArray" | "ToHashSet" | "Distinct" | "Skip" | "Take" | "TakeWhile"
        | "SkipWhile" | "Concat" | "Union" | "Except" | "Intersect" | "Reverse"
        | "AsEnumerable" | "AsQueryable" | "select" | "reject" | "where" | "toSet" | "values"
        | "concat" | "toSorted" | "toReversed" | "splice" | "sort" | "sort_by" | "uniq"
        | "compact" | "copy" | "clone" | "prefix" | "suffix" => same(),
        "first" | "firstOrNull" | "last" | "lastOrNull" | "single" | "singleOrNull" | "get"
        | "getOrNull" | "getOrElse" | "getOrDefault" | "getOrPut" | "find" | "findLast" | "pop"
        | "popLast" | "shift" | "orElseThrow" | "orElse" | "orElseGet" | "orNull" | "First"
        | "FirstOrDefault" | "Single" | "SingleOrDefault" | "Last" | "LastOrDefault"
        | "ElementAt" | "GetValueOrDefault" | "Dequeue" | "Pop" | "Peek" | "at" | "detect"
        | "findFirst" | "firstWhere" | "lastWhere" | "singleWhere" | "elementAt"
        | "removeFirst" | "removeLast" | "removeAt" | "getFirst" | "getLast" | "front" | "back"
        | "top" | "next" | "poll" | "pollFirst" | "pollLast" | "peek" | "peekFirst"
        | "peekLast" | "computeIfAbsent" | "setdefault" | "maxBy" | "minBy" | "maxByOrNull"
        | "minByOrNull" | "MaxBy" | "MinBy" | "max_by" | "min_by" | "max" | "min" | "sample"
        | "random" | "randomElement" | "begin" | "getNow" => Held::Type(element),
        "join" if ty.is_awaited() => Held::Type(element),
        _ => Held::Unknown,
    }
}

/// Languages where a loop over a map gives entries.
fn has_entries(lang: Lang) -> bool {
    matches!(
        lang,
        Lang::CSharp | Lang::Kotlin | Lang::Cpp | Lang::Swift | Lang::Scala
    )
}

/// One value in a box.
fn is_cell(name: &str) -> bool {
    matches!(
        name,
        "Lazy"
            | "Nullable"
            | "StateFlow"
            | "MutableStateFlow"
            | "LiveData"
            | "MutableLiveData"
            | "State"
            | "MutableState"
            | "BehaviorSubject"
            | "Signal"
    )
}

/// A type that a project may define: no array, no primitive.
pub(crate) fn is_project_name(name: &str) -> bool {
    // `make(Box)().area()`
    !name.contains(['(', ' '])
        && !name.starts_with("{}")
        && !matches!(
            name,
            "[]" | "{}"
                | "[:]"
                | "chan"
                | ENTRY
                | "String"
                | "int"
                | "long"
                | "short"
                | "byte"
                | "char"
                | "bool"
                | "boolean"
                | "Boolean"
                | "Bool"
                | "Int"
                | "Integer"
                | "Long"
                | "Double"
                | "Float"
                | "float"
                | "double"
                | "number"
                | "void"
                | "Void"
                | "Unit"
                | "error"
                | "uint"
                | "size_t"
                | "None"
                | "null"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(file: &str, ty: &str, step: &str) -> String {
        step_of(file, ty, step).unwrap_or_default()
    }

    #[test]
    fn a_step_takes_out_what_is_in_there() {
        assert_eq!(step("a.ts", "[]{Box}", "[k]"), "Box");
        assert_eq!(step("a.ts", "Map{[]{Box}}", "get()"), "[]{Box}");
        assert_eq!(step("a.ts", "Record{Box}", "best"), "Box");
        assert_eq!(step("a.go", "chan{Box}", "[]"), "Box");
        // A loop over a list of Go counts, and one over a map gives keys.
        assert_eq!(step("a.go", "[]{Box}", "[]"), "");
        assert_eq!(step("a.py", "dict{Box}", "[]"), "");
        assert_eq!(step("a.java", "Box", "get()"), "");
    }

    #[test]
    fn what_a_type_is_given_fills_its_parameter() {
        let fill = |ty: &str, held| fill(ty.to_string(), held).unwrap_or_default();
        assert_eq!(fill("[]{$}", Some("Box")), "[]{Box}");
        assert_eq!(fill("Box", None), "Box");
        // With nothing given only the bound is known.
        assert_eq!(fill("${Base}", None), "~Base");
        assert_eq!(fill("${Base}", Some("Box")), "Box");
        assert_eq!(fill("$", None), "");
    }

    #[test]
    fn what_is_in_a_bound_is_a_bound() {
        assert_eq!(step("a.ts", "~Record{Box}", "[k]"), "~Box");
        assert_eq!(step("a.ts", "${Record{Box}}", "[k]"), "~Box");
        assert_eq!(step("a.ts", "$", "[k]"), "");
    }

    #[test]
    fn self_is_the_receiver() {
        let of_self = |ty: &str| of_self(ty.to_string(), "Box").unwrap_or_default();
        assert_eq!(of_self("Self"), "Box");
        assert_eq!(of_self("Caught{Self}"), "Caught{Box}");
        assert_eq!(of_self("Other"), "Other");
    }

    #[test]
    fn a_type_and_what_it_holds() {
        assert_eq!(split("Map{[]{Box}}"), ("Map", Some("[]{Box}")));
        assert_eq!(split("Box"), ("Box", None));
    }
}
