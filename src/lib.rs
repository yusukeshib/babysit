//! babysit as a library.
//!
//! Historically babysit was a binary-only crate; the CLI in `main.rs` dispatched
//! straight into these modules. Exposing them here lets other Rust programs
//! (notably `looop`) drive the worker fleet IN-PROCESS instead of shelling out
//! to the `babysit` binary and re-parsing its JSON. The bin (`main.rs`) now
//! consumes this same library, so there is a single source of truth.
//!
//! Everything is reached through a [`Babysit`] context — an explicit handle to a
//! state root. The library never reads the environment to find its root; the
//! embedder passes it to [`Babysit::new`]. The `babysit` CLI always
//! uses `~/.babysit`.

pub mod attach;
mod cache;
pub mod cat;
pub mod claude;
pub mod cli;
pub mod control;
mod events;
pub mod exe;
#[cfg(feature = "tailnet")]
mod feed;
pub mod host;
mod index;
mod logfile;
#[cfg(target_os = "linux")]
pub mod memguard;
mod memlimit;
mod other_hosts;
pub mod pane;
pub mod paths;
pub mod pi;
pub mod plugin;
pub mod put;
pub mod rawlog;
pub mod remote;
pub mod render;
pub mod run;
mod send_keys;
pub mod session;
pub mod spill;
pub mod sub;
#[cfg(feature = "tailnet")]
pub mod tailnet;
pub mod termquery;
#[cfg(feature = "upgrade")]
pub mod upgrade;
mod watch;

pub use paths::Babysit;
pub use session::SessionInfo;
