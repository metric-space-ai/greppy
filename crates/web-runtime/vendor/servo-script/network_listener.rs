/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use content_security_policy::Violation;
use js::context::JSContext;
use net_traits::request::RequestId;
use net_traits::{
    BoxedFetchCallback, FetchMetadata, FetchResponseMsg, NetworkError, ResourceFetchTiming,
    ResourceTimingType,
};
use servo_url::ServoUrl;

use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::DomRoot;
use crate::dom::globalscope::GlobalScope;
use crate::dom::performance::performanceentry::PerformanceEntry;
use crate::dom::performance::performanceresourcetiming::{
    InitiatorType, PerformanceResourceTiming,
};
use crate::fetch::FetchCanceller;
use crate::task_source::SendableTaskSource;

pub(crate) trait ResourceTimingListener {
    fn resource_timing_information(&self) -> (InitiatorType, ServoUrl);
    fn resource_timing_global(&self) -> DomRoot<GlobalScope>;
}

pub(crate) fn submit_timing<T: ResourceTimingListener>(
    cx: &mut JSContext,
    listener: &T,
    result: &Result<(), NetworkError>,
    resource_timing: &ResourceFetchTiming,
) {
    // https://www.w3.org/TR/resource-timing/#resources-included-in-the-performanceresourcetiming-interface
    // If a resource fetch is aborted because it failed a fetch precondition
    // (e.g. mixed content, CORS restriction, CSP policy, etc), then this resource
    // will not be included as a PerformanceResourceTiming object in
    // the Performance Timeline.
    if let Err(error) = &result &&
        error.is_permanent_failure()
    {
        return;
    }

    // Resource timings should only be submitted for the initial preload request,
    // not for the request that consumes the preload: https://github.com/whatwg/html/issues/12047
    if resource_timing.preloaded {
        return;
    }
    // TODO Resources for which the fetch was initiated, but was later aborted
    // (e.g. due to a network error) MAY be included as PerformanceResourceTiming
    // objects in the Performance Timeline and MUST contain initialized attribute
    // values for processed substeps of the processing model.
    if resource_timing.timing_type != ResourceTimingType::Resource &&
        resource_timing.timing_type != ResourceTimingType::Error
    {
        warn!(
            "Submitting non-resource ({:?}) timing as resource",
            resource_timing.timing_type
        );
        return;
    }

    let (initiator_type, url) = listener.resource_timing_information();
    if initiator_type == InitiatorType::Other {
        warn!("Ignoring InitiatorType::Other resource {:?}", url);
        return;
    }

    submit_timing_data(
        cx,
        &listener.resource_timing_global(),
        url,
        initiator_type,
        resource_timing,
    );
}

pub(crate) fn submit_timing_data(
    cx: &mut JSContext,
    global: &GlobalScope,
    url: ServoUrl,
    initiator_type: InitiatorType,
    resource_timing: &ResourceFetchTiming,
) {
    let performance_entry =
        PerformanceResourceTiming::new(cx, global, url, initiator_type, resource_timing);
    global
        .performance(cx)
        .queue_entry(performance_entry.upcast::<PerformanceEntry>());
}

pub(crate) trait FetchResponseListener: Send + 'static {
    /// A gating mechanism that runs before invoking the listener methods on the target
    /// thread. If the `should_invoke` method returns false, the listener does not receive
    /// the notification.
    fn should_invoke(&self) -> bool {
        true
    }

    fn process_request_body(&mut self, request_id: RequestId);
    fn process_response(
        &mut self,
        cx: &mut JSContext,
        request_id: RequestId,
        metadata: Result<FetchMetadata, NetworkError>,
    );
    fn process_response_chunk(&mut self, cx: &mut JSContext, request_id: RequestId, chunk: Vec<u8>);
    fn process_response_eof(
        self,
        cx: &mut JSContext,
        request_id: RequestId,
        response: Result<(), NetworkError>,
        timing: ResourceFetchTiming,
    );
    fn process_csp_violations(
        &mut self,
        cx: &mut js::context::JSContext,
        request_id: RequestId,
        violations: Vec<Violation>,
    );

    fn process_content_length(&mut self, _request_id: RequestId, _size: usize) {}
}

/// An off-thread sink for async network event tasks. All such events are forwarded to
/// a target thread, where they are invoked on the provided context object.
pub(crate) struct NetworkListener<Listener: FetchResponseListener> {
    pub(crate) context: Arc<Mutex<Option<Listener>>>,
    pub(crate) task_source: SendableTaskSource,
}

impl<Listener: FetchResponseListener> NetworkListener<Listener> {
    pub(crate) fn new(context: Listener, task_source: SendableTaskSource) -> Self {
        Self {
            context: Arc::new(Mutex::new(Some(context))),
            task_source,
        }
    }

    pub(crate) fn notify(&mut self, message: FetchResponseMsg) {
        let context = self.context.clone();
        self.task_source
            .queue(task!(network_listener_response: move |cx| {
                let mut context = context.lock().unwrap();
                let Some(fetch_listener) = &mut *context else {
                    return;
                };

                if !fetch_listener.should_invoke() {
                    return;
                }

                match message {
                    FetchResponseMsg::ProcessRequestBody(request_id) => {
                        fetch_listener.process_request_body(request_id)
                    },
                    FetchResponseMsg::ProcessResponse(request_id, meta) => {
                        fetch_listener.process_response(cx, request_id, meta)
                    },
                    FetchResponseMsg::ProcessResponseChunk(request_id, data) => {
                        fetch_listener.process_response_chunk(cx, request_id, data.0)
                    },
                    FetchResponseMsg::ProcessResponseEOF(request_id, result, timing) => {
                        if let Some(fetch_listener) = context.take() {
                            fetch_listener.process_response_eof(cx, request_id, result, timing);
                        };
                    },
                    FetchResponseMsg::ProcessCspViolations(request_id, violations) => {
                        fetch_listener.process_csp_violations(cx, request_id, violations)
                    },
                    FetchResponseMsg::ProcessContentLength(request_id, size) => { fetch_listener.process_content_length(request_id, size) },
                }
            }));
    }

    /// Like [`Self::into_callback`]; the request ends with the page, too.
    pub(crate) fn into_callback_of_page(self, canceller: FetchCanceller) -> BoxedFetchCallback {
        let ends = WhileOpen::new(&self.task_source, CancelOnDrop(canceller));
        let mut callback = self.into_callback();
        Box::new(move |response_msg| {
            if matches!(response_msg, FetchResponseMsg::ProcessResponseEOF(..)) {
                ends.with(|request| request.0.ignore());
            }
            callback(response_msg);
        })
    }

    /// The callback lets go of the listener when the page is closed.
    pub(crate) fn into_callback(self) -> BoxedFetchCallback {
        // Others hold the context, too: the signal that can abort a fetch does.
        let task_source = self.task_source.clone();
        release_when_closed(&task_source, &self.context);
        let listener = WhileOpen::new(&task_source, self);
        Box::new(move |response_msg| {
            listener.with(|listener| listener.notify(response_msg));
        })
    }
}

struct CancelOnDrop(FetchCanceller);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// What a callback on another thread needs of a page. It roots that page, which
/// may be closed while the callback waits for an answer that never comes, so it
/// is dropped when the page is closed: see [`release_ended_listeners`].
pub(crate) struct WhileOpen<T>(Arc<Mutex<Option<T>>>);

impl<T: Send + 'static> WhileOpen<T> {
    pub(crate) fn new(task_source: &SendableTaskSource, value: T) -> Self {
        let value = Arc::new(Mutex::new(Some(value)));
        release_when_closed(task_source, &value);
        Self(value)
    }

    pub(crate) fn with(&self, action: impl FnOnce(&mut T)) {
        if let Some(value) = &mut *self.0.lock().unwrap() {
            action(value);
        }
    }
}

impl<T> Clone for WhileOpen<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> std::fmt::Debug for WhileOpen<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("WhileOpen")
    }
}

fn release_when_closed<T: Send + 'static>(
    task_source: &SendableTaskSource,
    value: &Arc<Mutex<Option<T>>>,
) {
    let value: Weak<dyn Releasable> = Arc::downgrade(value) as _;
    LISTENERS
        .lock()
        .unwrap()
        .add(task_source.canceller.closed.clone(), value);
}

trait Releasable: Send + Sync {
    /// Whether nothing was using it just then.
    fn release(&self) -> bool;
}

impl<T: Send> Releasable for Mutex<Option<T>> {
    fn release(&self) -> bool {
        let Ok(mut value) = self.try_lock() else {
            return false;
        };
        let value = value.take();
        // Dropped after the lock: it may own anything.
        drop(value);
        true
    }
}

struct Listeners {
    waiting: Vec<(Arc<AtomicBool>, Weak<dyn Releasable>)>,
    /// How many there may be before those that are done are removed.
    limit: usize,
}

const FEWEST_LISTENERS: usize = 64;

static LISTENERS: Mutex<Listeners> = Mutex::new(Listeners {
    waiting: Vec::new(),
    limit: FEWEST_LISTENERS,
});

impl Listeners {
    fn add(&mut self, ended: Arc<AtomicBool>, listener: Weak<dyn Releasable>) {
        if self.waiting.len() >= self.limit {
            self.waiting
                .retain(|(_, listener)| listener.strong_count() > 0);
            self.limit = (self.waiting.len() * 2).max(FEWEST_LISTENERS);
        }
        self.waiting.push((ended, listener));
    }
}

/// To be called when a page is closed or a worker has ended: what its requests
/// still bring is dropped anyway.
pub(crate) fn release_ended_listeners() {
    let ended: Vec<_> = LISTENERS
        .lock()
        .unwrap()
        .waiting
        .extract_if(.., |(ended, _)| ended.load(Ordering::SeqCst))
        .collect();
    for (ended, listener) in ended {
        if listener.upgrade().is_some_and(|listener| !listener.release()) {
            LISTENERS.lock().unwrap().add(ended, listener);
        }
    }
}
