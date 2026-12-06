-- Story 4.3: durable outbox rows plus append-to-sent replay support.

CREATE TABLE IF NOT EXISTS outbox_items (
    outbox_id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
    thread_id TEXT NULL REFERENCES threads(thread_id) ON DELETE SET NULL,
    sender_identity_id TEXT NULL REFERENCES sender_identities(identity_id) ON DELETE SET NULL,
    from_display_name TEXT NOT NULL,
    from_email TEXT NOT NULL,
    rfc_message_id TEXT NOT NULL,
    subject TEXT NOT NULL DEFAULT '',
    to_addrs TEXT NOT NULL DEFAULT '[]',
    cc_addrs TEXT NOT NULL DEFAULT '[]',
    bcc_addrs TEXT NOT NULL DEFAULT '[]',
    state TEXT NOT NULL CHECK (state IN ('pending', 'sending', 'sent', 'failed', 'uncertain')),
    error_code TEXT NULL,
    error_class TEXT NULL,
    eml_blob_path TEXT NOT NULL,
    attachments_json TEXT NOT NULL DEFAULT '[]',
    created_at TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_outbox_items_account_state
    ON outbox_items(account_id, state, created_at_ms);

CREATE INDEX IF NOT EXISTS idx_outbox_items_account_message_id
    ON outbox_items(account_id, rfc_message_id);

-- SQLite cannot alter a CHECK constraint, so rebuild pending_ops with `append_to_sent`.
-- `outbox_id` deliberately carries no FK: the outbox row is deleted on acceptance while the
-- pending append still needs the id to locate and later prune `outbox_blobs/<account>/<id>/`.
CREATE TABLE pending_ops_v6 (
    op_seq INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
    message_id TEXT NULL REFERENCES messages(message_id) ON DELETE SET NULL,
    source_remote_folder TEXT NULL,
    expected_uidvalidity INTEGER NULL,
    source_uid INTEGER NULL,
    rfc_message_id TEXT NULL,
    outbox_id TEXT NULL,
    op_type TEXT NOT NULL CHECK (
        op_type IN ('archive', 'move_to_trash', 'mark_not_junk', 'set_read', 'set_starred', 'expunge', 'append_to_sent')
    ),
    payload TEXT NOT NULL DEFAULT '',
    created_at_ms INTEGER NOT NULL
);

INSERT INTO pending_ops_v6 (
    op_seq, account_id, message_id, source_remote_folder, expected_uidvalidity, source_uid,
    rfc_message_id, outbox_id, op_type, payload, created_at_ms
)
SELECT
    op_seq, account_id, message_id, source_remote_folder, expected_uidvalidity, source_uid,
    rfc_message_id, NULL, op_type, payload, created_at_ms
FROM pending_ops;

DROP TABLE pending_ops;
ALTER TABLE pending_ops_v6 RENAME TO pending_ops;

CREATE INDEX IF NOT EXISTS idx_pending_ops_account_seq
    ON pending_ops(account_id, op_seq ASC);

CREATE INDEX IF NOT EXISTS idx_pending_ops_message
    ON pending_ops(message_id)
    WHERE message_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_pending_ops_outbox
    ON pending_ops(outbox_id)
    WHERE outbox_id IS NOT NULL;
