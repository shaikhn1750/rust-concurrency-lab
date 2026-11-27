//! Linux TCP options (no-ops elsewhere, so the server still builds and runs on macOS).
//!
//! - `TCP_DEFER_ACCEPT` (listening sockets): the kernel hands over a new connection only once its first
//!   request bytes have arrived, so the first read finds data instead of costing an extra wakeup.
//!   `TCP_DEFER_ACCEPT=<seconds>` (default 5, `0` = off): how long the kernel waits for those bytes.
//! - `TCP_QUICKACK` off (client sockets): the kernel delays the ACK of a request so it rides along in
//!   the response packet instead of going out as a packet of its own. Linux can drop back into
//!   quick-ACK mode by itself, so it may need re-setting. `TCP_QUICKACK=accept` (default: once per
//!   connection), `read` (again after every read), `on` (leave the kernel default).

use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum QuickAck {
    /// Kernel default (quick ACKs allowed).
    On,
    /// Turned off once, when the connection is accepted.
    OffAtAccept,
    /// Turned off at accept and again after every read.
    OffEveryRead,
}

struct Config {
    defer_accept_s: u32,
    quickack: QuickAck,
}

static CONFIG: OnceLock<Config> = OnceLock::new();

/// Read `TCP_DEFER_ACCEPT` / `TCP_QUICKACK`. Call once at startup.
pub fn init(defer: &str, quickack: &str) -> (u32, QuickAck) {
    let defer_accept_s = if defer.is_empty() { 5 } else { defer.parse().expect("TCP_DEFER_ACCEPT must be seconds") };
    let quickack = match quickack {
        "" | "accept" => QuickAck::OffAtAccept,
        "read" => QuickAck::OffEveryRead,
        "on" => QuickAck::On,
        other => panic!("TCP_QUICKACK must be accept, read or on (got {other:?})"),
    };
    let _ = CONFIG.set(Config { defer_accept_s, quickack });
    (defer_accept_s, quickack)
}

fn config() -> &'static Config {
    CONFIG.get().expect("net::init not called")
}

/// On a listening socket, before `listen()`.
pub fn on_listener<S: std::os::fd::AsRawFd>(socket: &S) {
    let secs = config().defer_accept_s;
    if secs > 0 {
        set_defer_accept(socket.as_raw_fd(), secs);
    }
}

/// On a freshly accepted connection.
pub fn on_accept<S: std::os::fd::AsRawFd>(stream: &S) {
    if config().quickack != QuickAck::On {
        set_quickack_off(stream.as_raw_fd());
    }
}

/// After each successful read of request bytes.
#[inline]
pub fn after_read<S: std::os::fd::AsRawFd>(stream: &S) {
    if config().quickack == QuickAck::OffEveryRead {
        set_quickack_off(stream.as_raw_fd());
    }
}

#[cfg(target_os = "linux")]
fn setsockopt_int(fd: std::os::fd::RawFd, opt: libc::c_int, value: libc::c_int) -> std::io::Result<()> {
    // SAFETY: fd is an open socket owned by the caller; value is a valid c_int for the option's lifetime.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            opt,
            (&value as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

#[cfg(target_os = "linux")]
fn set_defer_accept(fd: std::os::fd::RawFd, secs: u32) {
    setsockopt_int(fd, libc::TCP_DEFER_ACCEPT, secs as libc::c_int).expect("TCP_DEFER_ACCEPT");
}

#[cfg(target_os = "linux")]
fn set_quickack_off(fd: std::os::fd::RawFd) {
    // Best effort: a connection that is already closing can refuse it, which doesn't matter.
    let _ = setsockopt_int(fd, libc::TCP_QUICKACK, 0);
}

#[cfg(not(target_os = "linux"))]
fn set_defer_accept(_fd: std::os::fd::RawFd, _secs: u32) {}

#[cfg(not(target_os = "linux"))]
fn set_quickack_off(_fd: std::os::fd::RawFd) {}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::fd::AsRawFd;

    fn getsockopt_int(fd: std::os::fd::RawFd, opt: libc::c_int) -> libc::c_int {
        let mut v: libc::c_int = -1;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let rc = unsafe { libc::getsockopt(fd, libc::IPPROTO_TCP, opt, (&mut v as *mut libc::c_int).cast(), &mut len) };
        assert_eq!(rc, 0);
        v
    }

    #[test]
    fn options_are_applied() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        super::set_defer_accept(listener.as_raw_fd(), 5);
        // The kernel stores the timeout as SYN-ACK retransmits and reports it back rounded up: just check it's on.
        assert!(getsockopt_int(listener.as_raw_fd(), libc::TCP_DEFER_ACCEPT) > 0);

        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        super::set_quickack_off(client.as_raw_fd());
        assert_eq!(getsockopt_int(client.as_raw_fd(), libc::TCP_QUICKACK), 0);
    }
}
