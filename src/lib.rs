//! `tyttyy`: persistent headless terminal session daemon (holder + front).

pub mod agent_log;
pub mod cli;
pub mod crypto;
pub mod devices;
pub mod front;
pub mod holder;
pub mod json;
pub mod listen;
pub mod osc;
pub mod outbox;
pub mod paths;
pub mod proto;
pub mod pty;
pub mod remote_cli;
pub mod ring;
pub mod scope;
pub mod state;
pub mod streams;
pub mod tailscale;
pub mod udp;
pub mod vt;
