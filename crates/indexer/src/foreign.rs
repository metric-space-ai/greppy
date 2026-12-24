//! The Rust crates that a project uses and does not have itself.

use std::collections::HashSet;
use std::path::Path;

use toml_edit::{DocumentMut, Item, TableLike};

/// See [`foreign_crates`].
#[derive(Debug, Default, Clone)]
pub struct ForeignCrates {
    /// `tokio_test`, as the source writes it.
    names: HashSet<String>,
    /// Names of files and directories, which may be modules.
    modules: HashSet<String>,
    /// Before the edition of 2018, `use wire::Packet;` begins at the crate.
    old_edition: bool,
}

impl ForeignCrates {
    /// Whether a path that begins with `name` leads out of the project. An
    /// import finds no module of that name beside such a crate.
    pub fn has(&self, name: &str, is_import: bool) -> bool {
        let certain = is_import && !self.old_edition;
        self.names.contains(name) && (certain || !self.modules.contains(name))
    }
}

/// What the manifests among `files` depend on and none of them is.
pub fn foreign_crates<'a>(root: &Path, files: impl Iterator<Item = &'a str>) -> ForeignCrates {
    let mut found = ForeignCrates::default();
    let mut own = HashSet::new();
    let crate_name = |name: &str| name.replace('-', "_");
    for file in files {
        if let Some(module) = file.strip_suffix(".rs") {
            let parts = module.split('/').map(str::to_string);
            found.modules.extend(parts);
        }
        if file != "Cargo.toml" && !file.ends_with("/Cargo.toml") {
            continue;
        }
        let text = std::fs::read_to_string(root.join(file)).unwrap_or_default();
        let Ok(manifest) = text.parse::<DocumentMut>() else {
            continue;
        };
        for table in ["package", "lib"] {
            let name = manifest.get(table).and_then(|table| table.get("name"));
            own.extend(name.and_then(Item::as_str).map(crate_name));
        }
        if let Some(package) = manifest.get("package") {
            let edition = package.get("edition");
            // An inherited one is of a workspace, which came with 2018.
            found.old_edition |= match edition {
                Some(edition) => edition.as_str() == Some("2015"),
                None => true,
            };
        }
        let mut tables: Vec<&dyn TableLike> = vec![manifest.as_table()];
        tables.extend(manifest.get("workspace").and_then(Item::as_table_like));
        if let Some(targets) = manifest.get("target").and_then(Item::as_table_like) {
            tables.extend(targets.iter().filter_map(|(_, of)| of.as_table_like()));
        }
        for table in tables {
            for kind in ["dependencies", "dev-dependencies", "build-dependencies"] {
                let of_kind = table.get(kind).and_then(Item::as_table_like);
                for (name, _) in of_kind.iter().flat_map(|of_kind| of_kind.iter()) {
                    found.names.insert(crate_name(name));
                }
            }
        }
    }
    found.names.retain(|name| !own.contains(name));
    found
}
