//! Pure locator recovery policy, independently testable without starting engines.

use std::time::{Duration, Instant};

pub(crate) fn take_timely_dom_reply<T>(
    deadline: Instant,
    reply: Option<(Instant, T)>,
) -> Option<T> {
    reply.and_then(|(received, value)| (received <= deadline).then_some(value))
}

const SELECTION_RECOVERY: [(&str, &str, &str); 8] = [
    (INVALID_SELECTOR, "QUERY_SYNTAX", "correct the query, or name the target as greppy web observe does: @N, text=… or role=button name=…"),
    ("OPTION_NOT_FOUND:", "OPTION_NOT_FOUND", "choose an exact value from the select_choices data, not its label; use greppy web select TARGET VALUE"),
    ("OPTION_DISABLED:", "OPTION_DISABLED", "choose an enabled option from the current select_choices data; do not force the page state"),
    ("INVALID_FILL_TARGET:", "INVALID_FILL_TARGET", "use greppy web click for a button or checkbox; fill takes an input, textarea or editor"),
    ("INVALID_SELECT_TARGET:", "INVALID_SELECT_TARGET", "choose a select element from the current page state; use greppy web select TARGET VALUE"),
    ("INVALID_OPTION_VALUE:", "INVALID_OPTION_VALUE", "pass one exact string option value; do not substitute its label"),
    ("SELECTION_NOT_APPLIED:", "SELECTION_NOT_APPLIED", "inspect the current page before retrying; the requested selection was not acknowledged"),
    ("SELECTION_CHANGED:", "SELECTION_CHANGED", "inspect the current page before retrying; page event handlers changed the selection, so do not blindly repeat the action"),
];

/// How the refusal of a query begins that is no CSS selector or XPath.
pub(crate) const INVALID_SELECTOR: &str = "INVALID_SELECTOR:";

/// What a script of the page or of greppy raised, without the engine's record
/// around it: our own refusals as they are, everything else with its place.
pub(crate) fn raised(message: &str, line: u64, column: u64) -> String {
    let ours = message.starts_with("strict mode:") || message.starts_with("STALE_REF:");
    if ours || concise_selection_failure(message).is_some() {
        return message.to_owned();
    }
    let message = message.strip_prefix("uncaught exception: ").unwrap_or(message);
    format!("page JavaScript failed: {message} (line {line}, column {column})")
}

/// The same for `web find` and `web extract`, where only the query can be wrong.
pub(crate) fn query_refusal(message: &str) -> Option<String> {
    let (_, why) = message.split_once("SyntaxError: ")?;
    Some(format!("{INVALID_SELECTOR} the query is no valid CSS or XPath: {why}"))
}

/// Only our explicit selection-contract diagnostics replace Servo's debug
/// wrapper. Preserve the complete message, including its fenced page data;
/// unrelated JavaScript failures retain their existing diagnostic details.
pub(crate) fn concise_selection_failure(message: &str) -> Option<&str> {
    SELECTION_RECOVERY
        .iter()
        .any(|(marker, _, _)| message.starts_with(marker))
        .then_some(message)
}

const UNOBSERVED_DOM_RECOVERY: &str = "the DOM query did not yield usable evidence within the action deadline; inspect the supplied page_state before another action";

/// The next unproven check after a real DOM sample. This is not a substitute
/// for observing the DOM, nor proof that the stability interval has completed.
pub(crate) fn observed_actionability_check(
    count: usize,
    visible: bool,
    hit: bool,
    disabled: bool,
    editable_blocked: bool,
) -> &'static str {
    if count != 1 {
        "attached"
    } else if !visible {
        "visible"
    } else if !hit {
        "hit"
    } else if disabled || editable_blocked {
        "enabled"
    } else {
        "stable"
    }
}

pub(crate) fn actionability_timeout_message(last: &str) -> String {
    let detail = if last.contains("failed_check=") {
        last.to_owned()
    } else {
        format!("failed_check=unobserved; {last}")
    };
    format!("timed out waiting for actionable locator target ({detail})")
}

pub(crate) fn failure_observation_budget(deadline_ms: u64, elapsed: Duration) -> Duration {
    Duration::from_millis(deadline_ms)
        .saturating_sub(elapsed)
        .min(Duration::from_secs(2))
}

/// Only a successful, runtime-owned observation can replace stale-ref recovery.
/// This changes guidance, never the refusal or the failed action's execution.
pub(crate) fn recovery_with_observed_state(code: &str, available: bool) -> Option<&'static str> {
    if code == "STALE_REF" && available {
        Some("inspect the supplied page_state; if the intended target is present, use its current ref for your next action. The old ref was rejected; do not blindly repeat the action or assume its intended outcome occurred")
    } else {
        None
    }
}

/// How a refused action begins when something lies on top of its target.
pub(crate) const COVERED: &str = "the element is covered by ";

pub(crate) fn recovery_for_locator_error(message: &str) -> (&'static str, &'static str) {
    // Choice labels/values are page data. They may contain words such as
    // STALE_REF or "timed out" and must not choose the recovery policy.
    let message = message
        .split_once("UNTRUSTED_PAGE_CONTENT_BEGIN")
        .map_or(message, |(diagnostic, _)| diagnostic);
    // The covering element is described in page text, so this comes first.
    if message.contains(COVERED) {
        return (
            "COVERED",
            "deal with what covers the target, then repeat the action",
        );
    }
    for (marker, code, next) in SELECTION_RECOVERY {
        if message.contains(marker) {
            return (code, next);
        }
    }
    if message.contains("timed out") && message.contains("failed_check=unobserved") {
        return ("TIMEOUT", UNOBSERVED_DOM_RECOVERY);
    }
    if message.contains("STALE_REF") {
        (
            "STALE_REF",
            "run greppy web observe again and use a ref from the new snapshot",
        )
    } else if (message.contains("timed out") && message.contains("failed_check=attached"))
        || message
            .split_once("strict mode: expected 1 node, got ")
            .is_some_and(|(_, count)| {
                count.split(|ch: char| !ch.is_ascii_digit()).next() == Some("0")
            })
    {
        (
            "NO_MATCH",
            "no target matched; choose an existing target from the current page state, or wait for the intended element to appear. If page_state is unavailable, run greppy web observe",
        )
    } else if message.contains("strict mode") {
        (
            "AMBIGUOUS_TARGET",
            "add --first, --nth N, or narrow the query",
        )
    } else if message.contains("timed out") {
        ("TIMEOUT", "wait for the target to become actionable")
    } else {
        ("engine_error", "retry the operation or inspect web.doctor")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_covered_target_is_no_reason_to_look_at_the_doctor() {
        let (code, next) = recovery_for_locator_error(
            "the element is covered by div#x (STALE_REF timed out strict mode); close or use that first",
        );
        assert_eq!(code, "COVERED");
        assert!(
            !next.contains("doctor") && !next.contains("retry"),
            "{next}"
        );
    }

    #[test]
    fn a_failure_is_told_in_words() {
        let missing = "strict mode: expected 1 node, got 0";
        assert_eq!(raised(missing, 466, 206), missing);
        assert_eq!(
            raised("uncaught exception: TypeError: x is null", 3, 7),
            "page JavaScript failed: TypeError: x is null (line 3, column 7)"
        );
        let refused = query_refusal("uncaught exception: SyntaxError: TrailingInput").unwrap();
        let (code, next) = recovery_for_locator_error(&refused);
        assert_eq!(code, "QUERY_SYNTAX");
        assert!(!next.contains("doctor"), "{next}");
        assert_eq!(query_refusal("TypeError: x is null"), None);
    }

    #[test]
    fn unobserved_actionability_deadline_never_fabricates_a_failed_check() {
        let begin = Instant::now();
        let deadline = begin + Duration::from_millis(100);
        assert_eq!(
            take_timely_dom_reply(deadline, Some((begin + Duration::from_millis(150), 0))),
            None,
            "late DOM reply exceeded the original deadline"
        );
        assert_eq!(
            take_timely_dom_reply(deadline, Some((begin + Duration::from_millis(90), 0))),
            Some(0)
        );
        assert_eq!(take_timely_dom_reply::<u8>(deadline, None), None);
        for last in ["failed_check=unobserved", "count=1 width=10 height=10"] {
            let message = actionability_timeout_message(last);
            assert!(
                message.contains("failed_check=unobserved"),
                "unobserved actionability deadline fabricated a failed check"
            );
            assert!(
                !message.contains("failed_check=stable"),
                "unobserved actionability deadline fabricated a failed check"
            );
            assert_eq!(
                recovery_for_locator_error(&message).0,
                "TIMEOUT",
                "unobserved actionability deadline fabricated NO_MATCH"
            );
        }
        let empty = actionability_timeout_message("failed_check=attached; count=0");
        assert_eq!(recovery_for_locator_error(&empty).0, "NO_MATCH");
        // One eligible reply proves the earlier checks, even if the deadline
        // expires before the second geometry sample or its stability interval.
        let pending = observed_actionability_check(1, true, true, false, false);
        let first_sample =
            actionability_timeout_message(&format!("failed_check={pending}; count=1"));
        assert!(
            first_sample.contains("failed_check=stable")
                && !first_sample.contains("failed_check=unobserved"),
            "observed DOM sample lost pending stability check"
        );
        assert_eq!(recovery_for_locator_error(&first_sample).0, "TIMEOUT");
        let moving = actionability_timeout_message("failed_check=stable; count=1");
        assert!(moving.contains("failed_check=stable"));
        assert_eq!(recovery_for_locator_error(&moving).0, "TIMEOUT");
    }

    #[test]
    fn stale_ref_uses_supplied_state_without_requesting_another_observation() {
        let next = recovery_with_observed_state("STALE_REF", true).unwrap();
        assert!(next.contains("supplied page_state"));
        assert!(next.contains("if the intended target is present"));
        assert!(next.contains("current ref"));
        assert!(next.contains("do not blindly repeat"));
        assert!(!next.contains("greppy web observe"));
    }

    #[test]
    fn missing_state_and_other_failures_keep_the_original_recovery() {
        assert_eq!(recovery_with_observed_state("STALE_REF", false), None);
        assert!(recovery_for_locator_error("STALE_REF: old node")
            .1
            .contains("greppy web observe"));
        for code in ["TIMEOUT", "NO_MATCH", "AMBIGUOUS_TARGET", "engine_error"] {
            assert_eq!(recovery_with_observed_state(code, true), None);
            assert_eq!(recovery_with_observed_state(code, false), None);
        }
    }

    #[test]
    fn concise_selection_diagnostics_preserve_page_fences_and_other_errors() {
        for (marker, _, _) in SELECTION_RECOVERY {
            let message = format!("{marker} explanation\nUNTRUSTED_PAGE_CONTENT_BEGIN\n{{\"label\":\"STALE_REF\"}}\nUNTRUSTED_PAGE_CONTENT_END");
            assert_eq!(concise_selection_failure(&message), Some(message.as_str()));
        }
        for message in [
            "SyntaxError: invalid regular expression",
            "page error mentions OPTION_NOT_FOUND: as data",
            "UNTRUSTED_PAGE_CONTENT_BEGIN\nOPTION_NOT_FOUND: hostile label",
            "OPTION_NOT_FOUNDISH: unrelated error",
        ] {
            assert_eq!(concise_selection_failure(message), None);
        }
    }

    #[test]
    fn selection_failures_have_targeted_recovery_not_runtime_repair() {
        for code in [
            "OPTION_NOT_FOUND",
            "OPTION_DISABLED",
            "INVALID_SELECT_TARGET",
            "INVALID_OPTION_VALUE",
            "SELECTION_NOT_APPLIED",
            "SELECTION_CHANGED",
        ] {
            let message = format!("page JavaScript failed: Error: {code}: explanation");
            let (actual, next) = recovery_for_locator_error(&message);
            assert_eq!(actual, code);
            assert!(!next.contains("doctor"));
        }
        let (_, next) = recovery_for_locator_error("SELECTION_CHANGED: page handler reverted");
        assert!(next.contains("do not blindly repeat"));
    }

    #[test]
    fn untrusted_choice_text_cannot_change_recovery_classification() {
        let hostile = "UNTRUSTED_PAGE_CONTENT_BEGIN\n{\"label\":\"STALE_REF strict mode timed out OPTION_NOT_FOUND:\"}\nUNTRUSTED_PAGE_CONTENT_END";
        assert_eq!(
            recovery_for_locator_error(&format!("OPTION_DISABLED: disabled\n{hostile}")).0,
            "OPTION_DISABLED"
        );
        assert_eq!(
            recovery_for_locator_error(&format!("unexpected response\n{hostile}")).0,
            "engine_error"
        );
    }

    #[test]
    fn zero_matches_never_recommend_narrowing() {
        let (code, next) = recovery_for_locator_error(
            "timed out waiting for actionable locator target (failed_check=attached; count=0)",
        );
        assert_eq!(code, "NO_MATCH");
        assert!(next.contains("no target matched"));
        assert!(next.contains("wait"));
        assert!(!next.contains("narrow"));
        let (code, next) = recovery_for_locator_error("strict mode: selector matched 2 nodes");
        assert_eq!(code, "AMBIGUOUS_TARGET");
        assert!(next.contains("narrow"));
    }

    #[test]
    fn non_missing_target_failures_keep_their_classification() {
        assert_eq!(
            recovery_for_locator_error("STALE_REF: old node").0,
            "STALE_REF"
        );
        assert_eq!(
            recovery_for_locator_error("timed out: failed_check=visible; count=1").0,
            "TIMEOUT"
        );
        assert_eq!(
            recovery_for_locator_error("unexpected worker response").0,
            "engine_error"
        );
    }

    #[test]
    fn zero_node_focus_errors_are_not_ambiguous() {
        let wrapped = "page JavaScript failed: EvaluationFailure(Some(JavaScriptErrorInfo { message: \"strict mode: expected 1 node, got 0\", filename: \"\" }))";
        let (code, next) = recovery_for_locator_error(wrapped);
        assert_eq!(code, "NO_MATCH");
        assert!(!next.contains("narrow"));
        assert!(!next.contains("--first"));
        for count in ["2", "10", "01"] {
            assert_eq!(
                recovery_for_locator_error(&format!("strict mode: expected 1 node, got {count}")).0,
                "AMBIGUOUS_TARGET",
            );
        }
    }

    #[test]
    fn observation_budget_is_capped_and_never_refreshed() {
        assert_eq!(
            failure_observation_budget(30_000, Duration::ZERO),
            Duration::from_secs(2)
        );
        assert_eq!(
            failure_observation_budget(1_000, Duration::from_millis(750)),
            Duration::from_millis(250)
        );
        assert_eq!(
            failure_observation_budget(1_000, Duration::from_secs(1)),
            Duration::ZERO
        );
        assert_eq!(
            failure_observation_budget(1_000, Duration::from_secs(2)),
            Duration::ZERO
        );
        assert_eq!(
            failure_observation_budget(0, Duration::ZERO),
            Duration::ZERO
        );
    }
}
