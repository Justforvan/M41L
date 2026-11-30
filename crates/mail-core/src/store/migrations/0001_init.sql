CREATE TABLE IF NOT EXISTS accounts (
    account_id TEXT PRIMARY KEY,
    display_name TEXT NOT NULL,
    provider_kind TEXT NOT NULL CHECK (provider_kind IN ('icloud', 'fastmail', 'gmail', 'custom')),
    imap_host TEXT NOT NULL,
    imap_port INTEGER NOT NULL CHECK (imap_port BETWEEN 1 AND 65535),
    imap_tls_mode TEXT NOT NULL CHECK (imap_tls_mode IN ('implicit_tls', 'required_starttls')),
    imap_username TEXT NOT NULL,
    smtp_host TEXT NOT NULL,
    smtp_port INTEGER NOT NULL CHECK (smtp_port BETWEEN 1 AND 65535),
    smtp_tls_mode TEXT NOT NULL CHECK (smtp_tls_mode IN ('implicit_tls', 'required_starttls')),
    smtp_username TEXT NOT NULL,
    auto_saves_sent INTEGER NOT NULL DEFAULT 0 CHECK (auto_saves_sent IN (0, 1)),
    envelope_from_mode TEXT NOT NULL DEFAULT 'sender_identity' CHECK (envelope_from_mode IN ('sender_identity', 'smtp_auth_user')),
    sync_interval TEXT NOT NULL DEFAULT '5m' CHECK (sync_interval IN ('1m', '5m', '15m', '30m', 'manual')),
    notifications_enabled INTEGER NOT NULL DEFAULT 1 CHECK (notifications_enabled IN (0, 1)),
    created_at TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sender_identities (
    identity_id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
    display_name TEXT NOT NULL,
    email_address TEXT NOT NULL,
    is_default INTEGER NOT NULL DEFAULT 0 CHECK (is_default IN (0, 1)),
    created_at TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_sender_identities_default
    ON sender_identities(account_id)
    WHERE is_default = 1;

CREATE INDEX IF NOT EXISTS idx_sender_identities_account
    ON sender_identities(account_id);

CREATE INDEX IF NOT EXISTS idx_accounts_created_at
    ON accounts(created_at_ms ASC);

CREATE TABLE IF NOT EXISTS app_settings (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    global_notifications_enabled INTEGER NOT NULL DEFAULT 1 CHECK (global_notifications_enabled IN (0, 1)),
    default_account_id TEXT NULL REFERENCES accounts(account_id) ON DELETE SET NULL,
    updated_at_ms INTEGER NOT NULL
);

INSERT OR IGNORE INTO app_settings (id, global_notifications_enabled, default_account_id, updated_at_ms)
VALUES (1, 1, NULL, 0);
