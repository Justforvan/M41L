//! Outbox banner states, uncertain-retry duplicate guard, and action completion wiring.

use std::sync::Arc;

use mail_core::domain::{DraftId, DraftKind, LocalDraft, OutboxId, OutboxItem, OutboxState};

use super::{boot_test_core, drive_output, dummy_account};
use crate::app::modal::{ConfirmationAction, ConfirmationTone, FocusTarget, ModalFocus};
use crate::app::{ActiveSurface, AppState, Message};

fn outbox_item(account_id: &mail_core::domain::AccountId, state: OutboxState) -> OutboxItem {
    let outbox_id = OutboxId::new_v7();
    OutboxItem {
        account_id: account_id.clone(),
        outbox_id,
        thread_id: None,
        sender_identity_id: None,
        from_display_name: String::from("Me"),
        from_email: String::from("me@example.com"),
        rfc_message_id: String::from("message@example.test"),
        subject: String::from("Banner subject"),
        to_addrs: vec![String::from("to@example.test")],
        cc_addrs: Vec::new(),
        bcc_addrs: Vec::new(),
        state,
        error_code: if state == OutboxState::Failed {
            Some(550)
        } else {
            None
        },
        error_class: Some(if state == OutboxState::Failed {
            String::from("smtp_permanent_rejected")
        } else {
            String::from("smtp_timeout")
        }),
        eml_blob_path: String::new(),
        attachments: Vec::new(),
        created_at: String::new(),
        created_at_ms: 1,
        updated_at: String::new(),
        updated_at_ms: 1,
    }
}

fn local_draft(account_id: &mail_core::domain::AccountId) -> LocalDraft {
    LocalDraft {
        draft_id: DraftId::new_v7(),
        account_id: account_id.clone(),
        thread_id: None,
        draft_kind: DraftKind::Composer,
        sender_identity_id: None,
        to_addrs: vec![String::from("to@example.test")],
        cc_addrs: Vec::new(),
        bcc_addrs: Vec::new(),
        subject: String::from("Edited"),
        body_text: String::from("Hello"),
        in_reply_to: None,
        references_header: None,
        attachments: Vec::new(),
        updated_at: String::new(),
        updated_at_ms: 1,
    }
}

#[tokio::test]
async fn outbox_banner_uses_the_oldest_failed_or_uncertain_item_and_hides_when_clear() {
    let (root, _paths, _creds, core) = boot_test_core("outbox-banner", Ok(()), Ok(())).await;
    let account = dummy_account();
    let mut snapshot = core.snapshot().await.expect("snap");
    snapshot.accounts = vec![account.clone()];
    let pending = outbox_item(&account.account_id, OutboxState::Pending);
    let failed = outbox_item(&account.account_id, OutboxState::Failed);
    let uncertain = outbox_item(&account.account_id, OutboxState::Uncertain);
    let failed_id = failed.outbox_id.clone();
    snapshot.outbox_items = vec![pending, failed, uncertain];

    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);
    assert_eq!(
        state.oldest_unsent_outbox().map(|item| &item.outbox_id),
        Some(&failed_id)
    );
    drop(state.view());

    state.snapshot.outbox_items = vec![outbox_item(&account.account_id, OutboxState::Uncertain)];
    assert!(state.oldest_unsent_outbox().is_some());
    drop(state.view());

    state.snapshot.outbox_items.clear();
    assert!(state.oldest_unsent_outbox().is_none());
    drop(state.view());

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn uncertain_retry_opens_the_duplicate_guard_and_restores_focus_to_the_banner() {
    let (root, _paths, _creds, core) =
        boot_test_core("outbox-uncertain-modal", Ok(()), Ok(())).await;
    let account = dummy_account();
    let mut snapshot = core.snapshot().await.expect("snap");
    snapshot.accounts = vec![account.clone()];
    let uncertain = outbox_item(&account.account_id, OutboxState::Uncertain);
    let outbox_id = uncertain.outbox_id.clone();
    snapshot.outbox_items = vec![uncertain];

    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);
    let open = state.update(Message::RetryOutboxRequested(outbox_id.clone()));
    assert_eq!(open.units(), 0, "the duplicate guard must gate the send");
    let modal = state.modal.as_ref().expect("retry modal");
    assert_eq!(
        modal.action,
        ConfirmationAction::RetryUncertainOutbox {
            outbox_id: outbox_id.clone()
        }
    );
    assert_eq!(modal.title(), "Retry?");
    assert_eq!(
        modal.body(),
        "This message may already have been delivered. Retrying can send a duplicate."
    );
    assert_eq!(modal.cancel_label(), "Cancel");
    assert_eq!(modal.confirm_label(), "Retry");
    assert_eq!(modal.tone(), ConfirmationTone::Primary);
    assert_eq!(modal.focused, ModalFocus::Cancel);
    drop(state.view());

    let _ = state.update(Message::ModalDismissed);
    assert!(state.modal.is_none());
    assert_eq!(
        state.restored_focus,
        Some(FocusTarget::OutboxRetryButton(outbox_id.clone()))
    );
    assert!(state.outbox_retry_focused(&outbox_id));
    drop(state.view());

    let _ = state.update(Message::RetryOutboxRequested(outbox_id.clone()));
    let confirm = state.update(Message::ModalConfirmed);
    let completed = drive_output(confirm).await;
    let Message::RetryOutboxCompleted(id, result) = completed else {
        panic!("expected retry completion, got {completed:?}");
    };
    assert_eq!(id, outbox_id);
    assert!(result.is_err(), "the row does not exist in the core store");
    let _ = state.update(Message::RetryOutboxCompleted(outbox_id.clone(), result));
    let modal = state.modal.as_ref().expect("modal stays for the error");
    assert!(!modal.busy);
    assert!(modal.error.is_some());

    let closed = state.update(Message::RetryOutboxCompleted(outbox_id.clone(), Ok(())));
    assert!(
        closed.units() > 0,
        "a successful retry reloads the snapshot"
    );
    assert!(state.modal.is_none(), "a successful retry closes the guard");

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn failed_retry_runs_immediately_and_discard_completion_reloads() {
    let (root, _paths, _creds, core) =
        boot_test_core("outbox-failed-actions", Ok(()), Ok(())).await;
    let account = dummy_account();
    let mut snapshot = core.snapshot().await.expect("snap");
    snapshot.accounts = vec![account.clone()];
    let failed = outbox_item(&account.account_id, OutboxState::Failed);
    let failed_id = failed.outbox_id.clone();
    snapshot.outbox_items = vec![failed];

    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);
    let retry_task = state.update(Message::RetryOutboxRequested(failed_id.clone()));
    assert!(
        state.modal.is_none(),
        "Failed retry skips the duplicate guard"
    );
    assert!(
        state.oldest_unsent_outbox().is_none(),
        "the banner hides optimistically while the retry is in flight"
    );
    let second = state.update(Message::RetryOutboxRequested(failed_id.clone()));
    assert_eq!(
        second.units(),
        0,
        "a second retry during the first is refused"
    );
    let completed = drive_output(retry_task).await;
    let Message::RetryOutboxCompleted(_, result) = completed else {
        panic!("expected retry completion, got {completed:?}");
    };
    assert!(result.is_err());
    let _ = state.update(Message::RetryOutboxCompleted(failed_id, result));
    assert!(state.error_banner.is_some());

    let discard_task = state.update(Message::DiscardOutboxRequested(OutboxId::new_v7()));
    assert!(discard_task.units() > 0);
    let completed = drive_output(discard_task).await;
    let Message::DiscardOutboxCompleted(_, result) = completed else {
        panic!("expected discard completion, got {completed:?}");
    };
    let _ = state.update(Message::DiscardOutboxCompleted(OutboxId::new_v7(), result));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn edit_completion_opens_the_fresh_draft_in_the_composer() {
    let (root, _paths, _creds, core) = boot_test_core("outbox-edit-open", Ok(()), Ok(())).await;
    let account = dummy_account();
    let mut snapshot = core.snapshot().await.expect("snap");
    snapshot.accounts = vec![account.clone()];
    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

    let draft = local_draft(&account.account_id);
    let task = state.update(Message::EditOutboxCompleted(
        OutboxId::new_v7(),
        Ok(draft.clone()),
    ));
    assert_eq!(state.surface, ActiveSurface::Composer);
    let composer = state.composer.as_ref().expect("composer open");
    assert_eq!(composer.draft_id, draft.draft_id);
    assert!(
        task.units() > 0,
        "the draft load and snapshot reload are dispatched"
    );

    let _ = state.update(Message::EditOutboxCompleted(
        OutboxId::new_v7(),
        Err(String::from("Edit failed")),
    ));
    assert_eq!(state.error_banner.as_deref(), Some("Edit failed"));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn edit_completion_with_an_active_composer_keeps_the_current_composer() {
    let (root, _paths, _creds, core) =
        boot_test_core("outbox-edit-active-composer", Ok(()), Ok(())).await;
    let account = dummy_account();
    let mut snapshot = core.snapshot().await.expect("snap");
    snapshot.accounts = vec![account.clone()];
    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

    let _ = state.update(Message::ComposeRequested);
    let composer_id = state.composer.as_ref().expect("composer").draft_id.clone();
    assert_eq!(state.surface, ActiveSurface::Composer);

    let recovered = local_draft(&account.account_id);
    let task = state.update(Message::EditOutboxCompleted(
        OutboxId::new_v7(),
        Ok(recovered.clone()),
    ));
    assert!(task.units() > 0, "the snapshot reload still runs");
    assert_eq!(state.surface, ActiveSurface::Composer);
    assert_eq!(
        state.composer.as_ref().expect("composer").draft_id,
        composer_id,
        "the active composer must not be replaced"
    );

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn local_persist_failed_item_offers_edit_or_discard_not_retry() {
    let (root, _paths, _creds, core) = boot_test_core("outbox-local-persist", Ok(()), Ok(())).await;
    let account = dummy_account();
    let mut snapshot = core.snapshot().await.expect("snap");
    snapshot.accounts = vec![account.clone()];
    let mut locally_failed = outbox_item(&account.account_id, OutboxState::Uncertain);
    locally_failed.error_code = None;
    locally_failed.error_class = Some(String::from("local_persist_failed"));
    let outbox_id = locally_failed.outbox_id.clone();
    snapshot.outbox_items = vec![locally_failed.clone()];

    let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);
    assert!(!AppState::outbox_retry_allowed(&locally_failed));
    assert!(AppState::outbox_retry_allowed(&outbox_item(
        &account.account_id,
        OutboxState::Uncertain
    )));

    let task = state.update(Message::RetryOutboxRequested(outbox_id.clone()));
    assert_eq!(task.units(), 0);
    assert!(state.modal.is_none());
    assert_eq!(
        state.error_banner.as_deref(),
        Some("Delivered, but not saved locally. Use Edit or Discard.")
    );
    assert_eq!(
        state.oldest_unsent_outbox().map(|item| &item.outbox_id),
        Some(&outbox_id),
        "the item stays visible for Edit or Discard"
    );
    drop(state.view());

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
