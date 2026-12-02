ALTER TABLE accounts
    ADD COLUMN initial_sync_completed INTEGER NOT NULL DEFAULT 0 CHECK (initial_sync_completed IN (0, 1));

CREATE TABLE IF NOT EXISTS folder_mappings (
    account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
    standard_folder TEXT NOT NULL CHECK (standard_folder IN ('inbox', 'sent', 'archive', 'trash', 'junk')),
    remote_folder_name TEXT NOT NULL CHECK (
        (standard_folder != 'inbox' OR remote_folder_name = 'INBOX')
        AND (LOWER(remote_folder_name) != 'inbox' OR remote_folder_name = 'INBOX')
    ),
    source TEXT NOT NULL CHECK (source IN ('manual_override', 'special_use', 'preset_fallback')),
    uidvalidity INTEGER NULL,
    last_synced_uid INTEGER NULL,
    updated_at_ms INTEGER NOT NULL,
    UNIQUE (account_id, standard_folder),
    UNIQUE (account_id, remote_folder_name)
);

CREATE TABLE IF NOT EXISTS remote_folders (
    account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
    remote_folder_name TEXT NOT NULL CHECK (
        LOWER(remote_folder_name) != 'inbox' OR remote_folder_name = 'INBOX'
    ),
    special_use TEXT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, remote_folder_name)
);

CREATE TABLE IF NOT EXISTS threads (
    thread_id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
    subject TEXT NOT NULL DEFAULT '',
    snippet TEXT NOT NULL DEFAULT '',
    latest_message_at TEXT NOT NULL,
    latest_message_at_ms INTEGER NOT NULL,
    is_unread INTEGER NOT NULL DEFAULT 0 CHECK (is_unread IN (0, 1)),
    is_starred INTEGER NOT NULL DEFAULT 0 CHECK (is_starred IN (0, 1)),
    message_count INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_threads_account_latest
    ON threads(account_id, latest_message_at_ms DESC, thread_id DESC);

CREATE TABLE IF NOT EXISTS messages (
    message_id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
    thread_id TEXT NOT NULL REFERENCES threads(thread_id) ON DELETE CASCADE,
    standard_folder TEXT NOT NULL CHECK (standard_folder IN ('inbox', 'sent', 'drafts', 'archive', 'trash', 'junk')),
    remote_folder_name TEXT NULL CHECK (
        remote_folder_name IS NULL
        OR LOWER(remote_folder_name) != 'inbox'
        OR remote_folder_name = 'INBOX'
    ),
    uidvalidity INTEGER NULL,
    uid INTEGER NULL,
    rfc_message_id TEXT NULL,
    in_reply_to TEXT NULL,
    references_json TEXT NOT NULL DEFAULT '[]',
    from_name TEXT NOT NULL DEFAULT '',
    from_address TEXT NOT NULL DEFAULT '',
    to_json TEXT NOT NULL DEFAULT '[]',
    cc_json TEXT NOT NULL DEFAULT '[]',
    delivered_to TEXT NULL,
    reply_to TEXT NULL,
    subject TEXT NOT NULL DEFAULT '',
    snippet TEXT NOT NULL DEFAULT '',
    received_at TEXT NOT NULL,
    received_at_ms INTEGER NOT NULL,
    size_bytes INTEGER NOT NULL DEFAULT 0,
    is_unread INTEGER NOT NULL DEFAULT 1 CHECK (is_unread IN (0, 1)),
    is_starred INTEGER NOT NULL DEFAULT 0 CHECK (is_starred IN (0, 1)),
    has_attachments INTEGER NOT NULL DEFAULT 0 CHECK (has_attachments IN (0, 1)),
    body_state TEXT NOT NULL CHECK (body_state IN ('HeadersOnly', 'Cached')),
    bodystructure_json TEXT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_messages_remote_uid
    ON messages(account_id, remote_folder_name, uidvalidity, uid)
    WHERE uid IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_messages_account_rfc_id
    ON messages(account_id, rfc_message_id)
    WHERE rfc_message_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_messages_account_in_reply_to
    ON messages(account_id, in_reply_to)
    WHERE in_reply_to IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_messages_thread
    ON messages(thread_id, received_at_ms ASC);

CREATE INDEX IF NOT EXISTS idx_messages_account_folder_received
    ON messages(account_id, standard_folder, received_at_ms DESC);

CREATE TABLE IF NOT EXISTS message_bodies (
    message_id TEXT PRIMARY KEY REFERENCES messages(message_id) ON DELETE CASCADE,
    raw_html TEXT NULL,
    raw_plain TEXT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS attachments (
    attachment_id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
    message_id TEXT NOT NULL REFERENCES messages(message_id) ON DELETE CASCADE,
    content_id TEXT NULL,
    filename TEXT NOT NULL DEFAULT '',
    mime_type TEXT NOT NULL DEFAULT 'application/octet-stream',
    size_bytes INTEGER NOT NULL DEFAULT 0,
    is_inline INTEGER NOT NULL DEFAULT 0 CHECK (is_inline IN (0, 1)),
    blob_uuid TEXT NULL,
    blob_state TEXT NOT NULL CHECK (blob_state IN ('RemoteOnly', 'Cached')),
    imap_section TEXT NULL
);

CREATE INDEX IF NOT EXISTS idx_attachments_message
    ON attachments(message_id);

CREATE INDEX IF NOT EXISTS idx_attachments_blob
    ON attachments(blob_uuid)
    WHERE blob_uuid IS NOT NULL;
