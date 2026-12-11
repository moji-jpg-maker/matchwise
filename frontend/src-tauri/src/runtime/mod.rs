//! The unattended (headless) side of Matchwise.
//!
//! M13 turns the desktop application into a service that runs without a window. Phase 0 ships the two pieces that
//! can be verified without changing how the current app starts: the configuration the daemon will read, and
//! `matchwise doctor`, which answers "could this host run unattended right now, and if not, why not?".

pub mod circuit;
pub mod config;
pub mod ctl;
pub mod doctor;
pub mod headless;
pub mod metrics;
pub mod monitor;
pub mod ops;
pub mod overrides;
pub mod provision;
pub mod recovery;
pub mod spend;
