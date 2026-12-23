//! The index and the files of the work tree.

use std::collections::BTreeSet;

use git2::build::CheckoutBuilder;
use git2::{
    AttrCheckFlags, AttrValue, DiffOptions, IndexEntry, IndexTime, Oid, Repository, Status,
    StatusOptions, StatusShow,
};

use crate::context::{bytes_path, print, push_path, read_paths, Context};
use crate::pathspec::Pathspecs;
use crate::{repository, unknown_option, Failure, Outcome};

const ASSUME_UNCHANGED: u16 = 0x8000;
const SKIP_WORKTREE: u16 = 1 << 14;

/// Options up to `--`, everything after it, and words before it.
pub fn split_options(args: &[String]) -> (Vec<&str>, Vec<String>) {
    let (before, after) = match args.iter().position(|arg| arg == "--") {
        Some(at) => (&args[..at], &args[at + 1..]),
        None => (args, &[][..]),
    };
    (before.iter().map(String::as_str).collect(), after.to_vec())
}

pub fn ls_files(context: &Context, args: &[String]) -> Outcome {
    let (options, mut paths) = split_options(args);
    let (mut nul, mut cached, mut others, mut ignored) = (false, false, false, false);
    let (mut standard, mut stage, mut tags, mut lower) = (false, false, false, false);
    let (mut modified, mut deleted, mut must_match, mut full) = (false, false, false, false);
    let mut words = Vec::new();
    for option in options {
        match option {
            "-z" => nul = true,
            "-c" | "--cached" => cached = true,
            "-o" | "--others" => others = true,
            "-i" | "--ignored" => ignored = true,
            "-m" | "--modified" => modified = true,
            "-d" | "--deleted" => deleted = true,
            "-s" | "--stage" => stage = true,
            "-t" => tags = true,
            "-v" => (tags, lower) = (true, true),
            "--exclude-standard" => standard = true,
            "--error-unmatch" => must_match = true,
            "--full-name" => full = true,
            option if option.starts_with('-') => return Err(unknown_option("ls-files", option)),
            word => words.push(word.to_owned()),
        }
    }
    paths.splice(0..0, words);
    let repository = context.open()?;
    let prefix = context.prefix(&repository);
    // Without a path it lists the current directory.
    let here = [".".to_owned()];
    let specs = if paths.is_empty() && !prefix.is_empty() {
        context.pathspecs(&repository, &here)
    } else {
        context.pathspecs(&repository, &paths)
    };
    let mut out = Vec::new();
    let mut hits = 0;
    let mut show = |head: &str, path: &[u8]| {
        hits += 1;
        out.extend(head.bytes());
        let path = path
            .strip_prefix(prefix.as_bytes())
            .filter(|_| !full)
            .unwrap_or(path);
        push_path(&mut out, path, nul);
    };
    if others {
        for (path, _) in untracked(&repository, &specs, ignored, !standard)? {
            show(if tags { "? " } else { "" }, &path);
        }
    }
    if cached || stage || !(others || modified || deleted) {
        let mut entries: Vec<_> = repository.index()?.iter().collect();
        // libgit2 follows the file system, which may ignore case.
        entries.sort_by(|a, b| (&a.path, entry_stage(a)).cmp(&(&b.path, entry_stage(b))));
        for entry in entries {
            if !specs.matches(&entry.path) {
                continue;
            }
            let mut head = String::new();
            if tags {
                let tag = if entry.flags_extended & SKIP_WORKTREE != 0 {
                    'S'
                } else if entry_stage(&entry) != 0 {
                    'M'
                } else {
                    'H'
                };
                let assumed = lower && entry.flags & ASSUME_UNCHANGED != 0;
                head.push(if assumed {
                    tag.to_ascii_lowercase()
                } else {
                    tag
                });
                head.push(' ');
            }
            if stage {
                let number = entry_stage(&entry);
                head.push_str(&format!("{:06o} {} {number}\t", entry.mode, entry.id));
            }
            show(&head, &entry.path);
        }
    }
    if modified || deleted {
        let mut options = DiffOptions::new();
        let diff = repository.diff_index_to_workdir(None, Some(&mut options))?;
        let changed: BTreeSet<_> = diff
            .deltas()
            .filter(|delta| modified || delta.status() == git2::Delta::Deleted)
            .map(|delta| delta.old_file().path_bytes().unwrap_or_default().to_vec())
            .collect();
        for path in changed.iter().filter(|path| specs.matches(path)) {
            show(if tags { "C " } else { "" }, path);
        }
    }
    if must_match && hits == 0 && !paths.is_empty() {
        return Err(Failure::Error(format!(
            "pathspec '{}' did not match any file(s) known to git",
            paths[0]
        )));
    }
    print(&out)?;
    Ok(0)
}

/// `path` has to be relative; the top itself is not tracked.
pub fn is_tracked(index: &git2::Index, path: &std::path::Path) -> bool {
    !path.as_os_str().is_empty() && path.is_relative() && index.get_path(path, 0).is_some()
}

fn entry_stage(entry: &IndexEntry) -> u16 {
    (entry.flags >> 12) & 3
}

/// Files Git does not track, with whether they are ignored, in path order.
///
/// `only_ignored` lists the ignored ones; `all` lists both kinds.
pub fn untracked(
    repository: &Repository,
    specs: &Pathspecs,
    only_ignored: bool,
    all: bool,
) -> Outcome<Vec<(Vec<u8>, bool)>> {
    // Named files are looked at one by one instead of walking the whole tree.
    if let Some(names) = specs.literal_paths() {
        let top = repository
            .workdir()
            .ok_or_else(|| Failure::Fatal("this operation must be run in a work tree".into()))?;
        let index = repository.index()?;
        let files = names.iter().all(|name| {
            std::fs::symlink_metadata(top.join(bytes_path(name)))
                .map_or(true, |data| !data.is_dir())
                && !name.is_empty()
        });
        if files {
            let mut found = BTreeSet::new();
            for name in names {
                let path = bytes_path(name);
                if std::fs::symlink_metadata(top.join(&path)).is_err() || is_tracked(&index, &path)
                {
                    continue;
                }
                let ignored = repository.is_path_ignored(&path)?;
                if all || ignored == only_ignored {
                    found.insert((name.to_vec(), ignored));
                }
            }
            return Ok(found.into_iter().collect());
        }
    }
    let mut options = StatusOptions::new();
    options
        .show(StatusShow::Workdir)
        // Also for the ignored ones, which may lie in an untracked directory.
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(only_ignored || all)
        .recurse_ignored_dirs(only_ignored || all)
        .exclude_submodules(true)
        .no_refresh(true);
    let mut found = BTreeSet::new();
    for entry in repository.statuses(Some(&mut options))?.iter() {
        let ignored = entry.status().contains(Status::IGNORED);
        let wanted = if all {
            ignored || entry.status().contains(Status::WT_NEW)
        } else if only_ignored {
            ignored
        } else {
            entry.status().contains(Status::WT_NEW)
        };
        if wanted && specs.matches(entry.path_bytes()) {
            found.insert((entry.path_bytes().to_vec(), ignored));
        }
    }
    Ok(found.into_iter().collect())
}

pub fn add(context: &Context, args: &[String]) -> Outcome {
    let (options, mut paths) = split_options(args);
    let (mut all, mut update, mut force) = (false, false, false);
    let mut words = Vec::new();
    for option in options {
        match option {
            "-A" | "--all" => all = true,
            "-u" | "--update" => update = true,
            "-f" | "--force" => force = true,
            "-v" | "--verbose" => {}
            option if option.starts_with('-') => return Err(unknown_option("add", option)),
            word => words.push(word.to_owned()),
        }
    }
    paths.splice(0..0, words);
    if paths.is_empty() && !all && !update {
        eprintln!("Nothing specified, nothing added.");
        return Ok(0);
    }
    let repository = context.open()?;
    let top = repository
        .workdir()
        .ok_or_else(|| Failure::Fatal("this operation must be run in a work tree".into()))?
        .to_path_buf();
    let specs = context.pathspecs(&repository, &paths);
    let mut index = repository.index()?;
    let mut hits = BTreeSet::new();
    let mut refused = Vec::new();

    let mut changed = BTreeSet::new();
    match specs.literal_paths() {
        // Named tracked files need no comparison of the whole tree.
        Some(names)
            if names.iter().all(|name| {
                is_tracked(&index, &bytes_path(name)) && !top.join(bytes_path(name)).is_dir()
            }) =>
        {
            changed.extend(names.into_iter().map(<[u8]>::to_vec));
        }
        _ => {
            for entry in index.iter().filter(|entry| specs.matches(&entry.path)) {
                hits.insert(entry.path.clone());
            }
            let mut options = DiffOptions::new();
            options.include_typechange(true);
            let diff = repository.diff_index_to_workdir(Some(&index), Some(&mut options))?;
            for delta in diff.deltas() {
                let path = delta.old_file().path_bytes().unwrap_or_default();
                if specs.matches(path) {
                    changed.insert(path.to_vec());
                }
            }
        }
    }
    hits.extend(changed.iter().cloned());
    if !update {
        let wanted = untracked(&repository, &specs, false, !paths.is_empty())?;
        let literal = specs.literal_paths();
        for (path, ignored) in wanted {
            if ignored && !force {
                let named = literal
                    .as_ref()
                    .is_some_and(|names| names.contains(&&path[..]));
                if named {
                    refused.push(path);
                }
                continue;
            }
            hits.insert(path.clone());
            changed.insert(path);
        }
    }
    for name in specs.literal_paths().unwrap_or_default() {
        let covered = Pathspecs::new(&[String::from_utf8_lossy(name).into_owned()], "", true);
        let known = hits.iter().any(|path| covered.matches(path))
            || refused.iter().any(|path| covered.matches(path))
            || top.join(bytes_path(name)).is_dir();
        if !(known || all && name.is_empty()) {
            return Err(Failure::Fatal(format!(
                "pathspec '{}' did not match any files",
                String::from_utf8_lossy(name)
            )));
        }
    }
    for path in changed {
        let path = bytes_path(&path);
        match std::fs::symlink_metadata(top.join(&path)) {
            Ok(data) if !data.is_dir() => index.add_path(&path)?,
            // Gone, or a directory took its place.
            _ => {
                if is_tracked(&index, &path) {
                    index.remove_path(&path)?;
                }
            }
        }
    }
    index.write()?;
    if !refused.is_empty() {
        eprintln!("The following paths are ignored by one of your .gitignore files:");
        for path in refused {
            eprintln!("{}", String::from_utf8_lossy(&path));
        }
        return Err(Failure::Quiet(1));
    }
    Ok(0)
}

pub fn update_index(context: &Context, args: &[String]) -> Outcome {
    let repository = context.open()?;
    let mut index = repository.index()?;
    let (mut remove, mut code) = (false, 0);
    let mut words = args.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--add" | "--" | "-q" => {}
            // An index in one file is what this Git writes.
            "--split-index" | "--no-split-index" => {}
            "--force-remove" | "--remove" => remove = true,
            "--cacheinfo" => {
                let bad = || Failure::Fatal("--cacheinfo needs MODE,OBJECT,PATH".into());
                let first = words.next().ok_or_else(bad)?;
                let parts: Vec<String> = if first.contains(',') {
                    first.splitn(3, ',').map(str::to_owned).collect()
                } else {
                    let rest: Vec<_> = words.by_ref().take(2).cloned().collect();
                    [vec![first.clone()], rest].concat()
                };
                let [mode, oid, path] = parts.as_slice() else {
                    return Err(bad());
                };
                let mode = u32::from_str_radix(mode, 8).map_err(|_| bad())?;
                index.add(&IndexEntry {
                    ctime: IndexTime::new(0, 0),
                    mtime: IndexTime::new(0, 0),
                    dev: 0,
                    ino: 0,
                    mode,
                    uid: 0,
                    gid: 0,
                    file_size: 0,
                    id: Oid::from_str(oid)?,
                    flags: 0,
                    flags_extended: 0,
                    path: path.as_bytes().to_vec(),
                })?;
            }
            "--refresh" => {
                index.write()?;
                let mut options = DiffOptions::new();
                options.update_index(true).ignore_submodules(true);
                let diff = repository.diff_index_to_workdir(None, Some(&mut options))?;
                for delta in diff.deltas() {
                    code = 1;
                    let path = delta.old_file().path_bytes().unwrap_or_default();
                    println!("{}: needs update", String::from_utf8_lossy(path));
                }
                index.read(true)?;
            }
            option if option.starts_with('-') => {
                return Err(unknown_option("update-index", option))
            }
            path => {
                let prefix = context.prefix(&repository);
                let path = bytes_path(&context.relative(&repository, &prefix, path.as_bytes()));
                if remove {
                    index.remove(&path, 0)?;
                } else {
                    index.add_path(&path)?;
                }
            }
        }
    }
    index.write()?;
    Ok(code)
}

pub fn read_tree(context: &Context, args: &[String]) -> Outcome {
    let repository = context.open()?;
    let mut index = repository.index()?;
    match args {
        [empty] if empty == "--empty" => index.clear()?,
        [tree] if !tree.starts_with('-') => {
            index.read_tree(&repository::tree(&repository, tree)?)?;
        }
        _ => return Err(Failure::Fatal("usage: git read-tree TREE".into())),
    }
    index.write()?;
    Ok(0)
}

pub fn write_tree(context: &Context, _args: &[String]) -> Outcome {
    let repository = context.open()?;
    let mut index = repository.index()?;
    if index.has_conflicts() {
        return Err(Failure::Fatal(
            "git-write-tree: error building trees: there are unmerged paths".into(),
        ));
    }
    println!("{}", index.write_tree_to(&repository)?);
    Ok(0)
}

pub fn checkout_index(context: &Context, args: &[String]) -> Outcome {
    let (options, mut paths) = split_options(args);
    let (mut all, mut force, mut quiet) = (false, false, false);
    let mut words = Vec::new();
    for option in options {
        match option {
            "-a" | "--all" => all = true,
            "-f" | "--force" => force = true,
            "-q" | "--quiet" | "-u" | "--index" => quiet = quiet || option.contains('q'),
            option if option.starts_with('-') => {
                return Err(unknown_option("checkout-index", option));
            }
            word => words.push(word.to_owned()),
        }
    }
    paths.splice(0..0, words);
    let repository = context.open()?;
    let prefix = context.prefix(&repository);
    let mut builder = CheckoutBuilder::new();
    builder
        .recreate_missing(true)
        .update_index(args.iter().any(|arg| arg == "-u" || arg == "--index"))
        .disable_pathspec_match(true);
    if force {
        builder.force();
    }
    if !all {
        for path in &paths {
            builder.path(format!("{prefix}{path}"))?;
        }
        if paths.is_empty() {
            return Ok(0);
        }
    }
    repository.checkout_index(None, Some(&mut builder))?;
    Ok(0)
}

pub fn check_ignore(context: &Context, args: &[String]) -> Outcome {
    let (options, mut paths) = split_options(args);
    let (mut nul, mut stdin, mut quiet, mut no_index) = (false, false, false, false);
    for option in options {
        match option {
            "-z" => nul = true,
            "--stdin" => stdin = true,
            "-q" | "--quiet" => quiet = true,
            "--no-index" => no_index = true,
            option if option.starts_with('-') => {
                return Err(unknown_option("check-ignore", option))
            }
            word => paths.push(word.to_owned()),
        }
    }
    let repository = context.open()?;
    let prefix = context.prefix(&repository);
    let index = repository.index()?;
    let names = if stdin {
        read_paths(nul)?
    } else {
        paths.into_iter().map(String::into_bytes).collect()
    };
    let mut out = Vec::new();
    for name in names {
        let path = bytes_path(&context.relative(&repository, &prefix, &name));
        let tracked = is_tracked(&index, &path);
        if (no_index || !tracked) && repository.is_path_ignored(&path)? {
            push_path(&mut out, &name, nul);
        }
    }
    if !quiet {
        print(&out)?;
    }
    Ok(i32::from(out.is_empty()))
}

pub fn check_attr(context: &Context, args: &[String]) -> Outcome {
    let (options, mut paths) = split_options(args);
    let (mut nul, mut stdin) = (false, false);
    let mut words = Vec::new();
    for option in options {
        match option {
            "-z" => nul = true,
            "--stdin" => stdin = true,
            option if option.starts_with('-') => return Err(unknown_option("check-attr", option)),
            word => words.push(word),
        }
    }
    let Some((&attribute, rest)) = words.split_first() else {
        return Err(Failure::Fatal("no attribute specified".into()));
    };
    paths.splice(0..0, rest.iter().map(|word| (*word).to_owned()));
    let repository = context.open()?;
    let prefix = context.prefix(&repository);
    let names = if stdin {
        read_paths(nul)?
    } else {
        paths.into_iter().map(String::into_bytes).collect()
    };
    let mut out = Vec::new();
    for name in names {
        let path = bytes_path(&context.relative(&repository, &prefix, &name));
        let value = repository.get_attr_bytes(&path, attribute, AttrCheckFlags::FILE_THEN_INDEX)?;
        let value = match AttrValue::from_bytes(value) {
            AttrValue::True => b"set".to_vec(),
            AttrValue::False => b"unset".to_vec(),
            AttrValue::String(text) => text.as_bytes().to_vec(),
            AttrValue::Bytes(text) => text.to_vec(),
            AttrValue::Unspecified => b"unspecified".to_vec(),
        };
        if nul {
            for field in [&name[..], attribute.as_bytes(), &value] {
                out.extend(field);
                out.push(0);
            }
        } else {
            out.extend(crate::context::quoted(&name));
            out.extend(format!(": {attribute}: ").bytes());
            out.extend(value);
            out.push(b'\n');
        }
    }
    print(&out)?;
    Ok(0)
}
