//! Transactional SQLite queries for folder mappings, 90-day message ingestion, JWZ-lite merges, and blob GC.

mod ingest;
mod threading;

use std::collections::{HashMap, HashSet};

use jiff::Timestamp;
use rusqlite::{Connection as SyncConnection, OptionalExtension};

use super::SqliteStore;
use crate::domain::{
    AccountId, FolderMapping, FolderMappingSource, MessageId, OutboxId, ProviderKind,
    StandardFolder, ThreadId, canonical_remote_folder_name,
};
use crate::error::CoreError;
use crate::sync::folders::{RemoteMailbox, resolve_folder_mappings};
use crate::sync::ingest::BodyState;
use crate::sync::notify::NotificationSettings;

pub(crate) use ingest::{
    clear_non_pending_folder_messages_sync, upgrade_message_headers_only_to_cached_sync,
};
use threading::{RfcIdAliasMap, normalize_rfc_id_key};
pub(crate) use threading::{decode_json_string_list, recompute_thread_aggregates_sync};

/// Per-folder sync cursor loaded from `folder_mappings`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSyncCursor {
    pub standard_folder: StandardFolder,
    pub remote_folder_name: String,
    pub uidvalidity: Option<u32>,
    pub last_synced_uid: Option<u32>,
}

/// Lossless merge notification returned from `ingest_parsed_messages`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadMergeRecord {
    pub account_id: AccountId,
    pub surviving_thread_id: ThreadId,
    pub merged_thread_ids: Vec<ThreadId>,
}

/// Outcome of a transactional message ingestion batch.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct IngestOutcome {
    pub inserted: usize,
    pub updated: usize,
    pub merges: Vec<ThreadMergeRecord>,
    /// Parsed `message_id`s rebound onto detached rows; inline blobs written under them are orphans.
    pub orphaned_parsed_ids: Vec<MessageId>,
    /// True when at least one queued `pending_ops` row was rebound to a concrete UID during ingest.
    pub rebound_pending_ops: bool,
    /// `Uncertain` outbox rows deleted because the provider Sent copy arrived; purge their blobs.
    pub reconciled_outbox_ids: Vec<OutboxId>,
}

impl SqliteStore {
    /// Lists all `(account_id, message_id, blob_uuid)` tuples currently referenced by `attachments`.
    pub async fn list_referenced_blobs(
        &self,
    ) -> Result<HashSet<(String, String, String)>, CoreError> {
        self.read_pool
            .read("list_referenced_blobs", |conn| {
                let mut stmt = conn.prepare(
                    "SELECT account_id, message_id, blob_uuid \
                     FROM attachments WHERE blob_uuid IS NOT NULL",
                )?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<HashSet<_>>>()?;
                Ok(rows)
            })
            .await
    }

    /// Loads current manual folder overrides for `account_id`.
    pub async fn load_manual_folder_overrides(
        &self,
        account_id: &AccountId,
    ) -> Result<HashMap<StandardFolder, String>, CoreError> {
        let acct_id = account_id.clone();
        self.read_pool
            .read("load_manual_folder_overrides", move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT standard_folder, remote_folder_name \
                     FROM folder_mappings \
                     WHERE account_id = ?1 AND source = 'manual_override'",
                )?;
                let mut map = HashMap::new();
                let mut rows = stmt.query(rusqlite::params![acct_id.as_str()])?;
                while let Some(row) = rows.next()? {
                    let sf_raw: String = row.get(0)?;
                    let remote: String = row.get(1)?;
                    if let Ok(sf) = StandardFolder::from_db_str(&sf_raw) {
                        map.insert(sf, remote);
                    }
                }
                Ok(map)
            })
            .await
    }

    /// Persists discovered remote mailboxes and atomically resolves + persists `folder_mappings`
    /// from the live `manual_override` rows inside one `BEGIN IMMEDIATE` transaction, preserving
    /// sync cursors for unchanged folder names and clearing stale non-pending rows on remap.
    pub async fn persist_folder_discovery(
        &self,
        account_id: &AccountId,
        provider_kind: ProviderKind,
        discovered: Vec<RemoteMailbox>,
    ) -> Result<Vec<FolderSyncCursor>, CoreError> {
        let acct_id = account_id.clone();
        let now_ms = Timestamp::now().as_millisecond();

        self.write_immediate_core("persist_folder_discovery", move |conn| {
            // 1. Replace discovered remote_folders for this account.
            conn.execute(
                "DELETE FROM remote_folders WHERE account_id = ?1",
                rusqlite::params![acct_id.as_str()],
            )
            .map_err(|e| CoreError::from_rusqlite("persist_folder_discovery", &e))?;

            let mut seen_remote = HashSet::new();
            for mb in &discovered {
                if !mb.selectable || mb.name.is_empty() {
                    continue;
                }
                let canonical = canonical_remote_folder_name(&mb.name);
                if !seen_remote.insert(canonical.clone()) {
                    continue;
                }
                conn.execute(
                    "INSERT INTO remote_folders (account_id, remote_folder_name, special_use, updated_at_ms) \
                     VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![
                        acct_id.as_str(),
                        canonical,
                        mb.special_use.map(|s| s.as_db_str()),
                        now_ms,
                    ],
                )
                .map_err(|e| CoreError::from_rusqlite("persist_folder_discovery", &e))?;
            }

            // 2. Snapshot existing folder_mappings cursors and live manual overrides inside this txn.
            let mut existing_cursors: HashMap<String, (String, Option<u32>, Option<u32>)> =
                HashMap::new();
            let mut manual_overrides: HashMap<StandardFolder, String> = HashMap::new();
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT standard_folder, remote_folder_name, source, uidvalidity, last_synced_uid \
                         FROM folder_mappings WHERE account_id = ?1",
                    )
                    .map_err(|e| CoreError::from_rusqlite("persist_folder_discovery", &e))?;
                let mut rows = stmt
                    .query(rusqlite::params![acct_id.as_str()])
                    .map_err(|e| CoreError::from_rusqlite("persist_folder_discovery", &e))?;
                while let Some(row) = rows
                    .next()
                    .map_err(|e| CoreError::from_rusqlite("persist_folder_discovery", &e))?
                {
                    let sf: String = row
                        .get(0)
                        .map_err(|e| CoreError::from_rusqlite("persist_folder_discovery", &e))?;
                    let remote: String = row
                        .get(1)
                        .map_err(|e| CoreError::from_rusqlite("persist_folder_discovery", &e))?;
                    let source: String = row
                        .get(2)
                        .map_err(|e| CoreError::from_rusqlite("persist_folder_discovery", &e))?;
                    let uv: Option<u32> = row
                        .get(3)
                        .map_err(|e| CoreError::from_rusqlite("persist_folder_discovery", &e))?;
                    let last_uid: Option<u32> = row
                        .get(4)
                        .map_err(|e| CoreError::from_rusqlite("persist_folder_discovery", &e))?;
                    if source == FolderMappingSource::ManualOverride.as_db_str()
                        && let Ok(parsed_sf) = StandardFolder::from_db_str(&sf)
                    {
                        manual_overrides.insert(parsed_sf, remote.clone());
                    }
                    existing_cursors.insert(sf, (remote, uv, last_uid));
                }
            }

            let resolved =
                resolve_folder_mappings(&acct_id, provider_kind, &discovered, &manual_overrides);

            // Clear old rows for any previously mapped standard_folder that is now absent from
            // `resolved` or mapped to a different remote folder.
            let resolved_by_sf: HashMap<&str, &str> = resolved
                .iter()
                .map(|m| (m.standard_folder.as_db_str(), m.remote_folder_name.as_str()))
                .collect();
            for (sf_key, (old_remote, _, _)) in &existing_cursors {
                let changed_or_removed = resolved_by_sf
                    .get(sf_key.as_str())
                    .is_none_or(|&new_remote| new_remote != old_remote.as_str());
                if changed_or_removed {
                    clear_non_pending_folder_messages_sync(conn, &acct_id, old_remote)
                        .map_err(|e| CoreError::from_rusqlite("persist_folder_discovery", &e))?;
                    if matches!(sf_key.as_str(), "sent" | "trash") {
                        conn.execute(
                            "DELETE FROM expunge_tombstones \
                             WHERE account_id = ?1 AND standard_folder = ?2",
                            rusqlite::params![acct_id.as_str(), sf_key.as_str()],
                        )
                        .map_err(|e| CoreError::from_rusqlite("persist_folder_discovery", &e))?;
                    }
                }
            }

            // Replace folder_mappings atomically to avoid transient UNIQUE(account_id, remote_folder_name) swaps.
            conn.execute(
                "DELETE FROM folder_mappings WHERE account_id = ?1",
                rusqlite::params![acct_id.as_str()],
            )
            .map_err(|e| CoreError::from_rusqlite("persist_folder_discovery", &e))?;

            let mut cursors = Vec::with_capacity(resolved.len());
            for mapping in &resolved {
                let sf_key = mapping.standard_folder.as_db_str();
                let canonical = canonical_remote_folder_name(&mapping.remote_folder_name);
                let (uidvalidity, last_synced_uid) = existing_cursors
                    .get(sf_key)
                    .filter(|(old_remote, _, _)| old_remote == &canonical)
                    .map(|(_, uv, uid)| (*uv, *uid))
                    .unwrap_or((None, None));

                conn.execute(
                    "INSERT INTO folder_mappings ( \
                        account_id, standard_folder, remote_folder_name, source, \
                        uidvalidity, last_synced_uid, updated_at_ms \
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    rusqlite::params![
                        acct_id.as_str(),
                        sf_key,
                        canonical,
                        mapping.source.as_db_str(),
                        uidvalidity,
                        last_synced_uid,
                        now_ms,
                    ],
                )
                .map_err(|e| CoreError::from_rusqlite("persist_folder_discovery", &e))?;

                cursors.push(FolderSyncCursor {
                    standard_folder: mapping.standard_folder,
                    remote_folder_name: canonical,
                    uidvalidity,
                    last_synced_uid,
                });
            }

            Ok(cursors)
        })
        .await
    }

    /// Updates `uidvalidity` and `last_synced_uid` for one mapped folder.
    ///
    /// When `uidvalidity` changes (`uidvalidity_changed`), overwrites `last_synced_uid` directly
    /// (including `None` for an empty mailbox) instead of keeping the old epoch's high watermark.
    pub async fn update_folder_sync_cursor(
        &self,
        account_id: &AccountId,
        standard_folder: StandardFolder,
        uidvalidity: u32,
        last_synced_uid: Option<u32>,
        uidvalidity_changed: bool,
    ) -> Result<(), CoreError> {
        let acct_id = account_id.clone();
        let now_ms = Timestamp::now().as_millisecond();
        self.write_immediate("update_folder_sync_cursor", move |conn| {
            if uidvalidity_changed {
                conn.execute(
                    "UPDATE folder_mappings \
                     SET uidvalidity = ?1, last_synced_uid = ?2, updated_at_ms = ?3 \
                     WHERE account_id = ?4 AND standard_folder = ?5",
                    rusqlite::params![
                        uidvalidity,
                        last_synced_uid,
                        now_ms,
                        acct_id.as_str(),
                        standard_folder.as_db_str(),
                    ],
                )?;
            } else {
                conn.execute(
                    "UPDATE folder_mappings \
                     SET uidvalidity = ?1, last_synced_uid = COALESCE(?2, last_synced_uid), updated_at_ms = ?3 \
                     WHERE account_id = ?4 AND standard_folder = ?5",
                    rusqlite::params![
                        uidvalidity,
                        last_synced_uid,
                        now_ms,
                        acct_id.as_str(),
                        standard_folder.as_db_str(),
                    ],
                )?;
            }
            Ok(())
        })
        .await
    }

    /// `UIDVALIDITY` reset: detaches non-pending rows of `(account_id, remote_folder_name)` that
    /// carry an `rfc_message_id` (rebound by ingest) and deletes the rest. Returns deleted ids.
    pub async fn clear_folder_messages_for_uidvalidity_reset(
        &self,
        account_id: &AccountId,
        remote_folder_name: &str,
    ) -> Result<Vec<MessageId>, CoreError> {
        let acct_id = account_id.clone();
        let remote = canonical_remote_folder_name(remote_folder_name);
        self.write_immediate("clear_folder_messages_uidvalidity", move |conn| {
            ingest::detach_folder_messages_for_reset_sync(conn, &acct_id, &remote, None)
        })
        .await
    }

    /// `UIDVALIDITY` reset variant that preserves rows already bound to `new_uidvalidity` when
    /// a deferred Step 4e cursor update retries on a subsequent sync cycle.
    pub(crate) async fn detach_stale_epoch_messages_for_uidvalidity_reset(
        &self,
        account_id: &AccountId,
        remote_folder_name: &str,
        new_uidvalidity: u32,
    ) -> Result<Vec<MessageId>, CoreError> {
        let acct_id = account_id.clone();
        let remote = canonical_remote_folder_name(remote_folder_name);
        self.write_immediate("detach_stale_epoch_uidvalidity", move |conn| {
            ingest::detach_folder_messages_for_reset_sync(
                conn,
                &acct_id,
                &remote,
                Some(new_uidvalidity),
            )
        })
        .await
    }

    /// Atomically purges remaining detached rows of a reset folder and advances its
    /// `folder_mappings` cursor only if it still maps to `remote_folder_name`.
    pub(crate) async fn finalize_uidvalidity_reset(
        &self,
        account_id: &AccountId,
        standard_folder: StandardFolder,
        remote_folder_name: &str,
        uidvalidity: u32,
        last_synced_uid: Option<u32>,
    ) -> Result<Vec<MessageId>, CoreError> {
        let acct_id = account_id.clone();
        let remote = canonical_remote_folder_name(remote_folder_name);
        let now_ms = Timestamp::now().as_millisecond();
        self.write_immediate("finalize_uidvalidity_reset", move |conn| {
            let purged = ingest::purge_detached_folder_messages_sync(conn, &acct_id, &remote)?;
            conn.execute(
                "UPDATE folder_mappings \
                 SET uidvalidity = ?1, last_synced_uid = ?2, updated_at_ms = ?3 \
                 WHERE account_id = ?4 AND standard_folder = ?5 AND remote_folder_name = ?6",
                rusqlite::params![
                    uidvalidity,
                    last_synced_uid,
                    now_ms,
                    acct_id.as_str(),
                    standard_folder.as_db_str(),
                    remote,
                ],
            )?;
            Ok(purged)
        })
        .await
    }

    /// Deletes rows of `(account_id, remote_folder)` still detached after that folder's fetch
    /// and not referenced by `pending_ops`. Returns deleted ids for blob cleanup.
    pub async fn purge_detached_folder_messages(
        &self,
        account_id: &AccountId,
        remote_folder: &str,
    ) -> Result<Vec<MessageId>, CoreError> {
        let acct_id = account_id.clone();
        let remote = canonical_remote_folder_name(remote_folder);
        self.write_immediate("purge_detached_folder_messages", move |conn| {
            ingest::purge_detached_folder_messages_sync(conn, &acct_id, &remote)
        })
        .await
    }

    /// Prunes non-pending bound local messages in `(account_id, remote_folder_name, uidvalidity)`
    /// whose `uid` is absent from `live_uids`. Scans `read_pool` first so cycles with no vanished
    /// UIDs never acquire an exclusive `BEGIN IMMEDIATE` write lock.
    pub async fn prune_vanished_folder_messages(
        &self,
        account_id: &AccountId,
        remote_folder_name: &str,
        uidvalidity: u32,
        live_uids: &HashSet<u32>,
    ) -> Result<Vec<MessageId>, CoreError> {
        let acct_id = account_id.clone();
        let remote = canonical_remote_folder_name(remote_folder_name);
        let live_for_read = live_uids.clone();
        let has_vanished = self
            .read_pool
            .read("prune_vanished_scan", {
                let acct_id = acct_id.clone();
                let remote = remote.clone();
                move |conn| {
                    ingest::has_vanished_folder_messages_sync(
                        conn,
                        &acct_id,
                        &remote,
                        uidvalidity,
                        &live_for_read,
                    )
                }
            })
            .await?;
        if !has_vanished {
            return Ok(Vec::new());
        }
        let live_for_write = live_uids.clone();
        self.write_immediate("prune_vanished_folder_messages", move |conn| {
            ingest::prune_vanished_folder_messages_sync(
                conn,
                &acct_id,
                &remote,
                uidvalidity,
                &live_for_write,
            )
        })
        .await
    }

    /// Looks up existing `(message_id, body_state, rfc_message_id)` for
    /// `(account_id, remote_folder_name, uidvalidity, uid)` before Copy-Commit-Sweep blob writes
    /// and replay destination resolution.
    pub async fn lookup_existing_messages_by_uid(
        &self,
        account_id: &AccountId,
        remote_folder_name: &str,
        uidvalidity: u32,
        uids: &[u32],
    ) -> Result<HashMap<u32, (MessageId, BodyState, Option<String>)>, CoreError> {
        if uids.is_empty() {
            return Ok(HashMap::new());
        }
        let acct_id = account_id.clone();
        let remote = canonical_remote_folder_name(remote_folder_name);
        let uids_vec = uids.to_vec();
        self.read_pool
            .read("lookup_existing_messages_by_uid", move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT message_id, body_state, rfc_message_id FROM messages \
                     WHERE account_id = ?1 AND remote_folder_name = ?2 \
                       AND uidvalidity = ?3 AND uid = ?4",
                )?;
                let mut map = HashMap::new();
                for uid in uids_vec {
                    if let Some((raw_id, state_raw, rfc_id)) = stmt
                        .query_row(
                            rusqlite::params![acct_id.as_str(), remote, uidvalidity, uid],
                            |row| {
                                Ok((
                                    row.get::<_, String>(0)?,
                                    row.get::<_, String>(1)?,
                                    row.get::<_, Option<String>>(2)?,
                                ))
                            },
                        )
                        .optional()?
                        && let Ok(msg_id) = MessageId::parse(&raw_id)
                    {
                        let state = if state_raw == "Cached" {
                            BodyState::Cached
                        } else {
                            BodyState::HeadersOnly
                        };
                        map.insert(uid, (msg_id, state, rfc_id));
                    }
                }
                Ok(map)
            })
            .await
    }

    /// Looks up detached (`uid IS NULL`) `(message_id, body_state)` rows by case-insensitive
    /// `rfc_message_id` in `remote_folder_name` using the covering `idx_messages_account_rfc_id`
    /// alias index so `HeadersOnly -> Cached` detached rebinds write blobs under the existing
    /// `message_id` and already-`Cached` detached rows skip redundant blob writes.
    pub async fn lookup_detached_messages_by_rfc_id(
        &self,
        account_id: &AccountId,
        remote_folder_name: &str,
        rfc_ids: &[String],
    ) -> Result<HashMap<String, (MessageId, BodyState)>, CoreError> {
        if rfc_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let acct_id = account_id.clone();
        let remote = canonical_remote_folder_name(remote_folder_name);
        let ids_vec = rfc_ids.to_vec();
        self.read_pool
            .read("lookup_detached_messages_by_rfc_id", move |conn| {
                let has_detached: bool = conn.query_row(
                    "SELECT EXISTS( \
                        SELECT 1 FROM messages \
                        WHERE account_id = ?1 AND remote_folder_name = ?2 AND uid IS NULL \
                        LIMIT 1 \
                     )",
                    rusqlite::params![acct_id.as_str(), remote],
                    |row| row.get(0),
                )?;
                if !has_detached {
                    return Ok(HashMap::new());
                }
                let needed: HashSet<String> = ids_vec
                    .iter()
                    .filter_map(|id| normalize_rfc_id_key(id))
                    .collect();
                let rfc_map = RfcIdAliasMap::load_rfc_message_ids(conn, &acct_id, needed)?;
                let mut stmt = conn.prepare(
                    "SELECT message_id, body_state FROM messages \
                     WHERE account_id = ?1 AND remote_folder_name = ?2 \
                       AND uid IS NULL AND rfc_message_id = ?3 \
                     ORDER BY message_id ASC LIMIT 1",
                )?;
                let mut map = HashMap::new();
                for rfc_id in ids_vec {
                    let mut best: Option<(String, String)> = None;
                    for alias in rfc_map.aliases_for(&rfc_id) {
                        if let Some((raw_id, state_raw)) = stmt
                            .query_row(rusqlite::params![acct_id.as_str(), remote, alias], |row| {
                                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                            })
                            .optional()?
                            && best.as_ref().is_none_or(|(cur_id, _)| raw_id < *cur_id)
                        {
                            best = Some((raw_id, state_raw));
                        }
                    }
                    if let Some((raw_id, state_raw)) = best
                        && let Ok(msg_id) = MessageId::parse(&raw_id)
                    {
                        let state = if state_raw == "Cached" {
                            BodyState::Cached
                        } else {
                            BodyState::HeadersOnly
                        };
                        map.insert(rfc_id, (msg_id, state));
                    }
                }
                Ok(map)
            })
            .await
    }

    /// Marks `accounts.initial_sync_completed = 1` if it was `0`, returning `true` on transition.
    pub async fn mark_initial_sync_completed(
        &self,
        account_id: &AccountId,
    ) -> Result<bool, CoreError> {
        let acct_id = account_id.clone();
        self.write_immediate("mark_initial_sync_completed", move |conn| {
            let changed = conn.execute(
                "UPDATE accounts SET initial_sync_completed = 1 \
                 WHERE account_id = ?1 AND initial_sync_completed = 0",
                rusqlite::params![acct_id.as_str()],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    /// Returns whether `initial_sync_completed` is already `1` for `account_id`.
    pub async fn is_initial_sync_completed(
        &self,
        account_id: &AccountId,
    ) -> Result<bool, CoreError> {
        let acct_id = account_id.clone();
        self.read_pool
            .read("is_initial_sync_completed", move |conn| {
                let flag: Option<i64> = conn
                    .query_row(
                        "SELECT initial_sync_completed FROM accounts WHERE account_id = ?1",
                        rusqlite::params![acct_id.as_str()],
                        |row| row.get(0),
                    )
                    .optional()?;
                Ok(flag.unwrap_or(0) != 0)
            })
            .await
    }

    /// Reads the global + per-account notification mutes and `initial_sync_completed` once per cycle.
    pub async fn notification_state(
        &self,
        account_id: &AccountId,
    ) -> Result<NotificationSettings, CoreError> {
        let acct_id = account_id.clone();
        self.read_pool
            .read("notification_state", move |conn| {
                let state = conn
                    .query_row(
                        "SELECT settings.global_notifications_enabled, \
                                accounts.notifications_enabled, accounts.initial_sync_completed \
                         FROM app_settings AS settings, accounts \
                         WHERE settings.id = 1 AND accounts.account_id = ?1",
                        rusqlite::params![acct_id.as_str()],
                        |row| {
                            Ok(NotificationSettings {
                                global_enabled: row.get::<_, i64>(0)? != 0,
                                account_enabled: row.get::<_, i64>(1)? != 0,
                                initial_sync_completed: row.get::<_, i64>(2)? != 0,
                            })
                        },
                    )
                    .optional()?;
                Ok(state.unwrap_or(NotificationSettings::SUPPRESSED))
            })
            .await
    }

    /// Returns which of `rfc_ids` already exist for `account_id` across all folders
    /// (case-insensitively via the covering `idx_messages_account_rfc_id` index).
    pub async fn seen_rfc_message_ids(
        &self,
        account_id: &AccountId,
        rfc_ids: &[String],
    ) -> Result<HashSet<String>, CoreError> {
        if rfc_ids.is_empty() {
            return Ok(HashSet::new());
        }
        let acct_id = account_id.clone();
        let ids = rfc_ids.to_vec();
        self.read_pool
            .read("seen_rfc_message_ids", move |conn| {
                let needed: HashSet<String> = ids
                    .iter()
                    .filter_map(|id| normalize_rfc_id_key(id))
                    .collect();
                let rfc_map = RfcIdAliasMap::load_rfc_message_ids(conn, &acct_id, needed)?;
                let mut seen = HashSet::new();
                for id in ids {
                    if rfc_map.contains(&id) {
                        seen.insert(id);
                    }
                }
                Ok(seen)
            })
            .await
    }

    /// Resolves parsed `message_id`s to their committed `thread_id`s after an ingest batch.
    pub async fn thread_ids_for_messages(
        &self,
        account_id: &AccountId,
        message_ids: &[MessageId],
    ) -> Result<HashMap<MessageId, ThreadId>, CoreError> {
        if message_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let acct_id = account_id.clone();
        let ids = message_ids.to_vec();
        self.read_pool
            .read("thread_ids_for_messages", move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT thread_id FROM messages WHERE account_id = ?1 AND message_id = ?2",
                )?;
                let mut map = HashMap::new();
                for message_id in ids {
                    let thread_raw: Option<String> = stmt
                        .query_row(
                            rusqlite::params![acct_id.as_str(), message_id.as_str()],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if let Some(thread_raw) = thread_raw
                        && let Ok(thread_id) = ThreadId::parse(&thread_raw)
                    {
                        map.insert(message_id, thread_id);
                    }
                }
                Ok(map)
            })
            .await
    }
}

/// Resolves a thread's owning account and the folder its visible messages live in
/// (deleted threads return `None`; all-disposal threads resolve to Junk/Trash).
pub(crate) fn thread_location_sync(
    conn: &SyncConnection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<(AccountId, StandardFolder)>> {
    let row: Option<(String, i64, i64)> = conn
        .query_row(
            "SELECT t.account_id, \
                    COALESCE(SUM(CASE WHEN m.standard_folder IN ('trash','junk') \
                         THEN 0 ELSE 1 END), 0), \
                    COALESCE(SUM(CASE WHEN m.standard_folder = 'junk' \
                         THEN 1 ELSE 0 END), 0) \
             FROM threads t LEFT JOIN messages m ON m.thread_id = t.thread_id \
             WHERE t.thread_id = ?1 \
             GROUP BY t.account_id",
            rusqlite::params![thread_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    row.map(|(raw, visible, junk)| {
        let account_id = AccountId::parse(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let folder = if visible > 0 {
            StandardFolder::Inbox
        } else if junk > 0 {
            StandardFolder::Junk
        } else {
            StandardFolder::Trash
        };
        Ok((account_id, folder))
    })
    .transpose()
}

/// Loads `folder_mappings` for `account_id` inside an active read or write transaction.
pub(crate) fn load_folder_mappings_inner(
    conn: &SyncConnection,
    account_id: &AccountId,
) -> rusqlite::Result<Vec<FolderMapping>> {
    let mut stmt = conn.prepare(
        "SELECT account_id, standard_folder, remote_folder_name, source \
         FROM folder_mappings WHERE account_id = ?1 \
         ORDER BY standard_folder ASC",
    )?;
    let mut rows = stmt.query(rusqlite::params![account_id.as_str()])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let acct_raw: String = row.get(0)?;
        let sf_raw: String = row.get(1)?;
        let remote: String = row.get(2)?;
        let src_raw: String = row.get(3)?;
        out.push(FolderMapping {
            account_id: AccountId::parse(&acct_raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
            standard_folder: StandardFolder::from_db_str(&sf_raw)
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            remote_folder_name: remote,
            source: FolderMappingSource::from_db_str(&src_raw)
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
        });
    }
    Ok(out)
}

/// Loads all `folder_mappings` across all accounts for `load_snapshot_inner`.
pub(crate) fn load_all_folder_mappings_inner(
    conn: &SyncConnection,
) -> rusqlite::Result<Vec<FolderMapping>> {
    let mut stmt = conn.prepare(
        "SELECT account_id, standard_folder, remote_folder_name, source \
         FROM folder_mappings ORDER BY account_id ASC, standard_folder ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let acct_raw: String = row.get(0)?;
        let sf_raw: String = row.get(1)?;
        let remote: String = row.get(2)?;
        let src_raw: String = row.get(3)?;
        out.push(FolderMapping {
            account_id: AccountId::parse(&acct_raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
            standard_folder: StandardFolder::from_db_str(&sf_raw)
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            remote_folder_name: remote,
            source: FolderMappingSource::from_db_str(&src_raw)
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
        });
    }
    Ok(out)
}

/// Loads discovered selectable remote folders for `account_id`.
pub(crate) fn load_remote_folders_inner(
    conn: &SyncConnection,
    account_id: &AccountId,
) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT remote_folder_name FROM remote_folders \
         WHERE account_id = ?1 ORDER BY remote_folder_name ASC",
    )?;
    stmt.query_map(rusqlite::params![account_id.as_str()], |row| row.get(0))?
        .collect()
}

/// Loads all discovered selectable remote folders grouped by account ID.
pub(crate) fn load_all_remote_folders_inner(
    conn: &SyncConnection,
) -> rusqlite::Result<HashMap<AccountId, Vec<String>>> {
    let mut stmt = conn.prepare(
        "SELECT account_id, remote_folder_name FROM remote_folders \
         ORDER BY account_id ASC, remote_folder_name ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut map: HashMap<AccountId, Vec<String>> = HashMap::new();
    while let Some(row) = rows.next()? {
        let acct_raw: String = row.get(0)?;
        let remote: String = row.get(1)?;
        let acct_id = AccountId::parse(&acct_raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
        map.entry(acct_id).or_default().push(remote);
    }
    Ok(map)
}
