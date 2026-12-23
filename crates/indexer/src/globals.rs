//! The types of global values that another file declares: `reg.run()` after
//! `export const reg = new Box()` is a call of `Box.run`.

use super::{modules, resolution_language_family, visible, GraphIndex, NodeLite};

type Typed = Option<(String, String)>;

impl GraphIndex {
    /// The type of the value that `file` calls `name`.
    pub(super) fn value_named(&self, file: &str, name: &str) -> Typed {
        let own = self.by_qname(&format!("{file}::Variable::{name}"));
        let here = own.and_then(|own| self.type_of_value(own.id));
        // Here a name of another file has to be imported. That defines it as
        // well: `const { reg } = require("./a")`.
        if here.is_some() || self.modules.is_module(file) {
            return here.or_else(|| self.type_of_value(self.imported_value(file, name)??));
        }
        if own.is_some() {
            return None;
        }
        let name = self.visible.name_there(file, name);
        let folder = file.ends_with(".go").then(|| modules::folder(file));
        let family = resolution_language_family(file);
        let mut all = self.defs_named(&["Variable", "Field"], name);
        all.retain(|node| {
            let is_near = folder.is_none_or(|folder| modules::folder(&node.file_path) == folder);
            node.family == family && is_near && self.is_seen_as(file, node)
        });
        self.common_type(all.iter().map(|node| node.id))
    }

    /// Whether `file` can mean `value` by its bare name: a static field has to be
    /// imported, and in C the header of what declares it included.
    fn is_seen_as(&self, file: &str, value: &NodeLite) -> bool {
        if value.label == "Field" {
            let place = self.qname_for_id(value.id).and_then(|name| {
                let (owner, name) = name.rsplit_once("::")?;
                Some((owner.rsplit("::").next()?, name))
            });
            return place
                .is_some_and(|(owner, name)| self.visible.imports_member(file, owner, name));
        }
        !visible::is_c(file) || self.includes_header_of(file, &value.file_path)
    }

    /// The type of `reg` or, of a module `reg`, that of its value `step`, and
    /// whether it took the step.
    pub(super) fn value_and_step(
        &self,
        file: &str,
        name: &str,
        step: Option<&str>,
    ) -> (Typed, bool) {
        let Some(step) = step else {
            return (self.value_named(file, name), false);
        };
        if let Some(id) = self.member_of_module(file, name, step) {
            return (self.type_of_value(id), true);
        }
        match self.value_named(file, name) {
            None => (self.value_of_package(file, name, step), true),
            known => (known, false),
        }
    }

    /// `lexers.Registry` in Go, `reg.value` in Zig.
    pub(super) fn value_of_package(&self, file: &str, package: &str, name: &str) -> Typed {
        if self.modules.is_module(file) {
            return None;
        }
        let family = resolution_language_family(file);
        let mut all = self.defs_named(&["Variable"], name);
        all.retain(|node| node.family == family);
        let all = self.in_module(file, package, package, all);
        self.common_type(all.iter().map(|node| node.id))
    }

    /// Whether `file` imports `name` from the project, and it is no module.
    pub(super) fn is_imported_value(&self, file: &str, name: &str) -> bool {
        self.imported_value(file, name).is_some()
    }

    /// `REG` after `import static x.All.REG`.
    fn type_of_field(&self, id: i64) -> Typed {
        let file = &self
            .by_id
            .get(&id)
            .filter(|node| node.label == "Field")?
            .file_path;
        let (owner, name) = self.qname_for_id(id)?.rsplit_once("::")?;
        self.member_type(owner.rsplit("::").next()?, name, file)
    }

    /// The type of all of them.
    fn common_type(&self, ids: impl Iterator<Item = i64>) -> Typed {
        let mut found = None;
        for id in ids {
            let ty = self.type_of_value(id).or_else(|| self.type_of_field(id));
            match &found {
                None => found = Some(ty?),
                Some(before) if Some(before) == ty.as_ref() => {}
                _ => return None,
            }
        }
        found
    }
}
