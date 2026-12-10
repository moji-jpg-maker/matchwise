//! Autonomous intake: the durable queue, the worker that turns a bundle into a profile, the live collectors and the
//! Telegram Desktop export importer. Tauri-free: every function takes a `SqlitePool`.

pub mod segment;
pub mod document;
pub mod export;
pub mod repo;
pub mod receipt;
pub mod worker;
pub mod live;
pub mod import;

#[cfg(test)]
mod tests;
