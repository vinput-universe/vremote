//! Minimal adapter for registering an owned descriptor with Tokio's reactor.

use std::io;
use std::os::fd::OwnedFd;

use tokio::io::Interest;
use tokio::io::unix::AsyncFd;

/// Register an owned descriptor for readable readiness notifications.
#[allow(unsafe_code)]
pub(crate) fn register_readable(fd: OwnedFd) -> io::Result<AsyncFd<OwnedFd>> {
    // SAFETY: `OwnedFd` uniquely owns a valid open descriptor and keeps it open
    // for the entire lifetime of the returned `AsyncFd`, which takes ownership
    // and always observes that same descriptor.
    Ok(unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }?)
}
