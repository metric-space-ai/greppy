//! `greppy-discover` — file inventory, ignore-rule walking, language
//! detection, and workspace fingerprinting.
//!
//! The file walker respects gitignore (via
//! the `ignore` crate) and returns a stable list of `(rel_path,
//! absolute_path)` pairs in deterministic order.

#![deny(rust_2018_idioms)]

use std::io::{self, Read};
use std::path::{Path, PathBuf};

use greppy_core::{Error, Result};

pub mod binary;
pub mod language;
pub mod skip;

pub use binary::{is_binary_bytes, is_binary_file, SNIFF_PREFIX_BYTES};
pub use language::{detect_language, detect_language_with_shebang, DetectedLanguage};
pub use skip::{
    is_generated_dir, is_ignored_file, SkipPolicy, DEFAULT_MAX_FILE_SIZE, GENERATED_DIRS,
    IGNORED_SUFFIXES, OUTPUT_OR_SOURCE_DIRS,
};

/// Directory basenames that are always excluded from the walk,
/// independent of any `.gitignore` content. These mirror the
/// non-negotiable excludes the indexer relies on:
///
/// - `.git` — VCS metadata (the `ignore` crate also excludes it via
///   `standard_filters`, but we enforce it here too so the walk is
///   correct even when git handling is disabled or the dir is not a
///   repo).
/// - `target` — Rust build artifacts, unless Git tracks source in it (see
///   [`OUTPUT_OR_SOURCE_DIRS`]).
/// - `.vendor` — a vendored mirror in this repo.
/// - `.greppy` — greppy' own per-workspace state/sidecar directory;
///   indexing it would record our own outputs as project files and make
///   freshness permanently stale (cf. the store-dir filter).
///
/// Excluding by *basename* (not just top-level prefix) means a nested
/// `foo/target/` or `vendored/.git/` is dropped too, matching upstream
/// `ALWAYS_SKIP_DIRS` basename semantics.
const ALWAYS_SKIP_DIRS: &[&str] = &[".git", "target", ".vendor", ".greppy"];

/// True if any path component of `rel` is an always-skip directory.
fn has_skipped_dir_component(rel: &str) -> bool {
    rel.split('/').any(|seg| ALWAYS_SKIP_DIRS.contains(&seg))
}

/// One file in the workspace, with both the absolute path and the
/// workspace-relative path. The relative path is what we store in the
/// graph; the absolute path is what we read.
///
/// `size`, `mtime_ns`, `ctime_ns`, and `file_id` carry the file metadata captured during the
/// walk so the indexer and freshness layers can compare against stored
/// `file_state` without an extra `stat(2)` per file. They are
/// `Option<…>` so existing call sites that build an `InventoryEntry`
/// by literal (e.g. test fixtures in dependent crates) keep working with
/// `..Default::default()`, and so a metadata read that fails mid-walk
/// degrades to `None` rather than aborting the inventory. `walk` always
/// populates them when the platform `stat` succeeds.
///
/// - `size`: file length in bytes (`st_size`).
/// - `mtime_ns`: last-modification time as nanoseconds since the Unix
///   epoch. Signed so pre-epoch mtimes (rare, but legal) are
///   representable, matching the `mtime_ns` column the freshness layer
///   stores.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InventoryEntry {
    pub rel_path: String,
    pub abs_path: PathBuf,
    /// File size in bytes, captured during the walk. `None` when metadata
    /// could not be read.
    pub size: Option<u64>,
    /// Last-modification time in nanoseconds since the Unix epoch,
    /// captured during the walk. `None` when metadata could not be read
    /// or the platform time is before the epoch in a way that cannot be
    /// represented.
    pub mtime_ns: Option<i64>,
    /// Metadata-change time in nanoseconds since the Unix epoch. On Tier-1
    /// Unix platforms this changes even when an editor restores the mtime.
    pub ctime_ns: Option<i64>,
    /// Stable filesystem identity (inode on Tier-1 Unix platforms).
    pub file_id: Option<u64>,
}

/// Explicit include/exclude globs supplied by a caller.
///
/// These use the `ignore` crate's override semantics: include globs are
/// whitelist patterns, exclude globs are blacklist patterns. When at
/// least one include glob exists, non-matching files are left out of the
/// inventory. Directory traversal still follows gitignore, global
/// excludes and the active [`SkipPolicy`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalkOverrides {
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
}

impl WalkOverrides {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.includes.is_empty() && self.excludes.is_empty()
    }

    pub fn include(mut self, glob: impl Into<String>) -> Self {
        self.includes.push(glob.into());
        self
    }

    pub fn exclude(mut self, glob: impl Into<String>) -> Self {
        self.excludes.push(glob.into());
        self
    }

    /// Stable, order-preserving key for this override set.
    ///
    /// Include and exclude order within each class is part of the policy,
    /// so this deliberately does not sort either list. Excludes are
    /// applied after includes by [`build_ignore_overrides`].
    pub fn scope_key(&self) -> String {
        if self.is_empty() {
            return "default".into();
        }
        let mut out = String::from("v1");
        for include in &self.includes {
            append_scope_part(&mut out, 'I', include);
        }
        for exclude in &self.excludes {
            append_scope_part(&mut out, 'E', exclude);
        }
        out
    }
}

fn append_scope_part(out: &mut String, kind: char, glob: &str) {
    out.push(';');
    out.push(kind);
    out.push_str(&glob.len().to_string());
    out.push(':');
    out.push_str(glob);
}

impl InventoryEntry {
    /// Build an entry from just its paths, leaving metadata unset.
    /// Convenience for callers (and tests) that do not have `stat`
    /// metadata on hand; the walker fills `size`/`mtime_ns` itself.
    pub fn new(rel_path: impl Into<String>, abs_path: impl Into<PathBuf>) -> Self {
        Self {
            rel_path: rel_path.into(),
            abs_path: abs_path.into(),
            size: None,
            mtime_ns: None,
            ctime_ns: None,
            file_id: None,
        }
    }
}

/// Metadata used to prove that bytes came from one stable file version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StableFileMetadata {
    pub size: u64,
    pub mtime_ns: Option<i64>,
    pub ctime_ns: Option<i64>,
    pub file_id: Option<u64>,
}

/// Read `(size, mtime_ns, ctime_ns, file_id)` for a file.
/// error. `mtime_ns` is nanoseconds since the Unix epoch; times before
/// the epoch are encoded as negative values. This is the single place
/// the walker turns a `std::fs::Metadata` into the additive
/// `InventoryEntry` fields, so the conversion (and its saturation
/// behaviour for out-of-range durations) lives in one tested spot.
fn metadata_fields(
    meta: &std::fs::Metadata,
) -> (Option<u64>, Option<i64>, Option<i64>, Option<u64>) {
    let size = Some(meta.len());
    let mtime_ns = meta.modified().ok().map(|mt| {
        match mt.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
            // Pre-epoch mtime: encode as a negative offset.
            Err(e) => {
                let back = e.duration().as_nanos();
                i64::try_from(back).map(|v| -v).unwrap_or(i64::MIN)
            }
        }
    });
    let (ctime_ns, file_id) = unix_identity_fields(meta);
    (size, mtime_ns, ctime_ns, file_id)
}

#[cfg(unix)]
fn unix_identity_fields(meta: &std::fs::Metadata) -> (Option<i64>, Option<u64>) {
    use std::os::unix::fs::MetadataExt;

    let seconds = meta.ctime();
    let nanos = meta.ctime_nsec();
    let ctime_ns = seconds
        .checked_mul(1_000_000_000)
        .and_then(|value| value.checked_add(nanos));
    (ctime_ns, Some(meta.ino()))
}

#[cfg(not(unix))]
fn unix_identity_fields(_meta: &std::fs::Metadata) -> (Option<i64>, Option<u64>) {
    (None, None)
}

/// Convert metadata obtained through an open handle into a comparable
/// snapshot signature.
pub fn stable_metadata(meta: &std::fs::Metadata) -> StableFileMetadata {
    let (_, mtime_ns, ctime_ns, file_id) = metadata_fields(meta);
    StableFileMetadata {
        size: meta.len(),
        mtime_ns,
        ctime_ns,
        file_id,
    }
}

/// Read a regular file through one handle and verify with `fstat` before and
/// after the read that the bytes belong to a stable version. A racing editor
/// gets two retries; a persistently changing file is rejected rather than
/// admitted to a snapshot with mismatched metadata.
pub fn read_stable_file(path: &Path) -> io::Result<(Vec<u8>, StableFileMetadata)> {
    const ATTEMPTS: usize = 3;
    for attempt in 0..ATTEMPTS {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            #[cfg(target_os = "linux")]
            const O_NOFOLLOW: i32 = 0x20_000;
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            const O_NOFOLLOW: i32 = 0x0000_0100;
            #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "ios")))]
            const O_NOFOLLOW: i32 = 0;
            options.custom_flags(O_NOFOLLOW);
        }
        let mut file = options.open(path)?;
        let before = stable_metadata(&file.metadata()?);
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", path.display()),
            ));
        }
        let mut bytes = Vec::with_capacity(before.size.min(16 * 1024 * 1024) as usize);
        file.read_to_end(&mut bytes)?;
        let after = stable_metadata(&file.metadata()?);
        if before == after && after.size == bytes.len() as u64 {
            return Ok((bytes, after));
        }
        if attempt + 1 == ATTEMPTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} changed while it was being read", path.display()),
            ));
        }
    }
    unreachable!()
}

/// Walk `root` and return every regular file under it that is not
/// excluded by a `.gitignore`, `.ignore`, or global ignore file.
///
/// Sort order is lexicographic on `rel_path` so two runs against the
/// same workspace produce the same inventory.
///
/// The walker also skips the workspace's own store directory
/// (`store/<16-hex>/`, `target/store/<16-hex>/`, etc.) so the indexer's
/// own DB file is not recorded as a project file.
/// When the platform locator lives outside `root` (the default
/// on macOS / Linux), this filter is a no-op.
/// True if `rel` looks like a path inside the workspace's own store
/// directory (`store/<16-hex-chars>[/...]`). The 16-hex component is
/// what the platform-locator produces (see `greppy_core::workspace`).
fn is_store_rel_path(rel: &str) -> bool {
    // We accept any segment that matches `store/<16 hex>/...`.
    // The whole component after `store/` must be 16 hex chars exactly.
    let mut segs = rel.split('/').peekable();
    while let Some(s) = segs.next() {
        if s == "store" {
            if let Some(next) = segs.peek() {
                if next.len() == 16 && next.chars().all(|c| c.is_ascii_hexdigit()) {
                    return true;
                }
            }
        }
    }
    false
}

pub fn walk(root: &Path) -> Result<Vec<InventoryEntry>> {
    walk_with_policy(root, &skip::SkipPolicy::walk_default())
}

/// Like [`walk`], but with an explicit [`skip::SkipPolicy`] controlling
/// the generated-dir / ignored-suffix / size heuristics that run *in
/// addition* to gitignore. [`walk`] is exactly
/// `walk_with_policy(root, &SkipPolicy::walk_default())` — generated
/// *directories* are skipped but file-level suffix/pattern/size dropping
/// is left to the consumer (the indexer does its own oversize/binary
/// accounting). Pass [`skip::SkipPolicy::default`] for full upstream
/// `ALWAYS_*` breadth, or [`skip::SkipPolicy::unrestricted`] to disable
/// every added heuristic.
///
/// ## Symlink policy
///
/// Symlinks are never followed (`follow_links(false)`), matching upstream
/// `safe_stat`, which `lstat`s every entry and drops anything with
/// `S_ISLNK`. This is enforced two ways:
///
/// 1. The walker does not descend through symlinked directories, so a
///    symlink that points back into an ancestor cannot create an infinite
///    loop, and a symlink that points *outside* `root` cannot pull
///    external files into the inventory.
/// 2. Each candidate file's own `symlink_metadata` is checked: if the
///    entry itself is a symlink (a symlinked regular file), it is skipped
///    rather than inventoried via its target. This prevents a symlink
///    whose target lives outside the repo root — or forms a loop — from
///    being recorded.
///
/// The metadata captured for surviving entries (`size`, `mtime_ns`) comes
/// from this same non-following `symlink_metadata` call, so no extra
/// `stat` is performed.
pub fn walk_with_policy(root: &Path, policy: &skip::SkipPolicy) -> Result<Vec<InventoryEntry>> {
    walk_with_policy_and_overrides(root, policy, &WalkOverrides::empty())
}

/// Like [`walk_with_policy`], but with explicit include/exclude override
/// globs in addition to normal gitignore/global-exclude handling.
pub fn walk_with_policy_and_overrides(
    root: &Path,
    policy: &skip::SkipPolicy,
    overrides: &WalkOverrides,
) -> Result<Vec<InventoryEntry>> {
    walk_scoped_with_policy_and_overrides(root, policy, overrides, None)
}

fn configured_store_relative_to(root: &Path) -> Result<Option<PathBuf>> {
    let Ok(configured) = std::env::var("GREPPY_STORE_DIR") else {
        return Ok(None);
    };
    let configured = PathBuf::from(configured);
    let configured = if configured.is_absolute() {
        configured
    } else {
        std::path::absolute(&configured).unwrap_or(configured)
    };
    // Cache setup precedes every production discovery walk, so the configured
    // root exists here. Canonicalising both sides follows symlinked parents and
    // avoids making a lexical path spelling into a containment boundary.
    let Ok(store_root) = configured.canonicalize() else {
        return Ok(None);
    };
    let walk_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let Ok(relative) = store_root.strip_prefix(&walk_root) else {
        return Ok(None);
    };
    if relative.as_os_str().is_empty() {
        return Err(Error::Config(
            "GREPPY_STORE_DIR cannot be the indexed workspace itself".into(),
        ));
    }
    Ok(Some(relative.to_path_buf()))
}

fn scoped_hidden_components_are_explicit(relative: &str, scopes: &[String]) -> bool {
    let mut prefix = String::new();
    for component in relative.split('/') {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(component);
        if component.starts_with('.')
            && component.len() > 1
            && !scopes.iter().any(|scope| {
                scope == &prefix
                    || scope
                        .strip_prefix(&prefix)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
        {
            return false;
        }
    }
    true
}

/// Walk only the supplied root-relative files or subtrees while retaining the
/// root's ignore files, skip policy, and symlink boundary.
pub fn walk_scoped_with_policy_and_overrides(
    root: &Path,
    policy: &skip::SkipPolicy,
    overrides: &WalkOverrides,
    scopes: Option<&[String]>,
) -> Result<Vec<InventoryEntry>> {
    use ignore::WalkBuilder;

    let mut entries = Vec::new();
    let mut builder = WalkBuilder::new(root);
    // We do not want to descend into `.git/`, but gitignore handling
    // already excludes it via the project's own `.gitignore`. We also
    // skip the vendored mirror if the workspace happens to be the
    // greppy project itself.
    builder.standard_filters(true);
    // An explicit scope may itself live below a hidden ancestor (for example
    // `.codex/task-evidence`). The ignore crate's hidden filter runs before
    // `filter_entry`, so leave hidden filtering to the scope predicate for
    // scoped walks. It admits hidden entries only when they are explicitly
    // named scope components; ordinary hidden descendants remain excluded.
    if scopes.is_some() {
        builder.hidden(false);
    }
    // Do not follow symlinks: a symlinked directory must not be descended
    // (loop / escape protection), and a symlinked file is handled by the
    // explicit per-entry check below.
    builder.follow_links(false);
    builder.require_git(false);
    // O9: `.gitignore` files ABOVE the walk root may only apply while the
    // root belongs to the same git repository. When the root is itself a
    // repository (`.git` present — a dir, or a file for worktrees and
    // submodules), parent ignore files belong to an OUTER repo (or none)
    // and must not leak in: an unanchored `*/` in a parent `.gitignore`
    // otherwise silently guts the whole index (nested-clone / vendored
    // layouts — observed in the field: 32 nodes instead of 4,573 on serde).
    builder.parents(!root.join(".git").exists());
    if !overrides.is_empty() {
        builder.overrides(build_ignore_overrides(root, overrides)?);
    }
    let store_relative = configured_store_relative_to(root)?;
    if scopes.is_some() || store_relative.is_some() {
        let root = root.to_path_buf();
        let scopes = scopes.map(|scopes| scopes.to_vec());
        let store_relative = store_relative.clone();
        builder.filter_entry(move |entry| {
            let Ok(relative) = entry.path().strip_prefix(&root) else {
                return false;
            };
            if store_relative
                .as_ref()
                .is_some_and(|store| relative.starts_with(store))
            {
                return false;
            }
            let Some(scopes) = scopes.as_deref() else {
                return true;
            };
            let relative = relative.to_string_lossy().replace('\\', "/");
            let in_scope = relative.is_empty()
                || scopes.iter().any(|scope| {
                    scope.is_empty()
                        || relative == *scope
                        || relative
                            .strip_prefix(scope)
                            .is_some_and(|rest| rest.starts_with('/'))
                        || scope
                            .strip_prefix(&relative)
                            .is_some_and(|rest| rest.starts_with('/'))
                });
            in_scope && scoped_hidden_components_are_explicit(&relative, scopes)
        });
    }
    let source_folders = SourceFolders::new(root);
    let walker = builder.build();
    for dent in walker {
        let dent = match dent {
            Ok(d) => d,
            Err(_) => continue, // skip unreadable entries; do not abort the whole walk
        };
        let ftype = match dent.file_type() {
            Some(t) => t,
            None => continue,
        };
        // Symlink policy: never inventory a symlink itself. With
        // `follow_links(false)` the `ignore` crate reports the link's own
        // type, so a symlinked regular file shows up as a non-symlink
        // only if it were followed — here it is reported as a symlink and
        // dropped. A symlinked directory is likewise not descended. This
        // matches upstream `safe_stat`'s `S_ISLNK` rejection and prevents
        // both out-of-root escape and symlink loops.
        if ftype.is_symlink() {
            continue;
        }
        if !ftype.is_file() {
            continue;
        }
        let abs = dent.into_path();
        let rel = match abs.strip_prefix(root) {
            Ok(p) => p.to_string_lossy().into_owned(),
            Err(_) => continue,
        };
        // Normalize to forward-slash early so all path-component checks
        // below (skip-dir, store-dir) behave identically on Windows.
        let rel = rel.replace('\\', "/");
        entries.extend(inventory_entry(&rel, abs, policy, &source_folders));
    }
    entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    if root.join(".git").exists() && overrides.is_empty() {
        let more = tracked_but_ignored(
            root,
            policy,
            scopes,
            store_relative.as_deref(),
            &entries,
            &source_folders,
        );
        if !more.is_empty() {
            entries.extend(more);
            entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        }
    }
    Ok(entries)
}

/// Files that Git tracks although a `.gitignore` names them, as generated code
/// that was added on purpose. `.ignore` files and hidden folders still count.
fn tracked_but_ignored(
    root: &Path,
    policy: &skip::SkipPolicy,
    scopes: Option<&[String]>,
    store: Option<&Path>,
    entries: &[InventoryEntry],
    source_folders: &SourceFolders<'_>,
) -> Vec<InventoryEntry> {
    let is_known = |path: &str| {
        path.split('/').any(|part| part.starts_with('.'))
            || entries
                .binary_search_by(|entry| entry.rel_path.as_str().cmp(path))
                .is_ok()
    };
    let in_scope = |path: &str| {
        let below = |scope: &String| {
            let rest = path.strip_prefix(scope.as_str());
            scope.is_empty() || rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        scopes.is_none_or(|scopes| scopes.iter().any(below))
    };
    let (left_out, _) = ignore::gitignore::Gitignore::new(root.join(".ignore"));
    greppy_git::tracked_but_ignored(root, is_known)
        .into_iter()
        .filter(|path| {
            in_scope(path) && !store.is_some_and(|store| Path::new(path).starts_with(store))
        })
        .filter(|path| {
            let rule = left_out.matched_path_or_any_parents(path, false);
            !rule.is_ignore()
        })
        .map(|path| (root.join(&path), path))
        .filter(|(abs, _)| std::fs::symlink_metadata(abs).is_ok_and(|meta| meta.is_file()))
        .filter_map(|(abs, path)| inventory_entry(&path, abs, policy, source_folders))
        .collect()
}

/// Whether a file that Git tracks shows that its folder holds source. Reports
/// and settings do not, nor does JavaScript, which is often checked in as built.
fn is_program_text(path: &str) -> bool {
    use DetectedLanguage as L;
    let language = detect_language(Path::new(path));
    language.is_detected()
        && !matches!(
            language,
            L::Css
                | L::Dotenv
                | L::Html
                | L::Ini
                | L::JavaScript
                | L::Json
                | L::Markdown
                | L::Toml
                | L::Xml
                | L::Yaml
        )
}

/// The folders named as those for output in which Git tracks source. Git is
/// asked when the first such folder comes up; most projects have none.
struct SourceFolders<'a> {
    root: &'a Path,
    tracked: std::cell::OnceCell<std::collections::HashSet<String>>,
}

impl<'a> SourceFolders<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            tracked: std::cell::OnceCell::new(),
        }
    }

    fn contains(&self, folder: &str) -> bool {
        let tracked = self.tracked.get_or_init(|| {
            greppy_git::tracked_folders(
                self.root,
                |name| OUTPUT_OR_SOURCE_DIRS.contains(&name),
                is_program_text,
            )
        });
        tracked.contains(folder)
    }

    /// `rel` without the folders that hold source despite their names, which
    /// is what the rules about names are for.
    fn leave_out<'p>(&self, rel: &'p str) -> std::borrow::Cow<'p, str> {
        let named_as_output = |part: &str| OUTPUT_OR_SOURCE_DIRS.contains(&part);
        if !rel.split('/').any(named_as_output) {
            return rel.into();
        }
        let mut end = 0;
        let mut rest = Vec::new();
        for part in rel.split('/') {
            end += part.len();
            if !(named_as_output(part) && self.contains(&rel[..end])) {
                rest.push(part);
            }
            end += 1;
        }
        rest.join("/").into()
    }
}

/// The inventory entry of a file that no ignore rule leaves out, unless one of
/// greppy's own rules does.
fn inventory_entry(
    rel: &str,
    abs: PathBuf,
    policy: &skip::SkipPolicy,
    source_folders: &SourceFolders<'_>,
) -> Option<InventoryEntry> {
    // Filter out always-skip directories (`.git`, `target`,
    // `.vendor`, `.greppy`) by basename anywhere in the path. This
    // is enforced independent of `.gitignore` so the inventory is
    // correct even in a non-git tree or when standard filters are
    // bypassed.
    let named = source_folders.leave_out(rel);
    if has_skipped_dir_component(&named) {
        return None;
    }
    // Generated/vendored directory skip (node_modules, dist, build,
    // .venv, __pycache__, …). Configurable via `policy`; runs in
    // addition to — never instead of — gitignore. The default policy
    // mirrors upstream `ALWAYS_SKIP_DIRS`.
    if policy.should_skip_dir_component(&named) {
        return None;
    }
    // Skip the workspace's own store dir
    // (`<root>/store/<16-hex-chars>/...`). The store DB lives
    // here under the platform locator; indexing it would record
    // the DB itself as a project file, and every subsequent
    // freshness walk would see a content change (the indexer's
    // own writes mutate it), making `check_files` permanently
    // `Stale`.
    if is_store_rel_path(rel) {
        return None;
    }
    // Per-entry symlink + metadata read. `symlink_metadata` does not
    // follow the final component, so a symlinked regular file that
    // slipped past the `file_type` check above (platform variance) is
    // caught here, and the `size`/`mtime_ns` we record come from this
    // single non-following stat.
    let (size, mtime_ns, ctime_ns, file_id) = match std::fs::symlink_metadata(&abs) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return None;
            }
            metadata_fields(&meta)
        }
        // Could not stat: keep the entry (it was a regular file at
        // walk time) but with unknown metadata, mirroring the
        // walker's fail-open posture for transient races.
        Err(_) => (None, None, None, None),
    };
    // Name-based + size-based skip (ignored suffixes, generated
    // patterns, max size). Uses the basename and the size we just
    // captured.
    let name = abs.file_name().and_then(|s| s.to_str()).unwrap_or_default();
    if policy.should_skip_file(name, size) {
        return None;
    }
    Some(InventoryEntry {
        rel_path: rel.to_string(),
        abs_path: abs,
        size,
        mtime_ns,
        ctime_ns,
        file_id,
    })
}

fn build_ignore_overrides(
    root: &Path,
    overrides: &WalkOverrides,
) -> Result<ignore::overrides::Override> {
    let mut builder = ignore::overrides::OverrideBuilder::new(root);
    for include in &overrides.includes {
        builder
            .add(include)
            .map_err(|e| Error::Config(format!("invalid include override `{include}`: {e}")))?;
    }
    for exclude in &overrides.excludes {
        let pattern = format!("!{exclude}");
        builder
            .add(&pattern)
            .map_err(|e| Error::Config(format!("invalid exclude override `{exclude}`: {e}")))?;
    }
    builder
        .build()
        .map_err(|e| Error::Config(format!("invalid walk overrides: {e}")))
}

/// Detect the repository root for `start`.
///
/// This is a best-effort: walk up the directory tree looking
/// for a `.git` entry. If found, return its parent's canonical path;
/// otherwise return `start` canonicalised.
pub fn detect_repo_root(start: &Path) -> Result<PathBuf> {
    // Defect D9: the fallback arms used to return `start` VERBATIM, so
    // `greppy index .` in a directory without `.git` recorded the
    // workspace root as `.` — every later query (which resolves roots to
    // absolute paths) then failed to find the workspace state. Always
    // return an absolute path: canonical when the path resolves,
    // lexically absolute otherwise.
    let canon: PathBuf = match start.canonicalize() {
        Ok(p) => p,
        Err(_) => {
            return Ok(std::path::absolute(start).unwrap_or_else(|_| start.to_path_buf()));
        }
    };
    let mut cur: PathBuf = canon.clone();
    loop {
        if cur.join(".git").exists() {
            return Ok(cur);
        }
        match cur.parent() {
            Some(p) => cur = p.to_path_buf(),
            None => return Ok(canon),
        }
    }
}

/// Shared test helpers used by this crate's unit tests (in `lib.rs`,
/// `binary.rs`, and `language.rs`).
#[cfg(test)]
pub(crate) mod tests_support {
    use std::path::PathBuf;

    /// Create and return a fresh, unique temp directory for a test.
    pub fn unique_tmp() -> PathBuf {
        let base = std::env::temp_dir();
        let unique = format!(
            "greppy-discover-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let p = base.join(unique);
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;

    // Env-mutating tests must be serialized because HOME/XDG_CONFIG_HOME are
    // process-global and the ignore crate reads them while building walkers.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvRestore {
        vars: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvRestore {
        fn capture(vars: &[&'static str]) -> Self {
            Self {
                vars: vars
                    .iter()
                    .map(|name| (*name, std::env::var_os(name)))
                    .collect(),
            }
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (name, value) in &self.vars {
                // SAFETY: callers hold ENV_LOCK while this guard is alive.
                unsafe {
                    match value {
                        Some(v) => std::env::set_var(name, v),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    fn write(p: &Path, body: &str) {
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, body).unwrap();
    }

    #[test]
    fn walk_finds_rust_files_and_respects_gitignore() {
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();

        write(&root.join("src/lib.rs"), "fn a() {}");
        write(&root.join("src/main.rs"), "fn main() {}");
        write(&root.join("README.md"), "# readme");
        write(&root.join(".gitignore"), "target/\nignored.rs\n");

        write(&root.join("target/artifact.rs"), "// built");
        write(&root.join("ignored.rs"), "// ignored");

        let entries = walk(&root).unwrap();
        let rels: Vec<&str> = entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert!(rels.contains(&"src/lib.rs"));
        assert!(rels.contains(&"src/main.rs"));
        assert!(rels.contains(&"README.md"));
        assert!(!rels.iter().any(|r| r.starts_with("target/")));
        assert!(!rels.contains(&"ignored.rs"));
    }

    #[test]
    fn walk_is_deterministic() {
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();
        for n in 0..5 {
            write(&root.join(format!("src/f{n}.rs")), "");
        }
        let a = walk(&root).unwrap();
        let b = walk(&root).unwrap();
        assert_eq!(a, b, "two walks must produce the same order");
    }

    #[test]
    fn walk_skips_vendor_and_target() {
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();
        write(&root.join(".vendor/mirror/something.txt"), "");
        write(&root.join("target/build.rs"), "");
        write(&root.join("src/keep.rs"), "");

        let entries = walk(&root).unwrap();
        let rels: Vec<&str> = entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert!(rels.contains(&"src/keep.rs"));
        assert!(!rels.iter().any(|r| r.starts_with(".vendor/")));
        assert!(!rels.iter().any(|r| r.starts_with("target/")));
    }

    #[test]
    fn walk_excludes_configured_store_inside_workspace() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _restore = EnvRestore::capture(&["GREPPY_STORE_DIR"]);
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        let store = root.join("cache");
        write(&root.join("src/lib.rs"), "fn keep() {}");
        write(
            &store.join("workspaces/v7/project/graph.db"),
            "changing cache",
        );
        unsafe { std::env::set_var("GREPPY_STORE_DIR", &store) };

        let entries = walk(&root).unwrap();
        let rels: Vec<&str> = entries
            .iter()
            .map(|entry| entry.rel_path.as_str())
            .collect();
        assert_eq!(rels, ["src/lib.rs"]);
    }

    #[test]
    fn walk_allows_configured_store_in_git_metadata() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _restore = EnvRestore::capture(&["GREPPY_STORE_DIR"]);
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        let store = root.join(".git/greppy-store");
        write(&root.join("src/lib.rs"), "fn keep() {}");
        write(
            &store.join("workspaces/v7/project/graph.db"),
            "changing cache",
        );
        unsafe { std::env::set_var("GREPPY_STORE_DIR", &store) };

        let entries = walk(&root).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].rel_path, "src/lib.rs");
    }

    #[cfg(unix)]
    #[test]
    fn configured_store_filter_follows_symlink_targets() {
        use std::os::unix::fs::symlink;

        let _guard = ENV_LOCK.lock().unwrap();
        let _restore = EnvRestore::capture(&["GREPPY_STORE_DIR"]);
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        let inside = root.join("cache");
        let outside = tmp.join("outside-store");
        write(&root.join("src/lib.rs"), "fn keep() {}");
        write(
            &inside.join("workspaces/v7/project/graph.db"),
            "changing cache",
        );
        fs::create_dir_all(&outside).unwrap();

        let outside_link = tmp.join("store-link");
        symlink(&inside, &outside_link).unwrap();
        unsafe { std::env::set_var("GREPPY_STORE_DIR", &outside_link) };
        let entries = walk(&root).unwrap();
        assert_eq!(
            entries.len(),
            1,
            "external spelling must exclude its in-workspace target"
        );

        let inside_link = root.join("store-link");
        symlink(&outside, &inside_link).unwrap();
        unsafe { std::env::set_var("GREPPY_STORE_DIR", &inside_link) };
        let entries = walk(&root).unwrap();
        assert_eq!(
            entries.len(),
            2,
            "in-workspace spelling of an external target is valid"
        );
        assert!(entries
            .iter()
            .any(|entry| entry.rel_path == "cache/workspaces/v7/project/graph.db"));
    }

    #[test]
    fn detect_repo_root_walks_up_to_dot_git() {
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        let nested = root.join("a/b/c");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();

        let detected = detect_repo_root(&nested).unwrap();
        assert!(detected.ends_with("repo"));
    }

    #[test]
    fn detect_repo_root_returns_start_when_no_git() {
        let tmp = tempdir_via_env();
        let start = tmp.join("no-git-here/file.txt");
        fs::create_dir_all(start.parent().unwrap()).unwrap();
        let detected = detect_repo_root(&start).unwrap();
        // When no .git is found anywhere up the tree, we return either
        // the canonicalised input or the input as-is. Both forms end
        // with the rightmost component; assert on that instead of the
        // full path, since macOS canonicalises through /private which
        // may not be present in `start`.
        assert!(
            detected.ends_with("no-git-here") || detected.ends_with("file.txt"),
            "unexpected detected path: {detected:?}"
        );
    }

    fn tempdir_via_env() -> PathBuf {
        super::tests_support::unique_tmp()
    }

    #[test]
    fn walk_skips_git_and_greppy_dirs() {
        // .git and .greppy must be excluded even when there is no
        // .gitignore mentioning them, and even when nested.
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();
        write(&root.join(".git/config"), "[core]");
        write(&root.join(".git/objects/aa/bb"), "x");
        write(&root.join(".greppy/sidecar.db"), "state");
        write(&root.join("sub/.greppy/cache"), "state");
        write(&root.join("sub/nested/target/out.rs"), "// built");
        write(&root.join("sub/.vendor/mirror.txt"), "");
        write(&root.join("src/keep.rs"), "fn k() {}");

        let entries = walk(&root).unwrap();
        let rels: Vec<&str> = entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert!(rels.contains(&"src/keep.rs"));
        assert!(
            !rels.iter().any(|r| r.split('/').any(|s| s == ".git")),
            "no .git component should survive: {rels:?}"
        );
        assert!(!rels.iter().any(|r| r.split('/').any(|s| s == ".greppy")));
        assert!(!rels.iter().any(|r| r.split('/').any(|s| s == "target")));
        assert!(!rels.iter().any(|r| r.split('/').any(|s| s == ".vendor")));
    }

    #[test]
    fn parent_gitignore_must_not_leak_into_a_nested_repo_root() {
        // O9 regression: a parent `.gitignore` with an unanchored `*/`
        // (the "hide all clones from the outer repo" idiom) must NOT apply
        // when the walk root is itself a git repository — it previously
        // gutted the index to top-level files only (32 nodes instead of
        // 4,573 on a real serde clone).
        let tmp = tempdir_via_env();
        let parent = tmp.join("vendored");
        let repo = parent.join("dep");
        fs::create_dir_all(repo.join(".git")).unwrap();
        write(&parent.join(".gitignore"), "*/\n");
        write(&repo.join("top.rs"), "fn t() {}");
        write(&repo.join("src/lib.rs"), "fn hidden_no_more() {}");

        let rels: Vec<String> = walk(&repo)
            .unwrap()
            .into_iter()
            .map(|e| e.rel_path)
            .collect();
        assert!(rels.iter().any(|r| r == "top.rs"));
        assert!(
            rels.iter().any(|r| r == "src/lib.rs"),
            "outer */ leaked into the nested repo: {rels:?}"
        );

        // Counter-case: WITHOUT a .git boundary the walk root is part of
        // the parent's ignore scope, so the parent rules still apply.
        let plain = parent.join("plain");
        write(&plain.join("src/also.rs"), "fn a() {}");
        let rels2: Vec<String> = walk(&plain)
            .unwrap()
            .into_iter()
            .map(|e| e.rel_path)
            .collect();
        assert!(
            !rels2.iter().any(|r| r == "src/also.rs"),
            "parent gitignore should still apply without a repo boundary: {rels2:?}"
        );
    }

    #[test]
    fn an_ignored_file_that_git_tracks_is_a_file_as_any_other() {
        let root = &tempdir_via_env().join("repo");
        fs::create_dir_all(root).unwrap();
        write(&root.join(".gitignore"), "made/\npackage.json\n*.log\n");
        write(&root.join(".ignore"), "left-out.log\n");
        for file in [
            "made/api.rs",
            "made/untracked.rs",
            "app/package.json",
            "left-out.log",
            "src/main.rs",
        ] {
            write(&root.join(file), "x");
        }
        let git = |args: &[&str]| {
            let mut command = greppy_git::command();
            let done = command.args(args).current_dir(root).output().unwrap();
            assert!(done.status.success(), "{done:?}");
        };
        git(&["init", "-q"]);
        git(&[
            "add",
            "-f",
            "made/api.rs",
            "app/package.json",
            "left-out.log",
        ]);
        let names = |scopes: Option<&[String]>| {
            let policy = skip::SkipPolicy::walk_default();
            let none = WalkOverrides::empty();
            walk_scoped_with_policy_and_overrides(root, &policy, &none, scopes)
                .unwrap()
                .into_iter()
                .map(|entry| entry.rel_path)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(None),
            ["app/package.json", "made/api.rs", "src/main.rs"]
        );
        assert_eq!(names(Some(&["made".to_string()])), ["made/api.rs"]);
    }

    #[test]
    fn a_folder_named_as_output_is_source_where_git_tracks_source_in_it() {
        let root = &tempdir_via_env().join("repo");
        fs::create_dir_all(root).unwrap();
        write(&root.join(".gitignore"), "/app/target/\n");
        let source = [
            "modules/build/src/lib.rs",
            "modules/build/target/spec.rs",
            "src/coverage/graph.rs",
        ];
        let left_out = [
            "app/build/made.rs",
            "app/target/debug/made.rs",
            "modules/build/node_modules/a.ts",
            "site/build/bundle.js",
            "site/coverage/index.html",
            "vendor/build/lib.rs",
        ];
        let not_added = "modules/build/src/new.rs";
        for file in source.iter().chain(&left_out).chain([&not_added]) {
            write(&root.join(file), "x");
        }
        let names = |scopes: Option<&[String]>| {
            let policy = skip::SkipPolicy::walk_default();
            let none = WalkOverrides::empty();
            walk_scoped_with_policy_and_overrides(root, &policy, &none, scopes)
                .unwrap()
                .into_iter()
                .map(|entry| entry.rel_path)
                .collect::<Vec<_>>()
        };
        assert!(names(None).is_empty(), "{:?}", names(None));
        let git = |args: &[&str]| {
            let mut command = greppy_git::command();
            let done = command.args(args).current_dir(root).output().unwrap();
            assert!(done.status.success(), "{done:?}");
        };
        git(&["init", "-q"]);
        let mut add = vec!["add", "-f"];
        add.extend(source);
        add.extend(&left_out[2..]);
        git(&add);
        let mut expected = source.to_vec();
        expected.push(not_added);
        expected.sort_unstable();
        assert_eq!(names(None), expected);
        let scope = "modules/build/src".to_string();
        assert_eq!(names(Some(&[scope])), [source[0], not_added]);
    }

    #[test]
    fn walk_respects_dot_ignore_file() {
        // The `ignore` crate honours `.ignore` as well as `.gitignore`;
        // confirm that parity holds through walk().
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();
        write(&root.join(".ignore"), "secret.rs\nbuildlogs/\n");
        write(&root.join("secret.rs"), "// hidden");
        write(&root.join("buildlogs/a.txt"), "log");
        write(&root.join("src/visible.rs"), "fn v() {}");

        let rels: Vec<String> = walk(&root)
            .unwrap()
            .into_iter()
            .map(|e| e.rel_path)
            .collect();
        assert!(rels.iter().any(|r| r == "src/visible.rs"));
        assert!(!rels.iter().any(|r| r == "secret.rs"));
        assert!(!rels.iter().any(|r| r.starts_with("buildlogs/")));
    }

    #[test]
    fn walk_matches_git_ignore_sources_against_git_check_ignore() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _restore = EnvRestore::capture(&[
            "HOME",
            "XDG_CONFIG_HOME",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_NOSYSTEM",
        ]);

        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        let home = tmp.join("home");
        let xdg = tmp.join("xdg");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(xdg.join("git")).unwrap();

        // SAFETY: serialized by ENV_LOCK and restored by EnvRestore.
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::set_var("XDG_CONFIG_HOME", &xdg);
            std::env::remove_var("GIT_CONFIG_GLOBAL");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        }

        let init = greppy_git::command()
            .args(["init", "-q"])
            .current_dir(&root)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            .env_remove("GIT_CONFIG_GLOBAL")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .expect("spawn git init");
        if !init.success() {
            panic!("git init failed with status {init}");
        }

        write(
            &root.join(".gitignore"),
            "root-ignored.rs\ngitignore_dir/\n*.tmp.rs\n!keep.tmp.rs\n",
        );
        write(&root.join("nested/.gitignore"), "nested-ignored.rs\n");
        write(&root.join(".git/info/exclude"), "info-only.rs\ninfo_dir/\n");
        write(&xdg.join("git/ignore"), "global-only.rs\nglobal_dir/\n");

        let candidates = [
            "src/visible.rs",
            "root-ignored.rs",
            "gitignore_dir/a.rs",
            "drop.tmp.rs",
            "keep.tmp.rs",
            "nested/visible.rs",
            "nested/nested-ignored.rs",
            "info-only.rs",
            "info_dir/a.rs",
            "global-only.rs",
            "global_dir/a.rs",
        ];
        for rel in candidates {
            write(&root.join(rel), "fn marker() {}\n");
        }

        let entries = walk(&root).unwrap();
        let inventoried: std::collections::BTreeSet<_> =
            entries.into_iter().map(|e| e.rel_path).collect();

        for rel in candidates {
            let ignored_by_git = greppy_git::command()
                .args(["check-ignore", "--quiet", "--", rel])
                .current_dir(&root)
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", &xdg)
                .env_remove("GIT_CONFIG_GLOBAL")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .unwrap_or_else(|e| panic!("spawn git check-ignore for {rel}: {e}"))
                .success();
            assert_eq!(
                !inventoried.contains(rel),
                ignored_by_git,
                "discover walk must match git check-ignore for {rel}; inventory={inventoried:?}"
            );
        }
    }

    #[test]
    fn walk_overrides_apply_include_whitelist_and_exclude_blacklist() {
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();
        write(&root.join("src/lib.rs"), "fn lib() {}\n");
        write(&root.join("src/generated.rs"), "fn generated() {}\n");
        write(&root.join("tests/integration.rs"), "fn it() {}\n");
        write(&root.join("README.md"), "# readme\n");

        let overrides = WalkOverrides::empty()
            .include("src/*.rs")
            .exclude("src/generated.rs");
        let rels: Vec<String> =
            walk_with_policy_and_overrides(&root, &skip::SkipPolicy::unrestricted(), &overrides)
                .unwrap()
                .into_iter()
                .map(|e| e.rel_path)
                .collect();

        assert_eq!(rels, vec!["src/lib.rs"]);
    }

    #[test]
    fn walk_overrides_report_invalid_globs() {
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();
        write(&root.join("src/lib.rs"), "fn lib() {}\n");

        let err = walk_with_policy_and_overrides(
            &root,
            &skip::SkipPolicy::unrestricted(),
            &WalkOverrides::empty().include("[broken"),
        )
        .unwrap_err();

        assert!(
            err.to_string().contains("invalid include override"),
            "invalid override should produce an actionable error, got {err}"
        );
    }

    #[test]
    fn walk_overrides_scope_key_is_stable_and_ordered() {
        assert_eq!(WalkOverrides::empty().scope_key(), "default");
        let overrides = WalkOverrides::empty()
            .include("src/*.rs")
            .exclude("src/generated.rs")
            .include("tests/*.rs");
        assert_eq!(
            overrides.scope_key(),
            "v1;I8:src/*.rs;I10:tests/*.rs;E16:src/generated.rs"
        );
    }

    #[test]
    fn has_skipped_dir_component_matches_basenames() {
        assert!(has_skipped_dir_component("target/foo.rs"));
        assert!(has_skipped_dir_component("a/b/target/foo.rs"));
        assert!(has_skipped_dir_component(".git/config"));
        assert!(has_skipped_dir_component("x/.greppy/y"));
        assert!(has_skipped_dir_component("x/.vendor/y"));
        // Substrings of skip-dir names must NOT match.
        assert!(!has_skipped_dir_component("src/targets.rs"));
        assert!(!has_skipped_dir_component("src/git.rs"));
        assert!(!has_skipped_dir_component("src/lib.rs"));
    }

    #[test]
    fn walk_classifies_binary_and_detects_language_for_inventoried_files() {
        // End-to-end: walk produces entries; the public binary + language
        // helpers can classify each entry so the indexer can record an
        // accurate file_state.
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();
        write(&root.join("src/lib.rs"), "fn a() {}");
        write(&root.join("app.go"), "package main");
        fs::write(root.join("blob.bin"), b"\x7fELF\x00\x00binary").unwrap();

        // Use an unrestricted policy here: `.bin` is in the default
        // ignored-suffix set, so the default `walk` (correctly) drops it.
        // This test exercises the binary/language *classification*
        // helpers on every inventoried entry, so it opts out of the
        // generated/suffix heuristics to keep the blob in the inventory.
        let entries = walk_with_policy(&root, &skip::SkipPolicy::unrestricted()).unwrap();
        let by_rel = |name: &str| {
            entries
                .iter()
                .find(|e| e.rel_path == name)
                .unwrap_or_else(|| panic!("missing {name}"))
        };

        let rs = by_rel("src/lib.rs");
        assert_eq!(detect_language(&rs.abs_path), DetectedLanguage::Rust);
        assert!(!is_binary_file(&rs.abs_path));

        let go = by_rel("app.go");
        assert_eq!(detect_language(&go.abs_path), DetectedLanguage::Go);
        assert!(go.rel_path.ends_with(".go"));
        assert!(!is_binary_file(&go.abs_path));

        let bin = by_rel("blob.bin");
        assert!(is_binary_file(&bin.abs_path), "ELF blob must be binary");
        assert!(!detect_language(&bin.abs_path).is_detected());
    }

    #[test]
    fn walk_captures_size_and_mtime_metadata() {
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();
        let body = "fn k() {}\n"; // 10 bytes
        write(&root.join("src/keep.rs"), body);

        let entries = walk(&root).unwrap();
        let e = entries
            .iter()
            .find(|e| e.rel_path == "src/keep.rs")
            .expect("keep.rs present");
        assert_eq!(
            e.size,
            Some(body.len() as u64),
            "size must match file length"
        );
        let mtime = e.mtime_ns.expect("mtime captured");
        // mtime is nanoseconds since the epoch; for a just-written file it
        // must be positive and not absurdly large.
        assert!(mtime > 0, "mtime should be a positive epoch offset");
        // Cross-check against an independent stat of the same file.
        let meta = fs::metadata(&e.abs_path).unwrap();
        assert_eq!(e.size, Some(meta.len()));
    }

    #[test]
    fn inventory_entry_new_leaves_metadata_unset() {
        let e = InventoryEntry::new("a/b.rs", PathBuf::from("/x/a/b.rs"));
        assert_eq!(e.rel_path, "a/b.rs");
        assert_eq!(e.abs_path, PathBuf::from("/x/a/b.rs"));
        assert_eq!(e.size, None);
        assert_eq!(e.mtime_ns, None);
        // Default builds an empty entry.
        assert_eq!(InventoryEntry::default().size, None);
    }

    #[test]
    fn walk_skips_generated_dirs_by_default() {
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();
        // Generated/vendored dirs: must NOT be inventoried even with no
        // .gitignore mentioning them.
        write(
            &root.join("node_modules/left-pad/index.js"),
            "module.exports=0",
        );
        write(&root.join("dist/bundle.js"), "console.log(1)");
        write(&root.join("build/out.o.txt"), "x");
        write(&root.join(".venv/lib/site.py"), "import os");
        write(&root.join("__pycache__/mod.cpython.txt"), "x");
        write(&root.join("pkg/vendor/dep/file.go"), "package dep");
        // First-party source: must survive.
        write(&root.join("src/keep.rs"), "fn k() {}");
        write(&root.join("app/main.py"), "print(1)");

        let entries = walk(&root).unwrap();
        let rels: Vec<&str> = entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert!(rels.contains(&"src/keep.rs"));
        assert!(rels.contains(&"app/main.py"));
        for gen in ["node_modules/", "dist/", "build/", ".venv/", "__pycache__/"] {
            assert!(
                !rels.iter().any(|r| r.starts_with(gen)),
                "{gen} should be skipped: {rels:?}"
            );
        }
        assert!(
            !rels.iter().any(|r| r.split('/').any(|s| s == "vendor")),
            "nested vendor should be skipped: {rels:?}"
        );
    }

    #[test]
    fn full_policy_skips_ignored_suffixes_and_minified() {
        // The full upstream-breadth `SkipPolicy::default()` (used via
        // `walk_with_policy`, NOT the bare `walk`) drops ignored suffixes,
        // minified bundles, and generated declaration files. The bare
        // `walk` leaves these file-level decisions to the indexer; see
        // `walk_default_keeps_files_for_indexer_accounting`.
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();
        write(&root.join("logo.png"), "fakepng");
        write(&root.join("app.min.js"), "var a=1");
        write(&root.join("types.d.ts"), "export {}");
        write(&root.join("src/app.js"), "const a=1");
        write(&root.join("src/app.ts"), "const a: number = 1");

        let rels: Vec<String> = walk_with_policy(&root, &skip::SkipPolicy::default())
            .unwrap()
            .into_iter()
            .map(|e| e.rel_path)
            .collect();
        assert!(rels.iter().any(|r| r == "src/app.js"));
        assert!(rels.iter().any(|r| r == "src/app.ts"));
        assert!(!rels.iter().any(|r| r == "logo.png"));
        assert!(!rels.iter().any(|r| r == "app.min.js"));
        assert!(!rels.iter().any(|r| r == "types.d.ts"));
    }

    #[test]
    fn walk_default_keeps_files_for_indexer_accounting() {
        // The bare `walk` (walk_default policy) skips generated *dirs* but
        // must NOT drop files by suffix/size: the indexer relies on seeing
        // oversized/binary files to record stat-only file_state rows.
        // This guards against re-introducing a default
        // file-level cap that would silently break that contract.
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();
        write(&root.join("logo.png"), "fakepng");
        write(&root.join("blob.bin"), "data");
        write(&root.join("big.txt"), &"A".repeat(4 * 1024 * 1024)); // > 2 MiB
        write(&root.join("node_modules/x/index.js"), "0"); // generated DIR

        let rels: Vec<String> = walk(&root)
            .unwrap()
            .into_iter()
            .map(|e| e.rel_path)
            .collect();
        // File-level entries survive the default walk.
        assert!(rels.iter().any(|r| r == "logo.png"));
        assert!(rels.iter().any(|r| r == "blob.bin"));
        assert!(rels.iter().any(|r| r == "big.txt"));
        // But the generated directory is still skipped.
        assert!(!rels.iter().any(|r| r.starts_with("node_modules/")));
    }

    #[test]
    fn walk_with_unrestricted_policy_keeps_generated() {
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();
        write(&root.join("node_modules/x/index.js"), "0");
        write(&root.join("logo.png"), "fakepng");
        write(&root.join("src/keep.rs"), "fn k(){}");

        let rels: Vec<String> = walk_with_policy(&root, &skip::SkipPolicy::unrestricted())
            .unwrap()
            .into_iter()
            .map(|e| e.rel_path)
            .collect();
        // With an unrestricted policy the generated dir + image survive
        // (gitignore still applies, but there is none here). This proves
        // the heuristics are genuinely policy-gated, not hardcoded.
        assert!(rels.iter().any(|r| r == "src/keep.rs"));
        assert!(rels.iter().any(|r| r == "node_modules/x/index.js"));
        assert!(rels.iter().any(|r| r == "logo.png"));
    }

    #[test]
    fn walk_respects_max_file_size_policy() {
        let tmp = tempdir_via_env();
        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();
        write(&root.join("small.txt"), "tiny");
        write(&root.join("big.txt"), &"A".repeat(5000));

        let policy = skip::SkipPolicy {
            max_file_size: Some(1000),
            ..skip::SkipPolicy::unrestricted()
        };
        let rels: Vec<String> = walk_with_policy(&root, &policy)
            .unwrap()
            .into_iter()
            .map(|e| e.rel_path)
            .collect();
        assert!(rels.iter().any(|r| r == "small.txt"));
        assert!(
            !rels.iter().any(|r| r == "big.txt"),
            "file over the cap must be skipped: {rels:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn walk_does_not_follow_symlinked_file_out_of_root() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir_via_env();
        // A secret file OUTSIDE the repo root.
        let outside = tmp.join("outside-secret.rs");
        fs::write(&outside, "fn secret() {}").unwrap();

        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();
        write(&root.join("src/real.rs"), "fn real() {}");
        // A symlink inside the repo pointing at the outside file.
        symlink(&outside, root.join("src/link.rs")).unwrap();

        let entries = walk(&root).unwrap();
        let rels: Vec<&str> = entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert!(rels.contains(&"src/real.rs"));
        assert!(
            !rels.contains(&"src/link.rs"),
            "a symlinked file must not be inventoried (escape protection): {rels:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn walk_does_not_descend_symlinked_dir_and_handles_loops() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir_via_env();
        // A directory outside the repo with a file in it.
        let ext_dir = tmp.join("external");
        fs::create_dir_all(&ext_dir).unwrap();
        fs::write(ext_dir.join("ext.rs"), "fn e() {}").unwrap();

        let root = tmp.join("repo");
        fs::create_dir_all(&root).unwrap();
        write(&root.join("src/keep.rs"), "fn k() {}");
        // Symlinked dir pointing outside the root.
        symlink(&ext_dir, root.join("src/linked_dir")).unwrap();
        // Self-referential loop: a symlink pointing back at the repo root.
        symlink(&root, root.join("loop")).unwrap();

        // Must terminate (no infinite loop) and not pull in external files.
        let entries = walk(&root).unwrap();
        let rels: Vec<&str> = entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert!(rels.contains(&"src/keep.rs"));
        assert!(
            !rels.iter().any(|r| r.contains("ext.rs")),
            "must not descend symlinked dir out of root: {rels:?}"
        );
        assert!(
            !rels.iter().any(|r| r.starts_with("loop/")),
            "must not descend a self-referential symlink loop: {rels:?}"
        );
    }

    #[test]
    fn metadata_fields_handles_pre_epoch_and_normal() {
        // Use a real file's metadata for the normal case.
        let dir = tests_support::unique_tmp();
        let p = dir.join("f.txt");
        fs::write(&p, "abcdef").unwrap();
        let meta = fs::metadata(&p).unwrap();
        let (size, mtime, ctime, file_id) = metadata_fields(&meta);
        assert_eq!(size, Some(6));
        assert!(mtime.is_some());
        #[cfg(unix)]
        {
            assert!(ctime.is_some());
            assert!(file_id.is_some());
        }
    }
}
