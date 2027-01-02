//! Ferry, a fast replacement for rsync.
//!
//! The design is in `docs/design/`, and the order it is built in is
//! `TODO.md`.

pub mod block;
pub mod build_info;
pub mod cli;
pub mod compare;
pub mod control;
pub mod cpus;
pub mod dashboard;
pub mod destination;
pub mod dirs;
pub mod display;
pub mod errors;
pub mod filter;
pub mod follow;
pub mod fsys;
pub mod handshake;
pub mod home;
pub mod inject;
pub mod interrupt;
pub mod limits;
pub mod manifest;
pub mod monitor;
pub mod mux;
pub mod names;
pub mod nfs;
pub mod owners;
pub mod peer;
pub mod pool;
pub mod prepare;
pub mod printable;
pub mod profile;
pub mod progress;
pub mod protocol;
pub mod remote;
pub mod remove;
pub mod report;
pub mod scan;
pub mod sorted;
pub mod source;
pub mod stage;
pub mod status;
pub mod stop;
pub mod terminal;
#[cfg(test)]
mod test_support;
pub mod testkit;
pub mod threads;
pub mod transport;
pub mod update;
pub mod watcher;
#[cfg(any(test, feature = "fuzzing"))]
pub mod wired;
