//! Local SQLite WAL writer, forward-only migrations, and bounded read-only pool.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use rusqlite::{Connection as SyncConnection, OpenFlags};
use tokio::sync::Semaphore;
use tokio_rusqlite::Connection as AsyncConnection;

use crate::error::{CoreError, StorageErrorKind};
use crate::storage_paths::AppPaths;

pub mod fts;
mod queries;
pub(crate) mod sync;
#[cfg(test)]
mod tests;

pub(crate) use queries::{
    AttachmentFetchTarget, DraftSeedSource, expected_draft_blob_path,
    expected_outbox_attachment_path, expected_outbox_eml_path, inspect_account_removal_sync,
    load_account_summary_sync, load_attachment_fetch_target_sync,
    load_attachment_fetch_targets_for_message_sync, load_inline_cid_attachments_sync,
    load_local_draft_sync, load_message_fetch_target_sync, load_non_inline_attachments_sync,
    load_quick_reply_for_thread_sync, load_snapshot_sync, load_thread_account_sync,
    load_thread_detail_sync, load_thread_messages_for_draft_seed_sync,
    query_account_unread_counts_sync, query_draft_list_page_sync, query_folder_counts_sync,
    query_thread_list_page_sync, resolve_display_body_plain,
};
pub use queries::{CompleteOutboxSend, LocalSentAttachment};
pub use queries::{
    ConfirmMoveOutcome, ConfirmedMove, NewAccountRecord, PendingOpRecord,
    UpdateAccountConnectionRecord,
};
pub use sync::ThreadMergeRecord;

/// Current local SQLite schema version.
pub const LATEST_SCHEMA_VERSION: u32 = 8;

pub(crate) const MIGRATION_0001_INIT: &str = include_str!("migrations/0001_init.sql");
pub(crate) const MIGRATION_0002_MAILBOX_SYNC: &str =
    include_str!("migrations/0002_mailbox_sync.sql");
pub(crate) const MIGRATION_0003_PENDING_OPS: &str = include_str!("migrations/0003_pending_ops.sql");
pub(crate) const MIGRATION_0004_MESSAGES_FTS: &str =
    include_str!("migrations/0004_messages_fts.sql");
pub(crate) const MIGRATION_0005_LOCAL_DRAFTS: &str =
    include_str!("migrations/0005_local_drafts.sql");
pub(crate) const MIGRATION_0006_OUTBOX_ITEMS: &str =
    include_str!("migrations/0006_outbox_items.sql");
pub(crate) const MIGRATION_0007_SENT_EXPUNGE_TOMBSTONES: &str =
    include_str!("migrations/0007_sent_expunge_tombstones.sql");
pub(crate) const MIGRATION_0008_EXPUNGE_TOMBSTONES: &str =
    include_str!("migrations/0008_expunge_tombstones.sql");
const READ_POOL_MAX_CONNECTIONS: usize = 4;

/// Bounded pool of read-only `rusqlite` connections (`SQLITE_OPEN_READ_ONLY` + `query_only = ON`).
#[derive(Clone)]
pub struct ReadPool {
    db_path: PathBuf,
    max_connections: usize,
    closed: Arc<AtomicBool>,
    semaphore: Arc<Semaphore>,
    conns: Arc<Mutex<Vec<SyncConnection>>>,
}

impl ReadPool {
    /// Creates a bounded read-only pool and warms one connection to validate configuration.
    pub fn new(db_path: PathBuf, max_connections: usize) -> Result<Self, CoreError> {
        let cap = max_connections.max(1);
        let first = Self::open_read_only_conn(&db_path)?;
        Ok(Self {
            db_path,
            max_connections: cap,
            closed: Arc::new(AtomicBool::new(false)),
            semaphore: Arc::new(Semaphore::new(cap)),
            conns: Arc::new(Mutex::new(vec![first])),
        })
    }

    fn open_read_only_conn(db_path: &PathBuf) -> Result<SyncConnection, CoreError> {
        let conn = SyncConnection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|err| CoreError::from_rusqlite("open_read_pool_conn", &err))?;

        conn.execute_batch(
            "PRAGMA query_only = ON;\nPRAGMA foreign_keys = ON;\nPRAGMA busy_timeout = 5000;",
        )
        .map_err(|err| CoreError::from_rusqlite("configure_read_pool_conn", &err))?;
        Ok(conn)
    }

    /// Runs a synchronous read closure on a pooled read-only connection via `spawn_blocking`.
    pub async fn read<T, F>(&self, op: &'static str, f: F) -> Result<T, CoreError>
    where
        T: Send + 'static,
        F: FnOnce(&SyncConnection) -> rusqlite::Result<T> + Send + 'static,
    {
        if self.closed.load(Ordering::Acquire) {
            return Err(CoreError::Runtime {
                op,
                reason: "read_pool_closed",
            });
        }

        let permit = Arc::clone(&self.semaphore)
            .acquire_owned()
            .await
            .map_err(|_| CoreError::Runtime {
                op,
                reason: "read_pool_closed",
            })?;

        if self.closed.load(Ordering::Acquire) {
            return Err(CoreError::Runtime {
                op,
                reason: "read_pool_closed",
            });
        }

        let existing = {
            let mut guard = self.conns.lock().map_err(|_| CoreError::Runtime {
                op,
                reason: "read_pool_poisoned",
            })?;
            guard.pop()
        };

        let conn = match existing {
            Some(c) => c,
            None => Self::open_read_only_conn(&self.db_path)?,
        };

        let pool_conns = Arc::clone(&self.conns);
        let pool_closed = Arc::clone(&self.closed);
        let query_res = tokio::task::spawn_blocking(move || {
            // Keep semaphore permit inside blocking work so dropped futures cannot release drain_and_close early.
            let _permit = permit;
            let result = f(&conn);
            if !conn.is_autocommit() {
                let _ = conn.execute_batch("ROLLBACK;");
            }
            if let Ok(mut guard) = pool_conns.lock() {
                if !pool_closed.load(Ordering::Acquire) && conn.is_autocommit() {
                    guard.push(conn);
                } else {
                    drop(conn);
                }
            } else {
                drop(conn);
            }
            result
        })
        .await
        .map_err(|_| CoreError::Runtime {
            op,
            reason: "read_task_panicked",
        })?;

        query_res.map_err(|err| CoreError::from_rusqlite(op, &err))
    }

    /// Closes all cached read-only connections (used before shutdown WAL truncation).
    pub fn close_all(&self) {
        let mut guard = self
            .conns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.closed.store(true, Ordering::Release);
        guard.clear();
    }

    /// Drains any in-flight reads, closes all connections, and blocks future reads before WAL truncation.
    pub(crate) async fn drain_and_close(&self) {
        self.closed.store(true, Ordering::Release);
        let _permits = self
            .semaphore
            .acquire_many(self.max_connections as u32)
            .await;
        if let Ok(mut guard) = self.conns.lock() {
            guard.clear();
        }
        self.semaphore.close();
    }
}

/// Durable SQLite WAL store pairing one dedicated writer thread with a bounded read pool.
pub struct SqliteStore {
    paths: AppPaths,
    writer: AsyncConnection,
    read_pool: ReadPool,
}

impl SqliteStore {
    /// Opens or initializes `m41.db`, backing up pre-migration databases before migrating.
    pub async fn open(paths: AppPaths) -> Result<Self, CoreError> {
        paths.ensure_protected_dirs()?;
        let db_path = paths.db_path();
        let bak_path = paths.db_backup_path();

        if db_path.exists() {
            prepare_pre_migration_backup(&db_path, &bak_path)?;
        }

        let writer = AsyncConnection::open(&db_path)
            .await
            .map_err(|err| CoreError::from_rusqlite("open_writer", &err))?;

        let now_ms = Timestamp::now().as_millisecond();
        writer
            .call(move |conn| -> rusqlite::Result<()> {
                configure_writer_pragmas(conn)?;
                apply_migrations(
                    conn,
                    now_ms,
                    MIGRATION_0001_INIT,
                    MIGRATION_0002_MAILBOX_SYNC,
                    MIGRATION_0003_PENDING_OPS,
                    MIGRATION_0004_MESSAGES_FTS,
                    MIGRATION_0005_LOCAL_DRAFTS,
                    MIGRATION_0006_OUTBOX_ITEMS,
                    MIGRATION_0007_SENT_EXPUNGE_TOMBSTONES,
                    MIGRATION_0008_EXPUNGE_TOMBSTONES,
                )
            })
            .await
            .map_err(map_tokio_rusqlite_err("migrate"))?;

        let read_pool = ReadPool::new(db_path, READ_POOL_MAX_CONNECTIONS)?;
        Ok(Self {
            paths,
            writer,
            read_pool,
        })
    }

    /// Returns a reference to the bounded read-only pool.
    pub fn read_pool(&self) -> &ReadPool {
        &self.read_pool
    }

    /// Executes an exclusive write closure inside `BEGIN IMMEDIATE` on the single writer thread.
    pub async fn write_immediate<T, F>(&self, op: &'static str, f: F) -> Result<T, CoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut SyncConnection) -> rusqlite::Result<T> + Send + 'static,
    {
        self.writer
            .call(move |conn| {
                conn.execute_batch("BEGIN IMMEDIATE;")?;
                match f(conn) {
                    Ok(value) => {
                        if let Err(err) = conn.execute_batch("COMMIT;") {
                            let _ = conn.execute_batch("ROLLBACK;");
                            return Err(err);
                        }
                        Ok(value)
                    }
                    Err(err) => {
                        let _ = conn.execute_batch("ROLLBACK;");
                        Err(err)
                    }
                }
            })
            .await
            .map_err(map_tokio_rusqlite_err(op))
    }

    async fn write_immediate_core<T, F>(&self, op: &'static str, f: F) -> Result<T, CoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut SyncConnection) -> Result<T, CoreError> + Send + 'static,
    {
        self.writer
            .call(
                move |conn| -> Result<Result<T, CoreError>, rusqlite::Error> {
                    conn.execute_batch("BEGIN IMMEDIATE;")?;
                    match f(conn) {
                        Ok(value) => {
                            if let Err(err) = conn.execute_batch("COMMIT;") {
                                let _ = conn.execute_batch("ROLLBACK;");
                                return Err(err);
                            }
                            Ok(Ok(value))
                        }
                        Err(core_err) => {
                            let _ = conn.execute_batch("ROLLBACK;");
                            Ok(Err(core_err))
                        }
                    }
                },
            )
            .await
            .map_err(map_tokio_rusqlite_err(op))?
    }

    /// Runs `PRAGMA wal_checkpoint(TRUNCATE)`, closes SQLite handles, and cleans `tmp/`.
    pub async fn shutdown(self) -> Result<(), CoreError> {
        self.read_pool.drain_and_close().await;

        let checkpoint_res = self
            .writer
            .call(|conn| -> rusqlite::Result<()> {
                let busy: i64 =
                    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| row.get(0))?;
                if busy != 0 {
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                        None,
                    ));
                }
                Ok(())
            })
            .await
            .map_err(map_tokio_rusqlite_err("wal_checkpoint_truncate"));

        let close_res = self
            .writer
            .close()
            .await
            .map_err(map_tokio_rusqlite_err("close_writer"));

        let purge_res = self.paths.purge_tmp_dir();

        checkpoint_res?;
        close_res?;
        purge_res?;
        Ok(())
    }
}

fn prepare_pre_migration_backup(db_path: &PathBuf, bak_path: &PathBuf) -> Result<(), CoreError> {
    let conn = SyncConnection::open(db_path)
        .map_err(|err| CoreError::from_rusqlite("open_existing_db", &err))?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|err| CoreError::from_rusqlite("backup_busy_timeout", &err))?;
    let version: u32 = conn
        .query_row("PRAGMA user_version;", [], |row| row.get(0))
        .map_err(|err| CoreError::from_rusqlite("read_user_version", &err))?;

    if version > LATEST_SCHEMA_VERSION {
        return Err(CoreError::Storage {
            op: "check_schema_version",
            kind: StorageErrorKind::SchemaVersionMismatch,
        });
    }

    if version < LATEST_SCHEMA_VERSION {
        let busy: i64 = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| row.get(0))
            .map_err(|err| CoreError::from_rusqlite("backup_wal_checkpoint", &err))?;
        if busy != 0 {
            return Err(CoreError::Storage {
                op: "backup_pre_migration",
                kind: StorageErrorKind::Busy,
            });
        }
        drop(conn);
        let tmp_bak = bak_path.with_extension("bak.tmp");
        if fs::copy(db_path, &tmp_bak).is_err() {
            let _ = fs::remove_file(&tmp_bak);
            return Err(CoreError::Storage {
                op: "backup_pre_migration",
                kind: StorageErrorKind::BackupFailed,
            });
        }
        fs::rename(&tmp_bak, bak_path).map_err(|_| {
            let _ = fs::remove_file(&tmp_bak);
            CoreError::Storage {
                op: "backup_pre_migration",
                kind: StorageErrorKind::BackupFailed,
            }
        })?;
    }
    Ok(())
}

fn configure_writer_pragmas(conn: &SyncConnection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;\n\
         PRAGMA journal_mode = WAL;\n\
         PRAGMA synchronous = FULL;\n\
         PRAGMA foreign_keys = ON;\n\
         PRAGMA journal_size_limit = 67108864;\n\
         PRAGMA wal_autocheckpoint = 1000;",
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_migrations(
    conn: &mut SyncConnection,
    now_ms: i64,
    v1_sql: &str,
    v2_sql: &str,
    v3_sql: &str,
    v4_sql: &str,
    v5_sql: &str,
    v6_sql: &str,
    v7_sql: &str,
    v8_sql: &str,
) -> rusqlite::Result<()> {
    let mut version: u32 = conn.query_row("PRAGMA user_version;", [], |row| row.get(0))?;
    if version >= LATEST_SCHEMA_VERSION {
        return Ok(());
    }

    conn.execute_batch("BEGIN IMMEDIATE;")?;
    let outcome = (|| -> rusqlite::Result<()> {
        if version == 0 {
            conn.execute_batch(v1_sql)?;
            conn.execute(
                "UPDATE app_settings SET updated_at_ms = ?1 WHERE id = 1 AND updated_at_ms = 0",
                rusqlite::params![now_ms],
            )?;
            conn.execute_batch("PRAGMA user_version = 1;")?;
            version = 1;
        }
        if version == 1 {
            conn.execute_batch(v2_sql)?;
            conn.execute_batch("PRAGMA user_version = 2;")?;
            version = 2;
        }
        if version == 2 {
            conn.execute_batch(v3_sql)?;
            conn.execute_batch("PRAGMA user_version = 3;")?;
            version = 3;
        }
        if version == 3 {
            conn.execute_batch(v4_sql)?;
            fts::backfill_messages_fts_sync(conn)?;
            conn.execute_batch("PRAGMA user_version = 4;")?;
            version = 4;
        }
        if version == 4 {
            conn.execute_batch(v5_sql)?;
            conn.execute_batch("PRAGMA user_version = 5;")?;
            version = 5;
        }
        if version == 5 {
            conn.execute_batch(v6_sql)?;
            conn.execute_batch("PRAGMA user_version = 6;")?;
            version = 6;
        }
        if version == 6 {
            conn.execute_batch(v7_sql)?;
            conn.execute_batch("PRAGMA user_version = 7;")?;
            version = 7;
        }
        if version == 7 {
            conn.execute_batch(v8_sql)?;
            conn.execute_batch("PRAGMA user_version = 8;")?;
        }
        Ok(())
    })();

    match outcome {
        Ok(()) => conn.execute_batch("COMMIT;"),
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(err)
        }
    }
}

fn map_tokio_rusqlite_err(
    op: &'static str,
) -> impl FnOnce(tokio_rusqlite::Error<rusqlite::Error>) -> CoreError {
    move |err| match err {
        tokio_rusqlite::Error::ConnectionClosed => CoreError::Storage {
            op,
            kind: StorageErrorKind::Other(-2),
        },
        tokio_rusqlite::Error::Close((_, rusqlite_err))
        | tokio_rusqlite::Error::Error(rusqlite_err) => CoreError::from_rusqlite(op, &rusqlite_err),
        _ => CoreError::Storage {
            op,
            kind: StorageErrorKind::Other(-3),
        },
    }
}
