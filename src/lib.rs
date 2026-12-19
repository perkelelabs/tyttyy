//! `pyttyd`: persistent headless terminal session daemon (holder + front).

pub mod cli;
pub mod front;
pub mod holder;
pub mod osc;
pub mod paths;
pub mod proto;
pub mod pty;
pub mod ring;
pub mod scope;
pub mod state;
pub mod vt;
