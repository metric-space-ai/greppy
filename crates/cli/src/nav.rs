//! Navigation commands and the pieces only they use.
//!
//! `lib.rs` had grown to 26,400 lines and 528 top-level functions, with these
//! five scattered between line 7,473 and line 16,736 — so every change to one
//! of them meant working by line number in a file nobody can hold in view. The
//! move is mechanical: no behaviour changes, and the child module still reaches
//! every private helper in `lib.rs` through `use super::*`.

use super::*;

const WHERE_INVENTORY_BUDGET: usize = 25;
const WHERE_INVENTORY_KIND: &str = "greppy.where-am-i.inventory.v1";
const WHERE_ENTRY_POINTS_KIND: &str = "greppy.where-am-i.entry-points.v1";
/// Fractal size law for the orientation block: the text level shows at most
/// this many entry points and prices the rest behind one expand id. A list
/// only one longer than the cap is shown whole — hiding a single path behind
/// a pack would cost more than it saves.
const WHERE_ENTRY_POINTS_SHOWN: usize = 5;

#[derive(Clone)]
struct WhereInventoryEntry {
    path: String,
    is_file: bool,
    files: Vec<greppy_store::FileState>,
    definitions: Vec<greppy_store::Node>,
    most_used: Vec<String>,
}

struct WhereInventory {
    entries: Vec<WhereInventoryEntry>,
    empty_files: usize,
}

fn where_is_definition(node: &greppy_store::Node) -> bool {
    !is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name)
        && !matches!(
            node.label.as_str(),
            "Import" | "Call" | "Parameter" | "Folder" | "Project"
        )
}

fn where_nodes_for_files(
    nodes: &[greppy_store::Node],
    files: &[greppy_store::FileState],
) -> Vec<greppy_store::Node> {
    let paths = files
        .iter()
        .map(|file| file.rel_path.as_str())
        .collect::<std::collections::HashSet<_>>();
    nodes
        .iter()
        .filter(|node| where_is_definition(node) && paths.contains(node.file_path.as_str()))
        .cloned()
        .collect()
}

fn where_is_hub_symbol(node: &greppy_store::Node) -> bool {
    if matches!(
        node.label.as_str(),
        "Field" | "Variable" | "Parameter" | "EnumVariant" | "AssocConst" | "Property"
    ) {
        return false;
    }
    let name = node.name.trim().to_ascii_lowercase();
    name.chars().count() > 1
        && !matches!(
            name.as_str(),
            "out" | "result" | "options" | "block" | "err" | "value"
        )
}

fn where_incoming_degrees(
    store: &greppy_store::Store,
    project: &str,
) -> Result<std::collections::HashMap<i64, usize>> {
    Ok(store.incoming_degrees(project)?)
}

fn where_most_used(
    root_path: &std::path::Path,
    incoming_degrees: &std::collections::HashMap<i64, usize>,
    definitions: &[greppy_store::Node],
) -> Vec<String> {
    let mut ranked = Vec::with_capacity(definitions.len());
    let mut sources = std::collections::HashMap::<String, Option<Vec<String>>>::new();
    for node in definitions.iter().filter(|node| where_is_hub_symbol(node)) {
        let lines = sources
            .entry(node.file_path.clone())
            .or_insert_with(|| nav_file_lines(root_path, &node.file_path));
        if nav_is_test(lines.as_ref(), node) {
            continue;
        }
        let degree = incoming_degrees.get(&node.id).copied().unwrap_or(0);
        if degree == 0 {
            continue;
        }
        ranked.push((
            degree,
            nav_short_name(node),
            node.file_path.clone(),
            node.start_line,
        ));
    }
    ranked.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.2.cmp(&right.2))
            .then_with(|| left.3.cmp(&right.3))
    });
    let mut names = Vec::new();
    for (_, name, _, _) in ranked {
        if !names.contains(&name) {
            names.push(name);
        }
        if names.len() == 3 {
            break;
        }
    }
    names
}

fn where_join_path(scope: &str, child: &str) -> String {
    if scope.is_empty() {
        child.to_string()
    } else {
        format!("{scope}/{child}")
    }
}

fn where_collapse_directory(mut path: String, files: &[greppy_store::FileState]) -> String {
    loop {
        let prefix = format!("{path}/");
        let mut directories = std::collections::BTreeSet::new();
        let mut direct_file = false;
        for file in files {
            let Some(rest) = file.rel_path.strip_prefix(&prefix) else {
                continue;
            };
            match rest.split_once('/') {
                Some((directory, _)) => {
                    directories.insert(directory.to_string());
                }
                None => direct_file = true,
            }
        }
        if direct_file || directories.len() != 1 {
            return path;
        }
        path.push('/');
        path.push_str(directories.first().expect("one directory"));
    }
}

fn where_inventory_entries(
    root_path: &std::path::Path,
    incoming_degrees: &std::collections::HashMap<i64, usize>,
    scope: &str,
    files: &[greppy_store::FileState],
    nodes: &[greppy_store::Node],
) -> Result<WhereInventory> {
    let prefix = if scope.is_empty() {
        String::new()
    } else {
        format!("{scope}/")
    };
    let mut direct_files =
        std::collections::BTreeMap::<String, Vec<greppy_store::FileState>>::new();
    let mut directories = std::collections::BTreeMap::<String, Vec<greppy_store::FileState>>::new();
    for file in files {
        let Some(rest) = file.rel_path.strip_prefix(&prefix) else {
            continue;
        };
        match rest.split_once('/') {
            Some((directory, _)) => directories
                .entry(where_join_path(scope, directory))
                .or_default()
                .push(file.clone()),
            None => direct_files
                .entry(file.rel_path.clone())
                .or_default()
                .push(file.clone()),
        }
    }

    let mut entries = Vec::new();
    for (path, entry_files) in direct_files {
        let definitions = where_nodes_for_files(nodes, &entry_files);
        let most_used = where_most_used(root_path, incoming_degrees, &definitions);
        entries.push(WhereInventoryEntry {
            path,
            is_file: true,
            files: entry_files,
            definitions,
            most_used,
        });
    }
    for (path, entry_files) in directories {
        let path = where_collapse_directory(path, &entry_files);
        let definitions = where_nodes_for_files(nodes, &entry_files);
        let most_used = where_most_used(root_path, incoming_degrees, &definitions);
        entries.push(WhereInventoryEntry {
            path,
            is_file: false,
            files: entry_files,
            definitions,
            most_used,
        });
    }
    let empty_files = entries
        .iter()
        .filter(|entry| entry.definitions.is_empty())
        .map(|entry| entry.files.len())
        .sum();
    entries.retain(|entry| !entry.definitions.is_empty());
    entries.sort_by(|left, right| {
        right
            .definitions
            .len()
            .cmp(&left.definitions.len())
            .then_with(|| right.files.len().cmp(&left.files.len()))
            .then_with(|| left.path.cmp(&right.path))
    });
    Ok(WhereInventory {
        entries,
        empty_files,
    })
}

fn where_count(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, byte) in digits.bytes().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(byte as char);
    }
    out
}

fn where_entry_display(entry: &WhereInventoryEntry) -> String {
    if entry.is_file {
        entry.path.clone()
    } else {
        format!("{}/", entry.path)
    }
}

fn where_inventory_metadata(
    path: &str,
    is_file: bool,
    page_offset: usize,
    files: &[greppy_store::FileState],
) -> serde_json::Value {
    serde_json::json!({
        "kind": WHERE_INVENTORY_KIND,
        "scope_path": path,
        "is_file": is_file,
        "page_offset": page_offset,
        "files": files.iter().map(|file| serde_json::json!({
            "path": file.rel_path,
            "sha256": file.sha256,
        })).collect::<Vec<_>>(),
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "keeps evidence-pack metadata explicit at the insertion boundary"
)]
fn insert_where_inventory_pack(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
    path: &str,
    is_file: bool,
    page_offset: usize,
    files: &[greppy_store::FileState],
    definitions: usize,
) -> Result<ExpandHandle> {
    let display = if is_file {
        path.to_string()
    } else {
        format!("{path}/")
    };
    let summary = serde_json::json!({
        "text": format!("{} definitions in {display}", definitions),
        "definitions": definitions,
        "files": files.len(),
        "content_hashes": files.iter().map(|file| serde_json::json!({
            "path": file.rel_path,
            "sha256": file.sha256,
        })).collect::<Vec<_>>(),
    });
    insert_expand_pack_best_effort(
        store,
        project,
        "where-am-i",
        &display,
        current_graph_generation_or_zero(store, root),
        summary,
        format!("inventory {display}\n"),
        Some(where_inventory_metadata(path, is_file, page_offset, files)),
    )
    .ok_or_else(|| Error::Invalid(format!("could not store inventory pack for {display}")))
}

fn where_entry_line(entry: &WhereInventoryEntry, id: &str, width: usize) -> String {
    let name = where_entry_display(entry);
    let file_word = if entry.files.len() == 1 {
        "file"
    } else {
        "files"
    };
    let def_word = if entry.definitions.len() == 1 {
        "def"
    } else {
        "defs"
    };
    let mut line = format!(
        "{name:<width$}  {} {file_word}  {} {def_word}",
        where_count(entry.files.len()),
        where_count(entry.definitions.len())
    );
    if !entry.most_used.is_empty() {
        line.push_str(" — ");
        line.push_str(&entry.most_used.join(", "));
    }
    line.push_str(" — greppy expand ");
    line.push_str(id);
    line
}

fn where_real_language(language: &str) -> bool {
    !language.is_empty()
        && language != "unknown"
        && language != "no file extension"
        && !language.starts_with("file extension .")
}

fn where_entry_points(nodes: &[greppy_store::Node]) -> Vec<String> {
    let mut files = nodes
        .iter()
        .filter(|node| where_is_definition(node) && node.name == "main")
        .map(|node| node.file_path.clone())
        .collect::<Vec<_>>();
    files.sort();
    files.dedup();
    files
}

/// Centrality key for the shown few: conventional launchers the toolchain
/// reaches from outside the graph (main.rs, build.rs, __main__.py) first,
/// then paths closest to the repo root, then alphabetical.
fn where_entry_point_rank(path: &str) -> (u8, usize, &str) {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    let stem = file_name.split('.').next().unwrap_or(file_name);
    let not_launcher = u8::from(!matches!(stem, "main" | "build" | "__main__"));
    (not_launcher, path.matches('/').count(), path)
}

fn where_central_entry_points(entry_points: &[String], cap: usize) -> Vec<String> {
    let mut ranked = entry_points.to_vec();
    ranked.sort_by(|left, right| where_entry_point_rank(left).cmp(&where_entry_point_rank(right)));
    ranked.truncate(cap);
    ranked
}

/// The remainder of the entry-points line: one expand pack listing every
/// entry point, stored through the same machinery as the inventory rows.
fn insert_where_entry_points_pack(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
    entry_points: &[String],
) -> Result<ExpandHandle> {
    let mut text = String::new();
    for path in entry_points {
        text.push_str(path);
        text.push('\n');
    }
    insert_expand_pack_best_effort(
        store,
        project,
        "where-am-i",
        "entry points",
        current_graph_generation_or_zero(store, root),
        serde_json::json!({
            "text": format!("{} entry points", where_count(entry_points.len())),
            "entry_points": entry_points.len(),
        }),
        text,
        Some(serde_json::json!({
            "kind": WHERE_ENTRY_POINTS_KIND,
            "entry_points": entry_points,
        })),
    )
    .ok_or_else(|| Error::Invalid("could not store entry-points pack".into()))
}

fn where_test_tree_root(path: &str) -> Option<String> {
    let mut parts = Vec::new();
    for part in path.split('/') {
        parts.push(part);
        if matches!(
            part.to_ascii_lowercase().as_str(),
            "test" | "tests" | "spec" | "specs" | "__tests__"
        ) {
            return Some(format!("{}/", parts.join("/")));
        }
    }
    None
}

fn where_test_roots(
    root_path: &std::path::Path,
    files: &[greppy_store::FileState],
    nodes: &[greppy_store::Node],
) -> Vec<String> {
    let mut roots = files
        .iter()
        .filter_map(|file| where_test_tree_root(&file.rel_path))
        .collect::<std::collections::BTreeSet<_>>();
    let mut sources = std::collections::HashMap::<String, Option<Vec<String>>>::new();
    let mut inline_attribute = false;
    let mut inline_other = false;
    for node in nodes.iter().filter(|node| where_is_definition(node)) {
        if where_test_tree_root(&node.file_path).is_some() {
            continue;
        }
        let lines = sources
            .entry(node.file_path.clone())
            .or_insert_with(|| nav_file_lines(root_path, &node.file_path));
        if !nav_is_test(lines.as_ref(), node) {
            continue;
        }
        let definition = node.start_line.max(1) as usize;
        let attributed = lines
            .as_ref()
            .and_then(|lines| lines.get(definition.saturating_sub(4)..definition.saturating_sub(1)))
            .into_iter()
            .flatten()
            .any(|line| {
                let line = line.trim();
                line.starts_with("#[test]")
                    || line.starts_with("#[tokio::test")
                    || line.starts_with("#[rstest")
                    || line.starts_with("#[test_case")
            });
        inline_attribute |= attributed;
        inline_other |= !attributed;
    }
    if inline_attribute {
        roots.insert("inline #[test] modules".into());
    }
    if inline_other {
        roots.insert("inline test definitions".into());
    }
    roots.into_iter().collect()
}

fn where_is_documentation_file(file: &greppy_store::FileState) -> bool {
    file.language == "markdown"
}

fn where_is_config_file(file: &greppy_store::FileState) -> bool {
    matches!(file.language.as_str(), "json" | "toml" | "yaml")
}

fn where_code_nodes(
    nodes: &[greppy_store::Node],
    files: &[greppy_store::FileState],
) -> Vec<greppy_store::Node> {
    let non_code_paths = files
        .iter()
        .filter(|file| where_is_documentation_file(file) || where_is_config_file(file))
        .map(|file| file.rel_path.as_str())
        .collect::<std::collections::HashSet<_>>();
    nodes
        .iter()
        .filter(|node| {
            where_is_definition(node) && !non_code_paths.contains(node.file_path.as_str())
        })
        .cloned()
        .collect()
}

pub(crate) fn dispatch_where_am_i(root: Option<&str>, json: bool) -> Result<i32> {
    let mut store = open_default_store_query_writer(root)?;
    maybe_reindex_stale(&mut store, root)?;
    let project = project_for(root)?;
    let root_path = resolve_root(root)?;
    let files = store.list_file_states(&project)?;
    let nodes = store.list_nodes(&project, "", "", 0, i64::MAX as usize)?;

    let documentation_paths = files
        .iter()
        .filter(|file| where_is_documentation_file(file))
        .map(|file| file.rel_path.as_str())
        .collect::<std::collections::HashSet<_>>();
    let config_paths = files
        .iter()
        .filter(|file| where_is_config_file(file))
        .map(|file| file.rel_path.as_str())
        .collect::<std::collections::HashSet<_>>();
    let code_nodes = where_code_nodes(&nodes, &files);
    let documentation_sections = nodes
        .iter()
        .filter(|node| {
            where_is_definition(node) && documentation_paths.contains(node.file_path.as_str())
        })
        .count();
    let config_keys = nodes
        .iter()
        .filter(|node| where_is_definition(node) && config_paths.contains(node.file_path.as_str()))
        .count();

    let mut language_counts = std::collections::BTreeMap::<String, usize>::new();
    for file in &files {
        if where_real_language(&file.language) {
            *language_counts.entry(file.language.clone()).or_default() += 1;
        }
    }
    let mut languages = language_counts.into_iter().collect::<Vec<_>>();
    languages.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    let language_text = languages
        .iter()
        .map(|(language, _)| language.as_str())
        .collect::<Vec<_>>()
        .join(", ");

    let incoming_degrees = where_incoming_degrees(&store, &project)?;
    let inventory =
        where_inventory_entries(&root_path, &incoming_degrees, "", &files, &code_nodes)?;
    let width = inventory
        .entries
        .iter()
        .map(where_entry_display)
        .map(|name| name.len())
        .max()
        .unwrap_or(0);
    let mut inventory_json = Vec::with_capacity(inventory.entries.len());
    let mut inventory_text = Vec::with_capacity(inventory.entries.len());
    for entry in &inventory.entries {
        let handle = insert_where_inventory_pack(
            &store,
            root,
            &project,
            &entry.path,
            entry.is_file,
            0,
            &entry.files,
            entry.definitions.len(),
        )?;
        inventory_text.push(where_entry_line(entry, &handle.id, width));
        inventory_json.push(serde_json::json!({
            "path": where_entry_display(entry),
            "files": entry.files.len(),
            "definitions": entry.definitions.len(),
            "most_used": entry.most_used,
            "expand_id": handle.id,
        }));
    }

    let entry_points = where_entry_points(&code_nodes);
    let test_roots = where_test_roots(&root_path, &files, &code_nodes);
    if json {
        let value = serde_json::json!({
            "schema_version": "greppy.where-am-i.v1",
            "root": root_path.to_string_lossy(),
            "census": {
                "files": files.len(),
                "definitions": code_nodes.len(),
                "further_files_without_definitions": inventory.empty_files,
                "documentation": {
                    "files": documentation_paths.len(),
                    "sections": documentation_sections,
                },
                "config": {
                    "files": config_paths.len(),
                    "keys": config_keys,
                },
            },
            "inventory": inventory_json,
            "languages": languages.iter().map(|(language, count)| serde_json::json!({
                "language": language,
                "files": count,
            })).collect::<Vec<_>>(),
            "orientation": {
                "entry_points": entry_points,
                "test_roots": test_roots,
            },
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&value)
                .map_err(|error| Error::Parse(format!("serialize where-am-i JSON: {error}")))?
        );
        return Ok(0);
    }

    if language_text.is_empty() {
        println!(
            "{} — {} files, {} definitions",
            root_path.display(),
            where_count(files.len()),
            where_count(code_nodes.len())
        );
    } else {
        println!(
            "{} — {}, {} files, {} definitions",
            root_path.display(),
            language_text,
            where_count(files.len()),
            where_count(code_nodes.len())
        );
    }

    if !inventory_text.is_empty()
        || inventory.empty_files > 0
        || !documentation_paths.is_empty()
        || !config_paths.is_empty()
    {
        println!();
    }
    for line in inventory_text {
        println!("{line}");
    }
    if inventory.empty_files > 0 {
        println!(
            "{} further {} hold no definitions",
            where_count(inventory.empty_files),
            if inventory.empty_files == 1 {
                "file"
            } else {
                "files"
            }
        );
    }
    let mut supplementary = Vec::new();
    if !documentation_paths.is_empty() {
        supplementary.push(format!(
            "docs: {} {}, {} {}",
            where_count(documentation_paths.len()),
            if documentation_paths.len() == 1 {
                "file"
            } else {
                "files"
            },
            where_count(documentation_sections),
            if documentation_sections == 1 {
                "section"
            } else {
                "sections"
            }
        ));
    }
    if !config_paths.is_empty() {
        supplementary.push(format!(
            "config: {} {}, {} {}",
            where_count(config_paths.len()),
            if config_paths.len() == 1 {
                "file"
            } else {
                "files"
            },
            where_count(config_keys),
            if config_keys == 1 { "key" } else { "keys" }
        ));
    }
    if !supplementary.is_empty() {
        println!("{}", supplementary.join(" · "));
    }

    if !entry_points.is_empty() || !test_roots.is_empty() {
        println!();
    }
    if !entry_points.is_empty() {
        if entry_points.len() <= WHERE_ENTRY_POINTS_SHOWN + 1 {
            println!("entry points: {}", entry_points.join(", "));
        } else {
            let shown = where_central_entry_points(&entry_points, WHERE_ENTRY_POINTS_SHOWN);
            let handle = insert_where_entry_points_pack(&store, root, &project, &entry_points)?;
            println!(
                "entry points: {} … {} more — greppy expand {}",
                shown.join(", "),
                where_count(entry_points.len() - shown.len()),
                handle.id
            );
        }
    }
    if !test_roots.is_empty() {
        // One phrasing for inline tests: the attribute spelling stands for
        // both, so the line never mixes granularities.
        let has_attribute = test_roots
            .iter()
            .any(|root| root.as_str() == "inline #[test] modules");
        let shown = test_roots
            .iter()
            .filter(|root| root.as_str() != "inline test definitions" || !has_attribute)
            .map(String::as_str)
            .collect::<Vec<_>>();
        println!("tests: {}", shown.join(", "));
    }
    Ok(0)
}

#[derive(Clone)]
struct WhereExpectedFile {
    path: String,
    sha256: String,
}

fn where_parse_inventory_metadata(
    value: &serde_json::Value,
) -> Option<(String, bool, usize, Vec<WhereExpectedFile>)> {
    if value.get("kind")?.as_str()? != WHERE_INVENTORY_KIND {
        return None;
    }
    let path = value.get("scope_path")?.as_str()?.to_string();
    let is_file = value.get("is_file")?.as_bool()?;
    let page_offset = value
        .get("page_offset")
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(0);
    let files = value
        .get("files")?
        .as_array()?
        .iter()
        .map(|file| {
            Some(WhereExpectedFile {
                path: file.get("path")?.as_str()?.to_string(),
                sha256: file.get("sha256")?.as_str()?.to_string(),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some((path, is_file, page_offset, files))
}

fn where_scope_states<'a>(
    states: &'a [greppy_store::FileState],
    scope: &str,
    is_file: bool,
) -> Vec<&'a greppy_store::FileState> {
    if is_file {
        states
            .iter()
            .filter(|file| file.rel_path == scope)
            .collect()
    } else {
        let prefix = format!("{scope}/");
        states
            .iter()
            .filter(|file| file.rel_path.starts_with(&prefix))
            .collect()
    }
}

fn where_live_inventory_files(
    states: &[greppy_store::FileState],
    scope: &str,
    is_file: bool,
    expected: &[WhereExpectedFile],
) -> Option<(String, Vec<greppy_store::FileState>)> {
    let exact = where_scope_states(states, scope, is_file);
    if exact.len() == expected.len()
        && expected.iter().all(|wanted| {
            exact
                .iter()
                .any(|live| live.rel_path == wanted.path && live.sha256 == wanted.sha256)
        })
    {
        return Some((scope.to_string(), exact.into_iter().cloned().collect()));
    }

    if is_file {
        let wanted = expected.first()?;
        let matches = states
            .iter()
            .filter(|live| live.sha256 == wanted.sha256)
            .collect::<Vec<_>>();
        if matches.len() == 1 {
            let live = matches[0].clone();
            return Some((live.rel_path.clone(), vec![live]));
        }
        return None;
    }

    let old_prefix = format!("{scope}/");
    let first = expected.first()?;
    let first_suffix = first.path.strip_prefix(&old_prefix)?;
    let mut candidate_scopes = states
        .iter()
        .filter(|live| live.sha256 == first.sha256 && live.rel_path.ends_with(first_suffix))
        .filter_map(|live| {
            live.rel_path
                .strip_suffix(first_suffix)
                .map(|prefix| prefix.trim_end_matches('/').to_string())
        })
        .collect::<Vec<_>>();
    candidate_scopes.sort();
    candidate_scopes.dedup();
    for candidate in candidate_scopes {
        let mut relocated = Vec::new();
        let mut complete = true;
        for wanted in expected {
            let Some(suffix) = wanted.path.strip_prefix(&old_prefix) else {
                complete = false;
                break;
            };
            let path = where_join_path(&candidate, suffix);
            let Some(live) = states
                .iter()
                .find(|live| live.rel_path == path && live.sha256 == wanted.sha256)
            else {
                complete = false;
                break;
            };
            relocated.push(live.clone());
        }
        if !complete {
            continue;
        }
        let scoped = where_scope_states(states, &candidate, false);
        if scoped.len() == relocated.len() {
            return Some((candidate, relocated));
        }
    }
    None
}

fn where_definition_rows(
    root_path: &std::path::Path,
    definitions: &[greppy_store::Node],
) -> (String, Vec<serde_json::Value>) {
    let mut rows = definitions.to_vec();
    rows.sort_by(|left, right| {
        left.file_path
            .cmp(&right.file_path)
            .then_with(|| left.start_line.cmp(&right.start_line))
            .then_with(|| nav_short_name(left).cmp(&nav_short_name(right)))
    });
    let mut text = String::new();
    let mut json_rows = Vec::new();
    let mut previous_file: Option<&str> = None;
    let mut sources = std::collections::HashMap::<String, Option<Vec<String>>>::new();
    for node in &rows {
        if previous_file.is_some_and(|file| file != node.file_path) {
            text.push('\n');
        }
        previous_file = Some(&node.file_path);
        let lines = sources
            .entry(node.file_path.clone())
            .or_insert_with(|| nav_file_lines(root_path, &node.file_path));
        let name = nav_short_name(node);
        let kind = nav_kind_word(lines.as_ref(), node);
        let test = nav_is_test(lines.as_ref(), node);
        text.push_str(&format!(
            "{}:{}  {}  {}{}\n",
            node.file_path,
            node.start_line.max(1),
            name,
            kind,
            if test { "  test" } else { "" }
        ));
        json_rows.push(serde_json::json!({
            "file": node.file_path,
            "line": node.start_line.max(1),
            "name": name,
            "kind": kind,
            "test": test,
        }));
    }
    (text, json_rows)
}

pub(crate) fn where_inventory_expand_payload(
    store: &greppy_store::Store,
    root: Option<&str>,
    project: &str,
    metadata: &serde_json::Value,
) -> Result<std::result::Result<(String, serde_json::Value), String>> {
    if metadata.get("kind").and_then(serde_json::Value::as_str) == Some(WHERE_ENTRY_POINTS_KIND) {
        let entry_points = metadata
            .get("entry_points")
            .and_then(serde_json::Value::as_array)
            .and_then(|paths| {
                paths
                    .iter()
                    .map(serde_json::Value::as_str)
                    .collect::<Option<Vec<_>>>()
            });
        let Some(entry_points) = entry_points else {
            return Ok(Err("expand: invalid where-am-i entry-points pack".into()));
        };
        let mut text = String::new();
        for path in &entry_points {
            text.push_str(path);
            text.push('\n');
        }
        return Ok(Ok((
            text,
            serde_json::json!({
                "kind": WHERE_ENTRY_POINTS_KIND,
                "total": entry_points.len(),
                "entry_points": entry_points,
            }),
        )));
    }
    let Some((stored_scope, is_file, page_offset, expected)) =
        where_parse_inventory_metadata(metadata)
    else {
        return Ok(Err("expand: invalid where-am-i inventory pack".into()));
    };
    let states = store.list_file_states(project)?;
    let Some((scope, files)) =
        where_live_inventory_files(&states, &stored_scope, is_file, &expected)
    else {
        return Ok(Err(
            "expand: inventory changed since this pack was created".into()
        ));
    };
    let root_path = resolve_root(root)?;
    let nodes = store.list_nodes(project, "", "", 0, i64::MAX as usize)?;
    let code_nodes = where_code_nodes(&nodes, &states);
    let mut definitions = where_nodes_for_files(&code_nodes, &files);
    definitions.sort_by(|left, right| {
        left.file_path
            .cmp(&right.file_path)
            .then_with(|| left.start_line.cmp(&right.start_line))
            .then_with(|| nav_short_name(left).cmp(&nav_short_name(right)))
    });

    if definitions.len() <= WHERE_INVENTORY_BUDGET {
        if definitions.is_empty() {
            return Ok(Ok((
                "no definitions\n".into(),
                serde_json::json!({"kind": WHERE_INVENTORY_KIND, "scope_path": scope, "total": 0, "rows": []}),
            )));
        }
        let (text, rows) = where_definition_rows(&root_path, &definitions);
        return Ok(Ok((
            text,
            serde_json::json!({
                "kind": WHERE_INVENTORY_KIND,
                "scope_path": scope,
                "total": definitions.len(),
                "rows": rows,
            }),
        )));
    }

    if is_file {
        let start = page_offset.min(definitions.len());
        let end = start
            .saturating_add(WHERE_INVENTORY_BUDGET)
            .min(definitions.len());
        let (mut text, rows) = where_definition_rows(&root_path, &definitions[start..end]);
        let mut next_id = serde_json::Value::Null;
        if end < definitions.len() {
            let handle = insert_where_inventory_pack(
                store,
                root,
                project,
                &scope,
                true,
                end,
                &files,
                definitions.len(),
            )?;
            text.push_str(&format!(
                "\n{} defs — greppy expand {}\n",
                where_count(definitions.len() - end),
                handle.id
            ));
            next_id = serde_json::json!(handle.id);
        }
        return Ok(Ok((
            text,
            serde_json::json!({
                "kind": WHERE_INVENTORY_KIND,
                "scope_path": scope,
                "total": definitions.len(),
                "offset": start,
                "shown": end - start,
                "rows": rows,
                "next_expand_id": next_id,
            }),
        )));
    }

    let incoming_degrees = where_incoming_degrees(store, project)?;
    let inventory =
        where_inventory_entries(&root_path, &incoming_degrees, &scope, &files, &code_nodes)?;
    let width = inventory
        .entries
        .iter()
        .map(where_entry_display)
        .map(|name| name.len())
        .max()
        .unwrap_or(0);
    let mut text = String::new();
    let mut children = Vec::new();
    for entry in &inventory.entries {
        let handle = insert_where_inventory_pack(
            store,
            root,
            project,
            &entry.path,
            entry.is_file,
            0,
            &entry.files,
            entry.definitions.len(),
        )?;
        text.push_str(&where_entry_line(entry, &handle.id, width));
        text.push('\n');
        children.push(serde_json::json!({
            "path": where_entry_display(entry),
            "files": entry.files.len(),
            "definitions": entry.definitions.len(),
            "most_used": entry.most_used,
            "expand_id": handle.id,
        }));
    }
    if inventory.empty_files > 0 {
        text.push_str(&format!(
            "{} further {} hold no definitions\n",
            where_count(inventory.empty_files),
            if inventory.empty_files == 1 {
                "file"
            } else {
                "files"
            }
        ));
    }
    Ok(Ok((
        text,
        serde_json::json!({
            "kind": WHERE_INVENTORY_KIND,
            "scope_path": scope,
            "total": definitions.len(),
            "children": children,
            "further_files_without_definitions": inventory.empty_files,
        }),
    )))
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors the stable impact CLI surface on the release branch"
)]
pub(crate) fn dispatch_impact(
    symbol: Option<&str>,
    paths: &[String],
    direction: &str,
    edge: Option<&str>,
    depth: usize,
    all: bool,
    json: bool,
    root: Option<&str>,
) -> Result<i32> {
    let path_filters = prepare_query_path_filters(root, "impact", symbol.unwrap_or(""), paths)?;
    let dir = match direction.to_ascii_lowercase().as_str() {
        "incoming" | "in" | "callers" => greppy_search::ReachDirection::Incoming,
        "outgoing" | "out" | "callees" => greppy_search::ReachDirection::Outgoing,
        other => {
            return Err(Error::Invalid(format!(
                "impact --direction must be 'incoming' or 'outgoing', got '{other}'"
            )));
        }
    };
    let direction_label = match dir {
        greppy_search::ReachDirection::Incoming => "incoming",
        greppy_search::ReachDirection::Outgoing => "outgoing",
    };
    let edge_upper = edge.map(|edge| edge.trim().to_ascii_uppercase());
    let edge_spec = impact_edge_spec(dir, edge_upper.as_deref());
    let mut store = open_default_store_query_writer(root)?;
    maybe_reindex_stale(&mut store, root)?;
    let project = project_for(root)?;
    let query_symbol = symbol.unwrap_or("");
    let mut graph_gate_extra = serde_json::json!({
        "symbol": query_symbol,
        "symbol_found": false,
        "scope": "transitive",
        "direction": direction_label,
        "max_hops": depth,
        "all": false,
    });
    insert_impact_edge_meta(&mut graph_gate_extra, &edge_spec);
    if let Some(code) = graph_stale_gate_for_edges(
        &store,
        root,
        &project,
        "impact",
        &edge_spec.edge_types,
        json,
        graph_gate_extra.clone(),
        "hits",
    )? {
        return Ok(code);
    }
    if let Some(code) = provider_policy_graph_gate_for_edges(
        &store,
        root,
        &project,
        "impact",
        &edge_spec.edge_types,
        json,
        graph_gate_extra,
        "hits",
    )? {
        return Ok(code);
    }
    let Some(start) = resolve_symbol_id(&store, symbol)? else {
        if json {
            impact_counts_json(
                &store,
                root,
                query_symbol,
                &project,
                false,
                0,
                0,
                false,
                ImpactJsonMeta {
                    direction: direction_label,
                    edge_type: edge_spec.mode,
                    edge_types: &edge_spec.edge_types,
                    max_hops: depth,
                    scope: "transitive",
                },
                Vec::new(),
            )?;
            return Ok(1);
        }
        return content_fallback(
            &store,
            root,
            symbol.unwrap_or(""),
            "impact",
            &QueryPathFilters::default(),
        );
    };
    // Aggregate over every same-name start node (e.g. a Class and its Impl) and
    // union the reach, keeping the minimum hop count. For default incoming
    // impact, each traversal follows all reference edge types at every BFS
    // layer so mixed paths are preserved. Generous internal limit; the PRINTED
    // rows are capped separately so the footer can report the true transitive
    // total.
    let starts = resolve_related_nodes(&store, symbol)?;
    let mut starts = if starts.is_empty() {
        vec![start]
    } else {
        starts
    };
    if let Some(code) = refuse_several(&store, symbol, &starts, json)? {
        return Ok(code);
    }
    // A trait-impl method is reached through every call of the trait method.
    if matches!(dir, greppy_search::ReachDirection::Incoming) {
        let dispatch = trait_dispatch_declarations(&store, &project, &starts)?;
        starts.extend(dispatch);
        starts.sort_unstable();
        starts.dedup();
    }
    let start_ids: std::collections::HashSet<i64> = starts.iter().copied().collect();
    let mut by_id: std::collections::HashMap<i64, greppy_search::ImpactNode> =
        std::collections::HashMap::new();
    for &sid in &starts {
        for n in greppy_search::impact_radius_any_edge_type(
            &store,
            sid,
            dir,
            &edge_spec.edge_types,
            depth,
            4096,
        )? {
            if start_ids.contains(&n.node.id) {
                continue; // a start node is not its own dependent
            }
            by_id
                .entry(n.node.id)
                .and_modify(|e| {
                    if n.hops < e.hops {
                        e.hops = n.hops;
                    }
                })
                .or_insert(n);
        }
    }
    let mut reached: Vec<greppy_search::ImpactNode> = by_id.into_values().collect();
    reached.sort_by(|a, b| a.hops.cmp(&b.hops).then_with(|| a.node.id.cmp(&b.node.id)));
    reached.retain(|n| path_filters.matches(&n.node.file_path));
    // "and the tests among it" — the reason to run impact before a change is
    // to learn which tests will speak up.
    let mut impact_tests = Vec::new();
    for step in &reached {
        if let Some(node) = store.get_node(step.node.id)? {
            if is_test_node(&node) {
                impact_tests.push(node_hit_json(&node));
            }
        }
    }
    if reached.is_empty() {
        if json {
            impact_counts_json(
                &store,
                root,
                query_symbol,
                &project,
                true,
                0,
                0,
                false,
                ImpactJsonMeta {
                    direction: direction_label,
                    edge_type: edge_spec.mode,
                    edge_types: &edge_spec.edge_types,
                    max_hops: depth,
                    scope: "transitive",
                },
                Vec::new(),
            )?;
            return Ok(0);
        }
        let what = match dir {
            greppy_search::ReachDirection::Incoming => "(nothing depends on it transitively)",
            greppy_search::ReachDirection::Outgoing => "(it reaches nothing transitively)",
        };
        println!("{what}");
        print_possible_caller_note(&store, dir, &starts, query_symbol)?;
        crate::possible::print_possible_impact(&store, dir, &starts, &[], query_symbol)?;
        return Ok(0);
    }
    let total = reached.len();
    // `--all` lifts the print cap so the full transitive set is inspectable
    // in one call (the footer's "T total" was previously unreachable — clap
    // rejected --all — forcing a 28-round reconcile, r061).
    let shown = total.min(cli_result_limit_unless_all(NAV_LIMIT, all));
    // Informative sampling (r071/r074/r075 forensics): when the print cap
    // truncates, the FIRST `shown` rows are the answer most agents run with —
    // so rank named definitions before `__file__` file anchors and product
    // code before tests, THEN by hop, instead of letting a wall of hop-2
    // test-file anchors crowd named callers out of the sample. Rank beats
    // hop deliberately: every printed row still carries its `hop N` label,
    // but a named hop-3 caller answers a blast-radius question while a
    // test-file anchor rarely does. Stable sort: ordering within a rank
    // class, the true total, the footer, and `--all` output are unchanged.
    if shown < total {
        reached.sort_by(|a, b| {
            (nav_sample_rank(&a.node.file_path, &a.node.name), a.hops)
                .cmp(&(nav_sample_rank(&b.node.file_path, &b.node.name), b.hops))
        });
    }
    let expand = if !all {
        let mut nodes = Vec::new();
        for n in &reached {
            if let Some(node) = store.get_node(n.node.id)? {
                nodes.push((n.hops, display_row_name(&n.node), node));
            }
        }
        let rows = nodes
            .iter()
            .map(|(hops, name, node)| ExpandEvidenceNode {
                title: format!("hop {hops} {name}"),
                node,
                site_lines: Vec::new(),
                extra_json: serde_json::json!({"hops": hops}),
            })
            .collect::<Vec<_>>();
        insert_nav_expand_pack(&store, root, &project, "impact", query_symbol, total, &rows)
    } else {
        None
    };
    if json {
        let hits = reached[..shown]
            .iter()
            .map(|n| {
                serde_json::json!({
                    "hops": n.hops,
                    "qualified_name": &n.node.qualified_name,
                    "label": &n.node.label,
                    "file": &n.node.file_path,
                    "line": n.node.start_line,
                    "file_path": &n.node.file_path,
                    "start_line": n.node.start_line,
                    "end_line": n.node.end_line,
                })
            })
            .collect();
        impact_counts_json_with_expand(
            &store,
            root,
            query_symbol,
            &project,
            true,
            total,
            shown,
            all,
            ImpactJsonMeta {
                direction: direction_label,
                edge_type: edge_spec.mode,
                edge_types: &edge_spec.edge_types,
                max_hops: depth,
                scope: "transitive",
            },
            hits,
            impact_tests,
            expand.as_ref(),
        )?;
        return Ok(0);
    }
    // Only the tree below prints purposes; the JSON answer above never loads
    // the summary model.
    prewarm_summary_daemon();
    // A flat list of hops throws away the one thing `impact` has that six
    // `who-calls` calls do not: which route leads where. At `hop 3 dispatch_edit`
    // nobody can tell whether the path runs through `data_set` or `data_delete`.
    // The walk below keeps the edge a node was discovered on, so the answer is
    // the tree it actually is.
    let repo_root = resolve_root(root)?;
    let mut children: std::collections::HashMap<i64, Vec<i64>> = Default::default();
    let mut nodes: std::collections::HashMap<i64, greppy_store::Node> = Default::default();
    let mut seen: std::collections::HashSet<i64> = starts.iter().copied().collect();
    // Breadth first, so a node attaches to the shallowest parent that reaches
    // it. Depth first would hand every shared node to whichever branch happened
    // to run first, and the tree would claim a route the code does not take.
    let mut frontier: std::collections::VecDeque<(i64, usize)> =
        starts.iter().map(|id| (*id, 0)).collect();
    let mut sources: std::collections::HashMap<String, Option<Vec<String>>> = Default::default();
    while let Some((id, hops)) = frontier.pop_front() {
        if hops >= depth {
            continue;
        }
        for edge_type in &edge_spec.edge_types {
            let steps = match dir {
                greppy_search::ReachDirection::Incoming => {
                    let mut edges = store.incoming_edges(id, Some(edge_type), 1024)?;
                    if *edge_type == "CALLS" {
                        edges.extend(greppy_search::calls_through_base_type(&store, id)?);
                    }
                    edges
                }
                greppy_search::ReachDirection::Outgoing => {
                    store.outgoing_edges(id, Some(edge_type), 1024)?
                }
            };
            for edge in steps {
                let next = match dir {
                    greppy_search::ReachDirection::Incoming => edge.source_id,
                    greppy_search::ReachDirection::Outgoing => edge.target_id,
                };
                let Some(mut node) = store.get_node(next)? else {
                    continue;
                };
                if !path_filters.matches(&node.file_path) {
                    continue;
                }
                if is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name) {
                    // What a file does outside of every definition, such as
                    // the tests in `test("adds", () => ..)`. Nothing calls it,
                    // and its imports alone say nothing.
                    let uses = matches!(dir, greppy_search::ReachDirection::Incoming)
                        && edge.edge_type != "IMPORTS";
                    if !uses || starts.contains(&next) {
                        continue;
                    }
                    let source = sources
                        .entry(node.file_path.clone())
                        .or_insert_with(|| nav_file_lines(&repo_root, &node.file_path));
                    let line = crate::member_rename::lines_of(&edge.properties)
                        .filter(|line| {
                            let source = source.as_ref();
                            !source.is_some_and(|source| is_in_import(source, *line))
                        })
                        .min();
                    let Some(line) = line else {
                        continue;
                    };
                    // Each with its own line: one test uses this, one that.
                    node.start_line = line as i64;
                    let steps = children.entry(id).or_default();
                    let known = steps
                        .iter()
                        .find(|step| **step < 0 && nodes[*step].file_path == node.file_path);
                    match known.and_then(|step| nodes.get_mut(step)) {
                        Some(known) => known.start_line = known.start_line.min(node.start_line),
                        None => {
                            let place = -1 - nodes.len() as i64;
                            steps.push(place);
                            nodes.insert(place, node);
                        }
                    }
                    continue;
                }
                // The edge is recorded even when the node was already reached on
                // another branch: that second route is real and the tree says so
                // with `(above)`. Only the expansion happens once.
                children.entry(id).or_default().push(next);
                nodes.insert(next, node);
                if seen.insert(next) {
                    frontier.push_back((next, hops + 1));
                }
            }
        }
    }
    if nodes.is_empty() {
        println!("nothing reached");
        return Ok(0);
    }
    // The queried symbol is not part of its own impact: the tree starts at what
    // it reaches, so the roots are the children of the start nodes.
    let roots: Vec<i64> = starts
        .iter()
        .filter_map(|id| children.get(id))
        .flatten()
        .copied()
        .collect();
    // The size law binds impact too: a reachable set of hundreds is an answer
    // that must arrive as a screen plus a true count, never as one 812-line
    // drop. `--all` is the flag that says "yes, really all of it".
    let mut budget = if all { usize::MAX } else { IMPACT_TREE_LIMIT };
    let mut omitted = 0usize;
    print_impact_tree(
        &repo_root,
        &children,
        &nodes,
        &roots,
        &mut sources,
        &mut std::collections::HashSet::new(),
        0,
        &mut budget,
        &mut omitted,
    );
    if omitted > 0 {
        println!("… {omitted} more reached — greppy impact {query_symbol} --all");
    }
    print_possible_caller_note(&store, dir, &starts, query_symbol)?;
    let mut ends: Vec<i64> = nodes.keys().copied().collect();
    ends.retain(|id| !children.contains_key(id));
    crate::possible::print_possible_impact(&store, dir, &starts, &ends, query_symbol)?;
    Ok(0)
}

/// Impact follows proven references only. Calls whose receiver type the
/// source does not reveal may also reach the symbol: say how many, and where
/// they are listed, instead of presenting the tree as the whole answer.
fn print_possible_caller_note(
    store: &greppy_store::Store,
    dir: greppy_search::ReachDirection,
    starts: &[i64],
    query_symbol: &str,
) -> Result<()> {
    if !matches!(dir, greppy_search::ReachDirection::Incoming) {
        return Ok(());
    }
    let possible = unresolved_option_receivers(store, starts, usize::MAX)?
        .into_iter()
        .filter(|item| {
            item.reasons
                .iter()
                .any(|reason| reason.ends_with("_unproven"))
        })
        .count();
    if possible > 0 {
        println!(
            "+ {possible} possible call sites whose receiver type is not proven — greppy who-calls {query_symbol}"
        );
    }
    Ok(())
}

/// One node per line, its children indented by the step. A node already printed
/// is repeated as a bare `(above)` row: cycles terminate without a depth limit,
/// and the CLI spine that every symbol in a repository reaches is written out
/// once instead of once per branch.
#[allow(clippy::too_many_arguments)]
pub(crate) fn print_impact_tree(
    repo_root: &std::path::Path,
    children: &std::collections::HashMap<i64, Vec<i64>>,
    nodes: &std::collections::HashMap<i64, greppy_store::Node>,
    ids: &[i64],
    sources: &mut std::collections::HashMap<String, Option<Vec<String>>>,
    printed: &mut std::collections::HashSet<i64>,
    depth: usize,
    budget: &mut usize,
    omitted: &mut usize,
) {
    let mut ids: Vec<i64> = ids.to_vec();
    ids.sort_by_key(|id| {
        nodes
            .get(id)
            .map(|n| (n.file_path.clone(), n.start_line, *id))
            .unwrap_or_default()
    });
    // One caller of two overloads, or a call that is also passed on.
    ids.dedup();
    for id in ids {
        let Some(node) = nodes.get(&id) else {
            continue;
        };
        if *budget == 0 {
            *omitted += 1;
            continue;
        }
        *budget -= 1;
        let indent = "  ".repeat(depth);
        let is_file = is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name);
        let name = match is_file {
            true => "<module>".to_string(),
            false => nav_short_name(node),
        };
        let address = format!("{}:{}", node.file_path, node.start_line.max(1));
        if !printed.insert(id) {
            println!("{indent}{address}  {name}  (above)");
            continue;
        }
        let lines = sources
            .entry(node.file_path.clone())
            .or_insert_with(|| nav_file_lines(repo_root, &node.file_path))
            .clone();
        if nav_is_test(lines.as_ref(), node) {
            // A test's name states what it checks; a sentence would restate it.
            println!("{indent}{address}  {name}  test");
        } else if is_file {
            println!("{indent}{address}  {name}");
        } else {
            match impact_node_sentence(repo_root, node) {
                Some(sentence) => println!("{indent}{address}  {name} — {sentence}"),
                None => println!("{indent}{address}  {name}"),
            }
        }
        if let Some(next) = children.get(&id) {
            print_impact_tree(
                repo_root,
                children,
                nodes,
                next,
                sources,
                printed,
                depth + 1,
                budget,
                omitted,
            );
        }
    }
}

/// The node's navigation hint, lowercased into the line. Without it the tree is
/// a map with no labels: the agent would have to ask what every name means.
pub(crate) fn impact_node_sentence(
    repo_root: &std::path::Path,
    node: &greppy_store::Node,
) -> Option<String> {
    let span = read_span_with_meta(
        repo_root,
        &node.file_path,
        node.start_line,
        node.end_line,
        CONTEXT_SPAN_CAP,
        false,
    )?;
    let sentence = summarize_definition_span(repo_root, &node.file_path, &span.text)?
        .into_iter()
        .next()?;
    let sentence = sentence.trim().to_string();
    if sentence.is_empty() {
        return None;
    }
    let sentence = sentence.trim_end_matches('.');
    let mut chars = sentence.chars();
    let first = chars.next()?.to_lowercase().to_string();
    Some(format!("{first}{}", chars.as_str()))
}

pub(crate) fn dispatch_briefs(
    symbols: &[String],
    paths: &[String],
    json: bool,
    root: Option<&str>,
) -> Result<i32> {
    if symbols.len() <= 1 {
        return dispatch_brief(symbols.first().map(String::as_str), paths, json, root);
    }

    if !json {
        let mut store = open_default_store_query_writer(root)?;
        maybe_reindex_stale(&mut store, root)?;
        let project = project_for(root)?;
        let mut missing = Vec::new();
        for symbol in symbols {
            let ids = resolve_related_nodes(&store, Some(symbol))?;
            if ids.is_empty() {
                missing.push(symbol.clone());
            } else {
                ensure_unambiguous_target(&store, symbol, &ids)?;
            }
        }
        if !missing.is_empty() {
            return Err(Error::Invalid(unknown_targets_message(
                &store, &project, &missing,
            )));
        }
        drop(store);
        let mut exit = 0;
        for (index, symbol) in symbols.iter().enumerate() {
            if index > 0 {
                println!();
            }
            println!("== {symbol} ==");
            exit = exit.max(dispatch_brief(Some(symbol), paths, false, root)?);
        }
        return Ok(exit);
    }

    let path_filters = prepare_query_path_filters(root, "brief", "", paths)?;
    let mut store = open_default_store_query_writer(root)?;
    maybe_reindex_stale(&mut store, root)?;
    let project = project_for(root)?;
    let gate_extra = serde_json::json!({
        "schema_version": BRIEF_JSON_SCHEMA_VERSION,
        "symbols": symbols,
    });
    if let Some(code) = graph_stale_gate(
        &store,
        root,
        &project,
        "brief",
        true,
        gate_extra.clone(),
        "results",
    )? {
        return Ok(code);
    }
    if let Some(code) =
        provider_policy_graph_gate(&store, root, &project, "brief", true, gate_extra, "results")?
    {
        return Ok(code);
    }

    // Match batched who-calls/callees: resolve the complete request before
    // printing, so a typo cannot hide inside an apparently complete batch.
    let mut resolved = Vec::with_capacity(symbols.len());
    let mut missing = Vec::new();
    for symbol in symbols {
        let ids = resolve_related_nodes(&store, Some(symbol))?;
        if ids.is_empty() {
            missing.push(symbol.clone());
        }
        resolved.push(ids);
    }
    if !missing.is_empty() {
        return Err(Error::Invalid(unknown_targets_message(
            &store, &project, &missing,
        )));
    }
    for (symbol, ids) in symbols.iter().zip(&resolved) {
        ensure_unambiguous_target(&store, symbol, ids)?;
    }

    prewarm_summary_daemon();
    let semantic_backend_unavailable = embedding_config_for_required_use(EmbeddingCliArgs {
        device: None,
        no_gpu: false,
    })
    .err()
    .filter(embedding_asset_missing_error)
    .map(|error| error.to_string());
    let root_path = resolve_root(root)?;
    let mut results = Vec::with_capacity(symbols.len());
    for (symbol, targets) in symbols.iter().zip(&resolved) {
        results.push(brief_json_value(
            &store,
            &project,
            symbol,
            targets,
            &root_path,
            BriefJsonContext {
                root,
                path_filters: &path_filters,
                semantic_backend_unavailable: semantic_backend_unavailable.as_deref(),
            },
        )?);
    }
    let output = serde_json::json!({
        "schema_version": "greppy.brief.batch.v1",
        "command": "brief",
        "status": "ok",
        "project": project,
        "symbols": symbols,
        "total_exact": results.len(),
        "results": results,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&output)
            .map_err(|error| Error::Invalid(format!("serialize brief batch JSON: {error}")))?
    );
    Ok(0)
}

pub(crate) fn dispatch_brief(
    symbol: Option<&str>,
    paths: &[String],
    json: bool,
    root: Option<&str>,
) -> Result<i32> {
    let query_symbol = symbol.unwrap_or("");
    let path_filters = prepare_query_path_filters(root, "brief", query_symbol, paths)?;
    let mut store = open_default_store_query_writer(root)?;
    maybe_reindex_stale(&mut store, root)?;
    let project = project_for(root)?;
    if let Some(code) = graph_stale_gate(
        &store,
        root,
        &project,
        "brief",
        json,
        serde_json::json!({"schema_version": BRIEF_JSON_SCHEMA_VERSION}),
        "definitions",
    )? {
        return Ok(code);
    }
    if let Some(code) = provider_policy_graph_gate(
        &store,
        root,
        &project,
        "brief",
        json,
        serde_json::json!({"schema_version": BRIEF_JSON_SCHEMA_VERSION}),
        "definitions",
    )? {
        return Ok(code);
    }
    let targets = resolve_exact_symbol_nodes(&store, symbol)?;
    if json {
        // `brief` is graph-first and must remain useful when EmbeddingGemma
        // cannot be resolved. Probe configuration only (never load the model)
        // and surface the degradation in the machine-readable payload.
        let semantic_backend_unavailable = embedding_config_for_required_use(EmbeddingCliArgs {
            device: None,
            no_gpu: false,
        })
        .err()
        .filter(embedding_asset_missing_error)
        .map(|error| error.to_string());
        if targets.is_empty() {
            let miss = symbol_miss_json(&store, &project, query_symbol);
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "schema_version": BRIEF_JSON_SCHEMA_VERSION,
                    "command": "brief",
                    "status": "not_found",
                    "project": project,
                    "query": query_symbol,
                    "semantic_backend": brief_semantic_backend_json(
                        semantic_backend_unavailable.as_deref()
                    ),
                    "suggestions": miss["suggestions"].clone(),
                    "next": miss["next"].clone(),
                    "definitions": [],
                    "callers": [],
                    "references": [],
                    "calls": [],
                    "expand_id": serde_json::Value::Null,
                }))
                .map_err(|e| Error::Invalid(format!("serialize brief JSON: {e}")))?
            );
            return Ok(1);
        }
        prewarm_summary_daemon();
        let root_path = resolve_root(root)?;
        return dispatch_brief_json(
            &store,
            &project,
            query_symbol,
            &targets,
            &root_path,
            BriefJsonContext {
                root,
                path_filters: &path_filters,
                semantic_backend_unavailable: semantic_backend_unavailable.as_deref(),
            },
        );
    }
    // Text mode: the body of the function, sketched. The failures are
    // exactly who-calls' failures, through the same helpers.
    let root_path = resolve_root(root)?;
    if let Some(symbol) = symbol {
        if let Some(code) =
            nav_refuse_non_callable(&store, &root_path, symbol, &targets, NavDirection::Outgoing)?
        {
            return Ok(code);
        }
        if let Some(code) = nav_refuse_ambiguous(&store, symbol, &targets)? {
            return Ok(code);
        }
    }
    if targets.is_empty() {
        nav_report_missing(&store, &project, query_symbol);
        return Ok(1);
    }
    let mut brief = BriefRender::new(&store, &root_path);
    let mut seen_def = std::collections::BTreeSet::new();
    let mut seen_span = std::collections::BTreeSet::new();
    let mut printed = 0usize;
    for id in overloads::without_parts(&store, &targets)? {
        let Some(node) = store.get_node(id)? else {
            continue;
        };
        if !path_filters.matches(&node.file_path) || !seen_def.insert(node.id) {
            continue;
        }
        if is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name) {
            continue;
        }
        // A name shared by a function and its field/variable briefs the
        // function; the field has no body and no interface to show.
        if !NavDirection::Outgoing.answerable(&node.label) {
            continue;
        }
        // Some extractors persist the same definition twice under one name
        // (a Scala `def` lands as a Function and a Method on one span); the
        // brief of a span is printed once.
        if !seen_span.insert((node.file_path.clone(), node.start_line)) {
            continue;
        }
        if printed > 0 {
            println!();
        }
        if printed == 0 {
            prewarm_summary_daemon();
        }
        printed += 1;
        brief.print_brief(&node);
        if !brief_is_function(&node) {
            continue;
        }
        let mut tail = Vec::new();
        if let Some(line) = brief.callers_line(&node)? {
            tail.push(line);
        }
        if let Some(line) =
            brief.expand_offer(root, &project, query_symbol, &node, &path_filters)?
        {
            tail.push(line);
        }
        if !tail.is_empty() {
            println!();
            for line in tail {
                println!("{line}");
            }
        }
    }
    if printed == 0 && !path_filters.is_empty() {
        println!(
            "(no brief results under path filter: {})",
            path_filters.shown()
        );
    }
    Ok(0)
}

/// Whether the node has a body to sketch. Structs, enums, traits and modules
/// have no body: their fields, variants and method signatures ARE the
/// interface, so brief prints the whole definition instead.
fn brief_is_function(node: &greppy_store::Node) -> bool {
    matches!(node.label.as_str(), "Function" | "Method")
}

/// A call site the parser can see: the function part exactly as written
/// (`Snapshot::read`, `parse_path`) and the line it starts on.
struct BriefCallSite {
    line: u32,
    text: String,
}

/// One arm of a `match`: the pattern reduced to its label and the line range
/// the arm spans, so calls inside it fold into the arm's sketch line.
struct BriefMatchArm {
    line: u32,
    label: String,
    end_line: u32,
}

/// A `match` the parser can see, with the scrutinee exactly as written.
struct BriefMatch {
    line: u32,
    scrutinee: String,
    arms: Vec<BriefMatchArm>,
}

/// Everything a sketch needs from parsing a Rust file once: the call sites
/// whose function is an identifier or a scoped path, and the `match`
/// statements with their arms. Method calls (`x.foo()`) and calls inside
/// macros are plumbing, not steps of the body, so they are not collected.
struct BriefRustOutline {
    calls: Vec<BriefCallSite>,
    matches: Vec<BriefMatch>,
}

/// Parse the file once and collect the call sites and matches. Returns None
/// when tree-sitter cannot parse the file; the sketch then falls back to the
/// graph's call edges alone.
fn brief_rust_outline(source: &str) -> Option<BriefRustOutline> {
    let tree = greppy_parser::parse(greppy_parser::Language::Rust, source.as_bytes()).ok()?;
    let bytes = source.as_bytes();
    let mut calls = Vec::new();
    let mut matches = Vec::new();
    let mut stack = vec![(tree.root_node(), false)];
    while let Some((node, in_macro)) = stack.pop() {
        let kind = node.kind();
        let child_in_macro = in_macro || kind == "macro_invocation";
        if kind == "call_expression" && !in_macro {
            let mut function = node.child_by_field_name("function");
            if let Some(f) = function {
                if f.kind() == "generic_function" {
                    function = f.child_by_field_name("function");
                }
            }
            if let Some(f) = function {
                if matches!(f.kind(), "identifier" | "scoped_identifier") {
                    if let Ok(text) = f.utf8_text(bytes) {
                        calls.push(BriefCallSite {
                            line: f.start_position().row as u32 + 1,
                            text: text.to_string(),
                        });
                    }
                }
            }
        } else if kind == "match_expression" && !in_macro {
            let scrutinee = node
                .child_by_field_name("value")
                .and_then(|value| value.utf8_text(bytes).ok())
                .map(brief_collapse_ws)
                .unwrap_or_default();
            let mut arms = Vec::new();
            if let Some(body) = node.child_by_field_name("body") {
                let mut cursor = body.walk();
                for arm in body.children(&mut cursor) {
                    if arm.kind() != "match_arm" {
                        continue;
                    }
                    let Some(pattern) = arm.child_by_field_name("pattern") else {
                        continue;
                    };
                    let Ok(text) = pattern.utf8_text(bytes) else {
                        continue;
                    };
                    arms.push(BriefMatchArm {
                        line: pattern.start_position().row as u32 + 1,
                        label: brief_arm_label(text),
                        end_line: arm.end_position().row as u32 + 1,
                    });
                }
            }
            matches.push(BriefMatch {
                line: node.start_position().row as u32 + 1,
                scrutinee,
                arms,
            });
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push((child, child_in_macro));
        }
    }
    calls.sort_by_key(|call| call.line);
    matches.sort_by_key(|m| m.line);
    Some(BriefRustOutline { calls, matches })
}

/// Whitespace-collapsed source text: a scrutinee or pattern broken across
/// lines still reads as one sketch line.
fn brief_collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The arm pattern reduced to its label: a string literal loses its quotes,
/// `_` reads as `else`, an or-pattern takes its first alternative, a tuple or
/// struct variant loses its fields, and a path keeps its last segment. A
/// pattern led by anything else (a slice, a literal, a reference) stands as
/// written. The label is orientation, not source — the source is one `read`
/// away.
fn brief_arm_label(pattern: &str) -> String {
    let collapsed = brief_collapse_ws(pattern);
    let first = collapsed.split('|').next().unwrap_or(&collapsed).trim();
    if first == "_" {
        return "else".to_string();
    }
    if let Some(rest) = first.strip_prefix('"') {
        let end = rest.find('"').unwrap_or(rest.len());
        return rest[..end].to_string();
    }
    if !first.chars().next().is_some_and(char::is_alphabetic) {
        return first.to_string();
    }
    let head = first.split(['(', '{']).next().unwrap_or(first).trim();
    head.rsplit("::").next().unwrap_or(head).trim().to_string()
}

/// One printed sketch line: a call, a `match`, or a match arm. `depth` is the
/// branch nesting — arms sit one level under their match — rendered as two
/// spaces per level.
struct BriefSketchLine {
    line: u32,
    depth: usize,
    text: String,
}

/// An outgoing CALLS edge of the briefed function, reduced to what the sketch
/// needs to resolve a parser call site to the real callee.
struct BriefEdge {
    line: u32,
    name: String,
    target_id: i64,
}

/// How the body's first line is recognised, by file extension. Brace
/// languages open the body with `{` at paren depth zero; Python opens it with
/// the trailing colon; for declaration-line languages (Ruby, Elixir, Haskell,
/// OCaml, Lua) the head is the declaration line itself.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BriefBodyOpen {
    Brace,
    Colon,
    Declaration,
}

fn brief_body_open_kind(file_path: &str) -> BriefBodyOpen {
    match file_path.rsplit('.').next().unwrap_or("") {
        "py" | "pyi" => BriefBodyOpen::Colon,
        "rb" | "ex" | "exs" | "hs" | "lhs" | "ml" | "mli" | "lua" | "jl" | "r" | "R" => {
            BriefBodyOpen::Declaration
        }
        _ => BriefBodyOpen::Brace,
    }
}

/// The block's address: `file:line` when the head is one line,
/// `file:start-end` otherwise — and exactly those file lines follow.
fn brief_address(file_path: &str, start: u32, end: u32) -> String {
    if end > start {
        format!("{file_path}:{start}-{end}")
    } else {
        format!("{file_path}:{start}")
    }
}

/// Renders one brief: the sentence, the verbatim head, the sketch, the
/// closing brace — and, for the pack, the same block for every function the
/// briefed one reaches. File lines, parsed outlines, callee hints and
/// owner-qualified resolutions are cached across the main brief and every
/// function of the expand pack.
struct BriefRender<'a> {
    store: &'a greppy_store::Store,
    root: &'a std::path::Path,
    file_lines: std::collections::HashMap<String, Option<Vec<String>>>,
    outlines: std::collections::HashMap<String, Option<BriefRustOutline>>,
    hints: std::collections::HashMap<i64, Option<String>>,
    resolutions: std::collections::HashMap<String, Vec<i64>>,
    /// Hints and generated sentences cost a daemon call each; the expand pack
    /// renders names only, so preparing it stays one bounded graph walk.
    with_hints: bool,
}

impl<'a> BriefRender<'a> {
    fn new(store: &'a greppy_store::Store, root: &'a std::path::Path) -> Self {
        BriefRender {
            store,
            root,
            file_lines: Default::default(),
            outlines: Default::default(),
            hints: Default::default(),
            resolutions: Default::default(),
            with_hints: true,
        }
    }

    fn lines(&mut self, file_path: &str) -> Option<&Vec<String>> {
        self.file_lines
            .entry(file_path.to_string())
            .or_insert_with(|| nav_file_lines(self.root, file_path))
            .as_ref()
    }

    fn outline(&mut self, file_path: &str) -> Option<&BriefRustOutline> {
        if !file_path.ends_with(".rs") {
            return None;
        }
        self.outlines
            .entry(file_path.to_string())
            .or_insert_with(|| {
                let source = source_text::read(&self.root.join(file_path)).ok()?;
                brief_rust_outline(&source)
            })
            .as_ref()
    }

    /// The callee's navigation hint, lowercased into the sketch line — the
    /// same sentence the impact tree puts beside its nodes. Only functions
    /// carry one: the purpose model reads a body, and a variant or field has
    /// none, so its "hint" would describe the wrong span.
    fn hint(&mut self, target_id: i64) -> Option<String> {
        if !self.with_hints {
            return None;
        }
        if let Some(hint) = self.hints.get(&target_id) {
            return hint.clone();
        }
        let hint = self
            .store
            .get_node(target_id)
            .ok()
            .flatten()
            .filter(brief_is_function)
            .and_then(|node| impact_node_sentence(self.root, &node));
        self.hints.insert(target_id, hint.clone());
        hint
    }

    /// `Snapshot::read`-style scoped calls the indexer did not resolve to an
    /// edge still name a real symbol: resolve `Owner::member` through the
    /// same resolver an agent's query would use.
    fn resolve_scoped(&mut self, text: &str) -> Vec<i64> {
        if let Some(ids) = self.resolutions.get(text) {
            return ids.clone();
        }
        let ids = resolve_symbol_nodes(self.store, Some(text)).unwrap_or_default();
        self.resolutions.insert(text.to_string(), ids.clone());
        ids
    }

    /// The sentence: the definition's own doc comment when there is one, the
    /// generated navigation hint otherwise. An authored sentence beats a
    /// generated one, and no sentence at all beats an invented one.
    fn sentence(&mut self, node: &greppy_store::Node, head_start: u32) -> Option<String> {
        if let Some(lines) = self.lines(&node.file_path) {
            let mut doc = Vec::new();
            let mut i = head_start as usize;
            while i >= 2 {
                let trimmed = lines[i - 2].trim();
                let text = if let Some(rest) = trimmed.strip_prefix("///") {
                    rest.trim()
                } else if trimmed.starts_with('#')
                    && !trimmed.starts_with("#[")
                    && !trimmed.starts_with("#!")
                {
                    trimmed.trim_start_matches('#').trim()
                } else {
                    break;
                };
                doc.push(text.to_string());
                i -= 1;
            }
            doc.reverse();
            let sentence = doc.join(" ");
            if !sentence.is_empty() {
                return Some(sentence);
            }
        }
        // The doc comment the parser attached (JSDoc, docstrings, block
        // comments), as written: a generated summary is only for code that
        // has none.
        if let Some(doc) = node
            .properties
            .get("doc_full")
            .and_then(|value| value.as_str())
            .map(|doc| doc.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|doc| !doc.is_empty())
        {
            return Some(doc);
        }
        if !self.with_hints {
            return None;
        }
        let span = read_span_with_meta(
            self.root,
            &node.file_path,
            node.start_line,
            node.end_line,
            CONTEXT_SPAN_CAP,
            false,
        )?;
        summarize_definition_span(self.root, &node.file_path, &span.text)?
            .into_iter()
            .map(|s| s.trim().to_string())
            .find(|s| !s.is_empty())
    }

    /// The first line of the head: the node's own line, extended upward over
    /// the attributes (`#[test]`, `#[derive]`, decorators) — they change
    /// behaviour and belong to the interface. Bracket counting upward keeps a
    /// multi-line attribute whole.
    fn head_start(&mut self, node: &greppy_store::Node) -> u32 {
        let start = node.start_line.max(1) as u32;
        let Some(lines) = self.lines(&node.file_path) else {
            return start;
        };
        let mut head = start;
        let mut balance = 0i32;
        let mut i = start as usize;
        while i >= 2 {
            let trimmed = lines[i - 2].trim();
            // A comment is never part of an attribute, whatever brackets its
            // prose holds (`/// … (aborted when …` / `/// … changes).`).
            if trimmed.starts_with("//")
                || trimmed.starts_with("/*")
                || trimmed.starts_with('*')
                || (trimmed.starts_with('#') && !trimmed.starts_with("#["))
            {
                break;
            }
            let opens = trimmed.matches(['(', '[']).count() as i32;
            let closes = trimmed.matches([')', ']']).count() as i32;
            balance += opens - closes;
            if balance < 0 {
                head = (i - 1) as u32;
                i -= 1;
                continue;
            }
            let attribute = trimmed.starts_with("#[")
                || (trimmed.starts_with('@')
                    && trimmed[1..].chars().next().is_some_and(char::is_alphabetic));
            if attribute {
                head = (i - 1) as u32;
                i -= 1;
                continue;
            }
            break;
        }
        head
    }

    /// The line the body opens on, and whether a closing brace closes it.
    fn body_open(&self, node: &greppy_store::Node) -> Option<(u32, bool)> {
        let start = node.start_line.max(1) as u32;
        let end = node.end_line.max(node.start_line) as u32;
        let kind = brief_body_open_kind(&node.file_path);
        if kind == BriefBodyOpen::Declaration {
            return (start < end).then_some((start, false));
        }
        let lines = nav_file_lines(self.root, &node.file_path)?;
        let mut depth = 0i32;
        for line_no in start..=end.min(lines.len() as u32) {
            let text = &lines[(line_no - 1) as usize];
            let chars: Vec<char> = text.chars().collect();
            let mut in_string = false;
            let mut escaped = false;
            let mut index = 0usize;
            let mut code_len = chars.len();
            while index < chars.len() {
                let c = chars[index];
                if in_string {
                    if escaped {
                        escaped = false;
                    } else if c == '\\' {
                        escaped = true;
                    } else if c == '"' {
                        in_string = false;
                    }
                } else {
                    match c {
                        '"' => in_string = true,
                        '/' if chars.get(index + 1) == Some(&'/') => {
                            code_len = index;
                            break;
                        }
                        '(' | '[' => depth += 1,
                        ')' | ']' => depth -= 1,
                        '{' if depth == 0 && kind == BriefBodyOpen::Brace => {
                            return Some((line_no, true));
                        }
                        ';' if depth == 0 => return None,
                        _ => {}
                    }
                }
                index += 1;
            }
            if kind == BriefBodyOpen::Colon && depth == 0 {
                let code: String = chars[..code_len].iter().collect();
                if code.trim_end().ends_with(':') {
                    return Some((line_no, false));
                }
            }
        }
        None
    }

    /// The outgoing CALLS edges of the function, as the sketch's resolution
    /// table. The edge's line locates one occurrence; the name resolves every
    /// occurrence of the same callee.
    fn edges_of(&self, node: &greppy_store::Node) -> Vec<BriefEdge> {
        let mut edges = Vec::new();
        for edge in self
            .store
            .outgoing_edges(node.id, Some("CALLS"), 1024)
            .unwrap_or_default()
        {
            let Ok(Some(target)) = self.store.get_node(edge.target_id) else {
                continue;
            };
            if is_synthetic_file_anchor(&target.label, &target.name, &target.qualified_name) {
                continue;
            }
            let line = edge
                .properties
                .get("line")
                .and_then(serde_json::Value::as_u64)
                .map(|line| line as u32)
                .unwrap_or(0);
            edges.push(BriefEdge {
                line,
                name: target.name.clone(),
                target_id: target.id,
            });
        }
        edges
    }

    /// Resolve one parser call site to the callee it names. Edge targets win
    /// (the graph resolved them); a scoped call the indexer could not resolve
    /// goes through owner-qualified name resolution. Anything else names a
    /// symbol outside this repository — there is nothing to follow, so the
    /// call gets no sketch line.
    fn resolve_call(&mut self, site: &BriefCallSite, edges: &[BriefEdge]) -> Option<(i64, String)> {
        let leaf = site.text.rsplit("::").next().unwrap_or(&site.text);
        let mut best: Option<(u32, i64)> = None;
        for edge in edges.iter().filter(|edge| edge.name == leaf) {
            let distance = edge.line.abs_diff(site.line);
            if best.is_none_or(|(bd, bid)| (distance, edge.target_id) < (bd, bid)) {
                best = Some((distance, edge.target_id));
            }
        }
        if let Some((_, id)) = best {
            let name = self
                .store
                .get_node(id)
                .ok()
                .flatten()
                .map(|node| nav_short_name(&node))
                .unwrap_or_else(|| leaf.to_string());
            return Some((id, name));
        }
        if site.text.contains("::") {
            if let Some(id) = self.resolve_scoped(&site.text).first().copied() {
                let name = self
                    .store
                    .get_node(id)
                    .ok()
                    .flatten()
                    .map(|node| nav_short_name(&node))
                    .unwrap_or_else(|| site.text.clone());
                return Some((id, name));
            }
        }
        None
    }

    /// The sketch: one line per call site or branch the parser can see, in
    /// source order. Calls inside a match arm fold into the arm's line as a
    /// name list; everything else is left out — a line is emitted only where
    /// there is something real to name.
    fn sketch(&mut self, node: &greppy_store::Node, head_end: u32) -> Vec<BriefSketchLine> {
        let end_line = node.end_line.max(node.start_line) as u32;
        let edges = self.edges_of(node);
        let mut items: Vec<(u32, u8, BriefSketchLine)> = Vec::new();
        let outline = self.outline(&node.file_path).map(|o| o.clone_refs());
        if let Some(outline) = outline {
            let in_body = |line: u32| line > head_end && line <= end_line;
            // Arm ranges, for folding calls and nesting matches.
            let mut arm_ranges: Vec<(u32, u32, usize, usize)> = Vec::new(); // (start, end, match idx, arm idx)
            for (mi, m) in outline.matches.iter().enumerate() {
                if !in_body(m.line) {
                    continue;
                }
                for (ai, arm) in m.arms.iter().enumerate() {
                    arm_ranges.push((arm.line, arm.end_line, mi, ai));
                }
            }
            let containing_arm = |line: u32| -> Option<(usize, usize)> {
                arm_ranges
                    .iter()
                    .filter(|(start, end, _, _)| *start <= line && line <= *end)
                    .max_by_key(|(start, _, _, _)| *start)
                    .map(|(_, _, mi, ai)| (*mi, *ai))
            };
            // Match depth: a match inside an arm of another match nests.
            let mut depths: std::collections::HashMap<usize, usize> = Default::default();
            for (mi, m) in outline.matches.iter().enumerate() {
                if !in_body(m.line) {
                    continue;
                }
                let depth = containing_arm(m.line)
                    .filter(|(pmi, _)| *pmi != mi)
                    .map(|(pmi, _)| depths.get(&pmi).copied().unwrap_or(0) + 1)
                    .unwrap_or(0);
                depths.insert(mi, depth);
                items.push((
                    m.line,
                    0,
                    BriefSketchLine {
                        line: m.line,
                        depth,
                        text: format!("match {}", m.scrutinee),
                    },
                ));
            }
            // Fold each call into the innermost arm containing it, or emit it
            // as a body-level step.
            let mut folds: std::collections::BTreeMap<(usize, usize), Vec<String>> =
                Default::default();
            for site in outline.calls.iter().filter(|site| in_body(site.line)) {
                let Some((target_id, name)) = self.resolve_call(site, &edges) else {
                    continue;
                };
                if let Some((mi, ai)) = containing_arm(site.line) {
                    let names = folds.entry((mi, ai)).or_default();
                    if !names.iter().any(|n| n == &name) {
                        names.push(name);
                    }
                    continue;
                }
                let text = match self.hint(target_id) {
                    Some(hint) => format!("{name} — {hint}"),
                    None => name,
                };
                let depth = 0;
                items.push((
                    site.line,
                    1,
                    BriefSketchLine {
                        line: site.line,
                        depth,
                        text,
                    },
                ));
            }
            for (mi, m) in outline.matches.iter().enumerate() {
                if !in_body(m.line) {
                    continue;
                }
                let depth = depths.get(&mi).copied().unwrap_or(0) + 1;
                for (ai, arm) in m.arms.iter().enumerate() {
                    if !in_body(arm.line) {
                        continue;
                    }
                    let text = match folds.get(&(mi, ai)) {
                        Some(names) if !names.is_empty() => {
                            format!("{} — {}", arm.label, names.join(", "))
                        }
                        _ => arm.label.clone(),
                    };
                    items.push((
                        arm.line,
                        2,
                        BriefSketchLine {
                            line: arm.line,
                            depth,
                            text,
                        },
                    ));
                }
            }
        } else {
            // No parse for this language: the graph's call edges still give
            // every call site with the real callee.
            for edge in &edges {
                if edge.line <= head_end || edge.line > end_line {
                    continue;
                }
                let name = self
                    .store
                    .get_node(edge.target_id)
                    .ok()
                    .flatten()
                    .map(|node| nav_short_name(&node))
                    .unwrap_or_else(|| edge.name.clone());
                let text = match self.hint(edge.target_id) {
                    Some(hint) => format!("{name} — {hint}"),
                    None => name,
                };
                items.push((
                    edge.line,
                    1,
                    BriefSketchLine {
                        line: edge.line,
                        depth: 0,
                        text,
                    },
                ));
            }
        }
        items.sort_by_key(|(line, order, _)| (*line, *order));
        items.into_iter().map(|(_, _, item)| item).collect()
    }

    /// The block every brief and every pack entry shares: the sentence, the
    /// address naming the head's range, the head byte for byte, the sketch,
    /// and the closing brace closing it.
    fn render_block(&mut self, node: &greppy_store::Node) -> String {
        let mut out = String::new();
        let head_start = self.head_start(node);
        if let Some(sentence) = self.sentence(node, head_start) {
            out.push_str(&sentence);
            out.push_str("\n\n");
        }
        if !brief_is_function(node) {
            // A struct, enum or trait has no body to sketch: its fields and
            // variants are the interface, so the head is the whole definition.
            let end = node.end_line.max(node.start_line) as u32;
            out.push_str(&brief_address(&node.file_path, head_start, end));
            out.push('\n');
            if let Some(lines) = self.lines(&node.file_path) {
                for line in lines
                    .iter()
                    .take(end as usize)
                    .skip((head_start - 1) as usize)
                {
                    out.push_str(line);
                    out.push('\n');
                }
            }
            return out;
        }
        let end_line = node.end_line.max(node.start_line) as u32;
        let (head_end, brace) = self.body_open(node).unwrap_or((end_line, false));
        out.push_str(&brief_address(&node.file_path, head_start, head_end));
        out.push('\n');
        if let Some(lines) = self.lines(&node.file_path) {
            for line in lines
                .iter()
                .take(head_end as usize)
                .skip((head_start - 1) as usize)
            {
                out.push_str(line);
                out.push('\n');
            }
        }
        let sketch = self.sketch(node, head_end);
        if !sketch.is_empty() {
            let width = sketch
                .iter()
                .map(|item| item.line)
                .max()
                .unwrap_or(0)
                .to_string()
                .len()
                + 2;
            for item in &sketch {
                out.push_str(&format!(
                    "{:>width$}  {}{}\n",
                    item.line,
                    "  ".repeat(item.depth),
                    item.text,
                    width = width
                ));
            }
        }
        if brace && head_end < end_line {
            if let Some(lines) = self.lines(&node.file_path) {
                if let Some(line) = lines.get((end_line - 1) as usize) {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        out
    }

    /// Print one brief block, trailing blank lines trimmed.
    fn print_brief(&mut self, node: &greppy_store::Node) {
        let block = self.render_block(node);
        print!("{}", block);
    }

    /// `called by dispatch_edit_inner and 6 tests` — aggregated, never
    /// listed; the full list is `who-calls`.
    fn callers_line(&mut self, node: &greppy_store::Node) -> Result<Option<String>> {
        let mut seen = std::collections::BTreeSet::new();
        let mut callers = Vec::new();
        let mut edges = Vec::new();
        for id in overloads::with_overloads(self.store, vec![node.id])? {
            edges.extend(self.store.incoming_edges(id, Some("CALLS"), 1024)?);
        }
        for edge in edges {
            if !seen.insert(edge.source_id) {
                continue;
            }
            let Some(caller) = self.store.get_node(edge.source_id)? else {
                continue;
            };
            callers.push(caller);
        }
        if callers.is_empty() {
            return Ok(None);
        }
        callers.sort_by(|a, b| {
            a.file_path
                .cmp(&b.file_path)
                .then(a.start_line.cmp(&b.start_line))
        });
        let mut names = Vec::new();
        let mut tests = 0usize;
        for caller in &callers {
            let is_test = nav_is_test(self.lines(&caller.file_path), caller);
            if is_test {
                tests += 1;
            } else if is_synthetic_file_anchor(&caller.label, &caller.name, &caller.qualified_name)
            {
                names.push(caller.file_path.clone());
            } else {
                names.push(nav_short_name(caller));
            }
        }
        let mut text = String::from("called by ");
        let named = match names.len() {
            0 => String::new(),
            1 => names[0].clone(),
            2 => format!("{} and {}", names[0], names[1]),
            3 => format!("{}, {} and {}", names[0], names[1], names[2]),
            n => format!("{}, {} and {} others", names[0], names[1], n - 2),
        };
        let test_part = match tests {
            0 => String::new(),
            1 => "1 test".to_string(),
            n => format!("{n} tests"),
        };
        match (names.is_empty(), test_part.is_empty()) {
            (true, false) => text.push_str(&test_part),
            (false, true) => text.push_str(&named),
            (false, false) => {
                text.push_str(&named);
                text.push_str(" and ");
                text.push_str(&test_part);
            }
            (true, true) => return Ok(None),
        }
        Ok(Some(text))
    }

    /// The expand offer: the same sketch for every function this one calls,
    /// recursively, each once. Worth its line only when the follow-up would be
    /// more than a single `brief` call. The sketches are made when they are
    /// asked for, by [`brief_tree`]: they take far longer than the brief.
    fn expand_offer(
        &mut self,
        root: Option<&str>,
        project: &str,
        query: &str,
        node: &greppy_store::Node,
        path_filters: &QueryPathFilters,
    ) -> Result<Option<String>> {
        const PACK_LIMIT: usize = 100;
        let mut seen = std::collections::HashSet::from([node.id]);
        let mut frontier = std::collections::VecDeque::from([node.id]);
        let mut order = Vec::new();
        while let Some(id) = frontier.pop_front() {
            if order.len() >= PACK_LIMIT {
                break;
            }
            let mut next = Vec::new();
            for edge in self.store.outgoing_edges(id, Some("CALLS"), 1024)? {
                if !seen.insert(edge.target_id) {
                    continue;
                }
                next.push(edge.target_id);
            }
            next.sort_unstable();
            for target_id in next {
                let Some(target) = self.store.get_node(target_id)? else {
                    continue;
                };
                if is_synthetic_file_anchor(&target.label, &target.name, &target.qualified_name)
                    || !brief_is_function(&target)
                    || !path_filters.matches(&target.file_path)
                {
                    continue;
                }
                order.push(target);
                frontier.push_back(target_id);
                if order.len() >= PACK_LIMIT {
                    break;
                }
            }
        }
        if order.len() < 2 {
            return Ok(None);
        }
        let names: Vec<_> = order.iter().map(|target| &target.qualified_name).collect();
        let offer = format!(
            "the call tree below {} sketched, {} functions",
            nav_short_name(node),
            names.len()
        );
        let handle = insert_expand_pack_best_effort(
            self.store,
            project,
            "brief",
            query,
            current_graph_generation_or_zero(self.store, root),
            serde_json::json!({"text": offer}),
            offer.clone(),
            Some(serde_json::json!({ BRIEF_TREE: names })),
        );
        Ok(handle.map(|handle| format!("expand {} — {offer}", handle.id)))
    }
}

/// The functions of a [`BriefRender::expand_offer`] in its pack.
const BRIEF_TREE: &str = "sketch";

/// What the offer of a `brief` promised, for the source as it is now. `None`
/// is a pack that has its text.
pub(crate) fn brief_tree(
    store: &greppy_store::Store,
    root: &std::path::Path,
    project: &str,
    pack: Option<&serde_json::Value>,
) -> Result<Option<String>> {
    let Some(names) = pack.and_then(|pack| pack.get(BRIEF_TREE)?.as_array()) else {
        return Ok(None);
    };
    let mut brief = BriefRender::new(store, root);
    brief.with_hints = false;
    let mut blocks = Vec::new();
    for name in names.iter().filter_map(|name| name.as_str()) {
        if let Some(node) = store.get_node_by_qname(project, name)? {
            blocks.push(brief.render_block(&node));
        }
    }
    if blocks.is_empty() {
        blocks.push("the index has none of these functions any more".to_string());
    }
    Ok(Some(blocks.join("\n")))
}

impl BriefRustOutline {
    /// The outline is rebuilt per briefed function from the per-file cache;
    /// cloning the vectors keeps the cache borrow short.
    fn clone_refs(&self) -> BriefRustOutline {
        BriefRustOutline {
            calls: self
                .calls
                .iter()
                .map(|c| BriefCallSite {
                    line: c.line,
                    text: c.text.clone(),
                })
                .collect(),
            matches: self
                .matches
                .iter()
                .map(|m| BriefMatch {
                    line: m.line,
                    scrutinee: m.scrutinee.clone(),
                    arms: m
                        .arms
                        .iter()
                        .map(|a| BriefMatchArm {
                            line: a.line,
                            label: a.label.clone(),
                            end_line: a.end_line,
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}

pub(crate) fn dispatch_brief_json(
    store: &greppy_store::Store,
    project: &str,
    query_symbol: &str,
    targets: &[i64],
    root_path: &std::path::Path,
    context: BriefJsonContext<'_>,
) -> Result<i32> {
    let output = brief_json_value(store, project, query_symbol, targets, root_path, context)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&output)
            .map_err(|error| Error::Invalid(format!("serialize brief JSON: {error}")))?
    );
    Ok(0)
}

fn brief_json_value(
    store: &greppy_store::Store,
    project: &str,
    query_symbol: &str,
    targets: &[i64],
    root_path: &std::path::Path,
    context: BriefJsonContext<'_>,
) -> Result<serde_json::Value> {
    let root = context.root;
    let path_filters = context.path_filters;
    let semantic_backend_unavailable = context.semantic_backend_unavailable;
    let mut evidence_nodes: Vec<(String, greppy_store::Node, serde_json::Value)> = Vec::new();
    let mut definitions = Vec::new();
    let mut seen_def = std::collections::BTreeSet::new();
    for id in targets {
        let Some(node) = store.get_node(*id)? else {
            continue;
        };
        if !path_filters.matches(&node.file_path) || !seen_def.insert(node.id) {
            continue;
        }
        let span = read_span_with_meta(
            root_path,
            &node.file_path,
            node.start_line,
            node.end_line,
            CONTEXT_SPAN_CAP,
            false,
        );
        let source = span.as_ref().map(|span| span.text.as_str()).unwrap_or("");
        let end_line = span
            .as_ref()
            .map(|span| span.end_line)
            .unwrap_or(node.end_line);
        let signature = node
            .properties
            .get("source_signature")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .or_else(|| semantic_signature_from_span(source));
        let summary =
            summarize_definition_span(root_path, &node.file_path, source).unwrap_or_default();
        let summary_prompt_version = if summary.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::json!(greppy_qwen35_native::PROMPT_VERSION)
        };
        definitions.push(serde_json::json!({
            "qualified_name": &node.qualified_name,
            "name": display_node_name(&node),
            "label": &node.label,
            "file_path": &node.file_path,
            "start_line": node.start_line,
            "end_line": end_line,
            "signature": signature,
            "summary": summary,
            "summary_prompt_version": summary_prompt_version,
            "source": source,
        }));
        evidence_nodes.push((
            format!("definition {}", display_node_name(&node)),
            node,
            serde_json::json!({"section": "definition"}),
        ));
    }

    let mut callers = incoming_call_nodes_for_targets(store, targets)?;
    callers.retain(|node| path_filters.matches(&node.file_path));
    let callers_json = callers.iter().map(node_hit_json).collect::<Vec<_>>();
    for node in &callers {
        evidence_nodes.push((
            format!("caller {}", display_node_name(node)),
            node.clone(),
            serde_json::json!({"section": "callers"}),
        ));
    }

    let mut references_json = Vec::new();
    if targets_include_non_callable(store, targets)? {
        for reference in
            greppy_search::find_references_to_any(store, targets, greppy_search::MAX_REACH_RESULTS)?
        {
            if !path_filters.matches(&reference.node.file_path) {
                continue;
            }
            if references_json.len() == cli_result_limit(BRIEF_LIMIT) {
                break;
            }
            references_json.push(serde_json::json!({
                "edge_type": &reference.edge_type,
                "qualified_name": &reference.node.qualified_name,
                "file_path": &reference.node.file_path,
                "start_line": reference.node.start_line,
                "end_line": reference.node.end_line,
            }));
            if let Some(node) = store.get_node(reference.node.id)? {
                evidence_nodes.push((
                    format!(
                        "reference {} {}",
                        reference.edge_type,
                        display_node_name(&node)
                    ),
                    node,
                    serde_json::json!({
                        "section": "references",
                        "edge_type": reference.edge_type,
                    }),
                ));
            }
        }
    }

    let mut callees = std::collections::BTreeMap::<i64, greppy_store::Node>::new();
    for id in callee_source_ids_for_symbols(store, project, targets)? {
        for step in greppy_search::callees_of(store, id)? {
            if let Some(node) = step.node {
                callees.entry(step.node_id).or_insert(node);
            }
        }
    }
    callees.retain(|_, node| path_filters.matches(&node.file_path));
    let calls_json = callees.values().map(node_hit_json).collect::<Vec<_>>();
    for node in callees.values() {
        evidence_nodes.push((
            format!("callee {}", display_node_name(node)),
            node.clone(),
            serde_json::json!({"section": "calls"}),
        ));
    }

    let evidence_rows = evidence_nodes
        .iter()
        .map(|(title, node, extra_json)| ExpandEvidenceNode {
            title: title.clone(),
            node,
            site_lines: Vec::new(),
            extra_json: extra_json.clone(),
        })
        .collect::<Vec<_>>();
    let expand = insert_nav_expand_pack(
        store,
        root,
        project,
        "brief",
        query_symbol,
        evidence_rows.len(),
        &evidence_rows,
    );
    let freshness = nav_freshness_json(store, root, project);
    let mut output = serde_json::json!({
        "schema_version": BRIEF_JSON_SCHEMA_VERSION,
        "command": "brief",
        "status": "ok",
        "project": project,
        "query": query_symbol,
        "path_filters": path_filters.json_value(),
        "freshness": freshness,
        "semantic_backend": brief_semantic_backend_json(semantic_backend_unavailable),
        "definitions": definitions,
        "callers": callers_json,
        "references": references_json,
        "calls": calls_json,
        "expand_id": serde_json::Value::Null,
    });
    if let Some(expand) = expand {
        output["expand_id"] = serde_json::json!(&expand.id);
        output["expand"] = expand.json_value();
    }
    Ok(output)
}

/// One answer line of `who-calls` / `callees`: an address, the symbol, and
/// whether it lives in a test. The path appears once, inside the address — the
/// name never repeats it, and no kind prefix is printed, because the command
/// has already said which relation this is.
pub(crate) struct NavAnswerRow {
    file: String,
    /// What the agent acts on: the call site for `who-calls`, the definition
    /// for `callees`.
    line: u32,
    /// What `--code` prints. Collapses to `line` when it is a single line.
    span: (u32, u32),
    name: String,
    test: bool,
}

/// The symbol without the file path in front of it. A qualified name carries
/// the file and usually a kind segment — `edit-src/data.rs::Function::data_set`
/// — and both are noise beside an address that already names the file.
pub(crate) fn nav_short_name(node: &greppy_store::Node) -> String {
    let qualified = node.qualified_name.as_str();
    let tail = qualified
        .split_once("::")
        .map(|(_, rest)| rest)
        .unwrap_or(qualified);
    // `Field::clean` of a class named `Field` is no kind and a name.
    let name = tail
        .strip_prefix(&*node.label)
        .and_then(|rest| rest.strip_prefix("::"))
        .unwrap_or(tail);
    if name.is_empty() {
        node.name.clone()
    } else {
        name.to_string()
    }
}

/// Net `(`/`[` nesting a line leaves open. Braces are deliberately not counted:
/// a call inside `if let Some(x) = f( … ) {` balances its parentheses on the
/// very line that opens the block, and counting the brace would drag the whole
/// block in. Text inside double quotes and after `//` is ignored; a lone `'`
/// is left alone so Rust lifetimes do not read as an unterminated string.
pub(crate) fn nav_bracket_delta(text: &str) -> i32 {
    let chars: Vec<char> = text.chars().collect();
    let mut depth = 0;
    let mut in_string = false;
    let mut escaped = false;
    for (index, c) in chars.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if *c == '\\' {
                escaped = true;
            } else if *c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '/' if chars.get(index + 1) == Some(&'/') => break,
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            _ => {}
        }
    }
    depth
}

/// The statement containing `line`, as it stands in the file. Follows the
/// line's own bracket nesting downwards and keeps a trailing `.`/`?`
/// continuation with it, so a call a formatter broke across ten lines arrives
/// whole. It never reformats and never rewrites: the caller prints exactly the
/// range returned here, so the address above the source is always true.
pub(crate) fn nav_statement_span(lines: &[String], line: u32) -> (u32, u32) {
    const MAX_LINES: usize = 60;
    let start = (line as usize).saturating_sub(1);
    if start >= lines.len() {
        return (line, line);
    }
    let mut depth = 0;
    let mut end = start;
    for (offset, text) in lines[start..].iter().enumerate().take(MAX_LINES) {
        depth += nav_bracket_delta(text);
        end = start + offset;
        if depth > 0 {
            continue;
        }
        match lines.get(end + 1).map(|next| next.trim_start()) {
            Some(next) if next.starts_with('.') || next.starts_with('?') => depth = 0,
            _ => break,
        }
    }
    ((start + 1) as u32, (end + 1) as u32)
}

/// Whether a node is a test. `is_test_node` decides on the path and the name,
/// which misses the most common Rust shape by far: a `#[test]` function with an
/// ordinary name inside an inline `mod tests`. Six of `data_set`'s seven callers
/// are exactly that, and calling them production code overstates the blast
/// radius of a change. So the attribute directly above the definition is
/// consulted too — the same line a human reads to decide.
pub(crate) fn nav_is_test(lines: Option<&Vec<String>>, node: &greppy_store::Node) -> bool {
    if is_test_node(node) {
        return true;
    }
    let Some(lines) = lines else {
        return false;
    };
    let definition = node.start_line.max(1) as usize;
    let first = definition.saturating_sub(4);
    lines
        .get(first..definition.saturating_sub(1))
        .into_iter()
        .flatten()
        .map(|line| line.trim())
        .any(|line| {
            line.starts_with("#[test]")
                || line.starts_with("#[tokio::test")
                || line.starts_with("#[rstest")
                || line.starts_with("#[test_case")
                || line.starts_with("@Test")
                || line.starts_with("@pytest.mark")
        })
}

pub(crate) fn nav_file_lines(root: &std::path::Path, file: &str) -> Option<Vec<String>> {
    source_text::read(&root.join(file))
        .ok()
        .map(|text| text.lines().map(str::to_string).collect())
}

/// What a reader would call this definition. The index label is a poor source:
/// it says `Class` for a Rust struct, so the refusal would name a thing the
/// language does not have. The declaring keyword in the source says it exactly,
/// in the words of the language the agent is reading, and the label is only the
/// fallback for a file that cannot be read.
pub(crate) fn nav_kind_word(lines: Option<&Vec<String>>, node: &greppy_store::Node) -> String {
    const KEYWORDS: [&str; 14] = [
        "struct",
        "enum",
        "trait",
        "class",
        "interface",
        "record",
        "union",
        "type",
        "const",
        "static",
        "protocol",
        "object",
        "module",
        "package",
    ];
    if let Some(lines) = lines {
        if let Some(line) = lines.get((node.start_line.max(1) as usize).saturating_sub(1)) {
            // Only the words before the definition's own name declare its
            // kind: `async fn audit(..) -> Result<(), &'static str>` is not a
            // static, and a lifetime (`'static`) is never a keyword.
            let head = line
                .match_indices(node.name.as_str())
                .find(|(at, _)| {
                    let before = line[..*at].chars().next_back();
                    let after = line[*at + node.name.len()..].chars().next();
                    !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
                        && !after.is_some_and(|c| c.is_alphanumeric() || c == '_')
                })
                .map_or(line.as_str(), |(at, _)| &line[..at]);
            // `static int area() const` and `const fn area()` are functions;
            // `const area = () =>` is what the source calls it.
            let is_function = matches!(&*node.label, "Function" | "Method");
            let mut words = head.split_whitespace().peekable();
            while let Some(word) = words.next() {
                if word.starts_with('\'') {
                    continue;
                }
                let word = word.trim_matches(|c: char| !c.is_alphanumeric());
                if is_function && !(word == "const" && words.peek().is_none()) {
                    continue;
                }
                if KEYWORDS.contains(&word) {
                    return word.to_string();
                }
            }
        }
    }
    match node.label.as_str() {
        "EnumVariant" => "enum variant".to_string(),
        other => other.to_ascii_lowercase(),
    }
}

/// Which kinds a direction can answer for. Incoming navigation follows both
/// calls and usages, so every real definition can be referenced. Outgoing
/// navigation still requires a definition that can hold code. Synthetic file
/// anchors are handled separately by `nav_refuse_non_callable`.
#[derive(Clone, Copy)]
pub(crate) enum NavDirection {
    Incoming,
    Outgoing,
}

impl NavDirection {
    fn answerable(self, label: &str) -> bool {
        match self {
            NavDirection::Incoming => true,
            NavDirection::Outgoing => !matches!(
                label,
                "Field" | "Variable" | "Constant" | "EnumVariant" | "Property"
            ),
        }
    }
}

/// A definition the direction cannot answer for. Incoming references apply to
/// every real definition; outgoing calls still refuse definitions that cannot
/// hold code. Synthetic file anchors are not referenceable definitions.
pub(crate) fn nav_refuse_non_callable(
    store: &greppy_store::Store,
    repo_root: &std::path::Path,
    target: &str,
    ids: &[i64],
    direction: NavDirection,
) -> Result<Option<i32>> {
    let mut nodes = Vec::new();
    let mut anchors = Vec::new();
    for id in ids {
        let Some(node) = store.get_node(*id)? else {
            continue;
        };
        if is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name) {
            // A file anchor is the module, not a referenceable definition
            // inside it, so neither navigation direction can answer for it.
            anchors.push(node);
            continue;
        }
        if direction.answerable(&node.label) {
            return Ok(None);
        }
        nodes.push(node);
    }
    let Some(node) = nodes.first().or_else(|| anchors.first()) else {
        return Ok(None);
    };
    let lines = nav_file_lines(repo_root, &node.file_path);
    println!(
        "`{target}` is a {}, not a function  {}:{}",
        nav_kind_word(lines.as_ref(), node),
        node.file_path,
        node.start_line.max(1)
    );
    // The sentence alone reads as a dead end: measured agents fell back to
    // four lexical-search loops to find the module's callables by hand. The
    // callables are one store query away — name them, and name the command
    // that answers for the module as a whole.
    let mut callables = store
        .list_nodes(&node.project, "", &node.file_path, 0, 64)?
        .into_iter()
        .filter(|candidate| {
            NavDirection::Incoming.answerable(&candidate.label)
                && !is_synthetic_file_anchor(
                    &candidate.label,
                    &candidate.name,
                    &candidate.qualified_name,
                )
        })
        .collect::<Vec<_>>();
    callables.sort_by_key(|candidate| candidate.start_line);
    if !callables.is_empty() {
        println!();
        println!("its definitions:");
        let shown = callables.len().min(8);
        for candidate in &callables[..shown] {
            println!(
                "{}:{}  {}  {}",
                candidate.file_path,
                candidate.start_line.max(1),
                candidate.name,
                candidate.label.to_lowercase()
            );
        }
        if callables.len() > shown {
            println!("… and {} more", callables.len() - shown);
        }
        println!();
        println!("next: callers of one of them: greppy who-calls {}", {
            &callables[0].name
        });
    }
    // `who-calls` would answer for a file with this same text.
    if !nodes.is_empty() {
        println!(
            "next: every reference to the {}: greppy who-calls {target}",
            { nav_kind_word(lines.as_ref(), node) }
        );
    }
    Ok(Some(1))
}

/// A bare name that names several callable definitions selects none of them.
/// Answering for one, or merging them, is the reinterpretation the resolver
/// exists to prevent. The candidates carry no name because it is the same for
/// all of them — what separates them is the file, and the address holds it.
pub(crate) fn nav_refuse_ambiguous(
    store: &greppy_store::Store,
    target: &str,
    ids: &[i64],
) -> Result<Option<i32>> {
    if ids.len() < 2 {
        return Ok(None);
    }
    let path_qualified = split_path_qualified(target).is_some();
    let mut sites: Vec<(String, i64, String)> = Vec::new();
    let mut whole = Vec::new();
    for id in overloads::without_parts(store, ids)? {
        let Some(node) = store.get_node(id)? else {
            continue;
        };
        if is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name) {
            continue;
        }
        // Same definition identity `read` counts: one row per file and start
        // line. Deduping by file alone under-counted several definitions that
        // share a file, so who-calls and read disagreed on the number.
        // Overloads are one name, and calls do not tell them apart.
        let start = node.start_line.max(1);
        let name = type_and_value(&node).unwrap_or_else(|| overloads::family(&node).to_string());
        if !sites.iter().any(|(file, line, other)| {
            file == &node.file_path && (*line == start || *other == name)
        }) {
            sites.push((node.file_path.clone(), start, name));
            whole.push(overloads::family(&node).to_string());
        }
    }
    // `a.ts::Variable::box`, which names it alone.
    for (site, whole) in sites.iter_mut().zip(whole) {
        site.2 = whole;
    }
    if sites.len() < 2 {
        return Ok(None);
    }
    // A file-qualified name still names several definitions when one file
    // has two owners of that name (`Calls::new`, `Call::new`). Variants of
    // one definition (cfg twins, a type and its impl) share their owner.
    if path_qualified && !definitions_have_distinct_owners(&sites) {
        return Ok(None);
    }
    sites.sort();
    println!("`{target}` is {} definitions", sites.len());
    let addresses = definition_addresses(&sites);
    for ((file, line, _), address) in sites.iter().zip(addresses) {
        println!("{file}:{line}  {address}");
    }
    Ok(Some(1))
}

/// [`nav_refuse_ambiguous`], or an error with the same names where the answer
/// is to be JSON.
pub(crate) fn refuse_several(
    store: &greppy_store::Store,
    target: Option<&str>,
    ids: &[i64],
    json: bool,
) -> Result<Option<i32>> {
    match target {
        Some(target) if json => ensure_unambiguous_target(store, target, ids).map(|()| None),
        Some(target) => nav_refuse_ambiguous(store, target, ids),
        None => Ok(None),
    }
}

/// True when the definitions belong to different owners in their files.
/// `interface Box` and `const Box` of one TypeScript file are one `Box` to who
/// imports it.
fn type_and_value(node: &greppy_store::Node) -> Option<String> {
    let is_typescript = [".ts", ".tsx", ".mts", ".cts"]
        .iter()
        .any(|end| node.file_path.ends_with(end));
    let is_one = matches!(
        &*node.label,
        "Interface" | "Type" | "Variable" | "Function" | "Class"
    );
    let whole = format!("{}::{}::{}", node.file_path, node.label, node.name);
    (is_typescript && is_one && node.qualified_name == whole)
        .then(|| format!("{}::{}", node.file_path, node.name))
}

pub(crate) fn definitions_have_distinct_owners(sites: &[(String, i64, String)]) -> bool {
    let mut owners = sites
        .iter()
        .map(|(file, _, qualified)| (file.as_str(), crate::qname_owner_segment(qualified)))
        .collect::<Vec<_>>();
    owners.sort();
    owners.dedup();
    owners.len() > 1
}

/// The spelling that names each definition alone: `<path>::<name>`, or
/// `<path>::<Owner>::<name>` where the file holds the name more than once.
pub(crate) fn definition_addresses(sites: &[(String, i64, String)]) -> Vec<String> {
    sites
        .iter()
        .map(|(file, _, qualified)| {
            let name = qualified.rsplit("::").next().unwrap_or(qualified);
            let shared_file = sites.iter().filter(|(other, _, _)| other == file).count() > 1;
            match crate::qname_owner_segment(qualified) {
                Some(owner) if shared_file => format!("{file}::{owner}::{name}"),
                _ => format!("{file}::{name}"),
            }
        })
        .collect()
}

/// The name does not resolve. Say so, and add only what the agent could not get
/// with one command of its own: names close enough to be the one it meant, with
/// where they are. Nothing close enough means no block at all — the absence is
/// the statement, and it says the repository does not know this name.
pub(crate) fn nav_report_missing(store: &greppy_store::Store, project: &str, query: &str) {
    println!("no symbol `{query}`");
    let normalise = |name: &str| name.to_ascii_lowercase().replace(['_', '-'], "");
    let wanted = normalise(query);
    let mut near: Vec<(String, String, i64)> = Vec::new();
    for name in symbol_miss_suggestions(store, project, query) {
        let close = normalise(&name) == wanted
            || symbol_name_distance(&name, &suggestion_needles(query)) <= 2;
        if !close {
            continue;
        }
        let Ok(ids) = resolve_symbol_nodes(store, Some(&name)) else {
            continue;
        };
        let Some(node) = ids
            .first()
            .and_then(|id| store.get_node(*id).ok().flatten())
        else {
            continue;
        };
        near.push((name, node.file_path.clone(), node.start_line.max(1)));
        if near.len() == 3 {
            break;
        }
    }
    if near.is_empty() {
        return;
    }
    println!();
    println!("similar names:");
    for (name, file, line) in near {
        println!("{file}:{line}  {name}");
    }
}

/// Prints the answer of `who-calls` / `callees`.
///
/// A short result is printed whole — a count beneath lines the reader can count
/// is packaging. Past `NAV_FULL_LIMIT` the shape leads instead: how many, and
/// across which files. On a skewed result that distribution *is* the answer,
/// and the rows below it are an example. Files with the fewest rows come first,
/// so the outliers are not buried under a hub file.
pub(crate) fn print_nav_rows(
    repo_root: &std::path::Path,
    noun: &str,
    rows: &mut [NavAnswerRow],
    code: bool,
    all: bool,
) {
    const NAV_FULL_LIMIT: usize = 25;
    const NAV_SUMMARY_ROWS: usize = 5;

    let mut per_file: std::collections::BTreeMap<String, usize> = Default::default();
    for row in rows.iter() {
        *per_file.entry(row.file.clone()).or_insert(0) += 1;
    }
    rows.sort_by(|a, b| {
        let left = per_file.get(&a.file).copied().unwrap_or(0);
        let right = per_file.get(&b.file).copied().unwrap_or(0);
        left.cmp(&right)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.name.cmp(&b.name))
    });

    let total = rows.len();
    // An explicit `--limit` is a row budget for text as well as JSON: rows
    // `--offset .. --offset + --limit`, like the JSON window. It wins over the
    // summary shape, and `--all` does not lift it. The first `--offset` rows
    // are printed too: the output budget layer drops exactly that many lines
    // (and adds its offset/total lines), so skipping here would page twice.
    let explicit_limit = cli_result_limit_raw();
    let offset = if explicit_limit.is_some() {
        cli_result_offset().min(total)
    } else {
        0
    };
    let summarize = explicit_limit.is_none() && !all && total > NAV_FULL_LIMIT;
    if summarize {
        let mut spread: Vec<(&String, &usize)> = per_file.iter().collect();
        spread.sort_by(|a, b| a.1.cmp(b.1).then_with(|| a.0.cmp(b.0)));
        let spread = spread
            .iter()
            .map(|(file, count)| format!("{file} {count}"))
            .collect::<Vec<_>>()
            .join(", ");
        println!("{total} {noun}: {spread}");
        println!();
    }
    let shown = if let Some(limit) = explicit_limit {
        limit.min(total - offset)
    } else if summarize {
        NAV_SUMMARY_ROWS.min(total)
    } else {
        total
    };
    let mut cache: std::collections::HashMap<String, Option<Vec<String>>> = Default::default();
    for (index, row) in rows.iter().take(offset + shown).enumerate() {
        let marker = if row.test { "  test" } else { "" };
        if !code {
            println!("{}:{}  {}{}", row.file, row.line, row.name, marker);
            continue;
        }
        if index > 0 {
            println!();
        }
        let source = cache
            .entry(row.file.clone())
            .or_insert_with(|| nav_file_lines(repo_root, &row.file));
        let (start, mut end) = row.span;
        if let Some(lines) = source.as_ref() {
            end = end.min(lines.len() as u32).max(start);
        }
        if start == end {
            println!("{}:{}  {}{}", row.file, start, row.name, marker);
        } else {
            println!("{}:{}-{}  {}{}", row.file, start, end, row.name, marker);
        }
        if let Some(lines) = source.as_ref() {
            for line in lines
                .iter()
                .take(end as usize)
                .skip(start.saturating_sub(1) as usize)
            {
                println!("{line}");
            }
        }
    }
    if explicit_limit.is_some() {
        let omitted = total.saturating_sub(offset + shown);
        if omitted > 0 {
            println!("… {omitted} more (next page: --offset {})", offset + shown);
        }
    }
}

#[derive(Clone)]
pub(crate) struct UnresolvedReceiver {
    pub file: String,
    pub line: u32,
    pub caller: String,
    pub reasons: Vec<String>,
}

/// Incoming `UNRESOLVED_CALLS` are not callers. They are the Option `as_ref`
/// candidates whose receiver identity was not proven.
pub(crate) fn unresolved_option_receivers(
    store: &greppy_store::Store,
    target_ids: &[i64],
    limit: usize,
) -> Result<Vec<UnresolvedReceiver>> {
    let mut lines = Vec::new();
    // Fetch the indexed endpoint before filtering and paging: a display cap
    // must not hide matching paths beyond an unrelated prefix.
    let fetch = i64::MAX as usize;
    let _ = limit;
    // `UNRESOLVED_CALLS`: an Option payload whose adapter was not proven;
    // `POSSIBLE_CALLS`: a receiver whose type the source does not reveal.
    let incoming = |id: i64| -> Result<Vec<greppy_store::Edge>> {
        let mut edges = store.incoming_edges(id, Some("UNRESOLVED_CALLS"), fetch)?;
        edges.extend(store.incoming_edges(id, Some("POSSIBLE_CALLS"), fetch)?);
        Ok(edges)
    };
    for id in target_ids {
        for edge in incoming(*id)? {
            let Some(node) = store.get_node(edge.source_id)? else {
                continue;
            };
            // A call outside of every function, as in a script or a test file.
            let caller =
                match is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name) {
                    true => "<module>".to_string(),
                    false => nav_short_name(&node),
                };
            let mut site_lines = edge
                .properties
                .get("lines")
                .and_then(|value| value.as_array())
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|value| value.as_u64().map(|line| line as u32))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if site_lines.is_empty() {
                site_lines.push(
                    edge.properties
                        .get("line")
                        .and_then(|value| value.as_u64())
                        .map(|value| value as u32)
                        .unwrap_or_else(|| node.start_line.max(1) as u32),
                );
            }
            let reasons = edge
                .properties
                .get("unresolved_reasons")
                .and_then(|value| value.as_array())
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|value| value.as_str().map(str::to_string))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            for line in site_lines {
                lines.push(UnresolvedReceiver {
                    file: node.file_path.clone(),
                    line,
                    caller: caller.clone(),
                    reasons: reasons.clone(),
                });
            }
        }
    }
    lines.sort_by(|left, right| {
        (&left.file, left.line, &left.caller, &left.reasons).cmp(&(
            &right.file,
            right.line,
            &right.caller,
            &right.reasons,
        ))
    });
    lines.dedup_by(|left, right| {
        left.file == right.file
            && left.line == right.line
            && left.caller == right.caller
            && left.reasons == right.reasons
    });
    Ok(lines)
}

pub(crate) fn unresolved_receiver_line(item: &UnresolvedReceiver) -> String {
    if item
        .reasons
        .iter()
        .any(|reason| reason == "receiver_type_unproven")
    {
        // A method call whose receiver type the source does not spell out:
        // a possible caller, listed so that no call site is silently missing.
        return format!(
            "possible caller: {}:{} {} — receiver type not proven",
            item.file, item.line, item.caller
        );
    }
    if item
        .reasons
        .iter()
        .any(|reason| reason == "receiver_subtype")
    {
        // `store.save()` with `store: Store` runs the `save` of whichever
        // class the object has.
        return format!(
            "possible caller: {}:{} {} — calls it through a base type",
            item.file, item.line, item.caller
        );
    }
    if item
        .reasons
        .iter()
        .any(|reason| reason == "field_owner_unproven")
    {
        return format!(
            "possible use: {}:{} {} — receiver type not proven",
            item.file, item.line, item.caller
        );
    }
    if item.reasons.is_empty() {
        format!(
            "unresolved receiver: {}:{} {} — Option as_ref receiver was not proven",
            item.file, item.line, item.caller
        )
    } else {
        format!(
            "unresolved receiver: {}:{} {} — Option as_ref receiver was not proven ({})",
            item.file,
            item.line,
            item.caller,
            item.reasons.join(", ")
        )
    }
}

pub(crate) struct UnresolvedReceiverPage {
    pub rows: Vec<UnresolvedReceiver>,
    pub total: usize,
    pub omitted: usize,
    pub truncated: bool,
}

pub(crate) struct UnresolvedReceiverReport {
    pub rows: Vec<serde_json::Value>,
    pub total: usize,
    pub omitted: usize,
    pub truncated: bool,
}

impl UnresolvedReceiverReport {
    pub(crate) fn none() -> Self {
        Self {
            rows: Vec::new(),
            total: 0,
            omitted: 0,
            truncated: false,
        }
    }

    pub(crate) fn incomplete(&self) -> bool {
        self.total > 0 || self.omitted > 0 || self.truncated
    }
}

pub(crate) fn unresolved_receiver_fetch_limit(code: bool, all: bool) -> usize {
    let default = if code { CODE_NAV_LIMIT } else { NAV_LIMIT };
    let limit = crate::cli_result_limit_raw().unwrap_or(if all { usize::MAX } else { default });
    let offset = crate::cli_result_offset();
    offset.saturating_add(limit).saturating_add(1).max(1)
}

pub(crate) fn unresolved_receiver_page(
    items: &[UnresolvedReceiver],
    code: bool,
    all: bool,
    resolved_count: usize,
) -> UnresolvedReceiverPage {
    let known = items.len();
    let default = if code { CODE_NAV_LIMIT } else { NAV_LIMIT };
    let offset = crate::cli_result_offset();
    let limit = crate::cli_result_limit_raw().unwrap_or(if all { usize::MAX } else { default });
    // One response budget: resolved caller rows precede uncertain diagnostics.
    let resolved_shown = resolved_count.saturating_sub(offset).min(limit);
    let start = offset.saturating_sub(resolved_count).min(known);
    let end = start
        .saturating_add(limit.saturating_sub(resolved_shown))
        .min(known);
    let shown = end - start;
    let omitted = known - shown;
    let truncated = omitted > 0;
    UnresolvedReceiverPage {
        rows: items[start..end].to_vec(),
        total: known,
        omitted,
        truncated,
    }
}

fn unresolved_page_report(page: &UnresolvedReceiverPage, target: &str) -> UnresolvedReceiverReport {
    UnresolvedReceiverReport {
        rows: page
            .rows
            .iter()
            .map(|item| unresolved_receiver_json(item, target))
            .collect(),
        total: page.total,
        omitted: page.omitted,
        truncated: page.truncated,
    }
}

pub(crate) fn print_unresolved_receivers(page: &UnresolvedReceiverPage) {
    for item in &page.rows {
        println!("{}", unresolved_receiver_line(item));
    }
    if page.truncated {
        println!("… {} unresolved receivers omitted", page.omitted.max(1));
    }
}

#[cfg(test)]
mod unresolved_receiver_budget {
    use super::{unresolved_receiver_page, UnresolvedReceiver};

    fn row(line: u32) -> UnresolvedReceiver {
        UnresolvedReceiver {
            file: "src/gpu.rs".into(),
            line,
            caller: "load_scene".into(),
            reasons: vec!["attribute wasm_bindgen".into()],
        }
    }

    #[test]
    fn unresolved_rows_honor_limit_offset_and_keep_incompleteness() {
        let rows = (1..=5).map(row).collect::<Vec<_>>();
        crate::set_cli_result_window(Some(2), 1);
        let page = unresolved_receiver_page(&rows, false, false, 0);
        assert_eq!(page.rows.len(), 2);
        assert_eq!(page.rows[0].line, 2);
        assert_eq!(page.total, 5);
        assert_eq!(page.omitted, 3);
        assert!(page.truncated);
        crate::set_cli_result_window(Some(2), 10);
        let skipped = unresolved_receiver_page(&rows, false, false, 0);
        assert!(skipped.rows.is_empty());
        assert!(skipped.truncated);
        assert!(skipped.omitted > 0);
        crate::set_cli_result_window(None, 0);
    }
}

pub(crate) fn unresolved_receiver_json(
    item: &UnresolvedReceiver,
    target: &str,
) -> serde_json::Value {
    serde_json::json!({
        "target": target,
        "file": item.file,
        "line": item.line,
        "caller": item.caller,
        "reasons": item.reasons,
    })
}

/// The trait method declarations a Rust trait-impl method is dispatched
/// through: for `impl Service for Blobs { fn answer(..) }` the `answer` the
/// trait `Service` declares (`<file>::Service::answer`).
pub(crate) fn trait_dispatch_declarations(
    store: &greppy_store::Store,
    project: &str,
    targets: &[i64],
) -> Result<Vec<i64>> {
    let mut declarations = Vec::new();
    for id in targets {
        let Some(node) = store.get_node(*id)? else {
            continue;
        };
        let Some(trait_name) = node
            .properties
            .get("rust_trait_impl")
            .and_then(|value| value.as_str())
        else {
            continue;
        };
        let suffix = format!("::{trait_name}::{}", node.name);
        for candidate in store.list_nodes_by_name(project, &node.name, usize::MAX)? {
            if candidate.id == node.id
                || candidate.label != "Method"
                || !candidate.file_path.ends_with(".rs")
                || !candidate.qualified_name.ends_with(&suffix)
                || candidate.properties.get("rust_trait_impl").is_some()
            {
                continue;
            }
            // The declaration lives in the trait itself, not in a struct
            // that happens to share the trait's name.
            let trait_qname = format!("{}::Interface::{trait_name}", candidate.file_path);
            if store.get_node_by_qname(project, &trait_qname)?.is_some() {
                declarations.push(candidate.id);
            }
        }
    }
    Ok(declarations)
}

/// What `who-calls` answers with. Kotlin and Ruby keep a use of a value and one
/// of a type apart.
const CALLER_EDGE_TYPES: [&str; 4] = ["CALLS", "USAGE", "USES", "TYPE_REF"];

/// The files that call or use one of `targets` outside of every definition, as
/// in `route("/", index)`. Without them the answer would be a false `no
/// callers`; a file that only defines the target is not one.
pub(crate) fn module_callers(
    store: &greppy_store::Store,
    targets: &[i64],
    edges: &[greppy_store::Edge],
) -> Result<std::collections::HashSet<i64>> {
    let mut defined_at = Vec::new();
    for target in targets {
        if let Some(node) = store.get_node(*target)? {
            defined_at.push((node.file_path, node.start_line));
        }
    }
    let mut callers = std::collections::HashSet::new();
    for edge in edges {
        if callers.contains(&edge.source_id) {
            continue;
        }
        let property = |name: &str| edge.properties.get(name);
        let lines = match property("lines").and_then(|lines| lines.as_array()) {
            Some(lines) => lines.iter().filter_map(|line| line.as_i64()).collect(),
            None => Vec::from_iter(property("line").and_then(|line| line.as_i64())),
        };
        let elsewhere = edge.edge_type == "CALLS"
            || store.get_node(edge.source_id)?.is_some_and(|source| {
                lines.iter().any(|line| {
                    !defined_at
                        .iter()
                        .any(|(file, start)| file == &source.file_path && start == line)
                })
            });
        if elsewhere {
            callers.insert(edge.source_id);
        }
    }
    Ok(callers)
}

/// Whether `line` is a part of a statement that imports something or hands it on.
fn is_in_import(source: &[String], line: usize) -> bool {
    let starts = |text: &str| {
        let text = text.trim_start();
        let words = [
            "import ", "import{", "from ", "use ", "pub use ", "using ", "#include", "export {",
            "export{", "export *", "require", "} from ",
        ];
        words.iter().any(|word| text.starts_with(word))
            || text.contains("require(") && !text.contains("require().")
    };
    let Some(own) = line.checked_sub(1).and_then(|at| source.get(at)) else {
        return false;
    };
    if starts(own) {
        return true;
    }
    // A name of a list over several lines: `from shop import (` above it.
    let is_listed = |text: &str| {
        text.trim().chars().all(|c| {
            c.is_alphanumeric() || c.is_whitespace() || matches!(c, '_' | '$' | ',' | ')' | '}')
        })
    };
    if !is_listed(own) {
        return false;
    }
    let above = source[..line - 1].iter().rev().take(200);
    let head = above.skip_while(|text| is_listed(text)).next();
    head.is_some_and(|head| starts(head) && head.trim_end().ends_with(['(', '{', ',']))
}

/// All that calls, uses or only imports one of `targets`.
pub(crate) fn caller_edges(
    store: &greppy_store::Store,
    targets: &[i64],
) -> Result<Vec<greppy_store::Edge>> {
    let mut edges = Vec::new();
    for target in targets {
        for edge_type in CALLER_EDGE_TYPES {
            edges.extend(store.incoming_edges(*target, Some(edge_type), 1024)?);
        }
    }
    edges.extend(imports_alone(store, targets, &edges)?);
    Ok(edges)
}

/// The imports of `targets` in files that have no other use of them, such as
/// `pub use m::{P, Q};`. In the others the uses say it already.
fn imports_alone(
    store: &greppy_store::Store,
    targets: &[i64],
    uses: &[greppy_store::Edge],
) -> Result<Vec<greppy_store::Edge>> {
    let mut imports = Vec::new();
    for target in targets {
        let name = store.get_node(*target)?.map(|node| node.name);
        // `import * as api` names the module; that `api()` would call what it
        // exports by default makes it no use of that.
        let is_named = |edge: &greppy_store::Edge| {
            let text = |key| edge.properties.get(key).and_then(|value| value.as_str());
            text("original_name") != Some("") || text("imported_name") == name.as_deref()
        };
        let edges = store.incoming_edges(*target, Some("IMPORTS"), 1024)?;
        imports.extend(edges.into_iter().filter(is_named));
    }
    if imports.is_empty() {
        return Ok(imports);
    }
    let mut files = std::collections::HashSet::new();
    let of_uses = uses.iter().map(|edge| edge.source_id);
    for id in of_uses.chain(targets.iter().copied()) {
        files.extend(store.get_node(id)?.map(|node| node.file_path));
    }
    let mut alone = Vec::new();
    for import in imports {
        let file = store.get_node(import.source_id)?.map(|node| node.file_path);
        if file.is_some_and(|file| !files.contains(&file)) {
            alone.push(import);
        }
    }
    Ok(alone)
}

pub(crate) fn dispatch_who_calls(
    symbol: Option<&str>,
    paths: &[String],
    code: bool,
    all: bool,
    json: bool,
    root: Option<&str>,
) -> Result<i32> {
    ensure_nav_json_mode(code, json)?;
    let query_symbol = symbol.unwrap_or("");
    let path_filters = prepare_query_path_filters(root, "who-calls", query_symbol, paths)?;
    let mut store = open_default_store_query_writer(root)?;
    maybe_reindex_stale(&mut store, root)?;
    let project = project_for(root)?;
    let graph_gate_extra = serde_json::json!({
        "symbol": query_symbol,
        "symbol_found": false,
        "all": all,
    });
    if let Some(code) = graph_stale_gate(
        &store,
        root,
        &project,
        "who-calls",
        json,
        graph_gate_extra.clone(),
        "hits",
    )? {
        return Ok(code);
    }
    if let Some(code) = provider_policy_graph_gate(
        &store,
        root,
        &project,
        "who-calls",
        json,
        graph_gate_extra,
        "hits",
    )? {
        return Ok(code);
    }
    // Aggregate incoming CALLS and USAGE across ALL nodes sharing the name + a
    // primary label (e.g. a Struct and its Impl), so references are not lost
    // to a name resolving to the wrong single node.
    let targets = resolve_related_nodes(&store, symbol)?;
    // Synthetic file anchors are rejected before ambiguity; every real
    // definition can have incoming CALLS or USAGE references.
    if let Some(symbol) = symbol {
        if json {
            ensure_unambiguous_target(&store, symbol, &targets)?;
        } else {
            let repo_root = resolve_root(root)?;
            if let Some(code) = nav_refuse_non_callable(
                &store,
                &repo_root,
                symbol,
                &targets,
                NavDirection::Incoming,
            )? {
                return Ok(code);
            }
            if let Some(code) = nav_refuse_ambiguous(&store, symbol, &targets)? {
                return Ok(code);
            }
        }
    }
    if targets.is_empty() {
        if json {
            let project = project_for(root)?;
            nav_counts_json(
                &store,
                root,
                "who-calls",
                query_symbol,
                &project,
                false,
                0,
                0,
                all,
                Vec::new(),
            )?;
            return Ok(1);
        }
        nav_report_missing(&store, &project, query_symbol);
        return Ok(1);
    }
    // A method of `impl Trait for Type` is also called wherever the trait's
    // method is called on a `dyn Trait` or generic value.
    let mut edge_targets = targets.clone();
    edge_targets.extend(trait_dispatch_declarations(&store, &project, &targets)?);
    edge_targets.sort_unstable();
    edge_targets.dedup();
    let edges = caller_edges(&store, &edge_targets)?;
    let fetch_limit = unresolved_receiver_fetch_limit(code, all);
    let mut unresolved = unresolved_option_receivers(&store, &edge_targets, fetch_limit)?;
    unresolved.retain(|item| path_filters.matches(&item.file));
    let unresolved_page = unresolved_receiver_page(&unresolved, code, all, 0);
    let unresolved_report = unresolved_page_report(&unresolved_page, query_symbol);
    if edges.is_empty() {
        // The symbol IS a defined graph node but has no callers — that is a
        // valid, useful answer, not a failure. Do not fall back to content
        // search (it would just echo the definition as noise).
        if json {
            let project = project_for(root)?;
            nav_counts_json_with_expand(
                &store,
                root,
                "who-calls",
                query_symbol,
                &project,
                true,
                0,
                0,
                all,
                Vec::new(),
                None,
                &unresolved_report,
                None,
            )?;
            return Ok(0);
        }
        // Nobody calls it. That is an answer, and it needs no packaging and no
        // textual consolation prize. An unresolved Option receiver is a
        // different answer: the call exists, but its payload was not proven.
        let open = open_reads(&store, root, &targets, &path_filters)?;
        let resolved = match open.is_empty() {
            true => "",
            false => "resolved ",
        };
        if !unresolved_report.incomplete() {
            if names_an_operator(query_symbol) {
                println!("no callers by name; uses as a sign, such as `a < b`, are not recorded");
            } else if path_filters.is_empty() {
                println!("no {resolved}callers");
            } else {
                println!(
                    "no {resolved}callers under path filter: {}",
                    path_filters.shown()
                );
            }
        } else if path_filters.is_empty() {
            println!("no resolved callers");
            print_unresolved_receivers(&unresolved_page);
        } else {
            println!(
                "no resolved callers under path filter: {}",
                path_filters.shown()
            );
            print_unresolved_receivers(&unresolved_page);
        }
        crate::open_reads::print(&open, simple_name(&store, &targets)?.as_str());
        print_field_beside(&store, &targets)?;
        return Ok(0);
    }
    // Deterministic, de-duplicated output across the aggregated targets.
    // First collect the unique caller nodes so we know the true total, then
    // print at most NAV_LIMIT (F1: cap the token-bomb) unless `--all`.
    let mut seen = std::collections::BTreeSet::new();
    let mut nodes = Vec::new();
    // Collect each reference-site line persisted in the edge properties. The
    // line locates the statement that `--code` prints for the answer row.
    let mut sites: std::collections::HashMap<i64, Vec<u32>> = std::collections::HashMap::new();
    let mut call_sites: std::collections::HashMap<i64, Vec<u32>> = std::collections::HashMap::new();
    for e in &edges {
        // A caller that calls the target several times carries every site
        // in `lines`; `line` alone is its first site.
        let lines = e
            .properties
            .get("lines")
            .and_then(|v| v.as_array())
            .map(|values| values.iter().filter_map(|v| v.as_u64()).collect::<Vec<_>>())
            .filter(|lines| !lines.is_empty())
            .or_else(|| {
                e.properties
                    .get("line")
                    .and_then(|v| v.as_u64())
                    .map(|line| vec![line])
            })
            .unwrap_or_default();
        for l in lines {
            sites.entry(e.source_id).or_default().push(l as u32);
            if e.edge_type == "CALLS" {
                call_sites.entry(e.source_id).or_default().push(l as u32);
            }
        }
        if !seen.insert(e.source_id) {
            continue;
        }
        if let Some(n) = store.get_node(e.source_id)? {
            nodes.push(n);
        }
    }
    let module_callers = module_callers(&store, &edge_targets, &edges)?;
    nodes.retain(|node| {
        !is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name)
            || module_callers.contains(&node.id)
    });
    nodes.retain(|node| path_filters.matches(&node.file_path));
    if nodes.is_empty() {
        if json {
            let project = project_for(root)?;
            nav_counts_json_with_expand(
                &store,
                root,
                "who-calls",
                query_symbol,
                &project,
                true,
                0,
                0,
                all,
                Vec::new(),
                None,
                &unresolved_report,
                None,
            )?;
            return Ok(0);
        }
        let open = open_reads(&store, root, &targets, &path_filters)?;
        let resolved = match open.is_empty() {
            true => "",
            false => "resolved ",
        };
        if !unresolved_report.incomplete() {
            if names_an_operator(query_symbol) {
                println!("no callers by name; uses as a sign, such as `a < b`, are not recorded");
            } else if path_filters.is_empty() {
                println!("no {resolved}callers");
            } else {
                println!(
                    "no {resolved}callers under path filter: {}",
                    path_filters.shown()
                );
            }
        } else if path_filters.is_empty() {
            println!("no resolved callers");
            print_unresolved_receivers(&unresolved_page);
        } else {
            println!(
                "no resolved callers under path filter: {}",
                path_filters.shown()
            );
            print_unresolved_receivers(&unresolved_page);
        }
        crate::open_reads::print(&open, simple_name(&store, &targets)?.as_str());
        print_field_beside(&store, &targets)?;
        return Ok(0);
    }
    let total = nodes.len();
    let unresolved_page = unresolved_receiver_page(&unresolved, code, all, total);
    let unresolved_report = unresolved_page_report(&unresolved_page, query_symbol);
    let cap = cli_result_limit_unless_all(if code { CODE_NAV_LIMIT } else { NAV_LIMIT }, all);
    let shown = total.min(cap);
    let preferred_site_lines =
        |node_id: i64| sorted_site_lines(call_sites.get(&node_id).or_else(|| sites.get(&node_id)));
    let repo_root = resolve_root(root)?;
    let mut sources: std::collections::HashMap<String, Option<Vec<String>>> = Default::default();
    let mut evidence: std::collections::HashMap<i64, (u32, (u32, u32))> = Default::default();
    for node in &nodes {
        let site = preferred_site_lines(node.id)
            .first()
            .copied()
            .unwrap_or_else(|| node.start_line.max(1) as u32);
        let lines = sources
            .entry(node.file_path.clone())
            .or_insert_with(|| nav_file_lines(&repo_root, &node.file_path));
        let span = match lines.as_ref() {
            Some(lines) if code || json => nav_statement_span(lines, site),
            _ => (site, site),
        };
        evidence.insert(node.id, (site, span));
    }
    // Every site of a caller, not only the first, and not only its calls: an
    // agent changing the target must visit all of them. A file that calls it
    // outside of every definition names it besides in its import, which says
    // nothing more.
    let files = nodes
        .iter()
        .filter(|node| is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name))
        .map(|node| (node.id, node.file_path.as_str()))
        .collect::<std::collections::HashMap<_, _>>();
    let all_site_lines = |node_id: i64| {
        let mut lines = sites.get(&node_id).cloned().unwrap_or_default();
        lines.sort_unstable();
        lines.dedup();
        let calls = call_sites.get(&node_id);
        if let (Some(calls), Some(file)) = (calls, files.get(&node_id)) {
            let source = sources.get(*file).and_then(Option::as_ref);
            lines.retain(|line| {
                calls.contains(line)
                    || source.is_some_and(|source| !is_in_import(source, *line as usize))
            });
        }
        lines
    };
    // The expand pack exists only for the JSON consumer now: in text mode
    // everything the pack could carry is one flag away, so offering it would be
    // a second spelling of `--all` plus a handle to remember.
    let expand = if json && !all && !code {
        let rows = nodes
            .iter()
            .map(|n| ExpandEvidenceNode {
                title: if is_synthetic_file_anchor(&n.label, &n.name, &n.qualified_name) {
                    "<module>".into()
                } else {
                    display_node_name(n)
                },
                node: n,
                site_lines: preferred_site_lines(n.id),
                extra_json: serde_json::json!({"role": "caller"}),
            })
            .collect::<Vec<_>>();
        insert_nav_expand_pack(
            &store,
            root,
            &project,
            "who-calls",
            query_symbol,
            total,
            &rows,
        )
    } else {
        None
    };
    if json {
        let project = project_for(root)?;
        let hits = nodes[..shown]
            .iter()
            .map(|node| {
                let (site, span) = evidence.get(&node.id).copied().unwrap_or_else(|| {
                    let start = node.start_line.max(1) as u32;
                    let end = node.end_line.max(node.start_line).max(1) as u32;
                    (start, (start, end))
                });
                let module =
                    is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name);
                let lines = all_site_lines(node.id);
                serde_json::json!({
                    // Keep the stored graph identity so JSON piping can
                    // resolve this row again. `<module>` is presentation,
                    // never a replacement symbol invented by the renderer.
                    "qualified_name": node.qualified_name.clone(),
                    "name": if module { "<module>".into() } else { nav_short_name(node) },
                    "file": &node.file_path,
                    "line": site,
                    "lines": if lines.is_empty() { vec![site] } else { lines },
                    "file_path": &node.file_path,
                    "start_line": span.0,
                    "end_line": span.1,
                })
            })
            .collect();
        nav_counts_json_with_expand(
            &store,
            root,
            "who-calls",
            query_symbol,
            &project,
            true,
            total,
            shown,
            all,
            hits,
            expand.as_ref(),
            &unresolved_report,
            None,
        )?;
        return Ok(0);
    }
    // The caller's name answers "who"; the call site answers "where the
    // dependency sits". Both fit one line, and nothing else belongs on it.
    let mut rows = Vec::with_capacity(nodes.len());
    for n in &nodes {
        let (site, span) = evidence.get(&n.id).copied().unwrap_or_else(|| {
            let start = n.start_line.max(1) as u32;
            let end = n.end_line.max(n.start_line).max(1) as u32;
            (start, (start, end))
        });
        let lines = sources.get(&n.file_path).and_then(Option::as_ref);
        let name = if is_synthetic_file_anchor(&n.label, &n.name, &n.qualified_name) {
            "<module>".to_string()
        } else {
            nav_short_name(n)
        };
        let test = nav_is_test(lines, n);
        let mut site_lines = all_site_lines(n.id);
        if site_lines.is_empty() {
            site_lines.push(site);
        }
        // One row per call site, each a `file:line  name` location.
        for line in site_lines {
            let span = if line == site {
                span
            } else {
                match lines {
                    Some(source) if code => nav_statement_span(source, line),
                    _ => (line, line),
                }
            };
            rows.push(NavAnswerRow {
                file: n.file_path.clone(),
                line,
                span,
                name: name.clone(),
                test,
            });
        }
    }
    let noun = if rows.len() > nodes.len() {
        "call sites"
    } else {
        "callers"
    };
    print_nav_rows(&repo_root, noun, &mut rows, code, all);
    if unresolved_report.incomplete() {
        print_unresolved_receivers(&unresolved_page);
    }
    let open = open_reads(&store, root, &targets, &path_filters)?;
    crate::open_reads::print(&open, simple_name(&store, &targets)?.as_str());
    print_field_beside(&store, &targets)?;
    Ok(0)
}

pub(crate) fn open_reads(
    store: &greppy_store::Store,
    root: Option<&str>,
    targets: &[i64],
    filters: &crate::QueryPathFilters,
) -> Result<Vec<(String, usize)>> {
    let root = resolve_root(root)?;
    crate::open_reads::of(store, &root, targets, |path| filters.matches(path))
}

pub(crate) fn simple_name(store: &greppy_store::Store, targets: &[i64]) -> Result<String> {
    let first = targets.first().map(|id| store.get_node(*id)).transpose()?;
    Ok(first.flatten().map(|node| node.name).unwrap_or_default())
}

fn print_field_beside(store: &greppy_store::Store, targets: &[i64]) -> Result<()> {
    if let Some(field) = overloads::field_beside(store, targets)? {
        println!(
            "{}:{} is a field of that name: greppy who-calls {}",
            field.file_path, field.start_line, field.qualified_name
        );
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct FactoryReceiverPage {
    pub rows: Vec<serde_json::Value>,
    pub total: usize,
    pub omitted: usize,
}

#[derive(Default)]
pub(crate) struct FactoryReceiverCache {
    by_file: std::collections::HashMap<(String, String), Vec<greppy_store::RawEdge>>,
    #[cfg(test)]
    file_loads: usize,
}

impl FactoryReceiverCache {
    pub(crate) fn page(
        &mut self,
        store: &greppy_store::Store,
        ids: &[i64],
        limit: usize,
        matches_path: impl Fn(&str) -> bool,
    ) -> Result<FactoryReceiverPage> {
        let mut page = FactoryReceiverPage::default();
        for id in ids {
            let Some(node) = store.get_node(*id)? else {
                continue;
            };
            if !matches_path(&node.file_path) {
                continue;
            }
            let key = (node.project.clone(), node.file_path.clone());
            if !self.by_file.contains_key(&key) {
                self.by_file.insert(
                    key.clone(),
                    store
                        .list_raw_factory_receiver_edges_for_file(&node.project, &node.file_path)?,
                );
                #[cfg(test)]
                {
                    self.file_loads += 1;
                }
            }
            for edge in self.by_file[&key]
                .iter()
                .filter(|edge| edge.source_qname == node.qualified_name)
            {
                page.total += 1;
                if page.rows.len() >= limit {
                    continue;
                }
                let line = edge
                    .properties
                    .get("line")
                    .and_then(|value| value.as_u64())
                    .filter(|line| *line > 0 && *line <= u32::MAX as u64);
                page.rows.push(serde_json::json!({
                    "file": edge.file_path,
                    "line": line,
                    "callee": edge.properties.get("callee_name").cloned().unwrap_or(serde_json::json!("")),
                    "factory": edge.properties["receiver_factory_pattern"],
                    "reason": "factory_pattern_owner_unproven",
                }));
            }
        }
        page.omitted = page.total.saturating_sub(page.rows.len());
        Ok(page)
    }
}

pub(crate) fn factory_receiver_limit(code: bool, all: bool) -> usize {
    if all {
        usize::MAX
    } else {
        cli_result_limit_unless_all(if code { CODE_NAV_LIMIT } else { NAV_LIMIT }, false)
    }
}

pub(crate) fn print_unresolved_factory_receivers(page: &FactoryReceiverPage, symbol: &str) {
    for row in &page.rows {
        let location = match row["line"].as_u64() {
            Some(line) => format!("{}:{line}", row["file"].as_str().unwrap_or("")),
            None => format!(
                "{} (call-site line unavailable)",
                row["file"].as_str().unwrap_or("")
            ),
        };
        println!(
            "{location}  unresolved receiver {}; factory {} return type or pattern scope is unproven; greppy read {symbol}",
            row["callee"].as_str().unwrap_or(""), row["factory"].as_str().unwrap_or("")
        );
    }
    if page.omitted > 0 {
        println!("… {} unresolved factory receivers omitted ({} total); callees incomplete — greppy callees {symbol} --all", page.omitted, page.total);
    }
}

#[cfg(test)]
mod factory_receiver_cache_tests {
    use super::*;

    #[test]
    fn factory_receiver_pages_count_exactly_and_load_same_file_once() {
        let mut store = greppy_store::Store::open_memory().unwrap();
        store
            .upsert_project(&greppy_store::Project {
                name: "factory-pages".into(),
                indexed_at: "test".into(),
                root_path: "/repo".into(),
            })
            .unwrap();
        let nodes = ["one", "two"].map(|name| greppy_store::NewNode {
            project: "factory-pages".into(),
            label: "Function".into(),
            name: name.into(),
            qualified_name: format!("src/lib.rs::Function::{name}"),
            file_path: "src/lib.rs".into(),
            start_line: 1,
            end_line: 100,
            properties: serde_json::json!({}),
        });
        let ids = store.insert_nodes(&nodes).unwrap();
        let mut facts = Vec::new();
        for name in ["one", "two"] {
            for line in 1..=45 {
                facts.push(greppy_store::NewRawEdge {
                    project: "factory-pages".into(),
                    file_path: "src/lib.rs".into(),
                    source_qname: format!("src/lib.rs::Function::{name}"),
                    target_qname: "unresolved".into(),
                    edge_type: "CALLS".into(),
                    properties: serde_json::json!({
                        "receiver_factory_pattern": "Writer::open", "callee_name": "upsert",
                        "line": if name == "two" && line == 1 { None } else { Some(line) },
                    }),
                });
            }
        }
        let mut resolved = facts[0].clone();
        resolved.properties["receiver_owner"] = serde_json::json!("Writer");
        facts.push(resolved);
        let mut usage = facts[0].clone();
        usage.edge_type = "USAGE".into();
        facts.push(usage);
        store.insert_raw_edges(&facts).unwrap();
        let mut cache = FactoryReceiverCache::default();
        let excluded = cache
            .page(&store, &ids[..1], 40, |path| path == "src/other.rs")
            .unwrap();
        assert_eq!(
            (excluded.total, excluded.rows.len(), excluded.omitted),
            (0, 0, 0)
        );
        assert_eq!(
            cache.file_loads, 0,
            "out-of-scope sources are rejected before hydration"
        );
        let one = cache.page(&store, &ids[..1], 40, |_| true).unwrap();
        assert_eq!((one.total, one.rows.len(), one.omitted), (45, 40, 5));
        let two_hidden = cache.page(&store, &ids[1..], 0, |_| true).unwrap();
        assert_eq!(
            (two_hidden.total, two_hidden.rows.len(), two_hidden.omitted),
            (45, 0, 45)
        );
        let two_all = cache.page(&store, &ids[1..], usize::MAX, |_| true).unwrap();
        assert_eq!(
            (two_all.total, two_all.rows.len(), two_all.omitted),
            (45, 45, 0)
        );
        assert!(
            two_all.rows[0]["line"].is_null(),
            "missing coordinates must never become file:0"
        );
        assert_eq!(
            cache.file_loads, 1,
            "a same-file batch hydrates its relevant facts once"
        );
        assert_eq!(
            cache.by_file.values().next().unwrap().len(),
            90,
            "resolved receivers and unrelated usages were filtered before hydration"
        );
    }
}

/// `greppy callees S` lists resolved direct callees and retained unresolved factory receivers.
pub(crate) fn dispatch_callees(
    symbol: Option<&str>,
    paths: &[String],
    code: bool,
    all: bool,
    json: bool,
    root: Option<&str>,
) -> Result<i32> {
    ensure_nav_json_mode(code, json)?;
    let query_symbol = symbol.unwrap_or("");
    let path_filters = prepare_query_path_filters(root, "callees", query_symbol, paths)?;
    let mut store = open_default_store_query_writer(root)?;
    maybe_reindex_stale(&mut store, root)?;
    let project = project_for(root)?;
    let graph_gate_extra = serde_json::json!({
        "symbol": query_symbol,
        "symbol_found": false,
        "all": all,
    });
    if let Some(code) = graph_stale_gate(
        &store,
        root,
        &project,
        "callees",
        json,
        graph_gate_extra.clone(),
        "hits",
    )? {
        return Ok(code);
    }
    if let Some(code) = provider_policy_graph_gate(
        &store,
        root,
        &project,
        "callees",
        json,
        graph_gate_extra,
        "hits",
    )? {
        return Ok(code);
    }
    let sources = resolve_related_nodes(&store, symbol)?;
    if let Some(symbol) = symbol {
        if json {
            ensure_unambiguous_target(&store, symbol, &sources)?;
        } else {
            let repo_root = resolve_root(root)?;
            if let Some(code) = nav_refuse_non_callable(
                &store,
                &repo_root,
                symbol,
                &sources,
                NavDirection::Outgoing,
            )? {
                return Ok(code);
            }
            if let Some(code) = nav_refuse_ambiguous(&store, symbol, &sources)? {
                return Ok(code);
            }
        }
    }
    if sources.is_empty() {
        if json {
            let project = project_for(root)?;
            nav_counts_json(
                &store,
                root,
                "callees",
                query_symbol,
                &project,
                false,
                0,
                0,
                all,
                Vec::new(),
            )?;
            return Ok(1);
        }
        nav_report_missing(&store, &project, query_symbol);
        return Ok(1);
    }
    let unresolved_factories = FactoryReceiverCache::default().page(
        &store,
        &sources,
        factory_receiver_limit(code, all),
        |path| path_filters.matches(path),
    )?;
    // Aggregate direct callees across the resolved source nodes, keyed on
    // the callee node id so a callee reached from both a Struct and its
    // Impl is printed once. BTreeMap keeps the output id-ordered. We keep
    // the full node so `--code` can read its source span.
    let mut callees: std::collections::BTreeMap<i64, greppy_store::Node> =
        std::collections::BTreeMap::new();
    let callee_sources = callee_source_ids_for_symbols(&store, &project, &sources)?;
    for src in &callee_sources {
        for step in greppy_search::callees_of(&store, *src)? {
            if let Some(n) = step.node {
                callees.entry(step.node_id).or_insert(n);
            }
        }
    }
    callees.retain(|_, node| path_filters.matches(&node.file_path));
    if callees.is_empty() {
        if json {
            let project = project_for(root)?;
            nav_counts_json_with_expand(
                &store,
                root,
                "callees",
                query_symbol,
                &project,
                true,
                0,
                0,
                all,
                Vec::new(),
                None,
                &UnresolvedReceiverReport::none(),
                Some(&unresolved_factories),
            )?;
            return Ok(0);
        }
        print_unresolved_factory_receivers(&unresolved_factories, query_symbol);
        let keeps = |file: &str| path_filters.matches(file);
        if crate::possible::print_possible_callees(&store, &callee_sources, keeps, all)? > 0 {
            return Ok(0);
        }
        if path_filters.is_empty() {
            println!("no resolved indexed callees; external or unresolved calls may still exist");
            println!("inspect source with: greppy read {query_symbol}");
        } else {
            println!(
                "no resolved indexed callees under path filter: {}",
                path_filters.shown()
            );
            println!("external, unresolved or filtered calls may still exist; inspect source with: greppy read {query_symbol}");
        }
        return Ok(0);
    }
    let total = callees.len();
    let cap = cli_result_limit_unless_all(if code { CODE_NAV_LIMIT } else { NAV_LIMIT }, all);
    let shown = total.min(cap);
    let expand = if json && !all && !code {
        let rows = callees
            .values()
            .map(|n| ExpandEvidenceNode {
                title: display_node_name(n),
                node: n,
                site_lines: Vec::new(),
                extra_json: serde_json::json!({"role": "callee"}),
            })
            .collect::<Vec<_>>();
        insert_nav_expand_pack(
            &store,
            root,
            &project,
            "callees",
            query_symbol,
            total,
            &rows,
        )
    } else {
        None
    };
    if json {
        let project = project_for(root)?;
        let hits = callees.values().take(shown).map(node_hit_json).collect();
        nav_counts_json_with_expand(
            &store,
            root,
            "callees",
            query_symbol,
            &project,
            true,
            total,
            shown,
            all,
            hits,
            expand.as_ref(),
            &UnresolvedReceiverReport::none(),
            Some(&unresolved_factories),
        )?;
        return Ok(0);
    }
    // Mirror image of `who-calls`: the caller is known, so the new information
    // is where the callee lives — its definition, which is also what `--code`
    // prints.
    let repo_root = resolve_root(root)?;
    let mut sources: std::collections::HashMap<String, Option<Vec<String>>> = Default::default();
    let mut rows = Vec::with_capacity(callees.len());
    for n in callees.values() {
        if is_synthetic_file_anchor(&n.label, &n.name, &n.qualified_name) {
            continue;
        }
        let lines = sources
            .entry(n.file_path.clone())
            .or_insert_with(|| nav_file_lines(&repo_root, &n.file_path));
        rows.push(NavAnswerRow {
            file: n.file_path.clone(),
            line: n.start_line.max(1) as u32,
            span: (
                n.start_line.max(1) as u32,
                n.end_line.max(n.start_line).max(1) as u32,
            ),
            name: nav_short_name(n),
            test: nav_is_test(lines.as_ref(), n),
        });
    }
    print_nav_rows(&repo_root, "callees", &mut rows, code, all);
    print_unresolved_factory_receivers(&unresolved_factories, query_symbol);
    let keeps = |file: &str| path_filters.matches(file);
    crate::possible::print_possible_callees(&store, &callee_sources, keeps, all)?;
    Ok(0)
}

/// One edge in a concrete `path` answer. The source definition supplies the
/// file and the edge supplies the line: together they name the editable call
/// site. The target supplies the short name printed beside that address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NavPathStep {
    source_id: i64,
    target_id: i64,
    file: String,
    line: u32,
    name: String,
}

/// A prefix tree made from concrete simple paths. Converged suffixes remain in
/// each branch because only prefixes are merged.
#[derive(Debug)]
pub(crate) struct NavPathBranch {
    step: NavPathStep,
    children: Vec<NavPathBranch>,
}

/// Minimum outgoing distance from every discovered predecessor to `target`.
/// The text walk uses this only to discard branches that cannot end at the
/// requested target; it never changes or filters graph edges that do reach it.
pub(crate) fn nav_path_distances_to(
    store: &greppy_store::Store,
    target: i64,
    edge_type: &str,
    max_hops: usize,
) -> Result<std::collections::HashMap<i64, usize>> {
    let mut distances = std::collections::HashMap::new();
    distances.insert(target, 0);
    let mut frontier = std::collections::VecDeque::from([(target, 0usize)]);
    while let Some((node, hops)) = frontier.pop_front() {
        if hops >= max_hops {
            continue;
        }
        for edge in store.incoming_edges(node, Some(edge_type), 1024)? {
            if let std::collections::hash_map::Entry::Vacant(slot) = distances.entry(edge.source_id)
            {
                slot.insert(hops + 1);
                frontier.push_back((edge.source_id, hops + 1));
            }
        }
    }
    Ok(distances)
}

/// Add the first source location for every matching raw edge in one file.
///
/// Resolved edges collapse repeated calls from one definition to one target,
/// so their `line` property is only the last occurrence inserted. Raw edges
/// retain every occurrence. Loading them through the existing
/// `(project, file_path)` index keeps `path` proportional to the files on the
/// candidate paths instead of sorting every raw edge in a large project.
pub(crate) fn nav_path_first_sites_for_file(
    store: &greppy_store::Store,
    project: &str,
    edge_type: &str,
    file_path: &str,
    sites: &mut std::collections::HashMap<(String, String), u32>,
) -> Result<()> {
    for edge in store.list_raw_edges_for_file(project, file_path)? {
        if edge.edge_type != edge_type {
            continue;
        }
        let Some(line) = edge
            .properties
            .get("line")
            .and_then(serde_json::Value::as_u64)
            .map(|line| line as u32)
        else {
            continue;
        };
        sites
            .entry((edge.source_qname, edge.target_qname))
            .and_modify(|first: &mut u32| *first = (*first).min(line))
            .or_insert(line);
    }
    Ok(())
}

/// Collect at most eight simple paths in deterministic call-site order. The
/// endpoint is accepted even when it is already on the current stack, which is
/// what makes `--from A --to A` ask for a real cycle instead of inventing the
/// zero-edge path returned by the lower-level shortest-path query.
#[allow(clippy::too_many_arguments)]
pub(crate) fn nav_collect_paths(
    store: &greppy_store::Store,
    current: i64,
    target: i64,
    edge_type: &str,
    max_hops: usize,
    distances: &std::collections::HashMap<i64, usize>,
    project: &str,
    first_sites: &mut std::collections::HashMap<(String, String), u32>,
    loaded_site_files: &mut std::collections::HashSet<String>,
    nodes: &mut std::collections::HashMap<i64, greppy_store::Node>,
    stack: &mut std::collections::HashSet<i64>,
    path: &mut Vec<NavPathStep>,
    paths: &mut Vec<Vec<NavPathStep>>,
    capped: &mut bool,
) -> Result<()> {
    const PATH_LIMIT: usize = 8;
    if path.len() >= max_hops || paths.len() >= PATH_LIMIT {
        *capped |= paths.len() >= PATH_LIMIT;
        return Ok(());
    }
    let source = match nodes.get(&current) {
        Some(source) => source.clone(),
        None => {
            let Some(source) = store.get_node(current)? else {
                return Ok(());
            };
            nodes.insert(current, source.clone());
            source
        }
    };

    if loaded_site_files.insert(source.file_path.clone()) {
        nav_path_first_sites_for_file(store, project, edge_type, &source.file_path, first_sites)?;
    }

    let mut next_steps = Vec::new();
    for edge in store.outgoing_edges(current, Some(edge_type), 1024)? {
        let Some(target_node) = store.get_node(edge.target_id)? else {
            continue;
        };
        let line = first_sites
            .get(&(
                source.qualified_name.clone(),
                target_node.qualified_name.clone(),
            ))
            .copied()
            .or_else(|| {
                edge.properties
                    .get("line")
                    .and_then(serde_json::Value::as_u64)
                    .map(|line| line as u32)
            })
            .unwrap_or_else(|| source.start_line.max(1) as u32);
        nodes
            .entry(edge.target_id)
            .or_insert_with(|| target_node.clone());
        next_steps.push(NavPathStep {
            source_id: edge.source_id,
            target_id: edge.target_id,
            file: source.file_path.clone(),
            line,
            name: nav_short_name(&target_node),
        });
    }
    next_steps.sort_by(|left, right| {
        left.line
            .cmp(&right.line)
            .then_with(|| left.file.cmp(&right.file))
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.target_id.cmp(&right.target_id))
    });

    for step in next_steps {
        if paths.len() >= PATH_LIMIT {
            *capped = true;
            break;
        }
        let next_hops = path.len() + 1;
        if step.target_id != target {
            if stack.contains(&step.target_id) {
                continue;
            }
            let Some(remaining) = distances.get(&step.target_id) else {
                continue;
            };
            if next_hops + remaining > max_hops {
                continue;
            }
        }
        path.push(step.clone());
        if step.target_id == target {
            paths.push(path.clone());
            if paths.len() >= PATH_LIMIT {
                *capped = true;
            }
        } else {
            stack.insert(step.target_id);
            nav_collect_paths(
                store,
                step.target_id,
                target,
                edge_type,
                max_hops,
                distances,
                project,
                first_sites,
                loaded_site_files,
                nodes,
                stack,
                path,
                paths,
                capped,
            )?;
            stack.remove(&step.target_id);
        }
        path.pop();
    }
    Ok(())
}

pub(crate) fn nav_insert_path(tree: &mut Vec<NavPathBranch>, path: &[NavPathStep]) {
    let Some((step, rest)) = path.split_first() else {
        return;
    };
    let index = match tree.iter().position(|branch| branch.step == *step) {
        Some(index) => index,
        None => {
            tree.push(NavPathBranch {
                step: step.clone(),
                children: Vec::new(),
            });
            tree.len() - 1
        }
    };
    nav_insert_path(&mut tree[index].children, rest);
}

pub(crate) fn nav_print_path_tree(branches: &[NavPathBranch], depth: usize) {
    for branch in branches {
        println!(
            "{}{}:{}  {}",
            "  ".repeat(depth),
            branch.step.file,
            branch.step.line,
            branch.step.name
        );
        nav_print_path_tree(&branch.children, depth + 1);
    }
}

/// `greppy path --from A --to B [--edge CALLS]` — print every simple path
/// between two unambiguous symbols as one prefix tree. The root is `A` at its
/// definition. Every other row is an edge: the call site inside its parent and
/// the short name of what is called there.
pub(crate) fn dispatch_path(
    from: Option<&str>,
    to: Option<&str>,
    edge: &str,
    json: bool,
    root: Option<&str>,
) -> Result<i32> {
    let from = from.map(str::trim).filter(|s| !s.is_empty());
    let to = to.map(str::trim).filter(|s| !s.is_empty());
    let (Some(from), Some(to)) = (from, to) else {
        return Err(Error::Invalid(
            "path requires both --from <SYMBOL> and --to <SYMBOL>".into(),
        ));
    };
    let edge_upper = edge.trim().to_ascii_uppercase();
    if edge_upper.is_empty() {
        return Err(Error::Invalid("path --edge must not be empty".into()));
    }

    let mut store = open_default_store(root)?;
    maybe_reindex_stale(&mut store, root)?;
    let project = project_for(root)?;
    let max_hops = greppy_search::MAX_REACH_HOPS;
    let graph_gate_extra = serde_json::json!({
        "from": from,
        "to": to,
        "from_found": false,
        "to_found": false,
        "path_found": false,
        "reason": "skipped_stale_index",
        "scope": "shortest_path",
        "direction": "outgoing",
        "edge_type": &edge_upper,
        "max_hops": max_hops,
        "hops": serde_json::Value::Null,
    });
    if let Some(code) = graph_stale_gate_for_edges(
        &store,
        root,
        &project,
        "path",
        &[edge_upper.as_str()],
        json,
        graph_gate_extra.clone(),
        "steps",
    )? {
        return Ok(code);
    }
    if let Some(code) = provider_policy_graph_gate_for_edges(
        &store,
        root,
        &project,
        "path",
        &[edge_upper.as_str()],
        json,
        serde_json::json!({
            "from": from,
            "to": to,
            "from_found": false,
            "to_found": false,
            "path_found": false,
            "reason": "skipped_incomplete_provider",
            "scope": "shortest_path",
            "direction": "outgoing",
            "edge_type": &edge_upper,
            "max_hops": max_hops,
            "hops": serde_json::Value::Null,
        }),
        "steps",
    )? {
        return Ok(code);
    }

    // JSON remains the existing single-shortest-path contract. The text surface
    // below is deliberately separate so changing its edge-oriented shape cannot
    // alter any field in path's stable machine-readable response.
    if json {
        let from_id = resolve_symbol_id(&store, Some(from))?;
        let to_id = resolve_symbol_id(&store, Some(to))?;
        let Some(from_id) = from_id else {
            path_counts_json(
                &store,
                root,
                from,
                to,
                &project,
                false,
                to_id.is_some(),
                None,
                PathJsonMeta {
                    edge_type: &edge_upper,
                    max_hops,
                    reason: Some("missing_from"),
                },
            )?;
            return Ok(1);
        };
        let Some(to_id) = to_id else {
            path_counts_json(
                &store,
                root,
                from,
                to,
                &project,
                true,
                false,
                None,
                PathJsonMeta {
                    edge_type: &edge_upper,
                    max_hops,
                    reason: Some("missing_to"),
                },
            )?;
            return Ok(1);
        };
        let path = greppy_search::path_query(
            &store,
            from_id,
            to_id,
            greppy_search::ReachDirection::Outgoing,
            &edge_upper,
            max_hops,
        )?;
        let reason = if path.is_some() {
            None
        } else {
            Some("no_path")
        };
        path_counts_json(
            &store,
            root,
            from,
            to,
            &project,
            true,
            true,
            path.as_ref(),
            PathJsonMeta {
                edge_type: &edge_upper,
                max_hops,
                reason,
            },
        )?;
        return Ok(if path.is_some() { 0 } else { 1 });
    }

    let repo_root = resolve_root(root)?;
    let from_nodes = resolve_related_nodes(&store, Some(from))?;
    if let Some(code) = nav_refuse_non_callable(
        &store,
        &repo_root,
        from,
        &from_nodes,
        NavDirection::Incoming,
    )? {
        return Ok(code);
    }
    if let Some(code) = nav_refuse_ambiguous(&store, from, &from_nodes)? {
        return Ok(code);
    }
    if from_nodes.is_empty() {
        nav_report_missing(&store, &project, from);
        return Ok(1);
    }

    let to_nodes = resolve_related_nodes(&store, Some(to))?;
    if let Some(code) =
        nav_refuse_non_callable(&store, &repo_root, to, &to_nodes, NavDirection::Incoming)?
    {
        return Ok(code);
    }
    if let Some(code) = nav_refuse_ambiguous(&store, to, &to_nodes)? {
        return Ok(code);
    }
    if to_nodes.is_empty() {
        nav_report_missing(&store, &project, to);
        return Ok(1);
    }

    let Some(from_id) = resolve_symbol_id(&store, Some(from))? else {
        nav_report_missing(&store, &project, from);
        return Ok(1);
    };
    let Some(to_id) = resolve_symbol_id(&store, Some(to))? else {
        nav_report_missing(&store, &project, to);
        return Ok(1);
    };
    let Some(start) = store.get_node(from_id)? else {
        nav_report_missing(&store, &project, from);
        return Ok(1);
    };

    let distances = nav_path_distances_to(&store, to_id, &edge_upper, max_hops)?;
    let mut first_sites = std::collections::HashMap::new();
    let mut loaded_site_files = std::collections::HashSet::new();
    let mut nodes = std::collections::HashMap::from([(from_id, start.clone())]);
    let mut stack = std::collections::HashSet::from([from_id]);
    let mut current_path = Vec::new();
    let mut paths = Vec::new();
    let mut capped = false;
    nav_collect_paths(
        &store,
        from_id,
        to_id,
        &edge_upper,
        max_hops,
        &distances,
        &project,
        &mut first_sites,
        &mut loaded_site_files,
        &mut nodes,
        &mut stack,
        &mut current_path,
        &mut paths,
        &mut capped,
    )?;
    if paths.is_empty() {
        let names = (from, to);
        if edge_upper != "CALLS"
            || !crate::possible::print_possible_path(&store, &start, to_id, names, max_hops)?
        {
            println!("no path from {from} to {to}");
        }
        return Ok(0);
    }

    println!(
        "{}:{}  {}",
        start.file_path,
        start.start_line.max(1),
        nav_short_name(&start)
    );
    let mut tree = Vec::new();
    for path in &paths {
        nav_insert_path(&mut tree, path);
    }
    nav_print_path_tree(&tree, 1);
    if capped {
        println!("at least 8 paths shown");
    }
    Ok(0)
}
