//! What changed: status, diff, apply.

use std::collections::BTreeMap;

use git2::{
    ApplyLocation, ApplyOptions, Delta, Diff, DiffDelta, DiffFindOptions, DiffFormat, DiffLine,
    DiffOptions, ObjectType, Repository, Status, StatusOptions, Tree,
};

use crate::context::{print, push_path, quoted, Context};
use crate::files::split_options;
use crate::pathspec::Pathspecs;
use crate::{repository, unknown_option, Failure, Outcome};

const ZERO: &str = "0000000000000000000000000000000000000000";

pub fn status(context: &Context, args: &[String]) -> Outcome {
    let (options, mut paths) = split_options(args);
    let (mut nul, mut version, mut all, mut untracked) = (false, 0, false, true);
    let (mut ignored, mut branch, mut submodules) = (false, false, true);
    let mut words = Vec::new();
    for option in options {
        match option {
            "-z" => nul = true,
            "-s" | "--short" | "--porcelain" | "--porcelain=v1" | "--porcelain=1" => version = 1,
            "--porcelain=v2" | "--porcelain=2" => version = 2,
            "-uall" | "--untracked-files=all" | "-u" | "--untracked-files" => all = true,
            "-uno" | "--untracked-files=no" => untracked = false,
            "-unormal" | "--untracked-files=normal" => all = false,
            "--ignored" | "--ignored=matching" | "--ignored=traditional" => ignored = true,
            "--ignored=no" => ignored = false,
            "-b" | "--branch" => branch = true,
            "-sb" | "-bs" => (version, branch) = (1, true),
            "--ignore-submodules" | "--ignore-submodules=all" => submodules = false,
            // A changed commit of a submodule is still a change.
            "--ignore-submodules=dirty" | "--ignore-submodules=untracked" => {}
            "--ignore-submodules=none" | "--no-renames" => {}
            option if option.starts_with('-') => return Err(unknown_option("status", option)),
            word => words.push(word.to_owned()),
        }
    }
    paths.splice(0..0, words);
    if nul && version == 0 {
        version = 1;
    }
    let repository = context.open()?;
    if repository.workdir().is_none() {
        return Err(Failure::Fatal(
            "this operation must be run in a work tree".into(),
        ));
    }
    let specs = context.pathspecs(&repository, &paths);
    let mut options = StatusOptions::new();
    options
        .include_untracked(untracked)
        .recurse_untracked_dirs(all)
        .include_ignored(ignored)
        .recurse_ignored_dirs(false)
        .exclude_submodules(!submodules)
        .renames_head_to_index(!args.iter().any(|arg| arg == "--no-renames"))
        .no_refresh(true);
    let statuses = repository.statuses(Some(&mut options))?;
    let (mut tracked, mut new, mut hidden) = (Vec::new(), Vec::new(), Vec::new());
    for entry in statuses.iter() {
        let status = entry.status();
        if status == Status::CURRENT {
            continue;
        }
        let path = entry
            .index_to_workdir()
            .and_then(|delta| delta.new_file().path_bytes().map(<[u8]>::to_vec))
            .or_else(|| {
                let delta = entry.head_to_index()?;
                delta.new_file().path_bytes().map(<[u8]>::to_vec)
            })
            .unwrap_or_else(|| entry.path_bytes().to_vec());
        if !specs.matches(&path) {
            continue;
        }
        if status.contains(Status::WT_NEW) {
            // Taken out of the index only: gone there and new here.
            if let Some(delta) = entry.head_to_index() {
                tracked.push(Change {
                    path: path.clone(),
                    conflicted: false,
                    staged: Some(Side::of(&delta)),
                    unstaged: None,
                });
            }
            new.push(path);
        } else if status.contains(Status::IGNORED) {
            hidden.push(path);
        } else {
            let staged = entry.head_to_index().map(|delta| Side::of(&delta));
            let unstaged = entry.index_to_workdir().map(|delta| Side::of(&delta));
            tracked.push(Change {
                path,
                conflicted: status.contains(Status::CONFLICTED),
                staged,
                unstaged,
            });
        }
    }
    tracked.sort_by(|a, b| a.path.cmp(&b.path));
    new.sort();
    hidden.sort();

    let mut out = Vec::new();
    match version {
        0 => return human_status(&repository, &tracked, &new, &hidden),
        1 => {
            if branch {
                let head = head_name(&repository);
                let text = head.unwrap_or_else(|| "HEAD (no branch)".to_owned());
                out.extend(format!("## {text}").bytes());
                out.push(if nul { 0 } else { b'\n' });
            }
            for change in &tracked {
                let (x, y) = change.letters(' ');
                out.extend(format!("{x}{y} ").bytes());
                match change.origin() {
                    Some(old) if nul => {
                        push_path(&mut out, &change.path, true);
                        push_path(&mut out, old, true);
                    }
                    Some(old) => {
                        out.extend(quoted(old));
                        out.extend(b" -> ");
                        push_path(&mut out, &change.path, false);
                    }
                    None => push_path(&mut out, &change.path, nul),
                }
            }
        }
        _ => {
            let head = repository.head().ok().and_then(|head| head.target());
            if branch {
                let end = if nul { '\0' } else { '\n' };
                let oid = head.map_or("(initial)".to_owned(), |oid| oid.to_string());
                let name = head_name(&repository).unwrap_or_else(|| "(detached)".to_owned());
                out.extend(format!("# branch.oid {oid}{end}# branch.head {name}{end}").bytes());
            }
            for change in &tracked {
                change.write_v2(&mut out, nul);
            }
        }
    }
    let marks = if version == 2 {
        ("? ", "! ")
    } else {
        ("?? ", "!! ")
    };
    for (mark, paths) in [(marks.0, &new), (marks.1, &hidden)] {
        for path in paths {
            out.extend(mark.bytes());
            push_path(&mut out, path, nul);
        }
    }
    print(&out)?;
    Ok(0)
}

fn head_name(repository: &Repository) -> Option<String> {
    let head = repository.find_reference("HEAD").ok()?;
    let target = head.symbolic_target().ok()??;
    Some(
        target
            .strip_prefix("refs/heads/")
            .unwrap_or(target)
            .to_owned(),
    )
}

/// One side of a change: head to index, or index to work tree.
struct Side {
    letter: char,
    old_path: Vec<u8>,
    old_mode: u32,
    new_mode: u32,
    old_id: String,
    new_id: String,
    similarity: u16,
}

impl Side {
    fn of(delta: &DiffDelta<'_>) -> Self {
        let id = |id: git2::Oid| id.to_string();
        Self {
            letter: letter(delta.status()),
            old_path: delta.old_file().path_bytes().unwrap_or_default().to_vec(),
            old_mode: delta.old_file().mode().into(),
            new_mode: delta.new_file().mode().into(),
            old_id: id(delta.old_file().id()),
            new_id: id(delta.new_file().id()),
            similarity: delta.similarity(),
        }
    }
}

fn letter(status: Delta) -> char {
    match status {
        Delta::Added => 'A',
        Delta::Deleted => 'D',
        Delta::Modified => 'M',
        Delta::Renamed => 'R',
        Delta::Copied => 'C',
        Delta::Typechange => 'T',
        Delta::Conflicted => 'U',
        _ => ' ',
    }
}

struct Change {
    path: Vec<u8>,
    conflicted: bool,
    staged: Option<Side>,
    unstaged: Option<Side>,
}

impl Change {
    fn letters(&self, none: char) -> (char, char) {
        if self.conflicted {
            return ('U', 'U');
        }
        let of = |side: &Option<Side>| side.as_ref().map_or(none, |side| side.letter);
        (of(&self.staged), of(&self.unstaged))
    }

    fn origin(&self) -> Option<&[u8]> {
        let staged = self.staged.as_ref()?;
        matches!(staged.letter, 'R' | 'C').then_some(&staged.old_path)
    }

    fn write_v2(&self, out: &mut Vec<u8>, nul: bool) {
        let (x, y) = self.letters('.');
        if self.conflicted {
            let modes = "000000 000000 000000 000000";
            out.extend(format!("u {x}{y} N... {modes} {ZERO} {ZERO} {ZERO} ").bytes());
            return push_path(out, &self.path, nul);
        }
        let (staged, unstaged) = (self.staged.as_ref(), self.unstaged.as_ref());
        // Without a staged change, head and index agree.
        let index = staged
            .map(|side| (side.new_mode, side.new_id.as_str()))
            .or_else(|| unstaged.map(|side| (side.old_mode, side.old_id.as_str())))
            .unwrap_or((0, ZERO));
        let head = staged.map_or(index, |side| (side.old_mode, side.old_id.as_str()));
        let work = unstaged.map_or(index.0, |side| side.new_mode);
        let kind = if self.origin().is_some() { 2 } else { 1 };
        out.extend(
            format!(
                "{kind} {x}{y} N... {:06o} {:06o} {work:06o} {} {} ",
                head.0, index.0, head.1, index.1
            )
            .bytes(),
        );
        match (self.origin(), staged) {
            (Some(old), Some(side)) => {
                out.extend(format!("{}{} ", side.letter, side.similarity).bytes());
                if nul {
                    push_path(out, &self.path, true);
                } else {
                    out.extend(quoted(&self.path));
                    out.push(b'\t');
                }
                push_path(out, old, nul);
            }
            _ => push_path(out, &self.path, nul),
        }
    }
}

fn human_status(
    repository: &Repository,
    tracked: &[Change],
    new: &[Vec<u8>],
    hidden: &[Vec<u8>],
) -> Outcome {
    match head_name(repository) {
        Some(name) => println!("On branch {name}"),
        None => println!("HEAD detached"),
    }
    let word = |letter| match letter {
        'A' => "new file:   ",
        'D' => "deleted:    ",
        'R' => "renamed:    ",
        'T' => "typechange: ",
        _ => "modified:   ",
    };
    let section = |title: &str, lines: Vec<String>| {
        if !lines.is_empty() {
            println!("\n{title}:");
            for line in lines {
                println!("\t{line}");
            }
        }
    };
    let text = |path: &[u8]| String::from_utf8_lossy(&quoted(path)).into_owned();
    let side = |pick: fn(&Change) -> Option<&Side>| {
        tracked
            .iter()
            .filter(|change| !change.conflicted)
            .filter_map(|change| Some((pick(change)?, change)))
            .map(|(side, change)| format!("{}{}", word(side.letter), text(&change.path)))
            .collect()
    };
    section(
        "Changes to be committed",
        side(|change| change.staged.as_ref()),
    );
    section(
        "Changes not staged for commit",
        side(|change| change.unstaged.as_ref()),
    );
    let conflicts = tracked.iter().filter(|change| change.conflicted);
    section(
        "Unmerged paths",
        conflicts.map(|change| text(&change.path)).collect(),
    );
    section(
        "Untracked files",
        new.iter().map(|path| text(path)).collect(),
    );
    section(
        "Ignored files",
        hidden.iter().map(|path| text(path)).collect(),
    );
    if tracked.is_empty() && new.is_empty() {
        println!("nothing to commit, working tree clean");
    }
    Ok(0)
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Format {
    #[default]
    Patch,
    Names,
    NamesAndStatus,
    Stat,
    ShortStat,
    NumStat,
    Nothing,
}

/// How to show a diff.
pub struct Style {
    formats: Vec<Format>,
    nul: bool,
    /// Text files keep short object names even with `--binary`.
    full_index: bool,
    renames: bool,
    pub exit_code: bool,
}

impl Style {
    pub fn new() -> Self {
        Self {
            formats: Vec::new(),
            nul: false,
            full_index: false,
            renames: true,
            exit_code: false,
        }
    }

    /// Take an option about the output, or say that it is none.
    pub fn accept(&mut self, option: &str, options: &mut DiffOptions) -> bool {
        match option {
            "-p" | "--patch" | "-u" => self.formats.push(Format::Patch),
            "--name-only" => self.formats.push(Format::Names),
            "--name-status" => self.formats.push(Format::NamesAndStatus),
            "--stat" => self.formats.push(Format::Stat),
            "--shortstat" => self.formats.push(Format::ShortStat),
            "--numstat" => self.formats.push(Format::NumStat),
            "-s" | "--no-patch" => self.formats.push(Format::Nothing),
            "-z" => self.nul = true,
            "--binary" => {
                options.show_binary(true).id_abbrev(40);
            }
            "--full-index" => {
                self.full_index = true;
                options.id_abbrev(40);
            }
            "--no-renames" => self.renames = false,
            "--find-renames" | "-M" => self.renames = true,
            "--exit-code" => self.exit_code = true,
            "--quiet" => {
                self.exit_code = true;
                self.formats = vec![Format::Nothing];
            }
            "-R" => {
                options.reverse(true);
            }
            "-w" | "--ignore-all-space" => {
                options.ignore_whitespace(true);
            }
            "--no-color" | "--no-ext-diff" | "--no-textconv" | "--color=never" => {}
            option => {
                let lines = option
                    .strip_prefix("-U")
                    .or_else(|| option.strip_prefix("--unified="));
                match lines.and_then(|lines| lines.parse().ok()) {
                    Some(lines) => {
                        options.context_lines(lines);
                    }
                    None => return false,
                }
            }
        }
        true
    }

    /// The text of `diff`, and whether there is any difference.
    pub fn render(&self, diff: &mut Diff<'_>, specs: &Pathspecs) -> Outcome<(Vec<u8>, bool)> {
        if self.renames {
            let mut options = DiffFindOptions::new();
            options.renames(true);
            diff.find_similar(Some(&mut options))?;
        }
        // By path as Git orders them. libgit2 follows the file system, which
        // ignores case on macOS and Windows.
        let mut files = BTreeMap::new();
        for delta in diff.deltas() {
            let hidden = matches!(
                delta.status(),
                Delta::Unmodified | Delta::Untracked | Delta::Ignored
            );
            if !hidden && specs.matches(shown_path(&delta)) {
                files.insert(shown_path(&delta).to_vec(), File::new(&delta));
            }
        }
        let default = [Format::Patch];
        let formats = if self.formats.is_empty() {
            &default[..]
        } else {
            &self.formats
        };
        let names_only = [Format::Names, Format::NamesAndStatus, Format::Nothing];
        if !formats.iter().all(|format| names_only.contains(format)) {
            diff.print(DiffFormat::Patch, |delta, _, line| {
                if let Some(file) = files.get_mut(shown_path(&delta)) {
                    file.take(&delta, &line);
                }
                true
            })?;
        }
        let mut out = Vec::new();
        for (at, format) in formats.iter().enumerate() {
            if at > 0 && *format == Format::Patch && !files.is_empty() {
                out.push(b'\n');
            }
            self.write(*format, &files, &mut out);
        }
        Ok((out, !files.is_empty()))
    }

    fn write(&self, format: Format, files: &BTreeMap<Vec<u8>, File>, out: &mut Vec<u8>) {
        match format {
            Format::Nothing => {}
            Format::Names => {
                for path in files.keys() {
                    push_path(out, path, self.nul);
                }
            }
            Format::NamesAndStatus => {
                for (path, file) in files {
                    let separator = if self.nul { 0 } else { b'\t' };
                    out.push(file.letter as u8);
                    if let Some(old) = &file.renamed_from {
                        out.extend(format!("{:03}", file.similarity).bytes());
                        out.push(separator);
                        if self.nul {
                            out.extend(old);
                        } else {
                            out.extend(quoted(old));
                        }
                    }
                    out.push(separator);
                    push_path(out, path, self.nul);
                }
            }
            Format::NumStat => {
                for (path, file) in files {
                    out.extend(match file.binary {
                        Some(_) => b"-\t-\t".to_vec(),
                        None => format!("{}\t{}\t", file.added, file.removed).into_bytes(),
                    });
                    push_path(out, path, self.nul);
                }
            }
            Format::Stat => write_stat(files, out),
            Format::ShortStat => write_totals(files, out),
            Format::Patch => {
                for file in files.values() {
                    if self.full_index || file.binary.is_some() {
                        out.extend(&file.patch);
                    } else {
                        write_with_short_ids(&file.patch, out);
                    }
                }
            }
        }
    }
}

/// Shorten `index <40 digits>..<40 digits>` in the head of a patch.
fn write_with_short_ids(patch: &[u8], out: &mut Vec<u8>) {
    let mut lines = patch.split_inclusive(|byte| *byte == b'\n');
    for line in lines.by_ref() {
        if line.starts_with(b"index ") && line.get(46..48) == Some(b"..") && line.len() > 88 {
            out.extend(&line[..13]);
            out.extend(&line[46..55]);
            out.extend(&line[88..]);
            break;
        }
        out.extend(line);
        if line.starts_with(b"@@") {
            break;
        }
    }
    lines.for_each(|line| out.extend(line));
}

/// One changed file of a diff.
struct File {
    letter: char,
    renamed_from: Option<Vec<u8>>,
    similarity: u16,
    patch: Vec<u8>,
    added: usize,
    removed: usize,
    /// Sizes before and after, for a file without lines.
    binary: Option<(u64, u64)>,
}

impl File {
    fn new(delta: &DiffDelta<'_>) -> Self {
        let renamed = matches!(delta.status(), Delta::Renamed | Delta::Copied);
        let old = delta.old_file().path_bytes().unwrap_or_default();
        Self {
            letter: letter(delta.status()),
            renamed_from: renamed.then(|| old.to_vec()),
            similarity: delta.similarity(),
            patch: Vec::new(),
            added: 0,
            removed: 0,
            binary: None,
        }
    }

    fn take(&mut self, delta: &DiffDelta<'_>, line: &DiffLine<'_>) {
        match line.origin() {
            '+' => self.added += 1,
            '-' => self.removed += 1,
            'B' => self.binary = Some((delta.old_file().size(), delta.new_file().size())),
            _ => {}
        }
        if matches!(line.origin(), '+' | '-' | ' ') {
            self.patch.push(line.origin() as u8);
        }
        self.patch.extend(line.content());
    }
}

/// The histogram of `--stat`, 80 columns wide.
fn write_stat(files: &BTreeMap<Vec<u8>, File>, out: &mut Vec<u8>) {
    const WIDTH: usize = 80;
    let name = |(path, file): (&Vec<u8>, &File)| {
        let text = |path: &[u8]| String::from_utf8_lossy(&quoted(path)).into_owned();
        match &file.renamed_from {
            Some(old) => format!("{} => {}", text(old), text(path)),
            None => text(path),
        }
    };
    let names: Vec<String> = files.iter().map(name).collect();
    let most = files.values().map(|file| file.added + file.removed).max();
    let most = most.unwrap_or_default();
    let digits = most.to_string().len();
    let digits = if files.values().any(|file| file.binary.is_some()) {
        digits.max(3)
    } else {
        digits
    };
    let widest = names.iter().map(|name| name.chars().count()).max();
    // Git leaves five eighths of the line to the names when both are long.
    let room = WIDTH - 6 - digits;
    let widest = widest.unwrap_or_default();
    let mut graph = most.min(room.saturating_sub(widest).max(room * 3 / 8 - digits));
    let names_width = widest.min(room - graph);
    graph = graph.min(room - names_width);
    for (name, file) in names.iter().zip(files.values()) {
        let length = name.chars().count();
        let name = if length > names_width {
            let tail: String = name.chars().skip(length - names_width + 3).collect();
            // Cut at a directory where there is one.
            let tail = tail.find('/').map_or(tail.as_str(), |at| &tail[at..]);
            format!("...{tail}")
        } else {
            name.clone()
        };
        let line = if let Some((old, new)) = file.binary {
            format!(
                " {name:<names_width$} | {:>digits$} {old} -> {new} bytes\n",
                "Bin"
            )
        } else {
            let total = file.added + file.removed;
            let (plus, minus) = if most <= graph {
                (file.added, file.removed)
            } else {
                let scale = |count: usize| match count {
                    0 => 0,
                    count => 1 + count * (graph - 1) / most,
                };
                let mut all = scale(total);
                if all < 2 && file.added > 0 && file.removed > 0 {
                    all = 2;
                }
                if file.added < file.removed {
                    let plus = scale(file.added);
                    (plus, all - plus)
                } else {
                    let minus = scale(file.removed);
                    (all - minus, minus)
                }
            };
            let space = if total > 0 { " " } else { "" };
            let bars = "+".repeat(plus) + &"-".repeat(minus);
            format!(" {name:<names_width$} | {total:>digits$}{space}{bars}\n")
        };
        out.extend(line.bytes());
    }
    write_totals(files, out);
}

fn write_totals(files: &BTreeMap<Vec<u8>, File>, out: &mut Vec<u8>) {
    if files.is_empty() {
        return;
    }
    let added: usize = files.values().map(|file| file.added).sum();
    let removed: usize = files.values().map(|file| file.removed).sum();
    let many = |count: usize| if count == 1 { "" } else { "s" };
    let mut line = format!(" {} file{} changed", files.len(), many(files.len()));
    if added > 0 || removed == 0 {
        line.push_str(&format!(", {added} insertion{}(+)", many(added)));
    }
    if removed > 0 || added == 0 {
        line.push_str(&format!(", {removed} deletion{}(-)", many(removed)));
    }
    out.extend(line.bytes());
    out.push(b'\n');
}

fn shown_path<'a>(delta: &DiffDelta<'a>) -> &'a [u8] {
    delta
        .new_file()
        .path_bytes()
        .or(delta.old_file().path_bytes())
        .unwrap_or_default()
}

pub fn diff(context: &Context, args: &[String]) -> Outcome {
    let (words, mut paths) = split_options(args);
    let explicit = args.iter().any(|arg| arg == "--");
    let repository = context.open()?;
    let mut options = DiffOptions::new();
    options.include_typechange(true);
    let mut style = Style::new();
    let mut cached = false;
    let mut trees: Vec<String> = Vec::new();
    for word in words {
        if word == "--cached" || word == "--staged" {
            cached = true;
        } else if word.starts_with('-') {
            if !style.accept(word, &mut options) {
                return Err(unknown_option("diff", word));
            }
        } else if let Some((from, to)) = word.split_once("..").filter(|_| paths.is_empty()) {
            let or_head = |text: &str| if text.is_empty() { "HEAD" } else { text }.to_owned();
            if let Some(to) = to.strip_prefix('.') {
                let of = |name: &str| repository::resolve(&repository, &or_head(name));
                let base = repository.merge_base(of(from)?, of(to)?)?;
                trees.extend([base.to_string(), or_head(to)]);
            } else {
                trees.extend([or_head(from), or_head(to)]);
            }
        } else if explicit || repository::tree(&repository, word).is_ok() {
            trees.push(word.to_owned());
        } else {
            paths.push(word.to_owned());
        }
    }
    let specs = context.pathspecs(&repository, &paths);
    // Only the named files are compared, which keeps large trees cheap.
    if let Some(names) = specs.literal_paths() {
        options.disable_pathspec_match(true);
        for name in names {
            options.pathspec(name)?;
        }
    }
    let trees: Vec<Tree<'_>> = trees
        .iter()
        .map(|tree| repository::tree(&repository, tree))
        .collect::<Outcome<_>>()?;
    let mut diff = match (trees.as_slice(), cached) {
        ([from, to], false) => {
            repository.diff_tree_to_tree(Some(from), Some(to), Some(&mut options))?
        }
        ([from], false) => {
            repository.diff_tree_to_workdir_with_index(Some(from), Some(&mut options))?
        }
        ([from], true) => repository.diff_tree_to_index(Some(from), None, Some(&mut options))?,
        ([], true) => {
            let head = repository
                .head()
                .ok()
                .and_then(|head| head.peel_to_tree().ok());
            repository.diff_tree_to_index(head.as_ref(), None, Some(&mut options))?
        }
        ([], false) => repository.diff_index_to_workdir(None, Some(&mut options))?,
        _ => return Err(Failure::Fatal("too many revisions for diff".into())),
    };
    let (out, changed) = style.render(&mut diff, &specs)?;
    print(&out)?;
    Ok(i32::from(changed && style.exit_code))
}

pub fn diff_files(context: &Context, args: &[String]) -> Outcome {
    let (words, paths) = split_options(args);
    let repository = context.open()?;
    let mut options = DiffOptions::new();
    options.include_typechange(true);
    let mut style = Style::new();
    style.accept("--no-renames", &mut options);
    for word in words {
        if !style.accept(word, &mut options) {
            return Err(unknown_option("diff-files", word));
        }
    }
    let specs = context.pathspecs(&repository, &paths);
    let mut diff = repository.diff_index_to_workdir(None, Some(&mut options))?;
    let (out, changed) = style.render(&mut diff, &specs)?;
    print(&out)?;
    Ok(i32::from(changed && style.exit_code))
}

pub fn diff_tree(context: &Context, args: &[String]) -> Outcome {
    let (words, paths) = split_options(args);
    let repository = context.open()?;
    let mut options = DiffOptions::new();
    options.include_typechange(true);
    let mut style = Style::new();
    style.accept("--no-renames", &mut options);
    let (mut with_id, mut root, mut names) = (true, false, Vec::new());
    for word in words {
        match word {
            // Whole trees are always compared.
            "-r" => {}
            "--no-commit-id" => with_id = false,
            "--root" => root = true,
            word if !word.starts_with('-') => names.push(word),
            word if style.accept(word, &mut options) => {}
            word => return Err(unknown_option("diff-tree", word)),
        }
    }
    if style.formats.is_empty() {
        return Err(Failure::Fatal(
            "greppy's built-in 'diff-tree' needs --name-only, --name-status, --stat or -p".into(),
        ));
    }
    let specs = context.pathspecs(&repository, &paths);
    let mut diff = match names.as_slice() {
        [from, to] => {
            let (from, to) = (
                repository::tree(&repository, from)?,
                repository::tree(&repository, to)?,
            );
            repository.diff_tree_to_tree(Some(&from), Some(&to), Some(&mut options))?
        }
        [name] => {
            let commit = repository.find_commit(repository::resolve(&repository, name)?)?;
            // Git shows neither a first commit nor a merge here.
            if commit.parent_count() != 1 && !(root && commit.parent_count() == 0) {
                return Ok(0);
            }
            if with_id {
                println!("{}", commit.id());
            }
            commit_diff(&repository, &commit, &mut options)?
        }
        _ => return Err(Failure::Fatal("usage: git diff-tree -r TREE [TREE]".into())),
    };
    let (out, changed) = style.render(&mut diff, &specs)?;
    print(&out)?;
    Ok(i32::from(changed && style.exit_code))
}

pub fn apply(context: &Context, args: &[String]) -> Outcome {
    let (mut check, mut location) = (false, ApplyLocation::WorkDir);
    let mut patch = Vec::new();
    let mut read = |name: &str| -> Outcome<()> {
        use std::io::Read;
        if name == "-" {
            std::io::stdin().lock().read_to_end(&mut patch)?;
        } else {
            patch.extend(std::fs::read(context.cwd.join(name))?);
        }
        Ok(())
    };
    for arg in args {
        match arg.as_str() {
            "--check" => check = true,
            "--index" => location = ApplyLocation::Both,
            "--cached" => location = ApplyLocation::Index,
            "--binary" | "--allow-empty" => {}
            option if option.starts_with("--whitespace=") => {}
            "-" => read("-")?,
            option if option.starts_with('-') => return Err(unknown_option("apply", option)),
            file => read(file)?,
        }
    }
    if args.iter().all(|arg| arg != "-" && arg.starts_with('-')) {
        read("-")?;
    }
    if patch.is_empty() {
        if args.iter().any(|arg| arg == "--allow-empty") {
            return Ok(0);
        }
        return Err(Failure::Fatal(
            "No valid patches in input (allow with \"--allow-empty\")".into(),
        ));
    }
    let repository = context.open()?;
    let diff = Diff::from_buffer(&patch)
        .map_err(|error| Failure::Error(format!("corrupt patch: {}", error.message())))?;
    let mut options = ApplyOptions::new();
    options.check(check);
    repository
        .apply(&diff, location, Some(&mut options))
        .map_err(|error| Failure::Error(format!("patch does not apply: {}", error.message())))?;
    Ok(0)
}

/// Difference of a commit to its first parent.
pub fn commit_diff<'a>(
    repository: &'a Repository,
    commit: &git2::Commit<'a>,
    options: &mut DiffOptions,
) -> Outcome<Diff<'a>> {
    let parent = commit.parent(0).ok().and_then(|parent| parent.tree().ok());
    let tree = commit.as_object().peel(ObjectType::Tree)?;
    Ok(repository.diff_tree_to_tree(parent.as_ref(), tree.as_tree(), Some(options))?)
}
