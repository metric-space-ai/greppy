//! Objects and commits.

use std::io::{BufRead, Write};
use std::path::Path;

use git2::{Commit, DiffOptions, ObjectType, Oid, Repository, Revwalk, Sort, Time, Tree};

use crate::changes::{commit_diff, Style};
use crate::context::{print, push_path, Context};
use crate::files::split_options;
use crate::pathspec::Pathspecs;
use crate::{repository, unknown_option, Failure, Outcome};

pub fn cat_file(context: &Context, args: &[String]) -> Outcome {
    let repository = context.open()?;
    let odb = repository.odb()?;
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [mode @ ("--batch" | "--batch-check")] => {
            let mut stdout = std::io::stdout().lock();
            // Answered line by line: the caller may wait for each object.
            for line in std::io::stdin().lock().lines() {
                let line = line?;
                let object = repository::resolve(&repository, &line)
                    .ok()
                    .and_then(|oid| odb.read(oid).ok());
                match object {
                    Some(object) => {
                        let (id, kind, size) = (object.id(), object.kind(), object.len());
                        writeln!(stdout, "{id} {} {size}", kind.str())?;
                        if mode == "--batch" {
                            stdout.write_all(object.data())?;
                            stdout.write_all(b"\n")?;
                        }
                    }
                    None => writeln!(stdout, "{line} missing")?,
                }
                stdout.flush()?;
            }
            Ok(0)
        }
        ["-e", name] => match repository.revparse_single(name) {
            Ok(object) if odb.exists(object.id()) => Ok(0),
            Ok(_) => Err(Failure::Quiet(1)),
            Err(_) if name.len() == 40 => Err(Failure::Quiet(1)),
            Err(_) => Err(Failure::Fatal(format!("Not a valid object name {name}"))),
        },
        [option @ ("-t" | "-s" | "-p"), name] | [option @ ("blob" | "tree" | "commit"), name] => {
            let bad = || Failure::Fatal(format!("Not a valid object name {name}"));
            let object = repository.revparse_single(name).map_err(|_| bad())?;
            let object = match option {
                "blob" => object
                    .peel(ObjectType::Blob)
                    .map_err(|_| Failure::Fatal(format!("git cat-file {name}: bad file")))?,
                "tree" => object.peel(ObjectType::Tree)?,
                "commit" => object.peel(ObjectType::Commit)?,
                _ => object,
            };
            let data = odb.read(object.id()).map_err(|_| bad())?;
            match option {
                "-t" => println!("{}", data.kind().str()),
                "-s" => println!("{}", data.len()),
                "-p" if data.kind() == ObjectType::Tree => {
                    return ls_tree(
                        context,
                        &["--full-tree".to_owned(), object.id().to_string()],
                    );
                }
                _ => print(data.data())?,
            }
            Ok(0)
        }
        _ => Err(Failure::Fatal(
            "usage: git cat-file (-e | -p | -t | -s | TYPE) OBJECT, or --batch".into(),
        )),
    }
}

pub fn hash_object(context: &Context, args: &[String]) -> Outcome {
    let (options, mut paths) = split_options(args);
    let (mut write, mut stdin, mut filters) = (false, false, true);
    for option in options {
        match option {
            "-w" => write = true,
            "--stdin" => stdin = true,
            "--no-filters" => filters = false,
            option if option.starts_with('-') => return Err(unknown_option("hash-object", option)),
            word => paths.push(word.to_owned()),
        }
    }
    let repository = if write {
        Some(context.open()?)
    } else {
        context.open().ok()
    };
    let store = |data: &[u8]| -> Outcome<Oid> {
        Ok(match &repository {
            Some(repository) if write => repository.blob(data)?,
            _ => Oid::hash_object(ObjectType::Blob, data)?,
        })
    };
    let mut out = String::new();
    if stdin {
        use std::io::Read;
        let mut data = Vec::new();
        std::io::stdin().lock().read_to_end(&mut data)?;
        out.push_str(&format!("{}\n", store(&data)?));
    }
    for path in paths {
        let file = context.cwd.join(&path);
        let inside = repository
            .as_ref()
            .filter(|_| filters && write)
            .and_then(|repository| {
                let top = repository.workdir()?.canonicalize().ok()?;
                let below = file
                    .canonicalize()
                    .ok()?
                    .strip_prefix(top)
                    .ok()?
                    .to_path_buf();
                Some((repository, below))
            });
        let oid = match inside {
            // Applies line-end conversion like Git.
            Some((repository, below)) => repository.blob_path(&below)?,
            None => store(&std::fs::read(&file).map_err(|error| {
                Failure::Fatal(format!("could not open '{path}' for reading: {error}"))
            })?)?,
        };
        out.push_str(&format!("{oid}\n"));
    }
    print!("{out}");
    Ok(0)
}

pub fn ls_tree(context: &Context, args: &[String]) -> Outcome {
    let mut show = TreeListing::default();
    let (options, mut paths) = split_options(args);
    let (mut name, mut full) = (None, false);
    for option in options {
        match option {
            "-r" => show.recursive = true,
            "-t" => show.trees = true,
            "-d" => (show.only_trees, show.trees) = (true, true),
            "-z" => show.nul = true,
            "-l" | "--long" => show.sizes = true,
            "--name-only" | "--name-status" => show.names = true,
            "--full-tree" => full = true,
            "--full-name" => {}
            option if option.starts_with('-') => return Err(unknown_option("ls-tree", option)),
            word if name.is_none() => name = Some(word),
            word => paths.push(word.to_owned()),
        }
    }
    let name = name.ok_or_else(|| Failure::Fatal("usage: git ls-tree TREE [PATH…]".into()))?;
    let repository = context.open()?;
    show.prefix = if full {
        String::new()
    } else {
        context.prefix(&repository)
    };
    let prefix = &show.prefix;
    if paths.is_empty() && !prefix.is_empty() {
        paths.push("./".to_owned());
    }
    // Paths of ls-tree are plain names, never patterns.
    show.specs = Pathspecs::new(&paths, prefix, true);
    show.children = paths
        .iter()
        .filter(|path| path.ends_with('/'))
        .map(|path| crate::pathspec::resolve(prefix, path).into_bytes())
        .collect();
    show.walk(&repository, &repository::tree(&repository, name)?, &[])?;
    print(&show.out)?;
    Ok(0)
}

#[derive(Default)]
struct TreeListing {
    recursive: bool,
    trees: bool,
    only_trees: bool,
    nul: bool,
    sizes: bool,
    names: bool,
    specs: Pathspecs,
    /// Directories named with a trailing slash: their content is wanted.
    children: Vec<Vec<u8>>,
    /// The current directory; paths are shown relative to it.
    prefix: String,
    out: Vec<u8>,
}

impl TreeListing {
    fn walk(&mut self, repository: &Repository, tree: &Tree<'_>, parent: &[u8]) -> Outcome<()> {
        let odb = repository.odb()?;
        for entry in tree {
            let path = [parent, entry.name_bytes()].concat();
            let is_tree = entry.kind() == Some(ObjectType::Tree);
            let named = self.specs.matches(&path);
            // Something further down was named, or everything below is wanted.
            let above = is_tree && !named && self.specs.reaches_into(&path);
            let descend =
                is_tree && (above || named && (self.recursive || self.children.contains(&path)));
            if !named && !descend {
                continue;
            }
            let listed = if descend {
                self.trees && (self.recursive || named)
            } else {
                is_tree || !self.only_trees
            };
            if listed {
                self.line(&odb, &entry, &path)?;
            }
            if descend {
                let below = repository.find_tree(entry.id())?;
                self.walk(repository, &below, &[&path[..], b"/"].concat())?;
            }
        }
        Ok(())
    }

    fn line(
        &mut self,
        odb: &git2::Odb<'_>,
        entry: &git2::TreeEntry<'_>,
        path: &[u8],
    ) -> Outcome<()> {
        if !self.names {
            let kind = entry.kind().unwrap_or(ObjectType::Commit);
            let text = format!("{:06o} {} {}", entry.filemode_raw(), kind.str(), entry.id());
            self.out.extend(text.bytes());
            if self.sizes {
                let size = if kind == ObjectType::Blob {
                    odb.read_header(entry.id())?.0.to_string()
                } else {
                    "-".to_owned()
                };
                self.out.extend(format!(" {size:>7}").bytes());
            }
            self.out.push(b'\t');
        }
        let path = path.strip_prefix(self.prefix.as_bytes()).unwrap_or(path);
        push_path(&mut self.out, path, self.nul);
        Ok(())
    }
}

pub fn commit_tree(context: &Context, args: &[String]) -> Outcome {
    let repository = context.open()?;
    let (mut tree, mut parents, mut message) = (None, Vec::new(), String::new());
    let mut words = args.iter();
    while let Some(word) = words.next() {
        let mut value = || {
            words
                .next()
                .ok_or_else(|| Failure::Fatal(format!("no value given for {word}")))
        };
        match word.as_str() {
            "-p" => parents.push(find_commit(&repository, value()?)?),
            "-m" => {
                if !message.is_empty() {
                    message.push('\n');
                }
                message.push_str(value()?);
                if !message.ends_with('\n') {
                    message.push('\n');
                }
            }
            "--no-gpg-sign" => {}
            option if option.starts_with('-') => return Err(unknown_option("commit-tree", option)),
            name => tree = Some(repository::tree(&repository, name)?),
        }
    }
    let tree = tree.ok_or_else(|| Failure::Fatal("commit-tree needs a tree".into()))?;
    if !args.iter().any(|arg| arg == "-m") {
        use std::io::Read;
        std::io::stdin().lock().read_to_string(&mut message)?;
    }
    let author = context.signature(&repository, "AUTHOR")?;
    let committer = context.signature(&repository, "COMMITTER")?;
    let parents: Vec<&Commit<'_>> = parents.iter().collect();
    let oid = repository.commit(None, &author, &committer, &message, &tree, &parents)?;
    println!("{oid}");
    Ok(0)
}

fn find_commit<'a>(repository: &'a Repository, name: &str) -> Outcome<Commit<'a>> {
    repository::resolve(repository, name)
        .and_then(|oid| repository.find_object(oid, None))
        .and_then(|object| object.peel_to_commit())
        .map_err(|_| Failure::Fatal(format!("bad revision '{name}'")))
}

pub fn commit(context: &Context, args: &[String]) -> Outcome {
    let (mut quiet, mut empty, mut amend, mut all) = (false, false, false, false);
    let mut message: Option<String> = None;
    let mut words = args.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "-q" | "--quiet" => quiet = true,
            "--allow-empty" => empty = true,
            "--amend" => amend = true,
            "-a" | "--all" => all = true,
            "-m" | "--message" => {
                let text = words
                    .next()
                    .ok_or_else(|| Failure::Fatal("no message given".into()))?;
                message = Some(match message {
                    Some(before) => format!("{before}\n\n{text}"),
                    None => text.clone(),
                });
            }
            "--no-verify" | "-n" | "--no-gpg-sign" | "--no-edit" => {}
            option => return Err(unknown_option("commit", option)),
        }
    }
    if all {
        crate::files::add(context, &["-u".to_owned()])?;
    }
    let repository = context.open()?;
    let head = repository
        .head()
        .ok()
        .and_then(|head| head.peel_to_commit().ok());
    let mut index = repository.index()?;
    if index.has_conflicts() {
        return Err(Failure::Fatal(
            "there are unmerged files; resolve them first".into(),
        ));
    }
    let tree = repository.find_tree(index.write_tree_to(&repository)?)?;
    let unchanged = match &head {
        Some(head) => head.tree_id() == tree.id(),
        None => tree.is_empty(),
    };
    if unchanged && !empty && !amend {
        println!("nothing to commit, working tree clean");
        return Err(Failure::Quiet(1));
    }
    let now_empty = head
        .as_ref()
        .and_then(|head| head.parent(0).ok())
        .is_some_and(|parent| parent.tree_id() == tree.id());
    if amend && now_empty && !empty {
        println!("On branch {}\nNo changes", branch_name(&repository)?);
        return Err(Failure::Quiet(1));
    }
    let message = match (message, &head) {
        (Some(message), _) => git2::message_prettify(&message, None)?,
        (None, Some(head)) if amend => head.message_raw().unwrap_or_default().to_owned(),
        _ => {
            return Err(Failure::Fatal(
                "greppy's built-in git opens no editor; give the message with -m".into(),
            ))
        }
    };
    if message.trim().is_empty() {
        return Err(Failure::Fatal(
            "Aborting commit due to empty commit message.".into(),
        ));
    }
    let committer = context.signature(&repository, "COMMITTER")?;
    let author = match &head {
        Some(head) if amend => head.author().to_owned(),
        _ => context.signature(&repository, "AUTHOR")?,
    };
    let parents: Vec<Commit<'_>> = match head {
        Some(head) if amend => head.parents().collect(),
        Some(head) => vec![head],
        None => Vec::new(),
    };
    let parents: Vec<&Commit<'_>> = parents.iter().collect();
    let subject = message.lines().next().unwrap_or_default();
    let oid = if amend {
        // `commit` insists that the first parent is the current tip.
        let oid = repository.commit(None, &author, &committer, &message, &tree, &parents)?;
        let name = head_target(&repository)?;
        repository.reference(&name, oid, true, &format!("commit (amend): {subject}"))?;
        oid
    } else {
        repository.commit(Some("HEAD"), &author, &committer, &message, &tree, &parents)?
    };
    if !quiet {
        let name = branch_name(&repository)?;
        println!("[{name} {}] {subject}", &oid.to_string()[..7]);
    }
    Ok(0)
}

fn branch_name(repository: &Repository) -> Outcome<String> {
    let name = head_target(repository)?;
    let name = name.strip_prefix("refs/heads/");
    Ok(name.unwrap_or("detached HEAD").to_owned())
}

/// The branch `HEAD` stands for, or `HEAD` itself.
fn head_target(repository: &Repository) -> Outcome<String> {
    let head = repository.find_reference("HEAD")?;
    Ok(head.symbolic_target()?.unwrap_or("HEAD").to_owned())
}

/// Commits named by `A`, `A..B`, `^A`, `--all`; `HEAD` when none is given.
struct Walk<'a> {
    walk: Revwalk<'a>,
    limit: usize,
    named: bool,
}

impl<'a> Walk<'a> {
    fn new(repository: &'a Repository) -> Outcome<Self> {
        let mut walk = repository.revwalk()?;
        walk.set_sorting(Sort::TIME | Sort::TOPOLOGICAL)?;
        Ok(Self {
            walk,
            limit: usize::MAX,
            named: false,
        })
    }

    /// Take a word of the command line, or say that it is none for a walk.
    fn accept(
        &mut self,
        repository: &Repository,
        word: &str,
        rest: &mut dyn Iterator<Item = &'a String>,
    ) -> Outcome<bool> {
        let number = |text: &str| {
            text.parse()
                .map_err(|_| Failure::Fatal(format!("'{text}': not a number")))
        };
        match word {
            "-n" | "--max-count" => {
                self.limit = number(rest.next().map_or("", String::as_str))?;
            }
            "--all" => {
                self.walk.push_glob("refs/*")?;
                let _ = self.walk.push_head();
                self.named = true;
            }
            "--reverse" => self
                .walk
                .set_sorting(Sort::TIME | Sort::TOPOLOGICAL | Sort::REVERSE)?,
            "--topo-order" => self.walk.set_sorting(Sort::TOPOLOGICAL)?,
            "--first-parent" => self.walk.simplify_first_parent()?,
            word if word.starts_with("--max-count=") => self.limit = number(&word[12..])?,
            word if word.starts_with('-') && word[1..].parse::<usize>().is_ok() => {
                self.limit = number(&word[1..])?;
            }
            word if word.starts_with('-') => return Ok(false),
            word => {
                self.named = true;
                if let Some((from, to)) = word.split_once("..") {
                    self.walk
                        .hide(find_commit(repository, or_head(from))?.id())?;
                    self.walk.push(find_commit(repository, or_head(to))?.id())?;
                } else if let Some(from) = word.strip_prefix('^') {
                    self.walk.hide(find_commit(repository, from)?.id())?;
                } else {
                    self.walk.push(find_commit(repository, word)?.id())?;
                }
            }
        }
        Ok(true)
    }

    fn commits(mut self) -> Outcome<impl Iterator<Item = Result<Oid, git2::Error>> + 'a> {
        if !self.named {
            self.walk.push_head().map_err(|_| {
                Failure::Fatal("your current branch does not have any commits yet".into())
            })?;
        }
        Ok(self.walk.take(self.limit))
    }
}

pub fn rev_list(context: &Context, args: &[String]) -> Outcome {
    let repository = context.open()?;
    let (mut parents, mut count) = (false, false);
    let mut walk = Walk::new(&repository)?;
    let mut words = args.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--parents" => parents = true,
            "--count" => count = true,
            "--" => {}
            word => {
                if !walk.accept(&repository, word, &mut words)? {
                    return Err(unknown_option("rev-list", word));
                }
            }
        }
    }
    let mut out = String::new();
    let mut number = 0;
    for oid in walk.commits()? {
        let oid = oid?;
        number += 1;
        if count {
            continue;
        }
        out.push_str(&oid.to_string());
        if parents {
            for parent in repository.find_commit(oid)?.parent_ids() {
                out.push_str(&format!(" {parent}"));
            }
        }
        out.push('\n');
    }
    if count {
        out = format!("{number}\n");
    }
    print(out.as_bytes())?;
    Ok(0)
}

/// `--format=…`; `None` is the usual block with author and date.
#[derive(Default)]
struct Format(Option<String>);

impl Format {
    fn accept(&mut self, word: &str) -> bool {
        self.0 = match word {
            "--oneline" => Some("%h %s".to_owned()),
            word => match word
                .strip_prefix("--format=")
                .or_else(|| word.strip_prefix("--pretty="))
            {
                Some("oneline") => Some("%H %s".to_owned()),
                Some("medium") => None,
                Some(text) => Some(
                    text.strip_prefix("format:")
                        .or_else(|| text.strip_prefix("tformat:"))
                        .unwrap_or(text)
                        .to_owned(),
                ),
                None => return false,
            },
        };
        true
    }

    fn apply(&self, commit: &Commit<'_>) -> Vec<u8> {
        let message = String::from_utf8_lossy(commit.message_raw_bytes()).into_owned();
        let (author, committer) = (commit.author(), commit.committer());
        let Some(format) = &self.0 else {
            let mut out = format!("commit {}\n", commit.id());
            out.push_str(&format!(
                "Author: {} <{}>\nDate:   {}\n\n",
                author.name().unwrap_or_default(),
                author.email().unwrap_or_default(),
                date(author.when(), false)
            ));
            for line in message.trim_end().lines() {
                out.push_str(&format!("    {line}\n"));
            }
            return out.into_bytes();
        };
        let subject: Vec<&str> = message
            .lines()
            .take_while(|line| !line.is_empty())
            .collect();
        let body = message
            .split_once("\n\n")
            .map_or("", |(_, body)| body.trim_start_matches('\n'));
        let ids = |ids: Vec<Oid>, short: bool| {
            let text = |oid: Oid| oid.to_string()[..if short { 7 } else { 40 }].to_owned();
            ids.into_iter().map(text).collect::<Vec<_>>().join(" ")
        };
        let mut out = String::new();
        let mut rest = format.as_str();
        while let Some((before, after)) = rest.split_once('%') {
            out.push_str(before);
            let two = after.get(..2).unwrap_or(after);
            let value = match two {
                "an" => author.name().unwrap_or_default().to_owned(),
                "ae" => author.email().unwrap_or_default().to_owned(),
                "at" => author.when().seconds().to_string(),
                "ad" => date(author.when(), false),
                "aI" => date(author.when(), true),
                "cn" => committer.name().unwrap_or_default().to_owned(),
                "ce" => committer.email().unwrap_or_default().to_owned(),
                "ct" => committer.when().seconds().to_string(),
                "cd" => date(committer.when(), false),
                "cI" => date(committer.when(), true),
                _ => {
                    let value = match two.as_bytes().first() {
                        Some(b'H') => ids(vec![commit.id()], false),
                        Some(b'h') => ids(vec![commit.id()], true),
                        Some(b'T') => ids(vec![commit.tree_id()], false),
                        Some(b'P') => ids(commit.parent_ids().collect(), false),
                        Some(b'p') => ids(commit.parent_ids().collect(), true),
                        Some(b's') => subject.join(" "),
                        Some(b'b') => body.to_owned(),
                        Some(b'B') => message.clone(),
                        Some(b'n') => "\n".to_owned(),
                        Some(b'%') => "%".to_owned(),
                        _ => {
                            out.push('%');
                            rest = after;
                            continue;
                        }
                    };
                    out.push_str(&value);
                    rest = &after[1..];
                    continue;
                }
            };
            out.push_str(&value);
            rest = &after[2..];
        }
        out.push_str(rest);
        out.push('\n');
        out.into_bytes()
    }
}

/// `Tue Nov 14 22:13:20 2023 +0000`, or ISO 8601.
fn date(time: Time, iso: bool) -> String {
    let local = time.seconds() + i64::from(time.offset_minutes()) * 60;
    let (days, clock) = (local.div_euclid(86_400), local.rem_euclid(86_400));
    // Civil date of a day number, proleptic Gregorian.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (hour, minute, second) = (clock / 3600, clock / 60 % 60, clock % 60);
    let sign = if time.offset_minutes() < 0 { '-' } else { '+' };
    let zone = time.offset_minutes().abs();
    if iso {
        let zone = match zone {
            0 => "Z".to_owned(),
            zone => format!("{sign}{:02}:{:02}", zone / 60, zone % 60),
        };
        return format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}{zone}");
    }
    let weekday = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][days.rem_euclid(7) as usize];
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{weekday} {} {day} {hour:02}:{minute:02}:{second:02} {year} {sign}{:02}{:02}",
        months[month as usize - 1],
        zone / 60,
        zone % 60
    )
}

pub fn log(context: &Context, args: &[String]) -> Outcome {
    history(context, args, true)
}

pub fn show(context: &Context, args: &[String]) -> Outcome {
    // `REVISION:PATH` is a file.
    if let [name] = args {
        if name.contains(':') && !name.starts_with('-') {
            return cat_file(context, &["-p".to_owned(), name.clone()]);
        }
    }
    history(context, args, false)
}

fn history(context: &Context, args: &[String], log: bool) -> Outcome {
    let repository = context.open()?;
    let (before, paths) = match args.iter().position(|arg| arg == "--") {
        Some(at) => (&args[..at], &args[at + 1..]),
        None => (args, &[][..]),
    };
    let (mut format, mut style) = (Format::default(), Style::new());
    let mut options = DiffOptions::new();
    let mut with_diff = !log;
    let mut walk = Walk::new(&repository)?;
    let mut words = before.iter();
    while let Some(word) = words.next() {
        if format.accept(word) || word == "--no-decorate" {
            continue;
        }
        // `-n 3` and `-3` count commits; other options may describe the diff.
        if walk.accept(&repository, word, &mut words)? {
            continue;
        }
        if !style.accept(word, &mut options) {
            return Err(unknown_option(if log { "log" } else { "show" }, word));
        }
        with_diff = !matches!(word.as_str(), "-s" | "--no-patch");
    }
    let specs = context.pathspecs(&repository, paths);
    if !log {
        walk.limit = walk.limit.min(1);
    }
    let mut out = Vec::new();
    let limit = std::mem::replace(&mut walk.limit, usize::MAX);
    let mut shown = 0;
    for oid in walk.commits()? {
        if shown == limit {
            break;
        }
        let commit = repository.find_commit(oid?)?;
        let mut patch = Vec::new();
        if with_diff || !specs.is_empty() {
            let mut diff = commit_diff(&repository, &commit, &mut options)?;
            let (text, changed) = style.render(&mut diff, &specs)?;
            if !specs.is_empty() && !changed {
                continue;
            }
            if with_diff {
                patch = text;
            }
        }
        if shown > 0 && format.0.is_none() {
            out.push(b'\n');
        }
        shown += 1;
        out.extend(format.apply(&commit));
        if !patch.is_empty() {
            out.push(b'\n');
            out.extend(patch);
        }
    }
    print(&out)?;
    Ok(0)
}

const BUNDLE_HEADER: &str = "# v2 git bundle\n";

/// `bundle create FILE REF… [^COMMIT…]`, `bundle verify FILE`, `bundle list-heads FILE`.
pub fn bundle(context: &Context, args: &[String]) -> Outcome {
    let repository = context.open();
    match args {
        [create, file, names @ ..] if create == "create" && !names.is_empty() => {
            let repository = repository?;
            let mut walk = repository.revwalk()?;
            let mut builder = repository.packbuilder()?;
            let mut header = BUNDLE_HEADER.to_owned();
            let mut heads = String::new();
            for name in names {
                if let Some(base) = name.strip_prefix('^') {
                    let base = find_commit(&repository, base)?;
                    header.push_str(&format!("-{} \n", base.id()));
                    walk.hide(base.id())?;
                } else {
                    let commit = find_commit(&repository, name)?;
                    let full = repository
                        .resolve_reference_from_short_name(name)
                        .ok()
                        .and_then(|reference| reference.name().ok().map(str::to_owned))
                        .ok_or_else(|| Failure::Fatal(format!("'{name}' is not a reference")))?;
                    heads.push_str(&format!("{} {full}\n", commit.id()));
                    walk.push(commit.id())?;
                }
            }
            builder.insert_walk(&mut walk)?;
            if builder.object_count() == 0 {
                return Err(Failure::Fatal("Refusing to create empty bundle.".into()));
            }
            let mut pack = git2::Buf::new();
            builder.write_buf(&mut pack)?;
            let bytes = [header.as_bytes(), heads.as_bytes(), b"\n", &pack].concat();
            if file == "-" {
                print(&bytes)?;
            } else {
                std::fs::write(context.cwd.join(file), bytes)?;
            }
            Ok(0)
        }
        [action, file] if action == "verify" || action == "list-heads" => {
            let bytes = std::fs::read(context.cwd.join(file))?;
            let parsed = Bundle::parse(&bytes)?;
            if action == "verify" {
                let repository = repository?;
                parsed.check_prerequisites(&repository)?;
                eprintln!("{file} is okay");
            }
            for (oid, name) in parsed.heads {
                println!("{oid} {name}");
            }
            Ok(0)
        }
        _ => Err(Failure::Fatal(
            "usage: git bundle create FILE REF… [^COMMIT…], verify FILE or list-heads FILE".into(),
        )),
    }
}

struct Bundle<'a> {
    needs: Vec<Oid>,
    heads: Vec<(Oid, String)>,
    pack: &'a [u8],
}

impl<'a> Bundle<'a> {
    fn parse(bytes: &'a [u8]) -> Outcome<Self> {
        let bad = || Failure::Fatal("this does not look like a v2 bundle file".into());
        let mut rest = bytes
            .strip_prefix(BUNDLE_HEADER.as_bytes())
            .ok_or_else(bad)?;
        let (mut needs, mut heads) = (Vec::new(), Vec::new());
        loop {
            let end = rest
                .iter()
                .position(|byte| *byte == b'\n')
                .ok_or_else(bad)?;
            let line = std::str::from_utf8(&rest[..end]).map_err(|_| bad())?;
            rest = &rest[end + 1..];
            if line.is_empty() {
                break;
            }
            let (oid, text) = line.split_once(' ').unwrap_or((line, ""));
            if let Some(oid) = oid.strip_prefix('-') {
                needs.push(Oid::from_str(oid)?);
            } else {
                heads.push((Oid::from_str(oid)?, text.to_owned()));
            }
        }
        Ok(Self {
            needs,
            heads,
            pack: rest,
        })
    }

    fn check_prerequisites(&self, repository: &Repository) -> Outcome<()> {
        for oid in &self.needs {
            if repository.find_commit(*oid).is_err() {
                return Err(Failure::Error(format!(
                    "Repository lacks these prerequisite commits:\nerror: {oid}"
                )));
            }
        }
        Ok(())
    }
}

/// `fetch BUNDLE [SOURCE[:TARGET]…]`.
pub fn fetch_bundle(repository: &Repository, file: &Path, refspecs: &[&String]) -> Outcome {
    let bytes = std::fs::read(file)?;
    let bundle = Bundle::parse(&bytes)?;
    bundle.check_prerequisites(repository)?;
    let odb = repository.odb()?;
    let mut writer = odb.packwriter()?;
    writer.write_all(bundle.pack)?;
    writer.commit()?;
    for refspec in refspecs {
        let (force, refspec) = match refspec.strip_prefix('+') {
            Some(rest) => (true, rest),
            None => (false, refspec.as_str()),
        };
        let (source, target) = refspec.split_once(':').unwrap_or((refspec, ""));
        let (oid, _) = bundle
            .heads
            .iter()
            .find(|(_, name)| name == source || name.strip_prefix("refs/heads/") == Some(source))
            .ok_or_else(|| Failure::Fatal(format!("couldn't find remote ref {source}")))?;
        // Reject a damaged or incomplete bundle before a reference points at it.
        repository.find_commit(*oid)?.tree()?;
        if !target.is_empty() {
            repository.reference(target, *oid, force, "fetch")?;
        }
    }
    Ok(0)
}

/// An end of a range that is left out is `HEAD`.
fn or_head(text: &str) -> &str {
    if text.is_empty() {
        "HEAD"
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_written_like_git_does() {
        let time = Time::new(1_700_000_000, 90);
        assert_eq!(date(time, false), "Tue Nov 14 23:43:20 2023 +0130");
        assert_eq!(date(time, true), "2023-11-14T23:43:20+01:30");
        assert_eq!(
            date(Time::new(951_782_400, 0), true),
            "2000-02-29T00:00:00Z"
        );
    }
}
