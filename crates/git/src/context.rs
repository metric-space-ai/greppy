//! Global options and the repository a command works on.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use git2::{ConfigLevel, Index, Repository, RepositoryOpenFlags, Signature, Time};

use crate::pathspec::{Pathspecs, TOP_LITERAL};
use crate::{Failure, Outcome};

pub struct Context {
    /// Directory after every `-C`.
    pub cwd: PathBuf,
    git_dir: Option<PathBuf>,
    work_tree: Option<PathBuf>,
    /// `-c name=value`, later ones win.
    overrides: Vec<(String, String)>,
    pub literal_pathspecs: bool,
}

impl Context {
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Outcome<(Self, Vec<String>)> {
        let mut words = Vec::new();
        for arg in args {
            words.push(arg.into_string().map_err(|arg| {
                Failure::Fatal(format!("argument is not UTF-8: {}", arg.to_string_lossy()))
            })?);
        }
        let path = |name| std::env::var_os(name).map(PathBuf::from);
        let mut context = Self {
            cwd: std::env::current_dir()?,
            git_dir: path("GIT_DIR"),
            work_tree: path("GIT_WORK_TREE"),
            overrides: Vec::new(),
            literal_pathspecs: std::env::var("GIT_LITERAL_PATHSPECS").is_ok_and(|on| on == "1"),
        };
        let mut words = words.into_iter().peekable();
        while let Some(word) = words.next_if(|word| word.starts_with('-')) {
            let (name, inline) = match word.split_once('=') {
                Some((name, value)) if name.starts_with("--") => (name, Some(value.to_owned())),
                _ => (word.as_str(), None),
            };
            let mut value = || {
                inline
                    .clone()
                    .or_else(|| words.next())
                    .ok_or_else(|| Failure::Fatal(format!("no value given for {name}")))
            };
            match name {
                "-C" => context.cwd = context.cwd.join(value()?),
                "--git-dir" => context.git_dir = Some(value()?.into()),
                "--work-tree" => context.work_tree = Some(value()?.into()),
                "-c" => {
                    let setting = value()?;
                    let (key, value) = setting.split_once('=').unwrap_or((&setting, "true"));
                    context.overrides.push((key.to_lowercase(), value.into()));
                }
                "--literal-pathspecs" => context.literal_pathspecs = true,
                "--no-pager" | "-P" | "--no-optional-locks" | "--no-replace-objects" => {}
                "--version" | "--exec-path" => {
                    return Ok((context, vec![name.to_owned()]));
                }
                other => return Err(crate::unknown_option("", other)),
            }
        }
        context.apply_config_environment()?;
        Ok((context, words.collect()))
    }

    /// `GIT_CONFIG_NOSYSTEM` and `GIT_CONFIG_GLOBAL`, which keep the user's
    /// settings out of a command.
    fn apply_config_environment(&self) -> Outcome<()> {
        let nowhere = "/nonexistent/greppy-git";
        // SAFETY: called once, before any repository is opened.
        unsafe {
            if std::env::var_os("GIT_CONFIG_NOSYSTEM").is_some() {
                git2::opts::set_search_path(ConfigLevel::System, nowhere)?;
            }
            if std::env::var_os("GIT_CONFIG_GLOBAL").is_some() {
                git2::opts::set_search_path(ConfigLevel::Global, nowhere)?;
                git2::opts::set_search_path(ConfigLevel::XDG, nowhere)?;
            }
        }
        Ok(())
    }

    pub fn open(&self) -> Outcome<Repository> {
        let repository = match &self.git_dir {
            Some(git_dir) => {
                let flags = RepositoryOpenFlags::NO_SEARCH | RepositoryOpenFlags::NO_DOTGIT;
                let none: [&Path; 0] = [];
                let mut repository = Repository::open_ext(self.cwd.join(git_dir), flags, none)
                    .map_err(|_| {
                        Failure::Fatal(format!("not a git repository: '{}'", git_dir.display()))
                    })?;
                let work_tree = self
                    .cwd
                    .join(self.work_tree.as_deref().unwrap_or(&self.cwd));
                if self.work_tree.is_some() || !repository.is_bare() {
                    repository.set_workdir(&work_tree, false)?;
                }
                repository
            }
            None => {
                let repository = Repository::discover(&self.cwd).map_err(|error| {
                    if error.code() == git2::ErrorCode::NotFound {
                        Failure::Fatal(
                            "not a git repository (or any of the parent directories): .git".into(),
                        )
                    } else {
                        error.into()
                    }
                })?;
                self.with_work_tree(repository)?
            }
        };
        if let Some(path) = std::env::var_os("GIT_INDEX_FILE") {
            let mut index = Index::open(&self.cwd.join(path))?;
            repository.set_index(&mut index)?;
        }
        // libgit2 takes the files a sparse checkout leaves out for deleted
        // ones. A commit would then really delete them.
        let sparse = repository
            .config()
            .and_then(|config| config.get_bool("core.sparseCheckout"));
        if sparse.unwrap_or(false) {
            return Err(Failure::Fatal(
                "this repository is a sparse checkout, which greppy's built-in git cannot \
                 handle. Install git, or run 'git sparse-checkout disable'"
                    .into(),
            ));
        }
        Ok(repository)
    }

    /// The work tree is where `.git` was found, unless the settings name one.
    /// libgit2 takes the parent of the Git directory, which is wrong where
    /// `.git` is a file that points somewhere else.
    fn with_work_tree(&self, mut repository: Repository) -> Outcome<Repository> {
        if let Some(work_tree) = &self.work_tree {
            repository.set_workdir(&self.cwd.join(work_tree), false)?;
            return Ok(repository);
        }
        if repository.is_bare() || repository.config()?.get_entry("core.worktree").is_ok() {
            return Ok(repository);
        }
        let here = self.cwd.canonicalize()?;
        let found = here.ancestors().find(|path| path.join(".git").exists());
        if let Some(top) = found.filter(|top| top.join(".git").is_file()) {
            let current = repository
                .workdir()
                .and_then(|path| path.canonicalize().ok());
            if current.as_deref() != Some(top) {
                repository.set_workdir(top, false)?;
            }
        }
        Ok(repository)
    }

    /// The current directory below the work tree: `""` or `dir/`.
    pub fn prefix(&self, repository: &Repository) -> String {
        let inside = || {
            let top = repository.workdir()?.canonicalize().ok()?;
            let here = self.cwd.canonicalize().ok()?;
            let below = here.strip_prefix(top).ok()?.to_str()?.replace('\\', "/");
            Some(if below.is_empty() { below } else { below + "/" })
        };
        inside().unwrap_or_default()
    }

    pub fn pathspecs(&self, repository: &Repository, args: &[String]) -> Pathspecs {
        let args: Vec<String> = args
            .iter()
            .map(|arg| match self.below_top(repository, arg) {
                Some(path) => format!("{TOP_LITERAL}{path}"),
                None => arg.clone(),
            })
            .collect();
        Pathspecs::new(&args, &self.prefix(repository), self.literal_pathspecs)
    }

    /// An absolute path relative to the top of the work tree it is in.
    fn below_top(&self, repository: &Repository, path: &str) -> Option<String> {
        let path = Path::new(path);
        if !path.is_absolute() {
            return None;
        }
        let top = repository.workdir()?;
        let real = || {
            // The last part may be missing, or a link that is meant itself.
            let parent = path.parent()?.canonicalize().ok()?;
            Some(parent.join(path.file_name()?))
        };
        let below = path
            .strip_prefix(top)
            .map(Path::to_path_buf)
            .ok()
            .or_else(|| Some(real()?.strip_prefix(top.canonicalize().ok()?).ok()?.into()))?;
        Some(below.to_str()?.replace('\\', "/"))
    }

    /// Any path argument relative to the top of the work tree.
    pub fn relative(&self, repository: &Repository, prefix: &str, path: &[u8]) -> Vec<u8> {
        match std::str::from_utf8(path) {
            Ok(path) => match self.below_top(repository, path) {
                Some(below) => below.into_bytes(),
                None => crate::pathspec::resolve(prefix, path).into_bytes(),
            },
            Err(_) => [prefix.as_bytes(), path].concat(),
        }
    }

    /// A setting: `-c` first, then the configuration files.
    pub fn setting(&self, repository: &Repository, key: &str) -> Option<String> {
        self.overrides
            .iter()
            .rfind(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
            .or_else(|| repository.config().ok()?.get_string(key).ok())
    }

    /// Author or committer, from the environment or the settings.
    pub fn signature(&self, repository: &Repository, role: &str) -> Outcome<Signature<'static>> {
        let part = |name: &str, key: &str| {
            std::env::var(format!("GIT_{role}_{name}"))
                .ok()
                .filter(|value| !value.is_empty())
                .or_else(|| self.setting(repository, key))
                .ok_or_else(|| {
                    Failure::Fatal(format!(
                        "unable to auto-detect who you are; set {key} with: git config {key} …"
                    ))
                })
        };
        let (name, email) = (part("NAME", "user.name")?, part("EMAIL", "user.email")?);
        Ok(match std::env::var(format!("GIT_{role}_DATE")) {
            Ok(date) if !date.is_empty() => {
                let time = parse_date(&date)
                    .ok_or_else(|| Failure::Fatal(format!("invalid date format: {date}")))?;
                Signature::new(&name, &email, &time)?
            }
            _ => Signature::now(&name, &email)?,
        })
    }
}

/// `SECONDS`, `@SECONDS` or `SECONDS +hhmm`, or `YYYY-MM-DD[T ]hh:mm:ss[Z|+hhmm]`.
fn parse_date(text: &str) -> Option<Time> {
    let text = text.trim();
    let zone = |zone: &str| -> Option<i32> {
        let zone = zone.trim().replace(':', "");
        if zone.is_empty() || zone == "Z" {
            return Some(0);
        }
        let (sign, digits) = zone.split_at_checked(1)?;
        let number: i32 = digits.parse().ok()?;
        let minutes = number / 100 * 60 + number % 100;
        match sign {
            "+" => Some(minutes),
            "-" => Some(-minutes),
            _ => None,
        }
    };
    let (first, rest) = text.split_once(' ').unwrap_or((text, ""));
    if let Ok(seconds) = first.trim_start_matches('@').parse() {
        return Some(Time::new(seconds, zone(rest)?));
    }
    let (date, clock) = text.split_once(['T', ' '])?;
    let mut date = date.split('-').map(str::parse::<i64>);
    let (year, month, day) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    let (clock, rest) = clock.split_at_checked(8)?;
    let mut clock = clock.split(':').map(str::parse::<i64>);
    let (hour, minute, second) = (
        clock.next()?.ok()?,
        clock.next()?.ok()?,
        clock.next()?.ok()?,
    );
    // Days since 1970 of the proleptic Gregorian calendar.
    let (y, m) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + day - 1 - 719_468;
    let offset = zone(rest)?;
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second - i64::from(offset) * 60;
    Some(Time::new(seconds, offset))
}

/// A path as Git writes it.
#[cfg(unix)]
pub fn path_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}
#[cfg(not(unix))]
pub fn path_bytes(path: &Path) -> Vec<u8> {
    path.to_string_lossy().replace('\\', "/").into_bytes()
}

/// The path Git means by these bytes.
#[cfg(unix)]
pub fn bytes_path(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}
#[cfg(not(unix))]
pub fn bytes_path(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

/// `path` for a line of text: quoted like Git when it has special characters.
pub fn quoted(path: &[u8]) -> Vec<u8> {
    let plain = |byte: &u8| (0x20..0x7f).contains(byte) && !matches!(byte, b'"' | b'\\');
    if path.iter().all(plain) {
        return path.to_vec();
    }
    let mut out = vec![b'"'];
    for byte in path {
        match byte {
            b'\n' => out.extend(b"\\n"),
            b'\t' => out.extend(b"\\t"),
            b'\r' => out.extend(b"\\r"),
            b'"' | b'\\' => out.extend([b'\\', *byte]),
            byte if plain(byte) => out.push(*byte),
            byte => out.extend(format!("\\{byte:03o}").bytes()),
        }
    }
    out.push(b'"');
    out
}

/// Path plus line end, or plus NUL with `-z`.
pub fn push_path(out: &mut Vec<u8>, path: &[u8], nul: bool) {
    if nul {
        out.extend(path);
        out.push(0);
    } else {
        out.extend(quoted(path));
        out.push(b'\n');
    }
}

pub fn print(out: &[u8]) -> Outcome<()> {
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(out)?;
    Ok(stdout.flush()?)
}

/// Paths from standard input, separated by NUL with `-z`, else by line.
pub fn read_paths(nul: bool) -> Outcome<Vec<Vec<u8>>> {
    use std::io::Read;
    let mut input = Vec::new();
    std::io::stdin().lock().read_to_end(&mut input)?;
    let separator = if nul { 0 } else { b'\n' };
    Ok(input
        .split(|byte| *byte == separator)
        .filter(|path| !path.is_empty())
        .map(<[u8]>::to_vec)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_in_the_forms_callers_use() {
        let seconds = |text| parse_date(text).map(|time| (time.seconds(), time.offset_minutes()));
        assert_eq!(seconds("1700000000 +0130"), Some((1_700_000_000, 90)));
        assert_eq!(seconds("@1700000000 -0800"), Some((1_700_000_000, -480)));
        assert_eq!(seconds("2023-11-14T22:13:20Z"), Some((1_700_000_000, 0)));
        assert_eq!(
            seconds("2023-11-14 23:13:20 +0100"),
            Some((1_700_000_000, 60))
        );
        assert_eq!(seconds("yesterday"), None);
    }

    #[test]
    fn special_paths_are_quoted() {
        assert_eq!(quoted(b"a b.rs"), b"a b.rs");
        assert_eq!(quoted("ä\n\"".as_bytes()), br#""\303\244\n\"""#);
    }
}
