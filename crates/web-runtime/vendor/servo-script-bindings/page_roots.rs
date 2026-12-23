/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Garbage collection roots held by reference-counted native values.
//!
//! A callback or promise is counted by Rust and keeps its JavaScript object
//! alive with a root. An event listener makes that a ring: the root keeps the
//! page alive, the page keeps the listener, the listener keeps the root. Such
//! a page was never freed. So once a page is closed its roots become weak:
//! whoever still traces the object keeps it, and if nobody does it goes.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{CStr, c_void};
use std::ptr;

use js::context::JSContext;
use js::glue::UncheckedUnwrapObject;
use js::jsapi::{
    GetNonCCWObjectGlobal, Heap, JS_AddWeakPointerZonesCallback, JS_UpdateWeakPointerAfterGC,
    JSObject, JSTracer, RemoveRawValueRoot,
};
use js::jsval::{JSVal, ObjectValue, UndefinedValue};
use js::rust::Runtime;
use js::rust::wrappers2::AddRawValueRoot;

struct Root {
    /// The same object once more, as the native value uses it.
    object: *const Heap<*mut JSObject>,
    weak: bool,
}

thread_local! {
    static ROOTS: RefCell<HashMap<*const Heap<JSVal>, Root>> = RefCell::default();
    static REGISTERED: Cell<bool> = const { Cell::new(false) };
}

/// Root `value` until [`remove`], or weakly once its page is closed.
///
/// # Safety
/// `value` and `object` must hold the same object and stay where they are
/// until `remove(value)`.
pub unsafe fn add(
    cx: &JSContext,
    value: &Heap<JSVal>,
    object: &Heap<*mut JSObject>,
    name: &'static CStr,
) {
    unsafe {
        assert!(AddRawValueRoot(cx, value.get_unsafe(), name.as_ptr()));
    }
    ROOTS.with_borrow_mut(|roots| {
        roots.insert(
            value,
            Root {
                object,
                weak: false,
            },
        );
    });
}

/// Undo [`add`].
pub fn remove(value: &Heap<JSVal>) {
    // While a thread ends its table may be gone before the last native value.
    let root = ROOTS.try_with(|roots| roots.borrow_mut().remove(&ptr::from_ref(value)));
    if matches!(root, Ok(Some(Root { weak: true, .. }))) {
        return;
    }
    if let Some(cx) = Runtime::get() {
        unsafe { RemoveRawValueRoot(cx.as_ptr(), value.get_unsafe()) };
    }
}

/// Make the roots of every object of the closed page `global` weak.
pub fn weaken_roots_of(cx: &JSContext, global: *mut JSObject) {
    if !REGISTERED.replace(true) {
        unsafe {
            assert!(JS_AddWeakPointerZonesCallback(
                cx.raw_cx_no_gc(),
                Some(update_weak_roots),
                ptr::null_mut(),
            ));
        }
    }
    ROOTS.with_borrow_mut(|roots| {
        for (value, root) in roots.iter_mut().filter(|(_, root)| !root.weak) {
            unsafe {
                let object = UncheckedUnwrapObject((*root.object).get(), true);
                if object.is_null() || GetNonCCWObjectGlobal(object) != global {
                    continue;
                }
                RemoveRawValueRoot(cx.raw_cx_no_gc(), (**value).get_unsafe());
            }
            root.weak = true;
        }
    });
}

/// Called by the collector once it knows what is alive: follow the objects
/// that moved, and forget those that are about to be freed.
unsafe extern "C" fn update_weak_roots(tracer: *mut JSTracer, _: *mut c_void) {
    ROOTS.with_borrow(|roots| {
        for (value, root) in roots.iter().filter(|(_, root)| root.weak) {
            unsafe {
                let object = root.object.cast_mut();
                if (*object).get_unsafe().read().is_null() {
                    continue;
                }
                JS_UpdateWeakPointerAfterGC(tracer, object);
                let object = (*object).get_unsafe().read();
                // No barrier: the collector itself is asking.
                (**value).get_unsafe().write(if object.is_null() {
                    UndefinedValue()
                } else {
                    ObjectValue(object)
                });
            }
        }
    });
}
