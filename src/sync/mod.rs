//! `tsk-sync`, the shared-workspace server: one SQLite authority that orders ops and owns
//! task numbers. Built only with the `sync-server` feature. New code: one way, no fallbacks.

pub mod authority;
pub mod config;
pub mod db;
mod events;
pub mod import;
mod phone;
pub mod server;
pub mod tokens;

pub use crate::sync_client::{MIN_PROTOCOL_VERSION, PROTOCOL_HEADER, PROTOCOL_VERSION};
