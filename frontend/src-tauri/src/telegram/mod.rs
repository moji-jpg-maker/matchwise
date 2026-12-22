//! Telegram adapter. The matching engine does not depend on this module: Telegram is one of several possible
//! channels, reached only through [`api::TelegramApi`].
//!
//! Privacy boundary: profile data stays in the local encrypted database, but everything sent to or received from
//! Telegram passes through Telegram's servers. The bot therefore never displays stored sensitive fields, shares
//! contact details, or reveals scores, rules or other people's data beyond a matchmaker-approved introduction card.
pub(crate) mod admin;
pub(crate) mod alerts;
pub mod api;
mod callback;
pub(crate) mod user_error;
pub(crate) mod candidate_jobs;
mod chat_targets;
mod flow_undo;
pub(crate) mod agent_message;
pub mod commands;
pub mod engine;
pub(crate) mod fields;
pub(crate) mod follow_up;
pub(crate) mod home;
pub mod notify;
pub(crate) mod match_chat;
pub mod render;
pub(crate) mod registration;
pub(crate) mod template;
pub mod supervisor;
pub mod repo;
pub(crate) mod status;
pub mod types;
pub(crate) mod bottom_menu;
pub mod worker;

#[cfg(test)]
pub(crate) mod tests;
