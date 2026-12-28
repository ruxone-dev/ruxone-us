// SPDX-License-Identifier: GPL-2.0-or-later
//! The socket `Headset.Open` hands out, and who may keep it.

use std::collections::HashMap;
use std::io;
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// A connected pair that keeps message boundaries; reads of 0 bytes mean
/// the other end is closed.
pub fn socket_pair() -> io::Result<(UnixStream, UnixStream)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two descriptors.
    let result = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both were just created and are owned by nothing else. A
    // `UnixStream` only reads, writes and shuts down, which fit a
    // sequenced-packet socket.
    Ok(unsafe {
        (
            UnixStream::from_raw_fd(fds[0]),
            UnixStream::from_raw_fd(fds[1]),
        )
    })
}

/// Whether the other end of `socket` is closed.
fn hung_up(socket: &UnixStream) -> bool {
    let mut poll = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: 0,
        revents: 0,
    };
    // SAFETY: one valid pollfd; a zero timeout does not block.
    unsafe { libc::poll(&mut poll, 1, 0) < 0 || poll.revents != 0 }
}

#[derive(Default)]
struct Sockets {
    /// By headset key, each with the claim it came from.
    open: HashMap<u64, (u64, UnixStream)>,
    claims: u64,
}

/// Open sockets: at most one per headset.
#[derive(Clone, Default)]
pub(crate) struct OpenSockets(Arc<Mutex<Sockets>>);

impl OpenSockets {
    fn lock(&self) -> MutexGuard<'_, Sockets> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Note the driver's end of headset `key`'s socket; `None` if a
    /// program still holds another one.
    pub fn claim(&self, key: u64, socket: UnixStream) -> Option<u64> {
        let mut sockets = self.lock();
        if sockets.open.get(&key).is_some_and(|(_, old)| !hung_up(old)) {
            return None;
        }
        sockets.claims += 1;
        let claim = sockets.claims;
        sockets.open.insert(key, (claim, socket));
        Some(claim)
    }

    /// Whether the program of `claim` still holds its socket.
    pub fn held(&self, claim: u64) -> bool {
        self.lock()
            .open
            .values()
            .any(|(c, socket)| *c == claim && !hung_up(socket))
    }

    /// End the socket of `claim` for both sides.
    pub fn revoke(&self, claim: u64) {
        self.end(|_, c| c == claim);
    }

    /// End the socket of headset `key` for both sides.
    pub fn close(&self, key: u64) {
        self.end(|k, _| k == key);
    }

    fn end(&self, matches: impl Fn(u64, u64) -> bool) {
        self.lock().open.retain(|key, (claim, socket)| {
            let ends = matches(*key, *claim);
            if ends {
                let _ = socket.shutdown(Shutdown::Both);
            }
            !ends
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn messages_keep_their_boundaries_until_closed() {
        let (mut a, mut b) = socket_pair().unwrap();
        a.write_all(&[1; 3]).unwrap();
        a.write_all(&[2; 2]).unwrap();
        let mut buffer = [0; 16];
        assert_eq!(b.read(&mut buffer).unwrap(), 3);
        assert_eq!(b.read(&mut buffer).unwrap(), 2);
        drop(a);
        assert_eq!(b.read(&mut buffer).unwrap(), 0);
    }

    #[test]
    fn one_program_at_a_time() {
        let open = OpenSockets::default();
        let (ours, theirs) = socket_pair().unwrap();
        let first = open.claim(1, ours).unwrap();
        let (second, mut other) = socket_pair().unwrap();
        assert!(open.claim(1, second.try_clone().unwrap()).is_none());
        let on_two = open.claim(2, second).unwrap();
        drop(theirs);
        assert!(!open.held(first) && open.held(on_two));
        let (third, _keep) = socket_pair().unwrap();
        let third = open.claim(1, third).unwrap();
        // Too late for the first one's watcher.
        open.revoke(first);
        assert!(open.held(third));
        open.close(2);
        assert_eq!(other.read(&mut [0; 4]).unwrap(), 0);
        assert!(!open.held(on_two));
        open.revoke(third);
        assert!(!open.held(third));
    }
}
