//! `greppy update`: move this installation to the newest (or a named) release.
//!
//! The work is the public installer's: it resolves the platform asset, verifies the release's
//! SHA256SUMS and switches the command link. `update` only decides the target tag, skips the
//! download when this binary already is that release, and keeps the user's agent setup as it is
//! (`--no-agents`). A binary from a system package (.deb/.rpm/.pkg) is updated through the
//! package manager (`--system`, the installer asks for sudo). The single static Linux file
//! replaces itself and needs no other program for that.

use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

const INSTALL_URL: &str = "https://greppy.xyz/install.sh";
const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/metric-space-ai/greppy/releases/latest";

const DOWNLOADS: &str = "https://github.com/metric-space-ai/greppy/releases/download";
/// The single static file. The name keeps installers that look for
/// `linux-x86_64` from taking it instead of the package with GPU support.
const SINGLE_FILE: &str = "greppy-linux-static-x86_64.tar.gz";

fn versions_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("GREPPY_VERSIONS_DIR") {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share/greppy/versions"))
}

/// True when this binary lives in the installer's per-user versions tree.
fn is_user_install(exe: &Path, versions: Option<&Path>) -> bool {
    versions.is_some_and(|dir| {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        exe.starts_with(&dir)
    })
}

/// The shell program run for the update. Values arrive through the environment, never spliced
/// into the script text.
fn update_script() -> &'static str {
    r#"set -eu
if [ -n "${GREPPY_UPDATE_SYSTEM:-}" ]; then
  curl -fsSL "$GREPPY_UPDATE_INSTALLER" | sh -s -- --yes --no-agents --system --version "$GREPPY_UPDATE_TAG"
else
  curl -fsSL "$GREPPY_UPDATE_INSTALLER" | sh -s -- --yes --no-agents --version "$GREPPY_UPDATE_TAG"
fi
"#
}

pub(crate) fn run(version: Option<String>, check: bool) -> i32 {
    let current = env!("CARGO_PKG_VERSION");
    let exe = std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .unwrap_or_default();
    let user = is_user_install(&exe, versions_dir().as_deref());
    let single_file = cfg!(all(target_os = "linux", target_feature = "crt-static"))
        && !user
        && !exe.starts_with("/usr/lib/greppy");
    let unchanged = |error: String| {
        eprintln!("greppy update: {error}; {} is unchanged", exe.display());
        69
    };
    let tag = match version {
        Some(version) => format!("v{}", version.trim_start_matches('v')),
        None => match newest(single_file) {
            Ok(tag) if is_newer(&tag, current) => tag,
            Ok(tag) => {
                println!("{}", nothing_newer(&tag, current));
                return 0;
            }
            Err(error) => return unchanged(error),
        },
    };
    if tag.trim_start_matches('v') == current {
        println!("This is greppy {current} already; nothing to update.");
        return 0;
    }
    if check {
        println!(
            "greppy {current} is installed, {tag} is available: greppy update --version {tag}"
        );
        return 0;
    }
    println!("greppy update: {current} -> {tag}");
    if single_file {
        return match replace_file(&exe, &tag) {
            Ok(message) => {
                println!("{message}");
                0
            }
            Err(error) => unchanged(error),
        };
    }
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(update_script())
        .env("GREPPY_UPDATE_TAG", tag)
        .env(
            "GREPPY_UPDATE_INSTALLER",
            setting("GREPPY_INSTALL_URL", INSTALL_URL),
        );
    if user {
        cmd.env_remove("GREPPY_UPDATE_SYSTEM");
    } else {
        cmd.env("GREPPY_UPDATE_SYSTEM", "1");
    }
    match cmd.status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!("greppy update: cannot run sh: {error}");
            69
        }
    }
}

fn setting(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or(default.to_owned())
}

/// The newest release. The single file is not in every one, nor is the newest
/// that has it the one GitHub calls the latest: that needs all packages.
fn newest(single_file: bool) -> Result<String, String> {
    let latest = setting("GREPPY_RELEASE_API", LATEST_RELEASE_API);
    let url = match latest.strip_suffix("/latest") {
        Some(all) if single_file => format!("{all}?per_page=20"),
        _ => latest,
    };
    newest_in(&greppy_agent::download_text(&url)?, single_file)
}

fn newest_in(answer: &str, single_file: bool) -> Result<String, String> {
    let answer = serde_json::from_str(answer).unwrap_or(serde_json::Value::Null);
    let releases = match &answer {
        serde_json::Value::Array(releases) => releases.as_slice(),
        one => std::slice::from_ref(one),
    };
    let has_file = |release: &serde_json::Value| {
        let assets = release["assets"].as_array().map_or(&[][..], Vec::as_slice);
        assets.iter().any(|asset| asset["name"] == SINGLE_FILE)
    };
    releases
        .iter()
        .filter(|release| release["draft"] != true && release["prerelease"] != true)
        .filter(|release| !single_file || has_file(release))
        .filter_map(|release| release["tag_name"].as_str())
        .max_by_key(|tag| numbers(tag))
        .map(str::to_owned)
        .ok_or_else(|| "could not determine the latest release".to_owned())
}

/// `v0.4.10` as `[0, 4, 10]`.
fn numbers(version: &str) -> Vec<u64> {
    let version = version.trim_start_matches('v');
    let version = version.split(['-', '+']).next().unwrap_or(version);
    version
        .split('.')
        .map_while(|part| part.parse().ok())
        .collect()
}

fn is_newer(tag: &str, current: &str) -> bool {
    numbers(tag) > numbers(current)
}

fn nothing_newer(tag: &str, current: &str) -> String {
    if numbers(tag) == numbers(current) {
        return format!("greppy {current} is the latest release; nothing to update.");
    }
    format!("greppy {current} is newer than the latest release {tag}; nothing to update.")
}

/// The file system service, which the archive has beside the program.
const PROVIDER: &str = "greppy-workspace-provider";

/// Put the release `tag` in the place of `exe`, and of its [`PROVIDER`] if that
/// was unpacked with it.
fn replace_file(exe: &Path, tag: &str) -> Result<String, String> {
    let base = format!("{}/{tag}", setting("GREPPY_DOWNLOAD_BASE", DOWNLOADS));
    let sums = greppy_agent::download_text(&format!("{base}/SHA256SUMS"))?;
    let expected = sums
        .lines()
        .filter_map(|line| line.split_once(char::is_whitespace))
        .find(|(_, name)| name.trim_start_matches([' ', '*']) == SINGLE_FILE)
        .map(|(sum, _)| sum.to_owned())
        .ok_or_else(|| format!("{tag} has no {SINGLE_FILE}"))?;

    // Beside the program: only there can the new file take its place at once.
    let folder = exe.parent().ok_or("the program has no folder")?;
    let here = |error: std::io::Error| format!("{}: {error}", folder.display());
    let mut archive = tempfile::tempfile_in(folder).map_err(here)?;
    let mut sum = Sha256::new();
    greppy_agent::download(&format!("{base}/{SINGLE_FILE}"), &mut |piece| {
        sum.update(piece);
        archive.write_all(piece)
    })?;
    let actual = format!("{:x}", sum.finalize());
    if actual != expected {
        return Err(format!(
            "wrong checksum for {SINGLE_FILE}: expected {expected}, got {actual}"
        ));
    }
    archive.seek(SeekFrom::Start(0)).map_err(here)?;
    let new_file = || {
        let mut file = tempfile::Builder::new();
        file.prefix(".greppy-update-").tempfile_in(folder)
    };
    let mut program = new_file().map_err(here)?;
    let mut provider = new_file().map_err(here)?;
    let beside = folder.join(PROVIDER);
    let mut wanted: Vec<(&str, &mut dyn Write)> = vec![("greppy", &mut program)];
    if beside.is_file() {
        wanted.push((PROVIDER, &mut provider));
    }
    let missing = unpack(flate2::read::GzDecoder::new(archive), wanted)
        .map_err(|error| format!("{SINGLE_FILE}: {error}"))?;
    if missing.contains(&"greppy") {
        return Err(format!("{SINGLE_FILE}: not a greppy archive"));
    }
    let rights = std::fs::metadata(exe).map_err(here)?.permissions();
    for file in [&program, &provider] {
        let file = file.as_file();
        file.set_permissions(rights.clone()).map_err(here)?;
    }
    // Closed first: Linux does not start a file that is open for writing.
    let program = program.into_temp_path();
    let mut tries = 0;
    let version = loop {
        match Command::new(&program).arg("--version").output() {
            // A process started in the meantime holds the file until it runs its own.
            Err(error) if error.kind() == ErrorKind::ExecutableFileBusy && tries < 50 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            started => {
                break started.map_err(|error| format!("the new program does not start: {error}"))?
            }
        }
    };
    if !version.status.success() {
        return Err("the new program does not start".into());
    }
    if beside.is_file() && !missing.contains(&PROVIDER) {
        let provider = provider.into_temp_path();
        provider
            .persist(&beside)
            .map_err(|error| here(error.error))?;
    }
    program.persist(exe).map_err(|error| here(error.error))?;
    Ok(format!(
        "{} is now {}",
        exe.display(),
        String::from_utf8_lossy(&version.stdout).trim()
    ))
}

/// Copy the files with these names out of a tar archive, and name those that it
/// does not have.
fn unpack<'a>(
    mut archive: impl Read,
    mut wanted: Vec<(&'a str, &mut dyn Write)>,
) -> std::io::Result<Vec<&'a str>> {
    let broken = || std::io::Error::other("not a greppy archive");
    let text = |field: &[u8]| {
        let end = field
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(field.len());
        String::from_utf8_lossy(&field[..end]).trim().to_owned()
    };
    while !wanted.is_empty() {
        let mut header = [0u8; 512];
        archive.read_exact(&mut header).map_err(|_| broken())?;
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        let size = u64::from_str_radix(&text(&header[124..136]), 8).map_err(|_| broken())?;
        let name = text(&header[..100]);
        let name = name.rsplit('/').next().unwrap_or("");
        let regular = matches!(header[156], b'0' | 0);
        let place = wanted
            .iter()
            .position(|(wanted, _)| regular && *wanted == name);
        let mut rest = size.div_ceil(512) * 512;
        if let Some(place) = place {
            let (_, to) = wanted.swap_remove(place);
            if std::io::copy(&mut archive.by_ref().take(size), to)? != size {
                return Err(broken());
            }
            rest -= size;
        }
        std::io::copy(&mut archive.by_ref().take(rest), &mut std::io::sink())?;
    }
    Ok(wanted.into_iter().map(|(name, _)| name).collect())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Serves the files of `folder` until the test process ends.
    fn serve(folder: PathBuf) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = [0u8; 4096];
                let length = stream.read(&mut request).unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..length]).into_owned();
                let path = request
                    .split(' ')
                    .nth(1)
                    .unwrap_or("/")
                    .trim_start_matches('/');
                let (status, body) = match std::fs::read(folder.join(path)) {
                    Ok(body) => ("200 OK", body),
                    Err(_) => ("404 Not Found", Vec::new()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        base
    }

    #[test]
    fn the_single_file_replaces_itself_and_only_with_a_verified_file() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let release = root.path().join("v9.9.9");
        let content = root.path().join("greppy-9.9.9");
        for folder in [&release, &content] {
            std::fs::create_dir(folder).unwrap();
        }
        std::fs::write(content.join("LICENSE"), "x".repeat(700)).unwrap();
        std::fs::write(content.join("greppy"), "#!/bin/sh\necho greppy 9.9.9\n").unwrap();
        std::fs::write(content.join(PROVIDER), "new service").unwrap();
        let packed = Command::new("tar")
            .args(["--format=ustar", "-czf"])
            .arg(release.join(SINGLE_FILE))
            .arg("-C")
            .arg(root.path())
            .args(["LICENSE", "greppy", PROVIDER].map(|name| format!("greppy-9.9.9/{name}")))
            .status()
            .unwrap();
        assert!(packed.success());
        let sum = format!(
            "{:x}",
            Sha256::digest(std::fs::read(release.join(SINGLE_FILE)).unwrap())
        );
        let list = |sum: &str| {
            std::fs::write(
                release.join("SHA256SUMS"),
                format!("{}  other.deb\n{sum}  {SINGLE_FILE}\n", "0".repeat(64)),
            )
            .unwrap();
        };
        let exe = root.path().join("greppy");
        std::fs::write(&exe, "old").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        // No other test of this crate reads this variable.
        std::env::set_var("GREPPY_DOWNLOAD_BASE", serve(root.path().to_owned()));
        let update = |tag: &str| replace_file(&exe, tag);

        list(&"1".repeat(64));
        let error = update("v9.9.9").unwrap_err();
        assert!(error.contains("wrong checksum"), "{error}");
        assert!(update("v9.9.8").unwrap_err().contains("404"));
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");

        list(&sum);
        let done = update("v9.9.9").unwrap();
        assert!(done.ends_with("is now greppy 9.9.9"), "{done}");
        let provider = root.path().join(PROVIDER);
        assert!(!provider.exists(), "nobody asked for it");
        std::fs::write(&provider, "old service").unwrap();
        update("v9.9.9").unwrap();
        assert_eq!(std::fs::read(&provider).unwrap(), b"new service");
        let mode = std::fs::metadata(&exe).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        let left: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                name.to_string_lossy().starts_with(".greppy-update-")
            })
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn an_update_never_leads_to_an_older_release() {
        let release = |tag: &str, file: &str| serde_json::json!({ "tag_name": tag, "assets": [{ "name": file }] });
        let all = serde_json::json!([
            release("v0.4.9", SINGLE_FILE),
            release("v0.4.11", "greppy.pkg"),
            release("v0.4.10", SINGLE_FILE),
            { "tag_name": "v0.5.0", "draft": true, "assets": [{ "name": SINGLE_FILE }] },
        ])
        .to_string();
        assert_eq!(newest_in(&all, true).unwrap(), "v0.4.10");
        let latest = release("v0.4.7", "greppy.pkg").to_string();
        assert_eq!(newest_in(&latest, false).unwrap(), "v0.4.7");
        assert!(newest_in(&latest, true).is_err());
        assert!(newest_in("no JSON", false).is_err());

        assert!(is_newer("v0.4.10", "0.4.9"));
        assert!(!is_newer("v0.4.7", "0.4.9"));
        assert!(nothing_newer("v0.4.7", "0.4.9").contains("newer than the latest release v0.4.7"));
        assert!(nothing_newer("v0.4.9", "0.4.9").contains("is the latest release"));
    }

    #[test]
    fn user_install_is_recognised_by_the_versions_tree() {
        let root = std::env::temp_dir().join(format!("greppy-update-test-{}", std::process::id()));
        let exe_dir = root.join("versions/v0.4.3/bin");
        std::fs::create_dir_all(&exe_dir).unwrap();
        let exe = exe_dir.canonicalize().unwrap().join("greppy");
        assert!(is_user_install(&exe, Some(&root.join("versions"))));
        assert!(!is_user_install(
            Path::new("/usr/lib/greppy/bin/greppy"),
            Some(&root.join("versions"))
        ));
        assert!(!is_user_install(&exe, None));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn same_release_is_a_no_op_without_network() {
        // It would fail: no installer is served there, and nothing is asked.
        std::env::set_var("GREPPY_INSTALL_URL", "http://127.0.0.1:9/never");
        std::env::set_var("GREPPY_RELEASE_API", "http://127.0.0.1:9/never");
        let current = env!("CARGO_PKG_VERSION").to_string();
        assert_eq!(run(Some(format!("v{current}")), false), 0);
        assert_eq!(run(Some(current), true), 0);
        assert_eq!(run(None, false), 69);
    }
}
