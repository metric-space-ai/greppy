//! The type at the end of a way through Rust source, as
//! `greppy_parser` writes it for a receiver: `["App", "client()", "?",
//! "timeout"]`. The types of fields and results come from all files; those of
//! the standard library and of other crates are known by name, because what
//! they give is no type of the project unless they hold one.

use super::{ExtractedEdge, GraphIndex, NodeLite, CALLABLE_LABELS};

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Of {
    /// A type of the project and the file it is in.
    Own {
        name: String,
        file: String,
    },
    /// One of the standard library or of another crate, with what it holds.
    /// `""` is one whose name does not matter, `()` a tuple, `[]` a list.
    Foreign {
        name: String,
        args: Vec<Of>,
    },
    Unknown,
}

fn foreign(name: &str, args: Vec<Of>) -> Of {
    let name = name.to_string();
    Of::Foreign { name, args }
}

fn as_steps(way: &[String]) -> Vec<&str> {
    way.iter().map(String::as_str).collect()
}

fn plain() -> Of {
    foreign("", Vec::new())
}

/// Types that are read through: `Arc<Table>` is a `Table`.
const SEEN_THROUGH: &[&str] = &[
    "Box",
    "Arc",
    "Rc",
    "Pin",
    "Cow",
    "LazyLock",
    "Lazy",
    "LazyCell",
    "ManuallyDrop",
    "MutexGuard",
    "RwLockReadGuard",
    "RwLockWriteGuard",
    "Ref",
    "RefMut",
    "BoxFuture",
];

const LISTS: &[&str] = &[
    "[]",
    "Iter",
    "Iterator",
    "IntoIterator",
    "DoubleEndedIterator",
    "ExactSizeIterator",
    "IntoIter",
    "Vec",
    "VecDeque",
    "HashSet",
    "BTreeSet",
    "BinaryHeap",
    "IndexSet",
    "LinkedList",
    "SmallVec",
    "ArrayVec",
    "Peekable",
];

const MAPS: &[&str] = &[
    "HashMap",
    "BTreeMap",
    "IndexMap",
    "FxHashMap",
    "AHashMap",
    "DashMap",
];

const LOCKS: &[&str] = &[
    "Mutex",
    "RwLock",
    "RefCell",
    "Cell",
    "UnsafeCell",
    "OnceLock",
    "OnceCell",
    "Weak",
    "JoinHandle",
    "ScopedJoinHandle",
    "Receiver",
    "Sender",
    "SyncSender",
    "LocalKey",
    "Lock",
    "Entry",
    "PhantomData",
    "Reverse",
    "Wrapping",
    "AssertUnwindSafe",
    "LruCache",
    "ArcSwap",
    "Slab",
    "Option",
    "Result",
    "Poll",
    "ControlFlow",
];

/// Whether `name` says nothing without what it holds.
fn is_container(name: &str) -> bool {
    [LISTS, MAPS, LOCKS].iter().any(|all| all.contains(&name)) || name == "()"
}

/// Functions that give whatever their caller wants.
fn gives_anything(name: &str) -> bool {
    matches!(
        name,
        "take"
            | "replace"
            | "max"
            | "min"
            | "once"
            | "repeat"
            | "successors"
            | "from_fn"
            | "repeat_with"
            | "zip"
            | "block_on"
            | "spawn"
            | "scope"
            | "timeout"
            | "read_volatile"
            | "read_unaligned"
            | "catch_unwind"
            | "black_box"
            | "join_all"
            | "select"
            | "transmute"
            | "zeroed"
            | "identity"
            | "from_str"
            | "from_slice"
            | "from_reader"
            | "from_value"
            | "from_bytes"
    ) || takes_function(name)
}

/// Methods that do, those with a function as their argument among them.
fn takes_function(name: &str) -> bool {
    matches!(
        name,
        "into"
            | "try_into"
            | "parse"
            | "extract"
            | "json"
            | "deserialize"
            | "sum"
            | "product"
            | "fold"
            | "try_fold"
            | "call"
            | "call_once"
            | "downcast"
            | "downcast_ref"
            | "downcast_mut"
            | "query_row"
            | "query_map"
            | "with"
            | "install"
            | "map"
            | "and_then"
            | "filter_map"
            | "flat_map"
            | "find_map"
            | "map_or"
            | "map_or_else"
            | "map_while"
            | "scan"
            | "then"
            | "then_some"
    )
}

/// Methods that ask a function and give what they already have.
fn only_asks(name: &str) -> bool {
    matches!(
        name,
        "filter"
            | "skip_while"
            | "take_while"
            | "inspect"
            | "inspect_err"
            | "unwrap_or_else"
            | "or_else"
            | "map_err"
            | "with_context"
            | "find"
            | "max_by_key"
            | "min_by_key"
            | "max_by"
            | "min_by"
            | "rfind"
            | "split"
            | "splitn"
            | "trim_matches"
            | "trim_start_matches"
            | "trim_end_matches"
    )
}

fn is_primitive(name: &str) -> bool {
    matches!(
        name,
        "bool" | "char" | "str" | "u8" | "u16" | "u32" | "u64" | "u128" | "usize" | "i8" | "i16"
    ) || matches!(
        name,
        "i32" | "i64" | "i128" | "isize" | "f16" | "f32" | "f64" | "!"
    )
}

/// The parts of `text` between the commas that stand in no bracket.
fn parts(text: &str) -> Vec<&str> {
    let (mut depth, mut start, mut found) = (0i32, 0, Vec::new());
    let mut before = ' ';
    for (at, c) in text.char_indices() {
        match c {
            '<' | '(' | '[' | '{' => depth += 1,
            '>' if before == '-' => {}
            '>' | ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                found.push(text[start..at].trim());
                start = at + 1;
            }
            _ => {}
        }
        before = c;
    }
    found.push(text[start..].trim());
    found.retain(|part| !part.is_empty());
    found
}

const MAX_ALIASES: usize = 8;

thread_local! {
    /// How many `type A = B;` have led here.
    static ALIASES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What an alias stands for, by `look`, and nothing once too many have led to
/// each other: `type A = B; type B = A;`.
pub(super) fn behind_alias<T>(look: impl FnOnce() -> Option<T>) -> Option<T> {
    let depth = ALIASES.get();
    if depth >= MAX_ALIASES {
        return None;
    }
    ALIASES.set(depth + 1);
    let found = look();
    ALIASES.set(depth);
    found
}

/// How far up a trait asks for others.
const MAX_SUPERTRAITS: usize = 8;

impl GraphIndex {
    /// The method that a call means whose receiver has a `receiver_chain`.
    pub(super) fn rust_chain_method(
        &self,
        src_id: i64,
        edge: &ExtractedEdge,
        name: &str,
    ) -> Option<i64> {
        let (owner, file) = self.rust_chain_owner(src_id, edge)?;
        let Some(method) = self.resolve_receiver_method(&file, &owner, name) else {
            return self.rust_default(&edge.file_path, &file, &owner, name);
        };
        let of_trait = self.rust_trait_impl_methods.get(&method);
        let is_usable = of_trait.is_none_or(|of| self.sees_rust_trait(&edge.file_path, of));
        is_usable.then_some(method)
    }

    /// `host.greet()` with `impl Greets for Host {}`: what the trait does for all
    /// its types. `owner` is the type as `there` names it.
    pub(super) fn rust_default(
        &self,
        file: &str,
        there: &str,
        owner: &str,
        name: &str,
    ) -> Option<i64> {
        if !there.ends_with(".rs") {
            return None;
        }
        let ty = self.resolve_rust_type_path(there, owner)?;
        let own = self.qname_for_id(ty)?.rsplit("::").next()?;
        let mut found = None;
        for (of_trait, by) in self.rust_impls.get(own)? {
            if !self.sees_rust_trait(file, of_trait)
                || self.resolve_rust_type_path(by, own) != Some(ty)
            {
                continue;
            }
            let item = self.rust_trait_item(by, of_trait, name);
            if found.is_some() && item.is_some() && item != found {
                return None;
            }
            found = found.or(item);
        }
        found
    }

    /// What one of the traits declares that the type parameter before the name
    /// is bound to: `t.paint()` and `T::paint(&t)` with `T: Draw`.
    pub(super) fn of_rust_bounds(&self, edge: &ExtractedEdge) -> Option<i64> {
        let name = edge.properties.get("callee_name");
        let name = name.or_else(|| edge.properties.get("ref_name"))?.as_str()?;
        self.named_in_rust_bounds(edge, name)
    }

    fn named_in_rust_bounds(&self, edge: &ExtractedEdge, name: &str) -> Option<i64> {
        let bounds = edge.properties.get("receiver_bounds")?.as_array()?;
        let mut bounds = bounds.iter().filter_map(|of| of.as_str());
        bounds.find_map(|of| self.rust_trait_item(&edge.file_path, of, name))
    }

    /// `T::make(1).paint()`, where `make` returns `Self`.
    pub(super) fn made_by_rust_bounds(&self, edge: &ExtractedEdge) -> Option<i64> {
        let made = edge.properties.get("receiver_return_of")?.as_str()?;
        let (_, made) = made.strip_suffix("()")?.rsplit_once("::")?;
        let made = self
            .rust_return_types
            .get(&self.named_in_rust_bounds(edge, made)?)?;
        let is_self = super::rust_return_payload(made) == Some("Self");
        is_self.then(|| self.of_rust_bounds(edge)).flatten()
    }

    /// What `Make::EDGE`, `<Dot as Make>::EDGE` or, in a method of it,
    /// `Self::EDGE` names, if a trait declares it.
    pub(super) fn of_rust_trait_path(&self, src_id: i64, path: &str) -> Option<i64> {
        let (owner, name) = path.rsplit_once("::")?;
        let file = self.file_of(src_id)?;
        if owner == "Self" {
            let around = self.qname_for_id(src_id)?.rsplit("::").nth(1);
            let of_trait = self.rust_trait_impl_methods.get(&src_id);
            let mut owners = of_trait.map(String::as_str).into_iter().chain(around);
            return owners.find_map(|of| self.rust_trait_item(file, of, name));
        }
        let named = owner.strip_prefix('<').and_then(|of| of.strip_suffix('>'));
        let owner = named.map_or(owner, |of| of.rsplit(" as ").next().unwrap_or(of));
        let owner = owner.split('<').next()?.trim();
        self.rust_trait_item(file, owner, name)
            .or_else(|| self.rust_default(file, file, owner, name))
    }

    /// What the trait `owner`, as `file` names it, or one that it asks for
    /// declares as `name`.
    pub(super) fn rust_trait_item(&self, file: &str, owner: &str, name: &str) -> Option<i64> {
        self.rust_item_of_trait(file, owner, name, 0)
    }

    fn rust_item_of_trait(&self, file: &str, owner: &str, name: &str, depth: usize) -> Option<i64> {
        if owner.contains("::") || depth > MAX_SUPERTRAITS || !self.sees_rust_trait(file, owner) {
            return None;
        }
        let imported = || {
            let ids = self.import_aliases_by_file.get(file)?.get(owner)?;
            let mut traits = ids.iter().filter_map(|id| self.by_id.get(id));
            traits.find(|node| node.label == "Interface")
        };
        let only = || {
            let mut all = self.defs_named(&["Interface"], owner);
            all.retain(|node| node.file_path.ends_with(".rs"));
            let only = all.pop().filter(|_| all.is_empty())?;
            self.by_id.get(&only.id)
        };
        let there = self.by_qname(&format!("{file}::Interface::{owner}"));
        let there = there.or_else(imported).or_else(only)?;
        let there_file = &*there.file_path;
        if let Some(item) = self.by_qname(&format!("{there_file}::{owner}::{name}")) {
            let is_item = matches!(&*item.label, "Method" | "AssocConst" | "AssocType");
            return is_item.then_some(item.id);
        }
        let mut bases = self.type_facts.get(&there.id)?.bases.iter();
        bases.find_map(|base| self.rust_item_of_trait(there_file, base, name, depth + 1))
    }

    /// Whether a trait in sight has an `as_ref(self)`, which comes before the
    /// `as_ref(&self)` of `Option`.
    fn has_own_as_ref(&self, file: &str) -> bool {
        self.as_ref_receivers.iter().any(|(path, receiver)| {
            let name = path.rsplit("::").nth(1);
            let receiver = receiver.trim_start_matches("mut ").trim();
            let is_by_value = receiver == "self" || receiver.starts_with("self:");
            is_by_value && name.is_some_and(|name| self.sees_rust_trait(file, name))
        })
    }

    /// The methods of a trait can be called only where the trait is known.
    fn sees_rust_trait(&self, file: &str, name: &str) -> bool {
        let globs = self.import_globs_by_file.get(file);
        let paths = self.rust_imported_paths_by_file.get(file);
        let aliases = self.import_aliases_by_file.get(file);
        self.defs_named(&["Interface"], name).is_empty()
            || self
                .by_qname(&format!("{file}::Interface::{name}"))
                .is_some()
            || globs.is_some_and(|globs| !globs.is_empty())
            || aliases.is_some_and(|aliases| aliases.contains_key(name))
            || paths.is_some_and(|paths| {
                let end = format!("::{name}");
                paths.contains_key(name) || paths.values().any(|path| path.ends_with(&end))
            })
    }

    /// The type of the receiver of `edge` by the way to it, as the owner of a
    /// member and the file that says so. `std::…` is none of the project.
    pub(super) fn rust_chain_owner(
        &self,
        src_id: i64,
        edge: &ExtractedEdge,
    ) -> Option<(String, String)> {
        let way = edge.properties.get("receiver_chain")?.as_array()?;
        let way: Vec<&str> = way.iter().filter_map(|step| step.as_str()).collect();
        let key = (edge.file_path.clone(), format!(">{}", way.join(">")));
        let known = self.return_owner_memo.lock().ok();
        if let Some(known) = known.and_then(|memo| memo.get(&key).cloned()) {
            return known;
        }
        let owner = match self.rust_type_at(src_id, &edge.file_path, &way) {
            Of::Own { name, file } => Some((name, file)),
            // A trait may give all functions a method.
            Of::Foreign { name, .. } if name == "Fn" => None,
            Of::Foreign { name, .. } => Some((format!("std::{name}"), edge.file_path.clone())),
            Of::Unknown => None,
        };
        if let Ok(mut memo) = self.return_owner_memo.lock() {
            memo.insert(key, owner.clone());
        }
        owner
    }

    fn rust_type_at(&self, src_id: i64, file: &str, way: &[&str]) -> Of {
        let Some((start, steps)) = way.split_first() else {
            return Of::Unknown;
        };
        let mut of = if let Some(parts) = start.strip_prefix('\u{1f}') {
            let parts: Vec<Option<Vec<String>>> = serde_json::from_str(parts).unwrap_or_default();
            let part = |part: Option<Vec<String>>| match part {
                Some(way) => self.rust_type_at(src_id, file, &as_steps(&way)),
                None => Of::Unknown,
            };
            foreign("()", parts.into_iter().map(part).collect())
        } else if let Some(path) = start.strip_prefix("const ") {
            self.rust_constant(path, file)
        } else if let Some(path) = start.strip_prefix("variant ") {
            self.rust_variant(path, file)
        } else if let Some((at, path)) = start
            .strip_prefix("takes ")
            .and_then(|takes| takes.split_once(' '))
        {
            self.rust_taken_by_path(src_id, file, path, at)
        } else if let Some(path) = start.strip_suffix("()").filter(|path| !path.is_empty()) {
            self.rust_result(src_id, file, path)
        } else {
            self.rust_type(start, file, None)
        };
        for step in steps {
            if of == Of::Unknown && !step.starts_with('+') {
                return of;
            }
            of = match step.split_once('\u{1f}') {
                // `one.zip(other)` with the way to the other.
                Some((_, other)) => {
                    let other: Vec<String> = serde_json::from_str(other).unwrap_or_default();
                    let other = self.rust_type_at(src_id, file, &as_steps(&other));
                    let pair = [of, other].map(|of| self.rust_step(of, "*", file)).to_vec();
                    foreign("Iter", vec![foreign("()", pair)])
                }
                None => self.rust_step(of, step, file),
            };
        }
        of
    }

    /// The values in `Backend::Cpu(…)`, as a tuple.
    fn rust_variant(&self, path: &str, file: &str) -> Of {
        let Some((kind, name)) = path.rsplit_once("::") else {
            return Of::Unknown;
        };
        match self.rust_type(kind, file, None) {
            Of::Own { name: kind, file } => {
                let end = format!("::{kind}::{name}");
                let all = self.defs_named(&["EnumVariant"], name).into_iter();
                let mut its = all.filter(|node| {
                    let qname = self.qname_for_id(node.id);
                    node.file_path == file && qname.is_some_and(|qname| qname.ends_with(&end))
                });
                let its = its.next().and_then(|node| node.declared_type.as_ref());
                its.map_or(Of::Unknown, |ty| self.rust_type(ty, &file, None))
            }
            Of::Foreign { .. } => plain(),
            Of::Unknown => Of::Unknown,
        }
    }

    /// The type of `LIMITS` or `config::LIMITS`.
    fn rust_constant(&self, path: &str, file: &str) -> Of {
        let (first, name) = (path.split("::").next(), path.rsplit("::").next());
        let name = name.unwrap_or(path);
        let imported = self.import_aliases_by_file.get(file);
        let imported = imported.and_then(|names| names.get(name)).into_iter();
        let mut imported = imported.flatten().filter_map(|id| self.by_id.get(id));
        let first = first.and_then(|first| self.project_crates().get(first));
        let crate_dir = first.map_or(super::rust_crate_dir(file), String::as_str);
        let found = imported.find(|node| node.label == "Variable").or_else(|| {
            let all = self.defs_named(&["Variable"], name);
            let is_near = |node: &&&NodeLite| super::rust_crate_dir(&node.file_path) == crate_dir;
            let near: Vec<_> = all.iter().filter(is_near).collect();
            match near.as_slice() {
                [one] => Some(**one),
                _ => None,
            }
        });
        match found.and_then(|node| Some((node.declared_type.as_ref()?, &node.file_path))) {
            Some((ty, file)) => self.rust_type(ty, file, None),
            None => Of::Unknown,
        }
    }

    /// `text` as a type, where it stands in `file`.
    fn rust_type(&self, text: &str, file: &str, own: Option<&Of>) -> Of {
        let mut text = text.trim();
        loop {
            let before = text;
            for prefix in ["&", "mut ", "dyn ", "impl ", "*const ", "*mut ", "?"] {
                text = text.strip_prefix(prefix).unwrap_or(text).trim_start();
            }
            if text.starts_with('\'') {
                let end = text.find([' ', ',']).unwrap_or(text.len());
                text = text[end..].trim_start_matches([' ', '+', ',']);
            }
            if text == before {
                break;
            }
        }
        if let Some(inside) = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
            let all = parts(inside);
            return match (all.as_slice(), inside.contains(',')) {
                ([one], false) => self.rust_type(one, file, own),
                _ => {
                    let all = all.into_iter().map(|part| self.rust_type(part, file, own));
                    foreign("()", all.collect())
                }
            };
        }
        if let Some(inside) = text.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
            let element = inside.split(';').next().unwrap_or(inside);
            return foreign("[]", vec![self.rust_type(element, file, own)]);
        }
        if let Some(function) = self.rust_function_type(text, file, own) {
            return function;
        }
        let head = text.find(['<', '(', ' ', '+']).unwrap_or(text.len());
        let (path, rest) = text.split_at(head);
        let path = path.trim_end_matches(':');
        let is_path = path
            .chars()
            .all(|c| c.is_alphanumeric() || "_:".contains(c));
        if path.is_empty() || !is_path || matches!(path, "for" | "fn" | "_" | "extern" | "unsafe") {
            return Of::Unknown;
        }
        if path == "Self" {
            return own.cloned().unwrap_or(Of::Unknown);
        }
        // Of `Fn(A) -> B` nothing is known; of `A + Send` it is `A`.
        let mut args = Vec::new();
        if let Some(inside) = rest.strip_prefix('<') {
            let mut depth = 1;
            let mut before = ' ';
            let end = inside.char_indices().find(|(_, c)| {
                match c {
                    '<' => depth += 1,
                    '>' if before != '-' => depth -= 1,
                    _ => {}
                }
                before = *c;
                depth == 0
            });
            let Some((end, _)) = end else {
                return Of::Unknown;
            };
            if inside[end + 1..].starts_with("::") {
                return Of::Unknown;
            }
            for part in parts(&inside[..end]) {
                if part.starts_with('\'') || part.starts_with(|c: char| c.is_ascii_digit()) {
                    continue;
                }
                // `Iterator<Item = T>`
                let part = match part.split_once('=') {
                    Some((_, value)) if !value.starts_with('=') => value,
                    _ => part,
                };
                args.push(self.rust_type(part, file, own));
            }
        } else if rest.starts_with('(') {
            return Of::Unknown;
        }
        self.rust_named_type(path, args, file)
    }

    /// `Fn(&Item, usize) -> Row`: what it gets, and then what it gives.
    fn rust_function_type(&self, text: &str, file: &str, own: Option<&Of>) -> Option<Of> {
        let text = match text.strip_prefix("for<") {
            Some(text) => text.split_once('>')?.1.trim_start(),
            None => text,
        };
        let (name, rest) = text.split_once('(')?;
        if !matches!(name.trim(), "Fn" | "FnMut" | "FnOnce" | "fn") {
            return None;
        }
        let mut depth = 1;
        let (end, _) = rest.char_indices().find(|(_, c)| {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            depth == 0
        })?;
        let of = |part: &str| {
            // `fn(item: &Item)`
            let part = match part.split_once(": ") {
                Some((name, ty)) if name.chars().all(|c| c.is_alphanumeric() || c == '_') => ty,
                _ => part,
            };
            self.rust_type(part, file, own)
        };
        let mut all: Vec<Of> = parts(&rest[..end]).into_iter().map(of).collect();
        let gives = rest[end + 1..].trim_start().strip_prefix("->");
        all.push(gives.map_or_else(plain, |gives| self.rust_type(gives, file, own)));
        Some(foreign("Fn", all))
    }

    /// The type of the function that `id` takes at the place `at`.
    fn rust_taken(&self, id: Option<i64>, at: &str, own: Option<&Of>) -> Of {
        let taken = || {
            let id = id?;
            let takes: serde_json::Value = serde_json::from_str(self.rust_takes.get(&id)?).ok()?;
            let ty = takes.get(at)?.as_str()?;
            Some(self.rust_type(ty, self.file_of(id)?, own))
        };
        taken().unwrap_or(Of::Unknown)
    }

    /// What the parameter of a function gets that is given to a method:
    /// `*map(#1|0)`.
    fn rust_given(&self, of: Of, method: &str, place: &str, caller: &str) -> Of {
        let (is_asked, method) = match method.strip_prefix('*') {
            Some(method) => (true, method),
            None => (false, method),
        };
        let id = match &of {
            Of::Own { name, file } => self
                .resolve_receiver_method(file, name, method)
                .or_else(|| self.rust_default(caller, file, name, method)),
            Of::Foreign { name, .. } => self.rust_extension_method(name, method),
            Of::Unknown => None,
        };
        if id.is_none() && is_asked {
            return self.rust_step(of, "*", caller);
        }
        let place = place.trim_end_matches(')');
        let Some((at, parameter)) = place.split_once('|') else {
            return self.rust_taken(id, place, Some(&of));
        };
        let taken = self.rust_taken(id, at, Some(&of));
        self.rust_step(taken, &format!("|{parameter}"), caller)
    }

    fn rust_named_type(&self, path: &str, args: Vec<Of>, file: &str) -> Of {
        let path = path.trim_start_matches("::");
        let name = path.rsplit("::").next().unwrap_or(path);
        let of_node = |id: i64| {
            let node = self.by_id.get(&id)?;
            if node.label == "Type" {
                return Some(self.rust_aliased_type(id, args.clone()));
            }
            let name = self.qname_for_id(id)?.rsplit("::").next()?;
            Some(Of::Own {
                name: name.to_string(),
                file: node.file_path.clone(),
            })
        };
        let outside = |args: Vec<Of>| match name {
            _ if SEEN_THROUGH.contains(&name) || name == "Future" => {
                args.into_iter().next().unwrap_or(Of::Unknown)
            }
            _ => foreign(name, args),
        };
        if path != name {
            // `Kind::Owned { child }`: its fields are those of `Kind`.
            if let Some((kind, _)) = path.rsplit_once("::") {
                let simple = kind.rsplit("::").next().unwrap_or(kind);
                if simple.starts_with(|c: char| c.is_ascii_uppercase()) {
                    return self.rust_named_type(kind, Vec::new(), file);
                }
            }
            if self.is_foreign_rust_path(file, path) {
                return outside(args);
            }
            let found = self
                .resolve_rust_type_path(file, path)
                .or_else(|| self.resolve_rust_owner_in_project_crate(path));
            return match found.and_then(of_node) {
                Some(of) => of,
                None => self.rust_type_of_crate(path, args, file),
            };
        }
        if let Some(id) = self.resolve_bare_rust_type_name(file, name) {
            return of_node(id).unwrap_or(Of::Unknown);
        }
        let imported = self.import_aliases_by_file.get(file);
        let imported = imported.and_then(|names| names.get(name));
        let imported = imported.into_iter().flatten().copied();
        let here = |label: &str| self.by_qname(&format!("{file}::{label}::{name}"));
        let labels = ["Interface", "Type"];
        let local = labels.into_iter().filter_map(here).map(|node| node.id);
        for id in local.chain(imported) {
            let Some(node) = self.by_id.get(&id) else {
                continue;
            };
            match node.label.as_str() {
                "Interface" => return of_node(id).unwrap_or(Of::Unknown),
                "Type" => return self.rust_aliased_type(id, args),
                _ => {}
            }
        }
        let is_known = is_primitive(name)
            || matches!(name, "Iterator" | "IntoIterator" | "DoubleEndedIterator")
            || matches!(name, "Into" | "AsRef" | "AsMut" | "Borrow")
            || self.rust_std_type(file, name);
        if is_known {
            return outside(args);
        }
        self.rust_type_of_crate(name, args, file)
    }

    /// What `type Shared = Arc<Table>` stands for.
    fn rust_aliased_type(&self, id: i64, args: Vec<Of>) -> Of {
        let node = self.by_id.get(&id);
        if let Some((text, file)) =
            node.and_then(|node| Some((node.declared_type.as_ref()?, &node.file_path)))
        {
            let of = behind_alias(|| Some(self.rust_type(text, file, None)));
            return of.unwrap_or(Of::Unknown);
        }
        let bases = self.type_facts.get(&id).map(|facts| &facts.bases);
        let same = bases.and_then(|bases| bases.first());
        let (Some(same), Some(node)) = (same, node) else {
            return Of::Unknown;
        };
        // `type Result<T> = std::result::Result<T, Error>`
        let simple = same.rsplit("::").next().unwrap_or(same);
        if is_container(simple) || same.starts_with("std::") {
            return foreign(simple, args);
        }
        let own = self
            .qname_for_id(id)
            .and_then(|qname| qname.rsplit("::").next());
        match own == Some(simple) {
            true => Of::Unknown,
            false => behind_alias(|| Some(self.rust_named_type(same, args, &node.file_path)))
                .unwrap_or(Of::Unknown),
        }
    }

    /// The only type with the name in its crate: after `use super::*`, or
    /// behind a re-export.
    fn rust_type_of_crate(&self, path: &str, args: Vec<Of>, file: &str) -> Of {
        let (first, name) = (path.split("::").next(), path.rsplit("::").next());
        let known = first.and_then(|first| self.project_crates().get(first));
        let crate_dir = known.map_or(super::rust_crate_dir(file), String::as_str);
        let labels = ["Class", "Struct", "Enum", "Interface", "Type"];
        let mut same = self
            .defs_named(&labels, name.unwrap_or(path))
            .into_iter()
            .filter(|node| {
                node.file_path.ends_with(".rs")
                    && super::rust_crate_dir(&node.file_path) == crate_dir
            });
        let (Some(node), None) = (same.next(), same.next()) else {
            return Of::Unknown;
        };
        if node.label == "Type" {
            return self.rust_aliased_type(node.id, args);
        }
        Of::Own {
            name: name.unwrap_or(path).to_string(),
            file: node.file_path.clone(),
        }
    }

    /// `fs::read()` after `use std::fs`, `rusqlite::Connection`.
    fn is_foreign_rust_path(&self, file: &str, path: &str) -> bool {
        let first = path.split("::").next().unwrap_or(path);
        if matches!(first, "std" | "core" | "alloc") {
            return true;
        }
        if matches!(first, "crate" | "self" | "super" | "Self") {
            return false;
        }
        let imported = self.rust_imported_paths_by_file.get(file);
        if let Some(from) = imported.and_then(|names| names.get(first)) {
            let from = from.trim_start_matches("::");
            return from != path && from != first && self.is_foreign_rust_path(file, from)
                || (from == first && !self.is_rust_module_name(first));
        }
        let names = self.rust_namespaces_by_file.get(file);
        !names.is_some_and(|names| names.contains_key(first))
            && first.starts_with(|c: char| c.is_ascii_lowercase())
            && !self.is_rust_module_name(first)
    }

    /// Whether any file, folder, package or inline module has this name.
    fn is_rust_module_name(&self, name: &str) -> bool {
        self.rust_module_names
            .get_or_init(|| {
                let mut names = std::collections::HashSet::new();
                for file in self.known_files.iter().filter(|file| file.ends_with(".rs")) {
                    let parts = file.trim_end_matches(".rs").split('/');
                    names.extend(parts.map(|part| part.replace('-', "_")));
                }
                names.extend(self.project_crates().keys().cloned());
                for scope in self.rust_inline_scopes.values() {
                    names.extend(scope.module.split("::").map(str::to_string));
                }
                names
            })
            .contains(name)
    }

    /// What the function at `path` gives to a caller in `file`.
    fn rust_result(&self, src_id: i64, file: &str, path: &str) -> Of {
        let (owner, name) = path.rsplit_once("::").unwrap_or(("", path));
        let is_type = owner.rsplit("::").next().unwrap_or("");
        if is_type.starts_with(|c: char| c.is_ascii_uppercase()) {
            let of = self.rust_type(owner, file, None);
            return match of {
                Of::Own { .. } => self.rust_associated(of, name),
                Of::Foreign { ref name, .. } if is_container(name) => of,
                Of::Foreign { name: ty, .. } => match name {
                    "new" | "default" | "from" => foreign(&ty, Vec::new()),
                    _ if gives_anything(name) && name != "from_str" => Of::Unknown,
                    _ => plain(),
                },
                Of::Unknown => Of::Unknown,
            };
        }
        // `Kid(child)`
        if name.starts_with(|c: char| c.is_ascii_uppercase()) {
            return self.rust_type(path, file, None);
        }
        let found = self.resolve_rust_local_alias_path(src_id, path);
        if let Some(id) = found.or_else(|| self.rust_function_of_crate(path, file)) {
            let Some(node) = self.by_id.get(&id) else {
                return Of::Unknown;
            };
            if !CALLABLE_LABELS.contains(&node.label.as_str()) || node.label == "EnumVariant" {
                return Of::Unknown;
            }
            return self.rust_return_type(id, None);
        }
        let imported = self.rust_imported_paths_by_file.get(file);
        let imported = imported.and_then(|names| names.get(path));
        let full = imported.map_or(path, String::as_str);
        if full.contains("::") && self.is_foreign_rust_path(file, full) && !gives_anything(name) {
            return plain();
        }
        Of::Unknown
    }

    /// The type of the function that `run`, `shop::run` or `Shop::new` takes.
    fn rust_taken_by_path(&self, src_id: i64, file: &str, path: &str, at: &str) -> Of {
        let (owner, name) = path.rsplit_once("::").unwrap_or(("", path));
        let is_type = owner.rsplit("::").next().unwrap_or("");
        if is_type.starts_with(|c: char| c.is_ascii_uppercase()) {
            let of = self.rust_type(owner, file, None);
            let id = match &of {
                Of::Own { name: owner, file } => self.resolve_receiver_method(file, owner, name),
                _ => None,
            };
            return self.rust_taken(id, at, Some(&of));
        }
        let found = self.resolve_rust_local_alias_path(src_id, path);
        let found = found.or_else(|| self.rust_function_of_crate(path, file));
        self.rust_taken(found, at, None)
    }

    /// `greppy_parser::language_for_path` and `crate::spec::extract`, wherever
    /// in that crate it is.
    fn rust_function_of_crate(&self, path: &str, file: &str) -> Option<i64> {
        let (first, _) = path.split_once("::")?;
        let name = path.rsplit("::").next()?;
        let known = self.project_crates().get(first).map(String::as_str);
        let crate_dir = match known {
            Some(crate_dir) => crate_dir,
            None if self.is_foreign_rust_path(file, path) => return None,
            None => super::rust_crate_dir(file),
        };
        let mut found = self.defs_named(&["Function"], name).into_iter();
        let mut found = found
            .by_ref()
            .filter(|node| super::rust_crate_dir(&node.file_path) == crate_dir);
        let first = found.next()?;
        found.next().is_none().then_some(first.id)
    }

    /// `Shape::new()`, `Shape::Square(2)`
    fn rust_associated(&self, of: Of, name: &str) -> Of {
        let Of::Own { name: owner, file } = &of else {
            return Of::Unknown;
        };
        if let Some(id) = self.resolve_receiver_method(file, owner, name) {
            return self.rust_return_type(id, Some(&of));
        }
        match name {
            "default" | "from" => of,
            "try_from" | "from_str" => foreign("Result", vec![of]),
            // A variant.
            _ if name.starts_with(|c: char| c.is_ascii_uppercase()) => of,
            _ => Of::Unknown,
        }
    }

    fn rust_return_type(&self, id: i64, own: Option<&Of>) -> Of {
        let Some(file) = self.file_of(id) else {
            return Of::Unknown;
        };
        match self.rust_return_types.get(&id) {
            Some(text) => self.rust_type(text, file, own),
            None => foreign("()", Vec::new()),
        }
    }

    /// `caller` is the file in which the step is taken.
    fn rust_step(&self, of: Of, step: &str, caller: &str) -> Of {
        if let Some(around) = step.strip_prefix('+') {
            return foreign(around, vec![of]);
        }
        if let Some((method, place)) = step.split_once("(#") {
            return self.rust_given(of, method, place, caller);
        }
        match of {
            Of::Foreign { name, mut args } if name == "Fn" => match step.strip_prefix('|') {
                Some(at) if args.len() > 1 => {
                    args.pop();
                    let at = at.parse().ok().filter(|at| *at < args.len());
                    at.map_or(Of::Unknown, |at: usize| args.swap_remove(at))
                }
                None if step == "()" => args.pop().unwrap_or(Of::Unknown),
                None if matches!(step, "clone()" | "as_ref()" | "as_mut()") => {
                    Of::Foreign { name, args }
                }
                _ => Of::Unknown,
            },
            _ if step.starts_with('|') || step == "()" => Of::Unknown,
            Of::Own { .. } => self.rust_step_in_project(of, step),
            Of::Foreign { ref name, ref args } => {
                let outside = self.rust_step_outside(name.clone(), args.clone(), step, caller);
                // A trait of the project may give the type a method of its own.
                let method = step.split_once('(').map(|(method, _)| method);
                let own = method.and_then(|method| self.rust_extension_method(name, method));
                let own = own.filter(|id| {
                    let of_trait = self.rust_trait_impl_methods.get(id);
                    of_trait.is_some_and(|of| self.sees_rust_trait(caller, of))
                });
                match own {
                    None if method == Some("as_ref") && self.has_own_as_ref(caller) => Of::Unknown,
                    None => outside,
                    // `Option` has an `as_ref` too: either may be meant.
                    Some(_) if is_container(name) && !matches!(outside, Of::Unknown) => Of::Unknown,
                    Some(id) => self.rust_return_type(id, Some(&of)),
                }
            }
            Of::Unknown => Of::Unknown,
        }
    }

    fn rust_step_in_project(&self, of: Of, step: &str) -> Of {
        let Of::Own { name: owner, file } = &of else {
            return Of::Unknown;
        };
        let method = |name: &str| self.resolve_receiver_method(file, owner, name);
        if let Some((name, _)) = step.split_once('(') {
            if let Some(id) = method(name) {
                return self.rust_return_type(id, Some(&of));
            }
            return match name {
                "clone" | "to_owned" | "as_ref" | "as_mut" | "borrow" | "borrow_mut" | "by_ref"
                | "deref" | "into_iter" | "max" | "min" => of,
                "to_string" | "cmp" | "partial_cmp" | "eq" | "ne" | "fmt" | "hash" => plain(),
                _ => Of::Unknown,
            };
        }
        match step {
            // What `for` takes out of an iterator of the project.
            "*" => match method("next") {
                Some(id) => self.rust_step(self.rust_return_type(id, Some(&of)), "?", file),
                None => Of::Unknown,
            },
            "?" | "!" | "[]" | "[..]" => Of::Unknown,
            field => {
                let Some(id) = self.rust_field(file, owner, field) else {
                    return Of::Unknown;
                };
                let node = self.by_id.get(&id);
                match node.and_then(|node| Some((node.declared_type.as_ref()?, &node.file_path))) {
                    Some((text, file)) => self.rust_type(text, file, Some(&of)),
                    None => Of::Unknown,
                }
            }
        }
    }

    fn rust_step_outside(&self, name: String, args: Vec<Of>, step: &str, caller: &str) -> Of {
        // `collect()` has made `Result<Vec<_>, _>` of many results.
        if let ("Iter", [Of::Foreign { name: inner, args }]) = (name.as_str(), args.as_slice()) {
            let of_all = matches!(
                step.split('(').next(),
                Some("?" | "unwrap" | "expect" | "map_err" | "ok" | "context" | "with_context")
            );
            if of_all && matches!(inner.as_str(), "Result" | "Option") {
                let mut args = args.clone();
                if let Some(first) = args.first_mut() {
                    *first = foreign("Iter", vec![first.clone()]);
                }
                return self.rust_step_outside(inner.clone(), args, step, caller);
            }
        }
        let first = || args.first().cloned().unwrap_or(Of::Unknown);
        let second = || args.get(1).cloned().unwrap_or(Of::Unknown);
        let is_list = LISTS.contains(&name.as_str());
        let is_map = MAPS.contains(&name.as_str());
        let is_option = matches!(name.as_str(), "Option" | "Result" | "Lock");
        // `map` may give either.
        let may_be_option = is_option || name == "Iter";
        let entry = || foreign("()", vec![first(), second()]);
        // Whatever it does, there is nothing of the project in it.
        let is_outside = match args.is_empty() {
            true => !is_container(&name),
            false => args.iter().all(is_foreign_through),
        };
        let rest = |closure: bool, name: &str| match is_outside
            && !takes_function(name)
            && (!closure || only_asks(name))
        {
            true => plain(),
            false => Of::Unknown,
        };
        let Some((method, tail)) = step.split_once('(') else {
            return match step {
                "*" if is_list || is_option => first(),
                "*" if is_map => entry(),
                "?" if may_be_option => first(),
                "!" if name == "Result" => args.get(1).cloned().unwrap_or(Of::Unknown),
                "!" if name == "Lock" => plain(),
                "[]" if is_list => first(),
                "[]" if is_map => second(),
                "[..]" if is_list => foreign("[]", args),
                _ if name == "()" => match step.parse::<usize>() {
                    Ok(at) => args.get(at).cloned().unwrap_or(Of::Unknown),
                    Err(_) => Of::Unknown,
                },
                _ => rest(false, ""),
            };
        };
        // A method that a trait of the project gives to this type.
        if let Some(id) = self.rust_extension_method(&name, method) {
            let own = Of::Foreign { name, args };
            return self.rust_return_type(id, Some(&own));
        }
        let gives_first = matches!(
            (name.as_str(), method),
            ("AsRef", "as_ref") | ("AsMut", "as_mut") | ("Borrow", "borrow") | ("Into", "into")
        );
        if gives_first {
            return first();
        }
        if !is_container(&name) {
            return rest(tail.starts_with('|'), method);
        }
        let option = |of: Of| foreign("Option", vec![of]);
        let list = |of: Of| foreign("Iter", vec![of]);
        match method {
            "len" | "is_empty" | "contains" | "contains_key" | "count" | "any" | "all"
            | "position" | "rposition" | "is_some" | "is_none" | "is_ok" | "is_err" | "join"
            | "is_some_and" | "is_none_or" | "is_ok_and" | "is_err_and" | "to_string" | "cmp"
            | "partial_cmp" | "eq" | "ne" | "starts_with" | "ends_with" | "capacity"
            | "is_poisoned"
                if !(method == "join" && name.ends_with("JoinHandle")) =>
            {
                plain()
            }
            "clone" | "as_ref" | "as_mut" | "to_owned" | "by_ref" | "borrow" | "borrow_mut"
            | "deref" | "deref_mut"
                if !matches!(name.as_str(), "RefCell" | "Weak") =>
            {
                Of::Foreign { name, args }
            }
            "iter" | "iter_mut" | "into_iter" | "drain" | "extract_if" if is_map => list(entry()),
            "iter" | "iter_mut" | "into_iter" | "drain" if is_list || is_option => list(first()),
            _ if name == "Iter"
                && matches!(args.first(), Some(Of::Foreign { name, args }) if name == "()" && args.len() == 2)
                && matches!(
                    method,
                    "values" | "keys" | "entry" | "contains_key" | "get" | "get_mut"
                ) =>
            {
                // `pairs.into_iter().collect()` has become a map.
                let Some(Of::Foreign { args, .. }) = args.first().cloned() else {
                    return Of::Unknown;
                };
                self.rust_step_outside("HashMap".into(), args, step, caller)
            }
            "enumerate" if is_list => list(foreign("()", vec![plain(), first()])),
            "windows" | "chunks" | "chunks_exact" | "chunks_mut" | "split" | "rchunks"
            | "chunk_by" | "array_chunks" | "tuple_windows"
                if is_list =>
            {
                list(foreign("[]", args))
            }
            "partition" if is_list => foreign("()", vec![list(first()), list(first())]),
            "split_at" | "split_at_mut" if is_list => {
                foreign("()", vec![list(first()), list(first())])
            }
            "split_first" | "split_last" if is_list => {
                option(foreign("()", vec![first(), list(first())]))
            }
            "flatten" if is_list || is_option => match first() {
                Of::Foreign { name, args } if name != "()" => {
                    let inner = self.rust_step_outside(name, args, "*", caller);
                    foreign(if is_option { "Option" } else { "Iter" }, vec![inner])
                }
                _ => Of::Unknown,
            },
            "filter"
            | "skip"
            | "take"
            | "rev"
            | "step_by"
            | "chain"
            | "peekable"
            | "cloned"
            | "copied"
            | "collect"
            | "as_slice"
            | "as_mut_slice"
            | "to_vec"
            | "skip_while"
            | "take_while"
            | "inspect"
            | "fuse"
            | "sorted"
            | "sorted_by"
            | "sorted_by_key"
            | "into_boxed_slice"
            | "split_off"
            | "into_sorted_vec"
            | "difference"
            | "union"
            | "intersection"
            | "symmetric_difference"
            | "cycle"
            | "dedup"
            | "unique"
            | "into_vec"
            | "as_deref"
            | "as_deref_mut"
            | "or"
            | "or_else"
            | "xor"
                if name == "Iter" =>
            {
                Of::Foreign { name, args }
            }
            "filter"
            | "skip"
            | "take"
            | "rev"
            | "step_by"
            | "chain"
            | "peekable"
            | "cloned"
            | "copied"
            | "collect"
            | "as_slice"
            | "as_mut_slice"
            | "to_vec"
            | "skip_while"
            | "take_while"
            | "sorted"
            | "into_boxed_slice"
            | "split_off"
            | "into_sorted_vec"
            | "difference"
            | "union"
            | "intersection"
            | "symmetric_difference"
            | "into_vec"
                if is_list =>
            {
                list(first())
            }
            "next" | "next_back" | "peek" | "peek_mut" | "pop" | "pop_front" | "pop_back"
            | "front" | "back" | "front_mut" | "back_mut" | "first" | "last" | "first_mut"
            | "last_mut" | "get" | "get_mut" | "nth" | "find" | "max" | "min" | "max_by_key"
            | "min_by_key" | "max_by" | "min_by" | "reduce" | "next_if" | "pop_if"
                if is_list =>
            {
                option(first())
            }
            "remove" if name == "VecDeque" => option(first()),
            "remove" | "swap_remove" if matches!(name.as_str(), "Vec" | "Iter" | "SmallVec") => {
                first()
            }
            "unwrap" | "expect" | "unwrap_or" | "unwrap_or_else" | "unwrap_or_default"
            | "get_or_insert_with" | "get_or_insert" | "insert" | "unwrap_unchecked"
                if may_be_option =>
            {
                first()
            }
            "ok" => option(first()),
            "err" if name == "Result" => option(second()),
            "unwrap_err" | "expect_err" if name == "Result" => second(),
            "ok_or" | "ok_or_else" | "map_err" | "context" | "with_context" | "wrap_err"
                if may_be_option =>
            {
                foreign(
                    if name == "Lock" { "Lock" } else { "Result" },
                    vec![first()],
                )
            }
            "filter" | "cloned" | "copied" | "as_deref" | "as_deref_mut" | "or" | "or_else"
            | "xor" | "take" | "replace" | "inspect" | "inspect_err"
                if is_option =>
            {
                Of::Foreign { name, args }
            }
            "get" | "get_mut" | "remove" | "insert" | "get_or_insert_with" if is_map => {
                option(second())
            }
            "values" | "values_mut" | "into_values" if is_map => list(second()),
            "keys" | "into_keys" if is_map => list(first()),
            "range" | "range_mut" if is_map => list(entry()),
            "range" if is_list => list(first()),
            "get_key_value" | "remove_entry" | "first_key_value" | "last_key_value"
            | "pop_first" | "pop_last"
                if is_map =>
            {
                option(entry())
            }
            "pop_first" | "pop_last" if is_list => option(first()),
            "entry" if is_map => foreign("Entry", args),
            "or_default" | "or_insert" | "or_insert_with" | "or_insert_with_key"
                if name == "Entry" =>
            {
                second()
            }
            "and_modify" if name == "Entry" => Of::Foreign { name, args },
            "lock" | "read" | "write" | "try_lock" | "try_read" | "try_write"
                if matches!(name.as_str(), "Mutex" | "RwLock") =>
            {
                foreign("Lock", args)
            }
            "borrow" | "borrow_mut" | "get" | "take" | "replace" | "into_inner" | "get_mut"
                if matches!(name.as_str(), "RefCell" | "Cell" | "UnsafeCell") =>
            {
                first()
            }
            "into_inner" | "get_mut" if matches!(name.as_str(), "Mutex" | "RwLock") => {
                foreign("Lock", args)
            }
            "get" | "get_mut" | "into_inner" | "take"
                if matches!(name.as_str(), "OnceLock" | "OnceCell") =>
            {
                option(first())
            }
            "get_or_init" if matches!(name.as_str(), "OnceLock" | "OnceCell") => first(),
            "upgrade" if name == "Weak" => option(first()),
            "join" if name.ends_with("JoinHandle") => foreign("Result", vec![first(), plain()]),
            "recv" | "try_recv" | "recv_timeout" if name == "Receiver" => {
                foreign("Result", vec![first(), plain()])
            }
            "iter" | "try_iter" | "into_iter" if name == "Receiver" => list(first()),
            // Without a guard of its own in other crates.
            _ if name == "Lock" => self.rust_step(first(), step, caller),
            _ => rest(tail.starts_with('|'), method),
        }
    }

    /// `node.up()` after `impl Up for Node<'_>`: the method that a trait of
    /// the project gives to the type `owner` of another crate.
    pub(super) fn rust_extension_method(&self, owner: &str, name: &str) -> Option<i64> {
        if owner.is_empty() {
            return None;
        }
        let mut found = self
            .defs_named(&["Method"], name)
            .into_iter()
            .filter(|node| {
                self.rust_trait_impl_methods.contains_key(&node.id)
                    && self
                        .qname_for_id(node.id)
                        .is_some_and(|qname| qname.rsplit("::").nth(1) == Some(owner))
            });
        let first = found.next()?;
        found.next().is_none().then_some(first.id)
    }
}

/// Whether nothing of the project is in it, as far as it goes.
fn is_foreign_through(of: &Of) -> bool {
    match of {
        Of::Foreign { name, args } => {
            args.iter().all(is_foreign_through)
                && (!args.is_empty() || !is_container(name) || name == "()")
        }
        _ => false,
    }
}
