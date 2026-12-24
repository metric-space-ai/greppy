//! Waiting and checking share a condition compiler. Assert evaluates once.
//! Wait retains its legacy polling backend unless --native explicitly selects
//! the experimental single-request runtime wait. No automatic fallback occurs.

use super::common::*;
use clap::{Args, Subcommand};
use greppy_core::error::Result;
use greppy_web_client::ErrorObject;
use serde_json::json;
use std::time::{Duration, Instant};

/// Exit code for a condition that did not hold. Distinct from a protocol
/// error: the command worked, the page just does not satisfy the claim.
const EXIT_ASSERT_FAILED: i32 = 18;
/// Exit code for a deadline that expired.
const EXIT_WAIT_TIMEOUT: i32 = 13;

#[cfg(test)]
mod response_tests {
    use super::*;
    use greppy_web_client::{Request, Response};

    fn reply(result: serde_json::Value) -> Response {
        Response::ok(
            &Request::new("condition-test", "web.evaluate", json!({})),
            result,
        )
    }

    #[derive(clap::Parser)]
    struct TestCli {
        #[command(subcommand)]
        command: ExpectCommand,
    }

    #[test]
    fn a_plain_duration_is_a_pause() {
        use clap::Parser;
        let pause_of = |args: &[&str]| {
            let parsed = TestCli::try_parse_from([&["test", "wait"], args].concat()).unwrap();
            let ExpectCommand::Wait {
                condition, timeout, ..
            } = parsed.command
            else {
                panic!("wait")
            };
            pause(&or_any_change(condition, timeout))
        };
        assert_eq!(pause_of(&["5s"]), Some(Duration::from_secs(5)));
        assert_eq!(pause_of(&["500ms"]), Some(Duration::from_millis(500)));
        assert_eq!(pause_of(&["time:3000"]), Some(Duration::from_secs(3)));
        assert_eq!(pause_of(&["timeout:5"]), Some(Duration::from_secs(5)));
        assert_eq!(pause_of(&["time:250ms"]), Some(Duration::from_millis(250)));
        // An unknown kind of query, as ever.
        assert_eq!(pause_of(&["time=250ms"]), None);
        for other in [
            "css=#late",
            "5 items",
            "s",
            "2024",
            "time:",
            "time:soon",
            "time",
        ] {
            assert_eq!(pause_of(&[other]), None, "{other}");
        }
        assert_eq!(pause_of(&["5s", "--absent"]), None);
        assert_eq!(
            pause_of(&["--timeout", "3000"]),
            Some(Duration::from_secs(3))
        );
        assert_eq!(pause_of(&["--timeout", "3000", "css=#late"]), None);
        assert!(is_load_state(&or_any_change(Condition::default(), None)));
    }

    #[test]
    fn a_url_pattern_means_the_same_here_as_in_the_page() {
        for (value, pattern, holds) in [
            ("https://a.test/done", "https://a.test/done", true),
            ("https://a.test/done", "done", false),
            ("https://a.test/done", "~/\\/done$/", true),
            ("https://a.test/Done", "~/\\/done$/", false),
            ("https://a.test/Done", "~/\\/done$/i", true),
            ("https://a.test/a/b", "~/a/b/", true),
        ] {
            assert_eq!(text_holds(value, pattern), Ok(holds), "{pattern} {value}");
        }
        for broken in ["~done", "~/(/", "~/a/x"] {
            assert!(text_holds("a", broken).is_err(), "{broken}");
        }
    }

    #[test]
    fn load_states_are_words_and_open_requests_are_counted() {
        use clap::Parser;
        let load_state = |args: &[&str]| {
            let parsed = TestCli::try_parse_from([&["test", "wait"], args].concat()).unwrap();
            let ExpectCommand::Wait { condition, .. } = parsed.command else {
                panic!("wait")
            };
            is_load_state(&condition)
        };
        assert!(load_state(&["networkidle"]) && load_state(&["load"]));
        for other in [
            &["css=load"][..],
            &["text=load"],
            &["networkidle", "--absent"],
            &["load", "--url", "x"],
        ] {
            assert!(!load_state(other), "{other:?}");
        }
        let response = reply(json!({"requests": [
            {"status": 200, "failure": null},
            {"status": null, "failure": "refused"},
            {"status": null, "failure": null},
        ]}));
        assert_eq!(network_counts(&response), Some((3, 1)));
        assert_eq!(network_counts(&reply(json!({}))), None);
    }

    #[test]
    fn reference_conditions_use_bound_nodes_not_css_and_reject_bad_refs() {
        use clap::Parser;
        let parsed = TestCli::try_parse_from(["test", "assert", "@3", "--absent"]).unwrap();
        let ExpectCommand::Assert { condition } = parsed.command else {
            panic!("assert")
        };
        let source = condition_expression(&condition).unwrap();
        assert!(source.contains("__greppyConditionNodes"));
        assert!(!source.contains("querySelector"));
        let mut payload = json!({});
        bind_condition_payload(&condition, &mut payload).unwrap();
        assert_eq!(payload["condition_ref"], json!({"type":"ref", "value":3}));
        for malformed in ["@", "@0", "@-1", "@3x", "@18446744073709551616"] {
            let parsed = TestCli::try_parse_from(["test", "assert", malformed]).unwrap();
            let ExpectCommand::Assert { condition } = parsed.command else {
                panic!("assert")
            };
            assert!(condition_expression(&condition).is_err(), "{malformed}");
        }
    }

    #[test]
    fn native_wait_is_explicit_and_rejects_a_conflicting_poll_interval() {
        use clap::Parser;
        let native = TestCli::try_parse_from(["test", "wait", "css=#late", "--native"]).unwrap();
        assert!(matches!(
            native.command,
            ExpectCommand::Wait { native: true, .. }
        ));
        let legacy = TestCli::try_parse_from(["test", "wait", "css=#late"]).unwrap();
        assert!(matches!(
            legacy.command,
            ExpectCommand::Wait { native: false, .. }
        ));
        let error =
            TestCli::try_parse_from(["test", "wait", "css=#late", "--native", "--interval", "20"])
                .err()
                .expect("an explicit polling option cannot be silently ignored");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn malformed_positional_url_wait_is_rejected_before_runtime_evaluation() {
        use clap::Parser;
        let parsed = TestCli::try_parse_from([
            "test",
            "wait",
            "url~product_list_order=name",
            "--session",
            "wrs_fixture",
        ])
        .unwrap();
        let ExpectCommand::Wait { condition, .. } = parsed.command else {
            panic!("wait")
        };
        let error = condition_expression(&condition).expect_err("malformed URL shorthand");
        assert!(error.contains("--url"), "{error}");
        assert!(error.contains("must not be sent to the page"), "{error}");

        for valid_css in ["url~meta", "url~product[data-order=name]", "div~span"] {
            let parsed = TestCli::try_parse_from(["test", "wait", valid_css]).unwrap();
            let ExpectCommand::Wait { condition, .. } = parsed.command else {
                panic!("wait")
            };
            assert!(condition_expression(&condition).is_ok(), "{valid_css}");
        }
    }

    #[test]
    fn native_wait_preserves_result_evidence_and_never_accepts_missing_confirmation() {
        let state = json!({"status":"available", "snapshot":{"title":"Saved"}});
        let result = normalize_native_wait_response(
            reply(json!({
                "held": true, "waited_ms": 7, "page_state": state, "future_detail": {"value":false}
            })),
            100,
            9,
        )
        .unwrap();
        let value = result.result.unwrap();
        assert_eq!(value["page_state"], state);
        assert_eq!(value["future_detail"]["value"], false);
        assert_eq!(value["waited_ms"], 7);
        assert_eq!(value["wait_backend"], "native_v1");
        for invalid in [
            json!(null),
            json!({}),
            json!({"held":false}),
            json!({"held":"true"}),
        ] {
            assert_eq!(
                normalize_native_wait_response(reply(invalid), 100, 9)
                    .unwrap_err()
                    .code,
                "INVALID_WAIT_RESULT"
            );
        }
    }

    #[test]
    fn native_timeout_keeps_recovery_and_legacy_timeout_status() {
        let request = Request::new("wait-test", "web.wait", json!({}));
        for code in [
            "TIMEOUT",
            "STALE_REF",
            "resource_limit",
            "INVALID_WAIT_SOURCE",
        ] {
            let response = Response::error(
                &request,
                ErrorObject::new(
                    code,
                    "specific runtime failure",
                    request.request_id.clone(),
                    34,
                    "specific recovery",
                ),
            );
            let normalized = normalize_native_wait_response(response, 50, 51).unwrap();
            assert_eq!(normalized.status, "error");
            let error = normalized.error.unwrap();
            assert_eq!(error.code, code);
            assert_eq!(error.next_action, "specific recovery");
            assert_eq!(error.operation_id, request.request_id);
            if code == "TIMEOUT" {
                assert_eq!(error.exit_code, EXIT_WAIT_TIMEOUT);
                let result = normalized.result.unwrap();
                assert_eq!(result["held"], false);
                assert_eq!(result["timeout_ms"], 50);
            } else {
                assert_eq!(error.exit_code, 34);
                assert!(normalized.result.is_none());
            }
        }
    }

    #[test]
    fn malformed_runtime_values_cannot_prove_absence() {
        for value in [
            json!(null),
            json!({}),
            json!({"holds": null}),
            json!({"holds": "false"}),
            json!({"holds": 0}),
            json!({"holds": []}),
        ] {
            let response = reply(json!({"value": value}));
            let error = decode_condition_response(response)
                .expect_err("a missing boolean must not become false and satisfy --absent");
            assert_eq!(error.code, "INVALID_CONDITION_RESULT");
            assert_eq!(error.exit_code, 34);
        }
        assert!(decode_condition_response(reply(json!({}))).is_err());
    }

    #[test]
    fn the_count_of_a_page_may_be_a_float() {
        for (value, count) in [(json!(4.0), 4), (json!(0.0), 0), (json!(2), 2)] {
            let response = reply(json!({ "value": { "count": value } }));
            assert_eq!(value_of(response, match_count).unwrap(), count);
        }
        let response = reply(json!({ "value": { "count": null } }));
        assert!(value_of(response, match_count).is_err());
    }

    #[test]
    fn valid_boolean_and_details_are_preserved() {
        for holds in [false, true] {
            let detail = json!({"matched": if holds { 1 } else { 0 }});
            let actual = decode_condition_response(reply(json!({
                "value": {"holds": holds, "detail": detail}
            })))
            .unwrap();
            assert_eq!(actual, (holds, detail));
        }
    }

    #[test]
    fn error_status_cannot_be_overridden_by_a_boolean_value() {
        let mut response = reply(json!({"value": {"holds": false}}));
        response.status = "error".into();
        assert!(decode_condition_response(response).is_err());
    }

    #[test]
    fn words_within_a_longer_text_are_whole_words() {
        let condition = |query: &str, absent| Condition {
            query: Some(query.to_owned()),
            absent,
            ..Condition::default()
        };
        let within = words_within(&condition("text=TRUMPF SE", false)).unwrap();
        assert!(
            super::super::see::validate_query(&within).is_ok(),
            "{within}"
        );
        let pattern = within.trim_start_matches("text~/").trim_end_matches("/u");
        let pattern = regex::Regex::new(pattern).unwrap();
        assert!(pattern.is_match("Impressum der TRUMPF SE + Co. KG"));
        assert!(!pattern.is_match("TRUMPF SEITEN"));
        assert!(words_within(&condition("text=Saved", true)).is_none());
        assert!(words_within(&condition("css=#go", false)).is_none());
    }

    #[test]
    fn assert_and_wait_agree_on_a_part_of_a_longer_text() {
        assert_eq!(verdict(false, false, || true), (true, Some(WITHIN)));
        assert_eq!(verdict(false, false, || false), (false, None));
        assert_eq!(verdict(false, true, || unreachable!()), (true, None));
        assert_eq!(verdict(true, true, || unreachable!()), (false, None));
        assert_eq!(verdict(true, false, || true), (true, Some(STILL_WITHIN)));
        assert_eq!(verdict(true, false, || false), (true, None));
    }

    #[test]
    fn typed_runtime_errors_are_preserved_without_inversion() {
        let request = Request::new("condition-test", "web.evaluate", json!({}));
        let response = Response::error(
            &request,
            ErrorObject::new(
                "STALE_REF",
                "node was replaced",
                request.request_id.clone(),
                34,
                "observe the current document",
            ),
        );
        let error = decode_condition_response(response).unwrap_err();
        assert_eq!(error.code, "STALE_REF");
        assert_eq!(error.exit_code, 34);
        assert_eq!(error.operation_id, request.request_id);
    }
}

#[derive(Debug, Args, Clone, Default)]
pub struct Condition {
    /// Node query: css=, xpath=, text=, text~/re/, role=, id=, tag=.
    /// text= matches normalized whole-element text; text~/re/ matches a part.
    /// @N is a node from this tab's observation; stale refs remain errors,
    /// including with --absent. A bare argument is a CSS selector.
    pub query: Option<String>,
    /// Match on the document URL instead of a node, e.g. `--url '~/\/done$/'`.
    #[arg(long)]
    pub url: Option<String>,
    /// Match on the document title.
    #[arg(long)]
    pub title: Option<String>,
    /// Require the condition to be false rather than true.
    #[arg(long)]
    pub absent: bool,
    #[arg(long)]
    pub session: Option<String>,
    /// Check a particular tab in the selected session.
    #[arg(long)]
    pub tab: Option<String>,
    #[arg(long)]
    pub json: bool,
}

/// How long `wait` lasts at most.
pub(super) const TIMEOUT: u64 = 10_000;

#[derive(Debug, Subcommand)]
pub enum ExpectCommand {
    /// Wait until a condition holds, or fail at the deadline.
    ///
    ///   greppy web wait 'css=#late'
    ///   greppy web wait --url '~/\/dashboard/' --timeout 10000
    ///   greppy web wait networkidle             until the page stops loading
    ///   greppy web wait 2s                      just pause
    #[command(verbatim_doc_comment)]
    Wait {
        #[command(flatten)]
        condition: Condition,
        /// Deadline in milliseconds, 10000 unless given.
        #[arg(long)]
        timeout: Option<u64>,
        /// Poll interval in milliseconds for the legacy backend.
        #[arg(long, default_value_t = 120, conflicts_with = "native")]
        interval: u64,
        /// Experimental single-request native wait; requires a matching runtime.
        /// Runtime errors remain errors; this mode never falls back to polling.
        #[arg(long)]
        native: bool,
    },
    /// Check a condition once. Exit 18 when it does not hold.
    ///
    ///   greppy web assert 'text~/welcome/i'
    ///   greppy web assert 'css=.error' --absent
    #[command(verbatim_doc_comment)]
    Assert {
        #[command(flatten)]
        condition: Condition,
    },
}

pub(super) fn requests_json(command: &ExpectCommand) -> bool {
    match command {
        ExpectCommand::Wait { condition, .. } | ExpectCommand::Assert { condition } => {
            condition.json
        }
    }
}

pub(super) fn dispatch(command: ExpectCommand, root: Option<&str>) -> Result<i32> {
    match command {
        ExpectCommand::Wait {
            condition,
            timeout,
            interval,
            native,
        } => {
            let condition = or_any_change(condition, timeout);
            let timeout = timeout.unwrap_or(TIMEOUT);
            if native {
                wait_native(root, condition, timeout)
            } else {
                wait(root, condition, timeout, interval)
            }
        }
        ExpectCommand::Assert { condition } => assert_once(root, condition),
    }
}

/// Build the expression that answers the condition with `{ holds, detail }`.
fn condition_expression(condition: &Condition) -> std::result::Result<String, String> {
    let mut checks: Vec<String> = Vec::new();
    if let Some(query) = &condition.query {
        if condition_ref_selector(condition)?.is_some() {
            // This lexical binding is supplied by the runtime only after
            // session/page/snapshot and live node identity have been checked.
            // An older runtime must fail, not treat an unbound ref as absent.
            checks.push("(function(){ if (typeof __greppyConditionNodes === 'undefined') throw new Error('REF_CONDITION_UNSUPPORTED: use a matching CLI and runtime'); return { holds: __greppyConditionNodes.length > 0, detail: { matched: __greppyConditionNodes.length } }; })()".into());
        } else {
            super::see::validate_condition_query(query)?;
            let body = "return { holds: nodes.length > 0, detail: { matched: nodes.length } };";
            checks.push(super::see::query_expression_pub(query, body));
        }
    }
    if let Some(pattern) = &condition.url {
        checks.push(text_check("location.href", pattern)?);
    }
    if let Some(pattern) = &condition.title {
        checks.push(text_check("document.title", pattern)?);
    }
    match checks.len() {
        0 => Err("needs a query, --url or --title".into()),
        1 => Ok(checks.remove(0)),
        _ => {
            // Several parts must all hold; report the first that does not so
            // the caller learns which half of the condition is missing.
            let parts = checks.join(", ");
            Ok(format!(
                "(function(){{ var rs = [{parts}]; \
                 var bad = rs.find(function(r) {{ return !r.holds; }}); \
                 return bad ? bad : {{ holds: true, detail: rs.map(function(r) {{ return r.detail; }}) }}; }})()"
            ))
        }
    }
}

fn condition_ref_selector(
    condition: &Condition,
) -> std::result::Result<Option<serde_json::Value>, String> {
    let Some(query) = condition
        .query
        .as_deref()
        .filter(|q| q.trim().starts_with('@'))
    else {
        return Ok(None);
    };
    parse_target(query, false, false, None)
        .map(|target| Some(target.selector))
        .map_err(|error| error.message.to_string())
}

fn bind_condition_payload(
    condition: &Condition,
    payload: &mut serde_json::Value,
) -> std::result::Result<(), ErrorObject> {
    if let Some(selector) =
        condition_ref_selector(condition).map_err(|message| query_syntax(&message))?
    {
        payload["condition_ref"] = selector;
    }
    Ok(())
}

/// `value` compared against either `/regex/flags` or an exact string.
fn text_check(accessor: &str, pattern: &str) -> std::result::Result<String, String> {
    let pattern = pattern.trim();
    let expr = if let Some(rest) = pattern.strip_prefix('~') {
        let rest = rest.trim();
        let body = rest
            .strip_prefix('/')
            .ok_or("regex must be ~/pattern/flags")?;
        let close = body.rfind('/').ok_or("regex must be ~/pattern/flags")?;
        let (re, flags) = body.split_at(close);
        let flags = &flags[1..];
        if !flags.chars().all(|f| "imsu".contains(f)) {
            return Err(format!("unsupported regex flags `{flags}`"));
        }
        // Compile here so a malformed pattern is a usage error rather than a
        // JavaScript exception surfacing from inside the page.
        regex::Regex::new(re).map_err(|error| format!("invalid regex: {error}"))?;
        format!(
            "new RegExp({}, {}).test(String({accessor}))",
            serde_json::Value::String(re.to_owned()),
            serde_json::Value::String(flags.to_owned())
        )
    } else {
        format!(
            "String({accessor}) === {}",
            serde_json::Value::String(pattern.to_owned())
        )
    };
    Ok(format!(
        "(function(){{ var v = String({accessor}); return {{ holds: {expr}, detail: {{ value: v.slice(0, 200) }} }}; }})()"
    ))
}

/// The pattern as Rust compiles it, or the exact text it has to equal.
fn text_holds(value: &str, pattern: &str) -> std::result::Result<bool, String> {
    // The same validation as the page expression, so both accept one grammar.
    text_check("", pattern)?;
    let pattern = pattern.trim();
    let Some((body, flags)) = pattern
        .strip_prefix('~')
        .and_then(|rest| rest.trim().strip_prefix('/')?.rsplit_once('/'))
    else {
        return Ok(value == pattern);
    };
    let has = |flag| flags.contains(flag);
    regex::RegexBuilder::new(body)
        .case_insensitive(has('i'))
        .multi_line(has('m'))
        .dot_matches_new_line(has('s'))
        .build()
        .map(|re| re.is_match(value))
        .map_err(|error| format!("invalid regex: {error}"))
}

/// Ask through the fixed queries of the runtime, which run no script of ours
/// in the page and so work on a page whose policy forbids foreign scripts.
/// `None`: this condition needs the page expression (an observed reference,
/// an older runtime, a tab the listing does not name).
fn ask_fixed_queries(
    root: Option<&str>,
    condition: &Condition,
    session: &str,
) -> std::result::Result<Option<(bool, serde_json::Value)>, ErrorObject> {
    if condition_ref_selector(condition)
        .map_err(|message| query_syntax(&message))?
        .is_some()
    {
        return Ok(None);
    }
    let tab = resolve_tab(root, condition.tab.clone());
    let ask = |operation: &str, mut payload: serde_json::Value| {
        payload["session_id"] = json!(session);
        if let Some(tab) = &tab {
            payload["tab_id"] = json!(tab);
        }
        super::common::rpc_response_unless_legacy(root, operation, payload, session)
    };
    let pattern_error = |message: String| invalid(&message);
    let mut details = Vec::new();
    if let Some(query) = &condition.query {
        let query = super::see::normalize_node_query(query);
        let request = json!({"op":"find", "query":query, "limit":0, "fields":[]});
        let Some(reply) = ask("web.structured_dom", request)? else {
            return Ok(None);
        };
        let count = value_of(reply, match_count)?;
        let detail = json!({ "matched": count });
        if count == 0 {
            return Ok(Some((false, detail)));
        }
        details.push(detail);
    }
    if let Some(pattern) = &condition.url {
        let Some(reply) = ask("web.tab.list", json!({}))? else {
            return Ok(None);
        };
        if let Some(error) = reply.error {
            return Err(error);
        }
        let url = reply
            .result
            .as_ref()
            .and_then(|result| result.get("tabs")?.as_array())
            .and_then(|rows| {
                rows.iter().find(|row| match &tab {
                    Some(tab) => row["tab"] == json!(tab),
                    None => row["active"] == json!(true),
                })
            })
            .and_then(|row| row["url"].as_str().map(str::to_owned));
        let Some(url) = url else { return Ok(None) };
        let detail = json!({ "value": url });
        if !text_holds(&url, pattern).map_err(pattern_error)? {
            return Ok(Some((false, detail)));
        }
        details.push(detail);
    }
    if let Some(pattern) = &condition.title {
        let request = json!({"op":"extract", "query":"css=title", "limit":1, "fields":["text"]});
        let Some(reply) = ask("web.structured_dom", request)? else {
            return Ok(None);
        };
        let title = value_of(reply, |value| {
            let rows = value.get("rows")?.as_array()?;
            Some(match rows.first() {
                Some(row) => row.get("text")?.as_str()?.to_owned(),
                None => String::new(),
            })
        })?;
        let detail = json!({ "value": title });
        if !text_holds(&title, pattern).map_err(pattern_error)? {
            return Ok(Some((false, detail)));
        }
        details.push(detail);
    }
    Ok(Some(match details.len() {
        1 => (true, details.remove(0)),
        _ => (true, json!(details)),
    }))
}

/// Numbers of a page arrive as `4.0`.
fn match_count(value: &serde_json::Value) -> Option<u64> {
    value.get("count")?.as_f64().map(|count| count as u64)
}

/// One field of a query reply. A reply without it proves nothing.
fn value_of<T>(
    response: greppy_web_client::Response,
    pick: impl Fn(&serde_json::Value) -> Option<T>,
) -> std::result::Result<T, ErrorObject> {
    if let Some(error) = response.error {
        return Err(error);
    }
    response
        .result
        .as_ref()
        .filter(|_| response.status == "ok")
        .and_then(|result| pick(result.get("value")?))
        .ok_or_else(|| invalid_condition_result(&response.request_id))
}

fn invalid_condition_result(request_id: &str) -> ErrorObject {
    ErrorObject::new(
        "INVALID_CONDITION_RESULT",
        "condition evaluation returned an invalid reply; expected status=ok and a boolean value.holds",
        request_id.to_owned(),
        34,
        "inspect the runtime response contract; an invalid reply cannot prove presence or absence",
    )
}

/// `text=` compares the whole text of an element. When it does not hold but
/// the words are on the page, say how to match them instead of leaving the
/// caller to wait again.
fn part_match_hint(root: Option<&str>, condition: &Condition) -> Option<String> {
    if condition.absent {
        return None;
    }
    let part = super::see::part_query(condition.query.as_deref()?)?;
    query_holds(root, condition, part.clone()).then(|| super::see::part_hint(&part))
}

fn query_holds(root: Option<&str>, condition: &Condition, query: String) -> bool {
    let looser = Condition {
        query: Some(query),
        url: None,
        title: None,
        ..condition.clone()
    };
    resolve_session(root, condition.session.clone())
        .and_then(|session| ask_fixed_queries(root, &looser, &session))
        .is_ok_and(|answer| answer.is_some_and(|(holds, _)| holds))
}

const WITHIN: &str = "the page says this as part of a longer text";
const STILL_WITHIN: &str =
    "no element says just this, but the page says it as part of a longer text";

/// Whether the condition holds, for `assert` as for `wait`, and what to say if
/// the page has the words only within a longer text.
fn verdict(
    absent: bool,
    exact: bool,
    within: impl FnOnce() -> bool,
) -> (bool, Option<&'static str>) {
    match (absent, exact) {
        (_, true) => (!absent, None),
        (true, false) => (true, within().then_some(STILL_WITHIN)),
        (false, false) if within() => (true, Some(WITHIN)),
        (false, false) => (false, None),
    }
}

/// Whether the page has the words of a `text=` condition in a longer text.
fn says_within(root: Option<&str>, condition: &Condition) -> bool {
    let present = Condition {
        absent: false,
        ..condition.clone()
    };
    words_within(&present).is_some_and(|query| query_holds(root, &present, query))
}

/// The words of a `text=` condition on their own within a longer text, as in
/// "TRUMPF SE + Co. KG" for `text=TRUMPF`.
fn words_within(condition: &Condition) -> Option<String> {
    if condition.absent || condition.url.is_some() || condition.title.is_some() {
        return None;
    }
    let query = super::see::normalize_node_query(condition.query.as_deref()?);
    let words = super::see::containing(query.strip_prefix("text=")?.trim());
    let edge = r"[^\p{L}\p{N}]";
    (!words.is_empty()).then(|| format!("text~/(^|{edge}){words}($|{edge})/u"))
}

/// Playwright's load states, which agents write as a plain word. None of them
/// is an element name, so none can be meant as a CSS selector.
fn is_load_state(condition: &Condition) -> bool {
    condition.url.is_none()
        && condition.title.is_none()
        && !condition.absent
        && condition.query.as_deref().is_some_and(|query| {
            matches!(
                query.trim().to_ascii_lowercase().as_str(),
                "networkidle" | "network-idle" | "load" | "domcontentloaded" | "idle"
            )
        })
}

/// How long nothing may have happened on the network: with everything
/// answered, and with a request the page keeps open (a stream, a long poll).
const QUIET: Duration = Duration::from_millis(500);
const QUIET_WITH_OPEN_REQUESTS: Duration = Duration::from_secs(2);

/// Requests made and requests still unanswered, from a `web.network` reply.
fn network_counts(response: &greppy_web_client::Response) -> Option<(usize, usize)> {
    let rows = response.result.as_ref()?.get("requests")?.as_array()?;
    let open = rows
        .iter()
        .filter(|row| row["status"].is_null() && row["failure"].is_null())
        .count();
    Some((rows.len(), open))
}

fn wait_until_quiet(root: Option<&str>, condition: Condition, timeout: u64) -> Result<i32> {
    let started = Instant::now();
    let mut last = None;
    let mut since = started;
    loop {
        let reply = resolve_session(root, condition.session.clone()).and_then(|session| {
            let mut payload = json!({ "session_id": session });
            if let Some(tab) = resolve_tab(root, condition.tab.clone()) {
                payload["tab_id"] = json!(tab);
            }
            rpc_response(root, "web.network", payload, Some(session))
        });
        let mut reply = match reply {
            Ok(reply) => reply,
            Err(error) => return emit_error(condition.json, error),
        };
        if let Some(error) = reply.error.take() {
            return emit_error(condition.json, error);
        }
        let Some(counts) = network_counts(&reply) else {
            return emit_error(condition.json, invalid_condition_result(&reply.request_id));
        };
        if last != Some(counts) {
            last = Some(counts);
            since = Instant::now();
        }
        let (requests, open) = counts;
        let quiet = if open == 0 {
            QUIET
        } else {
            QUIET_WITH_OPEN_REQUESTS
        };
        let held = since.elapsed() >= quiet;
        if held || started.elapsed() >= Duration::from_millis(timeout) {
            let mut result = json!({
                "held": held,
                "waited_ms": started.elapsed().as_millis() as u64,
                "detail": { "requests": requests, "unanswered": open },
            });
            if !held {
                result["timeout_ms"] = json!(timeout);
            }
            let code = if held { 0 } else { EXIT_WAIT_TIMEOUT };
            return ok_envelope(condition.json, "web.wait", result, code);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Ask the selected page once. Invalid replies cannot prove presence or absence.
fn evaluate_condition(
    root: Option<&str>,
    condition: &Condition,
    source: &str,
) -> std::result::Result<(bool, serde_json::Value), ErrorObject> {
    let session = resolve_session(root, condition.session.clone())?;
    if let Some(answer) = ask_fixed_queries(root, condition, &session)? {
        return Ok(answer);
    }
    let mut payload = json!({ "session_id": session, "source": source });
    bind_condition_payload(condition, &mut payload)?;
    if let Some(tab) = resolve_tab(root, condition.tab.clone()) {
        payload["tab_id"] = json!(tab);
    }
    let response = rpc_response(root, "web.evaluate", payload, Some(session))?;
    decode_condition_response(response)
}

fn decode_condition_response(
    response: greppy_web_client::Response,
) -> std::result::Result<(bool, serde_json::Value), ErrorObject> {
    if let Some(error) = response.error {
        return Err(error);
    }
    let invalid_result = || invalid_condition_result(&response.request_id);
    if response.status != "ok" {
        return Err(invalid_result());
    }
    let value = response
        .result
        .as_ref()
        .and_then(|result| result.get("value"))
        .ok_or_else(invalid_result)?;
    let holds = value
        .get("holds")
        .and_then(serde_json::Value::as_bool)
        .ok_or_else(invalid_result)?;
    let detail = value.get("detail").cloned().unwrap_or(json!(null));
    Ok((holds, detail))
}

/// Adapt the existing typed condition result to the native Boolean contract.
/// Validate before IPC; neither a missing value nor an object can prove absence.
fn native_condition_source(condition: &Condition) -> std::result::Result<String, String> {
    let source = condition_expression(condition)?;
    Ok(format!(
        "(function(){{ var r = ({source}); \
         if (!r || typeof r.holds !== 'boolean') throw new Error('INVALID_WAIT_PREDICATE'); \
         return r.holds !== {}; }})()",
        condition.absent
    ))
}

fn normalize_native_wait_response(
    mut response: greppy_web_client::Response,
    timeout: u64,
    waited_ms: u64,
) -> std::result::Result<greppy_web_client::Response, ErrorObject> {
    if let Some(error) = response.error.as_mut() {
        if error.code == "TIMEOUT" {
            // Keep the CLI's existing wait-timeout exit code and fields while
            // retaining the runtime's typed error, metrics and recovery text.
            error.exit_code = EXIT_WAIT_TIMEOUT;
            let result = response.result.get_or_insert_with(|| json!({}));
            if let Some(result) = result.as_object_mut() {
                result.insert("held".into(), json!(false));
                result.insert("timeout_ms".into(), json!(timeout));
                result.insert("waited_ms".into(), json!(waited_ms));
                result.entry("detail").or_insert(json!(null));
                result.insert("wait_backend".into(), json!("native_v1"));
            }
        }
        // Other errors are never inverted or used to trigger another backend.
        return Ok(response);
    }
    if response.status != "ok"
        || response
            .result
            .as_ref()
            .and_then(|r| r.get("held"))
            .and_then(serde_json::Value::as_bool)
            != Some(true)
    {
        return Err(ErrorObject::new(
            "INVALID_WAIT_RESULT",
            "native wait returned an invalid reply; expected status=ok and held=true",
            response.request_id.clone(),
            EXIT_WEB_ENGINE,
            "inspect the runtime response contract; no condition was confirmed",
        ));
    }
    let result = response
        .result
        .as_mut()
        .and_then(serde_json::Value::as_object_mut)
        .expect("a held field requires an object");
    result.entry("detail").or_insert(json!(null));
    result.entry("waited_ms").or_insert(json!(waited_ms));
    result.insert("wait_backend".into(), json!("native_v1"));
    Ok(response)
}

fn wait_native(root: Option<&str>, condition: Condition, timeout: u64) -> Result<i32> {
    let source = match native_condition_source(&condition) {
        Ok(source) => source,
        Err(message) => {
            return emit_error(condition.json, invalid(&format!("web wait: {message}")))
        }
    };
    if Instant::now()
        .checked_add(Duration::from_millis(timeout.saturating_add(5_000)))
        .is_none()
    {
        return emit_error(
            condition.json,
            invalid("web wait: timeout exceeds the supported monotonic clock range"),
        );
    }
    let session = match resolve_session(root, condition.session.clone()) {
        Ok(session) => session,
        Err(error) => return emit_error(condition.json, error),
    };
    let mut payload = json!({"session_id": session, "source": source, "timeout_ms": timeout});
    if let Err(error) = bind_condition_payload(&condition, &mut payload) {
        return emit_error(condition.json, error);
    }
    if let Some(tab) = resolve_tab(root, condition.tab.clone()) {
        payload["tab_id"] = json!(tab);
    }
    let started = Instant::now();
    match rpc_response(root, "web.wait", payload, Some(session)).and_then(|response| {
        normalize_native_wait_response(
            response,
            timeout,
            started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        )
    }) {
        Ok(response) => emit_response(condition.json, response),
        Err(error) => emit_error(condition.json, error),
    }
}

/// `wait --timeout 3000` is a pause, `wait` alone lasts until the page is quiet.
fn or_any_change(mut condition: Condition, timeout: Option<u64>) -> Condition {
    let given = [&condition.query, &condition.url, &condition.title];
    if !condition.absent && given.iter().all(|given| given.is_none()) {
        condition.query = Some(match timeout {
            Some(time) => format!("{time}ms"),
            None => "networkidle".into(),
        });
    }
    condition
}

/// `wait 5s` and `wait 500ms` mean a pause, not a text to look for.
fn pause(condition: &Condition) -> Option<Duration> {
    if condition.url.is_some() || condition.title.is_some() || condition.absent {
        return None;
    }
    let query = condition.query.as_deref()?.trim();
    // `time:3000`, which is no selector either. `time=3000` asks for a query of
    // the unknown kind `time`, and is told so.
    let named = ["timeout:", "time:"]
        .iter()
        .find_map(|word| query.strip_prefix(word));
    let query = named.unwrap_or(query);
    let digits = query.find(|c: char| !c.is_ascii_digit());
    let (number, unit) = query.split_at(digits.unwrap_or(query.len()));
    // A bare `2024` is a text on the page. After `time:` it is a duration, and
    // nobody means `3000` seconds or `5` milliseconds.
    let unit = match unit {
        "" if named.is_none() => return None,
        "" if number.len() < 3 => "s",
        "" => "ms",
        unit => unit,
    };
    let number = number.parse::<u64>().ok()?;
    let pause = match unit {
        "s" => Duration::from_secs(number),
        "ms" => Duration::from_millis(number),
        _ => return None,
    };
    Some(pause.min(Duration::from_secs(30)))
}

fn wait(root: Option<&str>, condition: Condition, timeout: u64, interval: u64) -> Result<i32> {
    if let Some(pause) = pause(&condition) {
        std::thread::sleep(pause);
        return ok_envelope(
            condition.json,
            "web.wait",
            json!({ "held": true, "waited_ms": pause.as_millis() as u64 }),
            0,
        );
    }
    if is_load_state(&condition) {
        return wait_until_quiet(root, condition, timeout);
    }
    let source = match condition_expression(&condition) {
        Ok(source) => source,
        Err(message) => {
            return emit_error(condition.json, invalid(&format!("web wait: {message}")));
        }
    };
    let deadline = Instant::now() + Duration::from_millis(timeout);
    let started = Instant::now();
    let mut last_detail = json!(null);
    // An element that says just this comes first; a page that has the words
    // elsewhere has them after ten seconds as well.
    let within = words_within(&condition);
    let mut look_within = started + Duration::from_millis(1_500);
    loop {
        match evaluate_condition(root, &condition, &source) {
            Err(error) => return emit_error(condition.json, error),
            Ok((holds, detail)) => {
                last_detail = detail;
                if holds != condition.absent {
                    let mut result = json!({
                        "held": true,
                        "waited_ms": started.elapsed().as_millis() as u64,
                        "detail": last_detail,
                    });
                    let within = || says_within(root, &condition);
                    if let (_, Some(note)) = verdict(condition.absent, holds, within) {
                        result["note"] = json!(note);
                    }
                    return ok_envelope(condition.json, "web.wait", result, 0);
                }
            }
        }
        if let Some(query) = within.as_ref().filter(|_| Instant::now() >= look_within) {
            if query_holds(root, &condition, query.clone()) {
                let result = json!({
                    "held": true,
                    "waited_ms": started.elapsed().as_millis() as u64,
                    "note": WITHIN,
                });
                return ok_envelope(condition.json, "web.wait", result, 0);
            }
            look_within = Instant::now() + Duration::from_secs(1);
        }
        if Instant::now() >= deadline {
            let mut result = json!({
                "held": false,
                "waited_ms": started.elapsed().as_millis() as u64,
                "timeout_ms": timeout,
                "detail": last_detail,
            });
            if let Some(hint) = part_match_hint(root, &condition) {
                result["hint"] = json!(hint);
            }
            return ok_envelope(condition.json, "web.wait", result, EXIT_WAIT_TIMEOUT);
        }
        std::thread::sleep(Duration::from_millis(interval.max(10)));
    }
}

fn assert_once(root: Option<&str>, condition: Condition) -> Result<i32> {
    let source = match condition_expression(&condition) {
        Ok(source) => source,
        Err(message) => {
            return emit_error(condition.json, invalid(&format!("web assert: {message}")));
        }
    };
    match evaluate_condition(root, &condition, &source) {
        Err(error) => emit_error(condition.json, error),
        Ok((holds, detail)) => {
            let within = || says_within(root, &condition);
            let (satisfied, note) = verdict(condition.absent, holds, within);
            let mut result = json!({
                "held": satisfied,
                "expected_absent": condition.absent,
                "detail": detail,
            });
            if let Some(note) = note {
                result["note"] = json!(note);
            }
            if !satisfied {
                if let Some(hint) = part_match_hint(root, &condition) {
                    result["hint"] = json!(hint);
                }
            }
            let code = if satisfied { 0 } else { EXIT_ASSERT_FAILED };
            ok_envelope(condition.json, "web.assert", result, code)
        }
    }
}

/// Emit the condition verdict. An unmet condition has error status and a
/// nonzero exit code even though the evaluation itself was well formed.
fn ok_envelope(
    json_out: bool,
    operation: &str,
    result: serde_json::Value,
    code: i32,
) -> Result<i32> {
    emit_web(
        json_out,
        &json!({
            "schema": "greppy.web-runtime.v1",
            "status": if code == 0 { "ok" } else { "error" },
            "operation": operation,
            "result": result,
        }),
    )?;
    Ok(code)
}
