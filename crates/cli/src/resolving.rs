//! Turning a name the agent typed into nodes in the graph.
//!
//! Split out of `lib.rs`; `use super::*` keeps every private helper there
//! reachable, and no behaviour changes.

use super::*;

/// How an unknown flag relates to the flags the subcommand really has.
///
/// The three cases need different answers, and collapsing them is what let a
/// typo through: dropping `--jsoon` and answering in text serves a caller who
/// asked for JSON the wrong shape of answer, which is worse than a refusal.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UnknownFlagKind {
    /// The subcommand lists this flag, yet clap rejected it: retired here.
    RetiredHere,
    /// Within a typo's distance of a real flag, so the intent is known.
    TypoOf,
    /// Nothing close. The caller invented it; dropping it is safe.
    Invented,
}

pub(crate) fn classify_unknown_flag(
    argv: &[std::ffi::OsString],
    subcommand: &str,
    clap_message: &str,
) -> Option<UnknownFlagKind> {
    let unknown = unknown_flag_name(clap_message)?;
    let candidates = subcommand_flag_candidates(argv, subcommand);
    let closest = candidates
        .into_iter()
        .min_by_key(|candidate| levenshtein(&unknown, candidate))?;
    Some(match levenshtein(&unknown, closest) {
        0 => UnknownFlagKind::RetiredHere,
        1..=2 => UnknownFlagKind::TypoOf,
        _ => UnknownFlagKind::Invented,
    })
}

pub(crate) fn closest_valid_invocation(
    argv: &[std::ffi::OsString],
    subcommand: &str,
    clap_message: &str,
) -> Option<String> {
    let invocation = grep_passthrough_args(argv);
    if subcommand == "web"
        && invocation.get(1).and_then(|arg| arg.to_str()) == Some("session")
        && invocation.get(2).and_then(|arg| arg.to_str()) == Some("new")
        && clap_message.contains("unrecognized subcommand 'new'")
    {
        return Some(
            "use `greppy web session create --profile project`; `new` is not a session command"
                .into(),
        );
    }
    // Browser verbs have different nested grammars. The graph-flag candidate
    // table below does not describe them: e.g. suggesting --max for an
    // unsupported --tab turns a page id into an invalid integer (or silently
    // changes meaning when the id happens to be numeric). Keep the real nested
    // clap usage instead of inventing an executable repair from edit distance.
    if subcommand == "web" {
        return None;
    }
    let unknown = unknown_flag_name(clap_message)?;
    let unknown = unknown.as_str();
    // This is a symbol-read option, not a misspelling of the boolean --all.
    // Replacing only its name would leave the line count as another filename.
    if subcommand == "read-file" && unknown == "--tail" {
        return Some(
            "`read-file` accepts `--lines A:B` for an explicit line range or `--all` \
             for the complete file; `--tail N` is supported by `greppy read SYMBOL`, \
             not by `read-file`"
                .into(),
        );
    }
    let candidates = subcommand_flag_candidates(argv, subcommand);
    let replacement = candidates
        .into_iter()
        .min_by_key(|candidate| levenshtein(unknown, candidate))?;
    let distance = levenshtein(unknown, replacement);
    if distance > 4 || distance == 0 {
        return None;
    }
    Some(
        argv.iter()
            .map(|argument| {
                let argument = argument.to_string_lossy();
                let value = if argument == unknown {
                    replacement
                } else {
                    argument.as_ref()
                };
                shell_quote_cli(value)
            })
            .collect::<Vec<_>>()
            .join(" "),
    )
}

#[cfg(test)]
mod suggestion_tests {
    use super::*;

    #[test]
    fn file_tail_guidance_never_turns_the_count_into_a_filename() {
        for args in [
            vec!["greppy", "read-file", "a file.rs", "--tail", "80"],
            vec!["greppy", "read-file", "a file.rs", "--tail=80"],
            vec![
                "greppy",
                "--root",
                "/repo",
                "read-file",
                "a.rs",
                "--tail",
                "2",
            ],
        ] {
            let argv: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
            let suggestion = closest_valid_invocation(
                &argv,
                "read-file",
                "error: unexpected argument '--tail' found",
            )
            .expect("actionable guidance");
            assert!(suggestion.contains("--lines A:B"));
            assert!(suggestion.contains("greppy read SYMBOL"));
            assert!(!suggestion.contains("--all 80"));
            assert!(!suggestion.contains("--all 2"));
            assert!(!suggestion.contains("--tail=80"));
        }
    }

    #[test]
    fn browser_context_flag_is_not_repaired_into_graph_limit() {
        for page in ["page-7729-1", "1"] {
            let argv: Vec<std::ffi::OsString> = [
                "greppy",
                "web",
                "assert",
                "css=#start",
                "--tab",
                page,
                "--json",
            ]
            .into_iter()
            .map(Into::into)
            .collect();
            assert_eq!(
                closest_valid_invocation(&argv, "web", "error: unexpected argument '--tab' found"),
                None
            );
        }
    }

    #[test]
    fn browser_session_creation_keeps_the_explicit_supported_repair() {
        let argv: Vec<std::ffi::OsString> = ["greppy", "web", "session", "new"]
            .into_iter()
            .map(Into::into)
            .collect();
        let suggestion =
            closest_valid_invocation(&argv, "web", "error: unrecognized subcommand 'new'").unwrap();
        assert!(suggestion.contains("greppy web session create --profile project"));
    }

    #[test]
    fn graph_json_typo_keeps_its_existing_repair() {
        let argv: Vec<std::ffi::OsString> = ["greppy", "search-symbol", "marker", "--jsoon"]
            .into_iter()
            .map(Into::into)
            .collect();
        let suggestion = closest_valid_invocation(
            &argv,
            "search-symbol",
            "error: unexpected argument '--jsoon' found",
        )
        .unwrap();
        assert_eq!(suggestion, "greppy search-symbol marker --json");
    }
}

/// The flags `subcommand` actually accepts, for near-miss comparison.
fn subcommand_flag_candidates(argv: &[std::ffi::OsString], subcommand: &str) -> Vec<&'static str> {
    let mut candidates = vec![
        "--root",
        "--device",
        "--json",
        "--code",
        "--all",
        "--limit",
        "--max",
        "--max-bytes",
        "--offset",
    ];
    let invocation = grep_passthrough_args(argv);
    let nested_edit = if subcommand == "edit" {
        invocation.get(1).and_then(|argument| argument.to_str())
    } else {
        None
    };
    candidates.extend(match subcommand {
        "read" => vec!["--symbol", "--path", "--handle", "--lines", "--line"],
        "who-calls" | "callees" | "brief" | "semantic-search" | "semantic" => {
            vec!["--path"]
        }
        "search-code" => vec![
            "--path",
            "--changed",
            "--staged",
            "--since",
            "--base",
            "--no-code",
            "--fixed",
        ],
        "changes" => vec!["--base"],
        "search-symbols" => vec!["--path", "--kind"],
        "impact" => vec!["--direction", "--edge", "--depth", "--since", "--base"],
        "trace" => vec!["--symbol", "--direction", "--edge", "--depth"],
        "path" => vec!["--from", "--to", "--edge"],
        "graph-locate" => vec!["--file", "--line"],
        "plus" => vec!["--k", "--explain"],
        "context" => vec!["--k", "--lines"],
        "edit" => match nested_edit {
            Some("replace") | Some("delete") => vec![
                "--file",
                "--old",
                "--old-file",
                "--pattern",
                "--lines",
                "--symbol",
                "--body",
                "--target",
                "--content",
                "--content-file",
                "--expect",
                "--dry-run",
                "--report",
            ],
            Some("insert") => vec![
                "--symbol",
                "--lines",
                "--target",
                "--before",
                "--after",
                "--content",
                "--content-file",
                "--dry-run",
                "--report",
            ],
            Some("patch") => vec![
                "--symbol",
                "--lines",
                "--target",
                "--patch-file",
                "--dry-run",
                "--report",
            ],
            _ => Vec::new(),
        },
        _ => Vec::new(),
    });
    candidates
}

/// If `symbol` is a qualified `Owner.member` / `Owner::member` query,
/// return the node ids of every primary-labelled node that genuinely
/// matches it: `name == member` AND the node's [`qname_owner_segment`]
/// equals the **last** segment of `owner`. Returns `None` when `symbol` is
/// bare (no separator) so the caller keeps its existing bare-name path.
///
/// Owner matching compares against the last `::`/`.`-segment of the query
/// owner, so both the natural `JsonReader.peekNumber` and a
/// fully-qualified `com.google.gson.JsonReader.peekNumber` resolve to the
/// `JsonReader` owner segment the qname carries.
///
/// Never-guess is preserved end to end: this only ever *narrows* the set
/// of same-named primary nodes to those whose owner matches. It returns
/// the genuine matching set — one id when the owner is unique, several
/// when the same `Owner.member` legitimately exists in multiple files —
/// and never picks one arbitrarily. An empty set (owner matches nothing)
/// is returned as `Some(vec![])`, which the callers surface as
/// "not found" without silently falling back to a bare-name guess that
/// would ignore the owner the agent supplied.
pub(crate) fn resolve_qualified_ids(
    store: &greppy_store::Store,
    rows: &[greppy_search::graph::SearchGraphRow],
    symbol: &str,
) -> Result<Option<Vec<i64>>> {
    let Some((owner, member)) = split_qualified(symbol) else {
        return Ok(None);
    };
    // `Box.a` is a member of `Box` before it is the file `a.py`.
    let is_file = |r: &greppy_search::graph::SearchGraphRow| {
        is_synthetic_file_anchor(&r.label, &r.name, &r.qualified_name)
    };
    let owned = |primary: bool, file: bool| -> Result<Vec<i64>> {
        let labelled = rows.iter().filter(|r| is_file(r) == file).filter(|r| {
            if primary {
                is_primary_label(&r.label)
            } else {
                is_addressable_definition_label(&r.label)
            }
        });
        let (whole, rest): (Vec<_>, Vec<_>) =
            labelled.partition(|r| r.name.eq_ignore_ascii_case(symbol));
        let members: Vec<_> = rest
            .into_iter()
            .filter(|r| r.name.eq_ignore_ascii_case(member))
            .collect();
        let members = overloads::standing_in(store, &members, owner)?;
        Ok(whole.into_iter().chain(members).map(|r| r.id).collect())
    };
    // `Foo::name` is the method when `Foo` has both a field and a getter of
    // that name; `SourceState::next_page` is the field when nothing else is.
    let mut ids = owned(true, false)?;
    if ids.is_empty() {
        ids = owned(false, false)?;
    }
    if ids.is_empty() {
        ids = owned(true, true)?;
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(Some(ids))
}

/// Definitions whose own name has dots, as the address of a Terraform block:
/// `aws_vpc.main`, `aws_ami.base` for `data.aws_ami.base`, and
/// `resource::aws_vpc.main` as it is printed.
fn named_with_dots(store: &greppy_store::Store, symbol: &str) -> Result<Vec<i64>> {
    let (kind, address) = symbol.split_once("::").unwrap_or(("", symbol));
    let last = address.rsplit('.').next().unwrap_or(address);
    let rows = greppy_search::search_graph(
        store,
        &greppy_search::GraphQuery::any()
            .with_name_contains(format!(".{last}"))
            .with_limit(10_000),
    )?;
    let ends_with = |text: &str, before: &str, end: &str| {
        text.strip_suffix(end)
            .is_some_and(|start| start.is_empty() || start.ends_with(before))
    };
    let mut ids: Vec<i64> = rows
        .iter()
        .filter(|row| is_other_definition_label(&row.label) || row.label == "Variable")
        .filter(|row| {
            if kind.is_empty() {
                ends_with(&row.name, ".", symbol)
            } else {
                ends_with(&row.qualified_name, "::", symbol)
            }
        })
        .map(|row| row.id)
        .collect();
    ids.sort_unstable();
    Ok(ids)
}

/// The order of definitions of one name, as the indexer has it: the first in
/// its file, whichever was read last.
fn place_of(row: &greppy_search::graph::SearchGraphRow) -> (u8, &str, i64, &str) {
    (
        label_rank(&row.label),
        &row.file_path,
        row.start_line,
        &row.qualified_name,
    )
}

/// Resolve a `--symbol`/positional symbol argument to a node id within
/// the open store. Ranks candidates by [`label_rank`] (preferring
/// type/def-like labels), breaking ties by where they stand, so
/// a shared name resolves to the real definition rather than an `Impl`,
/// `EnumVariant`, or `Call` site. Falls back to an exact
/// `qualified_name` match. When `symbol` is `None` the first node in the
/// graph is used (preserves the historical no-arg `greppy trace`
/// behaviour).
pub(crate) fn resolve_symbol_id(
    store: &greppy_store::Store,
    symbol: Option<&str>,
) -> Result<Option<i64>> {
    let is_whole = |query: &str| {
        split_path_qualified(query).is_some() || overloads::split_number(query).is_some()
    };
    if symbol.is_some_and(is_whole) {
        // Reuse the same file-qualified selector contract as read/callees.
        // Treating the file as an owner made impact/path reject valid targets.
        let mut candidates = Vec::new();
        for id in resolve_exact_symbol_nodes(store, symbol)? {
            if let Some(node) = store.get_node(id)? {
                candidates.push(node);
            }
        }
        return Ok(candidates
            .into_iter()
            .min_by(|a, b| {
                let of = |node: &greppy_store::Node| -> (u8, String, i64, String) {
                    (
                        label_rank(&node.label),
                        node.file_path.clone(),
                        node.start_line,
                        node.qualified_name.clone(),
                    )
                };
                of(a).cmp(&of(b))
            })
            .map(|node| node.id));
    }
    // Push the name filter into SQL. The old form loaded the first 10k
    // nodes of the project (ordered by qualified_name) and filtered in
    // memory — on a repo bigger than the cap (django: 56k nodes) every
    // symbol outside that window silently resolved as "not found".
    let rows = symbol_candidate_rows(store, symbol)?;
    let id = match symbol {
        // Qualified query (`Owner.method` / `Owner::method`): resolve within
        // the owner-matched set only. `trace`/`impact`/`path` need a single
        // start node, so among the owner-matched candidates we pick the
        // best-ranked (then the first in its file) — the same deterministic discipline
        // as the bare-name path, but confined to the nodes the owner
        // actually disambiguates to. An empty owner match yields `None`
        // (not found) instead of falling back to a bare-name guess that
        // ignores the owner the agent supplied.
        Some(s) if split_qualified(s).is_some() => {
            let ids = resolve_qualified_ids(store, &rows, s)?.unwrap_or_default();
            let best = rows
                .iter()
                .filter(|r| ids.contains(&r.id))
                .min_by_key(|row| place_of(row))
                .map(|r| r.id);
            match best {
                Some(id) => Some(id),
                None => named_with_dots(store, s)?.first().copied(),
            }
        }
        Some(s) => {
            let best = rows
                .iter()
                .filter(|r| bare_symbol_name_matches(&r.name, s))
                .min_by_key(|row| place_of(row))
                .map(|r| r.id);
            if best.is_some() {
                best
            } else {
                // Fall back to an exact qualified_name match — its own
                // indexed lookup now that `rows` only holds name matches.
                let q = greppy_search::GraphQuery::any()
                    .with_qualified_name(s)
                    .with_limit(1);
                greppy_search::search_graph(store, &q)?
                    .first()
                    .map(|r| r.id)
            }
        }
        None => rows.first().map(|r| r.id),
    };
    Ok(id)
}

/// Split `file/path.ext::REST` into `(path, rest)` when the head segment is a
/// file path. `search-symbols`/`read` PRINT qualified names as
/// `path::Owner::name` or `path::Kind::name`, so agents naturally feed those
/// forms — and their simplifications (`path::name`) — straight back in.
/// Postel's law: the tool must accept every form it emits. The path only
/// NARROWS; the last `::`/`.` segment is always the symbol name.
pub(crate) fn split_path_qualified(query: &str) -> Option<(&str, &str)> {
    let idx = query.find("::")?;
    let head = &query[..idx];
    // `tg.Client::Method` (Go package), `pkg.mod::f` and `Owner.Inner::m` are
    // qualified names, not files: a bare head only counts as a file when its
    // name is that of a source file.
    let looks_like_path = head.contains('/')
        || greppy_parser::language_for_path(std::path::Path::new(head)).is_supported()
        || std::path::Path::new(head)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(is_text_file_extension);
    looks_like_path.then(|| (head, &query[idx + 2..]))
}

/// Files that agents name and no grammar reads.
fn is_text_file_extension(extension: &str) -> bool {
    const EXTENSIONS: &[&str] = &[
        "astro", "bazel", "cfg", "html", "ini", "jsonc", "nim", "pl", "pm", "scss", "v", "xml",
    ];
    EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
}

/// Definition labels that a lossless qualified spelling may address directly.
///
/// Variable and Field are real value definitions with readable source spans,
/// but they intentionally remain outside is_primary_label: bare navigation
/// aggregates callable/type definitions and must not suddenly collect every
/// same-named value. Exact qualified names and file-qualified queries are
/// already narrowed, so accepting these two resolver definition labels there
/// preserves emitted forms without broadening bare or owner/member resolution.
pub(crate) fn is_addressable_definition_label(label: &str) -> bool {
    is_primary_label(label) || matches!(label, "Variable" | "Field")
}

/// Whatever else a language defines: a table, a message, a rule, a macro.
fn is_other_definition_label(label: &str) -> bool {
    !is_addressable_definition_label(label)
        && !matches!(label, "Call" | "Import" | "File" | "Folder" | "Project")
}

/// The nodes that `symbol` names, with all overloads of a function.
pub(crate) fn resolve_symbol_nodes(
    store: &greppy_store::Store,
    symbol: Option<&str>,
) -> Result<Vec<i64>> {
    overloads::with_overloads(store, resolve_exact_symbol_nodes(store, symbol)?)
}

/// The nodes whose relations are asked for: `a.ts::half` is the function there
/// and not also the field `half` of some type. What reads or changes a
/// definition asks which one is meant.
pub(crate) fn resolve_related_nodes(
    store: &greppy_store::Store,
    symbol: Option<&str>,
) -> Result<Vec<i64>> {
    let mut ids = resolve_symbol_nodes(store, symbol)?;
    let in_file = symbol.and_then(|symbol| split_path_qualified(symbol.trim()));
    if ids.len() > 1 && in_file.is_some_and(|(_, spec)| !spec.contains(['.', ':'])) {
        let mut others = Vec::new();
        for id in &ids {
            if store
                .get_node(*id)?
                .is_some_and(|node| node.label != "Field")
            {
                others.push(*id);
            }
        }
        if !others.is_empty() {
            ids = others;
        }
    }
    Ok(ids)
}

/// The nodes that `symbol` names: of overloads that are named in full only
/// that one.
pub(crate) fn resolve_exact_symbol_nodes(
    store: &greppy_store::Store,
    symbol: Option<&str>,
) -> Result<Vec<i64>> {
    let Some(s) = symbol else {
        // No symbol: mirror resolve_symbol_id's "first node" behaviour.
        return Ok(resolve_symbol_id(store, None)?.into_iter().collect());
    };
    // Lua writes `M:walk` for a method of the table `M`.
    if let Some((table, name)) = s.split_once(':') {
        let is_name = |text: &str| {
            let word = |c: char| c.is_alphanumeric() || c == '_';
            !text.is_empty() && text.chars().all(word) && !text.starts_with(char::is_numeric)
        };
        if is_name(table) && is_name(name) {
            return resolve_exact_symbol_nodes(store, Some(&format!("{table}.{name}")));
        }
    }
    // Exact qualified names are the lossless locator emitted by search and
    // navigation commands. Resolve that spelling before simplifying a
    // path-qualified query to its leaf name: providers may expose an
    // enclosing/synthetic node whose qualified name is stable even when its
    // short leaf is not independently addressable.
    if s.contains("::") {
        let rows = greppy_search::search_graph(
            store,
            &greppy_search::GraphQuery::any()
                .with_qualified_name(s)
                .with_limit(10_000),
        )?;
        let labelled = |is_meant: fn(&str) -> bool| {
            let rows = rows.iter().filter(|row| is_meant(&row.label));
            rows.map(|row| row.id).collect::<Vec<_>>()
        };
        let mut exact = labelled(is_addressable_definition_label);
        if exact.is_empty() {
            exact = labelled(is_other_definition_label);
        }
        exact.sort_unstable();
        exact.dedup();
        if !exact.is_empty() {
            return Ok(exact);
        }
    }
    // `over#2` is the second `over`.
    if let Some((name, number)) = overloads::split_number(s) {
        let mut numbered = Vec::new();
        let all = resolve_exact_symbol_nodes(store, Some(name))?;
        for id in overloads::with_overloads(store, all)? {
            if let Some(node) = store.get_node(id)? {
                if node.qualified_name.ends_with(number) {
                    numbered.push(id);
                }
            }
        }
        if !numbered.is_empty() {
            return Ok(numbered);
        }
    }
    // Path-qualified query (`path::name`, `path::Kind::name`, `path::Owner::name`
    // — exactly what search-symbols/read print): the last segment is the name,
    // the file path narrows, any middle Kind/Owner segment narrows further but
    // is not required. This accepts every emitted form and its natural
    // simplifications instead of only the one exact string.
    if let Some((path, spec)) = split_path_qualified(s) {
        let name = spec
            .rsplit("::")
            .next()
            .and_then(|x| x.rsplit('.').next())
            .unwrap_or(spec);
        let middle = split_qualified(spec).map(|(owner, _)| owner);
        let mut rows = symbol_candidate_rows(store, Some(name))?;
        // `main.tf::var.region`: the name itself has a dot.
        let whole = |row: &greppy_search::graph::SearchGraphRow| {
            row.name.eq_ignore_ascii_case(spec) && indexed_path_matches_query(&row.file_path, path)
        };
        if name != spec && rows.iter().any(whole) {
            rows.retain(whole);
        }
        let labelled = |is_meant: fn(&str) -> bool| {
            rows.iter()
                .filter(|r| {
                    bare_symbol_name_matches(&r.name, name)
                        && is_meant(&r.label)
                        && indexed_path_matches_query(&r.file_path, path)
                })
                .collect::<Vec<&greppy_search::graph::SearchGraphRow>>()
        };
        let mut in_path = labelled(is_addressable_definition_label);
        if in_path.is_empty() {
            in_path = labelled(is_other_definition_label);
        }
        // `a.py` is that file, also when there is a `pkg/a.py`.
        let whole = path.strip_prefix("./").unwrap_or(path);
        if in_path.iter().any(|r| r.file_path == whole) {
            in_path.retain(|r| r.file_path == whole);
        }
        // If a middle segment was given (Kind label or owner), prefer the
        // subset it disambiguates to; otherwise take all name+path matches.
        let mut ids: Vec<i64> = match middle {
            Some(m) => {
                let mut narrowed: Vec<i64> = in_path
                    .iter()
                    .filter(|r| r.label.eq_ignore_ascii_case(m))
                    .map(|r| r.id)
                    .collect();
                let standing = overloads::standing_in(store, &in_path, m)?;
                narrowed.extend(standing.into_iter().map(|r| r.id));
                if narrowed.is_empty() {
                    in_path.iter().map(|r| r.id).collect()
                } else {
                    narrowed
                }
            }
            None => in_path.iter().map(|r| r.id).collect(),
        };
        ids.sort_unstable();
        ids.dedup();
        // A file selector is authoritative, including when it has no match.
        // Do not recurse into the single-node resolver or guess another file.
        return Ok(ids);
    }
    // Name filter pushed into SQL — see resolve_symbol_id for why the old
    // capped whole-project scan was wrong on large repos.
    let rows = symbol_candidate_rows(store, Some(s))?;
    // Qualified query (`Owner.method` / `Owner::method`): narrow the
    // same-named primary nodes to those the owner disambiguates to. This is
    // the natural form a coding agent types; without it the whole query
    // (name == "Owner.method") matches nothing and the command reports
    // "symbol not found". We return the owner-matched set as-is — one node
    // when unique, several when `Owner.method` legitimately exists in more
    // than one file (aggregated downstream, same as a bare name) — never a
    // guess. An empty owner match returns an empty set so the caller
    // reports "not found" rather than ignoring the owner and guessing.
    if let Some(ids) = resolve_qualified_ids(store, &rows, s)? {
        return Ok(if ids.is_empty() {
            named_with_dots(store, s)?
        } else {
            ids
        });
    }
    let mut ids: Vec<i64> = rows
        .iter()
        // Case-insensitive equality: symbol_candidate_rows only returns a
        // case-variant when it is UNAMBIGUOUS, so this never guesses.
        .filter(|r| bare_symbol_name_matches(&r.name, s) && is_primary_label(&r.label))
        .map(|r| r.id)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        // Constants, fields, tables, blocks: all of them, never one at random.
        ids = rows
            .iter()
            .filter(|r| bare_symbol_name_matches(&r.name, s))
            .filter(|r| {
                is_addressable_definition_label(&r.label) || is_other_definition_label(&r.label)
            })
            .map(|r| r.id)
            .collect();
        // `const { load } = require("./api")` is one more name of `load`.
        if ids.len() > 1 {
            let mut defined = Vec::new();
            for id in &ids {
                let node = store.get_node(*id)?;
                if node.is_some_and(|node| node.properties.get("import").is_none()) {
                    defined.push(*id);
                }
            }
            if !defined.is_empty() {
                ids = defined;
            }
        }
    }
    if ids.is_empty() && overloads::split_number(s).is_none() {
        // No definition — fall back to the single best match
        // (e.g. a name that only exists as a Call/Import pseudo-node).
        if let Some(id) = resolve_symbol_id(store, Some(s))? {
            ids.push(id);
        }
    }
    Ok(ids)
}

pub(crate) fn is_synthetic_file_anchor(label: &str, name: &str, qualified_name: &str) -> bool {
    name == "__file__"
        || qualified_name.ends_with("::__file__")
        || qualified_name.ends_with(".__file__")
        || (label == "File" && qualified_name.ends_with("__file__"))
}

pub(crate) fn display_symbol_name(
    label: &str,
    name: &str,
    qualified_name: &str,
    file_path: &str,
) -> String {
    if is_synthetic_file_anchor(label, name, qualified_name) {
        if file_path.is_empty() {
            "Module <unknown>".to_string()
        } else {
            format!("Module {file_path}")
        }
    } else {
        qualified_name.to_string()
    }
}

pub(crate) fn display_node_name(node: &greppy_store::Node) -> String {
    display_symbol_name(
        &node.label,
        &node.name,
        &node.qualified_name,
        &node.file_path,
    )
}

pub(crate) fn display_row_name(row: &greppy_search::graph::SearchGraphRow) -> String {
    display_symbol_name(&row.label, &row.name, &row.qualified_name, &row.file_path)
}

pub(crate) fn resolve_expand_alias(root: Option<&str>, alias: &str) -> Option<String> {
    let path = expand_alias_path(root, alias)?;
    std::fs::read_to_string(path)
        .ok()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
}

pub(crate) fn display_context_def_name(store: &greppy_store::Store, def: &ContextDef) -> String {
    if let Some(id) = def.node_id {
        if let Ok(Some(node)) = store.get_node(id) {
            return display_node_name(&node);
        }
    }
    let name = def
        .qualified_name
        .rsplit("::")
        .next()
        .unwrap_or(&def.qualified_name);
    display_symbol_name("", name, &def.qualified_name, &def.file_path)
}

/// Markers that identify a repository / project root when walking up
/// from the current directory. Kept in sync with the markers
/// `greppy_core::workspace::project_identity` recognises so that the
/// store path (hashed from the resolved root) and the project name
/// (derived from the same root) always agree (RV-006 / RV-011).
/// Resolve the effective workspace root for a command.
///
/// * If `--root <PATH>` was given, canonicalize it and resolve its enclosing
///   Git worktree/project root through the shared core resolver.
/// * Otherwise start at the current directory and walk **up** until a
///   repo marker (`.git`, `Cargo.toml`, `pyproject.toml`) is found,
///   returning that directory.
/// * If no marker is found anywhere in the chain, fall back to the
///   current directory.
///
/// This is the single source of truth every command routes through, so
/// `greppy index .` from the repo root and `greppy search-code Q`
/// from a subdirectory resolve to the **same** store path and the
/// **same** project identity (RV-006 closes the subdir/exit-73 gap;
/// RV-011 closes the index/search project-name mismatch).
pub(crate) fn resolve_root(root: Option<&str>) -> Result<std::path::PathBuf> {
    let root = find_root(root)?;
    greppy_parser::script::set_root(&root);
    Ok(root)
}

fn find_root(root: Option<&str>) -> Result<std::path::PathBuf> {
    if let Some(r) = root {
        // Defect D9: `--root` used to be taken verbatim, so a relative
        // (`--root .`) or non-canonical (`/tmp/...` vs `/private/tmp/...`
        // on macOS, trailing slash) argument keyed the store/workspace
        // state differently than the indexer, which records the
        // canonicalized root — later lookups then failed with "no
        // workspace_state". Normalize to the canonical absolute path so
        // every spelling of the same directory is one workspace.
        let explicit = absolutize_path(std::path::Path::new(r));
        match std::fs::metadata(&explicit) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(Error::Invalid(format!(
                    "--root must name a directory, not a file: {}",
                    explicit.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::Invalid(format!(
                    "--root directory does not exist: {}; create that directory before retrying",
                    explicit.display()
                )));
            }
            Err(error) => {
                return Err(Error::io(
                    format!("inspect --root directory {}", explicit.display()),
                    error,
                ));
            }
        }
        return Ok(workspace_locator::resolve_workspace_root(&explicit));
    }
    let cwd = std::env::current_dir()
        .map_err(|e| Error::io("read current_dir for root resolution", e))?;
    Ok(workspace_locator::resolve_workspace_root(&cwd))
}

/// Base used to join user-provided file operands.
///
/// [`resolve_root`] remains the workspace identity: graph/store, edit
/// transaction locks, journal, undo, verification, containment, receipts,
/// handles and continuation packs. An explicit `--root` inside a repository
/// is still promoted there. File operands must not follow that promotion —
/// `--root R/etc` plus `probe.conf` means `R/etc/probe.conf`, not
/// `R/probe.conf`.
///
/// When `--root` is omitted the file operand base is the workspace root, so
/// existing repository-relative behavior is unchanged.
pub(crate) fn resolve_file_operand_base(
    root: Option<&str>,
    workspace_root: &std::path::Path,
) -> std::path::PathBuf {
    match root {
        Some(r) => absolutize_path(std::path::Path::new(r)),
        None => workspace_root.to_path_buf(),
    }
}

/// Join a user-provided file operand to the file operand base.
/// Absolute operands stay absolute so relative `../` traversal can still be
/// refused separately from explicit diagnostic paths.
pub(crate) fn file_operand_path(file_base: &std::path::Path, file: &str) -> std::path::PathBuf {
    let supplied = std::path::Path::new(file);
    if supplied.is_absolute() {
        supplied.to_path_buf()
    } else {
        file_base.join(supplied)
    }
}

/// The arguments clap lists below "required arguments were not provided".
pub(crate) fn missing_arguments(clap_message: &str) -> Vec<&str> {
    if !clap_message.contains("required arguments were not provided") {
        return Vec::new();
    }
    clap_message
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with('<') || line.starts_with("--"))
        .collect()
}

/// The flag clap rejected, e.g. `--regex` from `unexpected argument '--regex' found`.
pub(crate) fn unknown_flag_name(clap_message: &str) -> Option<String> {
    let unknown = clap_message
        .strip_prefix("error: unexpected argument '")?
        .split('\'')
        .next()?;
    unknown.starts_with("--").then(|| unknown.to_string())
}

/// The same invocation with the rejected flag removed, so the call can proceed.
///
/// A flag the agent guessed is not a reason to answer nothing: dropping it
/// yields the query the caller actually meant. Its value is dropped with it
/// when it is a separate argument, and `None` means there was nothing to drop
/// (so the caller keeps its usage error).
/// Flags that were retired because they RESTRICTED a query.
///
/// Dropping a decorative flag costs nothing. Dropping a scope filter answers a
/// different question than the caller asked -- `--changed` means "only what I
/// touched", and silently searching the whole repository instead is a wrong
/// answer wearing the shape of a right one. These stay refusals.
const RETIRED_SCOPE_FLAGS: &[&str] = &["--changed", "--staged", "--since", "--base"];

/// Guessed flags that ask for LESS, paired with the spelling that delivers it.
pub(crate) const NARROWING_GUESSES: &[(&str, &str)] = &[
    ("--lines", "--offset N --limit M"),
    ("--line", "--offset N --limit M"),
    ("--first", "--head M"),
    ("--last", "--tail N"),
];

pub(crate) fn argv_without_unknown_flag(
    argv: &[std::ffi::OsString],
    clap_message: &str,
) -> Option<Vec<std::ffi::OsString>> {
    let unknown = unknown_flag_name(clap_message)?;
    if RETIRED_SCOPE_FLAGS.contains(&unknown.as_str()) {
        return None;
    }
    // A guessed flag that NARROWS has a real spelling here. Dropping it would
    // answer a wider question than the caller asked -- `--lines 1:20` becoming
    // the whole file is the same wrong-answer-shaped-right as a dropped scope
    // filter. Refusing while naming the spelling is still a way forward.
    if NARROWING_GUESSES.iter().any(|(guess, _)| *guess == unknown) {
        return None;
    }
    let mut out = Vec::with_capacity(argv.len());
    let mut dropped = false;
    let mut options_ended = false;
    for argument in argv {
        let text = argument.to_string_lossy();
        if text == "--" {
            options_ended = true;
            out.push(argument.clone());
            continue;
        }
        if !options_ended && text == unknown {
            // Drop the flag alone, never the token behind it: in
            // `brief --lines parse_path` that token is the symbol being asked
            // about, and eating it turns a recoverable call into "required
            // arguments were not provided". If it really was the flag's value,
            // the retry sees it as a stray and this same recovery removes it.
            dropped = true;
            continue;
        }
        if !options_ended && text.starts_with(&format!("{unknown}=")) {
            dropped = true;
            continue;
        }
        out.push(argument.clone());
    }
    dropped.then_some(out)
}

/// A stray positional that is plainly a path, rewritten as the path filter.
///
/// `grep PATTERN PATH` is muscle memory, and agents write
/// `greppy search-pattern foo modules/logging/` constantly. greppy spells that
/// `--path`, and refusing the habit costs a turn and teaches nothing. If the
/// rejected argument looks like a path, say so and use it as the filter.
pub(crate) fn argv_with_stray_path_as_filter(
    argv: &[std::ffi::OsString],
    clap_message: &str,
) -> Option<(Vec<std::ffi::OsString>, String)> {
    // Browser operands are URLs/selectors, not graph path filters. Otherwise
    // unknown-flag recovery removes the inserted --path and recreates argv.
    if grep_passthrough_args(argv)
        .first()
        .and_then(|arg| arg.to_str())
        == Some("web")
    {
        return None;
    }
    let stray = clap_message
        .strip_prefix("error: unexpected argument '")?
        .split('\'')
        .next()?;
    if stray.starts_with('-') || stray.is_empty() {
        return None;
    }
    let looks_like_path = stray.contains('/') || std::path::Path::new(stray).exists();
    if !looks_like_path {
        return None;
    }
    let mut out = Vec::with_capacity(argv.len() + 1);
    let mut replaced = false;
    let mut options_ended = false;
    for argument in argv {
        if argument == "--" {
            options_ended = true;
            out.push(argument.clone());
            continue;
        }
        if !options_ended && !replaced && argument.to_string_lossy() == stray {
            out.push(std::ffi::OsString::from("--path"));
            out.push(argument.clone());
            replaced = true;
            continue;
        }
        out.push(argument.clone());
    }
    replaced.then(|| (out, stray.to_string()))
}

/// A stray positional on a command that takes none, dropped so the call runs.
///
/// `greppy doctor parse_path` is a natural guess -- every other verb takes a
/// symbol -- and refusing it teaches nothing that running doctor would not have
/// shown. Only commands whose usage line carries no placeholder qualify; where
/// a different SHAPE is required (`path --from A --to B`), the usage line is
/// the answer and the refusal stands.
pub(crate) fn argv_without_stray_positional(
    argv: &[std::ffi::OsString],
    clap_message: &str,
    usage: Option<&str>,
) -> Option<(Vec<std::ffi::OsString>, String)> {
    // A browser operand can select a narrower page region or target. Dropping
    // it would execute a different request. Nested clap usage is not evidence
    // that the user's extra argument is harmless (e.g. observe role=dialog).
    if grep_passthrough_args(argv)
        .first()
        .and_then(|arg| arg.to_str())
        == Some("web")
    {
        return None;
    }
    let stray = clap_message
        .strip_prefix("error: unexpected argument '")?
        .split('\'')
        .next()?;
    if stray.starts_with('-') || stray.is_empty() {
        return None;
    }
    // A placeholder OUTSIDE the optional brackets means the command wants an
    // argument of its own; then the stray is a shape problem, not a surplus.
    // `[--root DIR]` is uppercase too, so the brackets have to go first.
    let bare = {
        let mut kept = String::new();
        let mut depth = 0usize;
        for ch in usage?.chars() {
            match ch {
                '[' | '<' => depth += 1,
                ']' | '>' => depth = depth.saturating_sub(1),
                _ if depth == 0 => kept.push(ch),
                _ => {}
            }
        }
        kept
    };
    if bare
        .split_whitespace()
        .skip(2)
        .any(|word| word.chars().any(|c| c.is_ascii_uppercase()))
    {
        return None;
    }
    let mut out = Vec::with_capacity(argv.len());
    let mut dropped = false;
    let mut options_ended = false;
    for argument in argv {
        if argument == "--" {
            options_ended = true;
            out.push(argument.clone());
            continue;
        }
        if !options_ended && !dropped && argument.to_string_lossy() == stray {
            dropped = true;
            continue;
        }
        out.push(argument.clone());
    }
    dropped.then(|| (out, stray.to_string()))
}

#[cfg(test)]
mod positional_recovery_tests {
    use super::*;

    #[test]
    fn browser_scope_operands_are_never_dropped_before_reparse() {
        for arguments in [
            vec![
                "greppy", "web", "fill", "@invalid", "3", "::", "greppy", "web", "click",
                "@invalid",
            ],
            vec!["greppy", "web", "observe", "role=dialog", "extra", "--help"],
            vec![
                "greppy",
                "--root",
                "/repo",
                "web",
                "observe",
                "css=dialog[open]",
                "extra",
                "--help",
            ],
            vec![
                "greppy",
                "web",
                "session",
                "list",
                "unexpected-scope",
                "--help",
            ],
        ] {
            let argv: Vec<std::ffi::OsString> = arguments.into_iter().map(Into::into).collect();
            let error = <Cli as clap::Parser>::try_parse_from(argv.iter()).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
            let error = error.to_string();
            let first = error.lines().next().unwrap();
            let usage = error.lines().find(|line| line.starts_with("Usage:"));
            assert!(usage.is_some());
            assert!(argv_without_stray_positional(&argv, first, usage).is_none());
        }
    }

    #[test]
    fn existing_non_browser_no_argument_recovery_is_unchanged() {
        let argv: Vec<std::ffi::OsString> = ["greppy", "doctor", "parse_path"]
            .into_iter()
            .map(Into::into)
            .collect();
        let (repaired, stray) = argv_without_stray_positional(
            &argv,
            "error: unexpected argument 'parse_path' found",
            Some("Usage: greppy doctor [OPTIONS]"),
        )
        .unwrap();
        assert_eq!(stray, "parse_path");
        assert_eq!(repaired, &argv[..2]);
    }
}

#[cfg(test)]
mod file_operand_base_tests {
    use super::*;

    fn workspace_fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let nested = repo.join("etc");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        (dir, repo, nested)
    }

    #[test]
    fn explicit_subdirectory_root_keeps_workspace_identity_and_a_separate_file_base() {
        let (_dir, repo, nested) = workspace_fixture();
        let nested_slash = format!("{}/", nested.display());
        for explicit in [nested.to_str().unwrap(), nested_slash.as_str()] {
            let workspace = resolve_root(Some(explicit)).unwrap();
            assert_eq!(workspace, repo.canonicalize().unwrap());
            let file_base = resolve_file_operand_base(Some(explicit), &workspace);
            assert_eq!(file_base, nested.canonicalize().unwrap());
        }
    }

    #[test]
    fn omitted_root_uses_the_workspace_for_file_operands() {
        let (_dir, repo, _nested) = workspace_fixture();
        let workspace = repo.canonicalize().unwrap();
        let file_base = resolve_file_operand_base(None, &workspace);
        assert_eq!(file_base, workspace);
        assert_eq!(
            resolve_root(Some(repo.to_str().unwrap())).unwrap(),
            workspace
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_spelling_of_an_explicit_root_canonicalizes_the_file_base() {
        let (_dir, repo, nested) = workspace_fixture();
        let link = repo.join("etc-link");
        std::os::unix::fs::symlink(&nested, &link).unwrap();
        let workspace = resolve_root(Some(link.to_str().unwrap())).unwrap();
        assert_eq!(workspace, repo.canonicalize().unwrap());
        let file_base = resolve_file_operand_base(Some(link.to_str().unwrap()), &workspace);
        assert_eq!(file_base, nested.canonicalize().unwrap());
    }
}
