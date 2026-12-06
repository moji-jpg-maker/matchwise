//! The unattended (headless) side of Matchwise.
//!
//! M13 turns the desktop application into a service that runs without a window. Phase 0 ships the two pieces that
//! can be verified without changing how the current app starts: the configuration the daemon will read, and
//! `matchwise doctor`, which answers "could this host run unattended right now, and if not, why not?".

pub mod config;
pub mod doctor;
pub mod headless;
pub mod provision;
pub mod recovery;
