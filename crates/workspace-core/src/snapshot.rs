use crate::path_policy::validate_portable_component;
use crate::{ChunkId, ChunkStore, Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EntryKind {
    File,
    Symlink,
    Tombstone,
}

/// One path in the immutable dirty layer. Clean tracked paths are resolved
/// lazily from `base_commit` and therefore never appear here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineEntry {
    pub path: String,
    pub kind: EntryKind,
    pub mode: u32,
    pub size: u64,
    pub modified_unix_ns: i64,
    pub content_hash: String,
    pub chunks: Vec<ChunkId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineDirectory {
    pub path: String,
    pub mode: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineSnapshot {
    pub repository: PathBuf,
    pub base_commit: String,
    pub baseline_hash: String,
    pub index_hash: String,
    pub index_chunks: Vec<ChunkId>,
    #[serde(default)]
    pub directories: Vec<BaselineDirectory>,
    pub entries: Vec<BaselineEntry>,
    #[serde(default)]
    pub hardlink_groups: Vec<Vec<String>>,
    #[serde(default)]
    pub tracker_epoch: Option<u64>,
    #[serde(default)]
    pub tracker_generation: Option<u64>,
}

fn repository_baseline_hash(
    base_commit: &str,
    index_hash: &str,
    entries: &[BaselineEntry],
    hardlink_groups: &[Vec<String>],
) -> Result<String> {
    let canonical = if hardlink_groups.is_empty() {
        serde_json::to_vec(&(base_commit, index_hash, entries))?
    } else {
        serde_json::to_vec(&(
            "greppy.repository-baseline.v2",
            base_commit,
            index_hash,
            entries,
            hardlink_groups,
        ))?
    };
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(crate) fn validate_repository_snapshot_integrity(snapshot: &BaselineSnapshot) -> Result<()> {
    if !snapshot.directories.is_empty() || snapshot.base_commit.starts_with("virtual-empty:") {
        return Err(Error::Corrupt(
            "a repository proposal contains an overlay-directory snapshot".into(),
        ));
    }
    let expected = repository_baseline_hash(
        &snapshot.base_commit,
        &snapshot.index_hash,
        &snapshot.entries,
        &snapshot.hardlink_groups,
    )?;
    if expected != snapshot.baseline_hash {
        return Err(Error::Corrupt(format!(
            "repository baseline hash mismatch: expected {expected}, found {}",
            snapshot.baseline_hash
        )));
    }
    validate_snapshot_hardlink_integrity(snapshot)
}

pub(crate) fn validate_snapshot_hardlink_integrity(snapshot: &BaselineSnapshot) -> Result<()> {
    let entries = snapshot
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect::<BTreeMap<_, _>>();
    let mut seen = BTreeSet::new();
    let mut prior_group = None::<&Vec<String>>;
    for group in &snapshot.hardlink_groups {
        if group.len() < 2 || prior_group.is_some_and(|prior| prior >= group) {
            return Err(Error::Corrupt(
                "snapshot hardlink groups are not canonical".into(),
            ));
        }
        let mut prior_path = None::<&String>;
        let mut expected = None::<&BaselineEntry>;
        for path in group {
            if prior_path.is_some_and(|prior| prior >= path) || !seen.insert(path) {
                return Err(Error::Corrupt(
                    "snapshot hardlink paths are not canonical and disjoint".into(),
                ));
            }
            let entry = entries.get(path.as_str()).copied().ok_or_else(|| {
                Error::Corrupt(format!(
                    "snapshot hardlink path {path} has no captured entry"
                ))
            })?;
            if entry.kind != EntryKind::File {
                return Err(Error::Corrupt(format!(
                    "snapshot hardlink path {path} is not a regular file"
                )));
            }
            if let Some(first) = expected {
                if entry.mode != first.mode
                    || entry.size != first.size
                    || entry.content_hash != first.content_hash
                    || entry.chunks != first.chunks
                {
                    return Err(Error::Corrupt(format!(
                        "snapshot hardlink path {path} does not match its inode peers"
                    )));
                }
            } else {
                expected = Some(entry);
            }
            prior_path = Some(path);
        }
        prior_group = Some(group);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Observation {
    head: String,
    index_path: PathBuf,
    index_hash: String,
    status_hash: String,
    dirty_paths: Vec<String>,
}

/// Captures the committed base plus the visible staged, unstaged and untracked
/// state. Ignored files are deliberately absent. The complete observation and
/// every captured path are verified a second time; one retry is allowed.
pub fn capture_repository(repo: impl AsRef<Path>, store: &ChunkStore) -> Result<BaselineSnapshot> {
    capture_repository_with_observer(repo, store, |_| {})
}

pub fn capture_repository_with_observer(
    repo: impl AsRef<Path>,
    store: &ChunkStore,
    mut observe_phase: impl FnMut(&'static str),
) -> Result<BaselineSnapshot> {
    let repository = repository_root(repo.as_ref())?;
    observe_phase("snapshot-preflight-start");
    preflight_repository_with_observer(&repository, &mut observe_phase)?;
    observe_phase("snapshot-preflight-complete");

    for attempt in 0..2 {
        observe_phase("snapshot-first-observation-start");
        let first = observe_repository(&repository)?;
        observe_phase("snapshot-first-observation-complete");
        let mut pinned = Vec::new();
        let result = capture_once(&repository, store, &first, &mut pinned, &mut observe_phase);
        match result {
            Ok(snapshot) => return Ok(snapshot),
            Err(Error::ConcurrentRepositoryMutation) if attempt == 0 => {
                for id in pinned {
                    let _ = store.unpin(id);
                }
            }
            Err(error) => {
                for id in pinned {
                    let _ = store.unpin(id);
                }
                return Err(error);
            }
        }
    }
    Err(Error::ConcurrentRepositoryMutation)
}

/// Capture an ordinary directory as the complete immutable layer over a
/// synthetic empty base. This is used for provider-managed control
/// namespaces (for example a private Git directory) that need the same Chunk-
/// CoW, journaling and crash semantics as repository content without being a
/// second source checkout.
pub fn capture_overlay_directory(
    identity: impl AsRef<Path>,
    directory: impl AsRef<Path>,
    store: &ChunkStore,
) -> Result<BaselineSnapshot> {
    let identity = identity.as_ref();
    if !identity.is_absolute() {
        return Err(Error::UnsupportedRepository(
            "overlay namespace identity must be absolute".into(),
        ));
    }
    let directory = fs::canonicalize(directory.as_ref())?;
    if !directory.is_dir() {
        return Err(Error::UnsupportedRepository(format!(
            "overlay source is not a directory: {}",
            directory.display()
        )));
    }
    for attempt in 0..2 {
        let first = overlay_inventory(&directory)?;
        let mut pinned = Vec::new();
        let captured = (|| -> Result<BaselineSnapshot> {
            let mut entries = Vec::with_capacity(first.paths.len());
            for path in &first.paths {
                let entry = capture_entry(&directory, path, store)?;
                for chunk in &entry.chunks {
                    store.pin(*chunk)?;
                    pinned.push(*chunk);
                }
                entries.push(entry);
            }
            let hardlink_groups = capture_hardlink_groups(&directory, &first.paths)?;
            if overlay_inventory(&directory)? != first {
                return Err(Error::ConcurrentRepositoryMutation);
            }
            for expected in &entries {
                let actual = fingerprint_entry(&directory, &expected.path)?;
                if actual.kind != expected.kind
                    || actual.mode != expected.mode
                    || actual.size != expected.size
                    || actual.content_hash != expected.content_hash
                {
                    return Err(Error::ConcurrentRepositoryMutation);
                }
            }
            if capture_hardlink_groups(&directory, &first.paths)? != hardlink_groups {
                return Err(Error::ConcurrentRepositoryMutation);
            }
            let identity_text = identity.to_string_lossy();
            let canonical = if hardlink_groups.is_empty() {
                serde_json::to_vec(&(
                    "greppy.overlay-directory.v1",
                    identity_text.as_ref(),
                    &first.directories,
                    &entries,
                ))?
            } else {
                serde_json::to_vec(&(
                    "greppy.overlay-directory.v2",
                    identity_text.as_ref(),
                    &first.directories,
                    &entries,
                    &hardlink_groups,
                ))?
            };
            let baseline_hash = blake3::hash(&canonical).to_hex().to_string();
            Ok(BaselineSnapshot {
                repository: identity.to_path_buf(),
                base_commit: format!("virtual-empty:{baseline_hash}"),
                baseline_hash,
                index_hash: blake3::hash(&[]).to_hex().to_string(),
                index_chunks: Vec::new(),
                directories: first.directories.clone(),
                entries,
                hardlink_groups,
                tracker_epoch: None,
                tracker_generation: None,
            })
        })();
        match captured {
            Ok(snapshot) => return Ok(snapshot),
            Err(Error::ConcurrentRepositoryMutation) if attempt == 0 => {
                for chunk in pinned {
                    let _ = store.unpin(chunk);
                }
            }
            Err(error) => {
                for chunk in pinned {
                    let _ = store.unpin(chunk);
                }
                return Err(error);
            }
        }
    }
    Err(Error::ConcurrentRepositoryMutation)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OverlayInventory {
    directories: Vec<BaselineDirectory>,
    paths: Vec<String>,
}

fn overlay_inventory(root: &Path) -> Result<OverlayInventory> {
    fn visit(
        root: &Path,
        relative: &Path,
        directories: &mut Vec<BaselineDirectory>,
        paths: &mut Vec<String>,
    ) -> Result<()> {
        let mut entries =
            fs::read_dir(root.join(relative))?.collect::<std::result::Result<Vec<_>, _>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let child = relative.join(entry.file_name());
            let metadata = fs::symlink_metadata(entry.path())?;
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                let path = child.to_str().ok_or_else(|| {
                    Error::UnsupportedRepository(format!(
                        "overlay directory is not UTF-8: {}",
                        child.display()
                    ))
                })?;
                validate_relative_path(path)?;
                directories.push(BaselineDirectory {
                    path: path.replace('\\', "/"),
                    mode: directory_mode(&metadata),
                });
                visit(root, &child, directories, paths)?;
                continue;
            }
            let path = child.to_str().ok_or_else(|| {
                Error::UnsupportedRepository(format!(
                    "overlay path is not UTF-8: {}",
                    child.display()
                ))
            })?;
            validate_relative_path(path)?;
            paths.push(path.replace('\\', "/"));
        }
        Ok(())
    }

    let mut directories = Vec::new();
    let mut paths = Vec::new();
    visit(root, Path::new(""), &mut directories, &mut paths)?;
    directories.sort_by(|left, right| left.path.cmp(&right.path));
    paths.sort();
    Ok(OverlayInventory { directories, paths })
}

fn capture_once(
    repository: &Path,
    store: &ChunkStore,
    first: &Observation,
    pinned: &mut Vec<ChunkId>,
    observe_phase: &mut impl FnMut(&'static str),
) -> Result<BaselineSnapshot> {
    observe_phase("snapshot-dirty-entries-start");
    let mut entries = Vec::with_capacity(first.dirty_paths.len());
    for relative in &first.dirty_paths {
        let entry = capture_entry(repository, relative, store)?;
        for id in &entry.chunks {
            store.pin(*id)?;
            pinned.push(*id);
        }
        entries.push(entry);
    }
    let hardlink_groups = capture_hardlink_groups(repository, &first.dirty_paths)?;
    observe_phase("snapshot-dirty-entries-complete");

    observe_phase("snapshot-index-capture-start");
    let index_bytes = match fs::read(&first.index_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    let (index_chunks, _) = store.put_stream(index_bytes.as_slice())?;
    for id in &index_chunks {
        store.pin(*id)?;
        pinned.push(*id);
    }
    observe_phase("snapshot-index-capture-complete");

    observe_phase("snapshot-second-observation-start");
    let second = observe_repository(repository)?;
    observe_phase("snapshot-second-observation-complete");
    if &second != first {
        return Err(Error::ConcurrentRepositoryMutation);
    }
    observe_phase("snapshot-fingerprint-verification-start");
    for expected in &entries {
        let actual = fingerprint_entry(repository, &expected.path)?;
        if actual.kind != expected.kind
            || actual.mode != expected.mode
            || actual.size != expected.size
            || actual.content_hash != expected.content_hash
        {
            return Err(Error::ConcurrentRepositoryMutation);
        }
    }
    if capture_hardlink_groups(repository, &first.dirty_paths)? != hardlink_groups {
        return Err(Error::ConcurrentRepositoryMutation);
    }
    observe_phase("snapshot-fingerprint-verification-complete");

    // The baseline identity is content-derived rather than dependent on Git's
    // porcelain serialization. Full and journal-incremental captures must
    // produce the same identity for the same visible repository state.
    let baseline_hash =
        repository_baseline_hash(&first.head, &first.index_hash, &entries, &hardlink_groups)?;
    Ok(BaselineSnapshot {
        repository: repository.to_path_buf(),
        base_commit: first.head.clone(),
        baseline_hash,
        index_hash: first.index_hash.clone(),
        index_chunks,
        directories: Vec::new(),
        entries,
        hardlink_groups,
        tracker_epoch: None,
        tracker_generation: None,
    })
}

/// Rebuild a dirty baseline from a previously verified snapshot and the
/// generation-bound paths reported by the persistent repository tracker.
/// Returns `None` when the commit changed or the candidate set is too broad;
/// callers then perform the normal fail-closed full capture.
pub fn capture_repository_incremental(
    repository: impl AsRef<Path>,
    store: &ChunkStore,
    cached: &BaselineSnapshot,
    journal_paths: &[String],
    tracker_epoch: u64,
    tracker_generation: u64,
) -> Result<Option<BaselineSnapshot>> {
    let repository = repository.as_ref();
    for attempt in 0..2 {
        match capture_repository_incremental_once(
            repository,
            store,
            cached,
            journal_paths,
            tracker_epoch,
            tracker_generation,
        ) {
            Err(Error::ConcurrentRepositoryMutation) if attempt == 0 => continue,
            result => return result,
        }
    }
    Err(Error::ConcurrentRepositoryMutation)
}

fn capture_repository_incremental_once(
    repository: &Path,
    store: &ChunkStore,
    cached: &BaselineSnapshot,
    journal_paths: &[String],
    tracker_epoch: u64,
    tracker_generation: u64,
) -> Result<Option<BaselineSnapshot>> {
    let repository = repository_root(repository)?;
    if repository != cached.repository {
        return Ok(None);
    }
    preflight_repository(&repository)?;
    let head = git_text(&repository, &["rev-parse", "HEAD"])?;
    if head != cached.base_commit {
        return Ok(None);
    }
    let index_path = PathBuf::from(git_text(
        &repository,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )?);
    let index = match fs::read(&index_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    let index_hash = blake3::hash(&index).to_hex().to_string();

    let mut candidates = cached
        .entries
        .iter()
        .map(|entry| entry.path.clone())
        .collect::<BTreeSet<_>>();
    let mut git_metadata_changed = index_hash != cached.index_hash;
    for path in journal_paths {
        if path == "." {
            // The watcher observed a root-level event that could not be
            // reduced to an individual child (for example a backend rescan
            // request or removal). Incremental capture cannot prove which
            // paths changed, so preserve correctness by taking the existing
            // bounded full-capture path.
            return Ok(None);
        }
        if let Some(path) = path.strip_prefix(".git/") {
            if path == "index" || path == "index.lock" {
                git_metadata_changed = true;
            } else if !path.starts_with("greppy-tracker-fence-")
                && (path == "HEAD"
                    || path == "packed-refs"
                    || path.starts_with("refs/")
                    || path.starts_with("rebase-")
                    || path.ends_with("_HEAD"))
            {
                return Ok(None);
            }
            continue;
        }
        if !path.is_empty() {
            validate_relative_path(path)?;
            candidates.insert(path.clone());
        }
    }
    if git_metadata_changed {
        for path in nul_paths(&git_output(
            &repository,
            &["diff", "--cached", "--name-only", "-z", "HEAD", "--"],
        )?)? {
            candidates.insert(path);
        }
    }
    // A huge candidate set means the journal no longer gives a meaningful
    // O(changes) bound. Fall back instead of constructing an oversized argv or
    // quietly turning the incremental path into another tree scan.
    if candidates.len() > 10_000 {
        return Ok(None);
    }

    let candidate_vec = candidates.into_iter().collect::<Vec<_>>();
    let dirty_paths = dirty_paths_for_candidates(&repository, &candidate_vec)?;
    let mut pinned = Vec::new();
    let captured = (|| -> Result<BaselineSnapshot> {
        let mut entries = Vec::with_capacity(dirty_paths.len());
        for path in dirty_paths {
            let entry = capture_entry(&repository, &path, store)?;
            for chunk in &entry.chunks {
                store.pin(*chunk)?;
                pinned.push(*chunk);
            }
            entries.push(entry);
        }
        let dirty_paths = entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::File)
            .map(|entry| entry.path.clone())
            .collect::<Vec<_>>();
        let hardlink_groups = capture_hardlink_groups(&repository, &dirty_paths)?;
        let (index_chunks, _) = store.put_stream(index.as_slice())?;
        for chunk in &index_chunks {
            store.pin(*chunk)?;
            pinned.push(*chunk);
        }

        let second_head = git_text(&repository, &["rev-parse", "HEAD"])?;
        let second_index = match fs::read(&index_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        if second_head != head || blake3::hash(&second_index).to_hex().as_str() != index_hash {
            return Err(Error::ConcurrentRepositoryMutation);
        }
        for expected in &entries {
            let actual = fingerprint_entry(&repository, &expected.path)?;
            if actual.kind != expected.kind
                || actual.mode != expected.mode
                || actual.size != expected.size
                || actual.content_hash != expected.content_hash
            {
                return Err(Error::ConcurrentRepositoryMutation);
            }
        }
        if capture_hardlink_groups(&repository, &dirty_paths)? != hardlink_groups {
            return Err(Error::ConcurrentRepositoryMutation);
        }
        let baseline_hash =
            repository_baseline_hash(&head, &index_hash, &entries, &hardlink_groups)?;
        Ok(BaselineSnapshot {
            repository,
            base_commit: head,
            baseline_hash,
            index_hash,
            index_chunks,
            directories: cached.directories.clone(),
            entries,
            hardlink_groups,
            tracker_epoch: Some(tracker_epoch),
            tracker_generation: Some(tracker_generation),
        })
    })();
    match captured {
        Ok(snapshot) => Ok(Some(snapshot)),
        Err(error) => {
            for chunk in pinned {
                let _ = store.unpin(chunk);
            }
            Err(error)
        }
    }
}

fn dirty_paths_for_candidates(repository: &Path, candidates: &[String]) -> Result<Vec<String>> {
    let mut dirty = BTreeSet::new();
    for batch in candidates.chunks(256) {
        let mut diff = greppy_git::command();
        diff.env("GIT_OPTIONAL_LOCKS", "0")
            .args(["diff", "--name-only", "-z", "HEAD", "--"])
            .args(batch)
            .current_dir(repository);
        let output = diff.output()?;
        if !output.status.success() {
            return Err(git_error(
                "git diff --name-only HEAD -- <journal paths>",
                &output,
            ));
        }
        dirty.extend(nul_paths(&output.stdout)?);

        let mut untracked = greppy_git::command();
        untracked
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(["ls-files", "--others", "--exclude-standard", "-z", "--"])
            .args(batch)
            .current_dir(repository);
        let output = untracked.output()?;
        if !output.status.success() {
            return Err(git_error(
                "git ls-files --others -- <journal paths>",
                &output,
            ));
        }
        dirty.extend(nul_paths(&output.stdout)?);
    }
    Ok(dirty.into_iter().collect())
}

pub fn capture_hardlink_groups(repository: &Path, paths: &[String]) -> Result<Vec<Vec<String>>> {
    let mut identities = BTreeMap::<HardlinkIdentity, Vec<String>>::new();
    for relative in paths {
        validate_relative_path(relative)?;
        let metadata = match fs::symlink_metadata(repository.join(relative)) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if let Some(identity) = hardlink_identity(&repository.join(relative), &metadata)? {
            identities
                .entry(identity)
                .or_default()
                .push(relative.clone());
        }
    }
    let mut groups = identities
        .into_values()
        .filter(|group| group.len() > 1)
        .collect::<Vec<_>>();
    for group in &mut groups {
        group.sort();
    }
    groups.sort();
    Ok(groups)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct HardlinkIdentity {
    volume: u64,
    file: u64,
}

pub fn path_hardlink_identity(path: &Path) -> Result<Option<HardlinkIdentity>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    hardlink_identity(path, &metadata)
}

#[cfg(unix)]
fn hardlink_identity(_path: &Path, metadata: &Metadata) -> Result<Option<HardlinkIdentity>> {
    use std::os::unix::fs::MetadataExt;
    Ok((metadata.nlink() > 1).then_some(HardlinkIdentity {
        volume: metadata.dev(),
        file: metadata.ino(),
    }))
}

#[cfg(windows)]
fn hardlink_identity(path: &Path, _metadata: &Metadata) -> Result<Option<HardlinkIdentity>> {
    use std::mem::MaybeUninit;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)?;
    let mut information = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::zeroed();
    let success =
        unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, information.as_mut_ptr()) };
    if success == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let information = unsafe { information.assume_init() };
    Ok(
        (information.nNumberOfLinks > 1).then_some(HardlinkIdentity {
            volume: information.dwVolumeSerialNumber as u64,
            file: ((information.nFileIndexHigh as u64) << 32) | information.nFileIndexLow as u64,
        }),
    )
}

#[cfg(not(any(unix, windows)))]
fn hardlink_identity(_path: &Path, _metadata: &Metadata) -> Result<Option<HardlinkIdentity>> {
    Ok(None)
}

fn capture_entry(repository: &Path, relative: &str, store: &ChunkStore) -> Result<BaselineEntry> {
    validate_relative_path(relative)?;
    let path = repository.join(relative);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BaselineEntry {
                path: relative.to_string(),
                kind: EntryKind::Tombstone,
                mode: 0,
                size: 0,
                modified_unix_ns: 0,
                content_hash: blake3::hash(&[]).to_hex().to_string(),
                chunks: Vec::new(),
            });
        }
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() {
        let target = fs::read_link(&path)?;
        let bytes = path_bytes(target.as_os_str());
        crate::path_policy::validate_symlink_target(relative, &bytes)?;
        let (chunks, size) = store.put_stream(bytes.as_slice())?;
        return Ok(BaselineEntry {
            path: relative.to_string(),
            kind: EntryKind::Symlink,
            mode: 0o120000,
            size,
            modified_unix_ns: modified_unix_ns(&metadata),
            content_hash: blake3::hash(&bytes).to_hex().to_string(),
            chunks,
        });
    }
    if !metadata.is_file() {
        return Err(Error::UnsupportedRepository(format!(
            "dirty path is not a regular file or symbolic link: {relative}"
        )));
    }
    let file = File::open(&path)?;
    let (chunks, size) = store.put_stream(file)?;
    let content_hash = hash_file(&path)?;
    Ok(BaselineEntry {
        path: relative.to_string(),
        kind: EntryKind::File,
        mode: git_mode(&metadata),
        size,
        modified_unix_ns: modified_unix_ns(&metadata),
        content_hash,
        chunks,
    })
}

fn fingerprint_entry(repository: &Path, relative: &str) -> Result<BaselineEntry> {
    validate_relative_path(relative)?;
    let path = repository.join(relative);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BaselineEntry {
                path: relative.to_string(),
                kind: EntryKind::Tombstone,
                mode: 0,
                size: 0,
                modified_unix_ns: 0,
                content_hash: blake3::hash(&[]).to_hex().to_string(),
                chunks: Vec::new(),
            });
        }
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() {
        let target = fs::read_link(path)?;
        let bytes = path_bytes(target.as_os_str());
        return Ok(BaselineEntry {
            path: relative.to_string(),
            kind: EntryKind::Symlink,
            mode: 0o120000,
            size: bytes.len() as u64,
            modified_unix_ns: modified_unix_ns(&metadata),
            content_hash: blake3::hash(&bytes).to_hex().to_string(),
            chunks: Vec::new(),
        });
    }
    if !metadata.is_file() {
        return Err(Error::UnsupportedRepository(format!(
            "dirty path is not a regular file or symbolic link: {relative}"
        )));
    }
    Ok(BaselineEntry {
        path: relative.to_string(),
        kind: EntryKind::File,
        mode: git_mode(&metadata),
        size: metadata.len(),
        modified_unix_ns: modified_unix_ns(&metadata),
        content_hash: hash_file(&path)?,
        chunks: Vec::new(),
    })
}

fn modified_unix_ns(metadata: &Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|duration| i64::try_from(duration.as_nanos()).ok())
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|duration| i64::try_from(duration.as_nanos()).ok())
                .unwrap_or(0)
        })
}

fn observe_repository(repository: &Path) -> Result<Observation> {
    let head = git_text(repository, &["rev-parse", "HEAD"])?;
    let index_path = PathBuf::from(git_text(
        repository,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )?);
    let index = match fs::read(&index_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    let status = git_output(
        repository,
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=dirty",
        ],
    )?;
    let paths = porcelain_v2_paths(&status)?;
    Ok(Observation {
        head,
        index_path,
        index_hash: blake3::hash(&index).to_hex().to_string(),
        status_hash: blake3::hash(&status).to_hex().to_string(),
        dirty_paths: paths,
    })
}

fn porcelain_v2_paths(bytes: &[u8]) -> Result<Vec<String>> {
    let mut records = bytes
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty());
    let mut paths = BTreeSet::new();
    while let Some(record) = records.next() {
        match record.first().copied() {
            Some(b'1') if record.get(1) == Some(&b' ') => {
                paths.insert(status_path_field(record, 9)?);
            }
            Some(b'2') if record.get(1) == Some(&b' ') => {
                paths.insert(status_path_field(record, 10)?);
                let original = records.next().ok_or_else(|| Error::Git {
                    command: "git status --porcelain=v2 -z".into(),
                    detail: "rename/copy record has no original path".into(),
                })?;
                paths.insert(git_path(original)?);
            }
            Some(b'?') if record.get(1) == Some(&b' ') => {
                paths.insert(git_path(&record[2..])?);
            }
            Some(b'!') if record.get(1) == Some(&b' ') => {}
            Some(b'u') if record.get(1) == Some(&b' ') => {
                return Err(Error::UnsupportedRepository(
                    "unmerged Git paths are not supported by portable workspaces".into(),
                ));
            }
            _ => {
                return Err(Error::Git {
                    command: "git status --porcelain=v2 -z".into(),
                    detail: "unexpected status record".into(),
                });
            }
        }
    }
    Ok(paths.into_iter().collect())
}

fn status_path_field(record: &[u8], fields: usize) -> Result<String> {
    let path = record
        .splitn(fields, |byte| *byte == b' ')
        .nth(fields - 1)
        .ok_or_else(|| Error::Git {
            command: "git status --porcelain=v2 -z".into(),
            detail: "status record has no path".into(),
        })?;
    git_path(path)
}

fn git_path(path: &[u8]) -> Result<String> {
    if path.is_empty() {
        return Err(Error::Git {
            command: "git status --porcelain=v2 -z".into(),
            detail: "status record has an empty path".into(),
        });
    }
    String::from_utf8(path.to_vec()).map_err(|_| {
        Error::UnsupportedRepository(
            "non-UTF-8 Git paths are not supported by the cross-platform workspace".into(),
        )
    })
}

fn preflight_repository(repository: &Path) -> Result<()> {
    preflight_repository_with_observer(repository, &mut |_| {})
}

fn preflight_repository_with_observer(
    repository: &Path,
    observe_phase: &mut impl FnMut(&'static str),
) -> Result<()> {
    let git_dir = PathBuf::from(git_text(
        repository,
        &["rev-parse", "--path-format=absolute", "--absolute-git-dir"],
    )?);
    observe_phase("snapshot-preflight-gitdir-complete");
    for marker in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "rebase-apply",
        "rebase-merge",
    ] {
        if git_dir.join(marker).exists() {
            return Err(Error::UnsupportedRepository(format!(
                "Git operation in progress ({marker})"
            )));
        }
    }
    observe_phase("snapshot-preflight-operation-markers-complete");

    observe_phase("snapshot-preflight-tree-start");
    let tree = git_output(repository, &["ls-tree", "-r", "-z", "HEAD"])?;
    observe_phase("snapshot-preflight-tree-complete");
    for record in tree
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
    {
        if record.starts_with(b"160000 ") {
            return Err(Error::UnsupportedRepository(
                "tracked submodules/gitlinks are not supported by portable CoW".into(),
            ));
        }
    }

    observe_phase("snapshot-preflight-filter-sources-start");
    let filter_attributes_present = repository_may_define_filter_attributes(repository, &git_dir)?;
    observe_phase("snapshot-preflight-filter-sources-complete");
    if !filter_attributes_present {
        observe_phase("snapshot-preflight-filter-check-skipped");
        return Ok(());
    }

    observe_phase("snapshot-preflight-tracked-start");
    let tracked = git_output(
        repository,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    )?;
    observe_phase("snapshot-preflight-tracked-complete");
    observe_phase("snapshot-preflight-filter-check-start");
    let mut check = greppy_git::command()
        .args(["check-attr", "-z", "--stdin", "filter"])
        .current_dir(repository)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    check
        .stdin
        .take()
        .ok_or_else(|| Error::Git {
            command: "git check-attr filter".into(),
            detail: "stdin pipe unavailable".into(),
        })?
        .write_all(&tracked)?;
    let filters = check.wait_with_output()?;
    if !filters.status.success() {
        return Err(git_error("git check-attr filter", &filters));
    }
    observe_phase("snapshot-preflight-filter-check-complete");
    let fields: Vec<&[u8]> = filters
        .stdout
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
        .collect();
    if !fields.chunks_exact(3).remainder().is_empty() {
        return Err(Error::Git {
            command: "git check-attr filter".into(),
            detail: "unexpected -z output shape".into(),
        });
    }
    // A `filter=NAME` attribute only converts content when Git has a driver for
    // NAME (`filter.NAME.clean/smudge/process`) or demands one (`required`).
    // Without a driver Git treats the path as unfiltered: tailscale declares
    // `go.mod filter=go-mod` for an optional local tool and was refused here.
    let drivers = configured_filter_drivers(repository)?;
    for triple in fields.chunks_exact(3) {
        let value = triple[2];
        if value != b"unspecified"
            && value != b"unset"
            && drivers.contains(String::from_utf8_lossy(value).as_ref())
        {
            return Err(Error::UnsupportedRepository(format!(
                "Git filter attribute is active for {}; smudge/process filters (including Git LFS) are not supported by portable CoW",
                String::from_utf8_lossy(triple[0])
            )));
        }
    }
    Ok(())
}

/// Filter names Git would run or insist on: those with a `clean`, `smudge` or
/// `process` command, or marked `required`, in any configuration scope.
fn configured_filter_drivers(repository: &Path) -> Result<BTreeSet<String>> {
    let output = greppy_git::command()
        .args([
            "config",
            "-z",
            "--get-regexp",
            r"^filter\..*\.(clean|smudge|process|required)$",
        ])
        .current_dir(repository)
        .output()?;
    // Exit 1: no such keys at all.
    if !output.status.success() && output.status.code() != Some(1) {
        return Err(git_error("git config --get-regexp filter", &output));
    }
    let mut drivers = BTreeSet::new();
    for entry in output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|e| !e.is_empty())
    {
        let entry = String::from_utf8_lossy(entry);
        let (key, value) = entry.split_once('\n').unwrap_or((entry.as_ref(), ""));
        let Some(rest) = key.strip_prefix("filter.") else {
            continue;
        };
        let Some((name, field)) = rest.rsplit_once('.') else {
            continue;
        };
        let active = match field {
            "required" => matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "true" | "yes" | "on" | "1" | ""
            ),
            _ => !value.trim().is_empty(),
        };
        if active {
            drivers.insert(name.to_owned());
        }
    }
    Ok(drivers)
}

fn repository_may_define_filter_attributes(repository: &Path, git_dir: &Path) -> Result<bool> {
    if std::env::var_os("GIT_ATTR_SOURCE").is_some() {
        return Ok(true);
    }

    let mut candidates = BTreeSet::new();
    for args in [
        [
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            ".gitattributes",
            ":(glob)**/.gitattributes",
        ]
        .as_slice(),
        [
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--",
            ".gitattributes",
            ":(glob)**/.gitattributes",
        ]
        .as_slice(),
    ] {
        for relative in nul_paths(&git_output(repository, args)?)? {
            candidates.insert(repository.join(relative));
        }
    }
    candidates.insert(git_dir.join("info/attributes"));

    if let Some(path) = configured_attributes_file(repository)? {
        if !path.is_absolute() {
            return Ok(true);
        }
        candidates.insert(path);
    } else if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let root = PathBuf::from(xdg);
        if root.is_absolute() {
            candidates.insert(root.join("git/attributes"));
        } else {
            return Ok(true);
        }
    } else if let Some(home) = std::env::var_os("HOME") {
        candidates.insert(PathBuf::from(home).join(".config/git/attributes"));
    }

    let exec_path = PathBuf::from(git_text(repository, &["--exec-path"])?);
    if let Some(prefix) = exec_path.parent().and_then(Path::parent) {
        candidates.insert(prefix.join("etc/gitattributes"));
    }

    for path in candidates {
        match fs::read(&path) {
            Ok(bytes) if bytes.windows(b"filter".len()).any(|part| part == b"filter") => {
                return Ok(true);
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(false)
}

fn configured_attributes_file(repository: &Path) -> Result<Option<PathBuf>> {
    let output = greppy_git::command()
        .args(["config", "--path", "--get", "core.attributesFile"])
        .current_dir(repository)
        .output()?;
    if output.status.success() {
        let value = String::from_utf8(output.stdout).map_err(|_| Error::Git {
            command: "git config --path --get core.attributesFile".into(),
            detail: "configured attributes path is not valid UTF-8".into(),
        })?;
        return Ok(Some(PathBuf::from(value.trim_end())));
    }
    if output.status.code() == Some(1) && output.stderr.is_empty() {
        return Ok(None);
    }
    Err(git_error(
        "git config --path --get core.attributesFile",
        &output,
    ))
}

fn repository_root(path: &Path) -> Result<PathBuf> {
    let output = greppy_git::command()
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(path)
        .output()?;
    if !output.status.success() {
        return Err(Error::NotGitRepository {
            path: path.to_path_buf(),
            detail: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    let value = String::from_utf8(output.stdout)
        .map_err(|_| Error::NotGitRepository {
            path: path.to_path_buf(),
            detail: "repository root is not valid UTF-8".into(),
        })?
        .trim_end()
        .to_string();
    fs::canonicalize(value).map_err(Into::into)
}

fn git_text(repository: &Path, args: &[&str]) -> Result<String> {
    let output = git_output(repository, args)?;
    String::from_utf8(output)
        .map(|value| value.trim_end().to_string())
        .map_err(|_| Error::Git {
            command: format!("git {}", args.join(" ")),
            detail: "stdout is not valid UTF-8".into(),
        })
}

fn git_output(repository: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = greppy_git::command()
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(args)
        .current_dir(repository)
        .output()?;
    if !output.status.success() {
        return Err(git_error(&format!("git {}", args.join(" ")), &output));
    }
    Ok(output.stdout)
}

fn git_error(command: &str, output: &Output) -> Error {
    Error::Git {
        command: command.to_string(),
        detail: String::from_utf8_lossy(&output.stderr).trim().to_string(),
    }
}

fn nul_paths(bytes: &[u8]) -> Result<Vec<String>> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| {
            String::from_utf8(path.to_vec()).map_err(|_| {
                Error::UnsupportedRepository(
                    "non-UTF-8 Git paths are not supported by the cross-platform workspace".into(),
                )
            })
        })
        .collect()
}

fn validate_relative_path(path: &str) -> Result<()> {
    let path = Path::new(path);
    if path.as_os_str().is_empty() || path.is_absolute() {
        return Err(Error::InvalidPath(path.display().to_string()));
    }
    for component in path.components() {
        match component {
            Component::Normal(component) => validate_portable_component(
                component
                    .to_str()
                    .ok_or_else(|| Error::InvalidPath("path is not UTF-8".into()))?,
            )?,
            _ => return Err(Error::InvalidPath(path.display().to_string())),
        }
    }
    if path.components().next().map(Component::as_os_str) == Some(OsStr::new(".git")) {
        return Err(Error::InvalidPath(
            "repository metadata cannot be captured as workspace content".into(),
        ));
    }
    Ok(())
}

fn hash_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    std::io::copy(&mut file, &mut HasherWriter(&mut hasher))?;
    Ok(hasher.finalize().to_hex().to_string())
}

struct HasherWriter<'a>(&'a mut blake3::Hasher);

impl Write for HasherWriter<'_> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.update(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
fn git_mode(metadata: &Metadata) -> u32 {
    if metadata.permissions().mode() & 0o111 != 0 {
        0o100755
    } else {
        0o100644
    }
}

#[cfg(not(unix))]
fn git_mode(_metadata: &Metadata) -> u32 {
    0o100644
}

#[cfg(unix)]
fn directory_mode(metadata: &Metadata) -> u32 {
    0o040000 | (metadata.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn directory_mode(_metadata: &Metadata) -> u32 {
    0o040755
}

#[cfg(unix)]
fn path_bytes(path: &OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_bytes().to_vec()
}

#[cfg(not(unix))]
fn path_bytes(path: &OsStr) -> Vec<u8> {
    path.to_string_lossy().as_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(path: &Path, args: &[&str]) {
        let output = greppy_git::command()
            .args(args)
            .current_dir(path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn fixture() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        git(temp.path(), &["init", "-q"]);
        git(temp.path(), &["config", "user.email", "test@example.test"]);
        git(temp.path(), &["config", "user.name", "Test"]);
        fs::write(temp.path().join("tracked.txt"), "base\n").unwrap();
        fs::write(temp.path().join(".gitignore"), "ignored/\n").unwrap();
        git(temp.path(), &["add", "."]);
        git(temp.path(), &["commit", "-qm", "base"]);
        temp
    }

    #[test]
    fn porcelain_v2_status_is_the_single_dirty_path_inventory() {
        let status = b"1 .M N... 100644 100644 100644 aaaaaaa bbbbbbb path with space.txt\0\
2 R. N... 100644 100644 100644 aaaaaaa bbbbbbb R100 renamed.txt\0original.txt\0\
? untracked file.txt\0";
        assert_eq!(
            porcelain_v2_paths(status).unwrap(),
            [
                "original.txt",
                "path with space.txt",
                "renamed.txt",
                "untracked file.txt",
            ]
        );
        assert!(porcelain_v2_paths(
            b"u UU N... 100644 100644 100644 100644 a b c conflicted.txt\0"
        )
        .is_err());
        assert!(porcelain_v2_paths(
            b"2 R. N... 100644 100644 100644 aaaaaaa bbbbbbb R100 renamed.txt\0"
        )
        .is_err());
    }

    #[test]
    fn snapshot_inventory_rejects_non_portable_repository_paths() {
        validate_relative_path("src/Ä/Case.rs").unwrap();
        for path in [
            "..\\host",
            "file.txt:stream",
            "nested/CON.txt",
            "nested/trailing.",
            "nested/a*",
        ] {
            assert!(
                validate_relative_path(path).is_err(),
                "accepted non-portable snapshot path {path:?}"
            );
        }
    }

    #[test]
    fn captures_staged_unstaged_and_untracked_but_not_ignored() {
        let repo = fixture();
        fs::write(repo.path().join("tracked.txt"), "staged\n").unwrap();
        git(repo.path(), &["add", "tracked.txt"]);
        fs::write(repo.path().join("tracked.txt"), "visible\n").unwrap();
        fs::write(repo.path().join("untracked.txt"), "new\n").unwrap();
        fs::create_dir(repo.path().join("ignored")).unwrap();
        fs::write(repo.path().join("ignored/cache"), "cache\n").unwrap();
        let store_root = tempfile::tempdir().unwrap();
        let store = ChunkStore::open(store_root.path()).unwrap();
        let mut phases = Vec::new();
        let snapshot =
            capture_repository_with_observer(repo.path(), &store, |phase| phases.push(phase))
                .unwrap();
        assert_eq!(
            phases,
            [
                "snapshot-preflight-start",
                "snapshot-preflight-gitdir-complete",
                "snapshot-preflight-operation-markers-complete",
                "snapshot-preflight-tree-start",
                "snapshot-preflight-tree-complete",
                "snapshot-preflight-filter-sources-start",
                "snapshot-preflight-filter-sources-complete",
                "snapshot-preflight-filter-check-skipped",
                "snapshot-preflight-complete",
                "snapshot-first-observation-start",
                "snapshot-first-observation-complete",
                "snapshot-dirty-entries-start",
                "snapshot-dirty-entries-complete",
                "snapshot-index-capture-start",
                "snapshot-index-capture-complete",
                "snapshot-second-observation-start",
                "snapshot-second-observation-complete",
                "snapshot-fingerprint-verification-start",
                "snapshot-fingerprint-verification-complete",
            ]
        );
        let names: Vec<_> = snapshot
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(names, ["tracked.txt", "untracked.txt"]);
        let tracked = &snapshot.entries[0];
        let visible: Vec<u8> = tracked
            .chunks
            .iter()
            .flat_map(|id| store.read(*id).unwrap())
            .collect();
        assert_eq!(visible, b"visible\n");
        assert!(!snapshot.index_chunks.is_empty());
    }

    #[test]
    fn captures_a_detached_head_as_the_exact_pinned_base() {
        let repo = fixture();
        let expected = git_text(repo.path(), &["rev-parse", "HEAD"]).unwrap();
        git(repo.path(), &["checkout", "--detach", "--quiet", &expected]);
        fs::write(repo.path().join("tracked.txt"), "detached dirty\n").unwrap();
        let store_root = tempfile::tempdir().unwrap();
        let store = ChunkStore::open(store_root.path()).unwrap();
        let snapshot = capture_repository(repo.path(), &store).unwrap();
        assert_eq!(snapshot.base_commit, expected);
        assert_eq!(snapshot.entries[0].path, "tracked.txt");
    }

    #[test]
    fn one_head_move_retries_once_and_repeated_moves_fail_closed_without_ref_leaks() {
        let repo = fixture();
        let store_root = tempfile::tempdir().unwrap();
        let store = ChunkStore::open(store_root.path()).unwrap();
        let mut moves = 0;
        let snapshot = capture_repository_with_observer(repo.path(), &store, |phase| {
            if phase == "snapshot-first-observation-complete" && moves == 0 {
                moves += 1;
                fs::write(repo.path().join("moved-once.txt"), "new head\n").unwrap();
                git(repo.path(), &["add", "moved-once.txt"]);
                git(repo.path(), &["commit", "-qm", "move once"]);
            }
        })
        .unwrap();
        assert_eq!(moves, 1);
        assert_eq!(
            snapshot.base_commit,
            git_text(repo.path(), &["rev-parse", "HEAD"]).unwrap()
        );

        let mut repeated_moves = 0;
        let error = capture_repository_with_observer(repo.path(), &store, |phase| {
            if phase == "snapshot-first-observation-complete" {
                repeated_moves += 1;
                let name = format!("moved-{repeated_moves}.txt");
                fs::write(repo.path().join(&name), format!("head {repeated_moves}\n")).unwrap();
                git(repo.path(), &["add", &name]);
                git(
                    repo.path(),
                    &["commit", "-qm", &format!("move {repeated_moves}")],
                );
            }
        })
        .unwrap_err();
        assert!(matches!(error, Error::ConcurrentRepositoryMutation));
        assert_eq!(repeated_moves, 2);
        assert_eq!(store.stats().unwrap().referenced_chunks, 1);
    }

    #[test]
    fn rejects_every_in_progress_git_operation_before_copying_content() {
        let repo = fixture();
        let git_dir = PathBuf::from(git_text(repo.path(), &["rev-parse", "--git-dir"]).unwrap());
        let git_dir = if git_dir.is_absolute() {
            git_dir
        } else {
            repo.path().join(git_dir)
        };
        let store_root = tempfile::tempdir().unwrap();
        let store = ChunkStore::open(store_root.path()).unwrap();
        for marker in [
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "BISECT_LOG",
            "rebase-apply",
            "rebase-merge",
        ] {
            let path = git_dir.join(marker);
            if marker.starts_with("rebase-") {
                fs::create_dir(&path).unwrap();
            } else {
                fs::write(&path, "deadbeef\n").unwrap();
            }
            let error = capture_repository(repo.path(), &store).unwrap_err();
            assert!(matches!(error, Error::UnsupportedRepository(_)));
            assert_eq!(store.stats().unwrap().chunk_count, 0);
            if path.is_dir() {
                fs::remove_dir(path).unwrap();
            } else {
                fs::remove_file(path).unwrap();
            }
        }
    }

    #[test]
    fn rejects_a_tracked_gitlink_before_copying_content() {
        let repo = fixture();
        let head = git_text(repo.path(), &["rev-parse", "HEAD"]).unwrap();
        let cache_info = format!("160000,{head},vendor/submodule");
        git(
            repo.path(),
            &["update-index", "--add", "--cacheinfo", &cache_info],
        );
        git(repo.path(), &["commit", "-qm", "add gitlink"]);
        let store_root = tempfile::tempdir().unwrap();
        let store = ChunkStore::open(store_root.path()).unwrap();
        let error = capture_repository(repo.path(), &store).unwrap_err();
        assert!(matches!(error, Error::UnsupportedRepository(_)));
        assert_eq!(store.stats().unwrap().chunk_count, 0);
    }

    #[test]
    fn rejects_filter_attributes_from_tracked_and_ignored_sources() {
        let tracked = fixture();
        fs::write(
            tracked.path().join(".gitattributes"),
            "*.txt filter=custom\n",
        )
        .unwrap();
        git(tracked.path(), &["add", ".gitattributes"]);
        git(tracked.path(), &["commit", "-qm", "add attributes"]);
        git(tracked.path(), &["config", "filter.custom.smudge", "cat"]);

        let store_root = tempfile::tempdir().unwrap();
        let store = ChunkStore::open(store_root.path()).unwrap();
        let error = capture_repository(tracked.path(), &store).unwrap_err();
        assert!(matches!(error, Error::UnsupportedRepository(_)));

        let ignored = fixture();
        fs::create_dir(ignored.path().join("ignored")).unwrap();
        fs::write(ignored.path().join("ignored/tracked.txt"), "tracked\n").unwrap();
        git(ignored.path(), &["add", "-f", "ignored/tracked.txt"]);
        git(ignored.path(), &["commit", "-qm", "track ignored path"]);
        fs::write(
            ignored.path().join("ignored/.gitattributes"),
            "*.txt filter=custom\n",
        )
        .unwrap();
        git(
            ignored.path(),
            &["config", "filter.custom.required", "true"],
        );

        let store_root = tempfile::tempdir().unwrap();
        let store = ChunkStore::open(store_root.path()).unwrap();
        let error = capture_repository(ignored.path(), &store).unwrap_err();
        assert!(matches!(error, Error::UnsupportedRepository(_)));
    }

    #[test]
    fn accepts_filter_attribute_without_a_configured_driver() {
        // tailscale: `go.mod filter=go-mod` with no filter.go-mod.* in any
        // config. Git leaves such paths unfiltered, so the snapshot is exact.
        let repo = fixture();
        fs::write(repo.path().join(".gitattributes"), "*.txt filter=go-mod\n").unwrap();
        git(repo.path(), &["add", ".gitattributes"]);
        git(
            repo.path(),
            &["commit", "-qm", "declare an undefined filter"],
        );
        let store_root = tempfile::tempdir().unwrap();
        let store = ChunkStore::open(store_root.path()).unwrap();
        capture_repository(repo.path(), &store).expect("undefined filter is not active");
    }

    #[test]
    fn a_deleted_tracked_path_becomes_a_tombstone() {
        let repo = fixture();
        fs::remove_file(repo.path().join("tracked.txt")).unwrap();
        let store_root = tempfile::tempdir().unwrap();
        let store = ChunkStore::open(store_root.path()).unwrap();
        let snapshot = capture_repository(repo.path(), &store).unwrap();
        assert_eq!(snapshot.entries.len(), 1);
        assert_eq!(snapshot.entries[0].kind, EntryKind::Tombstone);
    }

    #[test]
    fn journal_incremental_capture_matches_full_staged_unstaged_and_untracked_state() {
        let repo = fixture();
        let store_root = tempfile::tempdir().unwrap();
        let store = ChunkStore::open(store_root.path()).unwrap();
        let mut cached = capture_repository(repo.path(), &store).unwrap();
        cached.tracker_epoch = Some(7);
        cached.tracker_generation = Some(10);

        fs::write(repo.path().join("tracked.txt"), "staged\n").unwrap();
        git(repo.path(), &["add", "tracked.txt"]);
        fs::write(repo.path().join("tracked.txt"), "visible\n").unwrap();
        fs::write(repo.path().join("new.txt"), "untracked\n").unwrap();

        let incremental = capture_repository_incremental(
            repo.path(),
            &store,
            &cached,
            &[".git/index".into(), "tracked.txt".into(), "new.txt".into()],
            7,
            13,
        )
        .unwrap()
        .unwrap();
        let full = capture_repository(repo.path(), &store).unwrap();
        assert_eq!(incremental.baseline_hash, full.baseline_hash);
        assert_eq!(incremental.index_hash, full.index_hash);
        assert_eq!(incremental.entries, full.entries);
        assert_eq!(incremental.tracker_epoch, Some(7));
        assert_eq!(incremental.tracker_generation, Some(13));
    }

    #[test]
    fn journal_incremental_capture_removes_reverted_and_deleted_dirty_paths() {
        let repo = fixture();
        fs::write(repo.path().join("tracked.txt"), "dirty\n").unwrap();
        fs::write(repo.path().join("temporary.txt"), "temporary\n").unwrap();
        let store_root = tempfile::tempdir().unwrap();
        let store = ChunkStore::open(store_root.path()).unwrap();
        let mut cached = capture_repository(repo.path(), &store).unwrap();
        cached.tracker_epoch = Some(9);
        cached.tracker_generation = Some(2);

        fs::write(repo.path().join("tracked.txt"), "base\n").unwrap();
        fs::remove_file(repo.path().join("temporary.txt")).unwrap();
        let incremental = capture_repository_incremental(
            repo.path(),
            &store,
            &cached,
            &["tracked.txt".into(), "temporary.txt".into()],
            9,
            3,
        )
        .unwrap()
        .unwrap();
        let full = capture_repository(repo.path(), &store).unwrap();
        assert!(incremental.entries.is_empty());
        assert_eq!(incremental.baseline_hash, full.baseline_hash);
        assert_eq!(incremental.entries, full.entries);
    }

    #[test]
    fn root_watcher_event_forces_a_full_capture() {
        let repo = fixture();
        let store_root = tempfile::tempdir().unwrap();
        let store = ChunkStore::open(store_root.path()).unwrap();
        let mut cached = capture_repository(repo.path(), &store).unwrap();
        cached.tracker_epoch = Some(11);
        cached.tracker_generation = Some(4);

        assert!(
            capture_repository_incremental(repo.path(), &store, &cached, &[".".into()], 11, 5,)
                .unwrap()
                .is_none()
        );
    }
}
