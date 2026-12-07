//! Durable outbox facade: canonical EML construction, Copy-Commit-Sweep submission, the
//! per-account pooled SMTP worker, provider-aware local Sent completion, and append enqueue.

mod eml;
mod facade;
mod supervisor;
mod worker;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use tokio::sync::{Mutex, broadcast, mpsc};
use tokio::task::JoinHandle;

use crate::credentials::CredentialStore;
use crate::domain::{AccountId, OutboxId};
use crate::net::SmtpBackend;
use crate::service::RefreshSignal;
use crate::storage_paths::AppPaths;
use crate::store::SqliteStore;
use crate::sync::SyncSupervisor;

pub(super) use eml::check_outbound_attachment_caps;
pub use supervisor::OutboxSupervisor;

const OUTBOX_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(150);
const OUTBOX_JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Mirrors `sync::ingest` caps for outbound attachment snapshots.
pub const MAX_OUTBOUND_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;
pub const MAX_OUTBOUND_ATTACHMENTS: usize = 200;

#[derive(Clone)]
enum OutboxCommand {
    Submit(OutboxId),
    Retry(OutboxId),
    Shutdown,
}

struct OutboxEntry {
    cmd_tx: mpsc::UnboundedSender<OutboxCommand>,
    cancelled: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

struct OutboxWorkerContext {
    account_id: AccountId,
    paths: AppPaths,
    store: Arc<Mutex<Option<SqliteStore>>>,
    credentials: Arc<dyn CredentialStore>,
    smtp: Arc<dyn SmtpBackend>,
    sync_supervisor: Arc<SyncSupervisor>,
    refresh_tx: broadcast::Sender<RefreshSignal>,
    cancelled: Arc<AtomicBool>,
}
