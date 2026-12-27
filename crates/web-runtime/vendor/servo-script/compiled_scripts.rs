/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Keeps what the parser made of large scripts.
//!
//! The pages of a site share their scripts, and going from one to the next stays
//! in the same thread. Reading a script again took a third of the time of a page.
//! SpiderMonkey does not allow to share this between threads.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;

use js::context::JSContext;
use js::jsapi::{JSScript, StencilRelease};
use js::rust::CompileOptionsWrapper;
use js::rust::transform_str_to_source_text;
use js::rust::wrappers2::{Compile1, CompileGlobalScriptToStencil, InstantiateGlobalStencil};

/// Smaller scripts are read faster than they are looked up and kept.
const SMALLEST: usize = 16 * 1024;
/// How much source the kept scripts may have. The parsed form holds on to it.
const MOST: usize = 12 * 1024 * 1024;

struct Compiled {
    key: u64,
    length: usize,
    stencil: *mut js::jsapi::Stencil,
}

impl Drop for Compiled {
    #[expect(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: the pointer is not null, and this owns one reference to it.
        unsafe { StencilRelease(self.stencil) };
    }
}

#[derive(Default)]
struct Kept {
    scripts: VecDeque<Compiled>,
    hasher: RandomState,
}

thread_local!(static KEPT: RefCell<Kept> = RefCell::default());

/// To call before the runtime of this thread ends.
pub(crate) fn forget_all() {
    KEPT.with_borrow_mut(|kept| kept.scripts.clear());
}

/// Compile a classic script. `described_by` is all that `options` were made of.
/// Null means that an exception is pending.
#[expect(unsafe_code)]
pub(crate) fn compile(
    cx: &mut JSContext,
    source: &str,
    options: &CompileOptionsWrapper,
    described_by: impl std::hash::Hash,
) -> *mut JSScript {
    if source.len() < SMALLEST {
        let mut text = transform_str_to_source_text(source);
        return unsafe { Compile1(cx, options.ptr, &mut text) };
    }
    let known = KEPT.with_borrow_mut(|kept| {
        let key = kept.hasher.hash_one((source, described_by));
        let at = kept
            .scripts
            .iter()
            .position(|script| script.key == key && script.length == source.len());
        // The one used last is dropped last.
        if let Some(script) = at.and_then(|at| kept.scripts.remove(at)) {
            kept.scripts.push_back(script);
            return Ok(kept.scripts.back().map(|script| script.stencil));
        }
        Err(key)
    });
    let stencil = match known {
        Ok(Some(stencil)) => stencil,
        Ok(None) => return std::ptr::null_mut(),
        Err(key) => {
            let mut text = transform_str_to_source_text(source);
            // SAFETY: both pointers are valid for the length of the call.
            let stencil =
                unsafe { CompileGlobalScriptToStencil(cx, options.ptr, &mut text) }.mRawPtr;
            if stencil.is_null() {
                return std::ptr::null_mut();
            }
            KEPT.with_borrow_mut(|kept| {
                kept.scripts.push_back(Compiled {
                    key,
                    length: source.len(),
                    stencil,
                });
                let mut total: usize = kept.scripts.iter().map(|script| script.length).sum();
                while total > MOST && kept.scripts.len() > 1 {
                    total -= kept.scripts.pop_front().map_or(0, |script| script.length);
                }
            });
            stencil
        },
    };
    let options = js::jsapi::InstantiateOptions {
        skipFilenameValidation: false,
        hideScriptFromDebugger: false,
        deferDebugMetadata: false,
        eagerDelazificationStrategy_: js::jsapi::DelazificationOption::OnDemandOnly,
    };
    // SAFETY: `KEPT` holds a reference to the stencil, and nothing in this call
    // comes back here to drop it.
    unsafe { InstantiateGlobalStencil(cx, &options, stencil, std::ptr::null_mut()) }
}
