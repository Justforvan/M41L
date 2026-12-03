//! Transactional SQLite queries for folder mappings, 90-day message ingestion, JWZ-lite merges, and blob GC.

use std::collections::{HashMap, HashSet};

use jiff::Timestamp;
use rusqlite::{Connection as SyncConnection, OptionalExtension};

use super::SqliteStore;
use crate::domain::{
    AccountId, FolderMapping, FolderMappingSource, MessageId, ProviderKind, StandardFolder,
    ThreadId, canonical_remote_folder_name,
};
use crate::error::CoreError;
use crate::sync::folders::{RemoteMailbox, resolve_folder_mappings};
use crate::sync::ingest::{BodyState, ParsedMessage};
use crate::sync::threading::resolve_thread_candidates;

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

    /// Clears non-pending local messages for `(account_id, remote_folder_name)` when `UIDVALIDITY` resets.
    pub async fn clear_folder_messages_for_uidvalidity_reset(
        &self,
        account_id: &AccountId,
        remote_folder_name: &str,
    ) -> Result<(), CoreError> {
        let acct_id = account_id.clone();
        let remote = canonical_remote_folder_name(remote_folder_name);
        self.write_immediate("clear_folder_messages_uidvalidity", move |conn| {
            clear_non_pending_folder_messages_sync(conn, &acct_id, &remote)
        })
        .await
    }

    /// Looks up existing `(message_id, body_state)` for `(account_id, remote_folder_name, uidvalidity, uid)`
    /// before Copy-Commit-Sweep blob writes so already-`Cached` UIDs skip duplicate blob writes and
    /// `HeadersOnly -> Cached` upgrades write inline blobs under the existing `message_id`.
    pub async fn lookup_existing_messages_by_uid(
        &self,
        account_id: &AccountId,
        remote_folder_name: &str,
        uidvalidity: u32,
        uids: &[u32],
    ) -> Result<HashMap<u32, (MessageId, BodyState)>, CoreError> {
        if uids.is_empty() {
            return Ok(HashMap::new());
        }
        let acct_id = account_id.clone();
        let remote = canonical_remote_folder_name(remote_folder_name);
        let uids_vec = uids.to_vec();
        self.read_pool
            .read("lookup_existing_messages_by_uid", move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT message_id, body_state FROM messages \
                     WHERE account_id = ?1 AND remote_folder_name = ?2 \
                       AND uidvalidity = ?3 AND uid = ?4",
                )?;
                let mut map = HashMap::new();
                for uid in uids_vec {
                    if let Some((raw_id, state_raw)) = stmt
                        .query_row(
                            rusqlite::params![acct_id.as_str(), remote, uidvalidity, uid],
                            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                        )
                        .optional()?
                        && let Ok(msg_id) = MessageId::parse(&raw_id)
                    {
                        let state = if state_raw == "Cached" {
                            BodyState::Cached
                        } else {
                            BodyState::HeadersOnly
                        };
                        map.insert(uid, (msg_id, state));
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

    /// Atomically ingests a batch of parsed IMAP messages into `threads`, `messages`,
    /// `message_bodies`, and `attachments` with header-only JWZ-lite threading and deterministic
    /// earliest-UUIDv7 merges.
    pub async fn ingest_parsed_messages(
        &self,
        account_id: &AccountId,
        messages: Vec<ParsedMessage>,
    ) -> Result<IngestOutcome, CoreError> {
        if messages.is_empty() {
            return Ok(IngestOutcome::default());
        }
        let acct_id = account_id.clone();
        let now_ms = Timestamp::now().as_millisecond();

        self.write_immediate_core("ingest_parsed_messages", move |conn| {
            let mut outcome = IngestOutcome::default();

            for msg in messages {
                let existing: Option<(String, String, String)> = conn
                    .query_row(
                        "SELECT message_id, thread_id, body_state \
                         FROM messages \
                         WHERE account_id = ?1 AND remote_folder_name = ?2 \
                           AND uidvalidity = ?3 AND uid = ?4",
                        rusqlite::params![
                            acct_id.as_str(),
                            msg.remote_folder_name,
                            msg.uidvalidity,
                            msg.uid,
                        ],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()
                    .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;

                if let Some((existing_msg_id, existing_thread_id, existing_body_state)) = existing {
                    // Idempotent update: refresh flags without duplicating rows.
                    // Never overwrite flags if a future Story 2.3 pending_ops row exists for this message.
                    let has_pending = has_pending_op_sync(conn, &existing_msg_id)
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                    if !has_pending {
                        conn.execute(
                            "UPDATE messages SET is_unread = ?1, is_starred = ?2, updated_at_ms = ?3 \
                             WHERE message_id = ?4",
                            rusqlite::params![
                                i64::from(msg.is_unread),
                                i64::from(msg.is_starred),
                                now_ms,
                                existing_msg_id,
                            ],
                        )
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                    }

                    // Upgrade HeadersOnly -> Cached if we now fetched a full body.
                    if existing_body_state == "HeadersOnly" && msg.body_state == BodyState::Cached {
                        conn.execute(
                            "UPDATE messages SET body_state = 'Cached', snippet = ?1, \
                             has_attachments = ?2, updated_at_ms = ?3 WHERE message_id = ?4",
                            rusqlite::params![
                                msg.snippet,
                                i64::from(msg.has_attachments),
                                now_ms,
                                existing_msg_id,
                            ],
                        )
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                        conn.execute(
                            "INSERT OR REPLACE INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms) \
                             VALUES (?1, ?2, ?3, ?4)",
                            rusqlite::params![existing_msg_id, msg.raw_html, msg.raw_plain, now_ms],
                        )
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                        conn.execute(
                            "DELETE FROM attachments WHERE message_id = ?1",
                            rusqlite::params![existing_msg_id],
                        )
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                        for att in &msg.attachments {
                            conn.execute(
                                "INSERT INTO attachments ( \
                                    attachment_id, account_id, message_id, content_id, \
                                    filename, mime_type, size_bytes, is_inline, \
                                    blob_uuid, blob_state, imap_section \
                                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                                rusqlite::params![
                                    att.attachment_id.as_str(),
                                    acct_id.as_str(),
                                    existing_msg_id,
                                    att.content_id,
                                    att.filename,
                                    att.mime_type,
                                    att.size_bytes as i64,
                                    i64::from(att.is_inline),
                                    att.blob_uuid,
                                    att.blob_state.as_db_str(),
                                    att.imap_section,
                                ],
                            )
                            .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                        }
                    }

                    recompute_thread_aggregates_sync(conn, &existing_thread_id, now_ms)
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                    outcome.updated += 1;
                    continue;
                }

                // Header-only JWZ-lite thread lookup strictly within `acct_id`.
                let candidate_threads = find_jwz_candidate_threads_sync(conn, &acct_id, &msg)
                    .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                let resolution = resolve_thread_candidates(&candidate_threads);

                if resolution.created_new_thread {
                    conn.execute(
                        "INSERT INTO threads ( \
                            thread_id, account_id, subject, snippet, \
                            latest_message_at, latest_message_at_ms, \
                            is_unread, is_starred, message_count, created_at_ms, updated_at_ms \
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9, ?9)",
                        rusqlite::params![
                            resolution.surviving_thread_id.as_str(),
                            acct_id.as_str(),
                            msg.subject,
                            msg.snippet,
                            msg.received_at,
                            msg.received_at_ms,
                            i64::from(msg.is_unread),
                            i64::from(msg.is_starred),
                            now_ms,
                        ],
                    )
                    .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                } else if !resolution.merged_thread_ids.is_empty() {
                    for merged_id in &resolution.merged_thread_ids {
                        conn.execute(
                            "UPDATE messages SET thread_id = ?1, updated_at_ms = ?2 \
                             WHERE thread_id = ?3 AND account_id = ?4",
                            rusqlite::params![
                                resolution.surviving_thread_id.as_str(),
                                now_ms,
                                merged_id.as_str(),
                                acct_id.as_str(),
                            ],
                        )
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                        conn.execute(
                            "DELETE FROM threads WHERE thread_id = ?1 AND account_id = ?2",
                            rusqlite::params![merged_id.as_str(), acct_id.as_str()],
                        )
                        .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                    }
                    outcome.merges.push(ThreadMergeRecord {
                        account_id: acct_id.clone(),
                        surviving_thread_id: resolution.surviving_thread_id.clone(),
                        merged_thread_ids: resolution.merged_thread_ids.clone(),
                    });
                }

                let refs_json = encode_json_string_list(&msg.references);
                let to_json = encode_json_string_list(&msg.to_addresses);
                let cc_json = encode_json_string_list(&msg.cc_addresses);

                conn.execute(
                    "INSERT INTO messages ( \
                        message_id, account_id, thread_id, standard_folder, \
                        remote_folder_name, uidvalidity, uid, \
                        rfc_message_id, in_reply_to, references_json, \
                        from_name, from_address, to_json, cc_json, \
                        delivered_to, reply_to, subject, snippet, \
                        received_at, received_at_ms, size_bytes, \
                        is_unread, is_starred, has_attachments, \
                        body_state, bodystructure_json, created_at_ms, updated_at_ms \
                     ) VALUES ( \
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, \
                        ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, \
                        ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?27 \
                     )",
                    rusqlite::params![
                        msg.message_id.as_str(),
                        acct_id.as_str(),
                        resolution.surviving_thread_id.as_str(),
                        msg.standard_folder.as_db_str(),
                        msg.remote_folder_name,
                        msg.uidvalidity,
                        msg.uid,
                        msg.rfc_message_id,
                        msg.in_reply_to,
                        refs_json,
                        msg.from_name,
                        msg.from_address,
                        to_json,
                        cc_json,
                        msg.delivered_to,
                        msg.reply_to,
                        msg.subject,
                        msg.snippet,
                        msg.received_at,
                        msg.received_at_ms,
                        msg.size_bytes as i64,
                        i64::from(msg.is_unread),
                        i64::from(msg.is_starred),
                        i64::from(msg.has_attachments),
                        msg.body_state.as_db_str(),
                        msg.bodystructure_json,
                        now_ms,
                    ],
                )
                .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;

                if msg.body_state == BodyState::Cached {
                    conn.execute(
                        "INSERT INTO message_bodies (message_id, raw_html, raw_plain, updated_at_ms) \
                         VALUES (?1, ?2, ?3, ?4)",
                        rusqlite::params![
                            msg.message_id.as_str(),
                            msg.raw_html,
                            msg.raw_plain,
                            now_ms,
                        ],
                    )
                    .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                }

                for att in &msg.attachments {
                    conn.execute(
                        "INSERT INTO attachments ( \
                            attachment_id, account_id, message_id, content_id, \
                            filename, mime_type, size_bytes, is_inline, \
                            blob_uuid, blob_state, imap_section \
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                        rusqlite::params![
                            att.attachment_id.as_str(),
                            acct_id.as_str(),
                            msg.message_id.as_str(),
                            att.content_id,
                            att.filename,
                            att.mime_type,
                            att.size_bytes as i64,
                            i64::from(att.is_inline),
                            att.blob_uuid,
                            att.blob_state.as_db_str(),
                            att.imap_section,
                        ],
                    )
                    .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                }

                recompute_thread_aggregates_sync(
                    conn,
                    resolution.surviving_thread_id.as_str(),
                    now_ms,
                )
                .map_err(|e| CoreError::from_rusqlite("ingest_parsed_messages", &e))?;
                outcome.inserted += 1;
            }

            Ok(outcome)
        })
        .await
    }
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

/// Clears non-pending local message rows belonging to `(account_id, old_remote_folder_name)`,
/// prunes any `threads` that become empty, and recomputes aggregates for surviving multi-folder threads.
pub(crate) fn clear_non_pending_folder_messages_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    old_remote_folder_name: &str,
) -> rusqlite::Result<()> {
    let has_pending_table: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'pending_ops'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();

    let affected_threads: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT thread_id FROM messages \
             WHERE account_id = ?1 AND remote_folder_name = ?2",
        )?;
        stmt.query_map(
            rusqlite::params![account_id.as_str(), old_remote_folder_name],
            |row| row.get(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };

    if has_pending_table {
        conn.execute(
            "DELETE FROM messages \
             WHERE account_id = ?1 AND remote_folder_name = ?2 \
               AND message_id NOT IN (SELECT message_id FROM pending_ops WHERE message_id IS NOT NULL)",
            rusqlite::params![account_id.as_str(), old_remote_folder_name],
        )?;
    } else {
        conn.execute(
            "DELETE FROM messages WHERE account_id = ?1 AND remote_folder_name = ?2",
            rusqlite::params![account_id.as_str(), old_remote_folder_name],
        )?;
    }

    conn.execute(
        "DELETE FROM threads \
         WHERE account_id = ?1 \
           AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.thread_id = threads.thread_id)",
        rusqlite::params![account_id.as_str()],
    )?;

    let now_ms = Timestamp::now().as_millisecond();
    for thread_id in affected_threads {
        let still_exists: bool = conn
            .query_row(
                "SELECT 1 FROM threads WHERE thread_id = ?1",
                rusqlite::params![thread_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if still_exists {
            recompute_thread_aggregates_sync(conn, &thread_id, now_ms)?;
        }
    }

    Ok(())
}

fn has_pending_op_sync(conn: &SyncConnection, message_id: &str) -> rusqlite::Result<bool> {
    let has_pending_table: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'pending_ops'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !has_pending_table {
        return Ok(false);
    }
    conn.query_row(
        "SELECT 1 FROM pending_ops WHERE message_id = ?1 LIMIT 1",
        rusqlite::params![message_id],
        |_| Ok(()),
    )
    .optional()
    .map(|opt| opt.is_some())
}

fn find_jwz_candidate_threads_sync(
    conn: &SyncConnection,
    account_id: &AccountId,
    msg: &ParsedMessage,
) -> rusqlite::Result<Vec<ThreadId>> {
    let mut candidate_set: HashSet<ThreadId> = HashSet::new();

    // 1. Collect all referenced IDs (in_reply_to + references).
    let mut ref_ids: Vec<&str> = Vec::new();
    if let Some(irt) = msg.in_reply_to.as_deref() {
        ref_ids.push(irt);
    }
    for r in &msg.references {
        if !ref_ids.contains(&r.as_str()) {
            ref_ids.push(r.as_str());
        }
    }

    // 1a. Existing messages whose rfc_message_id is referenced by this incoming message.
    if !ref_ids.is_empty() {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT thread_id FROM messages \
             WHERE account_id = ?1 AND rfc_message_id = ?2",
        )?;
        for ref_id in &ref_ids {
            let mut rows = stmt.query(rusqlite::params![account_id.as_str(), ref_id])?;
            while let Some(row) = rows.next()? {
                let raw: String = row.get(0)?;
                if let Ok(tid) = ThreadId::parse(&raw) {
                    candidate_set.insert(tid);
                }
            }
        }
    }

    // 2. Duplicate root across mapped folders (same `rfc_message_id`, e.g. INBOX + All Mail) and
    //    late-arriving parent (existing messages referencing `self_rfc_id` via `in_reply_to` or `references_json`).
    if let Some(self_rfc_id) = msg.rfc_message_id.as_deref() {
        let mut self_stmt = conn.prepare(
            "SELECT DISTINCT thread_id FROM messages \
             WHERE account_id = ?1 AND rfc_message_id = ?2",
        )?;
        let mut rows = self_stmt.query(rusqlite::params![account_id.as_str(), self_rfc_id])?;
        while let Some(row) = rows.next()? {
            let raw: String = row.get(0)?;
            if let Ok(tid) = ThreadId::parse(&raw) {
                candidate_set.insert(tid);
            }
        }

        let mut irt_stmt = conn.prepare(
            "SELECT DISTINCT thread_id FROM messages \
             WHERE account_id = ?1 AND in_reply_to = ?2",
        )?;
        let mut rows = irt_stmt.query(rusqlite::params![account_id.as_str(), self_rfc_id])?;
        while let Some(row) = rows.next()? {
            let raw: String = row.get(0)?;
            if let Ok(tid) = ThreadId::parse(&raw) {
                candidate_set.insert(tid);
            }
        }

        // Exact token check on references_json (escaped JSON string `"<id>"`) using LIKE prefilter.
        let quoted_token = encode_json_string(self_rfc_id);
        let like_pattern = format!("%{}%", escape_like(&quoted_token));
        let mut ref_stmt = conn.prepare(
            "SELECT DISTINCT thread_id, references_json FROM messages \
             WHERE account_id = ?1 AND references_json LIKE ?2 ESCAPE '\\'",
        )?;
        let mut rows = ref_stmt.query(rusqlite::params![account_id.as_str(), like_pattern])?;
        while let Some(row) = rows.next()? {
            let raw_tid: String = row.get(0)?;
            let refs_json: String = row.get(1)?;
            if json_list_contains(&refs_json, self_rfc_id)
                && let Ok(tid) = ThreadId::parse(&raw_tid)
            {
                candidate_set.insert(tid);
            }
        }
    }

    Ok(candidate_set.into_iter().collect())
}

fn recompute_thread_aggregates_sync(
    conn: &SyncConnection,
    thread_id: &str,
    now_ms: i64,
) -> rusqlite::Result<()> {
    // Non-disposal messages drive aggregates when present; disposal-only threads use all messages.
    let non_disposal_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM messages \
         WHERE thread_id = ?1 AND standard_folder NOT IN ('trash', 'junk')",
        rusqlite::params![thread_id],
        |row| row.get(0),
    )?;

    let (latest_at, latest_at_ms, subject, snippet, is_unread, is_starred, msg_count): (
        String,
        i64,
        String,
        String,
        i64,
        i64,
        i64,
    ) = if non_disposal_count > 0 {
        let (latest_at, latest_at_ms, subject, snippet): (String, i64, String, String) = conn
            .query_row(
                "SELECT received_at, received_at_ms, subject, snippet \
                 FROM messages \
                 WHERE thread_id = ?1 AND standard_folder NOT IN ('trash', 'junk') \
                 ORDER BY received_at_ms DESC, message_id DESC LIMIT 1",
                rusqlite::params![thread_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
        let (is_unread, is_starred): (i64, i64) = conn.query_row(
            "SELECT COALESCE(MAX(is_unread), 0), COALESCE(MAX(is_starred), 0) \
             FROM messages \
             WHERE thread_id = ?1 AND standard_folder NOT IN ('trash', 'junk')",
            rusqlite::params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        (
            latest_at,
            latest_at_ms,
            subject,
            snippet,
            is_unread,
            is_starred,
            non_disposal_count,
        )
    } else {
        let total_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE thread_id = ?1",
            rusqlite::params![thread_id],
            |row| row.get(0),
        )?;
        if total_count == 0 {
            conn.execute(
                "DELETE FROM threads WHERE thread_id = ?1",
                rusqlite::params![thread_id],
            )?;
            return Ok(());
        }
        let (latest_at, latest_at_ms, subject, snippet): (String, i64, String, String) = conn
            .query_row(
                "SELECT received_at, received_at_ms, subject, snippet \
                 FROM messages WHERE thread_id = ?1 \
                 ORDER BY received_at_ms DESC, message_id DESC LIMIT 1",
                rusqlite::params![thread_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
        let (is_unread, is_starred): (i64, i64) = conn.query_row(
            "SELECT COALESCE(MAX(is_unread), 0), COALESCE(MAX(is_starred), 0) \
             FROM messages WHERE thread_id = ?1",
            rusqlite::params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        (
            latest_at,
            latest_at_ms,
            subject,
            snippet,
            is_unread,
            is_starred,
            total_count,
        )
    };

    conn.execute(
        "UPDATE threads \
         SET subject = ?1, snippet = ?2, latest_message_at = ?3, latest_message_at_ms = ?4, \
             is_unread = ?5, is_starred = ?6, message_count = ?7, updated_at_ms = ?8 \
         WHERE thread_id = ?9",
        rusqlite::params![
            subject,
            snippet,
            latest_at,
            latest_at_ms,
            is_unread,
            is_starred,
            msg_count,
            now_ms,
            thread_id,
        ],
    )?;
    Ok(())
}

fn encode_json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn encode_json_string_list(items: &[String]) -> String {
    let mut out = String::from("[");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&encode_json_string(item));
    }
    out.push(']');
    out
}

fn json_list_contains(json_array: &str, needle: &str) -> bool {
    let mut chars = json_array.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_ascii_whitespace() || c == '[' {
            chars.next();
        } else {
            break;
        }
    }
    while let Some(c) = chars.next() {
        if c == ']' {
            break;
        }
        if c != '"' {
            continue;
        }
        let mut elem = String::new();
        while let Some(ch) = chars.next() {
            match ch {
                '"' => break,
                '\\' => match chars.next() {
                    Some('"') => elem.push('"'),
                    Some('\\') => elem.push('\\'),
                    Some('/') => elem.push('/'),
                    Some('n') => elem.push('\n'),
                    Some('r') => elem.push('\r'),
                    Some('t') => elem.push('\t'),
                    Some('b') => elem.push('\u{0008}'),
                    Some('f') => elem.push('\u{000C}'),
                    Some('u') => {
                        let hex: String = chars.by_ref().take(4).collect();
                        if let Ok(code) = u32::from_str_radix(&hex, 16)
                            && let Some(decoded) = char::from_u32(code)
                        {
                            elem.push(decoded);
                        }
                    }
                    Some(other) => elem.push(other),
                    None => break,
                },
                other => elem.push(other),
            }
        }
        if elem == needle {
            return true;
        }
    }
    false
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}
