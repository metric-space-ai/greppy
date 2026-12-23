//! `greppy mcp`: the user's MCP servers.
//!
//! `add` and `remove` edit the server file. `list`, `describe` and `call`
//! behave like the same commands inside the built-in agent.

use std::path::PathBuf;
use std::sync::Arc;

use clap::Subcommand;
use greppy_agent::mcp::config::{self, Bearer, Servers};
use greppy_agent::mcp::McpHub;
use greppy_agent::{ExecutionEnv, GreppyEnv, AGENT_RUN_ENV};
use greppy_core::error::{Error, Result};

#[derive(Debug, Subcommand)]
pub enum McpVerb {
    /// Show the servers and their tools, one line per tool.
    List {
        /// One server, optionally with words its tools must contain.
        #[arg(value_name = "SERVER [WORD…]")]
        args: Vec<String>,
    },
    /// Show the full description and the parameters of tools.
    Describe {
        server: String,
        #[arg(required = true, value_name = "TOOL")]
        tools: Vec<String>,
    },
    /// Call a tool once. A call without a clear answer is not repeated.
    Call {
        server: String,
        tool: String,
        /// One JSON object, or name=value words.
        #[arg(
            value_name = "ARGUMENTS",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        arguments: Vec<String>,
    },
    /// Add or replace a server.
    ///
    /// A token is named, never written into the file:
    ///   greppy mcp add treg https://treg.to/mcp/ --bearer-env TREG_TOKEN
    ///   greppy mcp add files -- npx -y some-mcp-server
    #[command(verbatim_doc_comment)]
    Add {
        name: String,
        /// Address of a Streamable HTTP server.
        #[arg(required_unless_present = "command", conflicts_with = "command")]
        url: Option<String>,
        /// Environment variable that holds the bearer token.
        #[arg(long, value_name = "VARIABLE", conflicts_with_all = ["bearer_file", "command"])]
        bearer_env: Option<String>,
        /// File that holds the bearer token.
        #[arg(long, value_name = "PATH", conflicts_with = "command")]
        bearer_file: Option<String>,
        /// Command that starts a stdio server.
        #[arg(last = true, value_name = "COMMAND")]
        command: Vec<String>,
    },
    /// Remove a server.
    Remove { name: String },
}

/// `mcp.json` beside the agent settings; `GREPPY_MCP_CONFIG` names another file.
pub fn config_path() -> PathBuf {
    std::env::var_os("GREPPY_MCP_CONFIG")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::agent_tui::settings::settings_path().with_file_name("mcp.json"))
}

pub fn dispatch(verb: McpVerb, root: Option<&str>) -> Result<i32> {
    if std::env::var_os(AGENT_RUN_ENV).is_some() {
        return Err(Error::Invalid(
            "MCP servers are reached through the greppy tool itself: args [\"mcp\", \"list\"]. \
             A command started by bash-smart has no access to them"
                .to_owned(),
        ));
    }
    let args = match verb {
        McpVerb::Add {
            name,
            url,
            bearer_env,
            bearer_file,
            command,
        } => {
            let bearer = bearer_env
                .map(Bearer::Env)
                .or(bearer_file.map(Bearer::File));
            let entry = match &url {
                Some(url) => config::http_entry(url, bearer.as_ref()),
                None => config::stdio_entry(&command),
            }
            .map_err(Error::Invalid)?;
            let path = config_path();
            let replaced = config::store(&path, &name, Some(entry)).map_err(Error::Invalid)?;
            println!(
                "{} {name} in {}; try: greppy mcp list {name}",
                if replaced { "replaced" } else { "added" },
                path.display()
            );
            return Ok(0);
        }
        McpVerb::Remove { name } => {
            let path = config_path();
            if !config::store(&path, &name, None).map_err(Error::Invalid)? {
                return Err(Error::Invalid(format!(
                    "no MCP server {name:?} in {}",
                    path.display()
                )));
            }
            println!("removed {name} from {}", path.display());
            return Ok(0);
        }
        McpVerb::List { args } => [vec!["list".to_owned()], args].concat(),
        McpVerb::Describe { server, tools } => {
            [vec!["describe".to_owned(), server], tools].concat()
        }
        McpVerb::Call {
            server,
            tool,
            arguments,
        } => [vec!["call".to_owned(), server, tool], arguments].concat(),
    };
    let io = |error: std::io::Error| Error::Invalid(error.to_string());
    let root = match root {
        Some(root) => PathBuf::from(root),
        None => std::env::current_dir().map_err(io)?,
    };
    let hub = Arc::new(McpHub::from_file(&config_path(), Servers::new(), &root));
    let mut env = GreppyEnv::new(root).map_err(io)?.with_mcp(hub);
    let args = [vec!["mcp".to_owned()], args].concat();
    let outcome = env.call_tool("greppy", &serde_json::json!({ "args": args }));
    env.discard_scratch();
    if outcome.is_error {
        eprintln!("{}", outcome.content.trim_end());
        return Ok(1);
    }
    println!("{}", outcome.content.trim_end());
    Ok(0)
}
