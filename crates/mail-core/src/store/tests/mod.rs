use rusqlite::Connection as SyncConnection;

use crate::storage_paths::AppPaths;

mod accounts_and_removal;
mod drafts;
mod fts;
mod fts_queries;
mod mailbox_queries;
mod replay;
mod storage_and_migrations;
mod thread_detail;
mod triage;
mod triage_expunge;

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
