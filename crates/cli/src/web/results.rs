//! Result and artifact web verbs already shipped.

use super::common::*;
use clap::Subcommand;
use greppy_core::error::Result;
use greppy_web_client::{ErrorObject, Response};
use serde_json::{json, Value};
use std::path::Path;

// Keep URL arguments in a separate derive so the large results parser does not
// add every Read argument temporary to its debug-build stack frame.
#[derive(Debug, clap::Args)]
pub struct ReadArgs {
    #[arg(value_name = "URL", conflicts_with = "url")]
    pub(super) positional_url: Option<String>,
    #[arg(long)]
    pub(super) url: Option<String>,
    #[arg(long)]
    pub(super) query: Option<String>,
    #[arg(long)]
    pub(super) session: Option<String>,
    #[arg(long = "fixture-url")]
    pub(super) fixture_url: Option<String>,
    #[arg(long = "search-endpoint")]
    pub(super) search_endpoint: Option<String>,
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Debug, Subcommand)]
pub enum ResultsCommand {
    /// Run an unchanged Playwright script in a session.
    Run {
        /// Choose whether the script owns a new browser or uses the active session page.
        #[arg(long, value_enum, default_value_t = RunMode::Standalone)]
        mode: RunMode,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        script_file: Option<String>,
        #[arg(long)]
        script_stdin: bool,
        #[arg(long)]
        timeout: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// Return a compact observation of the current page.
    Observe {
        /// Restrict observation to visible regions matched by this node query.
        #[arg(value_name = "QUERY")]
        query: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        tab: Option<String>,
        #[arg(long)]
        format: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Capture a screenshot into an artifact path.
    Screenshot {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        output: Option<String>,
        /// Wait for Servo's complete-render readiness before capturing.
        #[arg(long)]
        render_complete: bool,
        #[arg(long)]
        json: bool,
    },
    /// Search the public web through the runtime.
    Search {
        #[arg(value_name = "QUERY", conflicts_with = "query")]
        positional_query: Option<String>,
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        domain: Option<String>,
        /// Cap search hits. Distinct from the global `--limit` (usize).
        #[arg(long = "result-limit")]
        result_limit: Option<u32>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long = "fixture-url")]
        fixture_url: Option<String>,
        #[arg(long = "search-endpoint")]
        search_endpoint: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Read one URL through the runtime.
    Read(ReadArgs),
    /// Bounded research over the runtime.
    Research {
        #[arg(value_name = "QUERY", conflicts_with = "query")]
        positional_query: Option<String>,
        #[arg(long)]
        query: Option<String>,
        #[arg(long = "max-sources")]
        max_sources: Option<u32>,
        #[arg(long)]
        depth: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long = "fixture-url")]
        fixture_url: Option<String>,
        #[arg(long = "search-endpoint")]
        search_endpoint: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List artifacts for a session.
    Artifacts {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Cancel a specific in-flight web.run by request id.
    Cancel {
        #[arg(long)]
        session: String,
        #[arg(long = "target-request-id")]
        target_request_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Heartbeat a busy session so its idle timer stays fresh.
    Heartbeat {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        seq: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// Artifacts produced by a session (`artifact list` is the prompt verb).
    Artifact {
        #[command(subcommand)]
        command: ArtifactCommand,
    },
    /// Continue a truncated result.
    Result {
        #[command(subcommand)]
        command: ResultCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum ArtifactCommand {
    /// List artifacts for a session.
    List {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show one artifact's metadata. ID is the sha256 digest (or a unique prefix).
    Show {
        id: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Print the filesystem path of an artifact object.
    Path {
        id: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Write raw artifact bytes to FILE. Cannot be combined with --json.
    Export {
        id: String,
        #[arg(long = "to")]
        to: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum ResultCommand {
    /// Fetch the rest of a truncated result.
    Next {
        cursor: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

pub(super) fn requests_json(command: &ResultsCommand) -> bool {
    match command {
        ResultsCommand::Run { json, .. }
        | ResultsCommand::Observe { json, .. }
        | ResultsCommand::Screenshot { json, .. }
        | ResultsCommand::Search { json, .. }
        | ResultsCommand::Research { json, .. }
        | ResultsCommand::Artifacts { json, .. }
        | ResultsCommand::Cancel { json, .. }
        | ResultsCommand::Heartbeat { json, .. } => *json,
        ResultsCommand::Read(args) => args.json,
        ResultsCommand::Artifact { command } => match command {
            ArtifactCommand::List { json, .. }
            | ArtifactCommand::Show { json, .. }
            | ArtifactCommand::Path { json, .. }
            | ArtifactCommand::Export { json, .. } => *json,
        },
        ResultsCommand::Result { command } => match command {
            ResultCommand::Next { json, .. } => *json,
        },
    }
}

/// Run one page request. The remembered session may have ended meanwhile;
/// nobody asked for that one in particular, so a new one takes its place.
fn rpc_in_live_session(
    root: Option<&str>,
    json_out: bool,
    operation: &str,
    mut payload: Value,
    (session, named): (String, bool),
    spawn: &SupervisorSpawn,
    profile: &str,
) -> Result<i32> {
    let send = |payload: Value, session: &str| {
        rpc_response_with_spawn(root, operation, payload, Some(session.to_owned()), spawn)
    };
    let mut session = session;
    let mut response = send(payload.clone(), &session);
    let ended = response
        .as_ref()
        .map_or_else(Some, |answer| answer.error.as_ref())
        .is_some_and(|error| ended_session_is_replaceable(root, &session, named, error));
    if ended {
        session = match super::nav::replace_ended_session(root, &session, json_out, spawn, profile)
        {
            Ok(fresh) => fresh,
            Err(code) => return Ok(code),
        };
        payload["session_id"] = json!(session);
        response = send(payload, &session);
    }
    let code = match response {
        Ok(response) => emit_response(json_out, with_whole_text(root, json_out, response))?,
        Err(error) => emit_error(json_out, error)?,
    };
    if code == 0 {
        let _ = write_current_scope(root, &session, None);
    }
    Ok(code)
}

/// Above this a page is a file to work with, not a text to turn pages in.
const PAGED_TEXT_BYTES: u64 = 2 * 1024 * 1024;
/// Above this the export stays named beside the next page.
const EXPORT_NAMED_ABOVE: usize = 64 * 1024;

/// A long page comes shortened, with the whole text saved beside it. A reader
/// turns its pages like those of any other long answer, so put the whole text
/// back in; the view cuts it and names the command for the next page.
pub(super) fn with_whole_text(
    root: Option<&str>,
    json_out: bool,
    mut response: Response,
) -> Response {
    if json_out || !super::view::enabled() || super::chain_output::machine_active() {
        return response;
    }
    let whole = response.result.as_ref().and_then(|result| {
        let source = result.get("source")?;
        if source.get("text_truncated")? != true || source.get("full_text")? != "artifact" {
            return None;
        }
        let session = result.get("session_id")?.as_str()?;
        let saved = rpc_response(
            root,
            "web.artifact.path",
            json!({ "session_id": session, "id": source.get("digest")?.as_str()? }),
            Some(session.to_owned()),
        )
        .ok()?;
        let path = saved.result.as_ref()?.get("path")?.as_str()?.to_owned();
        let size = std::fs::metadata(&path).ok()?.len();
        (size <= PAGED_TEXT_BYTES)
            .then(|| std::fs::read_to_string(path).ok())
            .flatten()
    });
    // Without it the answer stays as it came: shortened, with the export named.
    if let (Some(text), Some(source)) = (
        whole,
        response
            .result
            .as_mut()
            .and_then(|result| result.get_mut("source")),
    ) {
        if text.len() <= EXPORT_NAMED_ABOVE {
            source["text_truncated"] = json!(false);
            source["full_text"] = json!("inline");
        }
        source["text"] = json!(text);
    }
    response
}

pub(super) fn dispatch(command: ResultsCommand, root: Option<&str>) -> Result<i32> {
    match command {
        ResultsCommand::Run {
            mode,
            session,
            script_file,
            script_stdin,
            timeout,
            json,
        } => run(
            root,
            session,
            script_file,
            script_stdin,
            timeout,
            mode,
            json,
        ),
        ResultsCommand::Observe {
            query,
            session,
            tab,
            format,
            json,
        } => {
            let query = match query {
                Some(query) => {
                    if let Err(error) = super::see::validate_query(&query) {
                        return emit_error(json, invalid(&error));
                    }
                    Some(super::see::normalize_node_query(&query))
                }
                None => None,
            };
            let session = match resolve_session(root, session) {
                Ok(session) => session,
                Err(error) => return emit_error(json, error),
            };
            let tab = resolve_tab(root, tab);
            let mut payload = json!({
                "session_id": session,
                "format": format.unwrap_or_else(|| "agent-tree".into()),
            });
            if let Some(tab) = tab {
                payload["tab_id"] = json!(tab);
            }
            if let Some(query) = query {
                payload["query"] = json!(query);
            }
            rpc(root, json, "web.observe", payload, Some(session))
        }
        ResultsCommand::Screenshot {
            session,
            output,
            render_complete,
            json,
        } => screenshot(root, session, output, render_complete, json),
        ResultsCommand::Search {
            positional_query,
            query,
            domain,
            result_limit,
            session,
            fixture_url,
            search_endpoint,
            json,
        } => {
            let Some(query) = query
                .or(positional_query)
                .filter(|query| !query.trim().is_empty())
            else {
                return emit_error(json, invalid("web search requires QUERY or --query QUERY"));
            };
            let spawn = SupervisorSpawn {
                fixture_url,
                search_endpoint,
            };
            let named = names_session(&session);
            let session = match super::nav::resolve_or_create_session_with_spawn(
                root,
                session,
                json,
                true,
                &spawn,
                super::nav::standalone_profile(&spawn, None),
            ) {
                Ok(session) => session,
                Err(code) => return Ok(code),
            };
            rpc_in_live_session(
                root,
                json,
                "web.search",
                json!({
                    "query": query,
                    "domain": domain,
                    "limit": result_limit,
                    "session_id": session
                }),
                (session, named),
                &spawn,
                super::nav::standalone_profile(&spawn, None),
            )
        }
        ResultsCommand::Read(ReadArgs {
            positional_url,
            url,
            query,
            session,
            fixture_url,
            search_endpoint,
            json,
        }) => {
            let Some(url) = url.or(positional_url).filter(|url| !url.is_empty()) else {
                // The page that is open, as it is shown now.
                let session = match resolve_session(root, session) {
                    Ok(session) => session,
                    Err(error) => return emit_error(json, error),
                };
                return rpc(
                    root,
                    json,
                    "web.read",
                    json!({ "query": query, "session_id": session }),
                    Some(session),
                );
            };
            let spawn = SupervisorSpawn {
                fixture_url,
                search_endpoint,
            };
            let named = names_session(&session);
            let session = match super::nav::resolve_or_create_session_with_spawn(
                root,
                session,
                json,
                true,
                &spawn,
                super::nav::standalone_profile(&spawn, Some(&url)),
            ) {
                Ok(session) => session,
                Err(code) => return Ok(code),
            };
            let profile = super::nav::standalone_profile(&spawn, Some(&url));
            rpc_in_live_session(
                root,
                json,
                "web.read",
                json!({ "url": url, "query": query, "session_id": session }),
                (session, named),
                &spawn,
                profile,
            )
        }
        ResultsCommand::Research {
            positional_query,
            query,
            max_sources,
            depth,
            session,
            fixture_url,
            search_endpoint,
            json,
        } => {
            let Some(query) = query
                .or(positional_query)
                .filter(|query| !query.trim().is_empty())
            else {
                return emit_error(
                    json,
                    invalid("web research requires QUERY or --query QUERY"),
                );
            };
            let spawn = SupervisorSpawn {
                fixture_url,
                search_endpoint,
            };
            let named = names_session(&session);
            let session = match super::nav::resolve_or_create_session_with_spawn(
                root,
                session,
                json,
                true,
                &spawn,
                super::nav::standalone_profile(&spawn, None),
            ) {
                Ok(session) => session,
                Err(code) => return Ok(code),
            };
            rpc_in_live_session(
                root,
                json,
                "web.research",
                json!({
                    "query": query,
                    "max_sources": max_sources,
                    "depth": depth,
                    "session_id": session
                }),
                (session, named),
                &spawn,
                super::nav::standalone_profile(&spawn, None),
            )
        }
        ResultsCommand::Artifacts { session, json } => {
            let session = match resolve_session(root, session) {
                Ok(session) => session,
                Err(error) => return emit_error(json, error),
            };
            rpc(
                root,
                json,
                "web.artifacts",
                json!({ "session_id": session }),
                Some(session),
            )
        }
        ResultsCommand::Cancel {
            session,
            target_request_id,
            json,
        } => rpc(
            root,
            json,
            "web.cancel",
            json!({
                "session_id": session,
                "target_request_id": target_request_id
            }),
            Some(session),
        ),
        ResultsCommand::Heartbeat { session, seq, json } => {
            let session = match resolve_session(root, session) {
                Ok(session) => session,
                Err(error) => return emit_error(json, error),
            };
            rpc(
                root,
                json,
                "web.heartbeat",
                json!({ "session_id": session, "seq": seq.unwrap_or(1) }),
                Some(session),
            )
        }
        ResultsCommand::Artifact { command } => match command {
            ArtifactCommand::List { session, json } => {
                let session = match resolve_session(root, session) {
                    Ok(session) => session,
                    Err(error) => return emit_error(json, error),
                };
                rpc(
                    root,
                    json,
                    "web.artifacts",
                    json!({ "session_id": session }),
                    Some(session),
                )
            }
            ArtifactCommand::Show { id, session, json } => {
                let session = match resolve_session(root, session) {
                    Ok(session) => session,
                    Err(error) => return emit_error(json, error),
                };
                if id.trim().is_empty() {
                    return emit_error(json, invalid("web artifact show requires an artifact id"));
                }
                rpc(
                    root,
                    json,
                    "web.artifact.show",
                    json!({ "session_id": session, "id": id }),
                    Some(session),
                )
            }
            ArtifactCommand::Path { id, session, json } => {
                let session = match resolve_session(root, session) {
                    Ok(session) => session,
                    Err(error) => return emit_error(json, error),
                };
                if id.trim().is_empty() {
                    return emit_error(json, invalid("web artifact path requires an artifact id"));
                }
                rpc(
                    root,
                    json,
                    "web.artifact.path",
                    json!({ "session_id": session, "id": id }),
                    Some(session),
                )
            }
            ArtifactCommand::Export {
                id,
                to,
                session,
                json,
            } => artifact_export(root, session, id, to, json),
        },
        ResultsCommand::Result { command } => match command {
            ResultCommand::Next {
                cursor,
                session,
                json,
            } => {
                if super::view::is_cursor(&cursor) {
                    return match super::view::resume(
                        &cursor,
                        session.as_deref(),
                        &super::view::cache_dir(),
                        json,
                    ) {
                        Ok(text) => {
                            // View pages already include their terminating newline. Printing one
                            // more byte can exceed the renderer's exact 8 KiB output contract.
                            print!("{text}");
                            Ok(0)
                        }
                        Err(message) => emit_error(json, invalid(&message)),
                    };
                }
                let session = match resolve_session(root, session) {
                    Ok(session) => session,
                    Err(error) => return emit_error(json, error),
                };
                if cursor.trim().is_empty() {
                    return emit_error(json, invalid("web result next requires a cursor"));
                }
                rpc(
                    root,
                    json,
                    "web.result.next",
                    json!({ "session_id": session, "cursor": cursor }),
                    Some(session),
                )
            }
        },
    }
}

pub(super) fn artifact_export(
    root: Option<&str>,
    session: Option<String>,
    id: String,
    to: Option<String>,
    json: bool,
) -> Result<i32> {
    if json {
        return emit_error(
            true,
            invalid("artifact export writes raw bytes and cannot be combined with --json"),
        );
    }
    let session = match resolve_session(root, session) {
        Ok(session) => session,
        Err(error) => return emit_error(false, error),
    };
    if id.trim().is_empty() {
        return emit_error(
            false,
            invalid("web artifact export requires an artifact id"),
        );
    }
    let Some(to) = to.filter(|path| !path.trim().is_empty()) else {
        return emit_error(false, invalid("web artifact export requires --to FILE"));
    };
    match rpc_response(
        root,
        "web.artifact.path",
        json!({ "session_id": session, "id": id }),
        Some(session),
    ) {
        Err(error) => emit_error(false, error),
        Ok(response) if response.status != "ok" => emit_response(false, response),
        Ok(response) => {
            let path = response
                .result
                .as_ref()
                .and_then(|value| value.get("path"))
                .and_then(|value| value.as_str())
                .unwrap_or("");
            if path.is_empty() {
                return emit_error(false, invalid("artifact path was empty"));
            }
            let bytes = match std::fs::read(path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    return emit_error(
                        false,
                        ErrorObject::new(
                            "ARTIFACT_IO",
                            format!("cannot read artifact {path}: {error}"),
                            response.request_id.clone(),
                            EXIT_WEB_ARTIFACT,
                            "retry greppy web artifact path ID",
                        ),
                    );
                }
            };
            if let Err(error) = export_regular_file(Path::new(&to), &bytes) {
                return emit_error(false, error);
            }
            println!("{to}");
            Ok(0)
        }
    }
}
