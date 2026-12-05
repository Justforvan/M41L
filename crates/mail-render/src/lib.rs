//! Pure leaf rendering and text sanitization crate for M41L.
//!
//! Enforces zero GUI, network, disk, SQLite, or `mail-core` dependencies.

pub mod attachments;
pub mod document;
pub mod links;
pub mod plain;
pub mod sanitize;

use thiserror::Error;

/// Typed errors returned by pure rendering and sanitization helpers.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RenderError {
    /// Input exceeds the configured safety byte limit.
    #[error("body exceeds {limit_bytes} byte safety cap")]
    BodyTooLarge { limit_bytes: usize },

    /// Input violates structural validation constraints.
    #[error("invalid render input: {0}")]
    InvalidInput(&'static str),

    /// Rendering failed inside the sandboxed parser or layout pass.
    #[error("render failed: {0}")]
    RenderFailed(&'static str),
}
