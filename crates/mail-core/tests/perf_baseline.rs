//! Ignored 10,000-message Windows performance baseline.
//!
//! Run on Windows 11 with a release build:
//!
//! ```powershell
//! cargo test -p mail-core --release --test perf_baseline -- --ignored --nocapture
//! ```
//!
//! `scripts/benchmark-windows.ps1` runs this test and records the printed timings.

use std::sync::Arc;
use std::time::Instant;

use mail_core::credentials::{CredentialSlot, CredentialStore, SecretString};
use mail_core::domain::{AccountId, MailboxScope, StandardFolder, ThreadListQuery};
use mail_core::error::CoreError;
use mail_core::net::{BoxFuture, ConnectionParams, ImapBackend, SmtpBackend};
use mail_core::service::CoreHandle;
use mail_core::storage_paths::AppPaths;
use rusqlite::{Connection, params};

const MESSAGE_COUNT: i64 = 10_000;
const FTS_MATCH_COUNT: i64 = 50;
const SEARCH_TOKEN: &str = "needle";

struct NoopCredentialStore;

impl CredentialStore for NoopCredentialStore {
    fn set(
        &self,
        _account_id: &AccountId,
        _slot: CredentialSlot,
        _secret: &SecretString,
    ) -> Result<(), CoreError> {
        Ok(())
    }

    fn get(
        &self,
        _account_id: &AccountId,
        _slot: CredentialSlot,
    ) -> Result<SecretString, CoreError> {
        Err(CoreError::Credentials {
            op: "benchmark_credential_get",
            reason: "no_entry",
        })
    }

    fn delete(&self, _account_id: &AccountId, _slot: CredentialSlot) -> Result<(), CoreError> {
        Ok(())
    }
}

struct NoopImapBackend;

impl ImapBackend for NoopImapBackend {
    fn verify_connection<'a>(
        &'a self,
        params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            Err(CoreError::ConnectionFailed {
                host: params.host.clone(),
                port: params.port,
                reason: "benchmark_noop",
            })
        })
    }
}

struct NoopSmtpBackend;

impl SmtpBackend for NoopSmtpBackend {
    fn verify_connection<'a>(
        &'a self,
        params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            Err(CoreError::ConnectionFailed {
                host: params.host.clone(),
                port: params.port,
                reason: "benchmark_noop",
            })
        })
    }
}

fn seed_messages(db_path: &std::path::Path) -> rusqlite::Result<()> {
    let conn = Connection::open(db_path)?;
    conn.busy_timeout(std::time::Duration::from_secs(30))?;
    conn.execute_batch("BEGIN IMMEDIATE;")?;

    let result = (|| -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO accounts (
                account_id, display_name, provider_kind,
                imap_host, imap_port, imap_tls_mode, imap_username,
                smtp_host, smtp_port, smtp_tls_mode, smtp_username,
                auto_saves_sent, envelope_from_mode, sync_interval, notifications_enabled,
                initial_sync_completed, created_at, created_at_ms, updated_at, updated_at_ms
            ) VALUES (
                '01937c00-0000-7000-8000-0000000000aa', 'Benchmark', 'custom',
                'imap.example.test', 993, 'implicit_tls', 'benchmark',
                'smtp.example.test', 587, 'required_starttls', 'benchmark',
                0, 'sender_identity', '5m', 0, 1,
                '2026-12-07T00:00:00Z', 0, '2026-12-07T00:00:00Z', 0
            )",
            [],
        )?;

        let mut thread_stmt = conn.prepare(
            "INSERT INTO threads (
                thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
                is_unread, is_starred, message_count, created_at_ms, updated_at_ms
            ) VALUES (?1, '01937c00-0000-7000-8000-0000000000aa', ?2, 'Benchmark preview',
                      '2026-12-07T00:00:00Z', ?3, 0, 0, 1, ?3, ?3)",
        )?;
        let mut message_stmt = conn.prepare(
            "INSERT INTO messages (
                message_id, account_id, thread_id, standard_folder,
                from_name, from_address, subject, snippet,
                received_at, received_at_ms, size_bytes,
                is_unread, is_starred, has_attachments, body_state,
                created_at_ms, updated_at_ms
            ) VALUES (?1, '01937c00-0000-7000-8000-0000000000aa', ?2, 'inbox',
                      'Benchmark Sender', 'sender@example.test', ?3, ?4,
                      '2026-12-07T00:00:00Z', ?5, 512, 0, 0, 0, 'Cached', ?5, ?5)",
        )?;
        let mut fts_stmt = conn.prepare(
            "INSERT INTO messages_fts (message_id, sender, subject, body_plain) \
             VALUES (?1, 'Benchmark Sender sender@example.test', ?2, ?3)",
        )?;

        for index in 0..MESSAGE_COUNT {
            let thread_id = format!("01937c00-0000-7000-8000-{index:012}");
            let message_id = format!("01937c00-0001-7000-8000-{index:012}");
            let subject = format!("Baseline message #{index}");
            let timestamp = 1_700_000_000_000 + index * 1_000;
            let body = if index < FTS_MATCH_COUNT {
                format!("Baseline body with {SEARCH_TOKEN} for message #{index}")
            } else {
                format!("Baseline body without the search token for message #{index}")
            };

            thread_stmt.execute(params![thread_id, subject, timestamp])?;
            message_stmt.execute(params![
                message_id,
                thread_id,
                subject,
                body,
                timestamp
            ])?;
            fts_stmt.execute(params![message_id, subject, body])?;
        }
        Ok(())
    })();

    match result {
        Ok(()) => conn.execute_batch("COMMIT;"),
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(err)
        }
    }
}

#[tokio::test]
#[ignore = "10,000-message baseline; run on Windows 11 with --ignored"]
async fn ten_thousand_message_fts5_search_and_virtualized_page() {
    let root = std::env::temp_dir().join(format!(
        "m41l-perf-baseline-{}",
        uuid::Uuid::new_v4()
    ));
    let paths = AppPaths::from_root(root.join("m41-mail"));

    let core = CoreHandle::boot_with_ports(
        paths.clone(),
        Arc::new(NoopCredentialStore),
        Arc::new(NoopImapBackend),
        Arc::new(NoopSmtpBackend),
    )
    .await
    .expect("boot core with benchmark ports");

    let seed_start = Instant::now();
    seed_messages(&paths.db_path()).expect("seed 10,000 messages");
    let seed_elapsed = seed_start.elapsed();

    let fts_start = Instant::now();
    let search_page = core
        .list_threads_page(ThreadListQuery {
            scope: MailboxScope::AllMailboxes,
            folder: StandardFolder::Inbox,
            unread_only: false,
            starred_only: false,
            search_query: Some(SEARCH_TOKEN.to_string()),
            offset: 0,
            limit: 25,
        })
        .await
        .expect("FTS5 search");
    let fts_elapsed = fts_start.elapsed();

    assert_eq!(
        search_page.total_count, FTS_MATCH_COUNT as u64,
        "FTS5 search must match exactly {FTS_MATCH_COUNT} threads"
    );
    assert_eq!(search_page.rows.len(), 25);
    assert!(
        search_page
            .rows
            .iter()
            .all(|row| row.subject.starts_with("Baseline message #")),
        "unexpected search row: {:?}",
        search_page.rows.first().map(|row| &row.subject)
    );

    let page_start = Instant::now();
    let virtual_page = core
        .list_threads_page(ThreadListQuery {
            scope: MailboxScope::AllMailboxes,
            folder: StandardFolder::Inbox,
            unread_only: false,
            starred_only: false,
            search_query: None,
            offset: 5_000,
            limit: 30,
        })
        .await
        .expect("virtualized page");
    let page_elapsed = page_start.elapsed();

    assert_eq!(virtual_page.total_count, MESSAGE_COUNT as u64);
    assert_eq!(virtual_page.offset, 5_000);
    assert_eq!(virtual_page.rows.len(), 30);
    assert!(
        virtual_page.rows.iter().all(|row| row.message_count == 1),
        "unexpected page row shape"
    );

    println!(
        "m41l perf baseline: {MESSAGE_COUNT} messages seeded in {seed_ms} ms",
        seed_ms = seed_elapsed.as_millis()
    );
    println!(
        "fts5_search_ms={ms:.2}",
        ms = fts_elapsed.as_secs_f64() * 1_000.0
    );
    println!(
        "virtualized_page_ms={ms:.2}",
        ms = page_elapsed.as_secs_f64() * 1_000.0
    );

    core.shutdown().await.expect("shutdown core");
    let _ = std::fs::remove_dir_all(&root);
}
