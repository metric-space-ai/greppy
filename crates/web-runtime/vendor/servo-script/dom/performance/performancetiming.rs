/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use net_traits::ResourceFetchTiming;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_cx};
use servo_base::cross_process_instant::CrossProcessInstant;

use crate::dom::bindings::codegen::Bindings::PerformanceTimingBinding::PerformanceTimingMethods;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::document::Document;
use crate::dom::globalscope::GlobalScope;

/// <https://w3c.github.io/navigation-timing/#the-performancetiming-interface>
///
/// Whole milliseconds since the epoch, and 0 for what has not happened. Scripts
/// compare these with `Date.now()`: with times relative to the navigation, a
/// widely used measuring script counts up from minus the current time.
#[dom_struct]
pub(crate) struct PerformanceTiming {
    reflector_: Reflector,
    document: Dom<Document>,
    #[no_trace]
    navigation_start: CrossProcessInstant,
    /// The time of day then, in nanoseconds since the Unix epoch.
    navigation_start_since_unix_epoch: u64,
}

impl PerformanceTiming {
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        document: &Document,
        navigation_start: CrossProcessInstant,
        navigation_start_since_unix_epoch: u64,
    ) -> DomRoot<PerformanceTiming> {
        let timing = PerformanceTiming {
            reflector_: Reflector::new(),
            document: Dom::from_ref(document),
            navigation_start,
            navigation_start_since_unix_epoch,
        };
        reflect_dom_object_with_cx(Box::new(timing), global, cx)
    }

    fn since_epoch(&self, instant: Option<CrossProcessInstant>) -> u64 {
        instant.map_or(0, |instant| {
            let since_start = (instant - self.navigation_start).whole_nanoseconds();
            let nanoseconds = i128::from(self.navigation_start_since_unix_epoch) + since_start;
            u64::try_from(nanoseconds / 1_000_000).unwrap_or(0)
        })
    }

    fn fetched(
        &self,
        step: impl Fn(&ResourceFetchTiming) -> Option<CrossProcessInstant>,
    ) -> Option<CrossProcessInstant> {
        self.document.resource_fetch_timing().as_ref().and_then(step)
    }

    fn fetch_start(&self) -> CrossProcessInstant {
        self.fetched(|timing| timing.fetch_start)
            .unwrap_or(self.navigation_start)
    }

    /// A step that was not needed counts as done when the fetch started.
    fn fetch_step(
        &self,
        step: impl Fn(&ResourceFetchTiming) -> Option<CrossProcessInstant>,
    ) -> u64 {
        self.since_epoch(Some(
            self.fetched(step).unwrap_or_else(|| self.fetch_start()),
        ))
    }
}

impl PerformanceTimingMethods<crate::DomTypeHolder> for PerformanceTiming {
    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-navigationstart>
    fn NavigationStart(&self) -> u64 {
        self.since_epoch(Some(self.navigation_start))
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-unloadeventstart>
    fn UnloadEventStart(&self) -> u64 {
        self.since_epoch(self.document.navigation_timing().unload_event_start.get())
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-unloadeventend>
    fn UnloadEventEnd(&self) -> u64 {
        self.since_epoch(self.document.navigation_timing().unload_event_end.get())
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-redirectstart>
    fn RedirectStart(&self) -> u64 {
        self.since_epoch(self.fetched(|timing| timing.redirect_start))
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-redirectend>
    fn RedirectEnd(&self) -> u64 {
        self.since_epoch(self.fetched(|timing| timing.redirect_end))
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-fetchstart>
    fn FetchStart(&self) -> u64 {
        self.since_epoch(Some(self.fetch_start()))
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-domainlookupstart>
    fn DomainLookupStart(&self) -> u64 {
        self.fetch_step(|timing| timing.domain_lookup_start)
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-domainlookupend>
    fn DomainLookupEnd(&self) -> u64 {
        self.fetch_step(|timing| timing.domain_lookup_start)
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-connectstart>
    fn ConnectStart(&self) -> u64 {
        self.fetch_step(|timing| timing.connect_start)
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-connectend>
    fn ConnectEnd(&self) -> u64 {
        self.fetch_step(|timing| timing.connect_end)
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-secureconnectionstart>
    fn SecureConnectionStart(&self) -> u64 {
        self.since_epoch(self.fetched(|timing| timing.secure_connection_start))
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-requeststart>
    fn RequestStart(&self) -> u64 {
        self.fetch_step(|timing| timing.request_start)
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-responsestart>
    fn ResponseStart(&self) -> u64 {
        self.fetch_step(|timing| timing.response_start)
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-responseend>
    fn ResponseEnd(&self) -> u64 {
        self.since_epoch(self.fetched(|timing| timing.response_end))
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-domloading>
    fn DomLoading(&self) -> u64 {
        self.fetch_step(|timing| timing.response_start)
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-dominteractive>
    fn DomInteractive(&self) -> u64 {
        self.since_epoch(self.document.navigation_timing().dom_interactive.get())
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-domcontentloadedeventstart>
    fn DomContentLoadedEventStart(&self) -> u64 {
        self.since_epoch(self.document.navigation_timing().dom_content_loaded_event_start.get())
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-domcontentloadedeventend>
    fn DomContentLoadedEventEnd(&self) -> u64 {
        self.since_epoch(self.document.navigation_timing().dom_content_loaded_event_end.get())
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-domcomplete>
    fn DomComplete(&self) -> u64 {
        self.since_epoch(self.document.navigation_timing().dom_complete.get())
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-loadeventstart>
    fn LoadEventStart(&self) -> u64 {
        self.since_epoch(self.document.navigation_timing().load_event_start.get())
    }

    /// <https://w3c.github.io/navigation-timing/#dom-performancetiming-loadeventend>
    fn LoadEventEnd(&self) -> u64 {
        self.since_epoch(self.document.navigation_timing().load_event_end.get())
    }
}
