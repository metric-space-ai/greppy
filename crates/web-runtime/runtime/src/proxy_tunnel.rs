//! Tunnels of the policy proxy: one thread relays both directions, and the
//! proxy can end a tunnel that nobody uses or whose page is closed.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A tunnel without a byte in either direction for this long is given up. A
/// long download is not idle although its request side is silent.
const IDLE_LIMIT: Duration = Duration::from_secs(120);
/// After one side has finished, the other has this long between two bytes.
const HALF_CLOSED_LIMIT: Duration = Duration::from_secs(30);
/// Unused for this long, a tunnel may be ended to make room for a new one.
const SPARE_AFTER: Duration = Duration::from_secs(1);

/// The open tunnels of one proxy.
#[derive(Default)]
pub(crate) struct Tunnels {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    closed: bool,
    next: u64,
    open: HashMap<u64, Tunnel>,
}

struct Tunnel {
    client: Arc<TcpStream>,
    server: Arc<TcpStream>,
    used: Instant,
}

impl Tunnel {
    /// Both relay ends see end-of-file, and the thread leaves by itself.
    fn end(&self) {
        let _ = self.client.shutdown(Shutdown::Both);
        let _ = self.server.shutdown(Shutdown::Both);
    }
}

impl Tunnels {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.state().closed
    }

    /// End every tunnel and take no new one.
    pub(crate) fn close(&self) {
        let mut state = self.state();
        state.closed = true;
        state.open.values().for_each(Tunnel::end);
    }

    /// End the tunnel that has been unused longest. Browsers keep finished
    /// connections open for a next request, and those must not lock out a new
    /// host. False when all of them are in use.
    pub(crate) fn end_a_spare_one(&self) -> bool {
        let mut state = self.state();
        let Some(id) = state
            .open
            .iter()
            .filter(|(_, tunnel)| tunnel.used.elapsed() >= SPARE_AFTER)
            .min_by_key(|(_, tunnel)| tunnel.used)
            .map(|(id, _)| *id)
        else {
            return false;
        };
        if let Some(tunnel) = state.open.remove(&id) {
            tunnel.end();
        }
        true
    }

    fn add(&self, client: &Arc<TcpStream>, server: &Arc<TcpStream>) -> Option<u64> {
        let mut state = self.state();
        if state.closed {
            return None;
        }
        state.next += 1;
        let id = state.next;
        state.open.insert(
            id,
            Tunnel {
                client: Arc::clone(client),
                server: Arc::clone(server),
                used: Instant::now(),
            },
        );
        Some(id)
    }

    fn touch(&self, id: u64) {
        if let Some(tunnel) = self.state().open.get_mut(&id) {
            tunnel.used = Instant::now();
        }
    }

    /// Relay until both sides have finished, one fails, or nothing moves.
    pub(crate) fn relay(
        &self,
        client: TcpStream,
        server: TcpStream,
        transferred: &AtomicU64,
    ) -> io::Result<()> {
        let (client, server) = (Arc::new(client), Arc::new(server));
        let Some(id) = self.add(&client, &server) else {
            return Ok(());
        };
        let result = relay(&client, &server, transferred, IDLE_LIMIT, || self.touch(id));
        self.state().open.remove(&id);
        let _ = client.shutdown(Shutdown::Both);
        let _ = server.shutdown(Shutdown::Both);
        result
    }
}

/// One direction: what has been read and not yet been written.
struct Flow {
    buffer: Box<[u8]>,
    start: usize,
    end: usize,
    /// The reader has seen end-of-file.
    finished: bool,
    /// And the writer has been told.
    passed_on: bool,
}

impl Flow {
    fn new() -> Self {
        Self {
            buffer: vec![0; 16 * 1024].into_boxed_slice(),
            start: 0,
            end: 0,
            finished: false,
            passed_on: false,
        }
    }

    fn is_empty(&self) -> bool {
        self.start == self.end
    }

    fn wants_input(&self) -> bool {
        self.is_empty() && !self.finished
    }

    /// Move what can be moved without waiting. True if a byte or the end moved.
    fn step(&mut self, mut from: &TcpStream, mut to: &TcpStream) -> io::Result<(bool, usize)> {
        let (mut moved, mut written) = (false, 0);
        if self.wants_input() {
            match from.read(&mut self.buffer) {
                Ok(0) => {
                    self.finished = true;
                    moved = true;
                }
                Ok(count) => {
                    (self.start, self.end) = (0, count);
                    moved = true;
                }
                Err(error) if not_now(&error) => {}
                Err(error) => return Err(error),
            }
        }
        while !self.is_empty() {
            match to.write(&self.buffer[self.start..self.end]) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(count) => {
                    self.start += count;
                    written += count;
                    moved = true;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if not_now(&error) => break,
                Err(error) => return Err(error),
            }
        }
        if self.finished && self.is_empty() && !self.passed_on {
            // Forward the end without discarding a response still coming back.
            let _ = to.shutdown(Shutdown::Write);
            self.passed_on = true;
        }
        Ok((moved, written))
    }
}

fn not_now(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

fn relay(
    client: &TcpStream,
    server: &TcpStream,
    transferred: &AtomicU64,
    idle_limit: Duration,
    mut used: impl FnMut(),
) -> io::Result<()> {
    for side in [client, server] {
        let _ = side.set_nodelay(true);
        side.set_nonblocking(true)?;
    }
    let (mut up, mut down) = (Flow::new(), Flow::new());
    let mut last = Instant::now();
    loop {
        let (sent, up_bytes) = up.step(client, server)?;
        let (received, down_bytes) = down.step(server, client)?;
        if sent || received {
            transferred.fetch_add((up_bytes + down_bytes) as u64, Ordering::Relaxed);
            last = Instant::now();
            used();
        }
        if up.passed_on && down.passed_on {
            return Ok(());
        }
        let limit = if up.passed_on || down.passed_on {
            idle_limit.min(HALF_CLOSED_LIMIT)
        } else {
            idle_limit
        };
        let left = limit.saturating_sub(last.elapsed());
        if left.is_zero() {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        wait(client, server, &up, &down, left)?;
    }
}

/// Sleep until one of the pending reads or writes can go on.
fn wait(
    client: &TcpStream,
    server: &TcpStream,
    up: &Flow,
    down: &Flow,
    left: Duration,
) -> io::Result<()> {
    let interest = |stream: &TcpStream, reads: bool, writes: bool| {
        let mut events = 0;
        if reads {
            events |= libc::POLLIN;
        }
        if writes {
            events |= libc::POLLOUT;
        }
        libc::pollfd {
            // A side nothing is wanted from would report its end for ever.
            fd: if events == 0 { -1 } else { stream.as_raw_fd() },
            events,
            revents: 0,
        }
    };
    let mut sides = [
        interest(client, up.wants_input(), !down.is_empty()),
        interest(server, down.wants_input(), !up.is_empty()),
    ];
    let millis = i32::try_from(left.as_millis().saturating_add(1)).unwrap_or(i32::MAX);
    // SAFETY: both descriptors belong to streams borrowed for this call.
    let ready = unsafe { libc::poll(sides.as_mut_ptr(), sides.len() as libc::nfds_t, millis) };
    if ready < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}

/// Sleep until the server sends or the client does (or closes), no longer than reads
/// of the server may take. True when it was the client.
pub(crate) fn wait_for_either(server: &TcpStream, client: &TcpStream) -> io::Result<bool> {
    let millis = match server.read_timeout()? {
        Some(limit) => i32::try_from(limit.as_millis()).unwrap_or(i32::MAX),
        None => -1,
    };
    let mut sides = [server, client].map(|stream| libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    });
    loop {
        // SAFETY: both descriptors belong to streams borrowed for this call.
        let ready = unsafe { libc::poll(sides.as_mut_ptr(), sides.len() as libc::nfds_t, millis) };
        match ready {
            0 => return Err(io::ErrorKind::TimedOut.into()),
            1.. => return Ok(sides[1].revents != 0),
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let near = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (far, _) = listener.accept().unwrap();
        for stream in [&near, &far] {
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
        }
        (near, far)
    }

    #[test]
    fn a_silent_request_side_does_not_cut_a_long_answer() {
        let ((mut page, client), (server, mut origin)) = (pair(), pair());
        let relayed = thread::spawn(move || {
            let count = AtomicU64::new(0);
            let limit = Duration::from_millis(300);
            let result = relay(&client, &server, &count, limit, || {});
            (result.is_ok(), count.into_inner())
        });
        // Longer in total than the limit, with a byte now and then.
        for _ in 0..10 {
            thread::sleep(Duration::from_millis(80));
            origin.write_all(b"x").unwrap();
        }
        drop(origin);
        let mut answer = Vec::new();
        page.read_to_end(&mut answer).unwrap();
        assert_eq!(answer.len(), 10);
        drop(page);
        assert_eq!(relayed.join().unwrap(), (true, 10));
    }

    #[test]
    fn a_large_answer_arrives_whole_at_a_slow_reader() {
        let ((mut page, client), (server, mut origin)) = (pair(), pair());
        let relayed = thread::spawn(move || {
            relay(&client, &server, &AtomicU64::new(0), IDLE_LIMIT, || {}).is_ok()
        });
        let sent: Vec<u8> = (0..6_000_000_u32).map(|at| (at % 251) as u8).collect();
        let expected = sent.clone();
        let origin = thread::spawn(move || {
            let mut request = [0; 4];
            origin.read_exact(&mut request).unwrap();
            assert_eq!(&request, b"give");
            origin.write_all(&sent).unwrap();
        });
        page.write_all(b"give").unwrap();
        page.shutdown(Shutdown::Write).unwrap();
        thread::sleep(Duration::from_millis(200));
        let mut answer = Vec::new();
        page.read_to_end(&mut answer).unwrap();
        origin.join().unwrap();
        assert!(answer == expected, "{} bytes arrived", answer.len());
        assert!(relayed.join().unwrap());
    }

    #[test]
    fn an_unused_tunnel_ends_by_itself() {
        let ((_page, client), (server, _origin)) = (pair(), pair());
        let started = Instant::now();
        let limit = Duration::from_millis(100);
        let result = relay(&client, &server, &AtomicU64::new(0), limit, || {});
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
