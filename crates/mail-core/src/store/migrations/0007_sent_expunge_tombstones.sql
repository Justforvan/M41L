-- Persistent suppression tombstones for expunged local uid-less Sent messages.

CREATE TABLE IF NOT EXISTS sent_expunge_tombstones (
    account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
    rfc_message_id_lower TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, rfc_message_id_lower)
);

CREATE INDEX IF NOT EXISTS idx_sent_expunge_tombstones_created
    ON sent_expunge_tombstones(created_at_ms);
