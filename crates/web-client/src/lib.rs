//! Client/supervisor protocol for the Greppy web runtime.
//!
//! This crate must not depend on `deno_core` or `servo`.

mod frame;
mod observation_scope;
mod protocol;
mod status_probe;
#[cfg(unix)]
pub use status_probe::{probe_runtime_status, probe_runtime_status_within};
pub use status_probe::{RuntimeStatus, RuntimeStatusProbe, StatusProbeError};
pub mod record_query;
pub mod workflow;

pub use observation_scope::{guard_scoped_observation, observation_scope_roots};

/// Pure bounded select-choice projection shared by diagnostics and descriptions.
pub const SELECT_CHOICES_JS: &str = include_str!("select-choices.js");

/// Shared DOM query grammar for reading verbs and bounded observations.
pub const NODE_QUERY_RESOLVER_JS: &str = concat!(
    "(function() {\n",
    include_str!("deep-dom.js"),
    "return ",
    include_str!("node-query-resolver.js"),
    "})()"
);
/// Shadow trees and same-origin frames as part of the page.
pub const DEEP_DOM_JS: &str = include_str!("deep-dom.js");
/// The HTML of a node as the page has it, without the marks by which greppy
/// finds observed elements again.
pub const NODE_HTML_JS: &str =
    r#"(function(e) { return e.outerHTML.replace(/ data-greppy-ref(-snapshot)?="[^"]*"/g, ""); })"#;
/// Shared DOM description for native ref inspection and CLI query inspection.
pub const DESCRIBE_NODE_JS: &str = concat!(
    "(function() {\n",
    include_str!("select-choices.js"),
    "\nreturn ",
    include_str!("describe-node.js"),
    ";\n})()",
);

pub use frame::{read_frame, write_frame, FrameError, MAX_FRAME_BYTES};
pub use protocol::{
    new_request_id, new_session_id, runtime_image_id, ErrorObject, Handshake, Metrics, Request,
    Response, SCHEMA,
};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::{
    connect_timeout as unix_connect_timeout, request as unix_request,
    request_in_turn as unix_request_in_turn, serve_connection, turned_away, UnixClientError,
    INBOX_FULL,
};
