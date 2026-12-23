//! Linked work trees.

use std::path::{Path, PathBuf};

use git2::build::CheckoutBuilder;
use git2::{Oid, Repository};

use crate::context::Context;
use crate::repository::{plain, resolve};
use crate::{unknown_option, Failure, Outcome};

pub fn worktree(context: &Context, args: &[String]) -> Outcome {
    let Some((action, rest)) = args.split_first() else {
        return Err(Failure::Fatal(
            "usage: git worktree add|list|remove|prune".into(),
        ));
    };
    match action.as_str() {
        "add" => add(context, rest),
        "list" => list(context, rest),
        "remove" => remove(context, rest),
        "prune" => prune(&context.open()?),
        other => Err(unknown_option("worktree", other)),
    }
}

fn add(context: &Context, args: &[String]) -> Outcome {
    let (mut detach, mut force, mut checkout, mut branch) = (false, false, true, None);
    let mut words = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--detach" | "-d" => detach = true,
            "--force" | "-f" => force = true,
            "--no-checkout" => checkout = false,
            "--quiet" | "-q" => {}
            "-b" => branch = args.next(),
            option if option.starts_with('-') => {
                return Err(unknown_option("worktree add", option))
            }
            word => words.push(word),
        }
    }
    let (path, revision) = match words[..] {
        [path] => (path, "HEAD"),
        [path, revision] => (path, revision),
        _ => {
            return Err(Failure::Fatal(
                "usage: git worktree add PATH [COMMIT]".into(),
            ))
        }
    };
    let repository = context.open()?;
    let invalid = || Failure::Fatal(format!("invalid reference: {revision}"));
    let commit = resolve(&repository, revision)
        .and_then(|oid| repository.find_object(oid, None))
        .and_then(|object| object.peel_to_commit())
        .map_err(|_| invalid())?;
    let path = context.cwd.join(path);
    if path
        .read_dir()
        .is_ok_and(|mut entries| entries.next().is_some())
        || path.is_file()
    {
        return Err(Failure::Fatal(format!(
            "'{}' already exists",
            path.display()
        )));
    }
    let head = match branch {
        Some(name) => {
            repository.branch(name, &commit, false)?;
            format!("ref: refs/heads/{name}")
        }
        None if !detach
            && repository
                .find_branch(revision, git2::BranchType::Local)
                .is_ok() =>
        {
            format!("ref: refs/heads/{revision}")
        }
        None => commit.id().to_string(),
    };
    std::fs::create_dir_all(&path)?;
    let path = path.canonicalize()?;
    // A forced add replaces the record of a work tree that is gone.
    if let Some(record) = record_of(&repository, &path) {
        if !force {
            return Err(Failure::Fatal(format!(
                "'{}' is a missing but already registered worktree",
                path.display()
            )));
        }
        std::fs::remove_dir_all(record)?;
    }
    let records = repository.commondir().join("worktrees");
    std::fs::create_dir_all(&records)?;
    let name = path.file_name().map_or("worktree".into(), |name| {
        name.to_string_lossy().into_owned()
    });
    let mut number = 0;
    let record = loop {
        let candidate = match number {
            0 => records.join(&name),
            number => records.join(format!("{name}{number}")),
        };
        // Creating the directory reserves the name against a parallel run.
        match std::fs::create_dir(&candidate) {
            Ok(()) => break candidate,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => number += 1,
            Err(error) => return Err(error.into()),
        }
    };
    let record = record.canonicalize()?;
    let made = (|| -> Outcome<()> {
        std::fs::write(record.join("commondir"), "../..\n")?;
        std::fs::write(
            record.join("gitdir"),
            format!("{}\n", path.join(".git").display()),
        )?;
        std::fs::write(record.join("HEAD"), format!("{head}\n"))?;
        std::fs::write(path.join(".git"), format!("gitdir: {}\n", record.display()))?;
        let linked = Repository::open(&path)?;
        let mut index = linked.index()?;
        index.read_tree(&commit.tree()?)?;
        index.write()?;
        if checkout {
            linked.checkout_head(Some(CheckoutBuilder::new().force()))?;
        }
        Ok(())
    })();
    if made.is_err() {
        let _ = std::fs::remove_dir_all(&record);
        let _ = std::fs::remove_file(path.join(".git"));
    }
    made?;
    Ok(0)
}

/// Every record below `worktrees/` with the work tree it belongs to.
fn records(repository: &Repository) -> Vec<(PathBuf, PathBuf)> {
    let Ok(entries) = repository.commondir().join("worktrees").read_dir() else {
        return Vec::new();
    };
    let mut found: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let link = std::fs::read_to_string(entry.path().join("gitdir")).ok()?;
            let link = entry.path().join(link.trim_end());
            Some((entry.path(), link.parent()?.to_path_buf()))
        })
        .collect();
    found.sort();
    found
}

fn record_of(repository: &Repository, path: &Path) -> Option<PathBuf> {
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| plain(path));
    records(repository)
        .into_iter()
        .find(|(_, tree)| real(tree) == real(path))
        .map(|(record, _)| record)
}

fn list(context: &Context, args: &[String]) -> Outcome {
    let (mut porcelain, mut nul) = (false, false);
    for arg in args {
        match arg.as_str() {
            "--porcelain" => porcelain = true,
            "-z" => nul = true,
            option => return Err(unknown_option("worktree list", option)),
        }
    }
    let repository = context.open()?;
    let main = Repository::open(repository.commondir())?;
    let mut trees = vec![(
        plain(main.workdir().unwrap_or(main.path())),
        main.path().to_path_buf(),
        main.is_bare(),
    )];
    trees.extend(
        records(&repository)
            .into_iter()
            .map(|(record, tree)| (tree, record, false)),
    );
    let end = if nul { '\0' } else { '\n' };
    let mut out = String::new();
    for (tree, record, bare) in trees {
        let head = std::fs::read_to_string(record.join("HEAD")).unwrap_or_default();
        let head = head.trim_end();
        let branch = head.strip_prefix("ref: ");
        let oid = match branch {
            Some(name) => main
                .find_reference(name)
                .ok()
                .and_then(|found| found.target()),
            None => Oid::from_str(head).ok(),
        }
        .unwrap_or(Oid::ZERO_SHA1);
        let shown = tree.display();
        if !porcelain {
            let state = match branch {
                _ if bare => "(bare)".to_owned(),
                Some(name) => format!("[{}]", name.trim_start_matches("refs/heads/")),
                None => "(detached HEAD)".to_owned(),
            };
            out.push_str(&format!("{shown}  {} {state}\n", &oid.to_string()[..7]));
            continue;
        }
        out.push_str(&format!("worktree {shown}{end}"));
        if bare {
            out.push_str(&format!("bare{end}"));
        } else {
            out.push_str(&format!("HEAD {oid}{end}"));
            match branch {
                Some(name) => out.push_str(&format!("branch {name}{end}")),
                None => out.push_str(&format!("detached{end}")),
            }
        }
        if let Ok(reason) = std::fs::read_to_string(record.join("locked")) {
            let reason = reason.trim();
            let space = if reason.is_empty() { "" } else { " " };
            out.push_str(&format!("locked{space}{reason}{end}"));
        } else if !bare && !tree.join(".git").exists() {
            out.push_str(&format!(
                "prunable gitdir file points to non-existent location{end}"
            ));
        }
        out.push(end);
    }
    crate::context::print(out.as_bytes())?;
    Ok(0)
}

fn remove(context: &Context, args: &[String]) -> Outcome {
    let force = args.iter().any(|arg| arg == "--force" || arg == "-f");
    let words: Vec<_> = args.iter().filter(|arg| !arg.starts_with('-')).collect();
    let [path] = words[..] else {
        return Err(Failure::Fatal(
            "usage: git worktree remove [--force] PATH".into(),
        ));
    };
    let repository = context.open()?;
    let path = context.cwd.join(path);
    let record = record_of(&repository, &path)
        .ok_or_else(|| Failure::Fatal(format!("'{}' is not a working tree", path.display())))?;
    if record.join("locked").exists() && args.iter().filter(|arg| *arg == "--force").count() < 2 {
        return Err(Failure::Fatal("cannot remove a locked working tree".into()));
    }
    if path.exists() {
        if !force {
            let linked = Repository::open(&path)?;
            let mut options = git2::StatusOptions::new();
            options.include_untracked(true);
            if !linked.statuses(Some(&mut options))?.is_empty() {
                return Err(Failure::Fatal(format!(
                    "'{}' contains modified or untracked files, use --force to delete it",
                    path.display()
                )));
            }
        }
        std::fs::remove_dir_all(&path)?;
    }
    std::fs::remove_dir_all(record)?;
    Ok(0)
}

fn prune(repository: &Repository) -> Outcome {
    for (record, tree) in records(repository) {
        if !tree.join(".git").exists() && !record.join("locked").exists() {
            std::fs::remove_dir_all(record)?;
        }
    }
    Ok(0)
}
