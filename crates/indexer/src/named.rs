//! Uses that are written with their module; see `greppy_parser::qualified`.

use std::collections::HashSet;

use greppy_parser::qualified::BEFORE;
use greppy_parser::ExtractedEdge;

use super::{GraphIndex, Map, NodeLite};

/// The module that a definition stands in, where the language names it.
#[derive(Default)]
pub(super) struct Modules {
    of: Map<i64, u32>,
    names: Vec<String>,
    known: std::collections::HashMap<String, u32>,
    /// The last part of every name.
    ends: HashSet<String>,
}

impl Modules {
    pub(super) fn insert(&mut self, id: i64, module: &str) {
        let at = self.known.get(module).copied().unwrap_or_else(|| {
            let at = self.names.len() as u32;
            self.names.push(module.to_string());
            self.known.insert(module.to_string(), at);
            self.ends.insert(last(module).to_string());
            at
        });
        self.of.insert(id, at);
    }

    fn of(&self, id: i64) -> Option<&str> {
        self.names
            .get(*self.of.get(&id)? as usize)
            .map(|name| &**name)
    }
}

fn last(module: &str) -> &str {
    module.rsplit('.').next().unwrap_or(module)
}

/// 2 for the same module, 1 if one of the names is the end of the other: an
/// `App.Box` that is called `Box` within `App`.
fn fit(a: &str, b: &str) -> u8 {
    let ends = |long: &str, short: &str| {
        let rest = long.strip_suffix(short);
        rest.is_some_and(|rest| rest.ends_with('.'))
    };
    if a == b {
        2
    } else {
        u8::from(ends(a, b) || ends(b, a))
    }
}

impl GraphIndex {
    /// What `Box.area` is: nothing, if `Box` is no module of this project.
    /// `None` if that says nothing.
    pub(super) fn of_named_module(&self, edge: &ExtractedEdge) -> Option<Option<i64>> {
        let module = edge.properties.get(BEFORE)?.as_str()?;
        let file = &*edge.file_path;
        let is_c = super::resolution_language_family(file) == "c";
        let usage_labels = super::usage_labels(file);
        let (key, labels) = match &*edge.edge_type {
            // `Box::make` may as well name a class, which is looked up below.
            "CALLS" if is_c => ("callee_name", &["Function"][..]),
            "CALLS" => ("callee_name", &super::CALLABLE_LABELS[..]),
            _ => ("ref_name", &usage_labels[..]),
        };
        let name = edge.properties.get(key)?.as_str()?;
        let mut found = self.defs_named(labels, name);
        if found.is_empty() && !is_c && edge.edge_type == "CALLS" {
            found = self.defs_named(&super::CONSTRUCTABLE_LABELS, name);
        }
        // `shop::Box` is never the constructor `Box::Box` in `namespace shop`.
        found.retain(|node| !(is_c && node.label == "Method"));
        let fits = found
            .into_iter()
            .filter(NodeLite::seen_from(file))
            .map(|node| (self.fit_of(node, module), node));
        let fits: Vec<_> = fits.filter(|(fit, _)| *fit > 0).collect();
        let Some(most) = fits.iter().map(|(fit, _)| *fit).max() else {
            // A module of Haskell hands on what it imports, and `Box` of F# may
            // be a type.
            let only_own = [".ex", ".exs", ".php"]
                .iter()
                .any(|end| file.ends_with(end));
            let known = self.named_modules.ends.contains(last(module))
                || self.module_stems.contains(last(module))
                || !self.types_named(last(module), file).is_empty();
            return (only_own || !known && !is_c).then_some(None);
        };
        let best = fits.into_iter().filter(|(fit, _)| *fit == most);
        let best = super::visible::nearest(file, best.map(|(_, node)| node).collect());
        let one_file = best.iter().all(|node| node.file_path == best[0].file_path);
        let first = best
            .iter()
            .min_by_key(|node| self.place(node))
            .filter(|_| one_file);
        Some(first.map(|node| node.id))
    }

    /// `Box.area` of `namespace Box {}` or `const Box = {}` in JavaScript and
    /// TypeScript, in this file or where `Box` is imported from.
    pub(super) fn member_of_object(&self, file: &str, local: &str, name: &str) -> Option<i64> {
        let (from, object) = self.origin(file, local)?;
        let mut there = self.defs_named(&["Function", "Method"], name);
        there.retain(|node| {
            let own = self.named_modules.of(node.id);
            node.file_path == from && own.is_some_and(|own| fit(own, &object) > 0)
        });
        let first = there.iter().min_by_key(|node| self.place(node));
        first.map(|node| node.id)
    }

    fn fit_of(&self, node: &NodeLite, module: &str) -> u8 {
        let own = self.named_modules.of(node.id);
        let own = own.map_or(0, |own| fit(own, module));
        // GDScript's `preload("res://ui/box.gd")`.
        let path = node.file_path.rsplit_once('.').map_or("", |(path, _)| path);
        let by_path = node
            .file_path
            .ends_with(".gd")
            .then(|| path.replace('/', "."));
        own.max(by_path.map_or(0, |path| fit(&path, module)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_module_may_be_named_by_its_end() {
        assert_eq!(fit("App.Box", "App.Box"), 2);
        assert_eq!(fit("App.Box", "Box"), 1);
        assert_eq!(fit("Box", "App.Box"), 1);
        assert_eq!(fit("App.Box", "App.Other"), 0);
        assert_eq!(fit("App.BigBox", "Box"), 0);
    }
}
