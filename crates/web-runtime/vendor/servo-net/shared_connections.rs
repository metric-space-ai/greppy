/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! One connection for many requests.
//!
//! The HTTP client opens a connection for each request that finds none to use.
//! Whether a server takes many requests over one connection (HTTP/2) shows only
//! once one is open, so a page that asks for a hundred files at once opened a
//! hundred connections, each with its own handshake, to use one of them. Here the
//! first request to a host goes ahead and the others wait until its connection
//! shows what the host can do.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use http::Uri;
use parking_lot::Mutex;
use tokio::sync::watch;

/// A server that takes longer than this to shake hands is not waited for.
const PATIENCE: Duration = Duration::from_secs(2);

/// More hosts than this are not kept in mind; what they can do shows again.
const MANY_HOSTS: usize = 1000;

#[derive(Clone, Default)]
pub(crate) struct SharedConnections(Arc<Mutex<HashMap<String, Host>>>);

#[derive(Default)]
struct Host {
    /// The server wants a connection for each request.
    one_each: bool,
    /// Connections that are open and take any number of requests.
    open: usize,
    opening: Option<Opening>,
}

struct Opening {
    id: u64,
    decided: watch::Sender<()>,
}

/// The request that opens the connection. When it ends without having done so,
/// the next one takes its place.
pub(crate) struct First {
    of: SharedConnections,
    host: String,
    id: u64,
}

/// An open connection that many requests can use.
pub(crate) struct Shared {
    of: SharedConnections,
    host: String,
    in_use: bool,
}

fn host_of(uri: &Uri) -> Option<String> {
    if uri.scheme_str() != Some("https") {
        return None;
    }
    let port = uri.port_u16().unwrap_or(443);
    Some(format!("{}:{port}", uri.host()?.to_ascii_lowercase()))
}

impl SharedConnections {
    /// Returns when a request to `uri` may be sent.
    pub(crate) async fn turn(&self, uri: &Uri) -> Option<First> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let host = host_of(uri)?;
        let patience = tokio::time::Instant::now() + PATIENCE;
        loop {
            let mut decided = {
                let mut hosts = self.0.lock();
                let known = hosts.entry(host.clone()).or_default();
                if known.one_each || known.open > 0 {
                    return None;
                }
                let Some(opening) = &known.opening else {
                    let id = NEXT.fetch_add(1, Ordering::Relaxed);
                    let decided = watch::Sender::new(());
                    known.opening = Some(Opening { id, decided });
                    drop(hosts);
                    return Some(First {
                        of: self.clone(),
                        host,
                        id,
                    });
                };
                opening.decided.subscribe()
            };
            match tokio::time::timeout_at(patience, decided.changed()).await {
                // The first one failed or was given up; somebody else has to go ahead.
                Ok(Err(_)) => continue,
                Ok(Ok(())) | Err(_) => return None,
            }
        }
    }

    /// The connection to `uri` is open, or could not be opened.
    pub(crate) fn opened(&self, uri: &Uri, shared: Option<bool>) -> Option<Shared> {
        let host = host_of(uri)?;
        let mut hosts = self.0.lock();
        let known = hosts.entry(host.clone()).or_default();
        if shared == Some(true) {
            known.open += 1;
            drop(hosts);
            return Some(Shared {
                of: self.clone(),
                host,
                in_use: false,
            });
        }
        if shared == Some(false) {
            known.one_each = true;
            known.decide();
        } else {
            known.opening = None;
        }
        if hosts.len() > MANY_HOSTS {
            hosts.retain(|_, host| host.open > 0 || host.opening.is_some());
        }
        None
    }
}

impl Host {
    fn decide(&mut self) {
        if let Some(opening) = self.opening.take() {
            opening.decided.send_replace(());
        }
    }
}

impl Shared {
    /// The server speaks on it. By now the client offers it to other requests.
    pub(crate) fn is_in_use(&mut self) {
        if !self.in_use {
            self.in_use = true;
            if let Some(host) = self.of.0.lock().get_mut(&self.host) {
                host.decide();
            }
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let mut hosts = self.of.0.lock();
        if let Some(host) = hosts.get_mut(&self.host) {
            host.open = host.open.saturating_sub(1);
            if !self.in_use {
                // It never worked, so another request has to go ahead.
                host.opening = None;
            }
            if host.open == 0 && host.opening.is_none() && !host.one_each {
                hosts.remove(&self.host);
            }
        }
    }
}

impl Drop for First {
    fn drop(&mut self) {
        let mut hosts = self.of.0.lock();
        let Some(host) = hosts.get_mut(&self.host) else {
            return;
        };
        if host.opening.as_ref().is_some_and(|opening| opening.id == self.id) {
            host.opening = None;
        }
        if host.opening.is_none() && host.open == 0 && !host.one_each {
            hosts.remove(&self.host);
        }
    }
}
