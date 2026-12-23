//! `--help` of the subcommands. Options that work with every command are named
//! in one line at the end, and options that explain themselves in the source
//! get their description here, by name.

use clap::{Arg, Command, CommandFactory};
use std::ffi::OsString;

const EVERYWHERE: &str = "With every command: --root DIR, --limit N, --offset N, \
--max-bytes N, --diagnostics, --device D; see `greppy --help`";

/// Print the help that `arguments` ask for. False when they name no subcommand:
/// the overview is that of the parser.
pub(crate) fn print(arguments: &[OsString]) -> bool {
    let names_command = arguments
        .iter()
        .skip(1)
        .any(|argument| argument.to_str().is_some_and(|text| !text.starts_with('-')));
    if !names_command {
        return false;
    }
    match described().try_get_matches_from(arguments) {
        Err(help) if help.kind() == clap::error::ErrorKind::DisplayHelp => help.print().is_ok(),
        _ => false,
    }
}

fn described() -> Command {
    let root = crate::Cli::command().mut_args(|argument| {
        let everywhere = argument.is_global_set();
        argument.hide(everywhere)
    });
    root.mut_subcommands(|command| describe(command, ""))
}

fn describe(command: Command, around: &str) -> Command {
    let name = format!("{around} {}", command.get_name());
    let path = name.trim_start().to_string();
    let own = command.get_after_help().map(|own| format!("{own}\n\n"));
    let mut after = own.unwrap_or_default() + EVERYWHERE;
    let lifts_caps = command.get_arguments().any(|a| a.get_id() == "all");
    if lifts_caps && path != "cache clear" {
        after += "\n--all preserves an explicit --limit";
    }
    command
        .after_help(after)
        .mut_args(|argument| {
            if argument.get_help().is_some() || argument.get_long_help().is_some() {
                return argument;
            }
            match text(&path, &argument) {
                Some("") => argument.hide(true),
                Some(text) => argument.help(text),
                None => argument,
            }
        })
        .mut_subcommands(|command| describe(command, &path))
}

/// The description of an argument that has none; empty for those that only
/// greppy's own tests use.
fn text(command: &str, argument: &Arg) -> Option<&'static str> {
    let of = |name: &str| command == name || command.starts_with(&format!("{name} "));
    Some(match argument.get_id().as_str() {
        "json" => "Answer as JSON",
        "dry_run" => "Show what would change and write nothing",
        "verify" => "Check syntax or build afterwards and name the symbols at fault",
        "yes" => "Required; without it nothing is removed",
        "all" if of("cache") => "The data of every repository",
        "new" => "The new source; read from standard input when left out",
        "diff" => "A unified diff; read from standard input when left out",
        "expect" => "How often OLD has to occur [default: 1]",
        "old" => "The text to replace",
        "path" if of("write") => "The file",
        "s" | "symbol" => "A definition, as other commands print it, or file::name",
        "f" | "file" => "The file",
        "h" | "span" | "handle" => "The handle that `read --handle` printed",
        "n" | "line" if of("insert-lines") => "Insert after this line; 0 is the top",
        "range" | "lines" => "First and last line, such as 10:20",
        "name" if of("rename") => "The new name",
        "name" if of("search-graph") => "Part of the name of a definition",
        "name" if of("web script") => "The name of the saved script",
        "name" if of("mcp") => "The name of the server",
        "name" if of("capabilities") => "web or desktop",
        "id" if of("undo") => "The edit to reverse; the last one when left out",
        "id" if of("expand") => "The id that an earlier answer offered",
        "id" if of("delivery") => "The id that `delivery list` shows",
        "id" if of("web artifact") => "The id that `web artifacts` shows",
        "query" if of("desktop") => "Part of the name of an element",
        "query" | "positional_query" if of("plus") || of("web") => "What to look for",
        "session" => "The browser session; the current one when left out",
        "tab" => "The tab, as `web tab list` numbers it; the one in front when left out",
        "url" | "positional_url" => "The address",
        "target_or_key" => "The key, or the element to focus before the KEY that follows",
        "target" => "@N from `web observe`, css=…, text=…, xpath=… or role=button name=…",
        "first" => "The first of several matches",
        "last" => "The last of several matches",
        "nth" => "Match number N, counted from 0; -1 is the last",
        "value" if of("web fill") => "The text to fill in",
        "value" if of("web select") => "The value or the label of the option",
        "value" => "The new value",
        "from_env" => "Take the text from this environment variable",
        "value_stdin" => "Take the text from standard input",
        "text" => "The text to type",
        "key" => "The key, such as Enter or Control+A",
        "paths" => "The files to upload",
        "timeout" => "Give up after so many seconds",
        "script_file" => "The file with the script",
        "script_stdin" => "Read the script from standard input",
        "max_sources" => "How many pages to read at most",
        "depth" => "shallow (one page), standard or deep (up to eight)",
        "domain" => "Only results of this site",
        "fixture_url" | "search_endpoint" => "",
        "format" => "agent-tree or text [default: agent-tree]",
        "to" if of("web scroll") => "The element to scroll to",
        "by" => "The pixels to scroll down; negative is up",
        "to" | "output" => "The file to write",
        "target_request_id" => "The request to stop",
        "seq" => "The number of the heartbeat, higher than the last one",
        "cursor" => "The cursor that the last part named",
        "limit" => "How many at most",
        "app" => "The application, as `desktop list-apps` names it",
        "window_id" => "The window, as `desktop list-windows` numbers it",
        "title" => "Part of the window's title",
        "ref_id" => "The element, as `desktop snapshot` numbers it",
        "combo" => "The keys, such as Return or ctrl+l",
        "direction" => "up, down, left or right",
        "amount" => "How far",
        "ms" => "Milliseconds",
        "server" => "The server, as `mcp list` names it",
        "tool" | "tools" => "The tool, as `mcp list` names it",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_option_is_described() {
        fn missing(command: &Command, path: &str, found: &mut Vec<String>) {
            let path = format!("{path} {}", command.get_name());
            for argument in command.get_arguments().filter(|a| !a.is_hide_set()) {
                if argument.get_help().is_none() && argument.get_long_help().is_none() {
                    found.push(format!("{path}: {}", argument.get_id()));
                }
            }
            for inner in command.get_subcommands().filter(|c| !c.is_hide_set()) {
                missing(inner, &path, found);
            }
        }
        let wide = std::thread::Builder::new().stack_size(16 * 1024 * 1024);
        let check = wide.spawn(|| {
            let mut found = Vec::new();
            for command in described().get_subcommands().filter(|c| !c.is_hide_set()) {
                missing(command, "", &mut found);
            }
            assert!(found.is_empty(), "{}", found.join("\n"));
        });
        check.unwrap().join().unwrap();
    }
}
