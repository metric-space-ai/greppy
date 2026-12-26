//! Inspection verbs. `match` filters record streams entirely client-side and
//! needs no runtime operation; `find extract inspect dom` follow once the
//! runtime exposes a node query.

use super::common::*;
use clap::Subcommand;
use greppy_core::error::Result;
use greppy_web_client::record_query::{matches, parse as parse_query};
use greppy_web_client::NODE_HTML_JS;
use regex::Regex;
use serde_json::{json, Value};
use std::io::{BufRead, Write};

#[derive(Debug, Subcommand)]
pub enum SeeCommand {
    /// Filter a JSONL record stream on stdin. Records that satisfy every
    /// predicate are written to stdout unchanged.
    ///
    /// Predicates are space separated and combined with AND:
    ///   field=value  field!=value  field~/regex/i
    ///   field>N  field>=N  field<N  field<=N
    /// Field paths may be dotted (`data.status`, `context.session`).
    Match {
        /// Query, e.g. `data.status>=400` or `role=button name~/save/i`.
        query: String,
        /// Emit the count of matching records instead of the records.
        #[arg(long)]
        count: bool,
        #[arg(long)]
        json: bool,
    },
    /// Locate nodes in the current page.
    ///
    ///   greppy web find 'css=#btn'
    ///   greppy web find 'role=button'
    ///   greppy web find 'text~/save|apply/i'
    #[command(verbatim_doc_comment)]
    Find {
        /// Node query: css=, xpath=, text=, text~/re/, role=, id=, tag=.
        /// A bare argument is read as a CSS selector.
        query: String,
        /// Return only the first match.
        #[arg(long)]
        first: bool,
        /// Cap the number of returned nodes.
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Pull values out of matching nodes.
    ///
    ///   greppy web extract 'css=a.lnk' --fields text,href
    #[command(verbatim_doc_comment)]
    Extract {
        /// Node query, same grammar as `find`; select output with --fields, not `=>`.
        query: String,
        /// Comma-separated fields: text, href, value, id, tag, attr:NAME.
        #[arg(long, default_value = "text")]
        fields: String,
        #[arg(long, default_value_t = 200)]
        limit: usize,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Describe one node in detail.
    Inspect {
        /// Node query, same grammar as `find`.
        /// Also accepts @N from the current page's observe snapshot.
        query: String,
        /// Include every attribute.
        #[arg(long)]
        attrs: bool,
        /// Include the node's outer HTML.
        #[arg(long)]
        html: bool,
        #[arg(long)]
        session: Option<String>,
        /// Inspect this tab within the selected session.
        #[arg(long)]
        tab: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Read document markup.
    Dom {
        #[command(subcommand)]
        command: DomCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum DomCommand {
    /// Outer HTML of the document, or of the nodes a query matches.
    Html {
        /// Optional node query; omit for the whole document.
        query: Option<String>,
        /// Cap the returned markup per node.
        #[arg(long, default_value_t = 20000)]
        limit: usize,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Node, element and text counts for the document.
    Stats {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

pub(super) fn requests_json(command: &SeeCommand) -> bool {
    match command {
        SeeCommand::Match { json, .. }
        | SeeCommand::Find { json, .. }
        | SeeCommand::Extract { json, .. }
        | SeeCommand::Inspect { json, .. } => *json,
        SeeCommand::Dom { command } => match command {
            DomCommand::Html { json, .. } | DomCommand::Stats { json, .. } => *json,
        },
    }
}

pub(super) fn dispatch(command: SeeCommand, root: Option<&str>) -> Result<i32> {
    match command {
        SeeCommand::Match { query, count, json } => run_match(&query, count, json),
        SeeCommand::Find {
            query,
            first,
            limit,
            session,
            json,
        } => {
            if let Err(message) = validate_query(&query) {
                return emit_error(json, invalid(&format!("web find: {message}")));
            }
            let take = if first { 1 } else { limit };
            let legacy = query_expression(&query, &format!(
                "return {{ count: nodes.length, nodes: nodes.slice(0, {take}).map(function(e) {{ return describe(e, false); }}) }};"
            ));
            super::runtimes::structured_dom(
                root,
                json,
                session,
                serde_json::json!({"op":"find","query":normalize_node_query(&query),"limit":take,"fields":[]}),
                &legacy,
            )
        }
        SeeCommand::Extract {
            query,
            fields,
            limit,
            session,
            json,
        } => {
            if let Err(message) = validate_query(&query) {
                return emit_error(json, invalid(&format!("web extract: {message}")));
            }
            let wanted: Vec<&str> = fields
                .split(',')
                .map(str::trim)
                .filter(|f| !f.is_empty())
                .collect();
            if wanted.is_empty() {
                return emit_error(
                    json,
                    invalid("web extract: --fields must name at least one field"),
                );
            }
            // `attr:` without a name silently produced a column of nulls; an
            // unknown field did the same. Both read as "the page has nothing
            // there", which is a different statement from "you asked wrong".
            const FIELDS: [&str; 6] = ["text", "href", "value", "id", "tag", "checked"];
            for field in &wanted {
                if let Some(name) = field.strip_prefix("attr:") {
                    if name.trim().is_empty() {
                        return emit_error(
                            json,
                            invalid("web extract: `attr:` needs an attribute name"),
                        );
                    }
                } else if !FIELDS.contains(field) {
                    return emit_error(
                        json,
                        invalid(&format!(
                            "web extract: unknown field `{field}`; expected one of {} or attr:NAME",
                            FIELDS.join(", ")
                        )),
                    );
                }
            }
            let fields_json = serde_json::Value::String(wanted.join(",")).to_string();
            let legacy = query_expression(&query, &format!(
                "var want = {fields_json}.split(','); \
                 return {{ count: nodes.length, rows: nodes.slice(0, {limit}).map(function(e) {{ \
                   var row = {{}}; want.forEach(function(f) {{ \
                     if (f.indexOf('attr:') === 0) row[f] = e.getAttribute(f.slice(5)); \
                     else if (f === 'text') row.text = String(e.textContent == null ? '' : e.textContent).replace(/\\s+/g, ' ').trim(); \
                     else if (f === 'tag') row.tag = e.tagName.toLowerCase(); \
                     else if (f === 'id') row.id = e.id || null; \
                     else row[f] = e[f] === undefined ? null : e[f]; \
                   }}); return row; }}) }};"
            ));
            super::runtimes::structured_dom(
                root,
                json,
                session,
                serde_json::json!({"op":"extract","query":normalize_node_query(&query),"limit":limit,"fields":wanted}),
                &legacy,
            )
        }
        SeeCommand::Inspect {
            query,
            attrs,
            html,
            session,
            tab,
            json,
        } => {
            if query.trim().starts_with('@') {
                let parsed = match parse_target(&query, false, false, None) {
                    Ok(parsed) => parsed,
                    Err(error) => return emit_error(json, error),
                };
                let session = match resolve_session(root, session) {
                    Ok(session) => session,
                    Err(error) => return emit_error(json, error),
                };
                let mut payload = json!({
                    "session_id": session, "selector": parsed.selector,
                    "attrs": attrs, "html": html,
                });
                if let Some(tab) = resolve_tab(root, tab) {
                    payload["tab_id"] = json!(tab);
                }
                return rpc(root, json, "web.inspect", payload, Some(session));
            }
            if let Err(message) = validate_query(&query) {
                return emit_error(json, invalid(&format!("web inspect: {message}")));
            }
            let with_html = if html {
                format!("if (nodes.length) out.html = {NODE_HTML_JS}(nodes[0]).slice(0, 20000);")
            } else {
                String::new()
            };
            let body = format!(
                "if (!nodes.length) return {{ count: 0, node: null }}; \
                 var out = {{ count: nodes.length, node: describe(nodes[0], {attrs}) }}; \
                 {with_html} return out;"
            );
            super::runtimes::evaluate_on_tab(
                root,
                json,
                session,
                resolve_tab(root, tab),
                &query_or_part_expression(&query, &body),
            )
        }
        SeeCommand::Dom { command } => match command {
            DomCommand::Html {
                query,
                limit,
                session,
                json,
            } => match query {
                None => {
                    let source = format!(
                        "(function(){{ var h = {NODE_HTML_JS}(document.documentElement); \
                         return {{ bytes: h.length, truncated: h.length > {limit}, \
                         html: h.slice(0, {limit}) }}; }})()"
                    );
                    super::runtimes::evaluate(root, json, session, &source)
                }
                Some(query) => {
                    if let Err(message) = validate_query(&query) {
                        return emit_error(json, invalid(&format!("web dom html: {message}")));
                    }
                    let body = format!(
                        "return {{ count: nodes.length, html: nodes.map(function(e) \
                         {{ return {NODE_HTML_JS}(e).slice(0, {limit}); }}) }};"
                    );
                    let source = query_or_part_expression(&query, &body);
                    super::runtimes::evaluate(root, json, session, &source)
                }
            },
            DomCommand::Stats { session, json } => {
                let source = "(function(){ return { \
                     elements: document.querySelectorAll('*').length, \
                     links: document.querySelectorAll('a[href]').length, \
                     images: document.querySelectorAll('img').length, \
                     inputs: document.querySelectorAll('input,select,textarea').length, \
                     scripts: document.querySelectorAll('script').length, \
                     bytes: document.documentElement.outerHTML.length, \
                     title: document.title, readyState: document.readyState }; })()";
                super::runtimes::evaluate(root, json, session, source)
            }
        },
    }
}

fn run_match(query: &str, count_only: bool, json_out: bool) -> Result<i32> {
    let predicates = match parse_query(query) {
        Ok(predicates) => predicates,
        Err(message) => return emit_error(json_out, invalid(&format!("web match: {message}"))),
    };
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut seen = 0usize;
    let mut hit = 0usize;
    let mut malformed = 0usize;
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        seen += 1;
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            malformed += 1;
            continue;
        };
        if matches(&record, &predicates) {
            hit += 1;
            if !count_only {
                let _ = writeln!(stdout, "{line}");
            }
        }
    }
    if count_only {
        let payload = serde_json::json!({
            "schema": "greppy.web-runtime.v1",
            "status": "ok",
            "operation": "web.match",
            "result": { "seen": seen, "matched": hit, "malformed": malformed },
        });
        emit_web(json_out, &payload)?;
    }
    // No match is a real answer, not an error: exit 0 with an empty stream.
    Ok(0)
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;
    use serde_json::json;

    fn matched(query: &str, record: serde_json::Value) -> bool {
        let predicates = parse_query(query).expect("query parses");
        matches(&record, &predicates)
    }

    #[test]
    fn equality_compares_strings_without_quotes() {
        assert!(matched("role=button", json!({ "role": "button" })));
        assert!(!matched("role=button", json!({ "role": "link" })));
    }

    #[test]
    fn dotted_paths_reach_into_nested_records() {
        assert!(matched(
            "context.session=s_7",
            json!({ "context": { "session": "s_7" } })
        ));
    }

    #[test]
    fn absent_field_never_matches() {
        assert!(!matched("role=button", json!({ "name": "x" })));
        assert!(!matched("role!=button", json!({ "name": "x" })));
    }

    #[test]
    fn numeric_comparisons_use_numbers_not_text() {
        assert!(matched("status>=400", json!({ "status": 404 })));
        assert!(!matched("status>=400", json!({ "status": 200 })));
        // "90" must not sort above "400" as text.
        assert!(!matched("status>=400", json!({ "status": 90 })));
    }

    #[test]
    fn regex_honours_the_case_insensitive_flag() {
        assert!(matched("name~/save/i", json!({ "name": "Save draft" })));
        assert!(!matched("name~/save/", json!({ "name": "Save draft" })));
    }

    #[test]
    fn spaces_inside_a_regex_do_not_split_the_query() {
        let predicates = parse_query("name~/save draft/i visible=true").expect("parses");
        assert_eq!(predicates.len(), 2);
        assert!(matched(
            "name~/save draft/i visible=true",
            json!({ "name": "Save Draft", "visible": true })
        ));
    }

    #[test]
    fn every_predicate_must_hold() {
        assert!(!matched(
            "role=button visible=true",
            json!({ "role": "button", "visible": false })
        ));
    }

    #[test]
    fn unsupported_regex_flag_is_a_query_error() {
        assert!(parse_query("name~/x/z").is_err());
    }

    #[test]
    fn term_without_operator_is_a_query_error() {
        assert!(parse_query("button").is_err());
    }

    #[test]
    fn booleans_compare_as_text_and_as_number() {
        assert!(matched("visible=true", json!({ "visible": true })));
        assert!(matched("visible>=1", json!({ "visible": true })));
    }

    #[test]
    fn css_projection_has_actionable_preflight_diagnostics() {
        for query in [
            "css=#reviews, #review-form, .review-toolbar, .review-add, div[data-block=reviews] => text",
            "#reviews => text",
            r##"css="#reviews => text""##,
            "css=a[href='=>'] => href",
        ] {
            for result in [validate_query(query), validate_condition_query(query)] {
                let message = result.expect_err(query);
                assert!(message.contains("invalid CSS query"), "{message}");
                assert!(message.contains("--fields text"), "{message}");
            }
        }
    }

    #[test]
    fn literal_css_arrows_and_other_query_kinds_are_preserved() {
        for query in [
            r#"css=a[data-label="=> text"]"#,
            "a[data-label='=>']",
            r#"css=#foo\=\>bar"#,
            "css=a/* => text */ > span",
            r#"css=a[data-label="escaped\" => text"]"#,
            "text= => text",
            "text~/=> text/i",
            "xpath=//*[@title='=>']",
            "div~span",
        ] {
            assert!(validate_query(query).is_ok(), "{query}");
            assert!(validate_condition_query(query).is_ok(), "{query}");
        }
        // Unrelated malformed CSS stays an engine/parser responsibility.
        assert!(validate_query("css=[").is_ok());
    }

    #[test]
    fn node_query_quotes_are_only_cli_grouping() {
        assert_eq!(normalize_node_query("css=a b"), "css=a b");
        assert_eq!(normalize_node_query(r#"css="a b""#), "css=a b");
        assert_eq!(
            normalize_node_query(r#"text="Save draft""#),
            "text=Save draft"
        );
    }

    #[test]
    fn words_are_looked_up_as_text() {
        for (typed, meant) in [
            ("93073", "text~/93073/i"),
            ("Suchen", "text~/Suchen/i"),
            (
                "TRUMPF SE + Co. KG",
                r"text~/TRUMPF\s+SE\s+\+\s+Co\.\s+KG/i",
            ),
            ("Felix-Wankel", "text~/Felix-Wankel/i"),
            ("Telefon: 0711/34", r"text~/Telefon:\s+0711\/34/i"),
            ("\"Save draft\"", r"text~/Save\s+draft/i"),
            ("text~=Suche", "text~/Suche/i"),
            ("text~Johann-Maus", "text~/Johann-Maus/i"),
            ("text~=/a|b/", "text~/a|b/"),
        ] {
            assert!(validate_query(typed).is_ok(), "{typed}");
            assert_eq!(normalize_node_query(typed), meant, "{typed}");
        }
        for selector in [
            "button",
            "main a",
            "ul li:first-child",
            ".card",
            "div.card, span",
            "h2 + p",
            "my-widget",
            "#btn",
            "text~/x/i",
            "text=Save draft",
        ] {
            assert_eq!(normalize_node_query(selector), selector);
        }
    }

    #[test]
    fn node_queries_preserve_bare_css_operators() {
        for query in [
            "input[name=quantity]",
            "[data-x=y]",
            "input[class~=quantity]",
            "div~span",
            "div ~ span",
            "input:has(+ input[value='3'])",
            "css=div~span",
        ] {
            assert!(validate_query(query).is_ok(), "{query}");
        }
    }

    #[test]
    fn wait_url_dialects_are_usage_errors_not_page_javascript() {
        for query in [
            "url_not=http://localhost:8023/users/sign_in",
            "url!~sign_in",
            "url=http://localhost:7770/catalogsearch/",
            "URL_NOT=http://example.test/",
            "url~product_list_order=name",
        ] {
            let error = validate_query(query).expect_err(query);
            assert!(error.contains("--url"), "{query}: {error}");
            assert!(
                error.contains("must not be sent to the page"),
                "{query}: {error}"
            );
            assert!(!error.contains("unknown query kind"), "{query}: {error}");
        }
        let limit = validate_query("timeout=8000").expect_err("timeout");
        assert!(limit.contains("--timeout 8000"), "{limit}");
        let title = validate_query("title=One Stop Market").expect_err("title");
        assert!(title.contains("--title"), "{title}");
        for css_sibling in [
            "div~span",
            "div ~ span",
            "title~meta",
            "url~meta",
            "url~product[data-order=name]",
            "input[class~=quantity]",
            "css=div~span",
        ] {
            assert!(validate_query(css_sibling).is_ok(), "{css_sibling}");
            assert!(
                validate_condition_query(css_sibling).is_ok(),
                "{css_sibling}"
            );
        }
        assert!(validate_condition_query("title~meta").is_ok());
    }

    #[test]
    fn node_queries_reject_unknown_conditions_and_malformed_regexes() {
        for query in [
            "time=500ms",
            "unknown=value",
            "text~/[bad/",
            "text~/x/z",
            "css~div",
            "",
        ] {
            assert!(validate_query(query).is_err(), "{query}");
        }
        for query in [
            "text=Quantity:",
            "text~/Quantity:/",
            "role=checkbox",
            "css=#absent",
        ] {
            assert!(validate_query(query).is_ok(), "{query}");
        }
    }
}

// ---------------------------------------------------------------------------
// Node queries: find / extract / inspect / dom
//
// All four are questions about the live document, so all four are one
// `web.evaluate` with a generated snippet instead of four engine operations.
// The resolver below is shared by every one of them.
// ---------------------------------------------------------------------------

/// JavaScript that turns one query term into a node list.
///
/// Supported forms, matching the CLI query grammar:
///   css=SELECTOR   xpath=EXPR   text=EXACT   text~/re/flags
///   role=NAME      id=NAME      tag=NAME
/// A bare argument is treated as a CSS selector, which is what a caller who
/// types `#btn` means.
pub(super) const RESOLVER_JS: &str = greppy_web_client::NODE_QUERY_RESOLVER_JS;

/// Serialize one node the way `find` and `inspect` report it.
pub(super) const DESCRIBE_JS: &str = greppy_web_client::DESCRIBE_NODE_JS;

/// Check a node query before it reaches the page.
///
/// Three failures used to surface as engine noise or, worse, as an empty
/// result: an empty query, a malformed regex, and an unknown kind. The last
/// is the dangerous one — a caller reads `count: 0` as "the page has no such
/// element" when in truth the query was never understood.
pub(super) fn validate_query(query: &str) -> std::result::Result<(), String> {
    validate_query_impl(query, true)
}

/// Conditions already use the JavaScript regex dialect in the page. Validate
/// the query kind here without narrowing that dialect to Rust regex syntax.
/// A malformed native regex is returned as an evaluation error, not polled.
pub(super) fn validate_condition_query(query: &str) -> std::result::Result<(), String> {
    validate_query_impl(query, false)
}

fn wait_condition_used_as_node_query(query: &str) -> Option<String> {
    let lower = query.trim().to_ascii_lowercase();
    // `name~selector` is also valid bare CSS general-sibling syntax (including
    // `title~meta`), so the ambiguous tilde-only forms must remain node
    // queries. The explicit equals/negative forms cannot be CSS selectors and
    // are safe to diagnose as mistaken --url/--title conditions.
    let malformed_url_tilde = lower
        .strip_prefix("url~")
        .and_then(|rest| rest.split_once('='))
        .is_some_and(|(name, value)| {
            !name.is_empty()
                && !value.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-/.?&%".contains(&byte))
                && value
                    .bytes()
                    .all(|byte| !byte.is_ascii_whitespace() && !b"[]#:.>+~*'\"".contains(&byte))
        });
    let url_like = lower.starts_with("url=")
        || lower.starts_with("url!~")
        || lower.starts_with("url!=")
        || lower.starts_with("url_not=")
        || lower.starts_with("url_not~")
        || malformed_url_tilde;
    let title_like = lower.starts_with("title=") || lower.starts_with("title!~");
    if url_like {
        Some(
            "URL conditions use --url EXACT or --url '~/REGEX/flags', optionally with --absent; they are not node queries and must not be sent to the page"
                .into(),
        )
    } else if title_like {
        Some(
            "title conditions use --title EXACT or --title '~/REGEX/flags', optionally with --absent; they are not node queries and must not be sent to the page"
                .into(),
        )
    } else {
        None
    }
}

/// Recognize unsupported projection syntax without parsing CSS. Quotes,
/// comments and escapes can contain literal arrows in valid selectors.
fn css_projection_suffix(query: &str) -> bool {
    let normalized = normalize_node_query(query);
    let selector = if let Some(selector) = normalized.strip_prefix("css=") {
        selector
    } else {
        if let Some(split) = normalized.find(['=', '~']) {
            let kind = &normalized[..split];
            if !kind.is_empty() && kind.bytes().all(|byte| byte.is_ascii_lowercase()) {
                let op = normalized.as_bytes()[split];
                if op == b'=' || matches!(kind, "css" | "xpath" | "text" | "role" | "id" | "tag") {
                    return false;
                }
            }
        }
        &normalized
    };
    let mut chars = selector.chars().peekable();
    let mut quote = None;
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            chars.next();
        } else if let Some(delimiter) = quote {
            if ch == delimiter {
                quote = None;
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else if ch == '/' && chars.peek() == Some(&'*') {
            chars.next();
            while let Some(ch) = chars.next() {
                if ch == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    break;
                }
            }
        } else if ch == '=' && chars.peek() == Some(&'>') {
            return true;
        }
    }
    false
}

fn validate_query_impl(query: &str, validate_regex: bool) -> std::result::Result<(), String> {
    let text = text_query(query);
    let trimmed = text.as_deref().unwrap_or(query).trim();
    if trimmed.is_empty() {
        return Err("empty query; expected css=, xpath=, text=, role=, id= or tag=".into());
    }
    if let Some(message) = wait_condition_used_as_node_query(trimmed) {
        return Err(message);
    }
    if css_projection_suffix(trimmed) {
        return Err("invalid CSS query: `=>` is not an extraction operator; remove the suffix and use `greppy web extract 'css=SELECTOR' --fields text` (or --fields text,href)".into());
    }
    const KINDS: [&str; 6] = ["css", "xpath", "text", "role", "id", "tag"];
    let Some(split) = trimmed.find(['=', '~']) else {
        // No operator at all: treated as a CSS selector, which is what a
        // caller who typed `#btn` means.
        return Ok(());
    };
    let (kind, rest) = trimmed.split_at(split);
    // Match the resolver's anchored lowercase prefix grammar. Operators
    // inside CSS attributes or after a combinator are not query kinds.
    if kind.is_empty() || !kind.bytes().all(|byte| byte.is_ascii_lowercase()) {
        return Ok(());
    }
    let op = &rest[..1];
    let value = &rest[1..];
    if op == "~" && !KINDS.contains(&kind) {
        // div~span remains a bare CSS general-sibling selector.
        return Ok(());
    }
    if op == "=" && kind == "timeout" {
        return Err(format!(
            "the time limit is an option, not a condition: `greppy web wait 'text~=Word' --timeout {value}` (milliseconds)"
        ));
    }
    if !KINDS.contains(&kind) {
        return Err(format!(
            "unknown query kind `{kind}`; expected one of {}",
            KINDS.join(", ")
        ));
    }
    if op == "~" {
        if kind != "text" {
            return Err(format!("`~` needs a text query, not `{kind}`"));
        }
        if !validate_regex {
            return Ok(());
        }
        let body = value
            .strip_prefix('/')
            .ok_or("regex must be written ~/pattern/flags")?;
        let close = body
            .rfind('/')
            .ok_or("regex must be written ~/pattern/flags")?;
        let (pattern, flags) = body.split_at(close);
        for flag in flags[1..].chars() {
            if !"imsu".contains(flag) {
                return Err(format!("unsupported regex flag `{flag}`"));
            }
        }
        // Compile here so a malformed pattern is a usage error rather than a
        // JavaScript exception from inside the page.
        Regex::new(pattern).map_err(|error| format!("invalid regex: {error}"))?;
    }
    Ok(())
}

/// A click target without a prefix: visible words are its text, anything that
/// reads like a selector is CSS.
pub(super) fn bare_target(target: &str) -> (&'static str, String) {
    let words = target.trim().trim_matches('"');
    match text_query(target) {
        Some(_) if !target.trim_start().starts_with("text~") => ("text", words.to_owned()),
        _ => ("css", target.trim().to_owned()),
    }
}

/// Words are looked up as text: `Felix-Wankel-Str. 2`, `"Save draft"` and
/// `text~word` mean elements containing them, whatever the case. A bare
/// argument that names elements, classes or CSS syntax stays a selector.
fn text_query(query: &str) -> Option<String> {
    let trimmed = query.trim();
    if let Some(rest) = trimmed.strip_prefix("text~") {
        let value = rest.strip_prefix('=').unwrap_or(rest).trim();
        return match value.chars().next() {
            None => None,
            Some('/') => (value.len() < rest.len()).then(|| format!("text~{value}")),
            Some(_) => Some(text_with(value.trim_matches('"'))),
        };
    }
    let quoted = trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .filter(|inner| !inner.trim().is_empty() && !inner.contains('"'));
    if let Some(inner) = quoted {
        return Some(text_with(inner));
    }
    if trimmed.is_empty()
        || trimmed.contains([
            '=', '[', ']', '#', '*', '>', '~', '{', '"', '\'', '\\', '|', '@',
        ])
    {
        return None;
    }
    (!trimmed.split_whitespace().all(names_elements)).then(|| text_with(trimmed))
}

fn text_with(words: &str) -> String {
    format!("text~/{}/i", containing(words))
}

/// Could this word of a bare query be a CSS selector for HTML?
fn names_elements(word: &str) -> bool {
    const TAGS: &str =
        " a abbr address area article aside audio b base bdi bdo blockquote body br \
        button canvas caption cite code col colgroup data datalist dd del details dfn dialog div \
        dl dt em embed fieldset figcaption figure footer form g h1 h2 h3 h4 h5 h6 head header \
        hgroup hr html i iframe img input ins kbd label legend li link main map mark menu meta \
        meter nav noscript object ol optgroup option output p param path picture pre progress q \
        rp rt ruby s samp script search section select slot small source span strong style sub \
        summary sup svg table tbody td template textarea tfoot th thead time title tr track u ul \
        var video wbr ";
    let word = word.trim_matches(',');
    if word.is_empty() || word == "+" {
        return true;
    }
    if word.ends_with([':', '.']) {
        return false;
    }
    let name = word.split(['.', ':']).next().unwrap_or(word);
    name.is_empty()
        || TAGS.contains(&format!(" {name} "))
        || (name.contains('-')
            && name.starts_with(|c: char| c.is_ascii_lowercase())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
}

/// The pattern for these words with any space between them.
pub(super) fn containing(words: &str) -> String {
    let mut pattern = String::new();
    for (index, word) in words.split_whitespace().enumerate() {
        if index > 0 {
            pattern.push_str(r"\s+");
        }
        for ch in word.chars() {
            if r"\.+*?()|[]{}^$/".contains(ch) {
                pattern.push('\\');
            }
            pattern.push(ch);
        }
    }
    pattern
}

/// `text=` compares the whole text of an element: the query that finds these
/// words as a part of one.
pub(super) fn part_query(query: &str) -> Option<String> {
    let query = normalize_node_query(query);
    let words = containing(query.strip_prefix("text=")?.trim());
    (!words.is_empty()).then(|| format!("text~/{words}/i"))
}

/// What to say when `text=` found nothing and [`part_query`] does.
pub(super) fn part_hint(part: &str) -> String {
    let part = part.replace('\'', r"'\''");
    format!("no element's whole text is this, but it is part of one: use '{part}'")
}

/// What to say when the answer is that of [`part_query`].
pub(super) fn part_note(part: &str) -> String {
    format!("no element's whole text is this; these have it within a longer text ({part})")
}

/// Build the expression for a query-based command.
pub(super) fn query_expression_pub(query: &str, body: &str) -> String {
    query_expression(query, body)
}

/// As [`query_expression`], with the elements that have the words of a `text=`
/// query within a longer text where no element says just them. `body` returns an
/// object, which then says so.
fn query_or_part_expression(query: &str, body: &str) -> String {
    let Some(part) = part_query(query) else {
        return query_expression(query, body);
    };
    let (looser, note) = (json!(part), json!(part_note(&part)));
    query_expression(
        query,
        &format!(
            "var part = nodes.length ? [] : resolve({looser}); \
             if (part.length) nodes = part; \
             var answer = (function(){{ {body} }})(); \
             if (part.length) answer.hint = {note}; return answer;"
        ),
    )
}

fn query_expression(query: &str, body: &str) -> String {
    // The query is embedded as a JSON string so quotes and backslashes in a
    // regex survive intact.
    let literal = serde_json::Value::String(normalize_node_query(query)).to_string();
    format!(
        "(function(){{ var resolve = {RESOLVER_JS}; var describe = {DESCRIBE_JS}; \
         var nodes = resolve({literal}); {body} }})()"
    )
}

pub(super) fn normalize_node_query(query: &str) -> String {
    if let Some(text) = text_query(query) {
        return text;
    }
    let trimmed = query.trim();
    let Some((kind, value)) = trimmed.split_once('=') else {
        return trimmed.to_owned();
    };
    if !matches!(kind, "css" | "xpath" | "text" | "role" | "id" | "tag") {
        return trimmed.to_owned();
    }
    let value = value.trim();
    match serde_json::from_str::<String>(value) {
        Ok(value) => format!("{kind}={value}"),
        Err(_) => trimmed.to_owned(),
    }
}
