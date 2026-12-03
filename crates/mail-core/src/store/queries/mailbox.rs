//! Read-only mailbox list, folder count, and account unread count queries on `ReadPool`.

use rusqlite::{Connection as SyncConnection, params};

use super::with_read_txn;
use crate::domain::{
    AccountId, AccountUnreadCount, FolderCounts, MailboxScope, StandardFolder, ThreadId,
    ThreadListPage, ThreadListQuery, ThreadListRow,
};

fn visibility_predicate(folder: StandardFolder, alias: &str) -> String {
    match folder {
        StandardFolder::Trash => format!("{alias}.standard_folder = 'trash'"),
        StandardFolder::Junk => format!("{alias}.standard_folder = 'junk'"),
        StandardFolder::Drafts => format!("{alias}.standard_folder = 'drafts'"),
        StandardFolder::Inbox | StandardFolder::Sent | StandardFolder::Archive => {
            format!("{alias}.standard_folder NOT IN ('trash', 'junk')")
        }
    }
}

/// Queries a virtualized page of threads strictly from a WAL read-only transaction.
pub(crate) fn query_thread_list_page_sync(
    conn: &SyncConnection,
    query: &ThreadListQuery,
) -> rusqlite::Result<ThreadListPage> {
    with_read_txn(conn, |conn| query_thread_list_page_inner(conn, query))
}

fn query_thread_list_page_inner(
    conn: &SyncConnection,
    query: &ThreadListQuery,
) -> rusqlite::Result<ThreadListPage> {
    let folder_db = query.folder.as_db_str();

    let total_raw: i64 = match &query.scope {
        MailboxScope::AllMailboxes => conn.query_row(
            "SELECT COUNT(DISTINCT thread_id) FROM messages WHERE standard_folder = ?1",
            params![folder_db],
            |row| row.get(0),
        )?,
        MailboxScope::Account(account_id) => conn.query_row(
            "SELECT COUNT(DISTINCT thread_id) FROM messages \
             WHERE account_id = ?1 AND standard_folder = ?2",
            params![account_id.as_str(), folder_db],
            |row| row.get(0),
        )?,
    };

    let total_count = u64::try_from(total_raw).unwrap_or(0);
    if total_count == 0 || query.limit == 0 {
        return Ok(ThreadListPage {
            total_count,
            offset: 0,
            rows: Vec::new(),
        });
    }

    let effective_offset = if query.offset >= total_count {
        total_count.saturating_sub(query.limit)
    } else {
        query.offset
    };

    let limit_i64 = i64::try_from(query.limit).unwrap_or(i64::MAX);
    let offset_i64 = i64::try_from(effective_offset).unwrap_or(0);
    let vis_m = visibility_predicate(query.folder, "m");
    let vis_m2 = visibility_predicate(query.folder, "m2");

    let rows = match &query.scope {
        MailboxScope::AllMailboxes => {
            let sql = format!(
                "WITH matching_threads AS ( \
                     SELECT DISTINCT thread_id \
                     FROM messages \
                     WHERE standard_folder = ?1 \
                 ), \
                 thread_agg AS ( \
                     SELECT \
                         m.thread_id, \
                         m.account_id, \
                         MAX(m.received_at_ms) AS latest_message_at_ms, \
                         MAX(m.is_unread) AS is_unread, \
                         MAX(m.is_starred) AS is_starred, \
                         MAX(m.has_attachments) AS has_attachments, \
                         COUNT(*) AS message_count \
                     FROM messages m \
                     JOIN matching_threads mt ON mt.thread_id = m.thread_id \
                     WHERE {vis_m} \
                     GROUP BY m.thread_id \
                 ), \
                 paged AS ( \
                     SELECT * \
                     FROM thread_agg \
                     ORDER BY latest_message_at_ms DESC, thread_id DESC \
                     LIMIT ?2 OFFSET ?3 \
                 ) \
                 SELECT \
                     p.thread_id, \
                     p.account_id, \
                     a.display_name, \
                     latest.from_name, \
                     latest.from_address, \
                     latest.subject, \
                     latest.snippet, \
                     latest.received_at, \
                     p.latest_message_at_ms, \
                     p.is_unread, \
                     p.is_starred, \
                     p.has_attachments, \
                     p.message_count \
                 FROM paged p \
                 JOIN accounts a ON a.account_id = p.account_id \
                 JOIN messages latest ON latest.message_id = ( \
                     SELECT m2.message_id \
                     FROM messages m2 \
                     WHERE m2.thread_id = p.thread_id AND {vis_m2} \
                     ORDER BY m2.received_at_ms DESC, m2.message_id DESC \
                     LIMIT 1 \
                 ) \
                 ORDER BY p.latest_message_at_ms DESC, p.thread_id DESC"
            );
            let mut stmt = conn.prepare(&sql)?;
            stmt.query_map(params![folder_db, limit_i64, offset_i64], decode_thread_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
        MailboxScope::Account(account_id) => {
            let sql = format!(
                "WITH matching_threads AS ( \
                     SELECT DISTINCT thread_id \
                     FROM messages \
                     WHERE account_id = ?1 AND standard_folder = ?2 \
                 ), \
                 thread_agg AS ( \
                     SELECT \
                         m.thread_id, \
                         m.account_id, \
                         MAX(m.received_at_ms) AS latest_message_at_ms, \
                         MAX(m.is_unread) AS is_unread, \
                         MAX(m.is_starred) AS is_starred, \
                         MAX(m.has_attachments) AS has_attachments, \
                         COUNT(*) AS message_count \
                     FROM messages m \
                     JOIN matching_threads mt ON mt.thread_id = m.thread_id \
                     WHERE {vis_m} \
                     GROUP BY m.thread_id \
                 ), \
                 paged AS ( \
                     SELECT * \
                     FROM thread_agg \
                     ORDER BY latest_message_at_ms DESC, thread_id DESC \
                     LIMIT ?3 OFFSET ?4 \
                 ) \
                 SELECT \
                     p.thread_id, \
                     p.account_id, \
                     a.display_name, \
                     latest.from_name, \
                     latest.from_address, \
                     latest.subject, \
                     latest.snippet, \
                     latest.received_at, \
                     p.latest_message_at_ms, \
                     p.is_unread, \
                     p.is_starred, \
                     p.has_attachments, \
                     p.message_count \
                 FROM paged p \
                 JOIN accounts a ON a.account_id = p.account_id \
                 JOIN messages latest ON latest.message_id = ( \
                     SELECT m2.message_id \
                     FROM messages m2 \
                     WHERE m2.thread_id = p.thread_id AND {vis_m2} \
                     ORDER BY m2.received_at_ms DESC, m2.message_id DESC \
                     LIMIT 1 \
                 ) \
                 ORDER BY p.latest_message_at_ms DESC, p.thread_id DESC"
            );
            let mut stmt = conn.prepare(&sql)?;
            stmt.query_map(
                params![account_id.as_str(), folder_db, limit_i64, offset_i64],
                decode_thread_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?
        }
    };

    Ok(ThreadListPage {
        total_count,
        offset: effective_offset,
        rows,
    })
}

fn decode_thread_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ThreadListRow> {
    let tid_raw: String = row.get(0)?;
    let aid_raw: String = row.get(1)?;
    let msg_count_raw: i64 = row.get(12)?;
    Ok(ThreadListRow {
        thread_id: ThreadId::parse(&tid_raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
        account_id: AccountId::parse(&aid_raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
        account_display_name: row.get(2)?,
        sender_name: row.get(3)?,
        sender_address: row.get(4)?,
        subject: row.get(5)?,
        snippet: row.get(6)?,
        latest_message_at: row.get(7)?,
        latest_message_at_ms: row.get(8)?,
        is_unread: row.get::<_, i64>(9)? != 0,
        is_starred: row.get::<_, i64>(10)? != 0,
        has_attachments: row.get::<_, i64>(11)? != 0,
        message_count: u64::try_from(msg_count_raw).unwrap_or(0),
    })
}

/// Counts distinct threads across all six canonical local folders for `scope`.
pub(crate) fn query_folder_counts_sync(
    conn: &SyncConnection,
    scope: &MailboxScope,
) -> rusqlite::Result<FolderCounts> {
    with_read_txn(conn, |conn| {
        let mut counts = FolderCounts::default();
        match scope {
            MailboxScope::AllMailboxes => {
                let mut stmt = conn.prepare(
                    "SELECT standard_folder, COUNT(DISTINCT thread_id) \
                     FROM messages \
                     GROUP BY standard_folder",
                )?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    apply_folder_count(&mut counts, &row.get::<_, String>(0)?, row.get::<_, i64>(1)?);
                }
            }
            MailboxScope::Account(account_id) => {
                let mut stmt = conn.prepare(
                    "SELECT standard_folder, COUNT(DISTINCT thread_id) \
                     FROM messages \
                     WHERE account_id = ?1 \
                     GROUP BY standard_folder",
                )?;
                let mut rows = stmt.query(params![account_id.as_str()])?;
                while let Some(row) = rows.next()? {
                    apply_folder_count(&mut counts, &row.get::<_, String>(0)?, row.get::<_, i64>(1)?);
                }
            }
        }
        Ok(counts)
    })
}

fn apply_folder_count(counts: &mut FolderCounts, folder_db: &str, raw_count: i64) {
    let count = u64::try_from(raw_count).unwrap_or(0);
    match StandardFolder::from_db_str(folder_db) {
        Ok(StandardFolder::Inbox) => counts.inbox = count,
        Ok(StandardFolder::Sent) => counts.sent = count,
        Ok(StandardFolder::Drafts) => counts.drafts = count,
        Ok(StandardFolder::Archive) => counts.archive = count,
        Ok(StandardFolder::Trash) => counts.trash = count,
        Ok(StandardFolder::Junk) => counts.junk = count,
        Err(_) => {}
    }
}

/// Counts unread `Inbox` threads per account (excluding `Trash`/`Junk` from unread aggregation).
pub(crate) fn query_account_unread_counts_sync(
    conn: &SyncConnection,
) -> rusqlite::Result<Vec<AccountUnreadCount>> {
    with_read_txn(conn, |conn| {
        let mut stmt = conn.prepare(
            "SELECT \
                 a.account_id, \
                 COALESCE(( \
                     SELECT COUNT(DISTINCT m_in.thread_id) \
                     FROM messages m_in \
                     WHERE m_in.account_id = a.account_id \
                       AND m_in.standard_folder = 'inbox' \
                       AND EXISTS ( \
                           SELECT 1 FROM messages m_vis \
                           WHERE m_vis.thread_id = m_in.thread_id \
                             AND m_vis.standard_folder NOT IN ('trash', 'junk') \
                             AND m_vis.is_unread = 1 \
                       ) \
                 ), 0) AS unread_threads \
             FROM accounts a \
             ORDER BY a.created_at_ms ASC, a.account_id ASC",
        )?;
        stmt.query_map([], |row| {
            let aid_raw: String = row.get(0)?;
            let unread_raw: i64 = row.get(1)?;
            Ok(AccountUnreadCount {
                account_id: AccountId::parse(&aid_raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
                unread_threads: u64::try_from(unread_raw).unwrap_or(0),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
    })
}
