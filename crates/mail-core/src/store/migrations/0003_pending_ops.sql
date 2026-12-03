CREATE TABLE IF NOT EXISTS pending_ops (
    op_seq INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
    message_id TEXT NULL REFERENCES messages(message_id) ON DELETE SET NULL,
    source_remote_folder TEXT NULL,
    expected_uidvalidity INTEGER NULL,
    source_uid INTEGER NULL,
    rfc_message_id TEXT NULL,
    op_type TEXT NOT NULL CHECK (
        op_type IN ('archive', 'move_to_trash', 'mark_not_junk', 'set_read', 'set_starred', 'expunge')
    ),
    payload TEXT NOT NULL DEFAULT '',
    created_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_pending_ops_account_seq
    ON pending_ops(account_id, op_seq ASC);

CREATE INDEX IF NOT EXISTS idx_pending_ops_message
    ON pending_ops(message_id)
    WHERE message_id IS NOT NULL;
