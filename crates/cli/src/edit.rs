//! The edit grammar and the verbs that carry it out.
//!
//! Split out of `lib.rs`, which had grown to 26,400 lines: the module still
//! reaches every private helper there through `use super::*`, and nothing about
//! the behaviour changes.

use super::*;

pub(crate) fn dispatch_edit(command: EditCommand, json: bool, root: Option<&str>) -> Result<i32> {
    match dispatch_edit_inner(command, json, root) {
        Err(error @ Error::Invalid(_)) => {
            if json {
                let refusal = EditRefusal::new("INVALID_REQUEST", error.to_string(), 20);
                println!("{}", edit_refusal_json(&refusal, None));
            } else {
                eprintln!("greppy: {error}");
            }
            Ok(20)
        }
        result => result,
    }
}

pub(crate) fn dispatch_edit_inner(
    command: EditCommand,
    json: bool,
    root: Option<&str>,
) -> Result<i32> {
    let root_path = resolve_root(root)?;
    let file_base = resolve_file_operand_base(root, &root_path);
    if let EditCommand::Write {
        path, new, dry_run, ..
    } = &command
    {
        if let Some(target) = scratch_write_target(&root_path, &file_base, path) {
            return write_scratch_file(&target, new.clone(), *dry_run, json);
        }
    }
    // Symbol selectors depend on the structural graph. Heal workspace drift
    // before taking the edit transaction lock: structural publication owns its
    // own workspace-store writer locks, and waiting for it while holding the
    // edit journal lock would invert the transaction order. The resolver still
    // re-reads the selected file and publishes with its existing CAS checks.
    if matches!(
        &command,
        EditCommand::Replace { .. } | EditCommand::Delete { .. } | EditCommand::Rename { .. }
    ) {
        crate::freshness::wait_for_the_whole_index();
        let mut store = open_default_store_query_writer(root)?;
        maybe_reindex_stale(&mut store, root)?;
        let project = project_for(root)?;
        let decision =
            freshness_serve_decision_with_policy(&store, root, &project, true, false, true);
        // A query may answer from an index whose refresh admission deferred;
        // a symbol edit may not: its reference sites come from the graph.
        let served_stale = decision
            .freshness()
            .get("served_stale")
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        if served_stale || matches!(decision, FreshnessServe::Refuse(_)) {
            return Err(Error::Index(indexed_stale_skip_message(
                "symbol edit",
                decision.freshness(),
            )));
        }
    }
    // Each literal edit owns its target file through planning and publication.
    // Disjoint files share a compatibility barrier, while workspace-wide verbs
    // own it exclusively. Pending records are private; undo-stack append is short.
    // A dry run must remain free of journal/lock side effects.
    let dry_run = match &command {
        EditCommand::Replace { dry_run, .. }
        | EditCommand::ReplaceText { dry_run, .. }
        | EditCommand::ReplaceLines { dry_run, .. }
        | EditCommand::ReplaceSpan { dry_run, .. }
        | EditCommand::Write { dry_run, .. }
        | EditCommand::Delete { dry_run, .. }
        | EditCommand::DeleteLines { dry_run, .. }
        | EditCommand::InsertLines { dry_run, .. }
        | EditCommand::Rename { dry_run, .. }
        | EditCommand::Undo { dry_run, .. }
        | EditCommand::Patch { dry_run, .. } => *dry_run,
    };
    let _transaction_lock = if dry_run {
        None
    } else {
        let journal = ensured_workspace_store_path(&root_path)?.with_file_name(EDIT_JOURNAL_DIR);
        Some(acquire_edit_command_locks(&journal, &command, &file_base)?)
    };
    Ok(dispatch_edit_grammar(command, json, root, &root_path, &file_base)?.0)
}

struct EditCommandLocks {
    _barrier: greppy_core::cache::FileLock,
    _files: Vec<greppy_core::cache::FileLock>,
}

fn edit_lock_until(
    journal: &std::path::Path,
    name: &str,
    mode: greppy_core::cache::LockMode,
    deadline: std::time::Instant,
) -> Result<greppy_core::cache::FileLock> {
    loop {
        if let Some(lock) = greppy_core::cache::acquire_named_lock_in(journal, name, mode, true)
            .map_err(|error| Error::io("acquire edit coordination lock", error))?
        {
            return Ok(lock);
        }
        if std::time::Instant::now() >= deadline {
            return Err(Error::Lock(format!(
                "edit could not obtain {name} within its 120-second coordination deadline; nothing written"
            )));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

// Resolve existing aliases and normalize not-yet-created paths before naming
// the file lock. The grammar still performs its full path/syntax/CAS checks
// after this lock is acquired, so no pre-wait snapshot is ever published.
fn edit_lock_identity(path: &std::path::Path) -> std::path::PathBuf {
    // Existing paths must resolve symlinks before interpreting `..`, exactly
    // like file reads; lexical folding first can give one target two locks.
    if let Ok(identity) = path.canonicalize() {
        return identity;
    }
    let mut ancestor = path;
    let mut tail = Vec::new();
    while ancestor.canonicalize().is_err() {
        let Some(name) = ancestor.file_name() else {
            return path.to_path_buf();
        };
        tail.push(name.to_os_string());
        let Some(parent) = ancestor.parent() else {
            return path.to_path_buf();
        };
        ancestor = parent;
    }
    let mut identity = ancestor
        .canonicalize()
        .unwrap_or_else(|_| ancestor.to_path_buf());
    for name in tail.into_iter().rev() {
        identity.push(name);
    }
    identity
}

fn acquire_edit_command_locks(
    journal: &std::path::Path,
    command: &EditCommand,
    file_base: &std::path::Path,
) -> Result<EditCommandLocks> {
    let file = match command {
        EditCommand::ReplaceText { file, .. }
        | EditCommand::ReplaceLines { file, .. }
        | EditCommand::DeleteLines { file, .. }
        | EditCommand::InsertLines { file, .. } => Some(file.as_str()),
        EditCommand::Write { path, .. } => Some(path.as_str()),
        _ => None,
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    // Old clients and workspace-wide operations take this same barrier
    // exclusively; literal edits share it and coordinate only their target.
    let mode = if file.is_some() {
        greppy_core::cache::LockMode::Shared
    } else {
        greppy_core::cache::LockMode::Exclusive
    };
    let barrier = edit_lock_until(journal, "transaction", mode, deadline)?;
    let mut files = Vec::new();
    if let Some(file) = file {
        let operand = file_operand_path(file_base, file);
        // Write's resolver deliberately normalizes its create path lexically.
        // Follow that resolver's path semantics rather than the read semantics.
        let operand = if matches!(command, EditCommand::Write { .. }) {
            let mut normalized = std::path::PathBuf::new();
            for component in operand.components() {
                match component {
                    std::path::Component::CurDir => {}
                    std::path::Component::ParentDir => {
                        normalized.pop();
                    }
                    other => normalized.push(other.as_os_str()),
                }
            }
            normalized
        } else {
            operand
        };
        let identity = edit_lock_identity(&operand);
        let name = format!(
            "file-{}",
            edit_sha256_hex(identity.as_os_str().as_encoded_bytes())
        );
        files.push(edit_lock_until(
            journal,
            &name,
            greppy_core::cache::LockMode::Exclusive,
            deadline,
        )?);
    }
    Ok(EditCommandLocks {
        _barrier: barrier,
        _files: files,
    })
}

pub(crate) fn edit_sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

/// A minimal line-based unified diff for the full record. The byte ranges are
/// the precise answer; this is the readable view of the same change.
pub(crate) fn edit_unified_diff(path: &str, before: &[u8], after: &[u8]) -> String {
    let before_text = String::from_utf8_lossy(before);
    let after_text = String::from_utf8_lossy(after);
    let old_lines: Vec<&str> = before_text.lines().collect();
    let new_lines: Vec<&str> = after_text.lines().collect();
    let mut head = 0usize;
    while head < old_lines.len() && head < new_lines.len() && old_lines[head] == new_lines[head] {
        head += 1;
    }
    let mut tail = 0usize;
    while tail < old_lines.len() - head
        && tail < new_lines.len() - head
        && old_lines[old_lines.len() - 1 - tail] == new_lines[new_lines.len() - 1 - tail]
    {
        tail += 1;
    }
    let old_span = &old_lines[head..old_lines.len() - tail];
    let new_span = &new_lines[head..new_lines.len() - tail];
    let mut diff = format!("--- a/{path}\n+++ b/{path}\n");
    diff.push_str(&format!(
        "@@ -{},{} +{},{} @@\n",
        head + 1,
        old_span.len(),
        head + 1,
        new_span.len()
    ));
    for line in old_span {
        diff.push('-');
        diff.push_str(line);
        diff.push('\n');
    }
    for line in new_span {
        diff.push('+');
        diff.push_str(line);
        diff.push('\n');
    }
    diff
}

/// 1-based inclusive line span in `after` that differs from `before`.
/// The prefix/suffix scan is the one `edit_unified_diff` uses. `None` when
/// no line differs (including a trailing-newline-only change `lines()` ignores).
pub(crate) fn edit_changed_line_span(before: &[u8], after: &[u8]) -> Option<(usize, usize)> {
    let before_text = String::from_utf8_lossy(before);
    let after_text = String::from_utf8_lossy(after);
    let old_lines: Vec<&str> = before_text.lines().collect();
    let new_lines: Vec<&str> = after_text.lines().collect();
    let mut head = 0usize;
    while head < old_lines.len() && head < new_lines.len() && old_lines[head] == new_lines[head] {
        head += 1;
    }
    let mut tail = 0usize;
    while tail < old_lines.len().saturating_sub(head)
        && tail < new_lines.len().saturating_sub(head)
        && old_lines[old_lines.len() - 1 - tail] == new_lines[new_lines.len() - 1 - tail]
    {
        tail += 1;
    }
    let new_last = new_lines.len().saturating_sub(tail);
    if head >= new_last {
        let old_last = old_lines.len().saturating_sub(tail);
        if head >= old_last {
            return None;
        }
        // Pure deletion: the new file has no changed line of its own. Point at
        // the boundary where the lines were removed so the receipt still names one.
        let line = (head + 1).min(new_lines.len().max(1));
        return Some((line, line));
    }
    Some((head + 1, new_last))
}

pub(crate) fn edit_line_count(content: &[u8]) -> usize {
    if content.is_empty() {
        return 0;
    }
    let newlines = content.iter().filter(|byte| **byte == b'\n').count();
    if content.ends_with(b"\n") {
        newlines
    } else {
        newlines + 1
    }
}

pub(crate) fn edit_line_of_offset(content: &[u8], offset: usize) -> usize {
    content[..offset.min(content.len())]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        + 1
}

/// The 1-based inclusive line span a written region occupies.
pub(crate) fn edit_span_lines(content: &[u8], start: usize, length: usize) -> (usize, usize) {
    let first = edit_line_of_offset(content, start);
    if length == 0 {
        return (first, first);
    }
    let last = first
        + content[start..start + length - 1]
            .iter()
            .filter(|byte| **byte == b'\n')
            .count();
    (first, last)
}

pub(crate) fn edit_strip_trailing_newline(content: &[u8], range: (usize, usize)) -> (usize, usize) {
    let (start, mut end) = range;
    if end > start && content[end - 1] == b'\n' {
        end -= 1;
        if end > start && content[end - 1] == b'\r' {
            end -= 1;
        }
    }
    (start, end)
}

/// Extend a line-oriented span over the newline that ends it, so a deletion
/// removes the line rather than leaving an empty one behind.
pub(crate) fn edit_extend_over_newline(content: &[u8], range: (usize, usize)) -> (usize, usize) {
    let (start, mut end) = range;
    if end < content.len() && content[end] == b'\r' {
        end += 1;
    }
    if end < content.len() && content[end] == b'\n' {
        end += 1;
    }
    (start, end)
}

pub(crate) fn edit_find_all(haystack: &[u8], needle: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if needle.is_empty() || needle.len() > haystack.len() {
        return out;
    }
    let mut index = 0usize;
    while index + needle.len() <= haystack.len() {
        if &haystack[index..index + needle.len()] == needle {
            out.push((index, index + needle.len()));
            index += needle.len();
        } else {
            index += 1;
        }
    }
    out
}

/// Splice every edit in one pass and report, for each of them, the byte range
/// it occupies in the RESULT. `--expect N` writes N spans and the report has to
/// name all of them, so the offsets are collected while they are still exact
/// rather than recomputed from the old content afterwards.
pub(crate) fn edit_splice(
    content: &[u8],
    edits: &mut [(usize, usize, Vec<u8>)],
) -> (Vec<u8>, Vec<(usize, usize)>) {
    edits.sort_by_key(|(start, _, _)| *start);
    let mut out = Vec::with_capacity(content.len());
    let mut written = Vec::with_capacity(edits.len());
    let mut cursor = 0usize;
    for (start, end, replacement) in edits.iter() {
        out.extend_from_slice(&content[cursor..*start]);
        let at = out.len();
        out.extend_from_slice(replacement);
        written.push((at, out.len()));
        cursor = *end;
    }
    out.extend_from_slice(&content[cursor..]);
    (out, written)
}

/// Turn result byte ranges into the exact line runs a compact receipt names.
/// Two writes on adjacent lines are one contiguous run; disjoint writes retain
/// the comma that proves the edit did not touch the lines between them.
pub(crate) fn edit_line_span_runs(
    content: &[u8],
    ranges: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    let spans: Vec<(usize, usize)> = ranges
        .iter()
        .map(|(start, end)| {
            let start = (*start).min(content.len());
            let end = (*end).min(content.len()).max(start);
            edit_span_lines(content, start, end - start)
        })
        .collect();
    edit_merge_line_spans(spans)
}

pub(crate) fn edit_merge_line_spans(mut spans: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    spans.sort_unstable();
    let mut runs: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (first, last) in spans {
        if let Some(run) = runs.last_mut() {
            if first <= run.1.saturating_add(1) {
                run.1 = run.1.max(last);
                continue;
            }
        }
        runs.push((first, last));
    }
    runs
}

pub(crate) fn edit_format_line_address(file: &str, spans: &[(usize, usize)]) -> String {
    let suffix = spans
        .iter()
        .map(|(first, last)| {
            if first == last {
                first.to_string()
            } else {
                format!("{first}-{last}")
            }
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("{file}:{suffix}")
}

pub(crate) fn edit_exact_address(file: &str, content: &[u8], ranges: &[(usize, usize)]) -> String {
    edit_format_line_address(file, &edit_line_span_runs(content, ranges))
}

/// The shared emitter has a single contiguous `span` slot. When an operation
/// has several sites (or several files), supply its exact compact lines as the
/// headline instead, preserving the same status words and transaction suffix.
pub(crate) fn edit_set_exact_receipt(
    record: &mut EditRecord,
    addresses: Vec<String>,
    exact_required: bool,
) {
    if !exact_required || addresses.is_empty() {
        return;
    }
    let short_id = record
        .transaction_id
        .as_deref()
        .map(|id| &id[..id.len().min(6)]);
    let lines = addresses
        .into_iter()
        .map(|address| {
            if record.already_as_sent {
                format!("applied, already as sent  {address}")
            } else {
                let word = if record.published {
                    "applied"
                } else {
                    "would apply"
                };
                if let Some(id) = short_id.filter(|_| record.published) {
                    format!("{word} {address}  {id}")
                } else {
                    format!("{word} {address}")
                }
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    record.headline = Some(lines);
}

/// Refuse a path that leaves the repository, whether by climbing out of it or
/// through a symlink that points out.
pub(crate) fn edit_guard_path(
    root_path: &std::path::Path,
    abs: &std::path::Path,
) -> EditResult<()> {
    match greppy_edit::publish::require_inside_workspace(root_path, abs) {
        Ok(_) => Ok(()),
        Err(Error::Io { .. }) => Err(EditRefusal::new(
            "file_not_found",
            format!("no file {}", abs.display()),
            10,
        )),
        Err(error) => Err(EditRefusal::new("path_outside_repo", error.to_string(), 17)),
    }
}

pub(crate) fn edit_read_file(
    root_path: &std::path::Path,
    file_base: &std::path::Path,
    file: &str,
) -> EditResult<(String, std::path::PathBuf, Vec<u8>)> {
    let abs = file_operand_path(file_base, file);
    if std::fs::symlink_metadata(&abs).is_err() {
        return Err(EditRefusal::new(
            "file_not_found",
            format!("no file `{file}`"),
            10,
        ));
    }
    edit_guard_path(root_path, &abs)?;
    let content = std::fs::read(&abs).map_err(|error| {
        EditRefusal::new("file_unreadable", format!("read {file}: {error}"), 10)
    })?;
    let workspace = root_path
        .canonicalize()
        .unwrap_or_else(|_| root_path.to_path_buf());
    let canonical_abs = abs.canonicalize().unwrap_or_else(|_| abs.clone());
    let rel = canonical_abs
        .strip_prefix(&workspace)
        .map(|relative| relative.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| file.to_string());
    Ok((rel, abs, content))
}

/// Resolve `--symbol S` against the graph for the file, then against the bytes
/// on disk for the span: the graph is a cache and the file is the truth, so a
/// definition that moved since indexing is still addressed correctly.
pub(crate) fn edit_resolve_symbol(
    root_path: &std::path::Path,
    root: Option<&str>,
    name: &str,
    path_filter: Option<&str>,
    want_body: bool,
) -> EditResult<ResolvedSpan> {
    let store = open_default_store_query_writer(root).map_err(|error| {
        EditRefusal::new(
            "symbol_not_found",
            format!("no symbol `{name}`: {error}"),
            10,
        )
    })?;
    let ids = resolve_exact_symbol_nodes(&store, Some(name)).map_err(|error| {
        EditRefusal::new(
            "symbol_not_found",
            format!("no symbol `{name}`: {error}"),
            10,
        )
    })?;
    let mut nodes = Vec::new();
    for id in &ids {
        if let Ok(Some(node)) = store.get_node(*id) {
            if node.file_path.is_empty() || node.start_line < 1 {
                continue;
            }
            if let Some(filter) = path_filter {
                let filter = filter.trim_start_matches("./");
                if !node.file_path.starts_with(filter) {
                    continue;
                }
            }
            nodes.push(node);
        }
    }
    // `--symbol S` names a definition. The graph also carries one synthetic
    // anchor per file, and its name is the file stem — so `pkg/greet.go`
    // answers to `greet` and turns an unambiguous edit into "2 definitions".
    // A file is addressed by `--file`, never by `--symbol`, so the anchor is
    // dropped whenever a real definition answered as well (rule 1: an argument
    // is never reinterpreted into a different question).
    if nodes
        .iter()
        .any(|node| !is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name))
    {
        nodes.retain(|node| {
            !is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name)
        });
    }
    if nodes.is_empty() {
        return Err(EditRefusal::new(
            "symbol_not_found",
            format!("no symbol `{name}`"),
            10,
        ));
    }
    let mut sites: Vec<(String, i64)> = nodes
        .iter()
        .map(|node| (node.file_path.clone(), node.start_line))
        .collect();
    sites.sort();
    sites.dedup();
    if sites.len() > 1 {
        let candidates: Vec<serde_json::Value> = nodes
            .iter()
            .map(|node| {
                serde_json::json!({
                    "qualified_name": node.qualified_name,
                    "path": node.file_path,
                    "line": node.start_line,
                })
            })
            .collect();
        let listed = nodes
            .iter()
            .map(|node| {
                format!(
                    "  {} {}:{}",
                    node.qualified_name, node.file_path, node.start_line
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        return Err(EditRefusal::new(
            "ambiguous_symbol",
            format!("`{name}` resolves to {} definitions\n{listed}", sites.len()),
            11,
        )
        .with("candidates", serde_json::json!(candidates)));
    }
    let node = &nodes[0];
    let abs = root_path.join(&node.file_path);
    edit_guard_path(root_path, &abs)?;
    let content = std::fs::read(&abs).map_err(|error| {
        EditRefusal::new(
            "file_unreadable",
            format!("read {}: {error}", node.file_path),
            10,
        )
    })?;
    let language = greppy_parser::language_of(node.file_path.as_ref(), &content);
    let (start_line, end_line) = edit_live_definition_lines(language, &content, node)
        .unwrap_or((node.start_line as usize, node.end_line as usize));
    let range = line_range_to_bytes(&content, start_line, end_line);
    let mut range = edit_strip_trailing_newline(&content, range);
    if want_body {
        let Some(body) = greppy_edit::verbs::body_range_within(language, &content, range) else {
            return Err(
                EditRefusal::new("no_body", format!("`{name}` has no body"), 13)
                    .with("symbol", serde_json::json!(name)),
            );
        };
        range = edit_strip_trailing_newline(&content, body);
    }
    Ok((node.file_path.clone(), abs, content, range))
}

/// Re-extract the definitions of one file and return the live line span of the
/// node the graph named. Falls back to the cached span when the language has no
/// extraction pass.
pub(crate) fn edit_live_definition_lines(
    language: greppy_edit::Language,
    content: &[u8],
    node: &greppy_store::Node,
) -> Option<(usize, usize)> {
    let extracted = greppy_parser::extract::extract(language, content, &node.file_path).ok()?;
    let exact = extracted
        .nodes
        .iter()
        .find(|candidate| candidate.qualified_name == node.qualified_name);
    let chosen = exact.or_else(|| {
        let mut by_name = extracted
            .nodes
            .iter()
            .filter(|candidate| candidate.name == node.name);
        let first = by_name.next()?;
        if by_name.next().is_some() {
            None
        } else {
            Some(first)
        }
    })?;
    Some((chosen.start_line as usize, chosen.end_line as usize))
}

pub(crate) fn edit_parse_line_range(spec: &str) -> EditResult<(usize, usize)> {
    let bad = || {
        EditRefusal::new(
            "invalid_selector",
            format!("--lines takes A:B, 1-based and both ends included; got `{spec}`"),
            20,
        )
    };
    let (first, last) = spec.split_once(':').unwrap_or((spec, spec));
    let first: usize = first.trim().parse().map_err(|_| bad())?;
    let last: usize = last.trim().parse().map_err(|_| bad())?;
    if first == 0 || last < first {
        return Err(bad());
    }
    Ok((first, last))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn edit_locate(
    spec: &WhereSpec,
    kind: SelectorKind,
    root: Option<&str>,
    root_path: &std::path::Path,
    file_base: &std::path::Path,
) -> EditResult<Located> {
    match kind {
        SelectorKind::Symbol => {
            let name = spec.symbol.as_deref().unwrap_or_default();
            let (rel, abs, content, range) =
                edit_resolve_symbol(root_path, root, name, spec.path.as_deref(), spec.body)?;
            Ok(Located {
                rel,
                abs,
                content,
                ranges: vec![range],
                kind,
                regex: None,
                needle: None,
            })
        }
        SelectorKind::Target => {
            let token = spec.target.as_deref().unwrap_or_default();
            let handle = greppy_edit::EditHandle::decode(token).map_err(|error| {
                EditRefusal::new(
                    "invalid_handle",
                    format!("not a usable handle: {error}"),
                    20,
                )
            })?;
            let handle_root = std::path::Path::new(&handle.workspace_root)
                .canonicalize()
                .unwrap_or_else(|_| std::path::PathBuf::from(&handle.workspace_root));
            let here = root_path
                .canonicalize()
                .unwrap_or_else(|_| root_path.to_path_buf());
            if handle_root != here {
                return Err(EditRefusal::new(
                    "foreign_handle",
                    format!(
                        "that handle was taken in {}, not in {}",
                        handle.workspace_root,
                        here.display()
                    ),
                    20,
                ));
            }
            let abs = if std::path::Path::new(&handle.path).is_absolute() {
                std::path::PathBuf::from(&handle.path)
            } else {
                root_path.join(&handle.path)
            };
            edit_guard_path(root_path, &abs)?;
            let content = std::fs::read(&abs).map_err(|error| {
                EditRefusal::new(
                    "file_unreadable",
                    format!("read {}: {error}", handle.path),
                    10,
                )
            })?;
            let range = handle.verify(&content).map_err(|_| {
                EditRefusal::new(
                    "stale_handle",
                    format!("{} changed since that handle was taken", handle.path),
                    12,
                )
            })?;
            let range = edit_strip_trailing_newline(&content, range);
            Ok(Located {
                rel: handle.path.clone(),
                abs,
                content,
                ranges: vec![range],
                kind,
                regex: None,
                needle: None,
            })
        }
        _ => {
            let file = spec.file.as_deref().unwrap_or_default();
            let (rel, abs, content, ranges, regex, needle) = match kind {
                SelectorKind::Lines => {
                    let (first, last) =
                        edit_parse_line_range(spec.lines.as_deref().unwrap_or_default())?;
                    let (rel, abs, content) = edit_read_file(root_path, file_base, file)?;
                    let total = edit_line_count(&content);
                    if last > total || first > total {
                        return Err(EditRefusal::new(
                            "range_out_of_bounds",
                            format!("{rel} has {total} line(s); {first}:{last} runs past its end"),
                            13,
                        ));
                    }
                    let range = line_range_to_bytes(&content, first, last);
                    let range = edit_strip_trailing_newline(&content, range);
                    (rel, abs, content, vec![range], None, None)
                }
                SelectorKind::Text => {
                    let needle = match (&spec.old, &spec.old_file) {
                        (Some(text), None) => text.as_bytes().to_vec(),
                        (None, Some(path)) => read_source_arg(path).map_err(|error| {
                            EditRefusal::new(
                                "invalid_selector",
                                format!("--old-file {path}: {error}"),
                                20,
                            )
                        })?,
                        _ => Vec::new(),
                    };
                    if needle.is_empty() {
                        return Err(EditRefusal::new(
                            "invalid_selector",
                            "--old is empty; empty text matches between every pair of characters",
                            20,
                        ));
                    }
                    let (rel, abs, content) = edit_read_file(root_path, file_base, file)?;
                    let ranges =
                        edit_find_all(&content, &source_text::encode_like(&content, &needle));
                    let shown = String::from_utf8_lossy(&needle).into_owned();
                    (rel, abs, content, ranges, None, Some(shown))
                }
                SelectorKind::Pattern => {
                    let pattern = spec.pattern.as_deref().unwrap_or_default();
                    let regex = regex::bytes::Regex::new(pattern).map_err(|error| {
                        EditRefusal::new(
                            "invalid_pattern",
                            format!("--pattern is not a regular expression: {error}"),
                            20,
                        )
                    })?;
                    let (rel, abs, content) = edit_read_file(root_path, file_base, file)?;
                    let ranges = regex
                        .find_iter(&content)
                        .map(|found| (found.start(), found.end()))
                        .collect();
                    (
                        rel,
                        abs,
                        content,
                        ranges,
                        Some(regex),
                        Some(pattern.to_string()),
                    )
                }
                SelectorKind::Symbol | SelectorKind::Target => unreachable!(),
            };
            Ok(Located {
                rel,
                abs,
                content,
                ranges,
                kind,
                regex,
                needle,
            })
        }
    }
}

/// Byte Levenshtein distance, stopping once every partial alignment already
/// exceeds `max_dist`. Similarity uses byte length, matching `str::len`.
fn levenshtein_within(left: &[u8], right: &[u8], max_dist: usize) -> bool {
    let (left, right) = if left.len() > right.len() {
        (right, left)
    } else {
        (left, right)
    };
    let mut prev: Vec<usize> = (0..=right.len()).collect();
    let mut curr = vec![0; right.len() + 1];
    for (i, &byte) in left.iter().enumerate() {
        curr[0] = i + 1;
        let mut row_min = curr[0];
        for (j, &other) in right.iter().enumerate() {
            let best = (curr[j] + 1)
                .min(prev[j + 1] + 1)
                .min(prev[j] + usize::from(byte != other));
            curr[j + 1] = best;
            row_min = row_min.min(best);
        }
        if row_min > max_dist {
            return false;
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[right.len()] <= max_dist
}

/// Whitespace-normalized lines match at similarity >= 0.8
/// (`1 - levenshtein/max_len`). Equality stays a fast path.
fn normalized_line_matches(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    let max_len = left.len().max(right.len());
    if max_len == 0 {
        return true;
    }
    let min_len = left.len().min(right.len());
    if min_len.saturating_mul(5) < max_len.saturating_mul(4) {
        return false;
    }
    let max_dist = max_len / 5;
    max_dist > 0 && levenshtein_within(left.as_bytes(), right.as_bytes(), max_dist)
}

fn pattern_has_regex_metacharacters(pattern: &str) -> bool {
    pattern.chars().any(|ch| {
        matches!(
            ch,
            '\\' | '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
        )
    })
}

/// Where an OLD text that matched nowhere most likely sits: the window of file
/// lines equal to OLD up to whitespace, or else the window whose
/// whitespace-normalized lines are similar (similarity >= 0.8) for at least
/// half of the lines, one of them substantive (>= 8 chars). Returns 1-based
/// inclusive lines, the window's exact text, and whether only whitespace
/// differs. Models that copy OLD from earlier ranged reads often get
/// indentation wrong; without this they re-read the same file again and again.
pub(crate) fn nearest_old_candidate(
    content: &[u8],
    needle: &str,
) -> Option<(usize, usize, String, bool)> {
    fn norm(line: &str) -> String {
        line.split_whitespace().collect::<Vec<_>>().join(" ")
    }
    let text = String::from_utf8_lossy(content);
    let lines: Vec<&str> = text.split('\n').collect();
    let wanted: Vec<String> = needle
        .trim_end_matches('\n')
        .split('\n')
        .map(norm)
        .collect();
    let n = wanted.len();
    if n == 0 || n > 200 || n > lines.len() || wanted.iter().all(|line| line.is_empty()) {
        return None;
    }
    let normalized: Vec<String> = lines.iter().map(|line| norm(line)).collect();
    let window = |start: usize| lines[start..start + n].join("\n");
    if let Some(start) =
        (0..=lines.len() - n).find(|&start| normalized[start..start + n] == wanted[..])
    {
        return Some((start + 1, start + n, window(start), true));
    }
    let mut best: Option<(usize, usize)> = None;
    for start in 0..=lines.len() - n {
        let mut equal = 0;
        let mut substantive = false;
        for (offset, line) in wanted.iter().enumerate() {
            if line.is_empty() {
                continue;
            }
            if normalized_line_matches(line, &normalized[start + offset]) {
                equal += 1;
                substantive |= line.len() >= 8;
            }
        }
        if substantive && equal * 2 >= n && best.is_none_or(|(_, score)| equal > score) {
            best = Some((start, equal));
        }
    }
    best.map(|(start, _)| (start + 1, start + n, window(start), false))
}

/// Shell quotes keep `\n` as two characters; in the v3 bench this was the
/// most common reason a multi-line OLD matched nothing.
const LITERAL_NEWLINE_HINT: &str = "\nOLD contains a literal backslash-n (`\\n`), which the shell passes as two characters, not a line break: put real line breaks inside the quotes, use $'…\\n…', or select the lines with `greppy replace-lines F A:B` and pass NEW on stdin with <<'EOF'.";

fn old_has_unexpanded_newline(needle: Option<&str>, content: &[u8]) -> bool {
    needle.is_some_and(|needle| needle.contains("\\n"))
        && !content.windows(2).any(|pair| pair == b"\\n")
}

fn pattern_zero_match_next(pattern: &str, rel: &str) -> String {
    format!("next: test the pattern with `greppy search-pattern {pattern} {rel}`")
}

fn append_nearest_old_hint(
    message: &mut String,
    located: &Located,
) -> Option<(usize, usize, bool)> {
    let (first, last, text, whitespace_only) = located
        .needle
        .as_deref()
        .and_then(|needle| nearest_old_candidate(&located.content, needle))?;
    let shown: Vec<&str> = text.split('\n').take(30).collect();
    message.push_str(&format!(
        "\n{} at {}:{first}-{last}; copy these lines exactly as OLD, or use: greppy replace-lines {} {first}:{last} [NEW]\n",
        if whitespace_only {
            "nearest match differs only in whitespace"
        } else {
            "closest similar lines"
        },
        located.rel,
        located.rel,
    ));
    message.push_str(&shown.join("\n"));
    if text.split('\n').count() > shown.len() {
        message.push_str("\n…");
    }
    Some((first, last, whitespace_only))
}

/// The number of matches a selector is allowed to have. `--old` and
/// `--pattern` search, so they can find none or many; every other selector
/// addresses exactly one span by construction.
pub(crate) fn edit_check_cardinality(located: &Located, expect: Option<usize>) -> EditResult<()> {
    if !matches!(located.kind, SelectorKind::Text | SelectorKind::Pattern) {
        return Ok(());
    }
    let expect = expect.unwrap_or(1);
    let count = located.ranges.len();
    if count != expect {
        // The count alone does not let a caller decide between "pass --expect N"
        // and "I anchored on the wrong text", so a text refusal names every
        // match line and the flag that would edit all of them.
        let mut message = match located.kind {
            SelectorKind::Text => {
                format!("OLD occurs {count} times, expected {expect} — nothing written")
            }
            SelectorKind::Pattern => {
                format!("the pattern occurs {count} times, expected {expect} — nothing written")
            }
            _ => unreachable!(),
        };
        // Every site with its line text (as before 0.4.2, `matches` keeps its
        // `file:line:col: text` strings), so a caller can tell which match it
        // meant; `match_lines` adds the bare line numbers.
        let sites: Vec<String> = located
            .ranges
            .iter()
            .take(20)
            .map(|(start, _)| {
                let ls = located.content[..*start]
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map(|i| i + 1)
                    .unwrap_or(0);
                let le = located.content[*start..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map(|i| *start + i)
                    .unwrap_or(located.content.len());
                format!(
                    "{}:{}:{}: {}",
                    located.rel,
                    edit_line_of_offset(&located.content, *start),
                    *start - ls + 1,
                    one_line_truncated(&String::from_utf8_lossy(&located.content[ls..le]), 200)
                )
            })
            .collect();
        for site in &sites {
            message.push_str("\n  ");
            message.push_str(site);
        }
        if located.kind == SelectorKind::Text && count > 0 {
            if count > sites.len() {
                message.push_str(&format!("\n  … {} more", count - sites.len()));
            }
            message.push_str(&format!(
                "\npass --expect {count} to change all of them, or extend OLD so it is unique"
            ));
        }
        if located.kind == SelectorKind::Pattern && count == 0 {
            let next =
                pattern_zero_match_next(located.needle.as_deref().unwrap_or(""), &located.rel);
            message.push('\n');
            message.push_str(&next);
        }
        let matches: Vec<serde_json::Value> =
            sites.iter().map(|site| serde_json::json!(site)).collect();
        let match_lines: Vec<serde_json::Value> = located
            .ranges
            .iter()
            .take(20)
            .map(|(start, _)| serde_json::json!({"line": edit_line_of_offset(&located.content, *start)}))
            .collect();
        let want_nearest = count == 0
            && (located.kind == SelectorKind::Text
                || located
                    .needle
                    .as_deref()
                    .is_some_and(|pattern| !pattern_has_regex_metacharacters(pattern)));
        let nearest = want_nearest
            .then(|| append_nearest_old_hint(&mut message, located))
            .flatten();
        let literal_newline = count == 0
            && located.kind == SelectorKind::Text
            && old_has_unexpanded_newline(located.needle.as_deref(), &located.content);
        if literal_newline {
            message.push_str(LITERAL_NEWLINE_HINT);
        }
        let mut refusal = EditRefusal::new("match_count", message, 13)
            .with("expected", serde_json::json!(expect))
            .with("count", serde_json::json!(count))
            .with("found", serde_json::json!(count))
            .with("matches", serde_json::json!(matches))
            .with("match_lines", serde_json::json!(match_lines));
        if located.kind == SelectorKind::Pattern && count == 0 {
            refusal = refusal.with(
                "next",
                serde_json::json!(pattern_zero_match_next(
                    located.needle.as_deref().unwrap_or(""),
                    &located.rel,
                )),
            );
        }
        if let Some((first, last, whitespace_only)) = nearest {
            refusal = refusal.with(
                "nearest",
                serde_json::json!({"lines": [first, last], "whitespace_only": whitespace_only}),
            );
        }
        return Err(refusal);
    }
    Ok(())
}

pub(crate) fn edit_expect_positive(expect: Option<usize>) -> EditResult<()> {
    if expect == Some(0) {
        return Err(EditRefusal::new(
            "invalid_expect",
            "--expect 0 asks for an edit that writes nothing",
            20,
        ));
    }
    Ok(())
}

/// There is exactly one stdin, so two arguments asking for it leave the
/// caller's intent unrecoverable — one of them would get nothing, or both would
/// get half. The collision is refused before any of them reads a byte.
/// A `write` below the system temp directory and outside the workspace is a
/// scratch file (a repro script, a probe). Refusing it made agents put such
/// files into the repository (v3 bench, F9), so it is written plainly: no
/// transaction, no undo, no index.
fn scratch_write_target(
    root_path: &std::path::Path,
    file_base: &std::path::Path,
    path: &str,
) -> Option<std::path::PathBuf> {
    let candidate = file_base.join(path);
    let parent = candidate.parent()?;
    let name = candidate.file_name()?;
    // The parent may not exist yet; resolve its nearest existing ancestor.
    let mut existing = parent.to_path_buf();
    let mut missing = Vec::new();
    while !existing.exists() {
        missing.push(existing.file_name()?.to_os_string());
        existing = existing.parent()?.to_path_buf();
    }
    if missing.iter().any(|part| part == "..") {
        return None;
    }
    let mut resolved = existing.canonicalize().ok()?;
    for part in missing.into_iter().rev() {
        resolved.push(part);
    }
    resolved.push(name);
    let root = root_path.canonicalize().ok()?;
    if resolved.starts_with(&root) {
        return None;
    }
    let scratch_roots = [std::env::temp_dir(), std::path::PathBuf::from("/tmp")];
    let scratch = scratch_roots
        .iter()
        .filter_map(|dir| dir.canonicalize().ok())
        .find(|dir| resolved.starts_with(dir) && resolved != *dir)?;
    // Another repository below the temp directory is not scratch space: a
    // write there still needs `--root` like any other workspace.
    let inside_repository = resolved
        .ancestors()
        .skip(1)
        .take_while(|dir| *dir != scratch)
        .any(|dir| dir.join(".git").exists());
    (!inside_repository).then_some(resolved)
}

fn write_scratch_file(
    target: &std::path::Path,
    new: Option<String>,
    dry_run: bool,
    json: bool,
) -> Result<i32> {
    let bytes = match edit_positional_payload(new, "NEW") {
        Ok(bytes) => bytes,
        Err(refusal) => {
            if json {
                println!("{}", edit_refusal_json(&refusal, None));
            } else {
                eprintln!("greppy: {}", refusal.message);
            }
            return Ok(refusal.exit);
        }
    };
    if std::fs::symlink_metadata(target).is_ok_and(|meta| meta.file_type().is_symlink()) {
        let message = format!(
            "refusing to write scratch file through a symlink: {}",
            target.display()
        );
        if json {
            let refusal = EditRefusal::new("scratch_symlink", message, 20);
            println!("{}", edit_refusal_json(&refusal, None));
        } else {
            eprintln!("greppy: {message}");
        }
        return Ok(20);
    }
    if !dry_run {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|source| Error::io("create scratch directory", source))?;
        }
        let staging = target.with_file_name(format!(
            ".{}.greppy-{}",
            target.file_name().unwrap_or_default().to_string_lossy(),
            std::process::id()
        ));
        std::fs::write(&staging, &bytes)
            .map_err(|source| Error::io("write scratch file", source))?;
        std::fs::rename(&staging, target).map_err(|source| {
            let _ = std::fs::remove_file(&staging);
            Error::io("publish scratch file", source)
        })?;
    }
    let verb = if dry_run { "would write" } else { "wrote" };
    if json {
        println!(
            "{}",
            serde_json::json!({
                "status": if dry_run { "dry_run" } else { "written" },
                "path": target.to_string_lossy(),
                "bytes": bytes.len(),
                "scratch": true,
            })
        );
    } else {
        println!(
            "{verb} {} ({} bytes) — scratch file outside the workspace: no undo, not indexed",
            target.display(),
            bytes.len()
        );
    }
    Ok(0)
}

pub(crate) fn edit_positional_payload(
    payload: Option<String>,
    name: &'static str,
) -> EditResult<Vec<u8>> {
    if let Some(payload) = payload {
        return Ok(payload.into_bytes());
    }
    use std::io::{IsTerminal, Read};
    if std::io::stdin().is_terminal() {
        return Err(EditRefusal::new(
            "content_missing",
            format!("no {name}: pass it as the final positional or pipe it on stdin"),
            20,
        ));
    }
    let mut bytes = Vec::new();
    std::io::stdin().read_to_end(&mut bytes).map_err(|error| {
        EditRefusal::new(
            "content_unreadable",
            format!("read {name} from stdin: {error}"),
            20,
        )
    })?;
    if bytes.is_empty() {
        return Err(EditRefusal::new(
            "content_missing",
            format!("no {name}: stdin was empty"),
            20,
        ));
    }
    Ok(bytes)
}

const SYNTAX_ALLOW_NEXT: &str = "next: make the whole change in one `greppy patch` so the file is valid at the end, or re-run with --allow-syntax-errors to write this intermediate state";

// A complete compiler-valid C file can exceed the preprocessor coverage of the
// tree-sitter grammar. Do not describe every refusal as an intermediate edit or
// suggest that submitting identical bytes through patch repairs that limitation.
const C_SYNTAX_REFUSAL_NEXT: &str = "next: this C check uses tree-sitter without compiler preprocessing; conditional compiler attributes may exceed parser coverage. Check the complete proposed file with your project's C compiler configuration. A compiler-valid file can still require a Greppy parser fix; rewriting the same bytes as one patch does not resolve a parser limitation";

const CPP_SYNTAX_REFUSAL_NEXT: &str = "next: check the complete proposed C++ file with your project's compiler configuration; this check uses tree-sitter and does not invoke a C++ compiler. If the compiler accepts these bytes, report the parser discrepancy; retrying the same bytes as one patch does not resolve a parser limitation";

fn syntax_allowance_message(path: &str, new_errors: usize, diagnostic: Option<&str>) -> String {
    match diagnostic.and_then(|diagnostic| diagnostic.split(" (").next()) {
        Some(point) => format!(
            "written with {new_errors} new syntax errors (first at {path}:{point}); allowed by --allow-syntax-errors"
        ),
        None => format!(
            "written with {new_errors} new syntax errors; allowed by --allow-syntax-errors"
        ),
    }
}

fn edit_record_note_syntax(record: &mut EditRecord, message: impl Into<String>) {
    if !record.published {
        return;
    }
    let message = message.into();
    record.notes.push(message.clone());
    record.extra.push(("message", serde_json::json!(message)));
}

/// Validate a candidate without writing it. Parser locations refer to the
/// proposed content, which may have different line numbers from the live file.
/// `Ok(Some(message))` means the caller allowed an increase and should report
/// `message` once the bytes are actually published.
fn edit_validate_syntax(
    path: &str,
    before: &[u8],
    after: &[u8],
    allow_syntax_errors: bool,
) -> EditResult<Option<String>> {
    let language =
        greppy_edit::txn::syntax_language_for_edit(std::path::Path::new(path), before, after);
    if !language.is_supported() {
        return Ok(None);
    }
    let (Some(before_counts), Some(counts)) = (
        greppy_edit::txn::syntax_counts(language, before),
        greppy_edit::txn::syntax_counts(language, after),
    ) else {
        return Ok(None);
    };
    if counts.errors <= before_counts.errors && counts.missing <= before_counts.missing {
        return Ok(None);
    }
    let new_errors = counts.errors.saturating_sub(before_counts.errors)
        + counts.missing.saturating_sub(before_counts.missing);
    let diagnostic = greppy_edit::txn::first_syntax_diagnostic(language, after);
    if allow_syntax_errors {
        return Ok(Some(syntax_allowance_message(
            path,
            new_errors,
            diagnostic.as_deref(),
        )));
    }
    if !greppy_edit::txn::refuses_edits(language) {
        return Ok(diagnostic.map(|point| {
            format!(
                "written; the {} parser stops at {path}:{point}. It does not know every \
                 dialect, so check only that place",
                language.name()
            )
        }));
    }
    let location = diagnostic
        .as_ref()
        .map(|item| format!("{path}:{item}"))
        .unwrap_or_else(|| path.to_string());
    let next = match language {
        greppy_edit::Language::C => C_SYNTAX_REFUSAL_NEXT,
        greppy_edit::Language::Cpp => CPP_SYNTAX_REFUSAL_NEXT,
        _ => SYNTAX_ALLOW_NEXT,
    };
    Err(EditRefusal::new(
        "invalid_result",
        format!(
            "refused: syntax validation failed in proposed {location}; \
             errors {} -> {}, missing nodes {} -> {} — nothing written. \
             Location refers to the proposed result, not the unchanged file\n\
             {next}",
            before_counts.errors, counts.errors, before_counts.missing, counts.missing
        ),
        13,
    )
    .with("next", serde_json::json!(next)))
}

/// The text receipt's first line. Names the symbol body that was replaced and
/// the lines that actually differ, so a model cannot read the whole-span echo
/// as "the body was swallowed".
fn edit_note_replaced_body(record: &mut EditRecord, symbol: &str) {
    if record.already_as_sent {
        return;
    }
    let (Some((full_first, full_last)), Some((changed_first, changed_last))) =
        (record.span, record.changed_span)
    else {
        return;
    };
    let verb = if record.published {
        "replaced"
    } else {
        "would replace"
    };
    record.summary = Some(format!(
        "{verb} body of {symbol} (lines {full_first}-{full_last}), changed lines {changed_first}-{changed_last}"
    ));
}

/// Publish one file and answer with the record the contract promises: the
/// file, every span it wrote, the resulting text, and a handle for the new
/// span so the next edit needs no `read` in between.
pub(crate) fn edit_publish(
    root_path: &std::path::Path,
    located: &Located,
    new_content: Vec<u8>,
    changed: Vec<(usize, usize)>,
    dry_run: bool,
    verify: bool,
    allow_syntax_errors: bool,
) -> EditResult<EditRecord> {
    let (first_start, first_end) = changed.first().copied().unwrap_or((0, 0));
    let first_end = first_end.min(new_content.len());
    let text = String::from_utf8_lossy(&new_content[first_start..first_end]).into_owned();
    let span = edit_span_lines(&new_content, first_start, first_end - first_start);
    let changed_span = edit_changed_line_span(&located.content, &new_content);
    let exact_required = changed.len() > 1;
    let exact_address = edit_exact_address(&located.rel, &new_content, &changed);
    let mut operation = EditOperation {
        file: located.rel.clone(),
        ranges: changed,
        result_span: Some(text.clone()),
        sha_before: Some(edit_sha256_hex(&located.content)),
        sha_after: Some(edit_sha256_hex(&new_content)),
        diff: Some(edit_unified_diff(
            &located.rel,
            &located.content,
            &new_content,
        )),
        ..EditOperation::default()
    };
    let mut record = EditRecord {
        files: vec![located.rel.clone()],
        span: Some(span),
        changed_span,
        text: Some(text),
        published: !dry_run,
        ..EditRecord::default()
    };
    if new_content == located.content {
        // A dry run never claims an application, even when the requested bytes
        // are already present. Its receipt remains `would apply`; the stronger
        // `applied, already as sent` wording is reserved for a non-dry call.
        record.already_as_sent = !dry_run;
        record.operations = vec![operation];
        edit_set_exact_receipt(&mut record, vec![exact_address], exact_required);
        if verify && !dry_run {
            let verification = edit_verify(root_path, &record.files);
            record.diagnostics = Some(verification.diagnostics.clone());
            record.verification = Some(verification);
        }
        return Ok(record);
    }
    let allowance = edit_validate_syntax(
        &located.rel,
        &located.content,
        &new_content,
        allow_syntax_errors,
    )?;
    if dry_run {
        // A handle addresses bytes on disk. A dry run wrote none, so handing
        // one back would hand back an address that is already stale.
        record.operations = vec![operation];
        edit_set_exact_receipt(&mut record, vec![exact_address], exact_required);
        return Ok(record);
    }
    let before_sha = edit_sha256_hex(&located.content);
    // The journal goes down before the write, so an edit that dies in between
    // leaves the evidence `recover` needs instead of a half-written file.
    let transaction = edit_journal_open(
        root_path,
        &[UndoBefore {
            rel: located.rel.clone(),
            content: Some(located.content.clone()),
        }],
    )?;
    edit_journal_crash_hook()?;
    if let Err(error) =
        greppy_edit::publish::publish_atomic(root_path, &located.abs, &new_content, &before_sha)
    {
        edit_journal_abort(root_path, transaction.as_deref());
        return Err(EditRefusal::new("publish_failed", error.to_string(), 16));
    }
    if let Some(id) = transaction {
        edit_journal_close(root_path, &id)?;
        record.transaction_id = Some(id);
    }
    let handle = greppy_edit::EditHandle::for_range(
        root_path,
        std::path::Path::new(&located.rel),
        &new_content,
        first_start,
        first_end,
    )
    .ok()
    .map(|handle| handle.encode());
    operation.handle = handle.clone();
    record.handle = handle;
    record.operations = vec![operation];
    if verify {
        let verification = edit_verify(root_path, &record.files);
        record.diagnostics = Some(verification.diagnostics.clone());
        record.verification = Some(verification);
    }
    edit_set_exact_receipt(&mut record, vec![exact_address], exact_required);
    if let Some(message) = allowance {
        edit_record_note_syntax(&mut record, message);
    }
    Ok(record)
}

fn edit_check_regex_replacement(regex: &regex::bytes::Regex, replacement: &[u8]) -> EditResult<()> {
    let mut at = 0;
    while at < replacement.len() {
        if replacement[at] != b'$' {
            at += 1;
            continue;
        }
        at += 1;
        if replacement.get(at) == Some(&b'$') {
            at += 1;
            continue;
        }
        let start;
        let end;
        if replacement.get(at) == Some(&b'{') {
            start = at + 1;
            let Some(close) = replacement[start..].iter().position(|b| *b == b'}') else {
                continue;
            };
            end = start + close;
            at = end + 1;
        } else {
            start = at;
            while replacement
                .get(at)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
            {
                at += 1;
            }
            end = at;
            if start == end {
                continue;
            }
        }
        let Ok(name) = std::str::from_utf8(&replacement[start..end]) else {
            // The byte-regex engine treats invalid UTF-8 in ${...} literally.
            continue;
        };
        let known = if let Ok(index) = name.parse::<usize>() {
            index < regex.captures_len()
        } else {
            regex
                .capture_names()
                .flatten()
                .any(|capture| capture == name)
        };
        if !known {
            return Err(EditRefusal::new(
                "unknown_replacement_capture",
                format!("--regex expands captures in NEW, but capture '{name}' does not exist in OLD; nothing written. Use $$ for a literal dollar sign, or omit --regex for a literal OLD pattern."),
                17,
            ));
        }
    }
    Ok(())
}

pub(crate) fn edit_op_replace(located: &Located, new_bytes: &[u8]) -> EditResult<EditedContent> {
    let new_bytes = &source_text::encode_like(&located.content, new_bytes)[..];
    if let Some(regex) = &located.regex {
        edit_check_regex_replacement(regex, new_bytes)?;
    }
    // A line-oriented span stops before the newline that ends its last line,
    // because that newline belongs to the file (see `SelectorKind::line_oriented`).
    // New text that carries one of its own would therefore add a blank line the
    // caller never wrote, so the span's own ending is the one that survives.
    let new_bytes = if located.kind.line_oriented() {
        let trimmed = new_bytes
            .strip_suffix(b"\n")
            .map(|text| text.strip_suffix(b"\r").unwrap_or(text));
        trimmed.unwrap_or(new_bytes)
    } else {
        new_bytes
    };
    let mut edits: Vec<(usize, usize, Vec<u8>)> = Vec::new();
    for (start, end) in &located.ranges {
        let replacement = match &located.regex {
            Some(regex) => {
                let mut expanded = Vec::new();
                if let Some(captures) = regex.captures_at(&located.content, *start) {
                    captures.expand(new_bytes, &mut expanded);
                } else {
                    expanded.extend_from_slice(new_bytes);
                }
                expanded
            }
            None => new_bytes.to_vec(),
        };
        edits.push((*start, *end, replacement));
    }
    Ok(edit_splice(&located.content, &mut edits))
}

/// Lines are replaced and deleted whole. What else is defined on them must
/// still be there afterwards: in `fn a() {} fn b() {}`, `delete b` took `a`
/// along and said that all was well.
fn edit_keeps_neighbours(located: &Located, symbol: &str, new_content: &[u8]) -> EditResult<()> {
    let (Some(&range), [_]) = (located.ranges.first(), &located.ranges[..]) else {
        return Ok(());
    };
    let line_of = |at: usize| {
        let before = &located.content[..at];
        before.iter().filter(|byte| **byte == b'\n').count() + 1
    };
    let (first, last) = (line_of(range.0), line_of(range.1.max(range.0 + 1) - 1));
    let language = greppy_parser::language_of(located.rel.as_ref(), &located.content);
    let definitions = |content: &[u8]| {
        greppy_parser::extract::extract(language, content, &located.rel)
            .map(|extracted| extracted.nodes)
            .unwrap_or_default()
    };
    let target = symbol.rsplit("::").next().unwrap_or(symbol);
    let target = target.split('#').next().unwrap_or(target);
    let target = target.rsplit('.').next().unwrap_or(target);
    let neighbours: Vec<_> = definitions(&located.content)
        .into_iter()
        .filter(|node| {
            let (start, end) = (node.start_line as usize, node.end_line as usize);
            [start, end].iter().any(|line| [first, last].contains(line))
                && node.name != target
                && is_addressable_definition_label(&node.label)
                && !is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name)
        })
        .collect();
    if neighbours.is_empty() {
        return Ok(());
    }
    let places =
        |name: &str| greppy_edit::verbs::places_named(language, &located.content, range, name);
    let own = places(target);
    if own.is_empty() {
        return Ok(());
    }
    let left = definitions(new_content);
    let lost = neighbours.iter().find(|node| {
        let outside =
            |place: &(usize, usize)| !own.iter().any(|own| own.0 <= place.0 && place.1 <= own.1);
        places(&node.name).iter().any(outside)
            && !left
                .iter()
                .any(|kept| kept.qualified_name == node.qualified_name)
    });
    let Some(lost) = lost else {
        return Ok(());
    };
    Err(EditRefusal::new(
        "shared_line",
        format!(
            "`{}` stands on the same line as `{target}` and would be lost — nothing written\n\
             {}:{first} is replaced as a whole: pass the whole line with your change, or use \
             greppy replace-text {} OLD NEW",
            lost.name,
            located.rel,
            shell_example_arg(&located.rel)
        ),
        13,
    ))
}

pub(crate) fn edit_op_delete(located: &Located) -> EditedContent {
    let mut edits: Vec<(usize, usize, Vec<u8>)> = located
        .ranges
        .iter()
        .map(|range| {
            let range = if located.kind.line_oriented() {
                edit_extend_over_newline(&located.content, *range)
            } else {
                *range
            };
            (range.0, range.1, Vec::new())
        })
        .collect();
    edit_splice(&located.content, &mut edits)
}

#[derive(Debug)]
struct EditVerifier {
    scope: &'static str,
    label: String,
    program: std::path::PathBuf,
    args: Vec<std::ffi::OsString>,
    cwd: std::path::PathBuf,
}

fn edit_nearest_package_root(
    root_path: &std::path::Path,
    file: &str,
) -> Option<std::path::PathBuf> {
    let root = root_path.canonicalize().ok()?;
    let mut directory = root_path.join(file).parent()?.to_path_buf();
    loop {
        if directory.join("package.json").is_file() {
            return Some(directory);
        }
        if directory == root || !directory.pop() || !directory.starts_with(&root) {
            break;
        }
    }
    root_path
        .join("package.json")
        .is_file()
        .then(|| root_path.to_path_buf())
}

fn edit_local_typescript_compiler(
    root_path: &std::path::Path,
    package_root: &std::path::Path,
) -> Option<std::path::PathBuf> {
    let workspace_root = root_path.canonicalize().ok()?;
    let mut directory = package_root.canonicalize().ok()?;
    if !directory.starts_with(&workspace_root) {
        return None;
    }
    loop {
        let bin = directory.join("node_modules").join(".bin");
        if let Some(compiler) = ["tsc", "tsc.cmd", "tsgo", "tsgo.cmd"]
            .into_iter()
            .map(|name| bin.join(name))
            .find(|path| path.is_file())
        {
            return Some(compiler);
        }
        if directory == workspace_root {
            return None;
        }
        directory = directory.parent()?.to_path_buf();
    }
}

fn edit_verifiers(
    root_path: &std::path::Path,
    files: &[String],
) -> (Vec<EditVerifier>, Option<String>) {
    let extensions = files
        .iter()
        .filter_map(|file| std::path::Path::new(file).extension()?.to_str())
        .map(|extension| extension.to_ascii_lowercase())
        .collect::<Vec<_>>();
    let has_typescript = extensions
        .iter()
        .any(|extension| matches!(extension.as_str(), "ts" | "tsx" | "mts" | "cts"));
    if has_typescript {
        let Some(package_root) = files
            .iter()
            .find_map(|file| edit_nearest_package_root(root_path, file))
        else {
            return (
                Vec::new(),
                Some("verify: skipped — no package.json owns the touched TypeScript file".into()),
            );
        };
        let Some(tsc) = edit_local_typescript_compiler(root_path, &package_root) else {
            return (
                Vec::new(),
                Some(format!(
                    "verify: skipped — no local TypeScript compiler from {} through workspace root {}; expected node_modules/.bin/tsc or tsgo (network downloads are never started by --verify)",
                    package_root.display(),
                    root_path.display()
                )),
            );
        };
        return (
            vec![EditVerifier {
                scope: "compile",
                label: "local TypeScript check".into(),
                program: tsc,
                args: ["--noEmit", "--pretty", "false", "--incremental", "false"]
                    .into_iter()
                    .map(std::ffi::OsString::from)
                    .collect(),
                cwd: package_root,
            }],
            None,
        );
    }

    let javascript = files
        .iter()
        .filter(|file| {
            std::path::Path::new(file)
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| matches!(extension, "js" | "mjs" | "cjs"))
        })
        .map(|file| EditVerifier {
            scope: "syntax",
            label: format!("JavaScript syntax check for {file}"),
            program: std::path::PathBuf::from("node"),
            args: vec!["--check".into(), file.into()],
            cwd: root_path.to_path_buf(),
        })
        .collect::<Vec<_>>();
    if !javascript.is_empty() {
        return (javascript, None);
    }

    if (extensions.iter().any(|extension| extension == "rs")
        || files
            .iter()
            .any(|file| file == "Cargo.toml" || file == "Cargo.lock"))
        && root_path.join("Cargo.toml").is_file()
    {
        return (
            vec![EditVerifier {
                scope: "compile",
                label: "Rust workspace check".into(),
                program: "cargo".into(),
                args: ["check", "--message-format", "short", "--quiet"]
                    .into_iter()
                    .map(std::ffi::OsString::from)
                    .collect(),
                cwd: root_path.to_path_buf(),
            }],
            None,
        );
    }
    if extensions.iter().any(|extension| extension == "go") && root_path.join("go.mod").is_file() {
        return (
            vec![EditVerifier {
                scope: "compile",
                label: "Go workspace build".into(),
                program: "go".into(),
                args: vec!["build".into(), "./...".into()],
                cwd: root_path.to_path_buf(),
            }],
            None,
        );
    }
    let python_files = files
        .iter()
        .filter(|file| file.ends_with(".py"))
        .map(std::ffi::OsString::from)
        .collect::<Vec<_>>();
    if !python_files.is_empty() {
        let mut args = vec!["-m".into(), "py_compile".into()];
        args.extend(python_files);
        return (
            vec![EditVerifier {
                scope: "syntax",
                label: "Python syntax check".into(),
                program: "python3".into(),
                args,
                cwd: root_path.to_path_buf(),
            }],
            None,
        );
    }
    (
        Vec::new(),
        Some("verify: skipped — no bounded verifier is declared for the touched file type".into()),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditVerificationStatus {
    Passed,
    Failed,
    TimedOut,
    Unavailable,
    Skipped,
}

impl EditVerificationStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::Unavailable => "unavailable",
            Self::Skipped => "skipped",
        }
    }

    pub(crate) fn exit_code(self) -> i32 {
        match self {
            Self::Passed | Self::Skipped => 0,
            _ => 17,
        }
    }
}

pub(crate) struct EditVerification {
    pub(crate) status: EditVerificationStatus,
    pub(crate) diagnostics: Vec<String>,
    checks: Vec<serde_json::Value>,
    tests_status: &'static str,
}

impl EditVerification {
    fn new(status: EditVerificationStatus, diagnostics: Vec<String>) -> Self {
        Self {
            status,
            diagnostics,
            checks: Vec::new(),
            tests_status: "not_run",
        }
    }
}

fn edit_verify_timeout() -> std::time::Duration {
    let seconds = std::env::var("GREPPY_EDIT_VERIFY_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(60);
    std::time::Duration::from_secs(seconds)
}

fn edit_kill_verifier_tree(child: &mut std::process::Child, graceful: bool) {
    #[cfg(unix)]
    {
        // The verifier owns a process group (configured below). Killing only
        // its shell leaves `sleep`, compilers, or package-manager children
        // alive with inherited descriptors, so callers using captured output
        // still hang until those descendants exit.
        // A nested bash-smart runner owns its test process group. Give its
        // signal handler a bounded opportunity to reap that group first.
        if graceful {
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGTERM);
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while std::time::Instant::now() < deadline {
                if child.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        let _ = graceful;
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    let _ = child.kill();
}

fn edit_run_verifier(verifier: &EditVerifier, timeout: std::time::Duration) -> EditVerification {
    // Completion publishing uses the private-cache writer. Never give that
    // writer the shared OS temp root: it secures its parent directory, which
    // may belong to another user (Linux /tmp) or serve unrelated processes.
    // Keep all capture files in an owned private namespace with RAII cleanup.
    let capture = tempfile::Builder::new()
        .prefix("greppy-verify-")
        .tempdir()
        .and_then(|directory| {
            greppy_core::cache::secure_private_directory(directory.path())?;
            Ok(directory)
        });
    let capture = match capture {
        Ok(directory) => directory,
        Err(error) => {
            return EditVerification::new(
                EditVerificationStatus::Unavailable,
                vec![format!(
                    "verify: unavailable — cannot create private capture directory: {error}"
                )],
            )
        }
    };
    let stdout_path = capture.path().join("stdout");
    let stderr_path = capture.path().join("stderr");
    let runner_status_path = capture.path().join("runner.json");
    let stdout = match std::fs::File::create(&stdout_path) {
        Ok(file) => file,
        Err(error) => {
            return EditVerification::new(
                EditVerificationStatus::Unavailable,
                vec![format!(
                    "verify: unavailable — cannot capture stdout: {error}"
                )],
            )
        }
    };
    let stderr = match std::fs::File::create(&stderr_path) {
        Ok(file) => file,
        Err(error) => {
            let _ = std::fs::remove_file(&stdout_path);
            return EditVerification::new(
                EditVerificationStatus::Unavailable,
                vec![format!(
                    "verify: unavailable — cannot capture stderr: {error}"
                )],
            );
        }
    };
    let command = std::iter::once(verifier.program.as_os_str())
        .chain(verifier.args.iter().map(std::ffi::OsString::as_os_str))
        .map(|argument| argument.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    eprintln!(
        "verify: running {} — {} (timeout {}s)",
        verifier.label,
        command,
        timeout.as_secs()
    );
    let mut process = std::process::Command::new(&verifier.program);
    process
        .args(&verifier.args)
        .current_dir(&verifier.cwd)
        .stdout(std::process::Stdio::from(stdout))
        .stderr(std::process::Stdio::from(stderr));
    if verifier.scope == "tests" {
        process.env("GREPPY_INTERNAL_VERIFY_STATUS_PATH", &runner_status_path);
        let bound = timeout.as_millis().saturating_sub(250).max(1);
        let bound = std::env::var("GREPPY_BASH_SMART_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.parse::<u128>().ok())
            .filter(|value| *value > 0)
            .map_or(bound, |existing| existing.min(bound));
        process.env("GREPPY_BASH_SMART_TIMEOUT_MS", bound.to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        process.process_group(0);
    }
    let mut child = match process.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = std::fs::remove_file(&stdout_path);
            let _ = std::fs::remove_file(&stderr_path);
            let message = format!("verify: unavailable — cannot start {command}: {error}");
            eprintln!("{message}");
            return EditVerification::new(EditVerificationStatus::Unavailable, vec![message]);
        }
    };
    let started = std::time::Instant::now();
    let mut next_progress = std::time::Duration::from_secs(10);
    let (status, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (Some(status), false),
            Ok(None) if started.elapsed() >= timeout => {
                edit_kill_verifier_tree(&mut child, verifier.scope == "tests");
                break (child.wait().ok(), true);
            }
            Ok(None) => {
                if started.elapsed() >= next_progress {
                    eprintln!(
                        "verify: still running {} ({}s elapsed)",
                        verifier.label,
                        started.elapsed().as_secs()
                    );
                    next_progress += std::time::Duration::from_secs(10);
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(error) => {
                edit_kill_verifier_tree(&mut child, verifier.scope == "tests");
                let _ = child.wait();
                let message = format!("verify: failed to observe {command}: {error}");
                eprintln!("{message}");
                break (None, false);
            }
        }
    };
    let stdout = std::fs::read_to_string(&stdout_path).unwrap_or_default();
    let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    let runner_status = std::fs::read(&runner_status_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .filter(|value| {
            value["schema"] == "greppy.bash-smart.verify-status.v1"
                && value["runner_pid"].as_u64() == Some(u64::from(child.id()))
                && value["exit_code"].as_i64()
                    == status.and_then(|status| status.code()).map(i64::from)
        });
    let _ = std::fs::remove_file(&runner_status_path);
    let _ = std::fs::remove_file(&stdout_path);
    let _ = std::fs::remove_file(&stderr_path);
    let runner_timed_out = verifier.scope == "tests"
        && runner_status
            .as_ref()
            .is_some_and(|value| value["timed_out"] == true);
    if timed_out || runner_timed_out {
        let message = if runner_timed_out {
            format!("verify: timed out after {}ms — edit remains applied; run `{command}` directly to continue",
                runner_status.as_ref().and_then(|value| value["elapsed_ms"].as_u64()).unwrap_or_default())
        } else {
            format!(
            "verify: timed out after {}s — edit remains applied; run `{command}` directly to continue",
            timeout.as_secs()
        )
        };
        eprintln!("{message}");
        return EditVerification::new(EditVerificationStatus::TimedOut, vec![message]);
    }
    let Some(status) = status else {
        return EditVerification::new(
            EditVerificationStatus::Failed,
            vec![format!("verify: failed — no exit status from {command}")],
        );
    };
    if verifier.scope == "tests" && status.success() && runner_status.is_none() {
        return EditVerification::new(EditVerificationStatus::Unavailable,
            vec!["verify: selected test runner returned no valid completion status; tests are not confirmed".into()]);
    }
    if status.success() {
        let message = format!("verify: passed — {}", verifier.label);
        eprintln!("{message}");
        return EditVerification::new(EditVerificationStatus::Passed, vec![message]);
    }
    let mut diagnostics = vec![format!(
        "verify: failed (exit {}) — {}",
        status
            .code()
            .map_or_else(|| "signal".into(), |code| code.to_string()),
        verifier.label
    )];
    diagnostics.extend(
        stderr
            .lines()
            .chain(stdout.lines())
            .filter(|line| {
                let lowered = line.to_ascii_lowercase();
                lowered.contains("error") || lowered.contains("warning")
            })
            .take(50)
            .map(str::to_string),
    );
    eprintln!("{}", diagnostics[0]);
    EditVerification::new(EditVerificationStatus::Failed, diagnostics)
}

/// Local syntax/build checks plus an explicitly selected project test command.
/// No guessed whole-workspace test suite, network install or test-success claim.
pub(crate) fn edit_verify(root_path: &std::path::Path, files: &[String]) -> EditVerification {
    let (verifiers, skipped) = edit_verifiers(root_path, files);
    let timeout = edit_verify_timeout();
    let mut result = EditVerification::new(EditVerificationStatus::Passed, Vec::new());
    if let Some(message) = skipped {
        eprintln!("{message}");
        result.status = EditVerificationStatus::Skipped;
        result.diagnostics.push(message);
    }
    for verifier in &verifiers {
        let checked = edit_run_verifier(verifier, timeout);
        result.checks.push(serde_json::json!({
            "scope": verifier.scope,
            "label": verifier.label,
            "status": checked.status.as_str(),
        }));
        if result.status.exit_code() == 0 && checked.status.exit_code() != 0 {
            result.status = checked.status;
        }
        result.diagnostics.extend(checked.diagnostics);
    }
    // The caller selects the affected tests; --verify never infers that a
    // successful compiler/linter proves project behavior. Reuse bash-smart's
    // argv/shell contract (including pipefail) and retain this verifier's bound.
    match std::env::var("GREPPY_VERIFY_TEST_COMMAND") {
        Err(std::env::VarError::NotPresent) => {}
        Ok(command) if !command.trim().is_empty() && result.status.exit_code() == 0 => {
            let checked = match std::env::current_exe() {
                Ok(program) => edit_run_verifier(
                    &EditVerifier {
                        scope: "tests",
                        label: "selected project tests".into(),
                        program,
                        args: vec!["bash-smart".into(), "--".into(), command.into()],
                        cwd: root_path.to_path_buf(),
                    },
                    timeout,
                ),
                Err(error) => EditVerification::new(
                    EditVerificationStatus::Unavailable,
                    vec![format!("verify: test runner unavailable: {error}")],
                ),
            };
            result.tests_status = checked.status.as_str();
            result.checks.push(serde_json::json!({
                "scope": "tests", "label": "selected project tests",
                "status": result.tests_status,
            }));
            if checked.status.exit_code() != 0 || result.status == EditVerificationStatus::Skipped {
                result.status = checked.status;
            }
            result.diagnostics.extend(checked.diagnostics);
        }
        Ok(command) if !command.trim().is_empty() => {}
        _ => {
            result.tests_status = "unavailable";
            result.status = EditVerificationStatus::Unavailable;
            result.diagnostics.push(
                "verify: GREPPY_VERIFY_TEST_COMMAND must be nonempty UTF-8; no tests ran".into(),
            );
        }
    }
    if result.tests_status == "not_run" {
        let message = "verify: tests not run — select affected tests with GREPPY_VERIFY_TEST_COMMAND or run them through `greppy bash-smart` before finishing";
        eprintln!("{message}");
        result.diagnostics.push(message.into());
    }
    if result.status.exit_code() != 0 {
        result.diagnostics.push(
            "verify: edit remains applied; repair it or use `greppy undo` to restore the previous edit".into(),
        );
    }
    result
}

pub(crate) fn edit_journal_dir(root_path: &std::path::Path) -> std::path::PathBuf {
    greppy_core::cache::workspace_store_dir(root_path).join(EDIT_JOURNAL_DIR)
}

pub(crate) fn edit_journal_read(path: &std::path::Path) -> Option<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

pub(crate) fn edit_journal_write(path: &std::path::Path, value: &serde_json::Value) {
    if let Ok(text) = serde_json::to_string_pretty(value) {
        let _ = std::fs::write(path, text);
    }
}

fn edit_pending_path(dir: &std::path::Path, id: &str) -> std::path::PathBuf {
    let prefix = EDIT_JOURNAL_PENDING.trim_end_matches(".json");
    dir.join(format!("{prefix}-{id}.json"))
}

fn edit_published_failure(
    code: &'static str,
    message: impl Into<String>,
    exit: i32,
) -> EditRefusal {
    EditRefusal::new(code, message, exit).with("published", serde_json::json!(true))
}

fn edit_journal_write_checked(path: &std::path::Path, value: &serde_json::Value) -> EditResult<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| {
        EditRefusal::new(
            "journal_failed",
            format!("encode edit journal: {error}"),
            16,
        )
    })?;
    greppy_core::cache::atomic_write(path, &bytes).map_err(|error| {
        EditRefusal::new(
            "journal_failed",
            format!("persist edit journal {}: {error}", path.display()),
            16,
        )
    })
}

/// Persist one invocation's pre-images before publication. Pending records are
/// independent; no disjoint writer can replace or abort another writer's record.
pub(crate) fn edit_journal_open(
    root_path: &std::path::Path,
    before: &[UndoBefore],
) -> EditResult<Option<String>> {
    if before.is_empty() {
        return Ok(None);
    }
    let dir = ensured_workspace_store_path(root_path)
        .map_err(|error| {
            EditRefusal::new(
                "journal_failed",
                format!("open edit journal: {error}; nothing written"),
                16,
            )
        })?
        .with_file_name(EDIT_JOURNAL_DIR);
    std::fs::create_dir_all(dir.join(EDIT_JOURNAL_BLOBS)).map_err(|error| {
        EditRefusal::new(
            "journal_failed",
            format!("create edit pre-image directory: {error}; nothing written"),
            16,
        )
    })?;
    static NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seed = format!(
        "{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default(),
        NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let id = edit_sha256_hex(seed.as_bytes());
    let mut entries = Vec::new();
    for (index, item) in before.iter().enumerate() {
        let blob = match &item.content {
            Some(bytes) => {
                let name = format!("{id}-{index}.bin");
                std::fs::write(dir.join(EDIT_JOURNAL_BLOBS).join(&name), bytes).map_err(
                    |error| {
                        EditRefusal::new(
                            "journal_failed",
                            format!("persist edit pre-image: {error}; nothing written"),
                            16,
                        )
                    },
                )?;
                Some(name)
            }
            None => None,
        };
        let mut entry = serde_json::json!({ "path": item.rel, "blob": blob });
        // Deletion followed by undo recreates the inode. Preserve its original
        // permissions alongside the optional byte pre-image.
        #[cfg(unix)]
        if item.content.is_some() {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(metadata) = std::fs::metadata(root_path.join(&item.rel)) {
                entry["unix_mode"] = serde_json::json!(metadata.permissions().mode());
            }
        }
        entries.push(entry);
    }
    edit_journal_write_checked(
        &edit_pending_path(&dir, &id),
        &serde_json::json!({ "id": id, "entries": entries }),
    )?;
    Ok(Some(id))
}

pub(crate) fn edit_journal_crash_hook() -> EditResult<()> {
    if std::env::var_os("GREPPY_TEST_CRASH_AFTER_JOURNAL").is_some() {
        return Err(EditRefusal::new(
            "interrupted",
            "interrupted after the journal was written and before anything was published",
            16,
        ));
    }
    Ok(())
}

pub(crate) fn edit_journal_close(root_path: &std::path::Path, id: &str) -> EditResult<()> {
    let dir = edit_journal_dir(root_path);
    let pending = edit_pending_path(&dir, id);
    let Some(mut record) = edit_journal_read(&pending) else {
        return Err(edit_published_failure(
            "journal_finalize_failed",
            "source edits were published, but their pending undo record is missing or unreadable",
            16,
        ));
    };
    if record["id"].as_str() != Some(id) {
        return Err(edit_published_failure(
            "journal_finalize_failed",
            "source edits were published, but their pending undo identity changed",
            16,
        ));
    }
    let closed: Vec<serde_json::Value> = record["entries"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|mut entry| {
            let rel = entry["path"].as_str().unwrap_or_default().to_string();
            match std::fs::read(root_path.join(&rel)) {
                Ok(bytes) => {
                    entry["existed_after"] = serde_json::json!(true);
                    entry["after_sha256"] = serde_json::json!(edit_sha256_hex(&bytes));
                }
                Err(_) => {
                    entry["existed_after"] = serde_json::json!(false);
                    entry["after_sha256"] = serde_json::Value::Null;
                }
            }
            entry
        })
        .collect();
    record["entries"] = serde_json::json!(closed);
    // Only the read/append/atomic-write of the common undo stack is serialized.
    let _stack_lock = edit_lock_until(
        &dir,
        "undo-stack",
        greppy_core::cache::LockMode::Exclusive,
        std::time::Instant::now() + std::time::Duration::from_secs(120),
    )
    .map_err(|error| {
        edit_published_failure(
            "journal_finalize_failed",
            format!("source edits were published, but undo finalization failed: {error}"),
            16,
        )
    })?;
    let stack_path = dir.join(EDIT_JOURNAL_STACK);
    let mut stack = if stack_path.exists() {
        edit_journal_read(&stack_path).and_then(|value| value["transactions"].as_array().cloned())
            .ok_or_else(|| edit_published_failure("journal_finalize_failed",
                "source edits were published, but the existing undo stack is unreadable; pending evidence retained", 16))?
    } else {
        Vec::new()
    };
    stack.push(record);
    if stack.len() > EDIT_JOURNAL_DEPTH {
        let excess = stack.len() - EDIT_JOURNAL_DEPTH;
        stack.drain(..excess);
    }
    edit_journal_write_checked(&stack_path, &serde_json::json!({ "transactions": stack }))
        .map_err(|error| edit_published_failure("journal_finalize_failed",
            format!("source edits were published, but undo finalization failed: {}; pending evidence retained", error.message), 16))?;
    let _ = std::fs::remove_file(pending);
    Ok(())
}

pub(crate) fn edit_journal_abort(root_path: &std::path::Path, id: Option<&str>) {
    if let Some(id) = id {
        let _ = std::fs::remove_file(edit_pending_path(&edit_journal_dir(root_path), id));
    }
}

/// Put a transaction's files back the way they were. `guarded` is the D3 rule:
/// `undo` refuses if a file no longer looks the way that edit left it, because
/// it would otherwise overwrite bytes the caller has never seen. `recover`
/// restores unguarded — an interrupted edit has no after-image to compare with.
pub(crate) fn edit_journal_restore(
    root_path: &std::path::Path,
    record: &serde_json::Value,
    guarded: bool,
) -> EditResult<Vec<String>> {
    let dir = edit_journal_dir(root_path);
    let entries = record["entries"].as_array().cloned().unwrap_or_default();
    if guarded {
        for entry in &entries {
            let rel = entry["path"].as_str().unwrap_or_default();
            let live = std::fs::read(root_path.join(rel));
            let expected_after = entry["existed_after"].as_bool().unwrap_or(true);
            let unchanged = match (&live, expected_after) {
                (Ok(bytes), true) => {
                    edit_sha256_hex(bytes) == entry["after_sha256"].as_str().unwrap_or_default()
                }
                (Err(_), false) => std::fs::symlink_metadata(root_path.join(rel))
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
                _ => false,
            };
            if !unchanged {
                return Err(EditRefusal::new(
                    "changed_since_edit",
                    format!("{rel} no longer looks the way that edit left it"),
                    12,
                ));
            }
        }
    }
    let mut restored = Vec::new();
    for entry in &entries {
        let rel = entry["path"].as_str().unwrap_or_default().to_string();
        let abs = root_path.join(&rel);
        match entry["blob"].as_str() {
            Some(blob) => {
                let bytes =
                    std::fs::read(dir.join(EDIT_JOURNAL_BLOBS).join(blob)).map_err(|error| {
                        EditRefusal::new(
                            "nothing_to_undo",
                            format!("{rel}: the pre-image is gone ({error})"),
                            10,
                        )
                    })?;
                if let Some(parent) = abs.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                std::fs::write(&abs, &bytes).map_err(|error| {
                    EditRefusal::new("publish_failed", format!("{rel}: {error}"), 16)
                })?;
                #[cfg(unix)]
                if let Some(mode) = entry["unix_mode"].as_u64() {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&abs, std::fs::Permissions::from_mode(mode as u32))
                        .map_err(|error| {
                            EditRefusal::new(
                                "publish_failed",
                                format!("{rel}: restore permissions: {error}"),
                                16,
                            )
                        })?;
                }
                restored.push(rel);
            }
            // The file was created by that edit, so putting it back means
            // taking it away again.
            None => {
                let _ = std::fs::remove_file(&abs);
            }
        }
    }
    restored.sort();
    Ok(restored)
}

pub(crate) fn run_edit_undo(
    root_path: &std::path::Path,
    requested: Option<&str>,
    dry_run: bool,
    verify: bool,
) -> EditResult<EditRecord> {
    let dir = edit_journal_dir(root_path);
    let mut stack = edit_journal_read(&dir.join(EDIT_JOURNAL_STACK))
        .and_then(|value| value["transactions"].as_array().cloned())
        .unwrap_or_default();
    if stack.is_empty() {
        return Err(EditRefusal::new(
            "nothing_to_undo",
            "nothing to undo in this workspace",
            10,
        ));
    }
    let index = if let Some(requested) = requested {
        let matches: Vec<usize> = stack
            .iter()
            .enumerate()
            .filter(|(_, transaction)| {
                transaction["id"]
                    .as_str()
                    .is_some_and(|id| id == requested || id.starts_with(requested))
            })
            .map(|(index, _)| index)
            .collect();
        match matches.as_slice() {
            [index] => *index,
            [] => {
                return Err(EditRefusal::new(
                    "nothing_to_undo",
                    format!("no edit transaction begins with {requested}"),
                    10,
                ))
            }
            _ => {
                return Err(EditRefusal::new(
                    "ambiguous_transaction",
                    format!("{requested} names more than one edit transaction"),
                    11,
                ))
            }
        }
    } else {
        stack.len() - 1
    };
    let selected = stack[index].clone();
    let id = selected["id"].as_str().unwrap_or_default().to_string();
    let short_id = &id[..id.len().min(6)];
    let files: Vec<String> = selected["entries"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry["path"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let subject = if files.len() == 1 {
        files[0].clone()
    } else {
        format!("{} files", files.len())
    };
    let mut record = EditRecord {
        headline: Some(if dry_run {
            format!("would reverse {short_id} {subject}")
        } else {
            format!("reversed {short_id} {subject}")
        }),
        files,
        published: !dry_run,
        ..EditRecord::default()
    };
    if dry_run {
        return Ok(record);
    }
    let restored = edit_journal_restore(root_path, &selected, true)?;
    stack.remove(index);
    edit_journal_write(
        &dir.join(EDIT_JOURNAL_STACK),
        &serde_json::json!({ "transactions": stack }),
    );
    record.extra.push(("restored", serde_json::json!(restored)));
    if verify {
        let verification = edit_verify(root_path, &record.files);
        record.diagnostics = Some(verification.diagnostics.clone());
        record.verification = Some(verification);
    }
    Ok(record)
}

/// Finish or roll back an edit that was interrupted between the journal and the
/// publish. Returns `None` when there is nothing pending, so the caller can fall
/// through to the transaction journal of the certificate verbs.
pub(crate) fn edit_resolve_new_path(
    root_path: &std::path::Path,
    file_base: &std::path::Path,
    file: &str,
) -> EditResult<(String, std::path::PathBuf)> {
    let workspace = root_path
        .canonicalize()
        .unwrap_or_else(|_| root_path.to_path_buf());
    let base = file_base
        .canonicalize()
        .unwrap_or_else(|_| file_base.to_path_buf());
    let candidate = std::path::Path::new(file);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base.join(candidate)
    };
    let mut normalized = std::path::PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    return Err(EditRefusal::new(
                        "path_outside_repo",
                        format!("{file} is outside {}; nothing written. To edit another workspace, pass --root DIR and a path relative to DIR", workspace.display()),
                        17,
                    ));
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    let Ok(relative) = normalized.strip_prefix(&workspace) else {
        return Err(EditRefusal::new(
            "path_outside_repo",
            format!("{file} is outside {}; nothing written. To edit another workspace, pass --root DIR and a path relative to DIR", workspace.display()),
            17,
        ));
    };
    let rel = relative.to_string_lossy().replace('\\', "/");
    if rel.is_empty() {
        return Err(EditRefusal::new(
            "path_outside_repo",
            format!("{file} is the repository root, not a file in it"),
            17,
        ));
    }
    let abs = root_path.join(&rel);
    Ok((rel, abs))
}

/// The record a whole-file verb answers with once the work is done.
pub(crate) fn edit_whole_file_record(
    root_path: &std::path::Path,
    rel: &str,
    bytes: &[u8],
    before: &[u8],
    published: bool,
) -> EditRecord {
    let text = String::from_utf8_lossy(bytes).into_owned();
    let mut operation = EditOperation {
        file: rel.to_string(),
        ranges: vec![(0, bytes.len())],
        result_span: Some(text.clone()),
        sha_before: Some(edit_sha256_hex(before)),
        sha_after: Some(edit_sha256_hex(bytes)),
        diff: Some(edit_unified_diff(rel, before, bytes)),
        ..EditOperation::default()
    };
    let mut record = EditRecord {
        files: vec![rel.to_string()],
        span: Some(edit_span_lines(bytes, 0, bytes.len())),
        text: Some(text),
        published,
        ..EditRecord::default()
    };
    if published {
        let handle = greppy_edit::EditHandle::for_range(
            root_path,
            std::path::Path::new(rel),
            bytes,
            0,
            bytes.len(),
        )
        .ok()
        .map(|handle| handle.encode());
        operation.handle = handle.clone();
        record.handle = handle;
    }
    record.operations = vec![operation];
    record
}

/// The record as data. `full` is the archival form `--report` writes: it adds
/// the diff and the resulting text, which stdout deliberately leaves out
/// because they cost the context window the compact form exists to protect.
pub(crate) fn edit_record_json(
    record: &EditRecord,
    full: bool,
    report_path: Option<&str>,
) -> serde_json::Value {
    let mut value = serde_json::Map::new();
    value.insert(
        "schema_version".into(),
        serde_json::json!(EDIT_RECORD_SCHEMA),
    );
    value.insert(
        "status".into(),
        serde_json::json!(if record.published {
            "applied"
        } else {
            // A dry run that reports "applied" is read as a completed edit by
            // every caller that trusts `status` over `published`.
            "would_apply"
        }),
    );
    value.insert("published".into(), serde_json::json!(record.published));
    value.insert(
        "exit_code".into(),
        serde_json::json!(record
            .verification
            .as_ref()
            .map_or(0, |verification| verification.status.exit_code())),
    );
    if let Some(first) = record.files.first() {
        value.insert("file".into(), serde_json::json!(first));
    }
    value.insert("files".into(), serde_json::json!(record.files));
    for (key, extra) in &record.extra {
        value.insert((*key).into(), extra.clone());
    }
    if let Some((first, last)) = record.span {
        value.insert("span".into(), serde_json::json!(format!("{first}:{last}")));
    }
    if let Some((first, last)) = record.changed_span {
        value.insert(
            "changed_span".into(),
            serde_json::json!(format!("{first}:{last}")),
        );
    }
    if let Some(text) = &record.text {
        value.insert("text".into(), serde_json::json!(text));
    }
    if let Some(handle) = &record.handle {
        value.insert("handle".into(), serde_json::json!(handle));
    }
    let operations: Vec<serde_json::Value> = record
        .operations
        .iter()
        .map(|operation| {
            let mut entry = serde_json::Map::new();
            entry.insert("file".into(), serde_json::json!(operation.file));
            entry.insert(
                "changed_byte_ranges".into(),
                serde_json::json!(operation.ranges),
            );
            if let Some(text) = &operation.result_span {
                entry.insert("result_span".into(), serde_json::json!(text));
                if full {
                    entry.insert("node_after".into(), serde_json::json!(text));
                }
            }
            if let Some(handle) = &operation.handle {
                entry.insert("handle".into(), serde_json::json!(handle));
            }
            if let Some(sha) = &operation.sha_before {
                entry.insert("file_sha256_before".into(), serde_json::json!(sha));
            }
            if let Some(sha) = &operation.sha_after {
                entry.insert("file_sha256_after".into(), serde_json::json!(sha));
            }
            if full {
                if let Some(diff) = &operation.diff {
                    entry.insert("unified_diff".into(), serde_json::json!(diff));
                }
            }
            serde_json::Value::Object(entry)
        })
        .collect();
    value.insert("operations".into(), serde_json::json!(operations));
    if let Some(diagnostics) = &record.diagnostics {
        value.insert("diagnostics".into(), serde_json::json!(diagnostics));
        value.insert(
            "verify".into(),
            serde_json::json!({
                "status": record.verification.as_ref().map(|verification| verification.status.as_str()),
                "exit_code": record.verification.as_ref().map_or(0, |verification| verification.status.exit_code()),
                "diagnostics": diagnostics,
                "checks": record.verification.as_ref().map(|verification| &verification.checks),
                "tests_status": record.verification.as_ref().map(|verification| verification.tests_status),
            }),
        );
    }
    if !record.notes.is_empty() {
        value.insert("references".into(), serde_json::json!(record.notes));
    }
    if let Some(path) = report_path {
        value.insert("report_path".into(), serde_json::json!(path));
    }
    serde_json::Value::Object(value)
}

/// A refusal is an answer too: the same shape, with the cause named. Without
/// `published` and `exit_code` a caller that asked for `--json` cannot tell a
/// refusal from a success without re-reading the process exit code.
pub(crate) fn edit_refusal_json(
    refusal: &EditRefusal,
    report_path: Option<&str>,
) -> serde_json::Value {
    let mut error = serde_json::Map::new();
    error.insert("code".into(), serde_json::json!(refusal.code));
    error.insert("message".into(), serde_json::json!(refusal.message));
    for (key, value) in &refusal.extra {
        error.insert((*key).into(), value.clone());
    }
    let mut value = serde_json::Map::new();
    value.insert(
        "schema_version".into(),
        serde_json::json!(EDIT_RECORD_SCHEMA),
    );
    let published = refusal
        .extra
        .iter()
        .any(|(key, value)| *key == "published" && value == &serde_json::json!(true));
    value.insert(
        "status".into(),
        serde_json::json!(if published {
            "published_with_error"
        } else {
            "refused"
        }),
    );
    value.insert("published".into(), serde_json::json!(published));
    value.insert("exit_code".into(), serde_json::json!(refusal.exit));
    value.insert("operations".into(), serde_json::json!([]));
    value.insert("error".into(), serde_json::Value::Object(error));
    if let Some(path) = report_path {
        value.insert("report_path".into(), serde_json::json!(path));
    }
    serde_json::Value::Object(value)
}

pub(crate) fn run_trained_write(
    root_path: &std::path::Path,
    file_base: &std::path::Path,
    path: &str,
    bytes: Vec<u8>,
    dry_run: bool,
    verify: bool,
    allow_syntax_errors: bool,
) -> EditResult<EditRecord> {
    match std::fs::metadata(root_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(EditRefusal::new(
                "workspace_root_missing",
                format!(
                    "workspace root {} does not exist; nothing written. Create this directory, then retry with --root and a path relative to it",
                    root_path.display()
                ),
                17,
            ));
        }
        Err(error) => {
            return Err(EditRefusal::new(
                "workspace_root_unavailable",
                format!(
                    "cannot inspect workspace root {}: {error}; nothing written. Restore access to this directory before retrying",
                    root_path.display()
                ),
                17,
            ));
        }
        Ok(_) => {}
    }
    let (rel, abs) = edit_resolve_new_path(root_path, file_base, path)?;

    if abs.is_dir() {
        return Err(EditRefusal::new(
            "file_exists",
            format!("{path} is a directory, not a file"),
            13,
        ));
    }
    let before = std::fs::read(&abs).ok();
    if abs.exists() {
        edit_guard_path(root_path, &abs)?;
    } else if let Some(parent) = abs.parent() {
        let root = root_path
            .canonicalize()
            .unwrap_or_else(|_| root_path.to_path_buf());
        let mut existing = parent;
        while !existing.exists() {
            let Some(next) = existing.parent() else { break };
            existing = next;
        }
        let canonical = existing
            .canonicalize()
            .unwrap_or_else(|_| existing.to_path_buf());
        if !canonical.starts_with(&root) {
            return Err(EditRefusal::new(
                "path_outside_repo",
                format!("{path} is outside {}; nothing written. To edit another workspace, pass --root DIR and a path relative to DIR", root.display()),
                17,
            ));
        }
    }
    let old = before.as_deref().unwrap_or_default();
    let allowance = edit_validate_syntax(&rel, old, &bytes, allow_syntax_errors)?;
    let mut record = edit_whole_file_record(root_path, &rel, &bytes, old, !dry_run);
    if before.as_deref() == Some(bytes.as_slice()) {
        record.already_as_sent = !dry_run;
        if verify && !dry_run {
            let verification = edit_verify(root_path, &record.files);
            record.diagnostics = Some(verification.diagnostics.clone());
            record.verification = Some(verification);
        }
        return Ok(record);
    }
    if dry_run {
        return Ok(record);
    }
    if let Some(parent) = abs.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            EditRefusal::new(
                "publish_failed",
                format!("create {}: {error}", parent.display()),
                16,
            )
        })?;
    }
    let transaction = edit_journal_open(
        root_path,
        &[UndoBefore {
            rel: rel.clone(),
            content: before.clone(),
        }],
    )?;
    edit_journal_crash_hook()?;
    let publish = if let Some(old) = &before {
        greppy_edit::publish::publish_atomic(root_path, &abs, &bytes, &edit_sha256_hex(old))
            .map(|_| ())
            .map_err(|error| error.to_string())
    } else {
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&abs)
            .and_then(|mut file| file.write_all(&bytes))
            .map_err(|error| error.to_string())
    };
    if let Err(error) = publish {
        edit_journal_abort(root_path, transaction.as_deref());
        return Err(EditRefusal::new(
            "publish_failed",
            format!("{path}: {error}"),
            16,
        ));
    }
    if let Some(id) = transaction {
        edit_journal_close(root_path, &id)?;
        record.transaction_id = Some(id);
    }
    if verify {
        let verification = edit_verify(root_path, &record.files);
        record.diagnostics = Some(verification.diagnostics.clone());
        record.verification = Some(verification);
    }
    if let Some(message) = allowance {
        edit_record_note_syntax(&mut record, message);
    }
    Ok(record)
}

#[derive(Debug)]
struct TrainedPatchHunk {
    input_hunk_number: usize,
    input_line: usize,
    declared_old_line: usize,
    /// The header's line counts are those of the body, as a diff tool writes
    /// them; its position then tells equal places apart.
    counted: bool,
    old_lines: Vec<String>,
    new_lines: Vec<String>,
    /// Whether the new text ends with a line break, where the hunk says so
    /// with `\\ No newline at end of file` on either side.
    final_newline: Option<bool>,
}

#[derive(Debug)]
enum TrainedPatchOperation {
    Update,
    Add(Vec<u8>),
    Delete,
}

#[derive(Debug)]
struct TrainedPatchFile {
    path: String,
    hunks: Vec<TrainedPatchHunk>,
    operation: TrainedPatchOperation,
}

/// The path of a `---` or `+++` line. Git ends a name that has a space with a
/// tab and quotes one that is not ASCII; other tools add the time.
fn trained_patch_path(header: &str) -> Option<String> {
    let raw = header.split('\t').next()?.trim_end();
    let is_time = |word: &str| {
        let mut parts = word.split('-');
        let is_number = |part: Option<&str>| part.is_some_and(|part| part.parse::<u32>().is_ok());
        is_number(parts.next()) && is_number(parts.next()) && is_number(parts.next())
    };
    let end = raw
        .match_indices(' ')
        .find(|(at, _)| raw[at + 1..].split(' ').next().is_some_and(is_time))
        .map_or(raw.len(), |(at, _)| at);
    let raw = raw[..end].trim_end();
    let unquoted = git_unquoted(raw);
    let raw = unquoted.as_deref().unwrap_or(raw);
    if raw == "/dev/null" || raw.is_empty() {
        return None;
    }
    Some(
        raw.strip_prefix("a/")
            .or_else(|| raw.strip_prefix("b/"))
            .unwrap_or(raw)
            .to_string(),
    )
}

/// `"a/gr\\303\\266\\303\\237e.py"` as Git writes `a/größe.py`.
fn git_unquoted(name: &str) -> Option<String> {
    let inner = name.strip_prefix('"')?.strip_suffix('"')?.as_bytes();
    let mut bytes = Vec::with_capacity(inner.len());
    let mut at = 0;
    while at < inner.len() {
        if inner[at] != b'\\' {
            bytes.push(inner[at]);
            at += 1;
            continue;
        }
        let octal = inner.get(at + 1..at + 4).and_then(|digits| {
            let digits = std::str::from_utf8(digits).ok()?;
            u8::from_str_radix(digits, 8).ok()
        });
        if let Some(byte) = octal {
            bytes.push(byte);
            at += 4;
            continue;
        }
        bytes.push(match inner.get(at + 1)? {
            b'n' => b'\n',
            b't' => b'\t',
            other => *other,
        });
        at += 2;
    }
    String::from_utf8(bytes).ok()
}

/// Parse explicit file operations without dropping unknown markers or payload.
fn parse_marker_patch(text: &str) -> EditResult<Vec<TrainedPatchFile>> {
    let lines: Vec<&str> = text.lines().collect();
    if lines.last() != Some(&"*** End Patch") {
        return Err(EditRefusal::new(
            "invalid_patch",
            "marker patch requires a final *** End Patch; nothing written",
            20,
        ));
    }
    let mut files = Vec::new();
    let mut index = 1;
    while index < lines.len() - 1 {
        let header = lines[index];
        let (kind, path) = if let Some(path) = header.strip_prefix("*** Update File: ") {
            (0, path)
        } else if let Some(path) = header.strip_prefix("*** Add File: ") {
            (1, path)
        } else if let Some(path) = header.strip_prefix("*** Delete File: ") {
            (2, path)
        } else {
            return Err(EditRefusal::new("invalid_patch", format!("unsupported marker `{header}`; expected Update File, Add File or Delete File; Move to and End of File are unsupported; nothing written"), 20));
        };
        if path.is_empty() || path.trim() != path {
            return Err(EditRefusal::new(
                "invalid_patch",
                "marker file operation requires one nonempty path; nothing written",
                20,
            ));
        }
        index += 1;
        let start = index;
        while index < lines.len() - 1 && !lines[index].starts_with("***") {
            index += 1;
        }
        let body = &lines[start..index];
        let (operation, hunks) = match kind {
            0 => {
                let mut diff = format!("--- a/{path}\n+++ b/{path}\n");
                let mut in_hunk = false;
                for line in body {
                    if line == &"@@" || line.starts_with("@@ ") {
                        diff.push_str("@@\n");
                        in_hunk = true;
                    } else {
                        if !in_hunk
                            || !matches!(line.as_bytes().first(), None | Some(b' ' | b'-' | b'+'))
                        {
                            return Err(EditRefusal::new("invalid_patch", format!("{path}: invalid marker hunk line `{line}`; use @@ and prefixed context/removal/addition lines; nothing written"), 20));
                        }
                        diff.push_str(line);
                        diff.push('\n');
                    }
                }
                let mut parsed = parse_trained_patch(diff.as_bytes())?;
                (TrainedPatchOperation::Update, parsed.remove(0).hunks)
            }
            1 => {
                let mut content = Vec::new();
                for line in body {
                    let Some(line) = line.strip_prefix('+') else {
                        return Err(EditRefusal::new("invalid_patch", format!("{path}: each Add File content line must start with '+'; nothing written"), 20));
                    };
                    content.extend_from_slice(line.as_bytes());
                    content.push(b'\n');
                }
                (TrainedPatchOperation::Add(content), Vec::new())
            }
            _ => {
                if !body.is_empty() {
                    return Err(EditRefusal::new(
                        "invalid_patch",
                        format!("{path}: Delete File takes no content or hunks; nothing written"),
                        20,
                    ));
                }
                (TrainedPatchOperation::Delete, Vec::new())
            }
        };
        files.push(TrainedPatchFile {
            path: path.to_string(),
            hunks,
            operation,
        });
    }
    if files.is_empty() {
        return Err(EditRefusal::new(
            "invalid_patch",
            "marker patch carries no file operation; nothing written",
            20,
        ));
    }
    Ok(files)
}

fn parse_trained_patch(diff: &[u8]) -> EditResult<Vec<TrainedPatchFile>> {
    let text = std::str::from_utf8(diff)
        .map_err(|_| EditRefusal::new("invalid_patch", "the unified diff is not UTF-8", 20))?;
    // An answer in Markdown brings its fence along.
    let fenced = text.trim().strip_prefix("```").and_then(|rest| {
        let (_, body) = rest.split_once('\n')?;
        body.strip_suffix("```")
    });
    let text = fenced.unwrap_or(text);
    if text.starts_with("*** Begin Patch\n") || text.starts_with("*** Begin Patch\r\n") {
        return parse_marker_patch(text);
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut files = Vec::new();
    let mut index = 0usize;
    let mut input_hunk_number = 0usize;
    while index < lines.len() {
        if lines[index].starts_with("diff --git ") {
            // Git's next-file envelope is outside the preceding hunk. Accept
            // the optional object-ID line, but never silently omit a binary,
            // rename or mode-only section from an otherwise valid transaction.
            let section = lines[index];
            index += 1;
            // The mode of an ordinary file says nothing that is not in the
            // headers. Any other one would be lost.
            let ordinary = ["new file mode 100644", "deleted file mode 100644"];
            if lines.get(index).is_some_and(|line| ordinary.contains(line)) {
                index += 1;
            }
            if lines
                .get(index)
                .is_some_and(|line| line.starts_with("index "))
            {
                index += 1;
            }
            if !lines
                .get(index)
                .is_some_and(|line| line.starts_with("--- "))
            {
                let found = lines.get(index).copied().unwrap_or("end of input");
                return Err(EditRefusal::new(
                    "invalid_patch",
                    format!(
                        "Git patch section `{section}` requires textual ---/+++ headers after its optional index line; found `{found}`. Patch edits, creates and deletes text files, not binary data, modes or renames. Handle those separately; nothing written"
                    ),
                    20,
                ));
            }
        }
        if !lines[index].starts_with("--- ") {
            index += 1;
            continue;
        }
        let is_nothing = |header: &str| header.split_whitespace().next() == Some("/dev/null");
        let old_path = trained_patch_path(&lines[index][4..]);
        let creates_file = is_nothing(&lines[index][4..]);
        index += 1;
        let Some(next) = lines.get(index).filter(|line| line.starts_with("+++ ")) else {
            return Err(EditRefusal::new(
                "invalid_patch",
                "a --- file header is not followed by +++",
                20,
            ));
        };
        let new_path = trained_patch_path(&next[4..]);
        let deletes_file = is_nothing(&next[4..]);
        let named = if deletes_file { old_path } else { new_path };
        let Some(path) = named else {
            return Err(EditRefusal::new(
                "invalid_patch",
                "a file header names no file — nothing written",
                20,
            ));
        };
        index += 1;
        let mut hunks = Vec::new();
        while index < lines.len()
            && !lines[index].starts_with("--- ")
            && !lines[index].starts_with("diff --git ")
        {
            if !lines[index].starts_with("@@") {
                index += 1;
                continue;
            }
            input_hunk_number += 1;
            let input_line = index + 1;
            // Positions/counts remain advisory. Header pairs followed by a
            // hunk introduce a file; otherwise header-shaped text is payload.
            let header_fields: Vec<&str> = lines[index].split_whitespace().collect();
            let declared_counts = (|| {
                let count = |field: &str, prefix| {
                    let range = field.strip_prefix(prefix)?;
                    let (start, count) = range.split_once(',').unwrap_or((range, "1"));
                    start.parse::<usize>().ok()?;
                    count.parse::<usize>().ok()
                };
                Some((
                    count(header_fields.get(1)?, '-')?,
                    count(header_fields.get(2)?, '+')?,
                ))
            })();
            let counted_header = header_fields
                .iter()
                .skip(1)
                .take(2)
                .any(|field| field.starts_with('-') || field.starts_with('+'));
            if counted_header && (declared_counts.is_none() || header_fields.get(3) != Some(&"@@"))
            {
                return Err(EditRefusal::new(
                    "invalid_patch",
                    format!("{path}: hunk {input_hunk_number} at patch input line {input_line} has invalid unified-diff ranges; use @@ -OLD,COUNT +NEW,COUNT @@ with non-negative integers — nothing written"),
                    20,
                ));
            }
            let declared_old_line = lines[index]
                .split_whitespace()
                .find(|field| field.starts_with('-'))
                .and_then(|field| field[1..].split(',').next())
                .and_then(|number| number.parse::<usize>().ok())
                .unwrap_or(1);
            index += 1;
            let mut old_lines = Vec::new();
            let mut new_lines = Vec::new();
            let mut final_newline = None;
            let mut previous = None;
            while index < lines.len()
                && !lines[index].starts_with("@@")
                && !lines[index].starts_with("diff --git ")
            {
                let line = lines[index];
                let header_pair = line.starts_with("--- ")
                    && lines
                        .get(index + 1)
                        .is_some_and(|next| next.starts_with("+++ "));
                if header_pair {
                    match declared_counts {
                        Some((old, new))
                            if (old_lines.len() == old && new_lines.len() == new)
                                || lines
                                    .get(index + 2)
                                    .is_some_and(|line| line.starts_with("@@")) =>
                        {
                            break;
                        }
                        Some(_) => {} // No following hunk: these are payload lines.
                        None if old_lines.is_empty() && new_lines.is_empty() => {}
                        None => {
                            return Err(EditRefusal::new(
                                "invalid_patch",
                                format!(
                                    "{path}: ---/+++ at patch input line {} is ambiguous in a count-free hunk; supply an explicit @@ -OLD,COUNT +NEW,COUNT @@ header to distinguish file headers from content — nothing written",
                                    index + 1
                                ),
                                20,
                            ));
                        }
                    }
                }
                if line.is_empty() {
                    // Editors and models drop the blank of an empty context
                    // line. Empty lines after a finished hunk are padding.
                    let next = lines[index..].iter().find(|line| !line.is_empty());
                    let ends = next.is_none_or(|next| {
                        next.starts_with("@@")
                            || next.starts_with("diff --git ")
                            || next.starts_with("--- ")
                    });
                    let complete = declared_counts
                        .is_none_or(|(old, new)| old_lines.len() >= old && new_lines.len() >= new);
                    if !(ends && complete) {
                        old_lines.push(String::new());
                        new_lines.push(String::new());
                        previous = Some(b' ');
                    }
                    index += 1;
                    continue;
                }
                match line.as_bytes().first() {
                    Some(b' ') => {
                        old_lines.push(line[1..].to_string());
                        new_lines.push(line[1..].to_string());
                    }
                    Some(b'-') => old_lines.push(line[1..].to_string()),
                    Some(b'+') => new_lines.push(line[1..].to_string()),
                    Some(b'\\') => match previous {
                        Some(b'-') => final_newline = final_newline.or(Some(true)),
                        Some(_) => final_newline = Some(false),
                        None => {}
                    },
                    _ => {
                        return Err(EditRefusal::new(
                            "invalid_patch",
                            format!(
                                "{path}: patch input line {} has no unified-diff prefix; each hunk line must start with a space (context), '-' (removal), or '+' (addition). Regenerate the patch with `git diff --no-color -- PATH`; preserve prefixes on empty lines too — nothing written",
                                index + 1
                            ),
                            20,
                        ));
                    }
                }
                previous = line.as_bytes().first().copied();
                index += 1;
            }
            if old_lines.is_empty() && (!creates_file || new_lines.is_empty()) {
                return Err(EditRefusal::new(
                    "invalid_patch",
                    if new_lines.is_empty() {
                        format!(
                            "{path}: hunk {input_hunk_number} at patch input line {input_line} is empty; remove its @@ header or add hunk content with context — nothing written"
                        )
                    } else {
                        format!(
                            "{path}: hunk {input_hunk_number} at patch input line {input_line} contains only additions and has no existing line to anchor on; include an unchanged context line — nothing written"
                        )
                    },
                    20,
                ));
            }
            // Count the actual body. Both ranges and their counts are advisory;
            // complete source-line matching still decides whether it can apply.
            hunks.push(TrainedPatchHunk {
                input_hunk_number,
                input_line,
                declared_old_line,
                counted: declared_counts == Some((old_lines.len(), new_lines.len())),
                old_lines,
                new_lines,
                final_newline,
            });
        }
        if hunks.is_empty() {
            return Err(EditRefusal::new(
                "invalid_patch",
                format!("{path}: the diff carries no hunk"),
                20,
            ));
        }
        let operation = if creates_file {
            let [hunk] = &hunks[..] else {
                return Err(EditRefusal::new(
                    "invalid_patch",
                    format!("{path}: a new file has exactly one hunk — nothing written"),
                    20,
                ));
            };
            if !hunk.old_lines.is_empty() {
                return Err(EditRefusal::new(
                    "invalid_patch",
                    format!(
                        "{path}: every line of a new file must start with '+' — nothing written"
                    ),
                    20,
                ));
            }
            let mut content = hunk.new_lines.join("\n");
            if hunk.final_newline != Some(false) {
                content.push('\n');
            }
            hunks.clear();
            TrainedPatchOperation::Add(content.into_bytes())
        } else if deletes_file {
            TrainedPatchOperation::Delete
        } else {
            TrainedPatchOperation::Update
        };
        files.push(TrainedPatchFile {
            path,
            hunks,
            operation,
        });
    }
    if files.is_empty() {
        return Err(EditRefusal::new(
            "invalid_patch",
            "the diff carries no file header",
            20,
        ));
    }
    Ok(files)
}

fn apply_trained_patch_file(
    path: &str,
    content: &[u8],
    hunks: &[TrainedPatchHunk],
) -> EditResult<EditedContent> {
    let mut line_ranges = Vec::new();
    let mut cursor = 0usize;
    while cursor < content.len() {
        let end = content[cursor..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|offset| cursor + offset + 1)
            .unwrap_or(content.len());
        line_ranges.push((cursor, end));
        cursor = end;
    }
    let line_texts: Vec<&[u8]> = line_ranges
        .iter()
        .map(|(start, end)| {
            let mut line = &content[*start..*end];
            line = line.strip_suffix(b"\n").unwrap_or(line);
            while let Some(rest) = line.strip_suffix(b"\r") {
                line = rest;
            }
            line
        })
        .collect();
    let ending = if content.windows(2).any(|pair| pair == b"\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut edits = Vec::new();
    for hunk in hunks {
        let old_lines: Vec<Vec<u8>> = hunk
            .old_lines
            .iter()
            .map(|line| source_text::encode_like(content, line.as_bytes()))
            .collect();
        let candidates: Vec<usize> = line_texts
            .windows(old_lines.len())
            .enumerate()
            .filter(|(_, window)| {
                window
                    .iter()
                    .zip(&old_lines)
                    .all(|(actual, expected)| *actual == &expected[..])
            })
            .map(|(index, _)| index)
            .collect();
        let first = match candidates.as_slice() {
            [only] => *only,
            [] => {
                return Err(EditRefusal::new(
                    "patch_context",
                    format!(
                        "{path}: input hunk {} at patch line {}: hunk context did not match (the @@ line {} is advisory). Removed and context lines must match complete source lines, not substrings; regenerate with `git diff --no-color -- PATH`, or use `greppy replace-text` for an intentional substring replacement — nothing written",
                        hunk.input_hunk_number, hunk.input_line, hunk.declared_old_line
                    ),
                    13,
                ))
            }
            many if hunk.counted && many.contains(&hunk.declared_old_line.wrapping_sub(1)) => {
                hunk.declared_old_line - 1
            }
            many => {
                {
                    const MAX_REPORTED_CANDIDATES: usize = 5;
                    let candidate_ranges = many
                        .iter()
                        .take(MAX_REPORTED_CANDIDATES)
                        .map(|start| {
                            let first_line = start + 1;
                            let last_line = start + hunk.old_lines.len();
                            if first_line == last_line {
                                first_line.to_string()
                            } else {
                                format!("{first_line}-{last_line}")
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    let omitted = many.len().saturating_sub(MAX_REPORTED_CANDIDATES);
                    let omitted_suffix = if omitted == 0 {
                        String::new()
                    } else {
                        format!(", and {omitted} more")
                    };
                    return Err(EditRefusal::new(
                        "patch_context",
                        format!(
                            "{path}: input hunk {} at patch line {} matches more than once (candidate source lines {candidate_ranges}{omitted_suffix}) — nothing written",
                            hunk.input_hunk_number, hunk.input_line
                        ),
                        13,
                    ));
                }
            }
        };
        let start = line_ranges[first].0;
        let end = line_ranges[first + hunk.old_lines.len() - 1].1;
        // Only a hunk that reaches the end of the file can change its last
        // line break. A hunk without any new line leaves nothing behind.
        let final_ending = match hunk.final_newline {
            Some(stated) if end == content.len() => stated,
            _ => content[start..end].ends_with(b"\n"),
        };
        let replacement = hunk.new_lines.join(ending);
        let mut replacement = source_text::encode_like(content, replacement.as_bytes());
        if final_ending && !hunk.new_lines.is_empty() {
            replacement.extend_from_slice(ending.as_bytes());
        }
        edits.push((start, end, replacement));
    }
    edits.sort_by_key(|edit| edit.0);
    if edits.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return Err(EditRefusal::new(
            "invalid_patch",
            format!("{path}: patch hunks overlap"),
            20,
        ));
    }
    Ok(edit_splice(content, &mut edits))
}

/// Undo only writes this invocation actually published. A failed CAS target
/// belongs to another writer and must never be restored from our pre-image.
#[cfg(test)]
fn rollback_patch_file(
    root: &std::path::Path,
    path: &std::path::Path,
    before: &[u8],
    published: &[u8],
) -> std::result::Result<(), String> {
    greppy_edit::publish::publish_atomic(root, path, before, &edit_sha256_hex(published))
        .map(|_| ())
        .map_err(|error| error.to_string())
}

pub(crate) fn run_trained_patch(
    root_path: &std::path::Path,
    file_base: &std::path::Path,
    diff: Vec<u8>,
    dry_run: bool,
    verify: bool,
    allow_syntax_errors: bool,
) -> EditResult<EditRecord> {
    run_trained_patch_with_publish_hook(
        root_path,
        file_base,
        diff,
        dry_run,
        verify,
        allow_syntax_errors,
        |_| {},
    )
}

struct PlannedPatchFile {
    rel: String,
    abs: std::path::PathBuf,
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
    permissions: Option<std::fs::Permissions>,
    changed: Vec<(usize, usize)>,
}

fn publish_patch_transition(
    root: &std::path::Path,
    path: &std::path::Path,
    before: Option<&[u8]>,
    after: Option<&[u8]>,
    permissions: Option<std::fs::Permissions>,
) -> std::result::Result<(), String> {
    match (before, after) {
        (Some(before), Some(after)) => {
            greppy_edit::publish::publish_atomic(root, path, after, &edit_sha256_hex(before))
                .map(|_| ())
        }
        (None, Some(after)) => {
            greppy_edit::publish::publish_create_atomic(root, path, after, permissions).map(|_| ())
        }
        (Some(before), None) => {
            greppy_edit::publish::publish_delete_atomic(root, path, &edit_sha256_hex(before))
        }
        (None, None) => return Ok(()),
    }
    .map_err(|error| error.to_string())
}

fn run_trained_patch_with_publish_hook(
    root_path: &std::path::Path,
    file_base: &std::path::Path,
    diff: Vec<u8>,
    dry_run: bool,
    verify: bool,
    allow_syntax_errors: bool,
    mut before_publish: impl FnMut(usize),
) -> EditResult<EditRecord> {
    let parsed = parse_trained_patch(&diff)?;
    let mut targets = std::collections::HashSet::new();
    let mut planned = Vec::new();
    let mut allowances = Vec::new();
    for file in parsed {
        let (rel, abs, before, after, changed) = match file.operation {
            TrainedPatchOperation::Add(bytes) => {
                let (rel, abs) = edit_resolve_new_path(root_path, file_base, &file.path)?;
                let abs = greppy_edit::publish::require_new_inside_workspace(root_path, &abs)
                    .map_err(|error| {
                        EditRefusal::new(
                            "invalid_patch",
                            format!("{}: {error}; nothing written", file.path),
                            20,
                        )
                    })?;
                if let Some(message) = edit_validate_syntax(&rel, &[], &bytes, allow_syntax_errors)?
                {
                    allowances.push(message);
                }
                let changed = vec![(0, bytes.len())];
                (rel, abs, None, Some(bytes), changed)
            }
            operation => {
                let (rel, abs, content) = edit_read_file(root_path, file_base, &file.path)?;
                match operation {
                    TrainedPatchOperation::Update => {
                        let (after, changed) =
                            apply_trained_patch_file(&rel, &content, &file.hunks)?;
                        if let Some(message) =
                            edit_validate_syntax(&rel, &content, &after, allow_syntax_errors)?
                        {
                            allowances.push(message);
                        }
                        (rel, abs, Some(content), Some(after), changed)
                    }
                    TrainedPatchOperation::Delete => {
                        // A diff that deletes a file lists all of it.
                        if !file.hunks.is_empty()
                            && !apply_trained_patch_file(&rel, &content, &file.hunks)?
                                .0
                                .is_empty()
                        {
                            return Err(EditRefusal::new(
                                "patch_context",
                                format!(
                                    "{rel} has more lines than the patch removes — nothing written"
                                ),
                                13,
                            ));
                        }
                        (rel, abs, Some(content), None, vec![(0, 0)])
                    }
                    TrainedPatchOperation::Add(_) => unreachable!(),
                }
            }
        };
        let target = edit_lock_identity(&abs);
        if !targets.insert(target) {
            return Err(EditRefusal::new("invalid_patch", format!("{}: duplicate patch target; combine all hunks for this file under one ---/+++ header pair or one marker operation before retrying — nothing written", file.path), 20));
        }
        let permissions = if before.is_some() {
            Some(
                std::fs::metadata(&abs)
                    .map_err(|error| {
                        EditRefusal::new(
                            "file_unreadable",
                            format!("stat {}: {error}", file.path),
                            10,
                        )
                    })?
                    .permissions(),
            )
        } else {
            None
        };
        planned.push(PlannedPatchFile {
            rel,
            abs,
            before,
            after,
            permissions,
            changed,
        });
    }
    let already = planned.iter().all(|file| file.before == file.after);
    let exact_required = planned.len() > 1
        || planned
            .iter()
            .any(|file| file.changed.len() > 1 || file.before.is_none() || file.after.is_none());
    let exact_addresses = planned
        .iter()
        .map(|file| {
            if file.after.is_none() {
                format!("{} (deleted)", file.rel)
            } else {
                edit_exact_address(
                    &file.rel,
                    file.after.as_deref().unwrap_or_default(),
                    &file.changed,
                )
            }
        })
        .collect::<Vec<_>>();
    let mut record = EditRecord {
        files: planned.iter().map(|file| file.rel.clone()).collect(),
        span: planned.first().and_then(|file| {
            let (start, end) = file.changed.first().copied()?;
            Some(edit_span_lines(
                file.after.as_deref().unwrap_or_default(),
                start,
                end.saturating_sub(start),
            ))
        }),
        published: !dry_run,
        already_as_sent: already && !dry_run,
        ..EditRecord::default()
    };
    for file in &planned {
        record.operations.push(EditOperation {
            file: file.rel.clone(),
            ranges: file.changed.clone(),
            sha_before: file.before.as_deref().map(edit_sha256_hex),
            sha_after: file.after.as_deref().map(edit_sha256_hex),
            diff: Some(edit_unified_diff(
                &file.rel,
                file.before.as_deref().unwrap_or_default(),
                file.after.as_deref().unwrap_or_default(),
            )),
            ..EditOperation::default()
        });
    }
    if already || dry_run {
        edit_set_exact_receipt(&mut record, exact_addresses, exact_required);
        return Ok(record);
    }
    let before = planned
        .iter()
        .map(|file| UndoBefore {
            rel: file.rel.clone(),
            content: file.before.clone(),
        })
        .collect::<Vec<_>>();
    let transaction = edit_journal_open(root_path, &before)?;
    edit_journal_crash_hook()?;
    for (published_count, file) in planned.iter().enumerate() {
        before_publish(published_count);
        if let Err(error) = publish_patch_transition(
            root_path,
            &file.abs,
            file.before.as_deref(),
            file.after.as_deref(),
            None,
        ) {
            let mut conflicts = Vec::new();
            for file in planned[..published_count].iter().rev() {
                // Reverse only a transition we actually published; CAS/absence
                // guards refuse to overwrite an intervening writer.
                if let Err(reason) = publish_patch_transition(
                    root_path,
                    &file.abs,
                    file.after.as_deref(),
                    file.before.as_deref(),
                    file.permissions.clone(),
                ) {
                    conflicts.push(format!("{}: {reason}", file.rel));
                }
            }
            let journal = edit_journal_dir(root_path);
            if let Some(pending) = edit_journal_read(&edit_pending_path(
                &journal,
                transaction.as_deref().unwrap_or_default(),
            )) {
                if transaction
                    .as_deref()
                    .is_some_and(|id| pending["id"].as_str() == Some(id))
                {
                    if !conflicts.is_empty() {
                        let id = transaction.as_deref().unwrap_or_default();
                        edit_journal_write(
                            &journal.join(format!("rollback-conflict-{id}.json")),
                            &serde_json::json!({
                                "transaction": pending, "published_count": published_count, "conflicts": conflicts,
                            }),
                        );
                    }
                    edit_journal_abort(root_path, transaction.as_deref());
                }
            }
            let recovery = if conflicts.is_empty() {
                "earlier files written by this patch were rolled back; the failed target was left unchanged. Re-read the affected files before retrying".to_string()
            } else {
                format!("rollback refused to overwrite changed files: {}. Some patch writes may remain; inspect the affected files and rollback-conflict evidence in {} before retrying", conflicts.join("; "), journal.display())
            };
            return Err(EditRefusal::new(
                "publish_failed",
                format!("patch transaction failed: {error}; {recovery}"),
                16,
            ));
        }
    }
    if let Some(id) = transaction {
        edit_journal_close(root_path, &id)?;
        record.transaction_id = Some(id);
    }
    if verify {
        let verification = edit_verify(root_path, &record.files);
        record.diagnostics = Some(verification.diagnostics.clone());
        record.verification = Some(verification);
    }
    edit_set_exact_receipt(&mut record, exact_addresses, exact_required);
    if !allowances.is_empty() {
        edit_record_note_syntax(&mut record, allowances.join("\n"));
    }
    Ok(record)
}

pub(crate) fn edit_rename_receipt_addresses(
    root_path: &std::path::Path,
    certificate: &greppy_edit::certificate::Certificate,
    before: &[UndoBefore],
    old_name: &str,
    _new_name: &str,
) -> Vec<String> {
    let mut by_file: std::collections::BTreeMap<String, Vec<(usize, usize)>> =
        std::collections::BTreeMap::new();
    for operation in &certificate.operations {
        let file = edit_operation_path(operation, root_path);
        let Some(content) = before
            .iter()
            .find(|entry| entry.rel == file)
            .and_then(|entry| entry.content.as_deref())
        else {
            by_file
                .entry(file)
                .or_default()
                .push(edit_operation_line_span(operation, root_path));
            continue;
        };
        let mut ranges = operation.changed_byte_ranges.clone();
        ranges.sort_unstable();
        for (before_start, _) in ranges {
            // `changed_byte_ranges` are in the ORIGINAL file's coordinates
            // (greppy_edit::txn::Applied), so the line number is read from the
            // before image directly. This also keeps dry-run receipts exact,
            // when the result is not on disk.
            let before_start = before_start.min(content.len());
            by_file
                .entry(file.clone())
                .or_default()
                .push(edit_span_lines(
                    content,
                    before_start,
                    old_name
                        .len()
                        .min(content.len().saturating_sub(before_start)),
                ));
        }
    }
    by_file
        .into_iter()
        .map(|(file, spans)| edit_format_line_address(&file, &edit_merge_line_spans(spans)))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenameEdgeIdentity {
    Related,
    Unrelated,
    Unknown,
}

fn rename_edge_identity(
    edge_type: &str,
    properties: &serde_json::Value,
    owner: Option<&str>,
    name: &str,
) -> RenameEdgeIdentity {
    let known_path_owner = |property: &str| {
        properties
            .get(property)
            .and_then(|value| value.as_str())
            .filter(|path| !path.is_empty())
            .and_then(|path| path.strip_suffix(name))
            .and_then(|path| path.strip_suffix("::"))
            .filter(|owner| !owner.is_empty())
    };
    let owner_relation = |candidate: &str| match owner {
        Some(selected) if candidate == selected => RenameEdgeIdentity::Related,
        // A type of the standard library.
        Some(_) if candidate.starts_with("std::") => RenameEdgeIdentity::Unrelated,
        Some(selected)
            if candidate.ends_with(&format!("::{selected}"))
                || selected.ends_with(&format!("::{candidate}")) =>
        {
            RenameEdgeIdentity::Unknown
        }
        Some(_) => RenameEdgeIdentity::Unrelated,
        None => RenameEdgeIdentity::Unknown,
    };
    match edge_type {
        "CALLS"
            if properties
                .get("callee_form")
                .and_then(|value| value.as_str())
                == Some("receiver") =>
        {
            match properties
                .get("receiver_owner")
                .and_then(|value| value.as_str())
            {
                Some(candidate) if !candidate.is_empty() => owner_relation(candidate),
                Some(_) => RenameEdgeIdentity::Unknown,
                None => RenameEdgeIdentity::Unknown,
            }
        }
        "CALLS" if owner == Some("Function") => RenameEdgeIdentity::Related,
        "CALLS" if known_path_owner("callee_path").is_some() => {
            owner_relation(known_path_owner("callee_path").unwrap())
        }
        "CALLS" => RenameEdgeIdentity::Unknown,
        "USAGE" | "USES" if owner == Some("Function") => RenameEdgeIdentity::Related,
        "USAGE" | "USES" if known_path_owner("ref_path").is_some() => {
            owner_relation(known_path_owner("ref_path").unwrap())
        }
        "USAGE" | "USES" => RenameEdgeIdentity::Unknown,
        "TYPE_REF" | "IMPORTS" => RenameEdgeIdentity::Related,
        _ => RenameEdgeIdentity::Unrelated,
    }
}

fn rust_rename_reference_inventory(
    root_path: &std::path::Path,
    scopes: &std::collections::BTreeMap<String, Vec<(usize, usize)>>,
    owner: &str,
    short_name: &str,
    symbol: &str,
) -> EditResult<()> {
    let files = greppy_discover::walk(root_path).map_err(|error| {
        EditRefusal::new(
            "unresolved_reference",
            format!("cannot inventory Rust references for `{symbol}`: {error} — nothing written"),
            12,
        )
    })?;
    for entry in files {
        if std::path::Path::new(&entry.rel_path)
            .extension()
            .and_then(|value| value.to_str())
            != Some("rs")
        {
            continue;
        }
        let rel = entry.rel_path;
        let content = greppy_discover::read_stable_file(&entry.abs_path)
            .map(|(content, _)| content)
            .map_err(|error| {
                EditRefusal::new(
                    "unresolved_reference",
                    format!(
                        "cannot read {rel} while inventorying `{symbol}`: {error} — nothing written"
                    ),
                    12,
                )
            })?;
        let extraction = greppy_parser::extract(greppy_parser::Language::Rust, &content, &rel)
            .map_err(|error| {
                EditRefusal::new(
                    "unresolved_reference",
                    format!("cannot parse {rel} while inventorying `{symbol}`: {error} — nothing written"),
                    12,
                )
            })?;
        for edge in extraction.edges {
            let property = match edge.edge_type.as_str() {
                "CALLS" => "callee_name",
                "USAGE" | "USES" => "ref_name",
                _ => continue,
            };
            if edge
                .properties
                .get(property)
                .and_then(|value| value.as_str())
                .and_then(|value| value.rsplit("::").next())
                != Some(short_name)
            {
                continue;
            }
            let line_range = line_range_to_bytes(&content, edge.line as usize, edge.line as usize);
            let sites = greppy_edit::verbs::rename_identifier_sites(
                std::path::Path::new(&rel),
                &content,
                &[line_range],
                short_name,
            )
            .ok_or_else(|| {
                EditRefusal::new(
                    "unresolved_reference",
                    format!("cannot parse live Rust reference in {rel} for `{symbol}` — nothing written"),
                    12,
                )
            })?;
            if sites.is_empty() {
                continue;
            }
            match rename_edge_identity(&edge.edge_type, &edge.properties, Some(owner), short_name) {
                RenameEdgeIdentity::Unrelated => continue,
                RenameEdgeIdentity::Unknown => {
                    return Err(EditRefusal::new(
                        "unresolved_reference_identity",
                        format!("live Rust reference in {rel}:{} lacks identity proving whether it targets `{symbol}` — nothing written", edge.line),
                        12,
                    ));
                }
                RenameEdgeIdentity::Related => {}
            }
            let planned = scopes.get(&rel).map(Vec::as_slice).unwrap_or_default();
            if sites.iter().any(|site| !planned.contains(site)) {
                return Err(EditRefusal::new(
                    "unresolved_reference",
                    format!("live Rust reference in {rel}:{} targets `{symbol}` but is absent from the graph rename plan — refresh the index; nothing written", edge.line),
                    12,
                ));
            }
        }
    }
    Ok(())
}

fn rust_free_function_reference_inventory(
    root_path: &std::path::Path,
    scopes: &std::collections::BTreeMap<String, Vec<(usize, usize)>>,
    selected_files: &std::collections::BTreeSet<String>,
    short_name: &str,
    symbol: &str,
) -> EditResult<()> {
    let files = greppy_discover::walk(root_path).map_err(|error| {
        EditRefusal::new(
            "unresolved_reference",
            format!("cannot inventory Rust references for `{symbol}`: {error} — nothing written"),
            12,
        )
    })?;
    for entry in files {
        if std::path::Path::new(&entry.rel_path)
            .extension()
            .and_then(|value| value.to_str())
            != Some("rs")
        {
            continue;
        }
        let rel = entry.rel_path;
        let content = greppy_discover::read_stable_file(&entry.abs_path)
            .map(|(content, _)| content)
            .map_err(|error| {
                EditRefusal::new(
                    "unresolved_reference",
                    format!("cannot read {rel} while inventorying `{symbol}`: {error} — nothing written"),
                    12,
                )
            })?;
        let extraction = greppy_parser::extract(greppy_parser::Language::Rust, &content, &rel)
            .map_err(|error| {
                EditRefusal::new(
                    "unresolved_reference",
                    format!("cannot parse {rel} while inventorying `{symbol}`: {error} — nothing written"),
                    12,
                )
        })?;
        for edge in extraction.edges {
            let import_items = edge
                .properties
                .get("imported_items")
                .and_then(serde_json::Value::as_array);
            let (name_property, path_property) = match edge.edge_type.as_str() {
                "CALLS" => ("callee_name", "callee_path"),
                "USAGE" | "USES" => ("ref_name", "ref_path"),
                "IMPORTS" => ("imported_name", "path"),
                _ => continue,
            };
            let named_reference = edge
                .properties
                .get(name_property)
                .and_then(|value| value.as_str())
                .and_then(|value| value.rsplit("::").next())
                == Some(short_name);
            let grouped_import_reference = edge.edge_type == "IMPORTS"
                && import_items.is_some_and(|items| {
                    items.iter().any(|item| {
                        ["imported_name", "original_name"]
                            .into_iter()
                            .any(|property| {
                                item.get(property)
                                    .and_then(serde_json::Value::as_str)
                                    .and_then(|value| value.rsplit("::").next())
                                    == Some(short_name)
                            })
                    })
                });
            if !named_reference && !grouped_import_reference {
                continue;
            }
            let line_range = line_range_to_bytes(&content, edge.line as usize, edge.line as usize);
            let sites = greppy_edit::verbs::rename_identifier_sites(
                std::path::Path::new(&rel),
                &content,
                &[line_range],
                short_name,
            )
            .ok_or_else(|| {
                EditRefusal::new(
                    "unresolved_reference",
                    format!("cannot parse live Rust reference in {rel} for `{symbol}` — nothing written"),
                    12,
                )
            })?;
            if sites.is_empty() {
                continue;
            }
            let planned = scopes.get(&rel).map(Vec::as_slice).unwrap_or_default();
            if sites.iter().all(|site| planned.contains(site)) {
                continue;
            }
            let reference_path = edge
                .properties
                .get(path_property)
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty());
            let unqualified = reference_path.is_none() || reference_path == Some(short_name);
            let unplanned = sites
                .iter()
                .copied()
                .filter(|site| !planned.contains(site))
                .collect::<Vec<_>>();
            if !selected_files.contains(&rel)
                && unqualified
                && unplanned.iter().all(|site| {
                    rust_local_free_function_owns_site(&content, short_name, *site, false)
                })
            {
                continue;
            }
            return Err(EditRefusal::new(
                "unresolved_reference_identity",
                format!("live Rust free-function reference in {rel}:{} is not proven to target `{symbol}` or a distinct local definition — refresh the index; nothing written", edge.line),
                12,
            ));
        }
    }
    Ok(())
}

fn rust_local_free_function_owns_site(
    content: &[u8],
    short_name: &str,
    site: (usize, usize),
    glob_import_shadows: bool,
) -> bool {
    let rust = greppy_parser::Language::Rust;
    let Some((_, tree)) = greppy_parser::script::code_tree(rust, content) else {
        return false;
    };
    let Some(reference) = tree
        .root_node()
        .descendant_for_byte_range(site.0, site.1.saturating_sub(1).max(site.0))
    else {
        return false;
    };
    let mut reference_blocks = std::collections::BTreeSet::new();
    let mut reference_module = None;
    let mut ancestor = Some(reference);
    while let Some(node) = ancestor {
        if node.kind() == "block" {
            reference_blocks.insert((node.start_byte(), node.end_byte()));
        } else if reference_module.is_none() && matches!(node.kind(), "source_file" | "mod_item") {
            reference_module = Some((node.start_byte(), node.end_byte()));
        }
        ancestor = node.parent();
    }

    // A same-name import or local binding in an active lexical scope may
    // shadow an otherwise visible module function. Without name resolution it
    // is not positive evidence that the unqualified reference is local.
    let mut shadow_stack = vec![tree.root_node()];
    while let Some(node) = shadow_stack.pop() {
        if matches!(
            node.kind(),
            "use_declaration" | "let_declaration" | "parameter"
        ) && (node.kind() == "use_declaration" || node.start_byte() <= reference.start_byte())
        {
            let (active_scope, active_module_scope) = if node.kind() == "parameter" {
                let mut owner = node.parent();
                let mut active = false;
                while let Some(scope) = owner {
                    if scope.kind() == "function_item" {
                        active = scope.child_by_field_name("body").is_some_and(|body| {
                            reference_blocks.contains(&(body.start_byte(), body.end_byte()))
                        });
                        break;
                    }
                    owner = scope.parent();
                }
                (active, false)
            } else {
                let mut owner = node.parent();
                let mut active = false;
                let mut module_scope = false;
                while let Some(scope) = owner {
                    if matches!(scope.kind(), "source_file" | "mod_item" | "block") {
                        let key = (scope.start_byte(), scope.end_byte());
                        active = if scope.kind() == "block" {
                            reference_blocks.contains(&key)
                        } else {
                            reference_module == Some(key)
                        };
                        module_scope = active && scope.kind() != "block";
                        break;
                    }
                    owner = scope.parent();
                }
                (active, module_scope)
            };
            if active_scope {
                // Only the pattern binds a name. Calls in a let initializer
                // and names in a parameter type cannot shadow the function.
                let binding = if matches!(node.kind(), "let_declaration" | "parameter") {
                    node.child_by_field_name("pattern").unwrap_or(node)
                } else {
                    node
                };
                let mut declaration_stack = vec![binding];
                while let Some(part) = declaration_stack.pop() {
                    if node.kind() == "use_declaration"
                        && matches!(part.kind(), "use_wildcard" | "wildcard_import")
                        && (glob_import_shadows || !active_module_scope)
                    {
                        return false;
                    }
                    if matches!(part.kind(), "identifier" | "field_identifier")
                        && content.get(part.byte_range()) == Some(short_name.as_bytes())
                    {
                        return false;
                    }
                    let mut cursor = part.walk();
                    declaration_stack.extend(part.named_children(&mut cursor));
                }
            }
        }
        let mut cursor = node.walk();
        shadow_stack.extend(node.named_children(&mut cursor));
    }

    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.kind() == "function_item"
            && node
                .child_by_field_name("name")
                .and_then(|name| content.get(name.byte_range()))
                == Some(short_name.as_bytes())
        {
            let mut owner = node.parent();
            let mut associated = false;
            while let Some(scope) = owner {
                if matches!(scope.kind(), "impl_item" | "trait_item") {
                    associated = true;
                }
                if matches!(scope.kind(), "source_file" | "mod_item" | "block") {
                    if associated {
                        break;
                    }
                    let key = (scope.start_byte(), scope.end_byte());
                    let owns = if scope.kind() == "block" {
                        reference_blocks.contains(&key)
                    } else {
                        reference_module == Some(key)
                    };
                    if owns {
                        return true;
                    }
                    break;
                }
                owner = scope.parent();
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    false
}

fn require_rename_edge_identity(
    edge_type: &str,
    properties: &serde_json::Value,
    owner: Option<&str>,
    name: &str,
    symbol: &str,
    source_id: i64,
) -> EditResult<bool> {
    match rename_edge_identity(edge_type, properties, owner, name) {
        RenameEdgeIdentity::Related => Ok(true),
        RenameEdgeIdentity::Unrelated => Ok(false),
        RenameEdgeIdentity::Unknown => Err(EditRefusal::new(
            "unresolved_reference_identity",
            format!(
                "graph reference to `{symbol}` lacks owner identity at source node {source_id}; refresh the index or select a more specific symbol — nothing written"
            ),
            12,
        )),
    }
}

fn select_rename_reference_site(
    symbol: &str,
    short_name: &str,
    file_path: &str,
    sites: &[(usize, usize)],
) -> EditResult<Option<(usize, usize)>> {
    match sites {
        // A structurally valid source span with no live old identifier is a
        // stale graph candidate, not an unresolved source reference.
        [] => Ok(None),
        [site] => Ok(Some(*site)),
        _ => Err(EditRefusal::new(
            "ambiguous_reference",
            format!(
                "graph reference scope {file_path} contains {} live `{short_name}` identifiers for `{symbol}`; select a narrower symbol or refresh the index — nothing written",
                sites.len()
            ),
            12,
        )),
    }
}

pub(crate) fn run_trained_rename(
    root_path: &std::path::Path,
    root: Option<&str>,
    symbol: &str,
    new_name: &str,
    dry_run: bool,
    verify: bool,
) -> Result<EditResult<EditRecord>> {
    let mut open = None;
    let outcome = rename_symbol(
        root_path, root, symbol, new_name, dry_run, verify, &mut open,
    )?;
    Ok(outcome.map_err(|mut refusal| {
        // No index is stale here: these places leave open what they mean.
        if let Some(open) = open.filter(|_| {
            matches!(
                refusal.code,
                "unresolved_reference_identity" | "ambiguous_reference"
            )
        }) {
            refusal.message = open;
        }
        refusal
    }))
}

fn rename_symbol(
    root_path: &std::path::Path,
    root: Option<&str>,
    symbol: &str,
    new_name: &str,
    dry_run: bool,
    verify: bool,
    open: &mut Option<String>,
) -> Result<EditResult<EditRecord>> {
    let store = open_default_store_query_writer(root)?;
    let ids = match resolve_symbol_nodes(&store, Some(symbol)) {
        Ok(ids) => ids,
        Err(_) => {
            return Ok(Err(EditRefusal::new(
                "symbol_not_found",
                format!("no symbol `{symbol}`"),
                10,
            )))
        }
    };
    let mut def_nodes = Vec::new();
    for id in &ids {
        if let Some(node) = store.get_node(*id)? {
            if !node.file_path.is_empty() && node.start_line >= 1 {
                def_nodes.push(node);
            }
        }
    }
    if def_nodes.is_empty() {
        return Ok(Err(EditRefusal::new(
            "symbol_not_found",
            format!("no symbol `{symbol}`"),
            10,
        )));
    }
    let is_file = |node: &greppy_store::Node| {
        is_synthetic_file_anchor(&node.label, &node.name, &node.qualified_name)
    };
    if !def_nodes.iter().all(is_file) {
        def_nodes.retain(|node| !is_file(node));
    }
    if let Some(several) = crate::member_rename::unrelated(&store, &def_nodes)? {
        return Ok(Err(EditRefusal::new(
            "ambiguous_symbol",
            format!(
                "`{symbol}` is {} definitions, nothing written\n  {}",
                several.len(),
                several.join("\n  ")
            ),
            11,
        )
        .with("candidates", serde_json::json!(several))));
    }
    let short_name = def_nodes[0].name.clone();
    if def_nodes[0].properties.get("component").is_some() {
        let path = &def_nodes[0].file_path;
        let (folder, file) = path.split_at(path.rfind('/').map_or(0, |at| at + 1));
        let to = file.replacen(&short_name, new_name, 1);
        return Ok(Err(EditRefusal::new(
            "component_is_a_file",
            format!(
                "`{short_name}` is the file {path}, nothing written: move it with `git mv {path} {folder}{to}` and change its imports: greppy search-pattern --fixed '{file}'"
            ),
            11,
        )));
    }
    // `greppy rename Cup.@hot warm`
    let with_sign;
    let new_name = if short_name.starts_with('@') && !new_name.starts_with('@') {
        with_sign = format!("@{new_name}");
        &*with_sign
    } else {
        new_name
    };
    let in_full = crate::spellings::full_name(&def_nodes[0], new_name);
    let new_name = in_full.as_deref().unwrap_or(new_name);
    if let Some(tied) = crate::member_rename::tied_in_ruby(&store, root_path, &def_nodes[0])? {
        return Ok(Err(tied));
    }
    use std::collections::BTreeMap;
    let mut scopes: BTreeMap<String, Vec<(usize, usize)>> = BTreeMap::new();
    let rust = crate::member_rename::plan_rust(&store, root_path, &def_nodes, &short_name, symbol)?;
    let rust = match rust {
        Some(Ok(plan)) => Some(plan),
        Some(Err(crate::member_rename::Open::Never(refusal))) => return Ok(Err(refusal)),
        Some(Err(crate::member_rename::Open::At(places))) => {
            *open = Some(crate::member_rename::unproven(&short_name, symbol, &places));
            None
        }
        None => None,
    };
    let is_known = rust.is_some();
    let mut others = crate::spellings::others(&store, root_path, &def_nodes[0], new_name)?;
    let module = crate::spellings::module_in_elixir(&store, root_path, &def_nodes[0], new_name)?;
    let module = module.map(|(plan, short)| {
        others = short;
        plan
    });
    let members = match rust.or(module) {
        Some(plan) => Some(plan),
        None => {
            match crate::member_rename::plan(&store, root_path, &def_nodes, &short_name, symbol)? {
                Some(Ok(plan)) => Some(plan),
                Some(Err(refusal)) => return Ok(Err(refusal)),
                None => match crate::member_rename::plan_free(
                    &store,
                    root_path,
                    &def_nodes,
                    &short_name,
                    symbol,
                    false,
                )? {
                    Some(Ok(plan)) => Some(plan),
                    Some(Err(refusal)) => return Ok(Err(refusal)),
                    None => None,
                },
            }
        }
    };
    let selected = def_nodes.clone();
    let first_owner = def_nodes[0].qualified_name.rsplit("::").nth(1);
    let rust_method_inventory_eligible = first_owner.is_some()
        && def_nodes.iter().all(|def| {
            def.label == "Method"
                && def.file_path.ends_with(".rs")
                && def.qualified_name.rsplit("::").nth(1) == first_owner
        });
    let rust_free_function_inventory_eligible = def_nodes.iter().all(|def| {
        def.label == "Function"
            && def.file_path.ends_with(".rs")
            && symbol.starts_with(&format!("{}::", def.file_path))
    });
    let rust_inventory_eligible =
        rust_method_inventory_eligible || rust_free_function_inventory_eligible;
    let rust_method_owner = rust_method_inventory_eligible.then(|| first_owner.unwrap().to_owned());
    let rust_selected_files = def_nodes
        .iter()
        .map(|def| def.file_path.clone())
        .collect::<std::collections::BTreeSet<_>>();
    let exact = rust_inventory_eligible || members.is_some();
    let mut keys: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut notes = members.map_or_else(Vec::new, |plan| {
        scopes = plan.scopes;
        keys = plan.keys;
        def_nodes.clear();
        plan.notes
    });
    // Where a language has overloads this is what was meant; elsewhere it is not.
    let place = |file: &str, name: &str| {
        let owner = name.rsplit_once("::").map_or("", |(owner, _)| owner);
        (file.to_owned(), owner.to_owned())
    };
    for row in symbol_candidate_rows(&store, Some(new_name))? {
        let same_place = |def: &greppy_store::Node| {
            place(&def.file_path, &def.qualified_name) == place(&row.file_path, &row.qualified_name)
        };
        if row.name == new_name && selected.iter().any(same_place) {
            notes.push(format!(
                "`{new_name}` was already defined at {}:{}",
                row.file_path, row.start_line
            ));
        }
    }
    for def in &def_nodes {
        let owner = def.qualified_name.rsplit("::").nth(1);
        if !rust_inventory_eligible {
            scopes
                .entry(def.file_path.clone())
                .or_default()
                .push((0, usize::MAX));
            for edge in store.incoming_edges(def.id, None, 100_000)? {
                let Some(source) = store.get_node(edge.source_id)? else {
                    continue;
                };
                if source.file_path.is_empty() || source.start_line < 1 {
                    continue;
                }
                let Ok(content) = std::fs::read(root_path.join(&source.file_path)) else {
                    continue;
                };
                // An import stands outside of what the file defines.
                scopes.entry(source.file_path.clone()).or_default().extend(
                    crate::member_rename::lines_of(&edge.properties)
                        .map(|line| line_range_to_bytes(&content, line, line)),
                );
                let Some(span) = read_span_with_meta(
                    root_path,
                    &source.file_path,
                    source.start_line,
                    source.end_line,
                    usize::MAX,
                    false,
                ) else {
                    continue;
                };
                scopes
                    .entry(source.file_path.clone())
                    .or_default()
                    .push(line_range_to_bytes(
                        &content,
                        source.start_line as usize,
                        span.end_line as usize,
                    ));
            }
            continue;
        }
        let content = std::fs::read(root_path.join(&def.file_path))
            .map_err(|error| Error::io(format!("read {} for rename", def.file_path), error))?;
        let Some(span) = read_span_with_meta(
            root_path,
            &def.file_path,
            def.start_line,
            def.end_line,
            usize::MAX,
            false,
        ) else {
            return Ok(Err(EditRefusal::new(
                "symbol_not_found",
                format!("selected definition `{symbol}` no longer has a readable source span"),
                10,
            )));
        };
        let definition_range =
            line_range_to_bytes(&content, def.start_line as usize, span.end_line as usize);
        let definition_sites = greppy_edit::verbs::rename_definition_sites(
            std::path::Path::new(&def.file_path),
            &content,
            definition_range,
            &short_name,
        );
        let Some([definition_scope]) = definition_sites.as_deref() else {
            return Ok(Err(EditRefusal::new(
                "ambiguous_symbol",
                format!(
                    "selected definition `{symbol}` does not have one unique live `{short_name}` identifier in its indexed span"
                ),
                12,
            )));
        };
        scopes
            .entry(def.file_path.clone())
            .or_default()
            .push(*definition_scope);
        for edge in store.incoming_edges(def.id, None, 100_000)? {
            let property = match edge.edge_type.as_str() {
                // `<Card/>` is a call, too.
                "CALLS" if edge.properties.get("callee_name").is_none() => "ref_name",
                "CALLS" => "callee_name",
                "USAGE" | "USES" => "ref_name",
                "TYPE_REF" => "type_name",
                "IMPORTS" => "imported_name",
                _ => continue,
            };
            let Some(source) = store.get_node(edge.source_id)? else {
                return Ok(Err(EditRefusal::new(
                    "unresolved_reference",
                    format!("graph reference to `{symbol}` has no source node — nothing written"),
                    12,
                )));
            };
            if source.file_path.is_empty() || source.start_line < 1 {
                return Ok(Err(EditRefusal::new(
                    "unresolved_reference",
                    format!("graph reference to `{symbol}` has no readable source location — nothing written"),
                    12,
                )));
            }
            let Ok(content) = std::fs::read(root_path.join(&source.file_path)) else {
                return Ok(Err(EditRefusal::new(
                    "unresolved_reference",
                    format!(
                        "cannot read graph reference source {} for `{symbol}` — nothing written",
                        source.file_path
                    ),
                    12,
                )));
            };
            let Some(span) = read_span_with_meta(
                root_path,
                &source.file_path,
                source.start_line,
                source.end_line,
                usize::MAX,
                false,
            ) else {
                return Ok(Err(EditRefusal::new(
                    "unresolved_reference",
                    format!("cannot resolve graph reference source span {} for `{symbol}` — nothing written", source.file_path),
                    12,
                )));
            };
            let selected_local_call_scope = rust_free_function_inventory_eligible
                && edge.edge_type == "CALLS"
                && rust_selected_files.contains(&source.file_path)
                && matches!(source.label.as_str(), "Function" | "Method");
            let range = if selected_local_call_scope {
                line_range_to_bytes(&content, source.start_line as usize, span.end_line as usize)
            } else if rust_free_function_inventory_eligible {
                edge.properties
                    .get("line")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|line| usize::try_from(line).ok())
                    .filter(|line| *line >= 1)
                    .map(|line| line_range_to_bytes(&content, line, line))
                    .unwrap_or_else(|| {
                        line_range_to_bytes(
                            &content,
                            source.start_line as usize,
                            span.end_line as usize,
                        )
                    })
            } else {
                line_range_to_bytes(&content, source.start_line as usize, span.end_line as usize)
            };
            let Some(sites) = greppy_edit::verbs::rename_identifier_sites(
                std::path::Path::new(&source.file_path),
                &content,
                &[range],
                &short_name,
            ) else {
                return Ok(Err(EditRefusal::new(
                    "unresolved_reference",
                    format!(
                        "cannot parse graph reference scope {} for `{symbol}`; nothing written",
                        source.file_path
                    ),
                    12,
                )));
            };
            if sites.is_empty() {
                continue;
            }
            let Some(reference_name) = edge
                .properties
                .get(property)
                .and_then(|value| value.as_str())
            else {
                return Ok(Err(EditRefusal::new(
                    "unresolved_reference_identity",
                    format!(
                        "live graph reference to `{symbol}` at source node {} lacks `{property}` identity; refresh the index — nothing written",
                        edge.source_id
                    ),
                    12,
                )));
            };
            if reference_name.rsplit("::").next() != Some(short_name.as_str()) {
                continue;
            }
            match require_rename_edge_identity(
                &edge.edge_type,
                &edge.properties,
                owner,
                &short_name,
                symbol,
                edge.source_id,
            ) {
                Ok(false) => continue,
                Ok(true) => {}
                Err(refusal) => return Ok(Err(refusal)),
            }
            if selected_local_call_scope
                && sites.iter().all(|site| {
                    rust_selected_local_free_function_owns_site(
                        &content,
                        &short_name,
                        *definition_scope,
                        *site,
                    )
                })
            {
                scopes
                    .entry(source.file_path.clone())
                    .or_default()
                    .extend(sites);
                continue;
            }
            match select_rename_reference_site(symbol, &short_name, &source.file_path, &sites) {
                Ok(None) => continue,
                Ok(Some(site)) => scopes
                    .entry(source.file_path.clone())
                    .or_default()
                    .push(site),
                Err(refusal) => return Ok(Err(refusal)),
            }
        }
    }
    if is_known {
        // Every place that has the name is accounted for.
    } else if rust_method_inventory_eligible {
        if let Err(refusal) = rust_rename_reference_inventory(
            root_path,
            &scopes,
            rust_method_owner.as_deref().expect("eligible method owner"),
            &short_name,
            symbol,
        ) {
            return Ok(Err(refusal));
        }
    } else if rust_free_function_inventory_eligible {
        if let Err(refusal) = rust_free_function_reference_inventory(
            root_path,
            &scopes,
            &rust_selected_files,
            &short_name,
            symbol,
        ) {
            return Ok(Err(refusal));
        }
    }
    let options = greppy_edit::verbs::VerbOptions {
        dry_run,
        with_diff: true,
        expect_residual: Some(0),
        ..Default::default()
    };
    let mut exact = exact;
    if !exact {
        let text = crate::member_rename::without_locals(root_path, &scopes, &selected, &short_name);
        if let Some((sites, shorthand)) = text {
            (scopes, keys, exact) = (sites, shorthand, true);
        }
    }
    let publish = |scopes: BTreeMap<String, Vec<(usize, usize)>>,
                   keys: BTreeMap<String, Vec<usize>>,
                   exact: bool| {
        let mut scopes = scopes;
        for file in others.keys() {
            scopes.entry(file.clone()).or_default();
        }
        let scopes: Vec<greppy_edit::verbs::RenameFileScope> = scopes
            .into_iter()
            .map(|(rel_path, mut spans)| {
                spans.sort_unstable();
                spans.dedup();
                let keys = keys.get(&rel_path).cloned().unwrap_or_default();
                let others = others.get(&rel_path).cloned().unwrap_or_default();
                greppy_edit::verbs::RenameFileScope {
                    rel_path,
                    spans,
                    keys,
                    others,
                }
            })
            .collect();
        let before: Vec<UndoBefore> = scopes
            .iter()
            .map(|scope| UndoBefore {
                rel: scope.rel_path.clone(),
                content: std::fs::read(root_path.join(&scope.rel_path)).ok(),
            })
            .collect();
        let rename = if exact {
            greppy_edit::verbs::rename_symbol_files_scoped
        } else {
            greppy_edit::verbs::rename_symbol_files
        };
        rename(root_path, &scopes, &short_name, new_name, &options)
            .map(|certificate| (before, certificate))
    };
    let (mut before, mut certificate) = publish(scopes, keys, exact)?;
    // The old name stays somewhere: change what is proven and report the rest.
    if !exact && certificate.exit_code() != 0 {
        if let Some(Ok(plan)) = crate::member_rename::plan_free(
            &store,
            root_path,
            &selected,
            &short_name,
            symbol,
            true,
        )? {
            let (again, proven) = publish(plan.scopes, plan.keys, true)?;
            if proven.exit_code() == 0 {
                (before, certificate, notes) = (again, proven, plan.notes);
            }
        }
    }
    if certificate.exit_code() != 0 {
        if let Some(open) = open {
            return Ok(Err(EditRefusal::new(
                "unresolved_reference_identity",
                open.clone(),
                12,
            )));
        }
        let message = certificate.compact_failure_diagnosis().unwrap_or_else(|| {
            format!(
                "rename {} — nothing written",
                edit_status_name(certificate.status)
            )
        });
        return Ok(Err(EditRefusal::new(
            certificate_refusal_code(&certificate),
            message,
            certificate.exit_code(),
        )));
    }
    let exact_required = certificate.operations.len() > 1
        || certificate
            .operations
            .iter()
            .any(|operation| operation.changed_byte_ranges.len() > 1);
    let exact_addresses =
        edit_rename_receipt_addresses(root_path, &certificate, &before, &short_name, new_name);
    let mut files: Vec<String> = certificate
        .operations
        .iter()
        .map(|operation| edit_operation_path(operation, root_path))
        .collect();
    files.sort();
    files.dedup();
    let span = certificate
        .operations
        .first()
        .map(|operation| edit_operation_line_span(operation, root_path));
    let already = certificate.status == greppy_edit::Status::AlreadySatisfied;
    // Preserve the planner's exact change witness for both previews and writes.
    // Rename receipts need ranges/checksums, not another copy of function bodies.
    let operations = certificate
        .operations
        .iter()
        .map(|operation| EditOperation {
            file: edit_operation_path(operation, root_path),
            ranges: operation.changed_byte_ranges.clone(),
            sha_before: Some(operation.file_sha256_before.clone()),
            sha_after: operation.file_sha256_after.clone(),
            diff: operation.unified_diff.clone(),
            ..EditOperation::default()
        })
        .collect();
    let mut record = EditRecord {
        files,
        span,
        operations,
        published: !dry_run,
        already_as_sent: already && !dry_run,
        notes,
        ..EditRecord::default()
    };
    if certificate.published {
        match edit_journal_open(root_path, &before) {
            Ok(Some(id)) => {
                if let Err(error) = edit_journal_close(root_path, &id) {
                    return Ok(Err(error));
                }
                record.transaction_id = Some(id);
            }
            Ok(None) => {}
            Err(error) => {
                return Ok(Err(edit_published_failure(
                    "journal_finalize_failed",
                    format!(
                        "rename source edits were published, but undo recording failed: {}",
                        error.message
                    ),
                    16,
                )))
            }
        }
    }
    if verify && certificate.published {
        let verification = edit_verify(root_path, &record.files);
        record.diagnostics = Some(verification.diagnostics.clone());
        record.verification = Some(verification);
    }
    edit_set_exact_receipt(&mut record, exact_addresses, exact_required);
    Ok(Ok(record))
}

fn rust_selected_local_free_function_owns_site(
    content: &[u8],
    short_name: &str,
    definition_site: (usize, usize),
    reference_site: (usize, usize),
) -> bool {
    // A same-module item is resolved ahead of glob imports. Keep glob imports
    // conservative when proving an unrelated local definition, but do not let
    // them hide calls to the selected item in its own module.
    if !rust_local_free_function_owns_site(content, short_name, reference_site, false) {
        return false;
    }
    let rust = greppy_parser::Language::Rust;
    let Some((_, tree)) = greppy_parser::script::code_tree(rust, content) else {
        return false;
    };
    let node_at = |site: (usize, usize)| {
        tree.root_node()
            .descendant_for_byte_range(site.0, site.1.saturating_sub(1).max(site.0))
    };
    let (Some(definition), Some(reference)) = (node_at(definition_site), node_at(reference_site))
    else {
        return false;
    };
    let mut call = Some(reference);
    let mut unqualified_call = false;
    while let Some(node) = call {
        if node.kind() == "call_expression" {
            unqualified_call = node
                .child_by_field_name("function")
                .is_some_and(|function| function.byte_range() == reference.byte_range());
            break;
        }
        if matches!(node.kind(), "scoped_identifier" | "field_expression") {
            break;
        }
        call = node.parent();
    }
    if !unqualified_call {
        return false;
    }
    let mut definition_module = None;
    let mut ancestor = Some(definition);
    while let Some(node) = ancestor {
        if matches!(node.kind(), "source_file" | "mod_item") {
            definition_module = Some((node.start_byte(), node.end_byte()));
            break;
        }
        ancestor = node.parent();
    }
    let mut reference_module = None;
    let mut ancestor = Some(reference);
    while let Some(node) = ancestor {
        if matches!(node.kind(), "source_file" | "mod_item") {
            reference_module = Some((node.start_byte(), node.end_byte()));
            break;
        }
        ancestor = node.parent();
    }
    if definition_module.is_none() || definition_module != reference_module {
        return false;
    }

    // Cover binding forms that are not ordinary function parameters or `let`
    // declarations: for/match/if-let/while-let patterns and closure parameters.
    // Any earlier same-name binding whose lexical owner contains this call
    // makes the call's target ambiguous without name resolution.
    let mut binding_stack = vec![tree.root_node()];
    while let Some(candidate) = binding_stack.pop() {
        if matches!(candidate.kind(), "identifier" | "field_identifier")
            && candidate.start_byte() < reference.start_byte()
            && content.get(candidate.byte_range()) == Some(short_name.as_bytes())
        {
            let mut ancestor = candidate.parent();
            let mut binding_owner = None;
            while let Some(node) = ancestor {
                let binds_candidate = match node.kind() {
                    "parameter" | "closure_parameters" => true,
                    "let_declaration" | "for_expression" | "match_arm" | "let_condition" => {
                        node.child_by_field_name("pattern").is_some_and(|pattern| {
                            pattern.byte_range().contains(&candidate.start_byte())
                        })
                    }
                    _ => false,
                };
                if binds_candidate {
                    binding_owner = Some(node);
                    break;
                }
                if matches!(node.kind(), "function_item" | "mod_item" | "source_file") {
                    break;
                }
                ancestor = node.parent();
            }
            if let Some(binding) = binding_owner {
                let mut scope = Some(binding);
                while let Some(node) = scope {
                    if matches!(
                        node.kind(),
                        "block"
                            | "for_expression"
                            | "match_arm"
                            | "if_expression"
                            | "while_expression"
                            | "closure_expression"
                            | "function_item"
                    ) && node.byte_range().contains(&reference.start_byte())
                    {
                        return false;
                    }
                    scope = node.parent();
                }
            }
        }
        let mut cursor = candidate.walk();
        binding_stack.extend(candidate.named_children(&mut cursor));
    }

    // A nested function item can shadow the selected module function for only
    // part of the caller. Refuse expansion for any site inside such a block;
    // the persisted edge's exact line remains the only proven site.
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.kind() == "function_item"
            && node
                .child_by_field_name("name")
                .and_then(|name| content.get(name.byte_range()))
                == Some(short_name.as_bytes())
            && !node.byte_range().contains(&definition_site.0)
        {
            let mut owner = node.parent();
            while let Some(scope) = owner {
                if scope.kind() == "block" {
                    if scope.byte_range().contains(&reference_site.0) {
                        return false;
                    }
                    break;
                }
                if matches!(scope.kind(), "source_file" | "mod_item") {
                    break;
                }
                owner = scope.parent();
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    true
}

/// A full Rust replacement that supplies outer attributes owns those attributes
/// too. Without supplied attributes, preserve the existing prefix as before;
/// body-only edits never call this helper.
fn edit_rust_attribute_replacement_range(
    content: &[u8],
    range: (usize, usize),
    replacement: &[u8],
) -> (usize, usize) {
    let Ok(requested) = greppy_parser::parse(greppy_edit::Language::Rust, replacement) else {
        return range;
    };
    let mut cursor = requested.root_node().walk();
    let supplies_attributes = requested
        .root_node()
        .named_children(&mut cursor)
        .find_map(|node| match node.kind() {
            "attribute_item" => Some(true),
            "line_comment" | "block_comment" => None,
            _ => Some(false),
        })
        .unwrap_or(false);
    if !supplies_attributes {
        return range;
    }
    let rust = greppy_edit::Language::Rust;
    let Some((_, tree)) = greppy_parser::script::code_tree(rust, content) else {
        return range;
    };
    let Some(offset) = content
        .get(range.0..range.1)
        .and_then(|bytes| bytes.iter().position(|byte| !byte.is_ascii_whitespace()))
    else {
        return range;
    };
    let Some(mut node) = tree
        .root_node()
        .descendant_for_byte_range(range.0 + offset, range.1.saturating_sub(1))
    else {
        return range;
    };
    while !matches!(
        node.kind(),
        "function_item"
            | "struct_item"
            | "enum_item"
            | "trait_item"
            | "type_item"
            | "impl_item"
            | "mod_item"
            | "const_item"
            | "static_item"
    ) {
        let Some(parent) = node.parent() else {
            return range;
        };
        node = parent;
    }
    if node.end_byte() > range.1 {
        return range;
    }
    let mut start = node.start_byte();
    let mut previous = node.prev_named_sibling();
    while let Some(prefix) = previous {
        match prefix.kind() {
            "attribute_item" => start = prefix.start_byte(),
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        previous = prefix.prev_named_sibling();
    }
    let line_start = content[..start]
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |offset| offset + 1);
    if content[line_start..start]
        .iter()
        .all(|byte| byte.is_ascii_whitespace())
    {
        start = line_start;
    }
    (start.min(range.0), range.1)
}

pub(crate) fn dispatch_edit_grammar(
    command: EditCommand,
    json: bool,
    root: Option<&str>,
    root_path: &std::path::Path,
    file_base: &std::path::Path,
) -> Result<GrammarDispatch> {
    let code = match command {
        EditCommand::Replace {
            symbol,
            new,
            body,
            dry_run,
            verify,
        } => {
            let outcome = (|| -> EditResult<EditRecord> {
                let mut new_bytes = edit_positional_payload(new, "NEW")?;
                let symbol_label = symbol.clone();
                let spec = WhereSpec {
                    file: None,
                    old: None,
                    old_file: None,
                    pattern: None,
                    lines: None,
                    symbol: Some(symbol),
                    body,
                    target: None,
                    path: None,
                };
                let mut located =
                    edit_locate(&spec, SelectorKind::Symbol, root, root_path, file_base)?;
                if !body
                    && greppy_edit::language_for_path(std::path::Path::new(&located.rel))
                        == greppy_edit::Language::Rust
                {
                    edit_check_cardinality(&located, Some(1))?;
                    located.ranges[0] = edit_rust_attribute_replacement_range(
                        &located.content,
                        located.ranges[0],
                        &new_bytes,
                    );
                }
                if body {
                    edit_check_cardinality(&located, Some(1))?;
                    let (start, end) = located.ranges[0];
                    new_bytes = greppy_edit::verbs::replacement_body_preserving_delimiters(
                        &located.content[start..end],
                        &new_bytes,
                    );
                }
                let (new_content, changed) = edit_op_replace(&located, &new_bytes)?;
                if !body {
                    edit_keeps_neighbours(&located, &symbol_label, &new_content)?;
                }
                let mut record = edit_publish(
                    root_path,
                    &located,
                    new_content,
                    changed,
                    dry_run,
                    verify,
                    false,
                )?;
                if body {
                    edit_note_replaced_body(&mut record, &symbol_label);
                }
                Ok(record)
            })();
            emit_edit_outcome(outcome, json, None, root_path)?
        }
        EditCommand::ReplaceText {
            file,
            old,
            new,
            expect,
            regex,
            dry_run,
            verify,
            allow_syntax_errors,
        } => {
            let outcome = (|| -> EditResult<EditRecord> {
                let from_stdin = new.is_none();
                let mut new_bytes = edit_positional_payload(new, "NEW")?;
                // A heredoc always ends NEW with a newline. When OLD does not
                // end with one, that newline is an artifact of the heredoc and
                // left a stray blank line after every such edit (v3 bench, F3).
                if from_stdin && !regex && !old.ends_with('\n') && new_bytes.ends_with(b"\n") {
                    new_bytes.pop();
                    if new_bytes.ends_with(b"\r") && !old.ends_with('\r') {
                        new_bytes.pop();
                    }
                }
                edit_expect_positive(expect)?;
                let spec = WhereSpec {
                    file: Some(file),
                    old: (!regex).then_some(old.clone()),
                    old_file: None,
                    pattern: regex.then_some(old),
                    lines: None,
                    symbol: None,
                    body: false,
                    target: None,
                    path: None,
                };
                let kind = if regex {
                    SelectorKind::Pattern
                } else {
                    SelectorKind::Text
                };
                let located = edit_locate(&spec, kind, root, root_path, file_base)?;
                edit_check_cardinality(&located, expect)?;
                let (new_content, changed) = edit_op_replace(&located, &new_bytes)?;
                edit_publish(
                    root_path,
                    &located,
                    new_content,
                    changed,
                    dry_run,
                    verify,
                    allow_syntax_errors,
                )
            })();
            emit_edit_outcome(outcome, json, None, root_path)?
        }
        EditCommand::ReplaceLines {
            file,
            lines,
            new,
            dry_run,
            verify,
            allow_syntax_errors,
        } => {
            let outcome = (|| -> EditResult<EditRecord> {
                let new_bytes = edit_positional_payload(new, "NEW")?;
                let spec = WhereSpec {
                    file: Some(file),
                    old: None,
                    old_file: None,
                    pattern: None,
                    lines: Some(lines),
                    symbol: None,
                    body: false,
                    target: None,
                    path: None,
                };
                let located = edit_locate(&spec, SelectorKind::Lines, root, root_path, file_base)?;
                let (new_content, changed) = edit_op_replace(&located, &new_bytes)?;
                edit_publish(
                    root_path,
                    &located,
                    new_content,
                    changed,
                    dry_run,
                    verify,
                    allow_syntax_errors,
                )
            })();
            emit_edit_outcome(outcome, json, None, root_path)?
        }
        EditCommand::ReplaceSpan {
            handle,
            new,
            dry_run,
            verify,
        } => {
            let outcome = (|| -> EditResult<EditRecord> {
                let new_bytes = edit_positional_payload(new, "NEW")?;
                let spec = WhereSpec {
                    file: None,
                    old: None,
                    old_file: None,
                    pattern: None,
                    lines: None,
                    symbol: None,
                    body: false,
                    target: Some(handle),
                    path: None,
                };
                let located = edit_locate(&spec, SelectorKind::Target, root, root_path, file_base)?;
                let (new_content, changed) = edit_op_replace(&located, &new_bytes)?;
                edit_publish(
                    root_path,
                    &located,
                    new_content,
                    changed,
                    dry_run,
                    verify,
                    false,
                )
            })();
            emit_edit_outcome(outcome, json, None, root_path)?
        }
        EditCommand::Write {
            path,
            new,
            dry_run,
            verify,
            allow_syntax_errors,
        } => {
            let mut holds = None;
            let outcome = edit_positional_payload(new, "NEW").and_then(|bytes| {
                if path.ends_with(".json") && !dry_run && !json {
                    holds = crate::delivery::json_outline(&bytes);
                }
                run_trained_write(
                    root_path,
                    file_base,
                    &path,
                    bytes,
                    dry_run,
                    verify,
                    allow_syntax_errors,
                )
            });
            let code = emit_edit_outcome(outcome, json, None, root_path)?;
            if let Some(holds) = holds.filter(|_| code == 0) {
                println!("valid JSON{holds}");
            }
            code
        }
        EditCommand::Delete {
            symbol,
            dry_run,
            verify,
        } => {
            let outcome = (|| -> EditResult<EditRecord> {
                let spec = WhereSpec {
                    file: None,
                    old: None,
                    old_file: None,
                    pattern: None,
                    lines: None,
                    symbol: Some(symbol),
                    body: false,
                    target: None,
                    path: None,
                };
                let label = spec.symbol.clone().unwrap_or_default();
                let located = edit_locate(&spec, SelectorKind::Symbol, root, root_path, file_base)?;
                let (new_content, changed) = edit_op_delete(&located);
                edit_keeps_neighbours(&located, &label, &new_content)?;
                edit_publish(
                    root_path,
                    &located,
                    new_content,
                    changed,
                    dry_run,
                    verify,
                    false,
                )
            })();
            emit_edit_outcome(outcome, json, None, root_path)?
        }
        EditCommand::DeleteLines {
            file,
            lines,
            dry_run,
            verify,
            allow_syntax_errors,
        } => {
            let outcome = (|| -> EditResult<EditRecord> {
                let spec = WhereSpec {
                    file: Some(file),
                    old: None,
                    old_file: None,
                    pattern: None,
                    lines: Some(lines),
                    symbol: None,
                    body: false,
                    target: None,
                    path: None,
                };
                let located = edit_locate(&spec, SelectorKind::Lines, root, root_path, file_base)?;
                let (new_content, changed) = edit_op_delete(&located);
                edit_publish(
                    root_path,
                    &located,
                    new_content,
                    changed,
                    dry_run,
                    verify,
                    allow_syntax_errors,
                )
            })();
            emit_edit_outcome(outcome, json, None, root_path)?
        }
        EditCommand::InsertLines {
            file,
            line,
            new,
            dry_run,
            verify,
            allow_syntax_errors,
        } => {
            let outcome = (|| -> EditResult<EditRecord> {
                let mut inserted = edit_positional_payload(new, "NEW")?;
                let (rel, abs, content) = edit_read_file(root_path, file_base, &file)?;
                inserted = source_text::encode_like(&content, &inserted);
                let total = edit_line_count(&content);
                if line > total {
                    return Err(EditRefusal::new(
                        "range_out_of_bounds",
                        format!("{rel} has {total} line(s); cannot insert after line {line}"),
                        13,
                    ));
                }
                let ending: &[u8] = if content.windows(2).any(|pair| pair == b"\r\n") {
                    b"\r\n"
                } else {
                    b"\n"
                };
                if !inserted.ends_with(b"\n") {
                    inserted.extend_from_slice(ending);
                }
                let at = if line == 0 {
                    0
                } else {
                    line_range_to_bytes(&content, line, line).1
                };
                if line > 0 && at == content.len() && !content.ends_with(b"\n") {
                    let mut separated = ending.to_vec();
                    separated.extend_from_slice(&inserted);
                    inserted = separated;
                }
                let located = Located {
                    rel,
                    abs,
                    content,
                    ranges: vec![(at, at)],
                    kind: SelectorKind::Lines,
                    regex: None,
                    needle: None,
                };
                let mut edits = vec![(at, at, inserted)];
                let (new_content, changed) = edit_splice(&located.content, &mut edits);
                edit_publish(
                    root_path,
                    &located,
                    new_content,
                    changed,
                    dry_run,
                    verify,
                    allow_syntax_errors,
                )
            })();
            emit_edit_outcome(outcome, json, None, root_path)?
        }
        EditCommand::Rename {
            symbol,
            name,
            dry_run,
            verify,
        } => {
            let outcome = run_trained_rename(root_path, root, &symbol, &name, dry_run, verify)?;
            emit_edit_outcome(outcome, json, None, root_path)?
        }
        EditCommand::Undo {
            id,
            dry_run,
            verify,
        } => {
            let outcome = run_edit_undo(root_path, id.as_deref(), dry_run, verify);
            emit_edit_outcome(outcome, json, None, root_path)?
        }
        EditCommand::Patch {
            diff,
            dry_run,
            verify,
            allow_syntax_errors,
        } => {
            let outcome = edit_positional_payload(diff, "DIFF").and_then(|bytes| {
                run_trained_patch(
                    root_path,
                    file_base,
                    bytes,
                    dry_run,
                    verify,
                    allow_syntax_errors,
                )
            });
            emit_edit_outcome(outcome, json, None, root_path)?
        }
    };
    Ok(GrammarDispatch(code))
}

pub(crate) fn edit_status_name(status: greppy_edit::Status) -> &'static str {
    match status {
        greppy_edit::Status::Applied => "applied",
        greppy_edit::Status::AlreadySatisfied => "already-satisfied",
        greppy_edit::Status::NotFound => "not-found",
        greppy_edit::Status::Ambiguous => "ambiguous",
        greppy_edit::Status::Stale => "stale",
        greppy_edit::Status::InvalidResult => "invalid-result",
        greppy_edit::Status::ValidationFailed => "validation-failed",
        greppy_edit::Status::PublishFailed => "publish-failed",
    }
}

pub(crate) fn edit_operation_path(
    operation: &greppy_edit::certificate::OperationReport,
    root_path: &std::path::Path,
) -> String {
    let path = std::path::Path::new(&operation.file);
    let relative = if path.is_absolute() {
        path.strip_prefix(root_path).unwrap_or(path)
    } else {
        path
    };
    relative.to_string_lossy().replace('\\', "/")
}

pub(crate) fn edit_operation_line_span(
    operation: &greppy_edit::certificate::OperationReport,
    root_path: &std::path::Path,
) -> (usize, usize) {
    if let Some(span) = operation
        .unified_diff
        .as_deref()
        .and_then(diff_after_line_span)
    {
        return span;
    }
    let path = if std::path::Path::new(&operation.file).is_absolute() {
        std::path::PathBuf::from(&operation.file)
    } else {
        root_path.join(&operation.file)
    };
    let content = std::fs::read(path).unwrap_or_default();
    if let Some(start_byte) = operation
        .changed_byte_ranges
        .iter()
        .map(|range| range.0)
        .min()
    {
        let start = line_for_byte(&content, start_byte);
        let end = operation.node_after.as_deref().map_or_else(
            || {
                operation
                    .changed_byte_ranges
                    .iter()
                    .map(|range| line_for_byte(&content, range.1))
                    .max()
                    .unwrap_or(start)
            },
            |span| start.saturating_add(span.lines().count().max(1) - 1),
        );
        return (start, end.max(start));
    }
    let line_count = content.iter().filter(|byte| **byte == b'\n').count()
        + usize::from(!content.is_empty() && !content.ends_with(b"\n"));
    (1, line_count.max(1))
}

#[cfg(test)]
mod nearest_old_tests {
    use super::nearest_old_candidate;

    const FILE: &str =
        "fn clamp(value: i32) -> i32 {\n    if value > HIGH {\n        return value;\n    }\n    value\n}\n";

    #[test]
    fn whitespace_only_mismatch_points_at_exact_lines() {
        let found = nearest_old_candidate(
            FILE.as_bytes(),
            "  if value > HIGH {\n    return value;\n  }",
        )
        .unwrap();
        assert_eq!(
            found,
            (
                2,
                4,
                "    if value > HIGH {\n        return value;\n    }".to_string(),
                true
            )
        );
    }

    #[test]
    fn partially_matching_window_is_offered_as_similar() {
        let found = nearest_old_candidate(
            FILE.as_bytes(),
            "if value > HIGH {\n        return HIGH;\n    }",
        )
        .unwrap();
        assert_eq!((found.0, found.1, found.3), (2, 4, false));
    }

    #[test]
    fn unrelated_or_trivial_text_offers_nothing() {
        assert!(nearest_old_candidate(FILE.as_bytes(), "let q = 1;").is_none());
        assert!(nearest_old_candidate(FILE.as_bytes(), "}\nlet q = 1;").is_none());
        assert!(nearest_old_candidate(FILE.as_bytes(), "").is_none());
    }

    #[test]
    fn similarity_threshold_accepts_one_changed_identifier() {
        assert!(super::normalized_line_matches(
            "return value;",
            "return valuX;"
        ));
        let found = nearest_old_candidate(
            FILE.as_bytes(),
            "    if value > HIGH {\n        return valuX;\n    }",
        )
        .unwrap();
        assert_eq!((found.0, found.1, found.3), (2, 4, false));
    }

    #[test]
    fn similarity_below_threshold_is_not_a_match() {
        assert!(!super::normalized_line_matches(
            "return value;",
            "return other;"
        ));
        assert!(nearest_old_candidate(
            FILE.as_bytes(),
            "    if value > HIGH {\n        return other;\nnot the brace",
        )
        .is_none());
    }
}

#[cfg(test)]
mod patch_rollback_tests {
    use super::*;

    /// The journal lies where the environment says, which other tests change.
    fn environment() -> std::sync::MutexGuard<'static, ()> {
        crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn rename_edge_requires_selected_method_identity_evidence() {
        let selected = serde_json::json!({
            "callee_name": "next",
            "callee_form": "receiver",
            "receiver_owner": "Scheduler"
        });
        let unrelated = serde_json::json!({
            "callee_name": "next",
            "callee_form": "receiver",
            "receiver_owner": "Iterator"
        });
        let misleading = serde_json::json!({
            "callee_name": "next",
            "callee_form": "receiver"
        });
        let empty_receiver = serde_json::json!({
            "callee_name": "next",
            "callee_form": "receiver",
            "receiver_owner": ""
        });
        let associated = serde_json::json!({
            "callee_name": "next",
            "callee_form": "direct",
            "callee_path": "Scheduler::next"
        });
        let unqualified_path = serde_json::json!({
            "callee_name": "next",
            "callee_form": "direct",
            "callee_path": "next"
        });
        let null_path = serde_json::json!({
            "callee_name": "next",
            "callee_form": "direct",
            "callee_path": null
        });
        let empty_path = serde_json::json!({
            "callee_name": "next",
            "callee_form": "direct",
            "callee_path": ""
        });
        let non_string_path = serde_json::json!({
            "callee_name": "next",
            "callee_form": "direct",
            "callee_path": 7
        });
        let qualified_same_tail = serde_json::json!({
            "callee_name": "next",
            "callee_form": "direct",
            "callee_path": "a::Scheduler::next"
        });

        assert_eq!(
            rename_edge_identity("CALLS", &selected, Some("Scheduler"), "next"),
            RenameEdgeIdentity::Related
        );
        assert_eq!(
            rename_edge_identity("CALLS", &associated, Some("Scheduler"), "next"),
            RenameEdgeIdentity::Related
        );
        assert_eq!(
            rename_edge_identity("CALLS", &unrelated, Some("Scheduler"), "next"),
            RenameEdgeIdentity::Unrelated
        );
        assert_eq!(
            rename_edge_identity("CALLS", &misleading, Some("Scheduler"), "next"),
            RenameEdgeIdentity::Unknown
        );
        assert_eq!(
            rename_edge_identity("CALLS", &empty_receiver, Some("Scheduler"), "next"),
            RenameEdgeIdentity::Unknown
        );
        assert_eq!(
            rename_edge_identity("CALLS", &unqualified_path, Some("Scheduler"), "next"),
            RenameEdgeIdentity::Unknown
        );
        assert_eq!(
            rename_edge_identity("CALLS", &null_path, Some("Scheduler"), "next"),
            RenameEdgeIdentity::Unknown
        );
        assert_eq!(
            rename_edge_identity("CALLS", &empty_path, Some("Scheduler"), "next"),
            RenameEdgeIdentity::Unknown
        );
        assert_eq!(
            rename_edge_identity("CALLS", &non_string_path, Some("Scheduler"), "next"),
            RenameEdgeIdentity::Unknown
        );
        assert_eq!(
            rename_edge_identity("CALLS", &qualified_same_tail, Some("Scheduler"), "next"),
            RenameEdgeIdentity::Unknown
        );
        let refusal = require_rename_edge_identity(
            "CALLS",
            &misleading,
            Some("Scheduler"),
            "next",
            "Scheduler::next",
            42,
        )
        .unwrap_err();
        assert_eq!(refusal.code, "unresolved_reference_identity");
        assert!(refusal.message.contains("source node 42"));

        let dir = tempfile::tempdir().unwrap();
        let selected_path = dir.path().join("selected.rs");
        let caller_path = dir.path().join("caller.rs");
        std::fs::write(&selected_path, b"impl Scheduler { fn next(&self) {} }\n").unwrap();
        std::fs::write(&caller_path, b"fn call(s: &Scheduler) { s.next(); }\n").unwrap();
        let before_selected = std::fs::read(&selected_path).unwrap();
        let before_caller = std::fs::read(&caller_path).unwrap();
        assert!(require_rename_edge_identity(
            "CALLS",
            &misleading,
            Some("Scheduler"),
            "next",
            "Scheduler::next",
            42,
        )
        .is_err());
        assert_eq!(std::fs::read(&selected_path).unwrap(), before_selected);
        assert_eq!(std::fs::read(&caller_path).unwrap(), before_caller);

        assert_eq!(
            select_rename_reference_site("Scheduler::next", "next", "stale.rs", &[])
                .unwrap_or_else(|refusal| panic!("{}", refusal.message)),
            None
        );
        assert_eq!(
            select_rename_reference_site("Scheduler::next", "next", "caller.rs", &[(30, 34)])
                .unwrap_or_else(|refusal| panic!("{}", refusal.message)),
            Some((30, 34))
        );
        assert!(select_rename_reference_site(
            "Scheduler::next",
            "next",
            "ambiguous.rs",
            &[(10, 14), (30, 34)]
        )
        .is_err());
    }

    #[test]
    fn trailing_empty_hunk_reports_exact_header_and_recovery() {
        let diff = b"--- a/patch-repro.txt\n+++ b/patch-repro.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+TWO\n@@\n";
        let refusal = match parse_trained_patch(diff) {
            Err(refusal) => refusal,
            Ok(_) => panic!("empty hunk must be refused"),
        };
        assert_eq!(refusal.code, "invalid_patch");
        assert!(refusal
            .message
            .contains("hunk 2 at patch input line 7 is empty"));
        assert!(refusal.message.contains("remove its @@ header"));
        assert!(refusal.message.contains("nothing written"));
        let recovered = &diff[..diff.len() - 3];
        let files =
            parse_trained_patch(recovered).unwrap_or_else(|refusal| panic!("{}", refusal.message));
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].hunks.len(), 1);
    }

    #[test]
    fn qualified_rust_free_function_rename_preserves_distinct_copy() {
        let dir = tempfile::tempdir().unwrap();
        let selected =
            b"fn get_lit_str() {}\nfn selected_caller() { get_lit_str(); get_lit_str(); }\n";
        // A module-level wildcard cannot shadow an explicit local function.
        // Serde's two independent attr.rs copies both import symbol::*.
        let unrelated = b"mod symbols { pub const TAG: u8 = 0; }\nuse symbols::*;\nfn get_lit_str() {}\nfn unrelated_caller() { let Some(value) = Some(get_lit_str()) else { return; }; let _ = value; }\n";
        std::fs::write(dir.path().join("selected.rs"), selected).unwrap();
        std::fs::write(dir.path().join("unrelated.rs"), unrelated).unwrap();
        let sites = greppy_edit::verbs::rename_identifier_sites(
            std::path::Path::new("selected.rs"),
            selected,
            &[(0, selected.len())],
            "get_lit_str",
        )
        .unwrap();
        let scopes = std::collections::BTreeMap::from([("selected.rs".to_string(), sites.clone())]);
        rust_free_function_reference_inventory(
            dir.path(),
            &scopes,
            &std::collections::BTreeSet::from(["selected.rs".to_string()]),
            "get_lit_str",
            "selected.rs::get_lit_str",
        )
        .unwrap_or_else(|refusal| panic!("{}", refusal.message));
        let certificate = greppy_edit::verbs::rename_symbol_files_scoped(
            dir.path(),
            &[greppy_edit::verbs::RenameFileScope {
                rel_path: "selected.rs".into(),
                spans: sites,
                ..Default::default()
            }],
            "get_lit_str",
            "get_str_literal",
            &greppy_edit::verbs::VerbOptions {
                expect_residual: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(certificate.status, greppy_edit::Status::Applied);
        let changed = std::fs::read(dir.path().join("selected.rs")).unwrap();
        assert_eq!(
            changed,
            b"fn get_str_literal() {}\nfn selected_caller() { get_str_literal(); get_str_literal(); }\n"
        );
        assert_eq!(
            std::fs::read(dir.path().join("unrelated.rs")).unwrap(),
            unrelated
        );
        assert_eq!(
            greppy_edit::txn::syntax_counts(greppy_parser::Language::Rust, &changed),
            Some(greppy_edit::txn::SyntaxCounts {
                errors: 0,
                missing: 0
            })
        );
    }

    #[test]
    fn qualified_rust_free_function_unknown_caller_refuses_before_publish() {
        let _env = environment();
        let dir = tempfile::tempdir().unwrap();
        let selected = b"fn get_lit_str() {}\n";
        let unknown = b"mod selected;\nmod other { fn get_lit_str() {} }\nuse crate::selected::get_lit_str;\nfn caller() { get_lit_str(); }\n";
        std::fs::write(dir.path().join("selected.rs"), selected).unwrap();
        std::fs::write(dir.path().join("lib.rs"), unknown).unwrap();
        let sites = greppy_edit::verbs::rename_identifier_sites(
            std::path::Path::new("selected.rs"),
            selected,
            &[(0, selected.len())],
            "get_lit_str",
        )
        .unwrap();
        let scopes = std::collections::BTreeMap::from([("selected.rs".to_string(), sites)]);
        let refusal = rust_free_function_reference_inventory(
            dir.path(),
            &scopes,
            &std::collections::BTreeSet::from(["selected.rs".to_string()]),
            "get_lit_str",
            "selected.rs::get_lit_str",
        )
        .unwrap_err();
        assert_eq!(refusal.code, "unresolved_reference_identity");
        assert!(refusal.message.contains("lib.rs"));
        assert_eq!(
            std::fs::read(dir.path().join("selected.rs")).unwrap(),
            selected
        );
        assert_eq!(std::fs::read(dir.path().join("lib.rs")).unwrap(), unknown);
    }

    #[test]
    fn rust_free_function_local_proof_is_lexically_scoped() {
        let source = b"fn get_lit_str() {}\nfn top() { get_lit_str(); }\nmod left { fn get_lit_str() {} fn local() { get_lit_str(); } }\nmod right { fn caller() { get_lit_str(); } }\n";
        let sites = greppy_edit::verbs::rename_identifier_sites(
            std::path::Path::new("scope.rs"),
            source,
            &[(0, source.len())],
            "get_lit_str",
        )
        .unwrap();
        assert_eq!(sites.len(), 5);
        assert!(rust_local_free_function_owns_site(
            source,
            "get_lit_str",
            sites[1],
            true
        ));
        assert!(rust_local_free_function_owns_site(
            source,
            "get_lit_str",
            sites[3],
            true
        ));
        assert!(!rust_local_free_function_owns_site(
            source,
            "get_lit_str",
            sites[4],
            true
        ));
    }

    #[test]
    fn rust_local_binding_proof_ignores_initializer_references_and_parameter_types() {
        let cases: &[(&[u8], bool)] = &[
            (b"fn get_lit_str() {}\nfn caller() { let value = get_lit_str(); }\n", true),
            (b"fn get_lit_str() {}\nfn caller() { let Some(value) = Some(get_lit_str()) else { return; }; }\n", true),
            (b"fn get_lit_str() {}\nfn caller() { let get_lit_str = || {}; get_lit_str(); }\n", false),
            (b"type get_lit_str = ();\nfn get_lit_str() {}\nfn caller(arg: get_lit_str) { get_lit_str(); }\n", true),
        ];
        for (source, expected) in cases {
            let sites = greppy_edit::verbs::rename_identifier_sites(
                std::path::Path::new("bindings.rs"),
                source,
                &[(0, source.len())],
                "get_lit_str",
            )
            .unwrap();
            assert_eq!(
                rust_local_free_function_owns_site(
                    source,
                    "get_lit_str",
                    *sites.last().unwrap(),
                    false
                ),
                *expected,
                "{}",
                String::from_utf8_lossy(source),
            );
        }
    }

    #[test]
    fn selected_local_free_function_proof_rejects_nested_identity_changes() {
        let block_shadow = b"fn get_lit_str() {}\nfn caller() { get_lit_str(); { fn get_lit_str() {} get_lit_str(); } }\n";
        let block_sites = greppy_edit::verbs::rename_identifier_sites(
            std::path::Path::new("block.rs"),
            block_shadow,
            &[(0, block_shadow.len())],
            "get_lit_str",
        )
        .unwrap();
        assert_eq!(block_sites.len(), 4);
        assert!(rust_selected_local_free_function_owns_site(
            block_shadow,
            "get_lit_str",
            block_sites[0],
            block_sites[1],
        ));
        assert!(!rust_selected_local_free_function_owns_site(
            block_shadow,
            "get_lit_str",
            block_sites[0],
            block_sites[3],
        ));

        let nested_module = b"fn get_lit_str() {}\nmod other { fn get_lit_str() {} fn caller() { get_lit_str(); } }\n";
        let module_sites = greppy_edit::verbs::rename_identifier_sites(
            std::path::Path::new("module.rs"),
            nested_module,
            &[(0, nested_module.len())],
            "get_lit_str",
        )
        .unwrap();
        assert_eq!(module_sites.len(), 3);
        assert!(!rust_selected_local_free_function_owns_site(
            nested_module,
            "get_lit_str",
            module_sites[0],
            module_sites[2],
        ));

        let block_glob = b"fn get_lit_str() {}\nfn caller() { use other::*; get_lit_str(); }\n";
        let glob_sites = greppy_edit::verbs::rename_identifier_sites(
            std::path::Path::new("block-glob.rs"),
            block_glob,
            &[(0, block_glob.len())],
            "get_lit_str",
        )
        .unwrap();
        assert_eq!(glob_sites.len(), 2);
        assert!(!rust_selected_local_free_function_owns_site(
            block_glob,
            "get_lit_str",
            glob_sites[0],
            glob_sites[1],
        ));

        let mixed_form =
            b"fn get_lit_str() {}\nfn caller() { get_lit_str(); other::get_lit_str(); }\n";
        let mixed_sites = greppy_edit::verbs::rename_identifier_sites(
            std::path::Path::new("mixed.rs"),
            mixed_form,
            &[(0, mixed_form.len())],
            "get_lit_str",
        )
        .unwrap();
        assert_eq!(mixed_sites.len(), 3);
        assert!(rust_selected_local_free_function_owns_site(
            mixed_form,
            "get_lit_str",
            mixed_sites[0],
            mixed_sites[1],
        ));
        assert!(!rust_selected_local_free_function_owns_site(
            mixed_form,
            "get_lit_str",
            mixed_sites[0],
            mixed_sites[2],
        ));

        let closure_shadow = b"fn get_lit_str() {}\nfn caller() { let invoke = |get_lit_str| get_lit_str(); invoke(|| {}); }\n";
        let closure_sites = greppy_edit::verbs::rename_identifier_sites(
            std::path::Path::new("closure.rs"),
            closure_shadow,
            &[(0, closure_shadow.len())],
            "get_lit_str",
        )
        .unwrap();
        assert_eq!(closure_sites.len(), 3);
        assert!(!rust_selected_local_free_function_owns_site(
            closure_shadow,
            "get_lit_str",
            closure_sites[0],
            closure_sites[2],
        ));

        let match_shadow = b"fn get_lit_str() {}\nfn caller(value: Option<fn()>) { match value { Some(get_lit_str) => get_lit_str(), None => {} } }\n";
        let match_sites = greppy_edit::verbs::rename_identifier_sites(
            std::path::Path::new("match.rs"),
            match_shadow,
            &[(0, match_shadow.len())],
            "get_lit_str",
        )
        .unwrap();
        assert_eq!(match_sites.len(), 3);
        assert!(!rust_selected_local_free_function_owns_site(
            match_shadow,
            "get_lit_str",
            match_sites[0],
            match_sites[2],
        ));

        for (path, source) in [
            (
                "for.rs",
                b"fn get_lit_str() {}\nfn caller(items: Vec<fn()>) { for get_lit_str in items { get_lit_str(); } }\n".as_slice(),
            ),
            (
                "if-let.rs",
                b"fn get_lit_str() {}\nfn caller(value: Option<fn()>) { if let Some(get_lit_str) = value { get_lit_str(); } }\n".as_slice(),
            ),
            (
                "while-let.rs",
                b"fn get_lit_str() {}\nfn caller(mut value: Option<fn()>) { while let Some(get_lit_str) = value.take() { get_lit_str(); } }\n".as_slice(),
            ),
        ] {
            let sites = greppy_edit::verbs::rename_identifier_sites(
                std::path::Path::new(path),
                source,
                &[(0, source.len())],
                "get_lit_str",
            )
            .unwrap();
            assert_eq!(sites.len(), 3, "{path}");
            assert!(!rust_selected_local_free_function_owns_site(
                source,
                "get_lit_str",
                sites[0],
                sites[2],
            ));
        }

        let serde_shape = b"fn get_lit_str() {}\nfn caller() { if let Some(_) = get_lit_str() {} if let Some(_) = get_lit_str() {} if let Some(_) = get_lit_str() {} }\n";
        let serde_sites = greppy_edit::verbs::rename_identifier_sites(
            std::path::Path::new("serde-shape.rs"),
            serde_shape,
            &[(0, serde_shape.len())],
            "get_lit_str",
        )
        .unwrap();
        assert_eq!(serde_sites.len(), 4);
        for site in &serde_sites[1..] {
            assert!(rust_selected_local_free_function_owns_site(
                serde_shape,
                "get_lit_str",
                serde_sites[0],
                *site,
            ));
        }
    }

    #[test]
    fn associated_method_cannot_prove_free_function_ownership() {
        let source = b"struct Helper;\nimpl Helper { fn get_lit_str() {} }\nuse crate::selected::get_lit_str;\nfn caller() { get_lit_str(); }\n";
        let sites = greppy_edit::verbs::rename_identifier_sites(
            std::path::Path::new("method.rs"),
            source,
            &[(0, source.len())],
            "get_lit_str",
        )
        .unwrap();
        assert_eq!(sites.len(), 3);
        assert!(!rust_local_free_function_owns_site(
            source,
            "get_lit_str",
            sites[2],
            true
        ));
    }

    #[test]
    fn associated_method_alone_does_not_own_free_function_call() {
        let source = b"struct Helper;\nimpl Helper { fn get_lit_str() {} }\nfn caller() { get_lit_str(); }\n";
        let sites = greppy_edit::verbs::rename_identifier_sites(
            std::path::Path::new("method-only.rs"),
            source,
            &[(0, source.len())],
            "get_lit_str",
        )
        .unwrap();
        assert_eq!(sites.len(), 2);
        assert!(!rust_local_free_function_owns_site(
            source,
            "get_lit_str",
            sites[1],
            true
        ));
    }

    #[test]
    fn block_import_prevents_module_function_ownership_proof() {
        let source = b"fn get_lit_str() {}\nfn caller() { use crate::selected::get_lit_str; get_lit_str(); }\n";
        let sites = greppy_edit::verbs::rename_identifier_sites(
            std::path::Path::new("shadow.rs"),
            source,
            &[(0, source.len())],
            "get_lit_str",
        )
        .unwrap();
        assert_eq!(sites.len(), 3);
        assert!(!rust_local_free_function_owns_site(
            source,
            "get_lit_str",
            sites[2],
            true
        ));
    }

    #[test]
    fn block_glob_import_prevents_module_function_ownership_proof() {
        let source =
            b"fn get_lit_str() {}\nfn caller() { use crate::selected::*; get_lit_str(); }\n";
        let sites = greppy_edit::verbs::rename_identifier_sites(
            std::path::Path::new("glob.rs"),
            source,
            &[(0, source.len())],
            "get_lit_str",
        )
        .unwrap();
        assert_eq!(sites.len(), 2);
        assert!(!rust_local_free_function_owns_site(
            source,
            "get_lit_str",
            sites[1],
            false
        ));
    }

    #[test]
    fn glob_without_old_name_needs_no_edit_but_live_glob_call_must_be_planned() {
        let dir = tempfile::tempdir().unwrap();
        let selected = b"pub fn get_lit_str() {}\n";
        std::fs::write(dir.path().join("selected.rs"), selected).unwrap();
        std::fs::write(
            dir.path().join("glob_only.rs"),
            b"pub use crate::selected::*;\n",
        )
        .unwrap();
        let selected_sites = greppy_edit::verbs::rename_identifier_sites(
            std::path::Path::new("selected.rs"),
            selected,
            &[(0, selected.len())],
            "get_lit_str",
        )
        .unwrap();
        let scopes =
            std::collections::BTreeMap::from([("selected.rs".to_string(), selected_sites)]);
        let selected_files = std::collections::BTreeSet::from(["selected.rs".to_string()]);
        rust_free_function_reference_inventory(
            dir.path(),
            &scopes,
            &selected_files,
            "get_lit_str",
            "selected.rs::get_lit_str",
        )
        .unwrap_or_else(|refusal| panic!("{}", refusal.message));

        std::fs::write(
            dir.path().join("glob_call.rs"),
            b"use crate::selected::*;\nfn caller() { get_lit_str(); }\n",
        )
        .unwrap();
        let refusal = rust_free_function_reference_inventory(
            dir.path(),
            &scopes,
            &selected_files,
            "get_lit_str",
            "selected.rs::get_lit_str",
        )
        .expect_err("live call omitted from graph plan must refuse");
        assert_eq!(refusal.code, "unresolved_reference_identity");
        assert!(refusal.message.contains("glob_call.rs"));
    }

    #[test]
    fn partial_line_patch_refusal_identifies_hunk_and_preserves_original() {
        let _env = environment();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("example.txt");
        let original = b"head\nlock();declare();\ntail\n";
        std::fs::write(&path, original).unwrap();
        let diff = b"--- a/example.txt\n+++ b/example.txt\n@@ -99,1 +99,2 @@\n-head\n+HEAD\n+extra\n@@ -88,1 +89,2 @@\n-lock();\n+timer();\n+lock();\n";
        assert_eq!(
            std::str::from_utf8(original)
                .unwrap()
                .matches("lock();")
                .count(),
            1
        );
        for dry_run in [false, true] {
            let refusal = match run_trained_patch_with_publish_hook(
                dir.path(),
                dir.path(),
                diff.to_vec(),
                dry_run,
                false,
                false,
                |_| panic!("partial-line hunk must refuse before any publish"),
            ) {
                Err(refusal) => refusal,
                Ok(_) => panic!("partial source line was accepted as a complete diff line"),
            };
            assert_eq!(refusal.code, "patch_context");
            assert_eq!(refusal.exit, 13);
            assert!(refusal.message.contains("input hunk 2 at patch line 7"));
            assert!(refusal.message.contains("@@ line 88 is advisory"));
            assert!(refusal
                .message
                .contains("complete source lines, not substrings"));

            assert!(refusal.message.contains("git diff --no-color -- PATH"));
            assert!(refusal.message.contains("greppy replace-text"));
            assert!(refusal.message.contains("nothing written"));
            assert!(!refusal.message.contains("declare();"));
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
        let corrected = parse_trained_patch(
            b"--- a/example.txt\n+++ b/example.txt\n@@ -99,1 +99,2 @@\n-head\n+HEAD\n+extra\n@@ -88,1 +89,2 @@\n-lock();declare();\n+timer();\n+lock();declare();\n",
        )
        .unwrap_or_else(|refusal| panic!("{}", refusal.message));
        let (after, _) = apply_trained_patch_file("example.txt", original, &corrected[0].hunks)
            .unwrap_or_else(|refusal| panic!("{}", refusal.message));
        assert_eq!(after, b"HEAD\nextra\ntimer();\nlock();declare();\ntail\n");
    }

    #[test]
    fn patches_keep_line_breaks_and_find_the_stated_place() {
        let _env = environment();
        let apply = |content: &str, hunks: &str| {
            let diff = format!("--- a/f.txt\n+++ b/f.txt\n{hunks}");
            let files = parse_trained_patch(diff.as_bytes())
                .unwrap_or_else(|refusal| panic!("{}", refusal.message));
            apply_trained_patch_file("f.txt", content.as_bytes(), &files[0].hunks)
                .map(|(after, _)| String::from_utf8(after).unwrap())
                .map_err(|refusal| refusal.code)
        };
        let none = "\\ No newline at end of file\n";
        for (content, hunks, expected) in [
            // The line break at the end of the file is itself a change.
            (
                "a\nb",
                format!("@@ -1,2 +1,2 @@\n a\n-b\n{none}+b\n"),
                "a\nb\n",
            ),
            (
                "a\nb\n",
                format!("@@ -1,2 +1,2 @@\n a\n-b\n+b\n{none}"),
                "a\nb",
            ),
            (
                "a\nb",
                format!("@@ -1,2 +1,2 @@\n-a\n+c\n b\n{none}"),
                "c\nb",
            ),
            ("a\nb", format!("@@ -2 +2 @@\n-b\n{none}+c\n{none}"), "a\nc"),
            // Without a word about it, it stays as it is.
            ("a\nb", "@@ -2 +2 @@\n-b\n+c\n".into(), "a\nc"),
            // A removed line leaves no empty one.
            ("a\nb\nc\n", "@@ -2 +1,0 @@\n-b\n".into(), "a\nc\n"),
            // An empty context line without its blank, and padding.
            (
                "a\n\nb\n",
                "@@ -1,3 +1,3 @@\n a\n\n-b\n+c\n\n".into(),
                "a\n\nc\n",
            ),
            // Equal places: the position of a counted hunk decides.
            (
                "x\ny\nx\ny\n",
                "@@ -4 +4 @@\n-y\n+z\n".into(),
                "x\ny\nx\nz\n",
            ),
            ("a\r\nb\r\n", "@@ -2 +2 @@\n-b\n+c\n".into(), "a\r\nc\r\n"),
        ] {
            assert_eq!(
                apply(content, &hunks).unwrap(),
                expected,
                "{content:?} {hunks:?}"
            );
        }
        for unclear in ["@@\n-y\n+z\n", "@@ -4,2 +4,2 @@\n-y\n+z\n"] {
            assert_eq!(
                apply("x\ny\nx\ny\n", unclear),
                Err("patch_context"),
                "{unclear:?}"
            );
        }
    }

    #[test]
    fn guarded_c_header_write_and_invalid_replacement_are_atomic() {
        let _env = environment();
        let dir = tempfile::tempdir().unwrap();
        let valid = include_bytes!("../../edit/tests/fixtures/guarded-protocol.h").to_vec();
        run_trained_write(
            dir.path(),
            dir.path(),
            "protocol.h",
            valid.clone(),
            false,
            false,
            false,
        )
        .unwrap_or_else(|error| panic!("{}", error.message));
        assert_eq!(std::fs::read(dir.path().join("protocol.h")).unwrap(), valid);
        let malformed = String::from_utf8(valid.clone()).unwrap().replacen(
            "fma_codec_name(uint32_t codec);",
            "fma_codec_name(uint32_t codec;",
            1,
        );
        let refusal = match run_trained_write(
            dir.path(),
            dir.path(),
            "protocol.h",
            malformed.into_bytes(),
            false,
            false,
            false,
        ) {
            Err(error) => error,
            Ok(_) => panic!("malformed header accepted"),
        };
        assert_eq!(refusal.code, "invalid_result");
        assert_eq!(std::fs::read(dir.path().join("protocol.h")).unwrap(), valid);
    }

    #[test]
    fn duplicate_patch_targets_are_refused_before_any_publish() {
        let _env = environment();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("example.txt");
        std::fs::write(&path, b"one\nkeep\ntwo\n").unwrap();
        for second in ["example.txt", "./example.txt"] {
            for dry_run in [false, true] {
                let diff = format!(
                    "--- a/example.txt\n+++ b/example.txt\n@@ -1 +1 @@\n-one\n+ONE\n--- a/{second}\n+++ b/{second}\n@@ -3 +3 @@\n-two\n+TWO\n"
                );
                let result = run_trained_patch_with_publish_hook(
                    dir.path(),
                    dir.path(),
                    diff.into_bytes(),
                    dry_run,
                    false,
                    false,
                    |_| panic!("duplicate target must be rejected during planning"),
                );
                let refusal = match result {
                    Err(refusal) => refusal,
                    Ok(_) => panic!("duplicate target was accepted"),
                };
                assert_eq!(refusal.code, "invalid_patch");
                assert_eq!(refusal.exit, 20);
                assert!(refusal.message.contains("duplicate patch target"));
                assert!(refusal.message.contains("one ---/+++ header pair"));
                assert!(!refusal.message.contains("stale plan"));
                assert_eq!(std::fs::read(&path).unwrap(), b"one\nkeep\ntwo\n");
            }
        }
        let grouped = parse_trained_patch(
            b"--- a/example.txt\n+++ b/example.txt\n@@ -1 +1 @@\n-one\n+ONE\n@@ -3 +3 @@\n-two\n+TWO\n",
        ).unwrap_or_else(|refusal| panic!("{}", refusal.message));
        assert_eq!(grouped.len(), 1);
        let (after, _) =
            apply_trained_patch_file("example.txt", b"one\nkeep\ntwo\n", &grouped[0].hunks)
                .unwrap_or_else(|refusal| panic!("{}", refusal.message));
        assert_eq!(after, b"ONE\nkeep\nTWO\n");
    }

    #[test]
    fn mixed_marker_patch_rolls_back_existence_changes_after_late_failure() {
        let _env = environment();
        let dir = tempfile::tempdir().unwrap();
        let update = dir.path().join("update.txt");
        let added = dir.path().join("nested/add.txt");
        let deleted = dir.path().join("delete.txt");
        let late = dir.path().join("late.txt");
        let diff = b"*** Begin Patch\n*** Update File: update.txt\n@@\n-old\n+new\n*** Add File: nested/add.txt\n+created\n*** Delete File: delete.txt\n*** Update File: late.txt\n@@\n-late\n+LATE\n*** End Patch\n";
        for conflict in [false, true] {
            std::fs::write(&update, b"old\n").unwrap();
            std::fs::write(&deleted, b"deleted original\n").unwrap();
            std::fs::write(&late, b"late\n").unwrap();
            if added.exists() {
                std::fs::remove_file(&added).unwrap();
            }
            let result = run_trained_patch_with_publish_hook(
                dir.path(),
                dir.path(),
                diff.to_vec(),
                false,
                false,
                false,
                |index| {
                    if index == 3 {
                        std::fs::write(&late, b"other writer\n").unwrap();
                        if conflict {
                            std::fs::write(&added, b"other creator\n").unwrap();
                            std::fs::write(&deleted, b"recreated by other writer\n").unwrap();
                        }
                    }
                },
            );
            let refusal = result.err().expect("late stale plan must refuse");
            assert_eq!(refusal.code, "publish_failed");
            assert_eq!(std::fs::read(&update).unwrap(), b"old\n");
            assert_eq!(std::fs::read(&late).unwrap(), b"other writer\n");
            if conflict {
                assert!(refusal.message.contains("Some patch writes may remain"));
                assert_eq!(std::fs::read(&added).unwrap(), b"other creator\n");
                assert_eq!(
                    std::fs::read(&deleted).unwrap(),
                    b"recreated by other writer\n"
                );
            } else {
                assert!(refusal.message.contains("were rolled back"));
                assert!(!added.exists());
                assert_eq!(std::fs::read(&deleted).unwrap(), b"deleted original\n");
            }
        }
    }

    #[test]
    fn mixed_marker_deletion_race_preserves_the_failed_target() {
        let _env = environment();
        let dir = tempfile::tempdir().unwrap();
        let update = dir.path().join("update.txt");
        let added = dir.path().join("add.txt");
        let deleted = dir.path().join("delete.txt");
        std::fs::write(&update, b"old\n").unwrap();
        std::fs::write(&deleted, b"original\n").unwrap();
        let diff = b"*** Begin Patch\n*** Update File: update.txt\n@@\n-old\n+new\n*** Add File: add.txt\n+created\n*** Delete File: delete.txt\n*** End Patch\n";
        let result = run_trained_patch_with_publish_hook(
            dir.path(),
            dir.path(),
            diff.to_vec(),
            false,
            false,
            false,
            |index| {
                if index == 2 {
                    std::fs::write(&deleted, b"other writer\n").unwrap();
                }
            },
        );
        assert_eq!(result.err().unwrap().code, "publish_failed");
        assert_eq!(std::fs::read(&update).unwrap(), b"old\n");
        assert!(!added.exists());
        assert_eq!(std::fs::read(&deleted).unwrap(), b"other writer\n");
    }

    #[test]
    fn mixed_marker_interrupted_publication_retains_recoverable_preimages() {
        let _env = environment();
        let dir = tempfile::tempdir().unwrap();
        let update = dir.path().join("update.txt");
        let added = dir.path().join("add.txt");
        let deleted = dir.path().join("delete.txt");
        std::fs::write(&update, b"old\n").unwrap();
        std::fs::write(&deleted, b"original\n").unwrap();
        let diff = b"*** Begin Patch\n*** Update File: update.txt\n@@\n-old\n+new\n*** Add File: add.txt\n+created\n*** Delete File: delete.txt\n*** Update File: update2.txt\n@@\n-old\n+new\n*** End Patch\n";
        std::fs::write(dir.path().join("update2.txt"), b"old\n").unwrap();
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = run_trained_patch_with_publish_hook(
                dir.path(),
                dir.path(),
                diff.to_vec(),
                false,
                false,
                false,
                |index| {
                    if index == 3 {
                        panic!("simulate interruption after mixed publication");
                    }
                },
            );
        }));
        assert!(interrupted.is_err());
        assert_eq!(std::fs::read(&update).unwrap(), b"new\n");
        assert!(added.exists());
        assert!(!deleted.exists());
        let journal = edit_journal_dir(dir.path());
        let pending = std::fs::read_dir(&journal)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("pending-")
            })
            .unwrap();
        let record = edit_journal_read(&pending).unwrap();
        edit_journal_restore(dir.path(), &record, false)
            .unwrap_or_else(|refusal| panic!("{}", refusal.message));
        assert_eq!(std::fs::read(&update).unwrap(), b"old\n");
        assert!(!added.exists());
        assert_eq!(std::fs::read(&deleted).unwrap(), b"original\n");
    }

    #[test]
    fn mixed_marker_creation_collision_rolls_back_only_published_updates() {
        let _env = environment();
        let dir = tempfile::tempdir().unwrap();
        let update = dir.path().join("update.txt");
        let added = dir.path().join("add.txt");
        std::fs::write(&update, b"old\n").unwrap();
        let diff = b"*** Begin Patch\n*** Update File: update.txt\n@@\n-old\n+new\n*** Add File: add.txt\n+created\n*** End Patch\n";
        let result = run_trained_patch_with_publish_hook(
            dir.path(),
            dir.path(),
            diff.to_vec(),
            false,
            false,
            false,
            |index| {
                if index == 1 {
                    std::fs::write(&added, b"racing creator\n").unwrap();
                }
            },
        );
        assert_eq!(result.err().unwrap().code, "publish_failed");
        assert_eq!(std::fs::read(&update).unwrap(), b"old\n");
        assert_eq!(std::fs::read(&added).unwrap(), b"racing creator\n");
    }

    #[test]
    fn failed_patch_never_rolls_back_the_unpublished_conflict_target() {
        let _env = environment();
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.txt");
        let last = dir.path().join("last.txt");
        std::fs::write(&first, b"before\n").unwrap();
        std::fs::write(&last, b"original\n").unwrap();
        let diff = b"--- a/first.txt\n+++ b/first.txt\n@@ -1 +1 @@\n-before\n+after\n--- a/last.txt\n+++ b/last.txt\n@@ -1 +1 @@\n-original\n+patched\n";
        let result = run_trained_patch_with_publish_hook(
            dir.path(),
            dir.path(),
            diff.to_vec(),
            false,
            false,
            false,
            |index| {
                if index == 1 {
                    std::fs::write(&last, b"concurrent-success\n").unwrap();
                }
            },
        );
        assert!(result.is_err());
        assert_eq!(std::fs::read(&first).unwrap(), b"before\n");
        assert_eq!(std::fs::read(&last).unwrap(), b"concurrent-success\n");
        assert!(std::fs::read_dir(edit_journal_dir(dir.path()))
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("pending-")));
        // This test alone created the journal under its unique temporary root hash.
        std::fs::remove_dir_all(edit_journal_dir(dir.path())).unwrap();
    }

    #[test]
    fn edit_coordination_waits_and_does_not_exclude_disjoint_files() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("journal");
        let command = |file: &str| EditCommand::ReplaceText {
            file: file.into(),
            old: "a".into(),
            new: Some("b".into()),
            expect: None,
            regex: false,
            dry_run: false,
            verify: false,
            allow_syntax_errors: false,
        };
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        std::fs::write(dir.path().join("b.txt"), "a").unwrap();
        let first = acquire_edit_command_locks(&journal, &command("a.txt"), dir.path()).unwrap();
        let other = acquire_edit_command_locks(&journal, &command("b.txt"), dir.path()).unwrap();
        drop(other);
        let identity = edit_lock_identity(&dir.path().join("a.txt"));
        let name = format!(
            "file-{}",
            edit_sha256_hex(identity.as_os_str().as_encoded_bytes())
        );
        let begin = std::time::Instant::now();
        assert!(edit_lock_until(
            &journal,
            &name,
            greppy_core::cache::LockMode::Exclusive,
            begin + std::time::Duration::from_millis(30)
        )
        .is_err());
        assert!(begin.elapsed() >= std::time::Duration::from_millis(30));
        drop(first);
        assert!(acquire_edit_command_locks(&journal, &command("a.txt"), dir.path()).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn file_lock_identity_resolves_symlinks_before_parent_components() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("real/child")).unwrap();
        std::fs::write(dir.path().join("real/a.txt"), "A").unwrap();
        std::os::unix::fs::symlink(dir.path().join("real/child"), dir.path().join("link")).unwrap();
        assert_eq!(
            edit_lock_identity(&dir.path().join("link/../a.txt")),
            edit_lock_identity(&dir.path().join("real/a.txt"))
        );
    }

    #[test]
    fn rollback_restores_our_published_image() {
        let _env = environment();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, b"our patch").unwrap();
        rollback_patch_file(dir.path(), &path, b"before", b"our patch").unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"before");
    }

    #[test]
    fn rollback_preserves_a_later_writers_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, b"someone else").unwrap();
        assert!(rollback_patch_file(dir.path(), &path, b"before", b"our patch").is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"someone else");
    }

    #[test]
    fn rollback_does_not_recreate_a_concurrently_deleted_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        assert!(rollback_patch_file(dir.path(), &path, b"before", b"our patch").is_err());
        assert!(!path.exists());
    }
}
