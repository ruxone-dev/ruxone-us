// SPDX-License-Identifier: GPL-2.0-or-later
//! Never trust event payloads as paths or identities. Reconcile from sysfs
//! after a notification or timeout, including after a dropped datagram.
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Monitor(OwnedFd);

impl Monitor {
    pub fn new() -> io::Result<Self> {
        // SAFETY: socket returns a new descriptor or a negative errno result.
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                libc::NETLINK_KOBJECT_UEVENT,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: this is the only owner of the valid socket.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: the kernel ABI requires zero padding and an auto-assigned port.
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as _;
        // The kernel's (1), and udev's (2), which follow once its rules gave
        // this service the device's files.
        addr.nl_groups = 1 | 2;
        // SAFETY: addr is initialized and live for the entire call.
        if unsafe {
            libc::bind(
                fd.as_raw_fd(),
                std::ptr::from_ref(&addr).cast(),
                size_of::<libc::sockaddr_nl>() as _,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(fd))
    }

    pub fn wait(&self, ms: i32) -> io::Result<bool> {
        let mut event = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one writable pollfd, no borrowed memory retained.
        let rc = unsafe { libc::poll(&mut event, 1, ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
        if rc <= 0 {
            return Ok(false);
        }
        let mut buf = [0u8; 4096];
        for _ in 0..64 {
            // SAFETY: recv writes at most buf.len() bytes to the stack buffer.
            let n = unsafe { libc::recv(event.fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n < 0 {
                break;
            }
        }
        Ok(true)
    }
}

pub fn boot_micros() -> io::Result<u64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: ts points to a writable timespec.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_micros() as u64;
    Ok(now.saturating_sub(ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1000))
}
