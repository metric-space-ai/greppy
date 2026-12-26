/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Ends a script that never comes to its end.
//!
//! Nothing else in the page can run while such a script does, not even leaving
//! the page, and it keeps a processor busy for as long as the browser lives.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock, Weak};
use std::time::{Duration, Instant};

use js::rust::ThreadSafeJSContext;

/// Processor time that one event of a page may take.
const LIMIT: Duration = Duration::from_secs(30);
const LOOK_EVERY: Duration = Duration::from_secs(5);

struct Step {
    /// When the event began that runs now, or 0.
    began_ms: AtomicU64,
    js_context: ThreadSafeJSContext,
}

static STEPS: Mutex<Vec<Weak<Step>>> = Mutex::new(Vec::new());

fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// Processor time of this thread: waiting for an answer or for a busy
/// processor is not the fault of a script.
#[cfg(unix)]
#[expect(unsafe_code)]
fn used_by_this_thread() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the pointer is valid for the length of the call.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

#[cfg(not(unix))]
fn used_by_this_thread() -> Duration {
    Duration::from_millis(now_ms())
}

/// The limit of one script thread.
pub(crate) struct ScriptTimeLimit {
    step: Arc<Step>,
    /// The event that was running when somebody first looked, and the processor
    /// time used until then. Asking for that time at each event would be costly.
    first_look: Cell<(u64, Duration)>,
}

impl ScriptTimeLimit {
    pub(crate) fn new(js_context: ThreadSafeJSContext) -> Self {
        let step = Arc::new(Step {
            began_ms: AtomicU64::new(0),
            js_context,
        });
        if let Ok(mut steps) = STEPS.lock() {
            steps.retain(|step| step.strong_count() > 0);
            steps.push(Arc::downgrade(&step));
        }
        static WATCH: Once = Once::new();
        WATCH.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("ScriptTimeLimit".to_owned())
                .stack_size(256 * 1024)
                .spawn(watch);
        });
        Self {
            step,
            first_look: Cell::new((0, Duration::ZERO)),
        }
    }

    /// An event begins, possibly within another one, whose time goes on.
    pub(crate) fn begin(&self) -> bool {
        let is_outermost = self.step.began_ms.load(Ordering::Relaxed) == 0;
        if is_outermost {
            self.step.began_ms.store(now_ms(), Ordering::Relaxed);
        }
        is_outermost
    }

    pub(crate) fn end(&self, is_outermost: bool) {
        if is_outermost {
            self.step.began_ms.store(0, Ordering::Relaxed);
        }
    }

    pub(crate) fn is_reached(&self) -> bool {
        let began = self.step.began_ms.load(Ordering::Relaxed);
        if began == 0 {
            return false;
        }
        let used = used_by_this_thread();
        let (looked_at, used_before) = self.first_look.get();
        if looked_at != began {
            self.first_look.set((began, used));
            return false;
        }
        used.saturating_sub(used_before) > LIMIT
    }
}

/// Has the scripts that run for long asked; they look at the time themselves.
fn watch() {
    loop {
        std::thread::sleep(LOOK_EVERY);
        let steps: Vec<Arc<Step>> = match STEPS.lock() {
            Ok(steps) => steps.iter().filter_map(Weak::upgrade).collect(),
            Err(_) => return,
        };
        for step in steps {
            let began = step.began_ms.load(Ordering::Relaxed);
            if began != 0 && Duration::from_millis(now_ms().saturating_sub(began)) > LOOK_EVERY {
                step.js_context.request_interrupt_callback();
            }
        }
    }
}
