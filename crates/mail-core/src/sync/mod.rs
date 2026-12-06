//! 90-day windowed IMAP sync engine, folder mapping resolution, MIME ingestion, and JWZ-lite threading.

pub mod folders;
pub mod ingest;
pub mod notify;
pub mod threading;
pub mod worker;

#[cfg(test)]
mod tests;

pub use worker::{
    INITIAL_BACKOFF, INTERACTIVE_PRIORITY_SLOTS_PER_ACCOUNT, MAX_BACKGROUND_SOCKETS_PER_ACCOUNT,
    MAX_BACKOFF, MAX_IDLE_CYCLE, SyncSupervisor, SyncTimingConfig,
};
