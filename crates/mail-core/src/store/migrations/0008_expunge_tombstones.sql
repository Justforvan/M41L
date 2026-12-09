-- Persistent folder-scoped suppression tombstones for expunged uid-less/detached Sent and Trash messages.

CREATE TABLE IF NOT EXISTS expunge_tombstones (
    account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
    standard_folder TEXT NOT NULL CHECK (standard_folder IN ('sent', 'trash')),
    rfc_message_id_lower TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, standard_folder, rfc_message_id_lower)
);

CREATE INDEX IF NOT EXISTS idx_expunge_tombstones_created
    ON expunge_tombstones(created_at_ms);

INSERT INTO expunge_tombstones (
    account_id, standard_folder, rfc_message_id_lower, created_at_ms
)
SELECT
    account_id, 'sent', rfc_message_id_lower, created_at_ms
FROM sent_expunge_tombstones;

DROP TABLE sent_expunge_tombstones;
