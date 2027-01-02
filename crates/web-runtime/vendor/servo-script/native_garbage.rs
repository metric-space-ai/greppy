//! Collects garbage whose memory the JavaScript engine does not count.
//!
//! The engine starts its collector by what JavaScript objects weigh. The source
//! of a `new Function(…)`, the nodes of a page or the bytes of an answer are
//! allocated beside them: the check for bots of one large provider makes a
//! function with a megabyte of blanks every second, and its page grew by 12 MB
//! a second for as long as it was open, behind other tabs, too.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// What may be added before it is worth a look by the collector.
const ALLOWANCE: usize = 48 << 20;
/// Where collecting frees next to nothing the page needs what it has. It is
/// asked more and more rarely then, but it is asked.
const LARGEST_ALLOWANCE: usize = 384 << 20;
const PAUSE: Duration = Duration::from_secs(1);

/// Each site has a thread and a collector of its own, and all of them see the
/// same growth. They take turns, so that one that frees it spares the others.
static LAST_COLLECTION: Mutex<Option<Instant>> = Mutex::new(None);

pub(crate) struct NativeGarbage {
    next_look: Instant,
    /// The least in use since the last collection.
    floor: usize,
    allowance: usize,
}

impl NativeGarbage {
    pub(crate) fn new() -> Self {
        Self {
            next_look: Instant::now() + PAUSE,
            floor: in_use(),
            allowance: ALLOWANCE,
        }
    }

    /// To be called between two tasks; `collect` runs the collector.
    pub(crate) fn look(&mut self, collect: impl FnOnce()) {
        let now = Instant::now();
        if now < self.next_look {
            return;
        }
        self.next_look = now + PAUSE;
        let before = in_use();
        if !self.is_due(before) {
            return;
        }
        {
            let mut last = LAST_COLLECTION.lock().unwrap_or_else(|error| error.into_inner());
            if last.is_some_and(|last| now < last + PAUSE) {
                return;
            }
            *last = Some(now);
        }
        collect();
        let after = in_use();
        if self.collected(before, after) {
            give_back();
        }
        self.next_look = Instant::now() + PAUSE;
    }

    fn is_due(&mut self, used: usize) -> bool {
        self.floor = self.floor.min(used);
        used - self.floor >= self.allowance
    }

    /// Whether it was worth it.
    fn collected(&mut self, before: usize, after: usize) -> bool {
        let grown = before - self.floor;
        let worth = before.saturating_sub(after) >= grown / 4;
        self.floor = after;
        self.allowance = if worth {
            ALLOWANCE
        } else {
            (self.allowance * 2).min(LARGEST_ALLOWANCE)
        };
        worth
    }
}

/// Declared first in a thread it is dropped last, after all the thread had.
pub(crate) struct GiveBackAtTheEnd;

impl Drop for GiveBackAtTheEnd {
    fn drop(&mut self) {
        give_back();
    }
}

/// What `malloc` has handed out and not got back, in the whole process.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn in_use() -> usize {
    // SAFETY: mallinfo takes no arguments and only reads the allocator's books.
    // mallinfo2 is missing before glibc 2.33; the fields here wrap at 4 GB,
    // far above what a page process is allowed.
    let info = unsafe { libc::mallinfo() };
    info.uordblks as u32 as usize + info.hblkhd as u32 as usize
}

#[cfg(target_os = "macos")]
fn in_use() -> usize {
    #[repr(C)]
    #[derive(Default)]
    struct Statistics {
        blocks_in_use: std::ffi::c_uint,
        size_in_use: usize,
        max_size_in_use: usize,
        size_allocated: usize,
    }
    unsafe extern "C" {
        fn malloc_zone_statistics(zone: *mut std::ffi::c_void, stats: *mut Statistics);
    }
    let mut stats = Statistics::default();
    // SAFETY: a null zone asks for the sum of all zones; the struct is the
    // `malloc_statistics_t` of <malloc/malloc.h>.
    unsafe { malloc_zone_statistics(std::ptr::null_mut(), &mut stats) };
    stats.size_in_use
}

#[cfg(not(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos")))]
fn in_use() -> usize {
    0
}

/// Returns what was freed to the system; the allocator keeps it otherwise.
pub(crate) fn give_back() {
    // SAFETY: malloc_trim returns freed pages to the system and touches no
    // memory that is handed out.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(floor: usize) -> NativeGarbage {
        NativeGarbage { next_look: Instant::now(), floor, allowance: ALLOWANCE }
    }

    #[test]
    fn growth_is_collected_and_a_page_that_needs_it_is_asked_less() {
        let mb = 1 << 20;
        let mut garbage = at(100 * mb);
        assert!(!garbage.is_due(140 * mb));
        assert!(garbage.is_due(150 * mb));
        assert!(garbage.collected(150 * mb, 101 * mb));
        assert_eq!(garbage.allowance, ALLOWANCE);
        assert!(garbage.is_due(160 * mb));
        assert!(!garbage.collected(160 * mb, 158 * mb));
        assert!(!garbage.is_due(250 * mb));
        assert!(garbage.is_due(260 * mb));
        for _ in 0..9 {
            garbage.collected(260 * mb, 260 * mb);
        }
        assert_eq!(garbage.allowance, LARGEST_ALLOWANCE);
    }

    #[test]
    fn what_was_freed_meanwhile_lowers_the_floor() {
        let mb = 1 << 20;
        let mut garbage = at(300 * mb);
        assert!(!garbage.is_due(90 * mb));
        assert!(garbage.is_due(140 * mb));
    }

    #[test]
    fn the_allocator_is_asked() {
        let before = in_use();
        let block = vec![1u8; 64 << 20];
        let with = in_use();
        assert!(with >= before + (32 << 20), "{before} {with} {}", block.len());
    }
}
