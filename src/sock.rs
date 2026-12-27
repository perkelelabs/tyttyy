//! The local sockets between a holder and its fronts.
//!
//! Windows has `AF_UNIX` too. Its `std` does not offer it yet, `uds_windows` does.

#[cfg(unix)]
pub use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(windows)]
pub use uds_windows::{UnixListener, UnixStream};
