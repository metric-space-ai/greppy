//! The git greppy brings along.
//!
//! greppy keeps every task's work as ordinary Git commits. A machine without
//! Git must not need an installation for that, so greppy carries the part of
//! `git` it uses, on top of libgit2, with the same arguments and output.
//!
//! [`command`] is what the other crates start instead of `Command::new("git")`.
//! It is the installed Git where there is one, since that one knows every
//! repository format, and otherwise greppy itself with [`BUILTIN_ARG`].

mod changes;
mod context;
mod everyday;
mod files;
mod history;
mod pathspec;
mod repository;
mod worktrees;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// First argument that turns greppy into `git`.
pub const BUILTIN_ARG: &str = "__git";
/// `builtin`, `system` or the path of a `git` program, instead of the automatic
/// choice.
pub const CHOICE_ENV: &str = "GREPPY_GIT";

/// A command that behaves like `git`; add arguments as usual.
pub fn command() -> Command {
    match program() {
        Program::Path(path) => Command::new(path),
        Program::Builtin(greppy) => {
            let mut command = Command::new(greppy);
            command.arg(BUILTIN_ARG);
            command
        }
    }
}

/// Whether this process uses the built-in Git.
pub fn uses_builtin() -> bool {
    matches!(program(), Program::Builtin(_))
}

/// The folders below `root` with a name that `is_wanted` in which Git tracks a
/// file that `counts`.
pub fn tracked_folders(
    root: &Path,
    is_wanted: impl Fn(&str) -> bool,
    counts: impl Fn(&str) -> bool,
) -> std::collections::HashSet<String> {
    let mut folders = std::collections::HashSet::new();
    let index = git2::Repository::open(root).and_then(|repository| repository.index());
    let Ok(index) = index else {
        return folders;
    };
    for entry in index.iter() {
        let Ok(path) = std::str::from_utf8(&entry.path) else {
            continue;
        };
        let mut checked = None;
        for (end, _) in path.match_indices('/') {
            let folder = &path[..end];
            if is_wanted(folder.rsplit('/').next().unwrap_or(folder))
                && !folders.contains(folder)
                && *checked.get_or_insert_with(|| counts(path))
            {
                folders.insert(folder.to_owned());
            }
        }
    }
    folders
}

/// The files below `root` that a `.gitignore` names although Git tracks them:
/// for Git an ignored file that was added is a file as any other. `is_known`
/// tells which ones the caller has already.
pub fn tracked_but_ignored(root: &Path, is_known: impl Fn(&str) -> bool) -> Vec<String> {
    let Ok(repository) = git2::Repository::open(root) else {
        return Vec::new();
    };
    let Ok(index) = repository.index() else {
        return Vec::new();
    };
    let is_ignored = |path: &str| repository.status_should_ignore(Path::new(path));
    index
        .iter()
        .filter_map(|entry| String::from_utf8(entry.path).ok())
        .filter(|path| !is_known(path) && is_ignored(path).unwrap_or(false))
        .collect()
}

enum Program {
    Path(PathBuf),
    /// greppy itself, called with [`BUILTIN_ARG`].
    Builtin(PathBuf),
}

fn program() -> &'static Program {
    static PROGRAM: OnceLock<Program> = OnceLock::new();
    PROGRAM.get_or_init(|| {
        let choice = std::env::var_os(CHOICE_ENV).filter(|choice| !choice.is_empty());
        let system = || Program::Path("git".into());
        match choice {
            Some(choice) if choice == "system" => system(),
            Some(choice) if choice != "builtin" => Program::Path(choice.into()),
            None if system_git().is_some() => system(),
            _ => std::env::current_exe().map_or_else(|_| system(), Program::Builtin),
        }
    })
}

/// Let programs started from here find `git` even where none is installed.
///
/// Puts a `git` that is this greppy into `directory` and that directory at the
/// end of `PATH`. Does nothing when a Git is installed. Call it while the
/// process has one thread.
pub fn offer_to_children(directory: &Path) -> std::io::Result<()> {
    let Program::Builtin(greppy) = program() else {
        return Ok(());
    };
    std::fs::create_dir_all(directory)?;
    let git = directory.join(format!("git{}", std::env::consts::EXE_SUFFIX));
    if !git.exists() {
        // A dangling link of an earlier version is replaced.
        let _ = std::fs::remove_file(&git);
        #[cfg(unix)]
        std::os::unix::fs::symlink(greppy, &git)?;
        #[cfg(not(unix))]
        std::fs::hard_link(greppy, &git)?;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let directories = std::env::split_paths(&path).chain([directory.to_path_buf()]);
    let path = std::env::join_paths(directories).map_err(std::io::Error::other)?;
    std::env::set_var("PATH", path);
    Ok(())
}

/// The installed `git`, if it can be started without asking the user anything.
fn system_git() -> Option<PathBuf> {
    let name = if cfg!(windows) { "git.exe" } else { "git" };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|directory| directory.join(name))
        .find(|path| is_program(path) && !opens_install_dialog(path))
}

fn is_program(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|data| data.is_file() && data.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// macOS ships a `/usr/bin/git` that only offers to install the developer tools
/// until they are there.
fn opens_install_dialog(path: &Path) -> bool {
    cfg!(target_os = "macos")
        && path == Path::new("/usr/bin/git")
        && ![
            "/Library/Developer/CommandLineTools/usr/bin/git",
            "/Applications/Xcode.app/Contents/Developer/usr/bin/git",
            "/var/db/xcode_select_link/usr/bin/git",
        ]
        .iter()
        .any(|tool| Path::new(tool).exists())
}

/// Run one `git` command line (without the program name) and return its exit
/// code. Writes to standard output and standard error like `git`.
pub fn run(args: impl IntoIterator<Item = OsString>) -> i32 {
    match context::Context::parse(args).and_then(|(context, command)| dispatch(&context, &command))
    {
        Ok(code) => code,
        Err(Failure::Quiet(code)) => code,
        Err(Failure::Fatal(message)) => {
            eprintln!("fatal: {message}");
            128
        }
        Err(Failure::Error(message)) => {
            eprintln!("error: {message}");
            1
        }
    }
}

/// How a command ends without success.
pub(crate) enum Failure {
    /// `fatal: …`, exit 128.
    Fatal(String),
    /// `error: …`, exit 1.
    Error(String),
    /// An exit code that is an answer.
    Quiet(i32),
}

impl From<git2::Error> for Failure {
    fn from(error: git2::Error) -> Self {
        Self::Fatal(error.message().to_owned())
    }
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            return Self::Quiet(141);
        }
        Self::Fatal(error.to_string())
    }
}

pub(crate) type Outcome<T = i32> = Result<T, Failure>;

fn dispatch(context: &context::Context, args: &[String]) -> Outcome {
    let Some((name, rest)) = args.split_first() else {
        return Err(Failure::Fatal("no git command given".into()));
    };
    let separate;
    let rest = match name.as_str() {
        // The commands people type take `-qm` for `-q -m`.
        "commit" | "add" | "checkout" | "switch" | "reset" | "rm" | "stash" | "clean" => {
            separate = separate_flags(rest);
            &separate[..]
        }
        _ => rest,
    };
    match name.as_str() {
        "--version" | "version" => {
            // Callers read a version number here.
            println!("git version 2.45.0 (greppy built-in)");
            Ok(0)
        }
        "--exec-path" => {
            println!("/usr/libexec/git-core");
            Ok(0)
        }
        "init" => repository::init(context, rest),
        "rev-parse" => repository::rev_parse(context, rest),
        "config" => repository::config(context, rest),
        "update-ref" => repository::update_ref(context, rest),
        "symbolic-ref" => repository::symbolic_ref(context, rest),
        "show-ref" => repository::show_ref(context, rest),
        "branch" => repository::branch(context, rest),
        "fetch" => repository::fetch(context, rest),
        "ls-files" => files::ls_files(context, rest),
        "add" => files::add(context, rest),
        "update-index" => files::update_index(context, rest),
        "read-tree" => files::read_tree(context, rest),
        "write-tree" => files::write_tree(context, rest),
        "checkout-index" => files::checkout_index(context, rest),
        "check-ignore" => files::check_ignore(context, rest),
        "check-attr" => files::check_attr(context, rest),
        "status" => changes::status(context, rest),
        "diff" => changes::diff(context, rest),
        "diff-files" => changes::diff_files(context, rest),
        "diff-tree" => changes::diff_tree(context, rest),
        "apply" => changes::apply(context, rest),
        "cat-file" => history::cat_file(context, rest),
        "hash-object" => history::hash_object(context, rest),
        "ls-tree" => history::ls_tree(context, rest),
        "commit-tree" => history::commit_tree(context, rest),
        "commit" => history::commit(context, rest),
        "rev-list" => history::rev_list(context, rest),
        "log" => history::log(context, rest),
        "show" => history::show(context, rest),
        "bundle" => history::bundle(context, rest),
        "checkout" => everyday::checkout(context, rest),
        "switch" => everyday::switch(context, rest),
        "restore" => everyday::restore(context, rest),
        "reset" => everyday::reset(context, rest),
        "rm" => everyday::rm(context, rest),
        "mv" => everyday::mv(context, rest),
        "stash" => everyday::stash(context, rest),
        "tag" => everyday::tag(context, rest),
        "clean" => everyday::clean(context, rest),
        "worktree" => worktrees::worktree(context, rest),
        other => Err(Failure::Fatal(format!(
            "greppy's built-in git has no '{other}'. It covers what greppy needs: init, add, \
             commit, status, diff, log, show, apply, checkout, switch, restore, reset, rm, mv, stash, \
             branch, tag, clean, worktree, bundle, ls-files, rev-parse and their plumbing. \
             Install git for the rest"
        ))),
    }
}

/// `-qm` as `-q`, `-m`; what follows `--` stays as it is.
fn separate_flags(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut args = args.iter();
    for arg in args.by_ref() {
        let flags = arg.strip_prefix('-').unwrap_or_default();
        if arg == "--" {
            out.push(arg.clone());
            break;
        }
        if flags.len() > 1 && flags.bytes().all(|flag| flag.is_ascii_alphabetic()) {
            out.extend(flags.chars().map(|flag| format!("-{flag}")));
        } else {
            out.push(arg.clone());
        }
        // The next word is a value, even if it starts with a dash.
        if matches!(out.last().map(String::as_str), Some("-m" | "-b" | "-c")) {
            break;
        }
    }
    let rest: Vec<String> = args.cloned().collect();
    match (out.last().map(String::as_str), rest.split_first()) {
        (Some("--"), _) | (_, None) => out.extend(rest),
        (_, Some((value, rest))) => {
            out.push(value.clone());
            out.extend(separate_flags(rest));
        }
    }
    out
}

/// An option greppy never passes must not be ignored silently.
pub(crate) fn unknown_option(command: &str, option: &str) -> Failure {
    Failure::Fatal(format!(
        "greppy's built-in git {command} does not know {option:?}"
    ))
}
