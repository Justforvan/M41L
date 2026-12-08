//! Read-only mailbox list, folder count, and account unread count queries on `ReadPool`.

use rusqlite::types::Value;
use rusqlite::{Connection as SyncConnection, params, params_from_iter};

use super::with_read_txn;
use crate::domain::{
    AccountId, AccountUnreadCount, FolderCounts, MailboxScope, StandardFolder, ThreadId,
    ThreadListPage, ThreadListQuery, ThreadListRow,
};
use crate::store::fts::build_fts_match_query;

pub(super) fn visibility_predicate(folder: StandardFolder, alias: &str) -> String {
    match folder {
        StandardFolder::Trash => format!("{alias}.standard_folder = 'trash'"),
        StandardFolder::Junk => format!("{alias}.standard_folder = 'junk'"),
        StandardFolder::Drafts => format!("{alias}.standard_folder = 'drafts'"),
        StandardFolder::Inbox | StandardFolder::Sent | StandardFolder::Archive => {
            format!("{alias}.standard_folder NOT IN ('trash', 'junk')")
        }
    }
}

fn push_param(params: &mut Vec<Value>, val: Value) -> String {
    params.push(val);
    format!("?{}", params.len())
}

fn build_thread_agg_cte(query: &ThreadListQuery, fts_match: Option<&str>) -> (String, Vec<Value>) {
    let mut bind_params = Vec::new();

    let (fts_cte, fts_exists) = if let Some(match_expr) = fts_match {
        let p_fts = push_param(&mut bind_params, Value::Text(match_expr.to_owned()));
        let vis_m_fts = visibility_predicate(query.folder, "m_fts");
        (
            format!(
                "fts_messages AS ( \
                     SELECT message_id FROM messages_fts WHERE messages_fts MATCH {p_fts} \
                 ), "
            ),
            format!(
                " AND EXISTS ( \
                     SELECT 1 \
                     FROM messages m_fts \
                     JOIN fts_messages fm ON fm.message_id = m_fts.message_id \
                     WHERE m_fts.thread_id = m.thread_id AND {vis_m_fts} \
                 )"
            ),
        )
    } else {
        (String::new(), String::new())
    };

    let p_folder = push_param(
        &mut bind_params,
        Value::Text(query.folder.as_db_str().to_owned()),
    );
    let scope_clause = match &query.scope {
        MailboxScope::AllMailboxes => String::new(),
        MailboxScope::Account(account_id) => {
            let p_acct = push_param(
                &mut bind_params,
                Value::Text(account_id.as_str().to_owned()),
            );
            format!("m.account_id = {p_acct} AND ")
        }
    };

    let vis_m = visibility_predicate(query.folder, "m");
    let having_clause = if query.starred_only {
        " HAVING MAX(m.is_starred) = 1"
    } else {
        ""
    };

    let cte_sql = format!(
        "WITH {fts_cte}matching_threads AS ( \
             SELECT DISTINCT m.thread_id \
             FROM messages m \
             WHERE {scope_clause}m.standard_folder = {p_folder}{fts_exists} \
         ), \
         thread_agg AS ( \
             SELECT \
                 m.thread_id, \
                 m.account_id, \
                 MAX(m.received_at_ms) AS latest_message_at_ms, \
                 MAX(m.is_unread) AS is_unread, \
                 MAX(m.is_starred) AS is_starred, \
                 MAX(m.has_attachments) AS has_attachments, \
                 COUNT(DISTINCT CASE \
                     WHEN m.rfc_message_id IS NOT NULL AND TRIM(m.rfc_message_id) != '' \
                         THEN 'r:' || LOWER(TRIM(m.rfc_message_id)) \
                     ELSE 'm:' || m.message_id \
                 END) AS message_count \
             FROM messages m \
             JOIN matching_threads mt ON mt.thread_id = m.thread_id \
             WHERE {vis_m} \
             GROUP BY m.thread_id{having_clause} \
         )"
    );

    (cte_sql, bind_params)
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
    let fts_match = query
        .search_query
        .as_deref()
        .and_then(build_fts_match_query);
    let (cte_sql, mut bind_params) = build_thread_agg_cte(query, fts_match.as_deref());

    let count_sql = format!(
        "{cte_sql} \
         SELECT \
             COUNT(*) AS all_count, \
             COALESCE(SUM(CASE WHEN is_unread != 0 THEN 1 ELSE 0 END), 0) AS unread_count \
         FROM thread_agg"
    );
    let (all_raw, unread_raw): (i64, i64) =
        conn.query_row(&count_sql, params_from_iter(bind_params.iter()), |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;

    let unread_count = u64::try_from(unread_raw).unwrap_or(0);
    let total_count = if query.unread_only {
        unread_count
    } else {
        u64::try_from(all_raw).unwrap_or(0)
    };

    if total_count == 0 || query.limit == 0 {
        return Ok(ThreadListPage {
            total_count,
            unread_count,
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
    let p_limit = push_param(&mut bind_params, Value::Integer(limit_i64));
    let p_offset = push_param(&mut bind_params, Value::Integer(offset_i64));
    let unread_where = if query.unread_only {
        " WHERE is_unread != 0"
    } else {
        ""
    };
    let vis_m2 = visibility_predicate(query.folder, "m2");

    let page_sql = format!(
        "{cte_sql}, \
         paged AS ( \
             SELECT * \
             FROM thread_agg{unread_where} \
             ORDER BY latest_message_at_ms DESC, thread_id DESC \
             LIMIT {p_limit} OFFSET {p_offset} \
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
             ORDER BY m2.received_at_ms DESC, \
                      CASE WHEN m2.body_state = 'Cached' THEN 0 ELSE 1 END ASC, \
                      CASE WHEN m2.standard_folder != 'archive' THEN 0 ELSE 1 END ASC, \
                      m2.message_id DESC \
             LIMIT 1 \
         ) \
         ORDER BY p.latest_message_at_ms DESC, p.thread_id DESC"
    );

    let mut stmt = conn.prepare(&page_sql)?;
    let rows = stmt
        .query_map(params_from_iter(bind_params.iter()), decode_thread_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(ThreadListPage {
        total_count,
        unread_count,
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
        let local_drafts_count = match scope {
            MailboxScope::AllMailboxes => {
                let mut stmt = conn.prepare(
                    "SELECT standard_folder, COUNT(DISTINCT thread_id) \
                     FROM messages \
                     GROUP BY standard_folder",
                )?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    apply_folder_count(
                        &mut counts,
                        &row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                    );
                }
                conn.query_row("SELECT COUNT(*) FROM local_drafts", [], |row| {
                    row.get::<_, i64>(0)
                })?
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
                    apply_folder_count(
                        &mut counts,
                        &row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                    );
                }
                conn.query_row(
                    "SELECT COUNT(*) FROM local_drafts WHERE account_id = ?1",
                    params![account_id.as_str()],
                    |row| row.get::<_, i64>(0),
                )?
            }
        };
        counts.drafts = counts
            .drafts
            .saturating_add(u64::try_from(local_drafts_count).unwrap_or(0));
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
                account_id: AccountId::parse(&aid_raw)
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                unread_threads: u64::try_from(unread_raw).unwrap_or(0),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
    })
}
