-- Story 4.1: local-only drafts with optional thread linkage and escaped attachment records.

CREATE TABLE IF NOT EXISTS local_drafts (
    draft_id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
    thread_id TEXT NULL REFERENCES threads(thread_id) ON DELETE SET NULL,
    draft_kind TEXT NOT NULL CHECK (draft_kind IN ('QuickReply', 'Composer')),
    sender_identity_id TEXT NULL REFERENCES sender_identities(identity_id) ON DELETE SET NULL,
    to_addrs TEXT NOT NULL DEFAULT '[]',
    cc_addrs TEXT NOT NULL DEFAULT '[]',
    bcc_addrs TEXT NOT NULL DEFAULT '[]',
    subject TEXT NOT NULL DEFAULT '',
    body_text TEXT NOT NULL DEFAULT '',
    in_reply_to TEXT NULL,
    references_header TEXT NULL,
    attachments_json TEXT NOT NULL DEFAULT '[]',
    updated_at TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_local_drafts_quick_reply_thread
    ON local_drafts(account_id, thread_id)
    WHERE draft_kind = 'QuickReply';

CREATE INDEX IF NOT EXISTS idx_local_drafts_account_updated
    ON local_drafts(account_id, updated_at_ms DESC);

CREATE INDEX IF NOT EXISTS idx_local_drafts_thread
    ON local_drafts(thread_id);
