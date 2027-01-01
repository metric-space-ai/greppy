//! Repositories, references and settings.

use std::path::{Path, PathBuf};

use git2::{
    ConfigLevel, ErrorCode, FetchOptions, ObjectType, Oid, Repository, RepositoryInitOptions,
};

use crate::context::Context;
use crate::{unknown_option, Failure, Outcome};

pub fn init(context: &Context, args: &[String]) -> Outcome {
    let (mut bare, mut quiet, mut path) = (false, false, None);
    let mut options = RepositoryInitOptions::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bare" => bare = true,
            "-q" | "--quiet" => quiet = true,
            // No hooks are needed, and no template directory may exist.
            option if option.starts_with("--template") => {}
            "--object-format=sha1" => {}
            option if option.starts_with("--object-format=") => {
                return Err(Failure::Fatal(
                    "greppy's built-in git creates only sha1 repositories".into(),
                ));
            }
            "-b" | "--initial-branch" => {
                let branch = args
                    .next()
                    .ok_or_else(|| Failure::Fatal("no branch name given".into()))?;
                options.initial_head(branch)?;
            }
            option if option.starts_with("--initial-branch=") => {
                options.initial_head(&option["--initial-branch=".len()..])?;
            }
            option if option.starts_with('-') => return Err(unknown_option("init", option)),
            directory => path = Some(directory),
        }
    }
    let path = path.map_or(context.cwd.clone(), |path| context.cwd.join(path));
    options.bare(bare).mkpath(true).external_template(false);
    let repository = Repository::init_opts(&path, &options)?;
    if !quiet {
        println!(
            "Initialized empty Git repository in {}",
            repository.path().display()
        );
    }
    Ok(0)
}

/// Without the trailing slash libgit2 adds.
pub fn plain(path: &Path) -> PathBuf {
    path.components().collect()
}

pub fn rev_parse(context: &Context, args: &[String]) -> Outcome {
    let (mut verify, mut quiet, mut abbrev_ref) = (false, false, false);
    let mut short = None;
    let mut out = String::new();
    let mut revisions = 0;
    let mut words = args.iter();
    while let Some(word) = words.next() {
        let mut path = |path: &Path| out.push_str(&format!("{}\n", plain(path).display()));
        match word.as_str() {
            "--verify" => verify = true,
            "-q" | "--quiet" => quiet = true,
            "--abbrev-ref" => abbrev_ref = true,
            "--short" => short = Some(7),
            // Every path is printed in full, which callers accept either way.
            "--path-format=absolute" | "--path-format=relative" | "--end-of-options" | "--" => {}
            "--is-inside-work-tree" => {
                let repository = context.open()?;
                let inside = repository.workdir().is_some_and(|top| {
                    match (top.canonicalize(), context.cwd.canonicalize()) {
                        (Ok(top), Ok(here)) => here.starts_with(top),
                        _ => false,
                    }
                });
                out.push_str(if inside { "true\n" } else { "false\n" });
            }
            "--is-bare-repository" => {
                out.push_str(&format!("{}\n", context.open()?.is_bare()));
            }
            "--show-toplevel" => match context.open()?.workdir() {
                Some(top) => path(top),
                None => {
                    return Err(Failure::Fatal(
                        "this operation must be run in a work tree".into(),
                    ))
                }
            },
            "--git-dir" | "--absolute-git-dir" => path(context.open()?.path()),
            "--git-common-dir" => path(context.open()?.commondir()),
            "--git-path" => {
                let name = words
                    .next()
                    .ok_or_else(|| Failure::Fatal("--git-path needs a name".into()))?;
                path(&git_path(&context.open()?, name));
            }
            "--show-object-format" => {
                context.open()?;
                out.push_str("sha1\n");
            }
            "--show-prefix" => {
                let repository = context.open()?;
                out.push_str(&format!("{}\n", context.prefix(&repository)));
            }
            option if option.starts_with("--short=") => {
                short = option["--short=".len()..].parse().ok();
            }
            option if option.starts_with('-') => return Err(unknown_option("rev-parse", option)),
            revision => {
                revisions += 1;
                let repository = context.open()?;
                if abbrev_ref {
                    out.push_str(&short_name(&repository, revision)?);
                    out.push('\n');
                    continue;
                }
                let oid = resolve(&repository, revision).map_err(|_| {
                    if quiet {
                        Failure::Quiet(1)
                    } else if verify {
                        Failure::Fatal("Needed a single revision".into())
                    } else {
                        Failure::Fatal(format!(
                            "ambiguous argument '{revision}': unknown revision or path not in the \
                             working tree."
                        ))
                    }
                })?;
                let text = oid.to_string();
                out.push_str(short.map_or(&text[..], |length: usize| &text[..length.clamp(4, 40)]));
                out.push('\n');
            }
        }
    }
    if verify && revisions != 1 {
        return Err(if quiet {
            Failure::Quiet(1)
        } else {
            Failure::Fatal("Needed a single revision".into())
        });
    }
    print!("{out}");
    Ok(0)
}

/// Where Git keeps `name`: shared between linked work trees, or not.
fn git_path(repository: &Repository, name: &str) -> PathBuf {
    if name == "index" {
        if let Some(path) = std::env::var_os("GIT_INDEX_FILE") {
            return PathBuf::from(path);
        }
    }
    let first = name.split('/').next().unwrap_or(name);
    let own = matches!(
        first,
        "HEAD" | "index" | "logs" | "worktrees" | "ORIG_HEAD" | "FETCH_HEAD" | "MERGE_HEAD"
    ) && name != "logs/refs"
        || name.starts_with("refs/bisect")
        || name.starts_with("refs/worktree")
        || name == "info/sparse-checkout";
    let shared = matches!(
        first,
        "objects" | "refs" | "packed-refs" | "config" | "hooks" | "info" | "branches" | "shallow"
    ) || name.starts_with("logs/refs");
    if shared && !own {
        repository.commondir().join(name)
    } else {
        repository.path().join(name)
    }
}

/// A revision as an object id. A full id need not exist, as in Git.
pub fn resolve(repository: &Repository, revision: &str) -> Result<Oid, git2::Error> {
    if revision.len() == 40 {
        if let Ok(oid) = Oid::from_str(revision) {
            return Ok(oid);
        }
    }
    Ok(repository.revparse_single(revision)?.id())
}

/// `main` for the branch a revision names, `HEAD` when detached.
fn short_name(repository: &Repository, revision: &str) -> Outcome<String> {
    let unknown = || {
        Failure::Fatal(format!(
            "ambiguous argument '{revision}': unknown revision or path not in the working tree."
        ))
    };
    if revision == "HEAD" {
        let head = repository.head().map_err(|_| unknown())?;
        return Ok(if head.is_branch() {
            head.shorthand().unwrap_or("HEAD").to_owned()
        } else {
            "HEAD".to_owned()
        });
    }
    let (_, reference) = repository.revparse_ext(revision).map_err(|_| unknown())?;
    let reference = reference.ok_or_else(unknown)?;
    Ok(reference.shorthand().unwrap_or(revision).to_owned())
}

pub fn update_ref(context: &Context, args: &[String]) -> Outcome {
    let (mut delete, mut message, mut words) = (false, "update-ref".to_owned(), Vec::new());
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-d" => delete = true,
            "-m" => message = args.next().cloned().unwrap_or_default(),
            "--no-deref" | "--create-reflog" => {}
            option if option.starts_with('-') => return Err(unknown_option("update-ref", option)),
            word => words.push(word),
        }
    }
    let repository = context.open()?;
    let name = *words
        .first()
        .ok_or_else(|| Failure::Fatal("usage: git update-ref REF NEW [OLD]".into()))?;
    let id = |word: Option<&&str>| -> Outcome<Option<Oid>> {
        word.map(|word| {
            resolve(&repository, word)
                .map_err(|_| Failure::Fatal(format!("{word}: not a valid SHA1")))
        })
        .transpose()
    };
    let current = match repository.find_reference(name) {
        Ok(reference) => reference.resolve()?.target(),
        Err(error) if error.code() == ErrorCode::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let conflict = |expected: Oid| {
        Failure::Fatal(format!(
            "update_ref failed for ref '{name}': cannot lock ref '{name}': is at {} but expected \
             {expected}",
            current.map_or("nothing".to_owned(), |oid| oid.to_string())
        ))
    };
    let old = id(words.get(if delete { 1 } else { 2 }))?;
    if let Some(expected) = old {
        if current.unwrap_or(Oid::ZERO_SHA1) != expected {
            return Err(match conflict(expected) {
                Failure::Fatal(message) if delete => Failure::Error(message),
                other => other,
            });
        }
    }
    if delete {
        if current.is_some() {
            // Compared and removed under the lock of the reference.
            repository.find_reference(name)?.delete()?;
        }
        return Ok(0);
    }
    let new = id(words.get(1))?
        .ok_or_else(|| Failure::Fatal("usage: git update-ref REF NEW [OLD]".into()))?;
    let target = repository
        .find_reference(name)
        .ok()
        .and_then(|reference| {
            reference
                .symbolic_target()
                .ok()
                .flatten()
                .map(str::to_owned)
        })
        .unwrap_or_else(|| name.to_owned());
    match (old, current) {
        (Some(expected), Some(_)) => {
            repository
                .reference_matching(&target, new, true, expected, &message)
                .map_err(|_| conflict(expected))?;
        }
        // Without `force` a reference created meanwhile is an error.
        (Some(_), None) => {
            repository.reference(&target, new, false, &message)?;
        }
        (None, _) => {
            repository.reference(&target, new, true, &message)?;
        }
    }
    Ok(0)
}

pub fn symbolic_ref(context: &Context, args: &[String]) -> Outcome {
    let quiet = args.iter().any(|arg| arg == "-q" || arg == "--quiet");
    let short = args.iter().any(|arg| arg == "--short");
    let words: Vec<_> = args.iter().filter(|arg| !arg.starts_with('-')).collect();
    let repository = context.open()?;
    match words.as_slice() {
        [name] => {
            let reference = repository.find_reference(name)?;
            let Some(target) = reference.symbolic_target()? else {
                return Err(if quiet {
                    Failure::Quiet(1)
                } else {
                    Failure::Fatal(format!("ref {name} is not a symbolic ref"))
                });
            };
            let shown = target.strip_prefix("refs/heads/").filter(|_| short);
            println!("{}", shown.unwrap_or(target));
        }
        [name, target] => {
            repository.reference_symbolic(name, target, true, "symbolic-ref")?;
        }
        _ => return Err(Failure::Fatal("usage: git symbolic-ref NAME [REF]".into())),
    }
    Ok(0)
}

pub fn show_ref(context: &Context, args: &[String]) -> Outcome {
    let (mut quiet, mut verify, mut only) = (false, false, Vec::new());
    let mut names = Vec::new();
    for arg in args {
        match arg.as_str() {
            "-q" | "--quiet" => quiet = true,
            "--verify" => verify = true,
            "--heads" | "--branches" => only.push("refs/heads/"),
            "--tags" => only.push("refs/tags/"),
            option if option.starts_with('-') => return Err(unknown_option("show-ref", option)),
            name => names.push(name),
        }
    }
    let repository = context.open()?;
    let mut lines = Vec::new();
    if verify {
        for name in names {
            let Some(oid) = repository
                .refname_to_id(name)
                .ok()
                .filter(|_| name == "HEAD" || name.starts_with("refs/"))
            else {
                return Err(if quiet {
                    Failure::Quiet(1)
                } else {
                    Failure::Fatal(format!("'{name}' - not a valid ref"))
                });
            };
            lines.push(format!("{oid} {name}"));
        }
    } else {
        for reference in repository.references()? {
            let reference = reference?;
            let (Ok(name), Ok(target)) = (reference.name(), reference.resolve()) else {
                continue;
            };
            // `master` names `refs/heads/master`, not `refs/heads/old-master`.
            let named = |wanted: &&str| {
                name.strip_suffix(*wanted)
                    .is_some_and(|before| before.is_empty() || before.ends_with('/'))
            };
            if (only.is_empty() || only.iter().any(|start| name.starts_with(start)))
                && (names.is_empty() || names.iter().any(named))
            {
                if let Some(oid) = target.target() {
                    lines.push(format!("{oid} {name}"));
                }
            }
        }
        lines.sort_by(|a, b| a[41..].cmp(&b[41..]));
        if lines.is_empty() {
            return Err(Failure::Quiet(1));
        }
    }
    if !quiet {
        for line in lines {
            println!("{line}");
        }
    }
    Ok(0)
}

pub fn branch(context: &Context, args: &[String]) -> Outcome {
    let repository = context.open()?;
    let head = repository.head().ok();
    let current = head
        .as_ref()
        .filter(|head| head.is_branch())
        .and_then(|head| head.shorthand().ok());
    match args {
        [show] if show == "--show-current" => {
            if let Some(name) = current {
                println!("{name}");
            }
        }
        [] => {
            if let (None, Some(head)) = (current, &head) {
                let id = head.target().unwrap_or(Oid::ZERO_SHA1).to_string();
                println!("* (HEAD detached at {})", &id[..7]);
            }
            for branch in repository.branches(Some(git2::BranchType::Local))? {
                let (branch, _) = branch?;
                let name = branch.name()?;
                println!("{} {name}", if Some(name) == current { "*" } else { " " });
            }
        }
        [option, names @ ..]
            if !names.is_empty() && matches!(option.as_str(), "-d" | "-D" | "--delete") =>
        {
            for name in names {
                let mut branch = repository
                    .find_branch(name, git2::BranchType::Local)
                    .map_err(|_| Failure::Error(format!("branch '{name}' not found.")))?;
                let id = branch.get().peel_to_commit()?.id();
                if branch.is_head() {
                    return Err(Failure::Error(format!(
                        "Cannot delete branch '{name}' checked out at '{}'",
                        repository.workdir().map_or_else(String::new, |path| {
                            path.display().to_string().trim_end_matches('/').to_owned()
                        })
                    )));
                }
                let kept = head.as_ref().and_then(|head| head.target());
                let merged = kept.is_some_and(|kept| {
                    kept == id || repository.graph_descendant_of(kept, id).unwrap_or(false)
                });
                if option != "-D" && !merged {
                    return Err(Failure::Error(format!(
                        "The branch '{name}' is not fully merged.\n\
                         If you are sure you want to delete it, run 'git branch -D {name}'."
                    )));
                }
                branch.delete()?;
                println!("Deleted branch {name} (was {}).", &id.to_string()[..7]);
            }
        }
        [option, ..] if option.starts_with('-') => return Err(unknown_option("branch", option)),
        [name] | [name, _] => {
            let at = resolve(&repository, args.get(1).map_or("HEAD", String::as_str))?;
            repository.branch(name, &repository.find_commit(at)?, false)?;
        }
        _ => return Err(Failure::Fatal("usage: git branch [NAME [START]]".into())),
    }
    Ok(0)
}

/// Local repositories and bundles of commits; there is no network transport.
pub fn fetch(context: &Context, args: &[String]) -> Outcome {
    let mut fetch_head = true;
    let mut words: Vec<&String> = Vec::new();
    for arg in args {
        match arg.as_str() {
            "--no-write-fetch-head" => fetch_head = false,
            "--no-tags" | "-q" | "--quiet" => {}
            option if option.starts_with('-') => return Err(unknown_option("fetch", option)),
            _ => words.push(arg),
        }
    }
    let (source, refspecs) = words
        .split_first()
        .ok_or_else(|| Failure::Fatal("name the repository to fetch from".into()))?;
    let path = context.cwd.join(source);
    if !path.exists() {
        return Err(Failure::Fatal(format!(
            "greppy's built-in git fetches only from a path on this machine, not from '{source}'"
        )));
    }
    let repository = context.open()?;
    make_pack_folder(&repository)?;
    if path.is_file() {
        return crate::history::fetch_bundle(&repository, &path, refspecs);
    }
    let path = path
        .to_str()
        .ok_or_else(|| Failure::Fatal("path is not UTF-8".into()))?;
    let mut remote = repository.remote_anonymous(path)?;
    remote.connect(git2::Direction::Fetch)?;
    // libgit2 passes over a name the other side does not have.
    let mut wanted = Vec::new();
    for refspec in refspecs {
        let source = refspec.strip_prefix('+').unwrap_or(refspec);
        let source = source.split_once(':').map_or(source, |(source, _)| source);
        if !source.contains('*') {
            wanted.push(offered(remote.list()?, source)?);
        }
    }
    let mut options = FetchOptions::new();
    options
        .update_fetchhead(fetch_head)
        .download_tags(git2::AutotagOption::None);
    remote.fetch(refspecs, Some(&mut options), None)?;
    let odb = repository.odb()?;
    match wanted.iter().find(|oid| !odb.exists(**oid)) {
        Some(oid) => Err(Failure::Fatal(format!(
            "{path} did not send all necessary objects: {oid} is missing"
        ))),
        None => Ok(0),
    }
}

/// The object `name` stands for in the repository that is fetched from.
fn offered(heads: &[git2::RemoteHead<'_>], name: &str) -> Outcome<Oid> {
    let name = if name.is_empty() { "HEAD" } else { name };
    ["", "refs/", "refs/tags/", "refs/heads/"]
        .iter()
        .find_map(|start| {
            heads
                .iter()
                .find(|head| head.name().strip_prefix(start) == Some(name))
        })
        .map(git2::RemoteHead::oid)
        .or_else(|| Oid::from_str(name).ok().filter(|_| name.len() == 40))
        .ok_or_else(|| Failure::Fatal(format!("couldn't find remote ref {name}")))
}

/// Git makes this folder when it needs it. libgit2 looks for it once, when it
/// opens the objects, and without it writes a received pack to `/`. Copies that
/// leave out empty folders have none.
fn make_pack_folder(repository: &Repository) -> Outcome<()> {
    Ok(std::fs::create_dir_all(
        repository.commondir().join("objects/pack"),
    )?)
}

pub fn config(context: &Context, args: &[String]) -> Outcome {
    let (mut nul, mut path, mut as_bool) = (false, false, false);
    let (mut action, mut words) = ("", Vec::new());
    let mut level = None;
    for arg in args {
        match arg.as_str() {
            "-z" | "--null" => nul = true,
            "--path" | "--type=path" => path = true,
            "--bool" | "--type=bool" => as_bool = true,
            "--local" => level = Some(ConfigLevel::Local),
            "--global" => level = Some(ConfigLevel::Global),
            "--get" | "--get-regexp" | "--get-all" | "--unset" | "-l" | "--list" => action = arg,
            option if option.starts_with('-') && words.is_empty() => {
                return Err(unknown_option("config", option));
            }
            word => words.push(word),
        }
    }
    let settings = match context.open() {
        Ok(repository) => repository.config()?,
        Err(_) => git2::Config::open_default()?,
    };
    let settings = match level {
        Some(level) => settings.open_level(level)?,
        None => settings,
    };
    let end = if nul { '\0' } else { '\n' };
    let missing = |error: git2::Error| match error.code() {
        ErrorCode::NotFound => Failure::Quiet(1),
        _ => error.into(),
    };
    let mut out = String::new();
    match (action, words.as_slice()) {
        ("--get-regexp" | "-l" | "--list", _) => {
            let pattern = words.first().copied();
            let mut found = false;
            settings.entries(pattern)?.for_each(|entry| {
                found = true;
                let name = entry.name().unwrap_or_default();
                let between = match (nul, action) {
                    (true, _) => '\n',
                    (false, "--get-regexp") => ' ',
                    _ => '=',
                };
                match entry.value() {
                    Ok(value) => out.push_str(&format!("{name}{between}{value}{end}")),
                    Err(_) => out.push_str(&format!("{name}{end}")),
                }
            })?;
            if !found && pattern.is_some() {
                return Err(Failure::Quiet(1));
            }
        }
        ("--get-all", [name]) => {
            let mut values = 0;
            settings
                .multivar(name, None)
                .map_err(missing)?
                .for_each(|entry| {
                    values += 1;
                    out.push_str(&format!("{}{end}", entry.value().unwrap_or_default()));
                })?;
            if values == 0 {
                return Err(Failure::Quiet(1));
            }
        }
        ("--unset", [name]) => {
            settings
                .clone_level()?
                .remove(name)
                .map_err(|_| Failure::Quiet(5))?;
        }
        ("" | "--get", [name]) => {
            if path {
                let value = settings.get_path(name).map_err(missing)?;
                out = format!("{}{end}", value.display());
            } else if as_bool {
                out = format!("{}{end}", settings.get_bool(name).map_err(missing)?);
            } else {
                out = format!("{}{end}", settings.get_string(name).map_err(missing)?);
            }
        }
        ("", [name, value]) => settings.clone_level()?.set_str(name, value)?,
        _ => {
            return Err(Failure::Fatal(
                "usage: git config [--get] NAME [VALUE]".into(),
            ))
        }
    }
    print!("{out}");
    Ok(0)
}

/// Writing goes to the most specific level of a configuration.
trait Writable {
    fn clone_level(&self) -> Result<git2::Config, git2::Error>;
}
impl Writable for git2::Config {
    fn clone_level(&self) -> Result<git2::Config, git2::Error> {
        self.open_level(ConfigLevel::Local)
            .or_else(|_| self.open_level(ConfigLevel::Global))
    }
}

/// The tree a revision stands for.
pub fn tree<'a>(repository: &'a Repository, revision: &str) -> Outcome<git2::Tree<'a>> {
    let bad = || Failure::Fatal(format!("Not a valid object name {revision}"));
    let oid = resolve(repository, revision).map_err(|_| bad())?;
    repository
        .find_object(oid, None)
        .and_then(|object| object.peel(ObjectType::Tree))
        .ok()
        .and_then(|object| object.into_tree().ok())
        .ok_or_else(bad)
}
