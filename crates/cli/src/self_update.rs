//! `greppy update`: move this installation to the newest (or a named) release.
//!
//! The work is the public installer's: it resolves the platform asset, verifies the release's
//! SHA256SUMS and switches the command link. `update` only decides the target tag, skips the
//! download when this binary already is that release, and keeps the user's agent setup as it is
//! (`--no-agents`). A binary from a system package (.deb/.rpm/.pkg) is updated through the
//! package manager (`--system`, the installer asks for sudo). The single static Linux file
//! replaces itself and needs no other program for that.

use std::io::{Read, Seek, SeekFrom, Write};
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
tag="${GREPPY_UPDATE_TAG:-}"
if [ -z "$tag" ]; then
  tag=$(curl -fsSL "$GREPPY_UPDATE_API" | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1)
  [ -n "$tag" ] || { echo "greppy update: could not determine the latest release" >&2; exit 69; }
fi
if [ "$tag" = "v$GREPPY_UPDATE_CURRENT" ]; then
  echo "greppy $GREPPY_UPDATE_CURRENT is the latest release; nothing to update."
  exit 0
fi
echo "greppy update: $GREPPY_UPDATE_CURRENT -> $tag"
if [ -n "${GREPPY_UPDATE_SYSTEM:-}" ]; then
  curl -fsSL "$GREPPY_UPDATE_INSTALLER" | sh -s -- --yes --no-agents --system --version "$tag"
else
  curl -fsSL "$GREPPY_UPDATE_INSTALLER" | sh -s -- --yes --no-agents --version "$tag"
fi
"#
}

pub(crate) fn run(version: Option<String>) -> i32 {
    let exe = std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .unwrap_or_default();
    let user = is_user_install(&exe, versions_dir().as_deref());
    let single_file = cfg!(all(target_os = "linux", target_feature = "crt-static"))
        && !user
        && !exe.starts_with("/usr/lib/greppy");
    let tag = version.map(|v| {
        if v.starts_with('v') {
            v
        } else {
            format!("v{v}")
        }
    });
    if single_file {
        return match replace_file(&exe, tag, env!("CARGO_PKG_VERSION")) {
            Ok(message) => {
                println!("{message}");
                0
            }
            Err(error) => {
                eprintln!("greppy update: {error}; {} is unchanged", exe.display());
                69
            }
        };
    }
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(update_script())
        .env("GREPPY_UPDATE_CURRENT", env!("CARGO_PKG_VERSION"))
        .env("GREPPY_UPDATE_TAG", tag.unwrap_or_default())
        .env(
            "GREPPY_UPDATE_INSTALLER",
            std::env::var("GREPPY_INSTALL_URL").unwrap_or_else(|_| INSTALL_URL.to_string()),
        )
        .env(
            "GREPPY_UPDATE_API",
            std::env::var("GREPPY_RELEASE_API").unwrap_or_else(|_| LATEST_RELEASE_API.to_string()),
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

/// Put the release `tag`, or the latest one, in the place of `exe`.
fn replace_file(exe: &Path, tag: Option<String>, current: &str) -> Result<String, String> {
    let setting = |name: &str, default: &str| std::env::var(name).unwrap_or(default.to_owned());
    let tag = match tag {
        Some(tag) => tag,
        None => {
            let answer =
                greppy_agent::download_text(&setting("GREPPY_RELEASE_API", LATEST_RELEASE_API))?;
            serde_json::from_str::<serde_json::Value>(&answer)
                .ok()
                .and_then(|release| release["tag_name"].as_str().map(str::to_owned))
                .ok_or("could not determine the latest release")?
        }
    };
    if tag.trim_start_matches('v') == current {
        return Ok(format!(
            "greppy {current} is the latest release; nothing to update."
        ));
    }
    println!("greppy update: {current} -> {tag}");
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
    let mut program = tempfile::Builder::new()
        .prefix(".greppy-update-")
        .tempfile_in(folder)
        .map_err(here)?;
    unpack_program(flate2::read::GzDecoder::new(archive), &mut program)
        .map_err(|error| format!("{SINGLE_FILE}: {error}"))?;
    let rights = std::fs::metadata(exe).map_err(here)?.permissions();
    program.as_file().set_permissions(rights).map_err(here)?;
    // Closed first: Linux does not start a file that is open for writing.
    let program = program.into_temp_path();
    let version = Command::new(&program)
        .arg("--version")
        .output()
        .map_err(|error| format!("the new program does not start: {error}"))?;
    if !version.status.success() {
        return Err("the new program does not start".into());
    }
    program.persist(exe).map_err(|error| here(error.error))?;
    Ok(format!(
        "{} is now {}",
        exe.display(),
        String::from_utf8_lossy(&version.stdout).trim()
    ))
}

/// Copy the file called `greppy` out of a tar archive.
fn unpack_program(mut archive: impl Read, to: &mut impl Write) -> std::io::Result<()> {
    let broken = || std::io::Error::other("not a greppy archive");
    let text = |field: &[u8]| {
        let end = field
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(field.len());
        String::from_utf8_lossy(&field[..end]).trim().to_owned()
    };
    loop {
        let mut header = [0u8; 512];
        archive.read_exact(&mut header).map_err(|_| broken())?;
        if header.iter().all(|byte| *byte == 0) {
            return Err(broken());
        }
        let size = u64::from_str_radix(&text(&header[124..136]), 8).map_err(|_| broken())?;
        let name = text(&header[..100]);
        let regular = matches!(header[156], b'0' | 0);
        if regular && name.rsplit('/').next() == Some("greppy") {
            return if std::io::copy(&mut archive.take(size), to)? == size {
                Ok(())
            } else {
                Err(broken())
            };
        }
        let padded = size.div_ceil(512) * 512;
        std::io::copy(&mut archive.by_ref().take(padded), &mut std::io::sink())?;
    }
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
        let packed = Command::new("tar")
            .args(["--format=ustar", "-czf"])
            .arg(release.join(SINGLE_FILE))
            .arg("-C")
            .arg(root.path())
            .args(["greppy-9.9.9/LICENSE", "greppy-9.9.9/greppy"])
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
        let update = |tag: &str| replace_file(&exe, Some(tag.into()), "1.0.0");

        list(&"1".repeat(64));
        let error = update("v9.9.9").unwrap_err();
        assert!(error.contains("wrong checksum"), "{error}");
        assert!(update("v9.9.8").unwrap_err().contains("404"));
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");

        list(&sum);
        let done = update("v9.9.9").unwrap();
        assert!(done.ends_with("is now greppy 9.9.9"), "{done}");
        let mode = std::fs::metadata(&exe).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        assert!(replace_file(&exe, Some("v1.0.0".into()), "1.0.0")
            .unwrap()
            .contains("nothing to update"));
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
        let out = Command::new("sh")
            .arg("-c")
            .arg(update_script())
            .env("GREPPY_UPDATE_CURRENT", "9.9.9")
            .env("GREPPY_UPDATE_TAG", "v9.9.9")
            .env("GREPPY_UPDATE_INSTALLER", "http://127.0.0.1:9/never")
            .env("GREPPY_UPDATE_API", "http://127.0.0.1:9/never")
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("nothing to update"));
    }
}
