//! Local-first domain, storage, logging, and core service crate for M41L.
//!
//! Enforces zero GUI dependencies.

pub mod credentials;
pub mod domain;
pub mod drafts;
pub mod error;
pub mod logging;
pub mod net;
pub mod ports;
pub mod presets;
pub mod service;
pub mod storage_paths;
pub mod store;
pub mod sync;
