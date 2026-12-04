-- Story 2.5: Local FTS5 full-text search index with unconditional delete cleanup trigger.

CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    message_id UNINDEXED,
    sender,
    subject,
    body_plain,
    tokenize='unicode61'
);

CREATE TRIGGER IF NOT EXISTS trg_messages_after_delete_fts
AFTER DELETE ON messages
BEGIN
    DELETE FROM messages_fts WHERE message_id = OLD.message_id;
END;
