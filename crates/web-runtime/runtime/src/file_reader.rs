//! Reads the text of a PDF or an office file in a process of its own. Such a
//! file comes from anywhere, and what reading it takes shows only on the way:
//! a few kilobytes can ask for gigabytes, or end the process that reads them.
//! That process is then this one, and never the one with the open pages.

use crate::files::Shown;
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

pub const ROLE: &str = "reader";
const NAME: &str = "GREPPY_WEB_FILE_NAME";
const PARENT: &str = "GREPPY_WEB_FILE_PARENT";
/// The reader itself stops earlier and hands over the pages it has.
const READING_TIME: Duration = Duration::from_secs(45);
const READING_PROCESSOR_SECONDS: u64 = 30;
/// Address space beyond what the program has when it starts: half of the memory
/// that is free, so that the open pages keep theirs.
#[cfg(target_os = "linux")]
fn reading_memory(free: Option<u64>) -> u64 {
    const MIB: u64 = 1024 * 1024;
    free.map_or(1024 * MIB, |free| (free / 2).clamp(256 * MIB, 1024 * MIB))
}
const ANSWER_BYTES: u64 = 16 * 1024 * 1024;

/// The reader: the file is its input, the text its output.
pub fn run() -> io::Result<()> {
    set_limits();
    #[cfg(target_os = "linux")]
    {
        // Nobody waits for the text any more once the browser is gone.
        unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
        let parent = std::env::var(PARENT).ok();
        if parent.is_some_and(|parent| parent != std::os::unix::process::parent_id().to_string()) {
            return Err(io::Error::other("the browser is gone"));
        }
    }
    crate::supervisor::apply_worker_sandbox(
        &std::env::current_exe()?,
        &std::env::temp_dir(),
        None,
    )?;
    let mut bytes = Vec::new();
    io::stdin().lock().read_to_end(&mut bytes)?;
    let name = std::env::var(NAME).unwrap_or_default();
    let shown = crate::files::shown(&name, &bytes);
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &shown)?;
    out.flush()?;
    // A thread that still reads does not hold this up.
    std::process::exit(0);
}

fn set_limits() {
    let limit = |what, most: u64| {
        let most = libc::rlimit {
            rlim_cur: most as libc::rlim_t,
            rlim_max: most as libc::rlim_t,
        };
        // Without this limit the time still is one.
        let _ = unsafe { libc::setrlimit(what, &most) };
    };
    limit(libc::RLIMIT_CORE, 0);
    limit(libc::RLIMIT_CPU, READING_PROCESSOR_SECONDS);
    #[cfg(target_os = "linux")]
    {
        // Should memory run out all the same, this process is the one to go.
        let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
        let own = std::fs::read_to_string("/proc/self/statm")
            .ok()
            .and_then(|text| text.split(' ').next()?.parse::<u64>().ok());
        if let Some(pages) = own {
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
            let memory = reading_memory(crate::limits::free_ram_bytes());
            limit(libc::RLIMIT_AS, pages * page + memory);
        }
    }
}

/// What a reader sees of the file, for `patience` at most.
pub(crate) fn read(name: &str, file: std::fs::File, patience: Duration) -> io::Result<Shown> {
    // The only place where the reader could write.
    let temp = crate::supervisor::OwnedTempDir::for_content_worker()?;
    let size = crate::files::readable_size(file.metadata()?.len() as usize);
    let unread = |why: &str| Shown {
        note: format!("File {name}, {size}. {why} Its text cannot be shown."),
        pages: Vec::new(),
        headings: Vec::new(),
    };
    let mut child = crate::fork_exec_window::exclusive(|| {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(["--internal-role", ROLE])
            .env_clear()
            .env(NAME, name.replace('\0', ""))
            .env(PARENT, std::process::id().to_string())
            .env("TMPDIR", &temp.path)
            .stdin(Stdio::from(file))
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let image = crate::worker::apply_same_image_reexec(&mut command)?;
        let child = command.spawn();
        drop(image);
        child
    })?;
    let answer = child.stdout.take();
    let (send, receive) = mpsc::channel();
    let listening = std::thread::Builder::new()
        .name("web-file-reader".into())
        .spawn(move || {
            let mut text = Vec::new();
            let read = answer.map(|answer| answer.take(ANSWER_BYTES).read_to_end(&mut text));
            let _ = send.send(read.is_some_and(|read| read.is_ok()).then_some(text));
        });
    let answer = match &listening {
        Ok(_) => receive.recv_timeout(patience.min(READING_TIME)),
        Err(_) => Err(mpsc::RecvTimeoutError::Disconnected),
    };
    // Also after an answer: nothing of the reader is left.
    let _ = child.kill();
    let _ = child.wait();
    Ok(match answer {
        Ok(text) => text
            .and_then(|text| serde_json::from_slice(&text).ok())
            .unwrap_or_else(|| {
                unread("It is damaged, or it takes far more memory than its size suggests.")
            }),
        Err(_) => unread("Reading it took too long."),
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #[test]
    fn a_full_machine_gives_the_reader_less() {
        let given = |mib: u64| super::reading_memory(Some(mib << 20)) >> 20;
        assert_eq!([given(8000), given(1200), given(100)], [1024, 600, 256]);
        assert_eq!(super::reading_memory(None) >> 20, 1024);
    }
}
