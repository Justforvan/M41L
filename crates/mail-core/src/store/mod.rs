//! Local SQLite WAL writer, forward-only migrations, and bounded read-only pool.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use rusqlite::{Connection as SyncConnection, OpenFlags, OptionalExtension};
use tokio::sync::Semaphore;
use tokio_rusqlite::Connection as AsyncConnection;

use crate::domain::{
    AccountId, AccountPreferenceUpdate, AccountRemovalInspection, AccountSummary, AppSettings,
    AppSnapshot, EnvelopeFromMode, ProviderKind, SenderIdentity, SenderIdentityId, SyncInterval,
    TlsMode, validate_sender_identity_input,
};
use crate::error::{CoreError, StorageErrorKind};
use crate::presets::preset_for;
use crate::storage_paths::AppPaths;

/// Current local SQLite schema version.
pub const LATEST_SCHEMA_VERSION: u32 = 1;

const MIGRATION_0001_INIT: &str = include_str!("migrations/0001_init.sql");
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
            if !pool_closed.load(Ordering::Acquire)
                && let Ok(mut guard) = pool_conns.lock()
            {
                guard.push(conn);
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
        self.closed.store(true, Ordering::Release);
        if let Ok(mut guard) = self.conns.lock() {
            guard.clear();
        }
    }

    /// Drains any in-flight reads, closes all connections, and blocks future reads before WAL truncation.
    pub(crate) async fn drain_and_close(&self) {
        self.closed.store(true, Ordering::Release);
        let _permits = self.semaphore.acquire_many(self.max_connections as u32).await;
        if let Ok(mut guard) = self.conns.lock() {
            guard.clear();
        }
        self.semaphore.close();
    }
}

/// Record inserted atomically by `SqliteStore::insert_account_with_default_identity`.
#[derive(Debug, Clone)]
pub struct NewAccountRecord {
    pub account_id: AccountId,
    pub default_identity_id: SenderIdentityId,
    pub display_name: String,
    pub identity_display_name: String,
    pub from_email: String,
    pub provider_kind: ProviderKind,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_tls_mode: TlsMode,
    pub imap_username: String,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_tls_mode: TlsMode,
    pub smtp_username: String,
    pub auto_saves_sent: bool,
    pub envelope_from_mode: EnvelopeFromMode,
    pub sync_interval: SyncInterval,
    pub notifications_enabled: bool,
}

/// Record updated atomically by `SqliteStore::update_account_connection`.
#[derive(Debug, Clone)]
pub struct UpdateAccountConnectionRecord {
    pub account_id: AccountId,
    pub display_name: String,
    pub provider_kind: ProviderKind,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_tls_mode: TlsMode,
    pub imap_username: String,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_tls_mode: TlsMode,
    pub smtp_username: String,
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
                apply_migrations(conn, now_ms, MIGRATION_0001_INIT)
            })
            .await
            .map_err(map_tokio_rusqlite_err("migrate_v1"))?;

        let read_pool = ReadPool::new(db_path, READ_POOL_MAX_CONNECTIONS)?;
        Ok(Self {
            paths,
            writer,
            read_pool,
        })
    }

    /// Returns a clone of the bounded read-only pool.
    pub fn read_pool(&self) -> &ReadPool {
        &self.read_pool
    }

    /// Loads the current UI snapshot from the read-only pool.
    pub async fn load_snapshot(&self) -> Result<AppSnapshot, CoreError> {
        self.read_pool
            .read("load_snapshot", load_snapshot_sync)
            .await
    }

    /// Loads one account summary with its decoupled sender identities from the read-only pool.
    pub async fn load_account_summary(
        &self,
        account_id: &AccountId,
    ) -> Result<Option<AccountSummary>, CoreError> {
        let acct_id = account_id.clone();
        self.read_pool
            .read("load_account_summary", move |conn| {
                load_account_summary_sync(conn, &acct_id)
            })
            .await
    }

    /// Counts unsent local drafts and non-sent outbox items for `account_id` without mutating SQLite.
    pub async fn inspect_account_removal(
        &self,
        account_id: &AccountId,
    ) -> Result<AccountRemovalInspection, CoreError> {
        let acct_id = account_id.clone();
        self.read_pool
            .read("inspect_account_removal", move |conn| {
                inspect_account_removal_sync(conn, &acct_id)
            })
            .await?
            .ok_or(CoreError::Validation("Account not found"))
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
            .call(move |conn| -> Result<Result<T, CoreError>, rusqlite::Error> {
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
            })
            .await
            .map_err(map_tokio_rusqlite_err(op))?
    }

    /// Atomically inserts a verified account, its default sender identity (`is_default = 1`),
    /// and sets `app_settings.default_account_id` if currently `NULL` in one `BEGIN IMMEDIATE` transaction.
    pub async fn insert_account_with_default_identity(
        &self,
        record: NewAccountRecord,
    ) -> Result<AccountSummary, CoreError> {
        let now = Timestamp::now();
        let now_iso = now.to_string();
        let now_ms = now.as_millisecond();

        let summary = AccountSummary {
            account_id: record.account_id.clone(),
            display_name: record.display_name.clone(),
            provider_kind: record.provider_kind,
            imap_host: record.imap_host.clone(),
            imap_port: record.imap_port,
            imap_tls_mode: record.imap_tls_mode,
            imap_username: record.imap_username.clone(),
            smtp_host: record.smtp_host.clone(),
            smtp_port: record.smtp_port,
            smtp_tls_mode: record.smtp_tls_mode,
            smtp_username: record.smtp_username.clone(),
            auto_saves_sent: record.auto_saves_sent,
            envelope_from_mode: record.envelope_from_mode,
            sync_interval: record.sync_interval,
            notifications_enabled: record.notifications_enabled,
            sender_identities: vec![SenderIdentity {
                identity_id: record.default_identity_id.clone(),
                account_id: record.account_id.clone(),
                display_name: record.identity_display_name.clone(),
                email_address: record.from_email.clone(),
                is_default: true,
            }],
        };

        self.write_immediate("insert_account_with_default_identity", move |conn| {
            conn.execute(
                "INSERT INTO accounts (
                    account_id, display_name, provider_kind,
                    imap_host, imap_port, imap_tls_mode, imap_username,
                    smtp_host, smtp_port, smtp_tls_mode, smtp_username,
                    auto_saves_sent, envelope_from_mode, sync_interval, notifications_enabled,
                    created_at, created_at_ms, updated_at, updated_at_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?16, ?17)",
                rusqlite::params![
                    record.account_id.as_str(),
                    record.display_name,
                    record.provider_kind.as_db_str(),
                    record.imap_host,
                    record.imap_port,
                    record.imap_tls_mode.as_db_str(),
                    record.imap_username,
                    record.smtp_host,
                    record.smtp_port,
                    record.smtp_tls_mode.as_db_str(),
                    record.smtp_username,
                    i64::from(record.auto_saves_sent),
                    record.envelope_from_mode.as_db_str(),
                    record.sync_interval.as_db_str(),
                    i64::from(record.notifications_enabled),
                    now_iso,
                    now_ms,
                ],
            )?;

            conn.execute(
                "INSERT INTO sender_identities (
                    identity_id, account_id, display_name, email_address, is_default,
                    created_at, created_at_ms
                ) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6)",
                rusqlite::params![
                    record.default_identity_id.as_str(),
                    record.account_id.as_str(),
                    record.identity_display_name,
                    record.from_email,
                    now_iso,
                    now_ms,
                ],
            )?;

            conn.execute(
                "UPDATE app_settings
                 SET default_account_id = ?1, updated_at_ms = ?2
                 WHERE id = 1 AND default_account_id IS NULL",
                rusqlite::params![record.account_id.as_str(), now_ms],
            )?;

            Ok(())
        })
        .await?;

        Ok(summary)
    }

    /// Atomically updates an existing account's connection fields in `BEGIN IMMEDIATE` without
    /// modifying `sender_identities`, preserving `auto_saves_sent`/`envelope_from_mode` unless
    /// `provider_kind` changes.
    pub async fn update_account_connection(
        &self,
        record: UpdateAccountConnectionRecord,
    ) -> Result<AccountSummary, CoreError> {
        let now = Timestamp::now();
        let now_iso = now.to_string();
        let now_ms = now.as_millisecond();

        self.write_immediate_core("update_account_connection", move |conn| {
            let existing: Option<(String, i64, String)> = conn
                .query_row(
                    "SELECT provider_kind, auto_saves_sent, envelope_from_mode \
                     FROM accounts WHERE account_id = ?1",
                    rusqlite::params![record.account_id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(|err| CoreError::from_rusqlite("update_account_connection", &err))?;

            let Some((existing_provider_raw, existing_auto_saves, existing_env_from_raw)) =
                existing
            else {
                return Err(CoreError::Validation("Account not found"));
            };

            let existing_provider = ProviderKind::from_db_str(&existing_provider_raw)
                .map_err(|_| CoreError::from_rusqlite("update_account_connection", &rusqlite::Error::InvalidQuery))?;
            let existing_env_from = EnvelopeFromMode::from_db_str(&existing_env_from_raw)
                .map_err(|_| CoreError::from_rusqlite("update_account_connection", &rusqlite::Error::InvalidQuery))?;

            let (auto_saves_sent, envelope_from_mode) = if existing_provider == record.provider_kind
            {
                (existing_auto_saves != 0, existing_env_from)
            } else {
                let preset = preset_for(record.provider_kind);
                (preset.auto_saves_sent, preset.envelope_from_mode)
            };

            let affected = conn
                .execute(
                    "UPDATE accounts SET \
                        display_name = ?1, \
                        provider_kind = ?2, \
                        imap_host = ?3, \
                        imap_port = ?4, \
                        imap_tls_mode = ?5, \
                        imap_username = ?6, \
                        smtp_host = ?7, \
                        smtp_port = ?8, \
                        smtp_tls_mode = ?9, \
                        smtp_username = ?10, \
                        auto_saves_sent = ?11, \
                        envelope_from_mode = ?12, \
                        updated_at = ?13, \
                        updated_at_ms = ?14 \
                     WHERE account_id = ?15",
                    rusqlite::params![
                        record.display_name,
                        record.provider_kind.as_db_str(),
                        record.imap_host,
                        record.imap_port,
                        record.imap_tls_mode.as_db_str(),
                        record.imap_username,
                        record.smtp_host,
                        record.smtp_port,
                        record.smtp_tls_mode.as_db_str(),
                        record.smtp_username,
                        i64::from(auto_saves_sent),
                        envelope_from_mode.as_db_str(),
                        now_iso,
                        now_ms,
                        record.account_id.as_str(),
                    ],
                )
                .map_err(|err| CoreError::from_rusqlite("update_account_connection", &err))?;

            if affected != 1 {
                return Err(CoreError::Validation("Account not found"));
            }

            load_account_summary_inner(conn, &record.account_id)
                .map_err(|err| CoreError::from_rusqlite("update_account_connection", &err))?
                .ok_or(CoreError::Validation("Account not found"))
        })
        .await
    }

    /// Atomically applies an offline sender-identity preference mutation in one `BEGIN IMMEDIATE`
    /// transaction while enforcing `UNIQUE(account_id) WHERE is_default = 1` and deletion guards.
    pub async fn apply_account_preference_update(
        &self,
        account_id: &AccountId,
        update: AccountPreferenceUpdate,
    ) -> Result<AccountSummary, CoreError> {
        let acct_id = account_id.clone();
        let now = Timestamp::now();
        let now_iso = now.to_string();
        let now_ms = now.as_millisecond();

        self.write_immediate_core("apply_account_preference_update", move |conn| {
            let account_exists = conn
                .query_row(
                    "SELECT 1 FROM accounts WHERE account_id = ?1",
                    rusqlite::params![acct_id.as_str()],
                    |_| Ok(()),
                )
                .optional()
                .map_err(|err| CoreError::from_rusqlite("apply_account_preference_update", &err))?
                .is_some();
            if !account_exists {
                return Err(CoreError::Validation("Account not found"));
            }

            match update {
                AccountPreferenceUpdate::AddSenderIdentity {
                    display_name,
                    email_address,
                } => {
                    validate_sender_identity_input(&display_name, &email_address)?;
                    let identity_id = SenderIdentityId::new_v7();
                    conn.execute(
                        "INSERT INTO sender_identities (
                            identity_id, account_id, display_name, email_address, is_default,
                            created_at, created_at_ms
                        ) VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)",
                        rusqlite::params![
                            identity_id.as_str(),
                            acct_id.as_str(),
                            display_name.trim(),
                            email_address.trim(),
                            now_iso,
                            now_ms,
                        ],
                    )
                    .map_err(|err| {
                        CoreError::from_rusqlite("apply_account_preference_update", &err)
                    })?;
                }
                AccountPreferenceUpdate::SetDefaultSenderIdentity { identity_id } => {
                    if !sender_identity_exists(conn, &acct_id, &identity_id)? {
                        return Err(CoreError::Validation("Sender identity not found"));
                    }
                    // Clear existing default first so UNIQUE(account_id) WHERE is_default = 1 never conflicts.
                    conn.execute(
                        "UPDATE sender_identities SET is_default = 0 WHERE account_id = ?1 AND is_default = 1",
                        rusqlite::params![acct_id.as_str()],
                    )
                    .map_err(|err| {
                        CoreError::from_rusqlite("apply_account_preference_update", &err)
                    })?;
                    let affected = conn
                        .execute(
                            "UPDATE sender_identities SET is_default = 1 WHERE identity_id = ?1 AND account_id = ?2",
                            rusqlite::params![identity_id.as_str(), acct_id.as_str()],
                        )
                        .map_err(|err| {
                            CoreError::from_rusqlite("apply_account_preference_update", &err)
                        })?;
                    if affected != 1 {
                        return Err(CoreError::Validation("Sender identity not found"));
                    }
                }
                AccountPreferenceUpdate::DeleteSenderIdentity {
                    identity_id,
                    promote_default_to,
                } => {
                    let target_default: Option<i64> = conn
                        .query_row(
                            "SELECT is_default FROM sender_identities WHERE identity_id = ?1 AND account_id = ?2",
                            rusqlite::params![identity_id.as_str(), acct_id.as_str()],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(|err| {
                            CoreError::from_rusqlite("apply_account_preference_update", &err)
                        })?;
                    let Some(is_default_flag) = target_default else {
                        return Err(CoreError::Validation("Sender identity not found"));
                    };

                    let total_count: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM sender_identities WHERE account_id = ?1",
                            rusqlite::params![acct_id.as_str()],
                            |row| row.get(0),
                        )
                        .map_err(|err| {
                            CoreError::from_rusqlite("apply_account_preference_update", &err)
                        })?;
                    if total_count <= 1 {
                        return Err(CoreError::Validation("Cannot delete sole sender identity"));
                    }

                    let target_is_default = is_default_flag != 0;
                    if target_is_default {
                        let Some(next_id) = promote_default_to else {
                            return Err(CoreError::Validation(
                                "Cannot delete default sender identity",
                            ));
                        };
                        if next_id == identity_id {
                            return Err(CoreError::Validation(
                                "Cannot promote deleted sender identity",
                            ));
                        }
                        if !sender_identity_exists(conn, &acct_id, &next_id)? {
                            return Err(CoreError::Validation("Sender identity not found"));
                        }

                        // Delete old default before promoting next_id so the partial unique index stays valid.
                        conn.execute(
                            "DELETE FROM sender_identities WHERE identity_id = ?1 AND account_id = ?2",
                            rusqlite::params![identity_id.as_str(), acct_id.as_str()],
                        )
                        .map_err(|err| {
                            CoreError::from_rusqlite("apply_account_preference_update", &err)
                        })?;
                        conn.execute(
                            "UPDATE sender_identities SET is_default = 1 WHERE identity_id = ?1 AND account_id = ?2",
                            rusqlite::params![next_id.as_str(), acct_id.as_str()],
                        )
                        .map_err(|err| {
                            CoreError::from_rusqlite("apply_account_preference_update", &err)
                        })?;
                    } else {
                        if let Some(next_id) = promote_default_to {
                            if next_id == identity_id {
                                return Err(CoreError::Validation(
                                    "Cannot promote deleted sender identity",
                                ));
                            }
                            if !sender_identity_exists(conn, &acct_id, &next_id)? {
                                return Err(CoreError::Validation("Sender identity not found"));
                            }
                            conn.execute(
                                "DELETE FROM sender_identities WHERE identity_id = ?1 AND account_id = ?2",
                                rusqlite::params![identity_id.as_str(), acct_id.as_str()],
                            )
                            .map_err(|err| {
                                CoreError::from_rusqlite("apply_account_preference_update", &err)
                            })?;
                            conn.execute(
                                "UPDATE sender_identities SET is_default = 0 WHERE account_id = ?1 AND is_default = 1",
                                rusqlite::params![acct_id.as_str()],
                            )
                            .map_err(|err| {
                                CoreError::from_rusqlite("apply_account_preference_update", &err)
                            })?;
                            conn.execute(
                                "UPDATE sender_identities SET is_default = 1 WHERE identity_id = ?1 AND account_id = ?2",
                                rusqlite::params![next_id.as_str(), acct_id.as_str()],
                            )
                            .map_err(|err| {
                                CoreError::from_rusqlite("apply_account_preference_update", &err)
                            })?;
                        } else {
                            conn.execute(
                                "DELETE FROM sender_identities WHERE identity_id = ?1 AND account_id = ?2",
                                rusqlite::params![identity_id.as_str(), acct_id.as_str()],
                            )
                            .map_err(|err| {
                                CoreError::from_rusqlite("apply_account_preference_update", &err)
                            })?;
                        }
                    }
                }
            }

            load_account_summary_inner(conn, &acct_id)
                .map_err(|err| CoreError::from_rusqlite("apply_account_preference_update", &err))?
                .ok_or(CoreError::Validation("Account not found"))
        })
        .await
    }

    /// Atomically deletes an account (`ON DELETE CASCADE` removes child rows) and promotes the
    /// oldest remaining account into `app_settings.default_account_id` when it becomes `NULL`.
    pub async fn delete_account(&self, account_id: &AccountId) -> Result<(), CoreError> {
        let acct_id = account_id.clone();
        let now_ms = Timestamp::now().as_millisecond();

        self.write_immediate_core("delete_account", move |conn| {
            let affected = conn
                .execute(
                    "DELETE FROM accounts WHERE account_id = ?1",
                    rusqlite::params![acct_id.as_str()],
                )
                .map_err(|err| CoreError::from_rusqlite("delete_account", &err))?;

            if affected != 1 {
                return Err(CoreError::Validation("Account not found"));
            }

            let current_default: Option<String> = conn
                .query_row(
                    "SELECT default_account_id FROM app_settings WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(|err| CoreError::from_rusqlite("delete_account", &err))?;

            if current_default.is_none() {
                let next_default: Option<String> = conn
                    .query_row(
                        "SELECT account_id FROM accounts ORDER BY created_at_ms ASC, account_id ASC LIMIT 1",
                        [],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|err| CoreError::from_rusqlite("delete_account", &err))?;

                conn.execute(
                    "UPDATE app_settings SET default_account_id = ?1, updated_at_ms = ?2 WHERE id = 1",
                    rusqlite::params![next_default, now_ms],
                )
                .map_err(|err| CoreError::from_rusqlite("delete_account", &err))?;
            }

            Ok(())
        })
        .await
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

fn apply_migrations(
    conn: &mut SyncConnection,
    now_ms: i64,
    v1_sql: &str,
) -> rusqlite::Result<()> {
    let version: u32 = conn.query_row("PRAGMA user_version;", [], |row| row.get(0))?;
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

fn sender_identity_exists(
    conn: &SyncConnection,
    account_id: &AccountId,
    identity_id: &SenderIdentityId,
) -> Result<bool, CoreError> {
    conn.query_row(
        "SELECT 1 FROM sender_identities WHERE identity_id = ?1 AND account_id = ?2",
        rusqlite::params![identity_id.as_str(), account_id.as_str()],
        |_| Ok(()),
    )
    .optional()
    .map(|opt| opt.is_some())
    .map_err(|err| CoreError::from_rusqlite("apply_account_preference_update", &err))
}

fn decode_sender_identity_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SenderIdentity> {
    let id_raw: String = row.get(0)?;
    let acct_raw: String = row.get(1)?;
    let display_name: String = row.get(2)?;
    let email_address: String = row.get(3)?;
    let is_default: i64 = row.get(4)?;
    Ok(SenderIdentity {
        identity_id: SenderIdentityId::parse(&id_raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
        account_id: AccountId::parse(&acct_raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
        display_name,
        email_address,
        is_default: is_default != 0,
    })
}

fn decode_account_row(
    row: &rusqlite::Row<'_>,
    sender_identities: Vec<SenderIdentity>,
) -> rusqlite::Result<AccountSummary> {
    let acct_raw: String = row.get(0)?;
    let account_id = AccountId::parse(&acct_raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let provider_raw: String = row.get(2)?;
    let imap_tls_raw: String = row.get(5)?;
    let smtp_tls_raw: String = row.get(9)?;
    let env_from_raw: String = row.get(12)?;
    let sync_raw: String = row.get(13)?;

    Ok(AccountSummary {
        account_id,
        display_name: row.get(1)?,
        provider_kind: ProviderKind::from_db_str(&provider_raw)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        imap_host: row.get(3)?,
        imap_port: row.get::<_, u16>(4)?,
        imap_tls_mode: TlsMode::from_db_str(&imap_tls_raw)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        imap_username: row.get(6)?,
        smtp_host: row.get(7)?,
        smtp_port: row.get::<_, u16>(8)?,
        smtp_tls_mode: TlsMode::from_db_str(&smtp_tls_raw)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        smtp_username: row.get(10)?,
        auto_saves_sent: row.get::<_, i64>(11)? != 0,
        envelope_from_mode: EnvelopeFromMode::from_db_str(&env_from_raw)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        sync_interval: SyncInterval::from_db_str(&sync_raw)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        notifications_enabled: row.get::<_, i64>(14)? != 0,
        sender_identities,
    })
}

pub(crate) fn load_account_summary_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
) -> rusqlite::Result<Option<AccountSummary>> {
    conn.execute_batch("BEGIN DEFERRED;")?;
    let result = load_account_summary_inner(conn, account_id);
    let _ = conn.execute_batch("COMMIT;");
    result
}

pub(crate) fn inspect_account_removal_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
) -> rusqlite::Result<Option<AccountRemovalInspection>> {
    conn.execute_batch("BEGIN DEFERRED;")?;
    let result = inspect_account_removal_inner(conn, account_id);
    let _ = conn.execute_batch("COMMIT;");
    result
}

fn table_exists(conn: &SyncConnection, table_name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        rusqlite::params![table_name],
        |_| Ok(()),
    )
    .optional()
    .map(|opt| opt.is_some())
}

fn inspect_account_removal_inner(
    conn: &SyncConnection,
    account_id: &AccountId,
) -> rusqlite::Result<Option<AccountRemovalInspection>> {
    let display_name: Option<String> = conn
        .query_row(
            "SELECT display_name FROM accounts WHERE account_id = ?1",
            rusqlite::params![account_id.as_str()],
            |row| row.get(0),
        )
        .optional()?;

    let Some(display_name) = display_name else {
        return Ok(None);
    };

    let unsent_drafts_count = if table_exists(conn, "local_drafts")? {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM local_drafts WHERE account_id = ?1",
            rusqlite::params![account_id.as_str()],
            |row| row.get(0),
        )?;
        u64::try_from(count).unwrap_or(0)
    } else {
        0
    };

    let pending_outbox_count = if table_exists(conn, "outbox_items")? {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM outbox_items WHERE account_id = ?1 AND COALESCE(LOWER(state), '') != 'sent'",
            rusqlite::params![account_id.as_str()],
            |row| row.get(0),
        )?;
        u64::try_from(count).unwrap_or(0)
    } else {
        0
    };

    Ok(Some(AccountRemovalInspection {
        account_id: account_id.clone(),
        display_name,
        unsent_drafts_count,
        pending_outbox_count,
    }))
}

fn load_account_summary_inner(
    conn: &SyncConnection,
    account_id: &AccountId,
) -> rusqlite::Result<Option<AccountSummary>> {
    let mut ident_stmt = conn.prepare(
        "SELECT identity_id, account_id, display_name, email_address, is_default \
         FROM sender_identities WHERE account_id = ?1 \
         ORDER BY is_default DESC, created_at_ms ASC, identity_id ASC",
    )?;
    let identities = ident_stmt
        .query_map(rusqlite::params![account_id.as_str()], decode_sender_identity_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    conn.query_row(
        "SELECT account_id, display_name, provider_kind, imap_host, imap_port, imap_tls_mode, \
         imap_username, smtp_host, smtp_port, smtp_tls_mode, smtp_username, auto_saves_sent, \
         envelope_from_mode, sync_interval, notifications_enabled \
         FROM accounts WHERE account_id = ?1",
        rusqlite::params![account_id.as_str()],
        |row| decode_account_row(row, identities.clone()),
    )
    .optional()
}

pub(crate) fn load_snapshot_sync(conn: &SyncConnection) -> rusqlite::Result<AppSnapshot> {
    // Pin all three SELECTs to one consistent WAL read snapshot.
    conn.execute_batch("BEGIN DEFERRED;")?;
    let result = load_snapshot_inner(conn);
    let _ = conn.execute_batch("COMMIT;");
    result
}

fn load_snapshot_inner(conn: &SyncConnection) -> rusqlite::Result<AppSnapshot> {
    let settings = conn.query_row(
        "SELECT global_notifications_enabled, default_account_id, updated_at_ms FROM app_settings WHERE id = 1",
        [],
        |row| {
            let enabled: i64 = row.get(0)?;
            let default_raw: Option<String> = row.get(1)?;
            let updated_at_ms: i64 = row.get(2)?;
            let default_account_id = match default_raw {
                Some(raw) => Some(AccountId::parse(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?),
                None => None,
            };
            Ok(AppSettings {
                global_notifications_enabled: enabled != 0,
                default_account_id,
                updated_at_ms,
            })
        },
    )?;

    let mut ident_stmt = conn.prepare(
        "SELECT identity_id, account_id, display_name, email_address, is_default \
         FROM sender_identities ORDER BY account_id ASC, is_default DESC, created_at_ms ASC, identity_id ASC",
    )?;
    let identities = ident_stmt
        .query_map([], decode_sender_identity_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut acct_stmt = conn.prepare(
        "SELECT account_id, display_name, provider_kind, imap_host, imap_port, imap_tls_mode, \
         imap_username, smtp_host, smtp_port, smtp_tls_mode, smtp_username, auto_saves_sent, \
         envelope_from_mode, sync_interval, notifications_enabled \
         FROM accounts ORDER BY created_at_ms ASC",
    )?;

    let accounts = acct_stmt
        .query_map([], |row| {
            let acct_raw: String = row.get(0)?;
            let account_id =
                AccountId::parse(&acct_raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
            let account_identities = identities
                .iter()
                .filter(|id| id.account_id == account_id)
                .cloned()
                .collect();
            decode_account_row(row, account_identities)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(AppSnapshot { settings, accounts })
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

#[cfg(test)]
mod tests {
    use std::fs::{File, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt;

    use rusqlite::Connection as SyncConnection;

    use super::{SqliteStore, apply_migrations};
    use crate::domain::{AccountId, SenderIdentityId};
    use crate::error::{CoreError, StorageErrorKind};
    use crate::storage_paths::AppPaths;

    fn temp_paths(label: &str) -> (std::path::PathBuf, AppPaths) {
        let root = std::env::temp_dir().join(format!(
            "m41l-store-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        (root, paths)
    }

    fn insert_test_account(conn: &SyncConnection, account_id: &str) -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO accounts (
                account_id, display_name, provider_kind,
                imap_host, imap_port, imap_tls_mode, imap_username,
                smtp_host, smtp_port, smtp_tls_mode, smtp_username,
                auto_saves_sent, envelope_from_mode, sync_interval, notifications_enabled,
                created_at, created_at_ms, updated_at, updated_at_ms
            ) VALUES (?1, 'Work', 'custom', 'imap.example.test', 993, 'implicit_tls', 'u',
                      'smtp.example.test', 587, 'required_starttls', 'u', 0, 'sender_identity',
                      '5m', 1, '2026-11-30T00:00:00Z', 1000, '2026-11-30T00:00:00Z', 1000)",
            rusqlite::params![account_id],
        )?;
        Ok(())
    }

    #[tokio::test]
    async fn clean_v1_boot_sets_wal_pragmas_tables_and_default_settings() {
        let (root, paths) = temp_paths("clean-v1");
        let store = SqliteStore::open(paths.clone()).await.expect("open store");

        let pragmas = store
            .read_pool()
            .read("verify_pragmas", |conn| {
                let journal_mode: String = conn.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?;
                let fk: i64 = conn.query_row("PRAGMA foreign_keys;", [], |r| r.get(0))?;
                let user_version: u32 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
                let query_only: i64 = conn.query_row("PRAGMA query_only;", [], |r| r.get(0))?;
                let mut tables_stmt = conn.prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
                )?;
                let tables = tables_stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok((journal_mode, fk, user_version, query_only, tables))
            })
            .await
            .expect("query pragmas");

        assert_eq!(pragmas.0.to_ascii_lowercase(), "wal");
        assert_eq!(pragmas.1, 1);
        assert_eq!(pragmas.2, 1);
        assert_eq!(pragmas.3, 1);
        assert_eq!(
            pragmas.4,
            vec!["accounts", "app_settings", "sender_identities"]
        );

        let writer_pragmas = store
            .writer
            .call(|conn| {
                let sync_mode: i64 = conn.query_row("PRAGMA synchronous;", [], |r| r.get(0))?;
                let limit: i64 = conn.query_row("PRAGMA journal_size_limit;", [], |r| r.get(0))?;
                let autockpt: i64 = conn.query_row("PRAGMA wal_autocheckpoint;", [], |r| r.get(0))?;
                Ok::<_, rusqlite::Error>((sync_mode, limit, autockpt))
            })
            .await
            .expect("read writer pragmas");
        assert_eq!(writer_pragmas.0, 2); // FULL
        assert_eq!(writer_pragmas.1, 67_108_864);
        assert_eq!(writer_pragmas.2, 1000);

        let snapshot = store.load_snapshot().await.expect("load snapshot");
        assert!(snapshot.settings.global_notifications_enabled);
        assert!(snapshot.settings.default_account_id.is_none());
        assert!(snapshot.accounts.is_empty());

        store.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn pre_migration_creates_backup_and_rolls_back_cleanly_on_failure() {
        let (root, paths) = temp_paths("pre-mig");
        paths.ensure_protected_dirs().expect("dirs");

        {
            let conn = SyncConnection::open(paths.db_path()).expect("seed v0 db");
            conn.execute_batch(
                "CREATE TABLE legacy_note (id INTEGER PRIMARY KEY, body TEXT);
                 INSERT INTO legacy_note (body) VALUES ('keep-me');
                 PRAGMA user_version = 0;",
            )
            .expect("seed v0 schema");
        }
        let pre_bytes = std::fs::read(paths.db_path()).expect("read pre-migration bytes");

        // Verify failure rolls back cleanly without corrupting m41.db.
        {
            let mut conn = SyncConnection::open(paths.db_path()).expect("open for failed mig");
            let err = apply_migrations(
                &mut conn,
                42,
                "CREATE TABLE invalid_ok (id INT); THIS IS INVALID SQL;",
            )
            .expect_err("broken SQL must fail");
            let _ = err;
            let version: u32 = conn
                .query_row("PRAGMA user_version;", [], |r| r.get(0))
                .expect("user_version");
            assert_eq!(version, 0);
            let exists_invalid: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name = 'invalid_ok'",
                    [],
                    |r| r.get(0),
                )
                .expect("check rollback");
            assert_eq!(exists_invalid, 0);
        }

        // Now run normal v1 open and assert m41.db.bak matches pre-migration bytes.
        let store = SqliteStore::open(paths.clone()).await.expect("migrate v1");
        assert!(paths.db_backup_path().exists(), "m41.db.bak must exist");
        assert_eq!(
            std::fs::read(paths.db_backup_path()).expect("read backup"),
            pre_bytes
        );

        let legacy_preserved: String = store
            .read_pool()
            .read("check_legacy", |conn| {
                conn.query_row("SELECT body FROM legacy_note WHERE id = 1", [], |r| r.get(0))
            })
            .await
            .expect("query legacy table");
        assert_eq!(legacy_preserved, "keep-me");

        store.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn read_pool_rejects_writes_with_read_only_error() {
        let (root, paths) = temp_paths("read-only");
        let store = SqliteStore::open(paths).await.expect("open store");

        let err = store
            .read_pool()
            .read("illegal_insert", |conn| {
                conn.execute(
                    "INSERT INTO app_settings (id, global_notifications_enabled, default_account_id, updated_at_ms) VALUES (2, 0, NULL, 1)",
                    [],
                )
            })
            .await
            .expect_err("read pool must reject writes");

        assert_eq!(
            err,
            CoreError::Storage {
                op: "illegal_insert",
                kind: StorageErrorKind::ReadOnly
            }
        );

        store.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn sender_identities_enforce_single_default_per_account() {
        let (root, paths) = temp_paths("ident-uniq");
        let store = SqliteStore::open(paths).await.expect("open store");
        let acct_id = AccountId::new_v7().to_string();
        let id_1 = SenderIdentityId::new_v7().to_string();
        let id_2 = SenderIdentityId::new_v7().to_string();
        let id_3 = SenderIdentityId::new_v7().to_string();

        let acct_clone = acct_id.clone();
        store
            .write_immediate("seed_account_and_default", move |conn| {
                insert_test_account(conn, &acct_clone)?;
                conn.execute(
                    "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                     VALUES (?1, ?2, 'One', 'one@example.test', 1, '2026-11-30T00:00:00Z', 1000)",
                    rusqlite::params![id_1, acct_clone],
                )?;
                // Non-default second identity is allowed.
                conn.execute(
                    "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                     VALUES (?1, ?2, 'Two', 'two@example.test', 0, '2026-11-30T00:00:00Z', 1001)",
                    rusqlite::params![id_2, acct_clone],
                )?;
                Ok(())
            })
            .await
            .expect("seed account + one default");

        let acct_clone2 = acct_id.clone();
        let err = store
            .write_immediate("duplicate_default_identity", move |conn| {
                conn.execute(
                    "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                     VALUES (?1, ?2, 'Dup', 'dup@example.test', 1, '2026-11-30T00:00:00Z', 1002)",
                    rusqlite::params![id_3, acct_clone2],
                )?;
                Ok(())
            })
            .await
            .expect_err("second is_default=1 must fail");

        assert_eq!(
            err,
            CoreError::Storage {
                op: "duplicate_default_identity",
                kind: StorageErrorKind::ConstraintViolation
            }
        );

        store.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn shutdown_checkpoints_wal_truncate_and_purges_tmp() {
        let (root, paths) = temp_paths("shutdown-ckpt");
        let store = SqliteStore::open(paths.clone()).await.expect("open store");
        let acct_id = AccountId::new_v7().to_string();

        store
            .write_immediate("write_wal_frame", move |conn| insert_test_account(conn, &acct_id))
            .await
            .expect("insert account");

        let stale = paths.tmp_dir().join("preview.html");
        std::fs::write(&stale, b"<html></html>").expect("write tmp");

        let locked = paths.tmp_dir().join("held.bin");
        let locked_handle = OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .share_mode(0)
            .open(&locked)
            .expect("open locked file");

        store.shutdown().await.expect("shutdown");

        let wal_path = paths.root().join("m41.db-wal");
        if wal_path.exists() {
            assert_eq!(
                std::fs::metadata(&wal_path).expect("wal meta").len(),
                0,
                "WAL must be truncated on shutdown"
            );
        }
        assert!(!stale.exists(), "unlocked tmp file must be deleted");
        assert!(locked.exists(), "exclusively locked file is skipped cleanly");

        drop(locked_handle);
        let _ = File::open(&locked);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn load_snapshot_decodes_populated_accounts_identities_and_defaults() {
        let (root, paths) = temp_paths("snapshot-populated");
        let store = SqliteStore::open(paths).await.expect("open store");

        let acct_icloud = AccountId::new_v7();
        let acct_fastmail = AccountId::new_v7();
        let acct_gmail = AccountId::new_v7();
        let acct_custom = AccountId::new_v7();
        let id_icloud_custom = SenderIdentityId::new_v7();
        let id_icloud_primary = SenderIdentityId::new_v7();
        let id_fastmail = SenderIdentityId::new_v7();

        let a1 = acct_icloud.to_string();
        let a2 = acct_fastmail.to_string();
        let a3 = acct_gmail.to_string();
        let a4 = acct_custom.to_string();
        let i1 = id_icloud_custom.to_string();
        let i2 = id_icloud_primary.to_string();
        let i3 = id_fastmail.to_string();

        store
            .write_immediate("seed_snapshot_rows", move |conn| {
                let rows = [
                    (
                        a1.as_str(),
                        "Personal",
                        "icloud",
                        "imap.mail.me.com",
                        993u16,
                        "implicit_tls",
                        "user@icloud.com",
                        "smtp.mail.me.com",
                        587u16,
                        "required_starttls",
                        "user@icloud.com",
                        1i64,
                        "sender_identity",
                        "1m",
                        1i64,
                        1000i64,
                    ),
                    (
                        a2.as_str(),
                        "Fast",
                        "fastmail",
                        "imap.fastmail.com",
                        993,
                        "implicit_tls",
                        "fast@fastmail.fm",
                        "smtp.fastmail.com",
                        465,
                        "implicit_tls",
                        "fast@fastmail.fm",
                        0,
                        "smtp_auth_user",
                        "15m",
                        0,
                        2000,
                    ),
                    (
                        a3.as_str(),
                        "Gmail",
                        "gmail",
                        "imap.gmail.com",
                        993,
                        "implicit_tls",
                        "g@gmail.com",
                        "smtp.gmail.com",
                        587,
                        "required_starttls",
                        "g@gmail.com",
                        1,
                        "sender_identity",
                        "30m",
                        1,
                        3000,
                    ),
                    (
                        a4.as_str(),
                        "SelfHost",
                        "custom",
                        "mail.custom.test",
                        1993,
                        "required_starttls",
                        "imap_u",
                        "smtp.custom.test",
                        2587,
                        "implicit_tls",
                        "smtp_u",
                        0,
                        "smtp_auth_user",
                        "manual",
                        1,
                        4000,
                    ),
                ];

                for r in rows {
                    conn.execute(
                        "INSERT INTO accounts (
                            account_id, display_name, provider_kind,
                            imap_host, imap_port, imap_tls_mode, imap_username,
                            smtp_host, smtp_port, smtp_tls_mode, smtp_username,
                            auto_saves_sent, envelope_from_mode, sync_interval, notifications_enabled,
                            created_at, created_at_ms, updated_at, updated_at_ms
                        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                                  '2026-11-30T00:00:00Z', ?16, '2026-11-30T00:00:00Z', ?16)",
                        rusqlite::params![
                            r.0, r.1, r.2, r.3, r.4, r.5, r.6, r.7, r.8, r.9, r.10, r.11, r.12, r.13, r.14, r.15
                        ],
                    )?;
                }

                // Insert non-default before default to verify ORDER BY is_default DESC.
                conn.execute(
                    "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                     VALUES (?1, ?2, 'Alias', 'user@icloud.com', 0, '2026-11-30T00:00:00Z', 1001)",
                    rusqlite::params![i2, a1],
                )?;
                conn.execute(
                    "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                     VALUES (?1, ?2, 'M41', 'hello@customdomain.test', 1, '2026-11-30T00:00:00Z', 1002)",
                    rusqlite::params![i1, a1],
                )?;
                conn.execute(
                    "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                     VALUES (?1, ?2, 'Fast', 'fast@fastmail.fm', 1, '2026-11-30T00:00:00Z', 2001)",
                    rusqlite::params![i3, a2],
                )?;

                conn.execute(
                    "UPDATE app_settings SET global_notifications_enabled = 0, default_account_id = ?1, updated_at_ms = 5000 WHERE id = 1",
                    rusqlite::params![a2],
                )?;
                Ok(())
            })
            .await
            .expect("seed snapshot rows");

        let snapshot = store.load_snapshot().await.expect("load populated snapshot");
        assert!(!snapshot.settings.global_notifications_enabled);
        assert_eq!(snapshot.settings.default_account_id, Some(acct_fastmail.clone()));
        assert_eq!(snapshot.settings.updated_at_ms, 5000);
        assert_eq!(snapshot.accounts.len(), 4);

        let first = &snapshot.accounts[0];
        assert_eq!(first.account_id, acct_icloud);
        assert_eq!(first.provider_kind, crate::domain::ProviderKind::ICloud);
        assert_eq!(first.imap_port, 993);
        assert_eq!(first.imap_tls_mode, crate::domain::TlsMode::ImplicitTls);
        assert_eq!(first.smtp_port, 587);
        assert_eq!(first.smtp_tls_mode, crate::domain::TlsMode::RequiredStartTls);
        assert!(first.auto_saves_sent);
        assert_eq!(first.envelope_from_mode, crate::domain::EnvelopeFromMode::SenderIdentity);
        assert_eq!(first.sync_interval, crate::domain::SyncInterval::Minutes1);
        assert_eq!(first.sender_identities.len(), 2);
        assert_eq!(first.sender_identities[0].identity_id, id_icloud_custom);
        assert!(first.sender_identities[0].is_default);
        assert_eq!(first.sender_identities[1].identity_id, id_icloud_primary);
        assert!(!first.sender_identities[1].is_default);

        let second = &snapshot.accounts[1];
        assert_eq!(second.provider_kind, crate::domain::ProviderKind::Fastmail);
        assert_eq!(second.smtp_port, 465);
        assert_eq!(second.smtp_tls_mode, crate::domain::TlsMode::ImplicitTls);
        assert!(!second.auto_saves_sent);
        assert_eq!(second.envelope_from_mode, crate::domain::EnvelopeFromMode::SmtpAuthUser);
        assert_eq!(second.sync_interval, crate::domain::SyncInterval::Minutes15);
        assert!(!second.notifications_enabled);
        assert_eq!(second.sender_identities.len(), 1);
        assert_eq!(second.sender_identities[0].identity_id, id_fastmail);

        assert_eq!(snapshot.accounts[2].provider_kind, crate::domain::ProviderKind::Gmail);
        assert_eq!(snapshot.accounts[2].sync_interval, crate::domain::SyncInterval::Minutes30);
        assert_eq!(snapshot.accounts[3].provider_kind, crate::domain::ProviderKind::Custom);
        assert_eq!(snapshot.accounts[3].imap_port, 1993);
        assert_eq!(snapshot.accounts[3].imap_tls_mode, crate::domain::TlsMode::RequiredStartTls);
        assert_eq!(snapshot.accounts[3].smtp_port, 2587);
        assert_eq!(snapshot.accounts[3].smtp_tls_mode, crate::domain::TlsMode::ImplicitTls);
        assert_eq!(snapshot.accounts[3].sync_interval, crate::domain::SyncInterval::Manual);

        store.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn open_rejects_future_schema_version_and_reopens_v1_without_overwriting_backup() {
        let (root, paths) = temp_paths("schema-ver");
        let store = SqliteStore::open(paths.clone()).await.expect("open clean v1");
        let acct_id = AccountId::new_v7().to_string();
        let acct_clone = acct_id.clone();
        store
            .write_immediate("seed_row", move |conn| insert_test_account(conn, &acct_clone))
            .await
            .expect("seed account");
        store.shutdown().await.expect("shutdown v1");

        std::fs::write(paths.db_backup_path(), b"sentinel-v0-backup").expect("write backup sentinel");

        let reopened = SqliteStore::open(paths.clone()).await.expect("reopen v1");
        assert_eq!(
            std::fs::read(paths.db_backup_path()).expect("read sentinel backup"),
            b"sentinel-v0-backup"
        );
        let snap = reopened.load_snapshot().await.expect("load reopened snapshot");
        assert_eq!(snap.accounts.len(), 1);
        assert_eq!(snap.accounts[0].account_id.as_str(), acct_id);
        reopened.shutdown().await.expect("shutdown reopened");

        {
            let conn = SyncConnection::open(paths.db_path()).expect("open raw db");
            conn.execute_batch("PRAGMA user_version = 2;")
                .expect("set future version");
        }

        let err = match SqliteStore::open(paths.clone()).await {
            Ok(_) => panic!("future schema version 2 must be rejected"),
            Err(err) => err,
        };
        assert_eq!(
            err,
            CoreError::Storage {
                op: "check_schema_version",
                kind: StorageErrorKind::SchemaVersionMismatch
            }
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn write_immediate_rolls_back_when_commit_fails_and_read_pool_drains_on_shutdown() {
        let (root, paths) = temp_paths("commit-drain");
        let store = SqliteStore::open(paths).await.expect("open store");
        let pool = store.read_pool().clone();

        // Force COMMIT failure using an invalid deferred FK constraint so subsequent writes still succeed.
        let acct_id = AccountId::new_v7().to_string();
        let bad_id = AccountId::new_v7().to_string();
        let err = store
            .write_immediate("force_commit_error", move |conn| {
                conn.execute_batch("PRAGMA defer_foreign_keys = ON;")?;
                conn.execute(
                    "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                     VALUES (?1, ?2, 'Orphan', 'orphan@example.test', 1, '2026-11-30T00:00:00Z', 1000)",
                    rusqlite::params![SenderIdentityId::new_v7().to_string(), bad_id],
                )?;
                Ok(())
            })
            .await
            .expect_err("deferred FK failure on COMMIT must fail");
        assert_eq!(
            err,
            CoreError::Storage {
                op: "force_commit_error",
                kind: StorageErrorKind::ConstraintViolation
            }
        );

        store
            .write_immediate("post_commit_error_write", move |conn| {
                insert_test_account(conn, &acct_id)
            })
            .await
            .expect("writer remains usable after COMMIT failure");

        store.shutdown().await.expect("shutdown drains read pool");
        let post_shutdown = pool
            .read("after_shutdown", |conn| conn.query_row("SELECT 1", [], |r| r.get::<_, i64>(0)))
            .await
            .expect_err("closed read pool rejects new reads");
        assert_eq!(
            post_shutdown,
            CoreError::Runtime {
                op: "after_shutdown",
                reason: "read_pool_closed"
            }
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn shutdown_waits_for_inflight_and_cancelled_reads_before_wal_truncate() {
        let (root, paths) = temp_paths("inflight-drain");
        let store = SqliteStore::open(paths.clone()).await.expect("open store");
        let acct_id = AccountId::new_v7().to_string();
        store
            .write_immediate("seed_wal", move |conn| insert_test_account(conn, &acct_id))
            .await
            .expect("seed row");

        // 1) Active read held open across shutdown() start must delay shutdown until it finishes.
        let pool = store.read_pool().clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let read_task = tokio::spawn(async move {
            pool.read("held_read", move |conn| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                conn.query_row("SELECT COUNT(*) FROM accounts", [], |r| r.get::<_, i64>(0))
            })
            .await
        });
        entered_rx.await.expect("read entered blocking closure");

        // 2) Dropped/cancelled read future still running inside spawn_blocking must also block shutdown.
        let pool_cancel = store.read_pool().clone();
        let (cancel_entered_tx, cancel_entered_rx) = tokio::sync::oneshot::channel();
        let (cancel_release_tx, cancel_release_rx) = std::sync::mpsc::channel();
        let mut cancel_pinned = Box::pin(pool_cancel.read("cancelled_read", move |conn| {
            let _ = cancel_entered_tx.send(());
            let _ = cancel_release_rx.recv();
            conn.query_row("SELECT COUNT(*) FROM accounts", [], |r| r.get::<_, i64>(0))
        }));
        tokio::select! {
            _ = &mut cancel_pinned => panic!("cancelled_read returned before release"),
            res = cancel_entered_rx => res.expect("cancelled read entered blocking closure"),
        }
        drop(cancel_pinned);

        let mut shutdown_handle = tokio::spawn(store.shutdown());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(60), &mut shutdown_handle)
                .await
                .is_err(),
            "shutdown must wait while active and cancelled spawn_blocking reads hold permits"
        );

        release_tx.send(()).expect("release held read");
        assert_eq!(read_task.await.expect("join read").expect("read ok"), 1);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(60), &mut shutdown_handle)
                .await
                .is_err(),
            "shutdown must still wait for cancelled read's spawn_blocking closure"
        );

        cancel_release_tx.send(()).expect("release cancelled read");
        shutdown_handle
            .await
            .expect("join shutdown")
            .expect("shutdown succeeds without SQLITE_BUSY");

        let wal_path = paths.root().join("m41.db-wal");
        if wal_path.exists() {
            assert_eq!(std::fs::metadata(&wal_path).expect("wal meta").len(), 0);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn pre_migration_checkpoints_wal_frames_into_backup() {
        let (root, paths) = temp_paths("pre-mig-wal");
        paths.ensure_protected_dirs().expect("dirs");

        // Hold a read-only snapshot while closing the writer so committed WAL frames remain in m41.db-wal.
        {
            let writer = SyncConnection::open(paths.db_path()).expect("open v0 writer");
            writer
                .execute_batch(
                    "PRAGMA journal_mode = WAL;\n\
                     PRAGMA wal_autocheckpoint = 0;\n\
                     CREATE TABLE legacy_wal (body TEXT);\n\
                     PRAGMA user_version = 0;",
                )
                .expect("init wal v0");

            let reader = SyncConnection::open_with_flags(
                paths.db_path(),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .expect("open snapshot reader");
            reader
                .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM legacy_wal;")
                .expect("pin wal snapshot");

            writer
                .execute("INSERT INTO legacy_wal (body) VALUES ('wal-frame-row')", [])
                .expect("insert into wal");
            drop(writer);
            drop(reader);
        }

        let wal_path = paths.root().join("m41.db-wal");
        assert!(
            wal_path.exists() && std::fs::metadata(&wal_path).expect("wal meta").len() > 0,
            "seed must leave uncheckpointed frames in m41.db-wal before open"
        );

        let store = SqliteStore::open(paths.clone()).await.expect("open and migrate");
        let bak_conn = SyncConnection::open_with_flags(
            paths.db_backup_path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open m41.db.bak");
        let backed_up: String = bak_conn
            .query_row("SELECT body FROM legacy_wal", [], |r| r.get(0))
            .expect("wal frame must have been checkpointed into m41.db.bak");
        assert_eq!(backed_up, "wal-frame-row");
        drop(bak_conn);

        store.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn update_account_connection_preserves_identities_and_quirks_or_applies_new_provider_defaults()
    {
        use super::{NewAccountRecord, UpdateAccountConnectionRecord};
        use crate::domain::{EnvelopeFromMode, ProviderKind, SyncInterval, TlsMode};

        let (root, paths) = temp_paths("update-conn");
        let store = SqliteStore::open(paths).await.expect("open store");

        let acct_id = AccountId::new_v7();
        let ident_id = SenderIdentityId::new_v7();
        let inserted = store
            .insert_account_with_default_identity(NewAccountRecord {
                account_id: acct_id.clone(),
                default_identity_id: ident_id.clone(),
                display_name: String::from("Personal"),
                identity_display_name: String::from("Personal"),
                from_email: String::from("hello@m41domain.example"),
                provider_kind: ProviderKind::ICloud,
                imap_host: String::from("imap.mail.me.com"),
                imap_port: 993,
                imap_tls_mode: TlsMode::ImplicitTls,
                imap_username: String::from("alice"),
                smtp_host: String::from("smtp.mail.me.com"),
                smtp_port: 587,
                smtp_tls_mode: TlsMode::RequiredStartTls,
                smtp_username: String::from("alice@icloud.com"),
                auto_saves_sent: true,
                envelope_from_mode: EnvelopeFromMode::SmtpAuthUser,
                sync_interval: SyncInterval::Minutes15,
                notifications_enabled: false,
            })
            .await
            .expect("insert account");
        assert_eq!(inserted.envelope_from_mode, EnvelopeFromMode::SmtpAuthUser);

        assert!(
            store
                .load_account_summary(&AccountId::new_v7())
                .await
                .expect("missing lookup")
                .is_none()
        );
        assert_eq!(
            store
                .load_account_summary(&acct_id)
                .await
                .expect("existing lookup")
                .expect("some summary"),
            inserted
        );

        // Same provider_kind preserves existing envelope_from_mode/auto_saves_sent and sender_identities.
        let same_provider = store
            .update_account_connection(UpdateAccountConnectionRecord {
                account_id: acct_id.clone(),
                display_name: String::from("Personal Updated"),
                provider_kind: ProviderKind::ICloud,
                imap_host: String::from("imap2.mail.me.com"),
                imap_port: 1993,
                imap_tls_mode: TlsMode::RequiredStartTls,
                imap_username: String::from("alice-new"),
                smtp_host: String::from("smtp2.mail.me.com"),
                smtp_port: 2587,
                smtp_tls_mode: TlsMode::ImplicitTls,
                smtp_username: String::from("alice2@icloud.com"),
            })
            .await
            .expect("update same provider");
        assert_eq!(same_provider.display_name, "Personal Updated");
        assert_eq!(same_provider.imap_host, "imap2.mail.me.com");
        assert_eq!(same_provider.imap_port, 1993);
        assert_eq!(same_provider.imap_tls_mode, TlsMode::RequiredStartTls);
        assert_eq!(same_provider.imap_username, "alice-new");
        assert_eq!(same_provider.smtp_host, "smtp2.mail.me.com");
        assert_eq!(same_provider.smtp_port, 2587);
        assert_eq!(same_provider.smtp_tls_mode, TlsMode::ImplicitTls);
        assert_eq!(same_provider.smtp_username, "alice2@icloud.com");
        assert!(same_provider.auto_saves_sent);
        assert_eq!(same_provider.envelope_from_mode, EnvelopeFromMode::SmtpAuthUser);
        assert_eq!(same_provider.sync_interval, SyncInterval::Minutes15);
        assert!(!same_provider.notifications_enabled);
        assert_eq!(same_provider.sender_identities.len(), 1);
        assert_eq!(same_provider.sender_identities[0].identity_id, ident_id);
        assert_eq!(
            same_provider.sender_identities[0].email_address,
            "hello@m41domain.example"
        );
        assert_eq!(
            store
                .load_account_summary(&acct_id)
                .await
                .expect("round-trip same provider")
                .expect("some summary"),
            same_provider
        );

        // Switching provider_kind applies preset_for(Fastmail) defaults while still preserving sender_identities.
        let switched = store
            .update_account_connection(UpdateAccountConnectionRecord {
                account_id: acct_id.clone(),
                display_name: String::from("Fastmail"),
                provider_kind: ProviderKind::Fastmail,
                imap_host: String::from("imap.fastmail.com"),
                imap_port: 993,
                imap_tls_mode: TlsMode::ImplicitTls,
                imap_username: String::from("alice@fastmail.fm"),
                smtp_host: String::from("smtp.fastmail.com"),
                smtp_port: 465,
                smtp_tls_mode: TlsMode::ImplicitTls,
                smtp_username: String::from("alice@fastmail.fm"),
            })
            .await
            .expect("switch provider");
        assert_eq!(switched.provider_kind, ProviderKind::Fastmail);
        assert_eq!(switched.smtp_host, "smtp.fastmail.com");
        assert_eq!(switched.smtp_port, 465);
        assert_eq!(switched.smtp_tls_mode, TlsMode::ImplicitTls);
        assert!(!switched.auto_saves_sent);
        assert_eq!(switched.envelope_from_mode, EnvelopeFromMode::SenderIdentity);
        assert_eq!(switched.sender_identities.len(), 1);
        assert_eq!(switched.sender_identities[0].identity_id, ident_id);
        assert_eq!(
            store
                .load_account_summary(&acct_id)
                .await
                .expect("round-trip switched provider")
                .expect("some summary"),
            switched
        );

        // Unknown account_id returns Validation("Account not found").
        let missing = store
            .update_account_connection(UpdateAccountConnectionRecord {
                account_id: AccountId::new_v7(),
                display_name: String::from("Ghost"),
                provider_kind: ProviderKind::Custom,
                imap_host: String::from("imap.example.test"),
                imap_port: 993,
                imap_tls_mode: TlsMode::ImplicitTls,
                imap_username: String::from("u"),
                smtp_host: String::from("smtp.example.test"),
                smtp_port: 587,
                smtp_tls_mode: TlsMode::RequiredStartTls,
                smtp_username: String::from("u"),
            })
            .await
            .expect_err("unknown account must fail");
        assert_eq!(missing, CoreError::Validation("Account not found"));

        store.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn apply_account_preference_update_enforces_identity_invariants_atomically() {
        use super::NewAccountRecord;
        use crate::domain::{
            AccountPreferenceUpdate, EnvelopeFromMode, ProviderKind, SyncInterval, TlsMode,
        };

        let (root, paths) = temp_paths("ident-prefs");
        let store = SqliteStore::open(paths.clone()).await.expect("open store");

        let acct_a = AccountId::new_v7();
        let ident_a1 = SenderIdentityId::new_v7();
        let acct_b = AccountId::new_v7();
        let ident_b1 = SenderIdentityId::new_v7();

        for (acct_id, ident_id, email) in [
            (&acct_a, &ident_a1, "primary@domain-a.example"),
            (&acct_b, &ident_b1, "primary@domain-b.example"),
        ] {
            store
                .insert_account_with_default_identity(NewAccountRecord {
                    account_id: acct_id.clone(),
                    default_identity_id: ident_id.clone(),
                    display_name: String::from("User"),
                    identity_display_name: String::from("User"),
                    from_email: email.to_owned(),
                    provider_kind: ProviderKind::ICloud,
                    imap_host: String::from("imap.mail.me.com"),
                    imap_port: 993,
                    imap_tls_mode: TlsMode::ImplicitTls,
                    imap_username: String::from("login-user"),
                    smtp_host: String::from("smtp.mail.me.com"),
                    smtp_port: 587,
                    smtp_tls_mode: TlsMode::RequiredStartTls,
                    smtp_username: String::from("login-user@icloud.com"),
                    auto_saves_sent: true,
                    envelope_from_mode: EnvelopeFromMode::SenderIdentity,
                    sync_interval: SyncInterval::Minutes5,
                    notifications_enabled: true,
                })
                .await
                .expect("seed account");
        }

        // Unknown account_id rejected across all preference mutations before touching sender_identities.
        let unknown_acct = AccountId::new_v7();
        assert_eq!(
            store
                .apply_account_preference_update(
                    &unknown_acct,
                    AccountPreferenceUpdate::AddSenderIdentity {
                        display_name: String::from("Ghost"),
                        email_address: String::from("ghost@custom.example"),
                    },
                )
                .await
                .unwrap_err(),
            CoreError::Validation("Account not found")
        );
        assert_eq!(
            store
                .apply_account_preference_update(
                    &unknown_acct,
                    AccountPreferenceUpdate::SetDefaultSenderIdentity {
                        identity_id: ident_a1.clone(),
                    },
                )
                .await
                .unwrap_err(),
            CoreError::Validation("Account not found")
        );
        assert_eq!(
            store
                .apply_account_preference_update(
                    &unknown_acct,
                    AccountPreferenceUpdate::DeleteSenderIdentity {
                        identity_id: ident_a1.clone(),
                        promote_default_to: None,
                    },
                )
                .await
                .unwrap_err(),
            CoreError::Validation("Account not found")
        );

        // Cannot delete sole sender identity.
        assert_eq!(
            store
                .apply_account_preference_update(
                    &acct_a,
                    AccountPreferenceUpdate::DeleteSenderIdentity {
                        identity_id: ident_a1.clone(),
                        promote_default_to: None,
                    },
                )
                .await
                .unwrap_err(),
            CoreError::Validation("Cannot delete sole sender identity")
        );

        // Add non-default custom-domain identity without mutating auth usernames.
        let added = store
            .apply_account_preference_update(
                &acct_a,
                AccountPreferenceUpdate::AddSenderIdentity {
                    display_name: String::from("  Support  "),
                    email_address: String::from(" support@custom.example "),
                },
            )
            .await
            .expect("add identity");
        assert_eq!(added.imap_username, "login-user");
        assert_eq!(added.smtp_username, "login-user@icloud.com");
        assert_eq!(added.sender_identities.len(), 2);
        assert!(added.sender_identities[0].is_default);
        assert_eq!(added.sender_identities[0].identity_id, ident_a1);
        let ident_a2 = added.sender_identities[1].identity_id.clone();
        assert!(!added.sender_identities[1].is_default);
        assert_eq!(added.sender_identities[1].display_name, "Support");
        assert_eq!(added.sender_identities[1].email_address, "support@custom.example");

        // Cross-account or unknown identity_id rejected on SetDefaultSenderIdentity.
        assert_eq!(
            store
                .apply_account_preference_update(
                    &acct_a,
                    AccountPreferenceUpdate::SetDefaultSenderIdentity {
                        identity_id: ident_b1.clone(),
                    },
                )
                .await
                .unwrap_err(),
            CoreError::Validation("Sender identity not found")
        );
        assert_eq!(
            store
                .apply_account_preference_update(
                    &acct_a,
                    AccountPreferenceUpdate::SetDefaultSenderIdentity {
                        identity_id: SenderIdentityId::new_v7(),
                    },
                )
                .await
                .unwrap_err(),
            CoreError::Validation("Sender identity not found")
        );

        // Cross-account and unknown DeleteSenderIdentity rejected leaving acct_b untouched.
        assert_eq!(
            store
                .apply_account_preference_update(
                    &acct_a,
                    AccountPreferenceUpdate::DeleteSenderIdentity {
                        identity_id: ident_b1.clone(),
                        promote_default_to: None,
                    },
                )
                .await
                .unwrap_err(),
            CoreError::Validation("Sender identity not found")
        );
        assert_eq!(
            store
                .apply_account_preference_update(
                    &acct_a,
                    AccountPreferenceUpdate::DeleteSenderIdentity {
                        identity_id: SenderIdentityId::new_v7(),
                        promote_default_to: None,
                    },
                )
                .await
                .unwrap_err(),
            CoreError::Validation("Sender identity not found")
        );
        let acct_b_summary = store
            .load_account_summary(&acct_b)
            .await
            .expect("load acct_b")
            .expect("acct_b exists");
        assert_eq!(acct_b_summary.sender_identities.len(), 1);
        assert_eq!(acct_b_summary.sender_identities[0].identity_id, ident_b1);
        assert!(acct_b_summary.sender_identities[0].is_default);

        // Mid-transaction trigger failure on promoting default proves write_immediate_core rolls back
        // cleanly on BOTH SetDefaultSenderIdentity and default DeleteSenderIdentity + promote.
        {
            let conn = SyncConnection::open(paths.db_path()).expect("open db for trigger");
            conn.execute_batch(
                "CREATE TRIGGER fail_promote_default BEFORE UPDATE ON sender_identities
                 WHEN NEW.is_default = 1
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated promote failure');
                 END;",
            )
            .expect("install promote trigger");
        }
        assert_eq!(
            store
                .apply_account_preference_update(
                    &acct_a,
                    AccountPreferenceUpdate::SetDefaultSenderIdentity {
                        identity_id: ident_a2.clone(),
                    },
                )
                .await
                .unwrap_err(),
            CoreError::Storage {
                op: "apply_account_preference_update",
                kind: StorageErrorKind::ConstraintViolation,
            }
        );
        let after_failed_switch = store
            .load_account_summary(&acct_a)
            .await
            .expect("load after failed switch")
            .expect("acct_a");
        assert_eq!(after_failed_switch.sender_identities.len(), 2);
        assert_eq!(after_failed_switch.sender_identities[0].identity_id, ident_a1);
        assert!(after_failed_switch.sender_identities[0].is_default);

        assert_eq!(
            store
                .apply_account_preference_update(
                    &acct_a,
                    AccountPreferenceUpdate::DeleteSenderIdentity {
                        identity_id: ident_a1.clone(),
                        promote_default_to: Some(ident_a2.clone()),
                    },
                )
                .await
                .unwrap_err(),
            CoreError::Storage {
                op: "apply_account_preference_update",
                kind: StorageErrorKind::ConstraintViolation,
            }
        );
        let after_failed_del = store
            .load_account_summary(&acct_a)
            .await
            .expect("load after failed promote delete")
            .expect("acct_a");
        assert_eq!(after_failed_del.sender_identities.len(), 2);
        assert_eq!(after_failed_del.sender_identities[0].identity_id, ident_a1);
        assert!(after_failed_del.sender_identities[0].is_default);
        {
            let conn = SyncConnection::open(paths.db_path()).expect("open db to drop trigger");
            conn.execute_batch("DROP TRIGGER fail_promote_default;")
                .expect("drop promote trigger");
        }

        // Switch default atomically to ident_a2.
        let switched = store
            .apply_account_preference_update(
                &acct_a,
                AccountPreferenceUpdate::SetDefaultSenderIdentity {
                    identity_id: ident_a2.clone(),
                },
            )
            .await
            .expect("switch default");
        assert_eq!(switched.sender_identities[0].identity_id, ident_a2);
        assert!(switched.sender_identities[0].is_default);
        assert_eq!(switched.sender_identities[1].identity_id, ident_a1);
        assert!(!switched.sender_identities[1].is_default);

        // Deleting default identity without promotion is rejected.
        assert_eq!(
            store
                .apply_account_preference_update(
                    &acct_a,
                    AccountPreferenceUpdate::DeleteSenderIdentity {
                        identity_id: ident_a2.clone(),
                        promote_default_to: None,
                    },
                )
                .await
                .unwrap_err(),
            CoreError::Validation("Cannot delete default sender identity")
        );

        // Self-promotion and cross-account promotion are rejected without mutating DB.
        assert_eq!(
            store
                .apply_account_preference_update(
                    &acct_a,
                    AccountPreferenceUpdate::DeleteSenderIdentity {
                        identity_id: ident_a2.clone(),
                        promote_default_to: Some(ident_a2.clone()),
                    },
                )
                .await
                .unwrap_err(),
            CoreError::Validation("Cannot promote deleted sender identity")
        );
        assert_eq!(
            store
                .apply_account_preference_update(
                    &acct_a,
                    AccountPreferenceUpdate::DeleteSenderIdentity {
                        identity_id: ident_a2.clone(),
                        promote_default_to: Some(ident_b1.clone()),
                    },
                )
                .await
                .unwrap_err(),
            CoreError::Validation("Sender identity not found")
        );

        // Atomic delete-default + promote ident_a1 succeeds in one transaction.
        let promoted = store
            .apply_account_preference_update(
                &acct_a,
                AccountPreferenceUpdate::DeleteSenderIdentity {
                    identity_id: ident_a2,
                    promote_default_to: Some(ident_a1.clone()),
                },
            )
            .await
            .expect("atomic promote and delete");
        assert_eq!(promoted.sender_identities.len(), 1);
        assert_eq!(promoted.sender_identities[0].identity_id, ident_a1);
        assert!(promoted.sender_identities[0].is_default);

        // Add third & fourth identities to test non-default DeleteSenderIdentity with promote_default_to.
        let with_third = store
            .apply_account_preference_update(
                &acct_a,
                AccountPreferenceUpdate::AddSenderIdentity {
                    display_name: String::from("Billing"),
                    email_address: String::from("billing@custom.example"),
                },
            )
            .await
            .expect("add third");
        let ident_a3 = with_third.sender_identities[1].identity_id.clone();

        let with_fourth = store
            .apply_account_preference_update(
                &acct_a,
                AccountPreferenceUpdate::AddSenderIdentity {
                    display_name: String::from("Sales"),
                    email_address: String::from("sales@custom.example"),
                },
            )
            .await
            .expect("add fourth");
        let ident_a4 = with_fourth
            .sender_identities
            .iter()
            .find(|id| id.email_address == "sales@custom.example")
            .expect("sales identity")
            .identity_id
            .clone();

        // Force identical created_at_ms on non-default siblings to verify deterministic identity_id ASC tie-breaking.
        {
            let conn = SyncConnection::open(paths.db_path()).expect("open db for tie test");
            conn.execute(
                "UPDATE sender_identities SET created_at_ms = 5000 WHERE identity_id IN (?1, ?2)",
                rusqlite::params![ident_a3.as_str(), ident_a4.as_str()],
            )
            .expect("set tied created_at_ms");
        }
        let mut expected_siblings = vec![ident_a3.clone(), ident_a4.clone()];
        expected_siblings.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        let expected_order = vec![
            ident_a1.clone(),
            expected_siblings[0].clone(),
            expected_siblings[1].clone(),
        ];
        let summary_tied = store
            .load_account_summary(&acct_a)
            .await
            .expect("load tied summary")
            .expect("acct_a summary");
        let summary_ids: Vec<_> = summary_tied
            .sender_identities
            .iter()
            .map(|id| id.identity_id.clone())
            .collect();
        assert_eq!(summary_ids, expected_order);
        let snap_tied = store.load_snapshot().await.expect("load tied snapshot");
        let snap_ids: Vec<_> = snap_tied
            .accounts
            .iter()
            .find(|a| a.account_id == acct_a)
            .expect("acct_a in snap")
            .sender_identities
            .iter()
            .map(|id| id.identity_id.clone())
            .collect();
        assert_eq!(snap_ids, expected_order);

        // Non-default delete rejects self-promotion and cross-account promotion.
        assert_eq!(
            store
                .apply_account_preference_update(
                    &acct_a,
                    AccountPreferenceUpdate::DeleteSenderIdentity {
                        identity_id: ident_a3.clone(),
                        promote_default_to: Some(ident_a3.clone()),
                    },
                )
                .await
                .unwrap_err(),
            CoreError::Validation("Cannot promote deleted sender identity")
        );
        assert_eq!(
            store
                .apply_account_preference_update(
                    &acct_a,
                    AccountPreferenceUpdate::DeleteSenderIdentity {
                        identity_id: ident_a3.clone(),
                        promote_default_to: Some(ident_b1),
                    },
                )
                .await
                .unwrap_err(),
            CoreError::Validation("Sender identity not found")
        );

        // Non-default delete with valid promote_default_to deletes target and promotes sibling atomically.
        let after_non_default_promote = store
            .apply_account_preference_update(
                &acct_a,
                AccountPreferenceUpdate::DeleteSenderIdentity {
                    identity_id: ident_a3,
                    promote_default_to: Some(ident_a4.clone()),
                },
            )
            .await
            .expect("delete non-default with valid promotion");
        assert_eq!(after_non_default_promote.sender_identities.len(), 2);
        assert_eq!(after_non_default_promote.sender_identities[0].identity_id, ident_a4);
        assert!(after_non_default_promote.sender_identities[0].is_default);
        assert_eq!(after_non_default_promote.sender_identities[1].identity_id, ident_a1);
        assert!(!after_non_default_promote.sender_identities[1].is_default);

        // Direct non-default delete (promote_default_to: None) leaves current default intact.
        let after_del = store
            .apply_account_preference_update(
                &acct_a,
                AccountPreferenceUpdate::DeleteSenderIdentity {
                    identity_id: ident_a1,
                    promote_default_to: None,
                },
            )
            .await
            .expect("delete non-default");
        assert_eq!(after_del.sender_identities.len(), 1);
        assert_eq!(after_del.sender_identities[0].identity_id, ident_a4);
        assert!(after_del.sender_identities[0].is_default);

        store.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn inspect_account_removal_returns_zero_before_epic4_tables_and_counts_when_present() {
        let (root, paths) = temp_paths("inspect-removal");
        let store = SqliteStore::open(paths.clone()).await.expect("open store");

        let acct_a = AccountId::new_v7();
        let acct_b = AccountId::new_v7();
        let acct_a_str = acct_a.as_str().to_owned();
        let acct_b_str = acct_b.as_str().to_owned();

        store
            .write_immediate("seed_two_accounts", move |conn| {
                insert_test_account(conn, &acct_a_str)?;
                insert_test_account(conn, &acct_b_str)?;
                conn.execute(
                    "UPDATE accounts SET display_name = 'Alpha' WHERE account_id = ?1",
                    rusqlite::params![acct_a_str],
                )?;
                Ok(())
            })
            .await
            .expect("seed accounts");

        // Unknown account rejected cleanly with CoreError::Validation("Account not found").
        assert_eq!(
            store
                .inspect_account_removal(&AccountId::new_v7())
                .await
                .unwrap_err(),
            CoreError::Validation("Account not found")
        );

        // On clean v1 DB (no local_drafts / outbox_items tables), returns exact 0 counts without mutating DB.
        let v1_inspection = store
            .inspect_account_removal(&acct_a)
            .await
            .expect("inspect v1 account");
        assert_eq!(v1_inspection.account_id, acct_a);
        assert_eq!(v1_inspection.display_name, "Alpha");
        assert_eq!(v1_inspection.unsent_drafts_count, 0);
        assert_eq!(v1_inspection.pending_outbox_count, 0);

        // Simulate future Epic 4 tables with rows across target and other accounts plus Sent vs non-Sent states.
        let acct_a_str = acct_a.as_str().to_owned();
        let acct_b_str = acct_b.as_str().to_owned();
        store
            .write_immediate("seed_epic4_tables", move |conn| {
                conn.execute_batch(
                    "CREATE TABLE local_drafts (
                         draft_id TEXT PRIMARY KEY,
                         account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE
                     );
                     CREATE TABLE outbox_items (
                         outbox_id TEXT PRIMARY KEY,
                         account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
                         state TEXT NOT NULL
                     );",
                )?;
                conn.execute(
                    "INSERT INTO local_drafts (draft_id, account_id) VALUES ('d1', ?1), ('d2', ?1), ('d3', ?2)",
                    rusqlite::params![acct_a_str, acct_b_str],
                )?;
                conn.execute(
                    "INSERT INTO outbox_items (outbox_id, account_id, state) VALUES
                         ('o1', ?1, 'Pending'),
                         ('o2', ?1, 'Failed'),
                         ('o3', ?1, 'Uncertain'),
                         ('o4', ?1, 'Sent'),
                         ('o5', ?2, 'Pending')",
                    rusqlite::params![acct_a_str, acct_b_str],
                )?;
                Ok(())
            })
            .await
            .expect("seed epic4 tables");

        let populated = store
            .inspect_account_removal(&acct_a)
            .await
            .expect("inspect populated");
        assert_eq!(populated.account_id, acct_a);
        assert_eq!(populated.display_name, "Alpha");
        assert_eq!(populated.unsent_drafts_count, 2);
        assert_eq!(populated.pending_outbox_count, 3);

        // Other account still has its own exact counts.
        let other = store
            .inspect_account_removal(&acct_b)
            .await
            .expect("inspect other");
        assert_eq!(other.unsent_drafts_count, 1);
        assert_eq!(other.pending_outbox_count, 1);

        store.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn delete_account_cascades_identities_and_reassigns_default_to_oldest_or_null() {
        let (root, paths) = temp_paths("delete-account");
        let store = SqliteStore::open(paths.clone()).await.expect("open store");

        let acct_a = AccountId::new_v7();
        let acct_b = AccountId::new_v7();
        let acct_c = AccountId::new_v7();
        let acct_d = AccountId::new_v7();
        let ident_a = SenderIdentityId::new_v7();
        let ident_b = SenderIdentityId::new_v7();
        let ident_c = SenderIdentityId::new_v7();
        let ident_d = SenderIdentityId::new_v7();

        let acct_a_str = acct_a.as_str().to_owned();
        let acct_b_str = acct_b.as_str().to_owned();
        let acct_c_str = acct_c.as_str().to_owned();
        let acct_d_str = acct_d.as_str().to_owned();
        let ident_a_str = ident_a.as_str().to_owned();
        let ident_b_str = ident_b.as_str().to_owned();
        let ident_c_str = ident_c.as_str().to_owned();
        let ident_d_str = ident_d.as_str().to_owned();

        store
            .write_immediate("seed_multi_accounts", move |conn| {
                insert_test_account(conn, &acct_a_str)?;
                insert_test_account(conn, &acct_b_str)?;
                insert_test_account(conn, &acct_c_str)?;
                insert_test_account(conn, &acct_d_str)?;
                conn.execute(
                    "UPDATE accounts SET created_at_ms = 1000, display_name = 'First' WHERE account_id = ?1",
                    rusqlite::params![acct_a_str],
                )?;
                conn.execute(
                    "UPDATE accounts SET created_at_ms = 2000, display_name = 'Second' WHERE account_id = ?1",
                    rusqlite::params![acct_b_str],
                )?;
                conn.execute(
                    "UPDATE accounts SET created_at_ms = 3000, display_name = 'Third' WHERE account_id = ?1",
                    rusqlite::params![acct_c_str],
                )?;
                conn.execute(
                    "UPDATE accounts SET created_at_ms = 4000, display_name = 'Fourth' WHERE account_id = ?1",
                    rusqlite::params![acct_d_str],
                )?;
                conn.execute(
                    "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                     VALUES (?1, ?2, 'First', 'first@example.test', 1, '2026-12-01T00:00:00Z', 1000)",
                    rusqlite::params![ident_a_str, acct_a_str],
                )?;
                conn.execute(
                    "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                     VALUES (?1, ?2, 'Second', 'second@example.test', 1, '2026-12-01T00:00:00Z', 2000)",
                    rusqlite::params![ident_b_str, acct_b_str],
                )?;
                conn.execute(
                    "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                     VALUES (?1, ?2, 'Third', 'third@example.test', 1, '2026-12-01T00:00:00Z', 3000)",
                    rusqlite::params![ident_c_str, acct_c_str],
                )?;
                conn.execute(
                    "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                     VALUES (?1, ?2, 'Fourth', 'fourth@example.test', 1, '2026-12-01T00:00:00Z', 4000)",
                    rusqlite::params![ident_d_str, acct_d_str],
                )?;
                // Set C (non-oldest) as default so non-default removal and oldest-promotion are both verified.
                conn.execute(
                    "UPDATE app_settings SET default_account_id = ?1, updated_at_ms = 3000 WHERE id = 1",
                    rusqlite::params![acct_c_str],
                )?;
                Ok(())
            })
            .await
            .expect("seed accounts");

        // Deleting unknown account fails with Validation("Account not found").
        assert_eq!(
            store.delete_account(&AccountId::new_v7()).await.unwrap_err(),
            CoreError::Validation("Account not found")
        );

        // Deleting non-default account B preserves default_account_id = Some(C) and cascades B's identities.
        store.delete_account(&acct_b).await.expect("delete non-default B");
        let snap_after_b = store.load_snapshot().await.expect("snap after B");
        assert_eq!(snap_after_b.accounts.len(), 3);
        assert_eq!(snap_after_b.settings.default_account_id, Some(acct_c.clone()));
        let remaining_b_idents: i64 = store
            .read_pool()
            .read("check_cascade_b", {
                let id = acct_b.as_str().to_owned();
                move |conn| {
                    conn.query_row(
                        "SELECT COUNT(*) FROM sender_identities WHERE account_id = ?1",
                        rusqlite::params![id],
                        |r| r.get(0),
                    )
                }
            })
            .await
            .expect("count B identities");
        assert_eq!(remaining_b_idents, 0);

        // Deleting default account C when 2+ accounts remain (A oldest=1000, D newest=4000)
        // cascades C's identities and promotes oldest remaining account A.
        store.delete_account(&acct_c).await.expect("delete default C");
        let snap_after_c = store.load_snapshot().await.expect("snap after C");
        assert_eq!(snap_after_c.accounts.len(), 2);
        assert_eq!(snap_after_c.accounts[0].account_id, acct_a);
        assert_eq!(snap_after_c.accounts[1].account_id, acct_d);
        assert_eq!(snap_after_c.settings.default_account_id, Some(acct_a.clone()));
        let remaining_c_idents: i64 = store
            .read_pool()
            .read("check_cascade_c", {
                let id = acct_c.as_str().to_owned();
                move |conn| {
                    conn.query_row(
                        "SELECT COUNT(*) FROM sender_identities WHERE account_id = ?1",
                        rusqlite::params![id],
                        |r| r.get(0),
                    )
                }
            })
            .await
            .expect("count C identities");
        assert_eq!(remaining_c_idents, 0);

        // Deleting default account A promotes sole remaining account D.
        store.delete_account(&acct_a).await.expect("delete default A");
        let snap_after_a = store.load_snapshot().await.expect("snap after A");
        assert_eq!(snap_after_a.accounts.len(), 1);
        assert_eq!(snap_after_a.accounts[0].account_id, acct_d);
        assert_eq!(snap_after_a.accounts[0].sender_identities.len(), 1);
        assert_eq!(snap_after_a.settings.default_account_id, Some(acct_d.clone()));

        // Removing last remaining account D sets default_account_id = NULL.
        store.delete_account(&acct_d).await.expect("delete last D");
        let snap_after_d = store.load_snapshot().await.expect("snap after D");
        assert!(snap_after_d.accounts.is_empty());
        assert_eq!(snap_after_d.settings.default_account_id, None);

        store.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }
}
