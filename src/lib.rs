//! `tyttyy`: persistent headless terminal session daemon (holder + front).

pub mod agent_log;
#[cfg(unix)]
pub mod cli;
#[cfg(windows)]
pub mod conpty;
#[cfg(unix)]
pub mod crypto;
#[cfg(unix)]
pub mod devices;
#[cfg(unix)]
pub mod front;
pub mod holder;
pub mod json;
#[cfg(unix)]
pub mod listen;
pub mod osc;
pub mod outbox;
pub mod paths;
pub mod proto;
#[cfg(unix)]
pub mod pty;
#[cfg(unix)]
pub mod remote_cli;
pub mod ring;
pub mod scope;
pub mod sock;
pub mod state;
#[cfg(unix)]
pub mod streams;
#[cfg(unix)]
pub mod tailscale;
pub mod terminal;
#[cfg(unix)]
pub mod udp;
pub mod vt;

// The static build gets `malloc` from Zig: since 0.16 that is `SmpAllocator` instead of the one of
// musl. It keeps freed memory for the thread that freed it and never returns any to the system, so
// a holder, which starts threads for each connection, grew by several kB with each of them.
#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: dlmalloc::GlobalDlmalloc = dlmalloc::GlobalDlmalloc;
