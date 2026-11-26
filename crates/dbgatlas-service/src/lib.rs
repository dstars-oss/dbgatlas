//! DbgAtlas service facade.
//!
//! Implementation details live in focused internal modules while the crate-root
//! API remains stable for the CLI and existing Rust callers.

mod dump_node;
mod dump_protocol;
pub mod node_client;
pub mod process_identity;
mod service;

pub use service::*;
pub mod worker_tcp;
