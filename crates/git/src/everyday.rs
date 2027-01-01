//! What people and models type: checkout, switch, restore, reset, rm, stash, tag.

use std::collections::BTreeSet;

use git2::build::CheckoutBuilder;
use git2::{BranchType, Commit, Repository, ResetType, StashFlags};

use crate::context::{bytes_path, Context};
use crate::files::{is_tracked, split_options, untracked};
use crate::pathspec::Pathspecs;
use crate::repository::{resolve, tree};
use crate::{unknown_option, Failure, Outcome};

fn commit<'a>(repository: &'a Repository, name: &str) -> Outcome<Commit<'a>> {
    resolve(repository, name)
        .and_then(|oid| repository.find_object(oid, None))
        .and_then(|object| object.peel_to_commit())
        .map_err(|_| {
            Failure::Fatal(format!(
                "ambiguous argument '{name}': unknown revision or path not in the working tree."
            ))
        })
}

pub fn checkout(context: &Context, args: &[String]) -> Outcome {
    let explicit = args.iter().position(|arg| arg == "--");
    let (options, mut paths) = split_options(args);
    let (mut quiet, mut force, mut detach, mut create) = (false, false, false, None);
    let mut words = Vec::new();
    let mut options = options.into_iter();
    while let Some(option) = options.next() {
        match option {
            "-q" | "--quiet" => quiet = true,
            "-f" | "--force" => force = true,
            "--detach" => detach = true,
            "-b" | "-B" => create = options.next().map(|name| (name, option == "-B")),
            option if option.starts_with('-') => return Err(unknown_option("checkout", option)),
            word => words.push(word),
        }
    }
    let repository = context.open()?;
    if let Some((name, reset)) = create {
        return switch_to(
            &repository,
            words.first().copied().unwrap_or("HEAD"),
            Some((name, reset)),
            false,
            force,
            quiet,
        );
    }
    // The first word is a revision, unless it only names a file.
    let source = words
        .first()
        .copied()
        .filter(|word| explicit.is_some() || resolve(&repository, word).is_ok());
    let rest = words.iter().skip(usize::from(source.is_some()));
    paths.splice(0..0, rest.map(|word| (*word).to_owned()));
    if paths.is_empty() {
        return match source {
            Some(name) => switch_to(&repository, name, None, detach, force, quiet),
            None if words.is_empty() => Ok(0),
            None => Err(no_match(words[0])),
        };
    }
    take_paths(context, &repository, source, &paths, source.is_some(), true)
}

fn no_match(name: &str) -> Failure {
    Failure::Error(format!(
        "pathspec '{name}' did not match any file(s) known to git"
    ))
}

pub fn switch(context: &Context, args: &[String]) -> Outcome {
    let (mut quiet, mut force, mut detach, mut create) = (false, false, false, None);
    let mut words = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "-q" | "--quiet" => quiet = true,
            "-f" | "--force" | "--discard-changes" => force = true,
            "-d" | "--detach" => detach = true,
            "-c" | "-C" | "--create" => create = args.next().map(|name| (name, arg == "-C")),
            option if option.starts_with('-') => return Err(unknown_option("switch", option)),
            word => words.push(word),
        }
    }
    let repository = context.open()?;
    let target = match (words.first(), create) {
        (Some(word), _) => word,
        (None, Some(_)) => "HEAD",
        (None, None) => return Err(Failure::Fatal("missing branch or commit argument".into())),
    };
    if create.is_none() && !detach && repository.find_branch(target, BranchType::Local).is_err() {
        return Err(Failure::Fatal(format!("invalid reference: {target}")));
    }
    switch_to(&repository, target, create, detach, force, quiet)
}

fn switch_to(
    repository: &Repository,
    target: &str,
    create: Option<(&str, bool)>,
    detach: bool,
    force: bool,
    quiet: bool,
) -> Outcome {
    // A repository without commits only changes the name of its first branch.
    if let (Some((name, _)), true) = (create, repository.is_empty()? && target == "HEAD") {
        repository.reference_symbolic("HEAD", &format!("refs/heads/{name}"), true, "checkout")?;
        return Ok(0);
    }
    let found = resolve(repository, target).map_err(|_| no_match(target))?;
    let commit = repository.find_object(found, None)?.peel_to_commit()?;
    let head = repository.head().ok().and_then(|head| head.target());
    // Changes that are not in the way stay, as Git keeps them.
    if head != Some(commit.id()) || force {
        let mut builder = CheckoutBuilder::new();
        if force {
            builder.force();
        } else {
            builder.safe();
        }
        repository
            .checkout_tree(commit.as_object(), Some(&mut builder))
            .map_err(|error| {
                if error.code() == git2::ErrorCode::Conflict {
                    Failure::Error(
                        "Your local changes would be overwritten by checkout. Commit or stash \
                         them first."
                            .into(),
                    )
                } else {
                    error.into()
                }
            })?;
    }
    let branch = match create {
        Some((name, reset)) => {
            if !reset && repository.find_branch(name, BranchType::Local).is_ok() {
                return Err(Failure::Fatal(format!(
                    "a branch named '{name}' already exists"
                )));
            }
            let reference = format!("refs/heads/{name}");
            repository.reference(&reference, commit.id(), reset, "branch: Created")?;
            Some(name)
        }
        None if !detach && repository.find_branch(target, BranchType::Local).is_ok() => {
            Some(target)
        }
        None => None,
    };
    match branch {
        Some(name) => repository.set_head(&format!("refs/heads/{name}"))?,
        None => repository.set_head_detached(commit.id())?,
    }
    if !quiet {
        match branch {
            Some(name) if create.is_some() => eprintln!("Switched to a new branch '{name}'"),
            Some(name) => eprintln!("Switched to branch '{name}'"),
            None => eprintln!(
                "HEAD is now at {} {}",
                &commit.id().to_string()[..7],
                commit.summary().ok().flatten().unwrap_or_default()
            ),
        }
    }
    Ok(0)
}

pub fn restore(context: &Context, args: &[String]) -> Outcome {
    let (options, mut paths) = split_options(args);
    let (mut staged, mut worktree, mut source) = (false, false, None);
    let mut words = Vec::new();
    let mut options = options.into_iter();
    while let Some(option) = options.next() {
        match option {
            "-S" | "--staged" => staged = true,
            "-W" | "--worktree" => worktree = true,
            "-q" | "--quiet" => {}
            "-s" | "--source" => source = options.next(),
            option if option.starts_with("--source=") => source = Some(&option[9..]),
            option if option.starts_with('-') => return Err(unknown_option("restore", option)),
            word => words.push(word.to_owned()),
        }
    }
    paths.splice(0..0, words);
    if paths.is_empty() {
        return Err(Failure::Fatal("you must specify path(s) to restore".into()));
    }
    let repository = context.open()?;
    let source = source.or(staged.then_some("HEAD"));
    take_paths(
        context,
        &repository,
        source,
        &paths,
        staged,
        worktree || !staged,
    )
}

/// Bring files back from the index, or from a revision.
fn take_paths(
    context: &Context,
    repository: &Repository,
    source: Option<&str>,
    paths: &[String],
    into_index: bool,
    into_worktree: bool,
) -> Outcome {
    let specs = context.pathspecs(repository, paths);
    let mut index = repository.index()?;
    let tree = source.map(|name| tree(repository, name)).transpose()?;
    // What the source has, and what only the target has.
    let mut wanted = Vec::new();
    match &tree {
        Some(tree) => {
            let mut from = git2::Index::new()?;
            from.read_tree(tree)?;
            wanted.extend(from.iter().filter(|entry| specs.matches(&entry.path)));
        }
        None => wanted.extend(index.iter().filter(|entry| specs.matches(&entry.path))),
    }
    let known: BTreeSet<_> = wanted.iter().map(|entry| entry.path.clone()).collect();
    let extra: Vec<_> = match &tree {
        Some(_) => index
            .iter()
            .filter(|entry| specs.matches(&entry.path) && !known.contains(&entry.path))
            .map(|entry| entry.path)
            .collect(),
        None => Vec::new(),
    };
    if wanted.is_empty() && extra.is_empty() {
        return Err(no_match(&paths[0]));
    }
    if into_worktree {
        let mut builder = CheckoutBuilder::new();
        builder
            .force()
            .disable_pathspec_match(true)
            .recreate_missing(true)
            .update_index(into_index || tree.is_none());
        for path in &known {
            builder.path(&path[..])?;
        }
        if !known.is_empty() {
            match &tree {
                Some(tree) => repository.checkout_tree(tree.as_object(), Some(&mut builder))?,
                None => repository.checkout_index(None, Some(&mut builder))?,
            }
        }
        // `restore` removes what the source does not have; it keeps nothing back.
        if let (Some(top), true) = (repository.workdir(), source.is_some()) {
            for path in &extra {
                let _ = std::fs::remove_file(top.join(bytes_path(path)));
            }
        }
        index.read(true)?;
    }
    if into_index {
        for entry in &wanted {
            index.add(entry)?;
        }
        for path in &extra {
            index.remove_path(&bytes_path(path))?;
        }
        index.write()?;
    }
    Ok(0)
}

pub fn reset(context: &Context, args: &[String]) -> Outcome {
    let explicit = args.iter().any(|arg| arg == "--");
    let (options, mut paths) = split_options(args);
    let (mut kind, mut quiet) = (None, false);
    let mut words = Vec::new();
    for option in options {
        match option {
            "--soft" => kind = Some(ResetType::Soft),
            "--mixed" => kind = Some(ResetType::Mixed),
            "--hard" => kind = Some(ResetType::Hard),
            "-q" | "--quiet" => quiet = true,
            option if option.starts_with('-') => return Err(unknown_option("reset", option)),
            word => words.push(word),
        }
    }
    let repository = context.open()?;
    let target = words
        .first()
        .copied()
        .filter(|word| explicit || resolve(&repository, word).is_ok());
    let rest = words.iter().skip(usize::from(target.is_some()));
    paths.splice(0..0, rest.map(|word| (*word).to_owned()));
    if !paths.is_empty() {
        if kind.is_some() {
            return Err(Failure::Fatal(
                "Cannot do a soft, mixed or hard reset with paths.".into(),
            ));
        }
        let source = Some(target.unwrap_or("HEAD"));
        return take_paths(context, &repository, source, &paths, true, false);
    }
    let commit = commit(&repository, target.unwrap_or("HEAD"))?;
    let kind = kind.unwrap_or(ResetType::Mixed);
    repository.reset(commit.as_object(), kind, None)?;
    if !quiet && matches!(kind, ResetType::Hard) {
        println!(
            "HEAD is now at {} {}",
            &commit.id().to_string()[..7],
            commit.summary().ok().flatten().unwrap_or_default()
        );
    }
    Ok(0)
}

pub fn rm(context: &Context, args: &[String]) -> Outcome {
    let (options, mut paths) = split_options(args);
    let (mut cached, mut force, mut recursive, mut quiet) = (false, false, false, false);
    for option in options {
        match option {
            "--cached" => cached = true,
            "-f" | "--force" => force = true,
            "-r" => recursive = true,
            "-q" | "--quiet" => quiet = true,
            option if option.starts_with('-') => return Err(unknown_option("rm", option)),
            word => paths.push(word.to_owned()),
        }
    }
    let repository = context.open()?;
    let mut index = repository.index()?;
    let mut gone = BTreeSet::new();
    for path in &paths {
        let specs = context.pathspecs(&repository, std::slice::from_ref(path));
        let hits: Vec<_> = index
            .iter()
            .map(|entry| entry.path)
            .filter(|entry| specs.matches(entry))
            .collect();
        if hits.is_empty() {
            return Err(Failure::Fatal(format!(
                "pathspec '{path}' did not match any files"
            )));
        }
        let is_directory = specs
            .literal_paths()
            .is_some_and(|names| !is_tracked(&index, &bytes_path(names[0])));
        if is_directory && !recursive {
            return Err(Failure::Fatal(format!(
                "not removing '{path}' recursively without -r"
            )));
        }
        gone.extend(hits);
    }
    if !force {
        for path in &gone {
            let status = repository.status_file(&bytes_path(path))?;
            let changed = status.is_wt_modified() || status.is_index_modified();
            if (changed || status.is_index_new()) && !cached {
                return Err(Failure::Error(format!(
                    "the following file has changes: {}\n(use -f to force removal)",
                    String::from_utf8_lossy(path)
                )));
            }
        }
    }
    for path in &gone {
        let file = bytes_path(path);
        index.remove_path(&file)?;
        if let (Some(top), false) = (repository.workdir(), cached) {
            let _ = std::fs::remove_file(top.join(&file));
            let mut parent = file.parent();
            while let Some(directory) = parent.filter(|path| !path.as_os_str().is_empty()) {
                // Fails, as wanted, where something is left.
                if std::fs::remove_dir(top.join(directory)).is_err() {
                    break;
                }
                parent = directory.parent();
            }
        }
        if !quiet {
            println!("rm '{}'", String::from_utf8_lossy(path));
        }
    }
    index.write()?;
    Ok(0)
}

pub fn mv(context: &Context, args: &[String]) -> Outcome {
    let (options, mut paths) = split_options(args);
    let mut force = false;
    for option in options {
        match option {
            "-f" | "--force" => force = true,
            "-k" | "-v" | "--verbose" => {}
            option if option.starts_with('-') => return Err(unknown_option("mv", option)),
            word => paths.push(word.to_owned()),
        }
    }
    let Some((target, sources)) = paths.split_last().filter(|(_, rest)| !rest.is_empty()) else {
        return Err(Failure::Fatal("usage: git mv SOURCE… TARGET".into()));
    };
    let repository = context.open()?;
    let prefix = context.prefix(&repository);
    let place = |path: &str| bytes_path(&context.relative(&repository, &prefix, path.as_bytes()));
    let top = repository
        .workdir()
        .ok_or_else(|| Failure::Fatal("this operation must be run in a work tree".into()))?;
    let mut index = repository.index()?;
    for source in sources {
        let (from, mut to) = (place(source), place(target));
        if top.join(&to).is_dir() {
            to.push(from.file_name().unwrap_or_default());
        }
        let refuse = |why: &str| {
            Failure::Fatal(format!(
                "{why}, source={source}, destination={}",
                to.display()
            ))
        };
        let moved: Vec<_> = index
            .iter()
            .filter(|entry| bytes_path(&entry.path).starts_with(&from))
            .collect();
        if moved.is_empty() {
            return Err(refuse("not under version control"));
        }
        if top.join(&to).exists() && !force {
            return Err(refuse("destination exists"));
        }
        std::fs::rename(top.join(&from), top.join(&to))
            .map_err(|error| refuse(&format!("renaming failed: {error}")))?;
        for mut entry in moved {
            let old = bytes_path(&entry.path);
            let new = match old.strip_prefix(&from) {
                Ok(below) if !below.as_os_str().is_empty() => to.join(below),
                _ => to.clone(),
            };
            index.remove_path(&old)?;
            entry.path = crate::context::path_bytes(&new);
            index.add(&entry)?;
        }
    }
    index.write()?;
    Ok(0)
}

pub fn stash(context: &Context, args: &[String]) -> Outcome {
    let mut repository = context.open()?;
    let (action, rest) = match args.split_first() {
        Some((action, rest)) if !action.starts_with('-') => (action.as_str(), rest),
        _ => ("push", args),
    };
    let number = || -> Outcome<usize> {
        let Some(name) = rest.iter().find(|arg| !arg.starts_with('-')) else {
            return Ok(0);
        };
        let digits = name.trim_start_matches("stash@{").trim_end_matches('}');
        digits
            .parse()
            .map_err(|_| Failure::Error(format!("{name} is not a valid reference")))
    };
    // A conflict is not a missing entry: the stash is still there.
    let failed = |error: git2::Error| match error.code() {
        git2::ErrorCode::NotFound => Failure::Error("No stash entries found.".into()),
        _ => {
            if action == "pop" {
                println!("The stash entry is kept in case you need it again.");
            }
            Failure::Error(format!(
                "the stash does not fit the changes in the work tree: {}",
                error.message()
            ))
        }
    };
    match action {
        "push" | "save" => {
            let (mut flags, mut message, mut quiet) = (StashFlags::DEFAULT, None, false);
            let mut words = rest.iter();
            while let Some(word) = words.next() {
                match word.as_str() {
                    "-u" | "--include-untracked" => flags |= StashFlags::INCLUDE_UNTRACKED,
                    "-k" | "--keep-index" => flags |= StashFlags::KEEP_INDEX,
                    "-q" | "--quiet" => quiet = true,
                    "-m" | "--message" => message = words.next().cloned(),
                    first if action == "save" && !first.starts_with('-') => {
                        let others = words.by_ref().map(String::as_str);
                        let text: Vec<_> = std::iter::once(first).chain(others).collect();
                        message = Some(text.join(" "));
                    }
                    word => return Err(unknown_option("stash", word)),
                }
            }
            let who = context.signature(&repository, "COMMITTER")?;
            match repository.stash_save2(&who, message.as_deref(), Some(flags)) {
                Ok(_) if quiet => {}
                Ok(id) => {
                    let entry = repository.find_commit(id)?;
                    let text = String::from_utf8_lossy(entry.message_bytes()).into_owned();
                    println!(
                        "Saved working directory and index state {}",
                        text.trim_end()
                    );
                }
                Err(error) if error.code() == git2::ErrorCode::NotFound => {
                    if !quiet {
                        println!("No local changes to save");
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        "pop" => repository.stash_pop(number()?, None).map_err(failed)?,
        "apply" => repository.stash_apply(number()?, None).map_err(failed)?,
        "drop" => repository.stash_drop(number()?).map_err(failed)?,
        "list" => repository.stash_foreach(|at, message, _| {
            println!("stash@{{{at}}}: {message}");
            true
        })?,
        other => return Err(unknown_option("stash", other)),
    }
    Ok(0)
}

pub fn tag(context: &Context, args: &[String]) -> Outcome {
    let repository = context.open()?;
    let (mut delete, mut message, mut words) = (false, None, Vec::new());
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-l" | "--list" | "-a" => {}
            "-d" | "--delete" => delete = true,
            "-m" => message = args.next(),
            option if option.starts_with('-') => return Err(unknown_option("tag", option)),
            word => words.push(word),
        }
    }
    match words[..] {
        [] => {
            for name in repository.tag_names(None)?.iter().flatten() {
                println!("{name}");
            }
        }
        [name] if delete => repository.tag_delete(name)?,
        [name] | [name, _] => {
            let target = commit(&repository, words.get(1).copied().unwrap_or("HEAD"))?;
            match message {
                Some(text) => {
                    let who = context.signature(&repository, "COMMITTER")?;
                    let text = git2::message_prettify(text, None)?;
                    repository.tag(name, target.as_object(), &who, &text, false)?;
                }
                None => {
                    repository.tag_lightweight(name, target.as_object(), false)?;
                }
            }
        }
        _ => return Err(Failure::Fatal("usage: git tag [NAME [COMMIT]]".into())),
    }
    Ok(0)
}

/// `git clean`: files Git does not know, never without `-f` or `-n`.
pub fn clean(context: &Context, args: &[String]) -> Outcome {
    let (options, mut paths) = split_options(args);
    let (mut force, mut dry, mut directories, mut ignored) = (false, false, false, false);
    let mut quiet = false;
    for option in options {
        match option {
            "-f" | "--force" => force = true,
            "-n" | "--dry-run" => dry = true,
            "-d" => directories = true,
            "-x" => ignored = true,
            "-q" | "--quiet" => quiet = true,
            option if option.starts_with('-') => return Err(unknown_option("clean", option)),
            word => paths.push(word.to_owned()),
        }
    }
    if !force && !dry {
        return Err(Failure::Fatal(
            "clean.requireForce is true and -f not given: refusing to clean".into(),
        ));
    }
    let repository = context.open()?;
    let Some(top) = repository.workdir() else {
        return Ok(0);
    };
    let specs = if paths.is_empty() {
        Pathspecs::default()
    } else {
        context.pathspecs(&repository, &paths)
    };
    let index = repository.index()?;
    for (path, _) in untracked(&repository, &specs, false, ignored)? {
        // Without `-d`, a directory without any tracked file stays.
        let parent = path.iter().rposition(|byte| *byte == b'/');
        if let (Some(end), false) = (parent, directories) {
            if index.find_prefix(bytes_path(&path[..=end])).is_err() {
                continue;
            }
        }
        let shown = String::from_utf8_lossy(&path).into_owned();
        if dry {
            println!("Would remove {shown}");
            continue;
        }
        let file = bytes_path(&path);
        if std::fs::remove_file(top.join(&file)).is_ok() && !quiet {
            println!("Removing {shown}");
        }
        let mut parent = file.parent();
        while let Some(directory) = parent.filter(|path| !path.as_os_str().is_empty()) {
            if std::fs::remove_dir(top.join(directory)).is_err() {
                break;
            }
            parent = directory.parent();
        }
    }
    Ok(0)
}
