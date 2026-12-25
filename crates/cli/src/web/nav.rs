//! Navigation verbs: goto, back, forward, reload, open.

use super::common::*;
use clap::Subcommand;
use greppy_core::error::Result;
use serde_json::json;

// Compile the native URL policy directly: bootstrap must not invent a second,
// weaker definition of which explicit origins grant local-project access.
#[allow(dead_code)]
#[path = "../../../web-runtime/runtime/src/policy.rs"]
mod bootstrap_policy;
use bootstrap_policy::{decide_url, NetworkProfile, UrlDecision};

pub(super) fn standalone_profile(spawn: &SupervisorSpawn, read_url: Option<&str>) -> &'static str {
    let needs_project = read_url
        .into_iter()
        .chain(spawn.fixture_url.as_deref())
        .chain(spawn.search_endpoint.as_deref())
        .any(|url| {
            matches!(
                decide_url(NetworkProfile::Research, url),
                UrlDecision::Deny { .. }
            ) && matches!(decide_url(NetworkProfile::Project, url), UrlDecision::Allow)
        });
    if needs_project {
        "project"
    } else {
        "research"
    }
}

#[cfg(test)]
mod bootstrap_tests {
    use super::*;

    #[test]
    fn standalone_public_origins_keep_research() {
        for url in [
            "https://example.com/",
            "data:text/html,hello",
            "http://10.0.0.1/",
            "http://169.254.169.254/",
            "http://metadata.google.internal/",
            "file:///tmp/file",
        ] {
            let spawn = SupervisorSpawn {
                fixture_url: Some(url.into()),
                search_endpoint: Some(url.into()),
            };
            assert_eq!(standalone_profile(&spawn, Some(url)), "research", "{url}");
        }
        assert_eq!(
            standalone_profile(&SupervisorSpawn::default(), None),
            "research"
        );
    }

    #[test]
    fn only_explicit_loopback_origins_grant_project() {
        for url in [
            "http://localhost/x",
            "http://127.0.0.1/x",
            "http://127.0.0.2/x",
            "http://[::1]/x",
            "http://[::ffff:127.0.0.1]/x",
        ] {
            assert_eq!(
                standalone_profile(&SupervisorSpawn::default(), Some(url)),
                "project"
            );
            assert_eq!(
                standalone_profile(
                    &SupervisorSpawn {
                        fixture_url: Some(url.into()),
                        search_endpoint: None
                    },
                    None
                ),
                "project"
            );
            assert_eq!(
                standalone_profile(
                    &SupervisorSpawn {
                        fixture_url: None,
                        search_endpoint: Some(url.into())
                    },
                    None
                ),
                "project"
            );
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum NavCommand {
    /// Navigate the current tab to a URL.
    Goto {
        url: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        tab: Option<String>,
        /// A question about cookies over the page: refuse it, or keep it there.
        #[arg(long, value_parser = ["refuse", "keep"], default_value = "refuse")]
        cookies: String,
        #[arg(long)]
        json: bool,
    },
    /// Ensure a session+tab, then navigate (same engine path as goto).
    Open {
        url: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        tab: Option<String>,
        /// A question about cookies over the page: refuse it, or keep it there.
        #[arg(long, value_parser = ["refuse", "keep"], default_value = "refuse")]
        cookies: String,
        #[arg(long)]
        json: bool,
    },
    /// History back.
    Back {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        tab: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// History forward.
    Forward {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        tab: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Reload the current document.
    Reload {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        tab: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

pub(super) fn requests_json(command: &NavCommand) -> bool {
    match command {
        NavCommand::Goto { json, .. }
        | NavCommand::Open { json, .. }
        | NavCommand::Back { json, .. }
        | NavCommand::Forward { json, .. }
        | NavCommand::Reload { json, .. } => *json,
    }
}

pub(super) fn dispatch(command: NavCommand, root: Option<&str>) -> Result<i32> {
    match command {
        NavCommand::Goto {
            url,
            session,
            tab,
            cookies,
            json,
        } => goto_url(root, url, session, tab, &cookies, json, false),
        NavCommand::Open {
            url,
            session,
            tab,
            cookies,
            json,
        } => goto_url(root, url, session, tab, &cookies, json, true),
        NavCommand::Back { session, tab, json } => history(root, session, tab, json, "web.back"),
        NavCommand::Forward { session, tab, json } => {
            history(root, session, tab, json, "web.forward")
        }
        NavCommand::Reload { session, tab, json } => {
            history(root, session, tab, json, "web.reload")
        }
    }
}

fn goto_url(
    root: Option<&str>,
    url: String,
    session: Option<String>,
    tab: Option<String>,
    cookies: &str,
    json: bool,
    create: bool,
) -> Result<i32> {
    if url.trim().is_empty() {
        return emit_error(json, invalid("web goto requires a URL"));
    }
    let named = names_session(&session);
    let session = match resolve_or_create_session(root, session, json, create) {
        Ok(session) => session,
        Err(code) => return Ok(code),
    };
    let tab = resolve_tab(root, tab);
    let mut payload = json!({ "session_id": session, "url": url });
    if let Some(tab) = &tab {
        payload["tab_id"] = json!(tab);
    }
    if cookies == "keep" {
        payload["cookies"] = json!(cookies);
    }
    // A remembered session may belong to a runtime that is gone. `open` is the
    // command that must recover from that, so try once, and if the runtime
    // says the session is unknown, forget it and open a fresh one. Without
    // this a single stale entry paralyses the whole CLI until someone deletes
    // the file by hand -- and nothing tells them that is the cure.
    let response = rpc_response(root, "web.goto", payload.clone(), Some(session.clone()));
    let (session, response) = match response {
        Ok(ref answer)
            if create
                && answer.error.as_ref().is_some_and(|error| {
                    ended_session_is_replaceable(root, &session, named, error)
                }) =>
        {
            let spawn = SupervisorSpawn::default();
            let fresh = match replace_ended_session(root, &session, json, &spawn, "project") {
                Ok(fresh) => fresh,
                Err(code) => return Ok(code),
            };
            payload["session_id"] = json!(fresh);
            (
                fresh.clone(),
                rpc_response(root, "web.goto", payload, Some(fresh)),
            )
        }
        other => (session, other),
    };
    let code = match response {
        Ok(response) => emit_response(json, response)?,
        Err(error) => emit_error(json, error)?,
    };
    if code == 0 {
        let _ = write_current_scope(root, &session, tab.as_deref());
    }
    Ok(code)
}

fn history(
    root: Option<&str>,
    session: Option<String>,
    tab: Option<String>,
    json: bool,
    operation: &str,
) -> Result<i32> {
    let session = match resolve_session(root, session) {
        Ok(session) => session,
        Err(error) => return emit_error(json, error),
    };
    let tab = resolve_tab(root, tab);
    let mut payload = json!({ "session_id": session });
    if let Some(tab) = tab {
        payload["tab_id"] = json!(tab);
    }
    rpc(root, json, operation, payload, Some(session))
}

pub(super) fn resolve_or_create_session(
    root: Option<&str>,
    session: Option<String>,
    json: bool,
    create: bool,
) -> std::result::Result<String, i32> {
    resolve_or_create_session_with_spawn(
        root,
        session,
        json,
        create,
        &SupervisorSpawn::default(),
        "project",
    )
}

pub(super) fn resolve_or_create_session_with_spawn(
    root: Option<&str>,
    session: Option<String>,
    json: bool,
    create: bool,
    spawn: &SupervisorSpawn,
    profile: &str,
) -> std::result::Result<String, i32> {
    match resolve_session(root, session) {
        Ok(session) => Ok(session),
        Err(_) if create => create_session(root, json, spawn, profile),
        Err(error) => {
            let code = emit_error(json, error).unwrap_or(EXIT_WEB_INVALID);
            Err(code)
        }
    }
}

/// The session that takes the place of one that has ended: the one another
/// command has opened meanwhile, or a new one.
pub(super) fn replace_ended_session(
    root: Option<&str>,
    ended: &str,
    json: bool,
    spawn: &SupervisorSpawn,
    profile: &str,
) -> std::result::Result<String, i32> {
    forget_current_session(root, ended);
    remove_session_route(root, ended);
    match read_current_scope(root).session {
        Some(session) if session != ended => Ok(session),
        _ => create_session(root, json, spawn, profile),
    }
}

pub(super) fn create_session(
    root: Option<&str>,
    json: bool,
    spawn: &SupervisorSpawn,
    profile: &str,
) -> std::result::Result<String, i32> {
    let response = supervisor_for_session(root, spawn, None).and_then(|ctx| {
        rpc_on_response(
            &ctx,
            "web.session.create",
            json!({ "profile": profile }),
            None,
        )
    });
    match response {
        Err(error) => {
            let code = emit_error(json, error).unwrap_or(EXIT_WEB_UNAVAILABLE);
            Err(code)
        }
        Ok(response) if response.status != "ok" => {
            let code = emit_response(json, response).unwrap_or(EXIT_WEB_SESSION);
            Err(code)
        }
        Ok(response) => {
            let Some(session) = response
                .result
                .as_ref()
                .and_then(|value| value.get("session_id"))
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
            else {
                let code = emit_error(json, invalid("web.session.create returned no session_id"))
                    .unwrap_or(EXIT_WEB_SESSION);
                return Err(code);
            };
            if let Err(error) = write_current_scope(root, &session, None) {
                let code = emit_error(json, error).unwrap_or(EXIT_WEB_INVALID);
                return Err(code);
            }
            Ok(session)
        }
    }
}
