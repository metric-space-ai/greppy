//! What a one-shot run hands in.
//!
//! Every run ends with a commit, also one that only answered a question, and
//! with a record that is found by the run's id. A caller may say which files it
//! expects, their JSON Schemas and a command that must succeed; greppy checks
//! them, not the model. See `docs/delivery.md`.

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Subcommand;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use greppy_agent::{AgentWorkspace, RunOutcome};
use greppy_core::{Error, Result};

use crate::json_schema::Schema;

const REF_PREFIX: &str = "refs/greppy/agent/";
/// Largest file that is read for a schema check.
const MAX_JSON_BYTES: u64 = 64 << 20;
const MAX_OUTPUT_CHARS: usize = 4000;
/// Exported copies; the commit itself stays in its repository.
const BUNDLE_LIFETIME: Duration = Duration::from_secs(30 * 24 * 60 * 60);

// ---------------------------------------------------------------- contract --

/// What the caller expects, read before the run starts. The agent works on a
/// copy and cannot change it.
#[derive(Debug, Clone)]
pub struct Contract {
    files: Vec<Expected>,
    check: Option<String>,
    pub check_timeout: Duration,
    /// How often the agent may hand in, the first time included.
    pub attempts: u64,
    /// The run ends with the write that completes the files, without the
    /// answer in which the agent would say so.
    ends_when_complete: bool,
}

#[derive(Debug, Clone)]
struct Expected {
    path: String,
    directory: bool,
    required: bool,
    schema: Option<Schema>,
}

#[derive(Debug, Clone)]
pub struct Check {
    kind: &'static str,
    subject: String,
    ok: bool,
    exit_code: Option<i32>,
    output: String,
}

/// How the check command ended.
pub struct CommandResult {
    pub exit_code: Option<i32>,
    pub ok: bool,
    pub output: String,
}

impl CommandResult {
    /// `bash-smart` names a failure in its first line: `FAILED — exit 3`.
    pub fn from_tool(output: &str, failed: bool) -> Self {
        let code = output.strip_prefix("FAILED — exit ").and_then(|rest| {
            rest.split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse()
                .ok()
        });
        let ok = !failed && code.is_none();
        Self {
            exit_code: if ok { Some(0) } else { code },
            ok,
            output: output.to_owned(),
        }
    }
}

impl Contract {
    /// `source` is the JSON itself or the path of a file that holds it.
    /// Schema paths are looked up in `folders`, in this order.
    pub fn read(source: &str, folders: &[&Path]) -> std::result::Result<Self, String> {
        let text = if source.trim_start().starts_with('{') {
            source.to_owned()
        } else {
            read_first(source, folders)?
        };
        let contract: Value = serde_json::from_str(&text).map_err(|error| error.to_string())?;
        let contract = contract.as_object().ok_or("must be a JSON object")?;
        let known = [
            "version",
            "files",
            "check",
            "check_timeout_secs",
            "attempts",
            "ends_when_complete",
        ];
        if let Some(name) = contract.keys().find(|name| !known.contains(&name.as_str())) {
            return Err(format!("unknown field \"{name}\""));
        }
        if contract.get("version").is_some_and(|version| version != 1) {
            return Err("only version 1 is known".into());
        }
        let number = |name: &str, default: u64, most: u64| match contract.get(name) {
            None => Ok(default),
            Some(value) => value
                .as_u64()
                .filter(|value| (1..=most).contains(value))
                .ok_or(format!("\"{name}\" must be a number from 1 to {most}")),
        };
        let files = match contract.get("files") {
            None => Vec::new(),
            Some(files) => files
                .as_array()
                .ok_or("\"files\" must be an array")?
                .iter()
                .map(|file| Expected::read(file, folders))
                .collect::<std::result::Result<_, _>>()?,
        };
        let check = match contract.get("check") {
            None => None,
            Some(check) => Some(
                check
                    .as_str()
                    .filter(|check| !check.trim().is_empty())
                    .ok_or("\"check\" must be a command line")?
                    .to_owned(),
            ),
        };
        let ends_when_complete = match contract.get("ends_when_complete") {
            None => false,
            Some(Value::Bool(ends)) => *ends,
            Some(_) => return Err("\"ends_when_complete\" must be true or false".into()),
        };
        if ends_when_complete && files.iter().all(|file| file.schema.is_none()) {
            return Err("\"ends_when_complete\" needs a file with a \"schema\"".into());
        }
        Ok(Self {
            files,
            check,
            ends_when_complete,
            check_timeout: Duration::from_secs(number("check_timeout_secs", 600, 86_400)?),
            attempts: number("attempts", 3, 10)?,
        })
    }

    /// What the agent hears of the JSON files it has to deliver, whenever one of
    /// them has changed: whether its schema accepts it and what is in it. Agents
    /// used to write a script for that and to spend a call on it.
    pub fn watch(
        &self,
        worktree: &Path,
    ) -> Option<impl Fn(&Path) -> Option<greppy_agent::WorkNote> + Send + Sync + 'static> {
        // A link is refused when the work is handed in. Of a folder it matters
        // that there is something in it.
        let state = |place: &Path| {
            let entry = std::fs::symlink_metadata(place).ok()?;
            if entry.is_dir() {
                return holds_a_file(place).then_some((0, None));
            }
            entry
                .is_file()
                .then(|| (entry.len(), entry.modified().ok()))
        };
        let files = self.files.clone();
        let checked_later = self.check.is_some();
        let ends_when_complete = self.ends_when_complete;
        let at_start = files.iter().map(|file| state(&worktree.join(&file.path)));
        let seen = std::sync::Mutex::new(at_start.collect::<Vec<_>>());
        let has_schema = files.iter().any(|file| file.schema.is_some());
        has_schema.then_some(move |worktree: &Path| {
            let mut seen = seen.lock().ok()?;
            let mut notes = Vec::new();
            let mut changed = false;
            for (file, seen) in files.iter().zip(seen.iter_mut()) {
                let place = worktree.join(&file.path);
                let now = state(&place);
                if now.is_some() && *seen != now {
                    changed = true;
                    notes.extend(file.note(&place));
                }
                *seen = now;
            }
            let complete = changed && files.iter().all(|file| file.is_ready(worktree));
            if complete && !checked_later {
                notes.push("every file to hand in is there and passes these checks".to_owned());
            }
            (complete || !notes.is_empty()).then(|| greppy_agent::WorkNote {
                text: notes.join("\n"),
                finished: complete && ends_when_complete,
            })
        })
    }

    /// Compare the work with what was asked for. `run` executes the check
    /// command where the agent's own commands run, with the same limits.
    /// `baseline_files` names the files there were at a path before the work.
    pub fn verify(
        &self,
        worktree: &Path,
        changes: &dyn Fn() -> std::result::Result<Vec<(char, String)>, String>,
        baseline_files: &dyn Fn(&str) -> Vec<String>,
        run: &mut dyn FnMut(&str) -> CommandResult,
    ) -> Vec<Check> {
        let before = match changes() {
            Ok(changes) => changes,
            Err(error) => return vec![Check::unreadable(&error)],
        };
        let mut checks = Vec::new();
        for expected in &self.files {
            expected.verify(worktree, &before, baseline_files, &mut checks);
        }
        if !self.files.is_empty() {
            if before.is_empty() {
                checks.push(Check::new(
                    "exists",
                    "any file",
                    Err("nothing was changed".into()),
                ));
            }
            let outside: Vec<&str> = before
                .iter()
                .map(|(_, path)| path.as_str())
                .filter(|path| !self.files.iter().any(|expected| expected.covers(path)))
                .collect();
            checks.push(Check::new(
                "scope",
                "changed files",
                if outside.is_empty() {
                    Ok(String::new())
                } else {
                    Err(format!(
                        "changed, but not among the files to deliver:\n{}",
                        clip(&outside.join("\n"))
                    ))
                },
            ));
        }
        if let Some(command) = &self.check {
            // The command may be a script of the repository. It says something
            // only while the scope check proves that the script is unchanged.
            let blocker = checks
                .iter()
                .find(|check| !check.ok && matches!(check.kind, "scope" | "exists"));
            let mut after = Vec::new();
            let outcome = match blocker {
                Some(_) => Check::new(
                    "command",
                    command,
                    Err("not run: the files are not right yet".into()),
                ),
                None => {
                    let result = run(command);
                    // The command may have rewritten what it was to look at.
                    match changes() {
                        Ok(now) => {
                            for expected in &self.files {
                                expected.verify(worktree, &now, baseline_files, &mut after);
                            }
                        }
                        Err(error) => after.push(Check::unreadable(&error)),
                    }
                    Check {
                        kind: "command",
                        subject: command.clone(),
                        ok: result.ok,
                        exit_code: result.exit_code,
                        output: clip(&result.output),
                    }
                }
            };
            checks.push(outcome);
            for check in after.into_iter().filter(|check| !check.ok) {
                let is_known = |known: &Check| {
                    !known.ok && known.kind == check.kind && known.subject == check.subject
                };
                if !checks.iter().any(is_known) {
                    checks.push(check);
                }
            }
        }
        checks
    }
}

/// Folders alone are not handed in.
fn holds_a_file(folder: &Path) -> bool {
    std::fs::read_dir(folder).is_ok_and(|entries| {
        entries.flatten().any(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => holds_a_file(&entry.path()),
            kind => kind.is_ok_and(|kind| kind.is_file()),
        })
    })
}

impl Expected {
    fn read(file: &Value, folders: &[&Path]) -> std::result::Result<Self, String> {
        let file = match file {
            Value::String(path) => json!({ "path": path }),
            other => other.clone(),
        };
        let file = file
            .as_object()
            .ok_or("a file must be a path or an object")?;
        if let Some(name) = file
            .keys()
            .find(|name| !["path", "schema", "required"].contains(&name.as_str()))
        {
            return Err(format!("unknown field \"{name}\" of a file"));
        }
        let path = file
            .get("path")
            .and_then(Value::as_str)
            .ok_or("a file needs a \"path\"")?;
        let directory = path.ends_with('/');
        let path = path.trim_start_matches("./").trim_end_matches('/');
        if path.is_empty()
            || !Path::new(path)
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(format!("\"{path}\" must be a path inside the repository"));
        }
        let required = match file.get("required") {
            None => true,
            Some(Value::Bool(required)) => *required,
            Some(_) => return Err("\"required\" must be true or false".into()),
        };
        let schema = match file.get("schema") {
            None => None,
            Some(Value::String(name)) => Some(
                serde_json::from_str(&read_first(name, folders)?)
                    .map_err(|error| format!("schema {name}: {error}"))?,
            ),
            Some(inline) => Some(inline.clone()),
        }
        .map(Schema::new)
        .transpose()
        .map_err(|error| format!("schema of {path}: {error}"))?;
        if directory && schema.is_some() {
            return Err(format!("{path}/ is a folder and cannot have a schema"));
        }
        Ok(Self {
            path: path.to_owned(),
            directory,
            required,
            schema,
        })
    }

    fn note(&self, place: &Path) -> Option<String> {
        let schema = self.schema.as_ref()?;
        let path = &self.path;
        Some(match read_json(place) {
            Err(error) => format!("{path}: {error}"),
            Ok(data) => match schema.errors(&data) {
                errors if errors.is_empty() => {
                    format!(
                        "{path} is valid JSON and matches its schema{}",
                        outline(&data)
                    )
                }
                errors => format!(
                    "{path} does not match its schema:\n{}",
                    clip(&errors.join("\n"))
                ),
            },
        })
    }

    /// Whether nothing is missing from this file as far as it can be checked.
    fn is_ready(&self, worktree: &Path) -> bool {
        let place = worktree.join(&self.path);
        let Ok(entry) = std::fs::symlink_metadata(&place) else {
            return !self.required;
        };
        if self.directory {
            return holds_a_file(&place);
        }
        entry.is_file()
            && self.schema.as_ref().is_none_or(|schema| {
                read_json(&place).is_ok_and(|data| schema.errors(&data).is_empty())
            })
    }

    fn covers(&self, path: &str) -> bool {
        path.strip_prefix(&self.path)
            .is_some_and(|rest| rest.is_empty() || (self.directory && rest.starts_with('/')))
    }

    fn verify(
        &self,
        worktree: &Path,
        changes: &[(char, String)],
        baseline_files: &dyn Fn(&str) -> Vec<String>,
        checks: &mut Vec<Check>,
    ) {
        let place = worktree.join(&self.path);
        // Links are not followed: they could point out of the delivery.
        let there = std::fs::symlink_metadata(&place).ok();
        let is_file = |path: &str| {
            std::fs::symlink_metadata(worktree.join(path)).is_ok_and(|entry| entry.is_file())
        };
        let changed = changes
            .iter()
            .any(|(status, path)| *status != 'D' && self.covers(path) && is_file(path));
        // What was there before is handed in as long as it is still there. A
        // folder alone may hold only what Git leaves out.
        let delivered = changed
            || (there.is_some() && baseline_files(&self.path).iter().any(|path| is_file(path)));
        let found = match &there {
            _ if delivered && self.directory => Ok(String::new()),
            Some(entry) if delivered && entry.is_file() => Ok(String::new()),
            Some(entry) if !self.directory && !entry.is_file() => {
                Err("is not a regular file".to_owned())
            }
            Some(_) if self.directory => Err("holds no file to deliver".to_owned()),
            Some(_) => Err("exists, but Git ignores it (see .gitignore)".to_owned()),
            None => Err("is missing".to_owned()),
        };
        if there.is_none() && !self.required {
            return;
        }
        let usable = found.is_ok();
        checks.push(Check::new("exists", &self.path, found));
        if let (Some(schema), true) = (&self.schema, usable) {
            let errors = read_json(&place).map(|data| schema.errors(&data));
            checks.push(Check::new(
                "schema",
                &self.path,
                match errors {
                    Ok(errors) if errors.is_empty() => Ok(String::new()),
                    Ok(errors) => Err(errors.join("\n")),
                    Err(error) => Err(error),
                },
            ));
        }
    }
}

/// The same for a JSON file that was just written; nothing for any other text.
pub(crate) fn json_outline(content: &[u8]) -> Option<String> {
    if content.len() as u64 > MAX_JSON_BYTES {
        return None;
    }
    let data = serde_json::from_slice(content).ok()?;
    Some(outline(&data))
}

/// What the lists in a file hold: how many entries, and the short text that
/// tells them apart if they have one.
fn outline(data: &Value) -> String {
    let Some(object) = data.as_object() else {
        return String::new();
    };
    let lists = object.iter().filter_map(|(name, value)| {
        let entries = value.as_array()?;
        let mut line = format!("\n- {name}: {}", entries.len());
        if let Some(names) = names_of(entries) {
            line.push_str(&format!(" ({})", names.join(", ")));
        }
        Some(line)
    });
    lists.take(12).collect()
}

/// The first field that names every entry, each one differently.
fn names_of(entries: &[Value]) -> Option<Vec<&str>> {
    let first = entries.first()?.as_object()?;
    first.keys().find_map(|key| {
        let names: Vec<&str> = entries
            .iter()
            .map(|entry| entry.get(key)?.as_str())
            .collect::<Option<_>>()?;
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        let is_name = |name: &&str| (1..=40).contains(&name.len()) && !name.contains('\n');
        (names.len() <= 30 && sorted.len() == names.len() && names.iter().all(is_name))
            .then_some(names)
    })
}

impl Check {
    fn new(
        kind: &'static str,
        subject: impl Into<String>,
        result: std::result::Result<String, String>,
    ) -> Self {
        let ok = result.is_ok();
        Self {
            kind,
            subject: subject.into(),
            ok,
            exit_code: None,
            output: result.unwrap_or_else(|error| error),
        }
    }

    /// The work itself could not be examined.
    pub fn unreadable(error: &str) -> Self {
        Self::new("scope", "changed files", Err(error.to_owned()))
    }

    fn to_json(&self) -> Value {
        json!({
            "kind": self.kind, "subject": self.subject, "ok": self.ok,
            "exit_code": self.exit_code, "output": self.output,
        })
    }

    fn line(&self) -> String {
        let mut line = format!("{} {}", self.kind, self.subject);
        if let Some(code) = self.exit_code.filter(|_| !self.ok) {
            line.push_str(&format!(" (exit {code})"));
        }
        if !self.output.is_empty() && !self.ok {
            line.push_str(&format!(": {}", self.output));
        }
        line
    }
}

pub fn all_ok(checks: &[Check]) -> bool {
    checks.iter().all(|check| check.ok)
}

/// What the agent is told when a check fails: the facts, nothing else.
pub fn feedback(checks: &[Check]) -> String {
    let failed: Vec<String> = checks
        .iter()
        .filter(|check| !check.ok)
        .map(Check::line)
        .collect();
    format!("Delivery checks failed:\n{}", failed.join("\n"))
}

// ------------------------------------------------------------------ record --

/// How the run went, for the record.
#[derive(Default)]
pub struct Ending {
    /// Why the run is not finished; `None` when it is.
    pub reason: Option<String>,
    pub checks: Vec<Check>,
    pub attempts: u64,
    /// Whether a contract was given: only then does the answer's own
    /// `Status:` line decide too.
    pub contract: Option<Contract>,
    /// greppy's data folder, which holds the records. During a run the
    /// environment names the private one of the agent.
    pub data_root: PathBuf,
    /// Where the run was started, when greppy keeps the repository itself.
    pub folder: Option<PathBuf>,
}

/// Commit what the run did, keep it under its id and describe it.
///
/// Returns the outcome for the caller's own output and the `delivery` object.
pub fn hand_in(
    workspace: &AgentWorkspace,
    message: &str,
    ending: &Ending,
) -> std::result::Result<(RunOutcome, Value), greppy_agent::WorkspaceError> {
    let outcome = workspace.deliver(message)?;
    let RunOutcome::Proposal {
        commit, ref_name, ..
    } = &outcome
    else {
        unreachable!("a delivery always has a commit");
    };
    let repository = workspace.repo_root();
    let changes =
        greppy_agent::changed_files(repository, workspace.baseline_view_commit(), commit)?;
    let reported = reported_status(message);
    let mut reason = ending.reason.clone().or_else(|| {
        ending
            .checks
            .iter()
            .find(|check| !check.ok)
            .map(Check::line)
    });
    if reason.is_none() && ending.contract.is_some() {
        reason = reported
            .filter(|status| *status != "done")
            .map(|status| format!("the agent reports: {status}"));
    }
    let status = match (&reason, changes.is_empty()) {
        (None, _) => "done",
        (Some(_), false) => "partial",
        (Some(_), true) => "blocked",
    };
    let base = workspace.base_commit();
    let managed = ending.folder.is_some();
    let mut record = json!({
        "version": 1,
        "id": workspace.run_id(),
        "status": status,
        "reason": reason,
        "reported": reported,
        "repository": repository,
        "managed": managed,
        "folder": ending.folder,
        "base": base,
        "commit": commit,
        "ref": ref_name,
        "description": message,
        "files": describe(repository, commit, &changes, ending.contract.as_ref()),
        "checks": ending.checks.iter().map(Check::to_json).collect::<Vec<_>>(),
        "attempts": ending.attempts,
        "bundle": null,
        "created": seconds_now(),
    });
    let folder = ending.data_root.join("deliveries");
    // The commit exists already. A record that cannot be written must not take
    // the result away from the caller.
    if let Err(error) = std::fs::create_dir_all(&folder)
        .map_err(|error| error.to_string())
        .and_then(|()| {
            remove_old_bundles(&folder);
            record["bundle"] = write_bundle(&folder, &record)?;
            save(&folder, &record).map_err(|error| error.to_string())
        })
    {
        eprintln!("greppy -p: the delivery is not registered for export: {error}");
    }
    if let Some(record) = record.as_object_mut() {
        record.remove("created");
        record.remove("folder");
    }
    Ok((outcome, record))
}

/// The `delivery` of a run that ended before it had a workspace.
pub fn nothing(run_id: &str, reason: &str) -> Value {
    json!({
        "version": 1, "id": run_id, "status": "blocked", "reason": reason,
        "reported": null, "repository": null, "managed": false, "base": null,
        "commit": null, "ref": null, "description": "", "files": [], "checks": [],
        "attempts": 0, "bundle": null,
    })
}

/// `Status: done, partial or blocked`, as the final answer states it.
fn reported_status(answer: &str) -> Option<&'static str> {
    answer.lines().find_map(|line| {
        let plain: String = line
            .chars()
            .filter(|c| !matches!(c, '*' | '_' | '`' | '#' | '>'))
            .collect();
        let status = plain.trim().strip_prefix("Status:")?.trim().to_lowercase();
        ["done", "partial", "blocked"]
            .into_iter()
            .find(|word| status.starts_with(word))
    })
}

fn describe(
    repository: &Path,
    commit: &str,
    changes: &[(char, String)],
    contract: Option<&Contract>,
) -> Vec<Value> {
    changes
        .iter()
        .map(|(status, path)| {
            let content = (*status != 'D')
                .then(|| {
                    git(
                        repository,
                        &["cat-file", "blob", &format!("{commit}:{path}")],
                    )
                    .ok()
                })
                .flatten();
            let required = contract.is_some_and(|contract| {
                contract
                    .files
                    .iter()
                    .any(|expected| expected.required && expected.covers(path))
            });
            json!({
                "path": path,
                "change": match status { 'A' => "added", 'D' => "deleted", _ => "modified" },
                "bytes": content.as_ref().map(Vec::len),
                "sha256": content.as_deref().map(sha256),
                "required": required,
            })
        })
        .collect()
}

fn store() -> PathBuf {
    greppy_core::cache::data_root().join("deliveries")
}

fn save(folder: &Path, record: &Value) -> std::io::Result<()> {
    let id = record["id"].as_str().unwrap_or_default();
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    serde_json::to_writer_pretty(&mut file, record)?;
    file.persist(folder.join(format!("{id}.json")))?;
    Ok(())
}

fn write_bundle(folder: &Path, record: &Value) -> std::result::Result<Value, String> {
    let text = |name: &str| record[name].as_str().unwrap_or_default();
    let path = folder.join(format!("{}.bundle", text("id")));
    let file = path.to_str().ok_or("the data folder is not UTF-8")?;
    let known = format!("^{}", text("base"));
    let mut args = vec!["bundle", "create", file, text("ref")];
    // Who receives it has the start commit, unless greppy made the repository.
    if record["managed"] != true {
        args.push(&known);
    }
    git(Path::new(text("repository")), &args)?;
    let content = std::fs::read(&path).map_err(|error| error.to_string())?;
    Ok(json!({"bytes": content.len(), "sha256": sha256(&content)}))
}

fn remove_old_bundles(folder: &Path) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let old = entry
            .metadata()
            .and_then(|entry| entry.modified())
            .is_ok_and(|time| time.elapsed().is_ok_and(|age| age > BUNDLE_LIFETIME));
        if old
            && entry
                .path()
                .extension()
                .is_some_and(|kind| kind == "bundle")
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The record of a run, by id, by the beginning of an id or by ref.
pub fn load(name: &str) -> Result<Value> {
    let id = name.strip_prefix(REF_PREFIX).unwrap_or(name);
    let mut found: Vec<Value> = records()
        .into_iter()
        .filter(|record| {
            record["id"]
                .as_str()
                .is_some_and(|known| !id.is_empty() && known.starts_with(id))
        })
        .collect();
    if let Some(exact) = found.iter().position(|record| record["id"] == id) {
        return Ok(found.swap_remove(exact));
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(Error::Invalid(format!(
            "no delivery {name}; `greppy delivery list` shows them"
        ))),
        many => Err(Error::Invalid(format!(
            "{many} deliveries begin with {name}"
        ))),
    }
}

/// All records, the newest first.
fn records() -> Vec<Value> {
    let mut records: Vec<Value> = std::fs::read_dir(store())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|kind| kind == "json"))
        .filter_map(|entry| serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok())
        .collect();
    records.sort_by_key(|record| std::cmp::Reverse(record["created"].as_u64()));
    records
}

// ---------------------------------------------------------------- commands --

#[derive(Debug, Subcommand)]
pub enum DeliveryCommand {
    /// Show the deliveries of all runs, the newest first.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show what a run handed in: status, answer, files and checks.
    Show {
        /// Run id, or the beginning of one.
        id: String,
        /// Also print the changes.
        #[arg(long)]
        diff: bool,
        #[arg(long)]
        json: bool,
    },
    /// Take the changes over into the checkout, without a commit.
    Accept {
        id: String,
        /// Take them over here instead of where the run was started.
        #[arg(long, value_name = "DIR")]
        to: Option<PathBuf>,
    },
    /// Remove a delivery.
    Reject { id: String },
    /// Write a delivery as a Git bundle to standard output, for another machine:
    /// `git fetch FILE 'refs/greppy/agent/*:refs/greppy/agent/*'`.
    Export {
        id: String,
        /// Write to this file instead.
        #[arg(long, short, value_name = "FILE")]
        output: Option<PathBuf>,
    },
}

pub fn dispatch(command: DeliveryCommand) -> Result<i32> {
    if std::env::var_os(greppy_agent::AGENT_RUN_ENV).is_some() {
        return Err(Error::Invalid(
            "deliveries are for the caller of a run; inside a run, finish the task and the \
             work is handed in by itself"
                .into(),
        ));
    }
    match command {
        DeliveryCommand::List { json } => {
            for mut record in records() {
                if json {
                    if let Some(record) = record.as_object_mut() {
                        record.remove("description");
                    }
                    println!("{record}");
                    continue;
                }
                let title = record["description"].as_str().unwrap_or_default();
                println!(
                    "{}  {:8} {:2} files  {}",
                    text(&record, "id"),
                    decision(&record),
                    record["files"].as_array().map_or(0, Vec::len),
                    title.lines().next().unwrap_or_default(),
                );
            }
        }
        DeliveryCommand::Show { id, diff, json } => {
            let record = load(&id)?;
            if json {
                println!("{record:#}");
            } else {
                print!("{}", overview(&record));
            }
            if diff {
                let changes = git(
                    Path::new(text(&record, "repository")),
                    &["show", "--format=", text(&record, "commit")],
                )
                .map_err(Error::Invalid)?;
                write_out(&changes)?;
            }
        }
        DeliveryCommand::Accept { id, to } => return accept(load(&id)?, to),
        DeliveryCommand::Reject { id } => {
            let record = load(&id)?;
            let (id, ref_name) = (text(&record, "id"), text(&record, "ref"));
            greppy_agent::discard_proposal(Path::new(text(&record, "repository")), ref_name)
                .map_err(|error| Error::Invalid(error.to_string()))?;
            for kind in ["bundle", "json"] {
                let _ = std::fs::remove_file(store().join(format!("{id}.{kind}")));
            }
            println!("rejected {id}; its commit was {}", text(&record, "commit"));
        }
        DeliveryCommand::Export { id, output } => {
            let record = load(&id)?;
            let bundle = store().join(format!("{}.bundle", text(&record, "id")));
            if !bundle.is_file() {
                write_bundle(&store(), &record).map_err(Error::Invalid)?;
            }
            let content = std::fs::read(&bundle)
                .map_err(|error| Error::Invalid(format!("{}: {error}", bundle.display())))?;
            match output {
                Some(path) => std::fs::write(&path, content)
                    .map_err(|error| Error::Invalid(format!("{}: {error}", path.display())))?,
                None => write_out(&content)?,
            }
        }
    }
    Ok(0)
}

fn accept(mut record: Value, to: Option<PathBuf>) -> Result<i32> {
    let invalid = |error: String| Error::Invalid(error);
    let ref_name = text(&record, "ref").to_owned();
    if record["files"].as_array().is_none_or(Vec::is_empty) {
        println!("this delivery changes no file; its answer is in `greppy delivery show`");
    } else if record["managed"] == true {
        let folder = to
            .or_else(|| record["folder"].as_str().map(PathBuf::from))
            .ok_or_else(|| invalid("say where to put the files: --to DIR".into()))?;
        let repository = PathBuf::from(text(&record, "repository"));
        let mut files = Vec::new();
        for file in record["files"].as_array().into_iter().flatten() {
            let path = text(file, "path");
            if file["change"] == "deleted" {
                continue;
            }
            let revision = format!("{}:{path}", text(&record, "commit"));
            let content = git(&repository, &["cat-file", "blob", &revision]).map_err(invalid)?;
            let target = folder.join(path);
            // Nothing is written before all of them are known to fit.
            match std::fs::symlink_metadata(&target) {
                Ok(_) if std::fs::read(&target).ok().as_ref() != Some(&content) => {
                    println!(
                        "{} exists and is different; nothing was written",
                        target.display()
                    );
                    return Ok(i32::from(crate::agent::EXIT_CONFLICT));
                }
                _ => files.push((target, content)),
            }
        }
        for (target, content) in &files {
            target
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(target, content))
                .map_err(|error| invalid(format!("{}: {error}", target.display())))?;
            println!("{}", target.display());
        }
    } else {
        let target = to.unwrap_or_else(|| PathBuf::from(text(&record, "repository")));
        match greppy_agent::apply_proposal(&target, &ref_name) {
            Ok(()) => {}
            Err(
                greppy_agent::WorkspaceError::DirtyTarget { detail, .. }
                | greppy_agent::WorkspaceError::Conflict { detail, .. },
            ) => {
                println!("{detail}");
                return Ok(i32::from(crate::agent::EXIT_CONFLICT));
            }
            Err(error) => return Err(invalid(error.to_string())),
        }
    }
    record["decision"] = json!("accepted");
    save(&store(), &record).map_err(|error| invalid(error.to_string()))?;
    println!("accepted {}", text(&record, "id"));
    Ok(0)
}

fn decision(record: &Value) -> &str {
    record["decision"]
        .as_str()
        .unwrap_or_else(|| text(record, "status"))
}

fn overview(record: &Value) -> String {
    let mut out = format!("delivery {}: {}", text(record, "id"), decision(record));
    if let Some(reason) = record["reason"].as_str() {
        out.push_str(&format!(" — {reason}"));
    }
    out.push_str(&format!("\n\n{}\n", text(record, "description").trim()));
    for file in record["files"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "\n{:8} {}",
            text(file, "change"),
            text(file, "path")
        ));
        if let Some(bytes) = file["bytes"].as_u64() {
            out.push_str(&format!("  {bytes} bytes"));
        }
    }
    for check in record["checks"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "\n{} {} {}",
            if check["ok"] == true {
                "ok    "
            } else {
                "failed"
            },
            text(check, "kind"),
            text(check, "subject"),
        ));
    }
    let id = text(record, "id");
    out.push_str(&format!(
        "\n\naccept: greppy delivery accept {id}\nreject: greppy delivery reject {id}\n\
         rework: greppy -p \"WHAT TO CHANGE\" --on {id}\n"
    ));
    out
}

// ----------------------------------------------------------------- helpers --

fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value[name].as_str().unwrap_or_default()
}

fn seconds_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn sha256(content: &[u8]) -> String {
    format!("{:x}", Sha256::digest(content))
}

fn clip(text: &str) -> String {
    let text = text.trim_end();
    match text.char_indices().nth(MAX_OUTPUT_CHARS) {
        None => text.to_owned(),
        Some((end, _)) => format!("{}\n…", &text[..end]),
    }
}

fn read_first(name: &str, folders: &[&Path]) -> std::result::Result<String, String> {
    let mut last = format!("{name} not found");
    for folder in folders {
        match std::fs::read_to_string(folder.join(name)) {
            Ok(text) => return Ok(text),
            Err(error) => last = format!("{}: {error}", folder.join(name).display()),
        }
    }
    Err(last)
}

fn read_json(path: &Path) -> std::result::Result<Value, String> {
    let size = std::fs::metadata(path)
        .map_err(|error| error.to_string())?
        .len();
    if size > MAX_JSON_BYTES {
        return Err(format!("is too large to check ({size} bytes)"));
    }
    let content = std::fs::read(path).map_err(|error| error.to_string())?;
    serde_json::from_slice(&content).map_err(|error| format!("is not valid JSON: {error}"))
}

fn write_out(content: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(content)
        .and_then(|()| stdout.flush())
        .map_err(|error| Error::Invalid(error.to_string()))
}

/// Top folder of the repository `folder` is in.
pub fn repository_root(folder: &Path) -> PathBuf {
    git(folder, &["rev-parse", "--show-toplevel"])
        .ok()
        .and_then(|root| String::from_utf8(root).ok())
        .map_or_else(|| folder.to_owned(), |root| root.trim_end().into())
}

fn git(repository: &Path, args: &[&str]) -> std::result::Result<Vec<u8>, String> {
    let output = greppy_git::command()
        .args(args)
        .current_dir(repository)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

#[cfg(test)]
#[path = "delivery_tests.rs"]
mod tests;
