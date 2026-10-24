ALTER TABLE sessions ADD COLUMN parent_session_id TEXT;
ALTER TABLE sessions ADD COLUMN subagent_id TEXT;

CREATE TABLE subagents (
    id TEXT PRIMARY KEY,
    parent_session_id TEXT NOT NULL,
    child_session_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    issuing_message_id INTEGER NOT NULL,
    delegate_call_id TEXT NOT NULL,
    operation_id TEXT,
    agent TEXT NOT NULL,
    model TEXT NOT NULL,
    mode TEXT NOT NULL,
    prompt TEXT NOT NULL,
    title TEXT NOT NULL,
    status TEXT NOT NULL,
    outcome TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    retired_at INTEGER,
    notice_id TEXT,
    notified_at INTEGER,
    UNIQUE (parent_session_id, ordinal),
    UNIQUE (parent_session_id, issuing_message_id, delegate_call_id)
);
