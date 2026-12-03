use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::{test_tls_acceptor, test_trusted_client_config};
use crate::credentials::SecretString;
use crate::domain::TlsMode;
use crate::net::{ConnectionParams, ImapBackend, RustlsImapBackend};

#[tokio::test]
async fn rustls_imap_sync_session_exercises_list_select_search_fetch_idle_and_logout() {
    use tokio::sync::Notify;

    use crate::net::IdleOutcome;
    use crate::sync::folders::SpecialUse;

    let acceptor = test_tls_acceptor();
    let backend = RustlsImapBackend::with_test_tls_config(
        Duration::from_secs(5),
        test_trusted_client_config(),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let tls = acceptor.accept(tcp).await.expect("tls accept");
        let mut reader = BufReader::new(tls);
        let _ = reader.get_mut().write_all(b"* OK ready\r\n").await;
        let _ = reader.get_mut().flush().await;

        let hdr_payload = b"From: a@example.test\r\nSubject: Hi\r\n\r\n";
        let full_payload = b"From: a@example.test\r\nSubject: Hi\r\n\r\nHello body\r\n";

        let mut line = String::new();
        let mut idle_tag: Option<String> = None;
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if let Some(tag) = idle_tag.take() {
                if trimmed.eq_ignore_ascii_case("DONE") {
                    let _ = reader
                        .get_mut()
                        .write_all(format!("{tag} OK IDLE terminated\r\n").as_bytes())
                        .await;
                    let _ = reader.get_mut().flush().await;
                }
                line.clear();
                continue;
            }
            let mut parts = trimmed.splitn(2, ' ');
            let tag = parts.next().unwrap_or("t").to_owned();
            let cmd = parts.next().unwrap_or("");
            let upper = cmd.to_ascii_uppercase();

            if upper.starts_with("CAPABILITY") {
                let _ = reader
                    .get_mut()
                    .write_all(
                        format!(
                            "* CAPABILITY IMAP4rev1 IDLE SPECIAL-USE\r\n{tag} OK CAPABILITY\r\n"
                        )
                        .as_bytes(),
                    )
                    .await;
            } else if upper.starts_with("LOGIN ") {
                let _ = reader
                    .get_mut()
                    .write_all(format!("{tag} OK LOGIN\r\n").as_bytes())
                    .await;
            } else if upper.starts_with("LIST ") {
                let _ = reader
                    .get_mut()
                    .write_all(
                        format!(
                            "* LIST (\\HasNoChildren) \"/\" \"inbox\"\r\n\
                             * LIST (\\Sent) \"/\" \"Sent Items\"\r\n\
                             * LIST (\\Noselect) \"/\" \"[Gmail]\"\r\n\
                             {tag} OK LIST\r\n"
                        )
                        .as_bytes(),
                    )
                    .await;
            } else if upper.starts_with("EXAMINE ") {
                let _ = reader
                    .get_mut()
                    .write_all(
                        format!(
                            "* 2 EXISTS\r\n\
                             * OK [UIDVALIDITY 4242]\r\n\
                             {tag} OK [READ-ONLY] EXAMINE\r\n"
                        )
                        .as_bytes(),
                    )
                    .await;
            } else if upper.starts_with("UID SEARCH SINCE ") {
                let _ = reader
                    .get_mut()
                    .write_all(format!("* SEARCH 11\r\n{tag} OK SEARCH\r\n").as_bytes())
                    .await;
            } else if upper.starts_with("UID SEARCH ALL") {
                let _ = reader
                    .get_mut()
                    .write_all(format!("* SEARCH 10 11\r\n{tag} OK SEARCH\r\n").as_bytes())
                    .await;
            } else if upper.starts_with("UID FETCH ") && upper.contains("BODY.PEEK[HEADER]") {
                // Prepend an unsolicited flag-only FETCH and an unrequested UID to verify filtering.
                let unsolicited = b"* 99 FETCH (UID 10 FLAGS (\\Seen))\r\n* 98 FETCH (UID 999 FLAGS () BODY[HEADER] {12}\r\nSubject: X\r\n)\r\n";
                let _ = reader.get_mut().write_all(unsolicited).await;
                let resp = format!(
                    "* 1 FETCH (UID 10 FLAGS (\\Seen \\Flagged) RFC822.SIZE 120 BODY[HEADER] {{{}}}\r\n",
                    hdr_payload.len()
                );
                let _ = reader.get_mut().write_all(resp.as_bytes()).await;
                let _ = reader.get_mut().write_all(hdr_payload).await;
                let _ = reader
                    .get_mut()
                    .write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes())
                    .await;
            } else if upper.starts_with("UID FETCH ") && upper.contains("BODY.PEEK[]") {
                let unsolicited = b"* 99 FETCH (UID 11 FLAGS (\\Seen))\r\n* 98 FETCH (UID 999 FLAGS () BODY[] {12}\r\nSubject: X\r\n)\r\n";
                let _ = reader.get_mut().write_all(unsolicited).await;
                let resp = format!(
                    "* 2 FETCH (UID 11 FLAGS () RFC822.SIZE {} BODY[] {{{}}}\r\n",
                    full_payload.len(),
                    full_payload.len()
                );
                let _ = reader.get_mut().write_all(resp.as_bytes()).await;
                let _ = reader.get_mut().write_all(full_payload).await;
                let _ = reader
                    .get_mut()
                    .write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes())
                    .await;
            } else if upper == "IDLE" {
                idle_tag = Some(tag);
                let _ = reader
                    .get_mut()
                    .write_all(b"+ idling\r\n* 3 EXISTS\r\n")
                    .await;
            } else if upper == "LOGOUT" {
                let _ = reader
                    .get_mut()
                    .write_all(format!("* BYE bye\r\n{tag} OK LOGOUT\r\n").as_bytes())
                    .await;
                let _ = reader.get_mut().flush().await;
                break;
            }
            let _ = reader.get_mut().flush().await;
            line.clear();
        }
    });

    let mut session = backend
        .open_sync_session(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice"),
            password: SecretString::new("secret"),
        })
        .await
        .expect("open sync session");
    assert!(session.supports_idle());

    let mailboxes = session.list_mailboxes().await.expect("list mailboxes");
    assert!(mailboxes.iter().any(|m| m.name == "INBOX" && m.selectable));
    assert!(
        mailboxes
            .iter()
            .any(|m| m.name == "Sent Items" && m.special_use == Some(SpecialUse::Sent))
    );
    assert!(mailboxes.iter().any(|m| m.name == "[Gmail]" && !m.selectable));

    let sel = session.select_mailbox("INBOX").await.expect("select INBOX");
    assert_eq!(sel.uidvalidity, 4242);
    assert_eq!(sel.exists, 2);

    assert_eq!(
        session.uid_search_since("01-Jan-2026").await.expect("since"),
        vec![11]
    );
    assert_eq!(
        session.uid_search_all().await.expect("all"),
        vec![10, 11]
    );

    let headers = session.uid_fetch_headers(&[10]).await.expect("fetch headers");
    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].uid, 10);
    assert!(!headers[0].is_unread);
    assert!(headers[0].is_starred);
    assert_eq!(headers[0].size_bytes, 120);
    assert!(headers[0].header_bytes.starts_with(b"From: a@example.test"));

    let full = session.uid_fetch_rfc822(&[11]).await.expect("fetch rfc822");
    assert_eq!(full.len(), 1);
    assert_eq!(full[0].uid, 11);
    assert!(full[0].is_unread);
    assert!(!full[0].is_starred);
    assert!(full[0].rfc822_bytes.ends_with(b"Hello body\r\n"));

    let outcome = session
        .idle_until(Duration::from_secs(5), Arc::new(Notify::new()))
        .await
        .expect("idle_until");
    assert_eq!(outcome, IdleOutcome::MailboxChanged);

    session.logout().await.expect("logout");
    let _ = srv.await;
}

#[tokio::test]
async fn rustls_imap_sync_session_idle_cycle_elapsed_and_interrupted_preserve_session() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::Notify;

    use crate::net::IdleOutcome;

    let acceptor = test_tls_acceptor();
    let backend = RustlsImapBackend::with_test_tls_config(
        Duration::from_secs(5),
        test_trusted_client_config(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let tls = acceptor.accept(tcp).await.unwrap();
        let mut reader = BufReader::new(tls);
        let _ = reader
            .get_mut()
            .write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] quiet mock ready\r\n")
            .await;
        let _ = reader.get_mut().flush().await;

        let mut idle_tag: Option<String> = None;
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if let Some(tag) = idle_tag.take()
                && trimmed.eq_ignore_ascii_case("DONE")
            {
                let _ = reader
                    .get_mut()
                    .write_all(format!("{tag} OK IDLE terminated\r\n").as_bytes())
                    .await;
                let _ = reader.get_mut().flush().await;
                line.clear();
                continue;
            }
            let mut parts = trimmed.splitn(2, ' ');
            let tag = parts.next().unwrap_or("").to_owned();
            let rest = parts.next().unwrap_or("");
            let upper = rest.to_ascii_uppercase();
            if upper.starts_with("LOGIN ") {
                let _ = reader
                    .get_mut()
                    .write_all(format!("{tag} OK LOGIN\r\n").as_bytes())
                    .await;
            } else if upper == "CAPABILITY" {
                let _ = reader
                    .get_mut()
                    .write_all(format!("* CAPABILITY IMAP4rev1 IDLE\r\n{tag} OK CAPABILITY\r\n").as_bytes())
                    .await;
            } else if upper.starts_with("EXAMINE ") {
                let _ = reader
                    .get_mut()
                    .write_all(
                        format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 77]\r\n{tag} OK [READ-ONLY] EXAMINE\r\n")
                            .as_bytes(),
                    )
                    .await;
            } else if upper == "IDLE" {
                // Stay silent until client sends DONE.
                idle_tag = Some(tag);
                let _ = reader.get_mut().write_all(b"+ idling\r\n").await;
            } else if upper == "UID SEARCH ALL" {
                let _ = reader
                    .get_mut()
                    .write_all(format!("* SEARCH 42\r\n{tag} OK SEARCH\r\n").as_bytes())
                    .await;
            } else if upper == "LOGOUT" {
                let _ = reader
                    .get_mut()
                    .write_all(format!("* BYE bye\r\n{tag} OK LOGOUT\r\n").as_bytes())
                    .await;
                let _ = reader.get_mut().flush().await;
                break;
            }
            let _ = reader.get_mut().flush().await;
            line.clear();
        }
    });

    let mut session = backend
        .open_sync_session(&ConnectionParams {
            host: String::from("localhost"),
            port,
            tls_mode: TlsMode::ImplicitTls,
            username: String::from("alice"),
            password: SecretString::new("secret"),
        })
        .await
        .expect("open sync session");
    let _ = session.select_mailbox("INBOX").await.expect("select");

    // 1. CycleElapsed: quiet server, short max_duration.
    let elapsed = session
        .idle_until(Duration::from_millis(40), Arc::new(Notify::new()))
        .await
        .expect("idle CycleElapsed");
    assert_eq!(elapsed, IdleOutcome::CycleElapsed);

    // 2. Interrupted: notify fires while idling quietly.
    let notify = Arc::new(Notify::new());
    let notify_fire = Arc::clone(&notify);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        notify_fire.notify_one();
    });
    let interrupted = session
        .idle_until(Duration::from_secs(5), notify)
        .await
        .expect("idle Interrupted");
    assert_eq!(interrupted, IdleOutcome::Interrupted);

    // 3. Stream remains synchronized for subsequent commands and LOGOUT.
    assert_eq!(
        session.uid_search_all().await.expect("post-idle search"),
        vec![42]
    );
    session.logout().await.expect("logout");
    let _ = srv.await;
}
