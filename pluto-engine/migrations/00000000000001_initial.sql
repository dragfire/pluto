CREATE TABLE messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    role TEXT NOT NULL,
    content TEXT NOT NULL,
    tool_call_id TEXT,
    tool_calls_json TEXT,
    reasoning TEXT,
    tool_status TEXT,
    entry_kind TEXT NOT NULL DEFAULT 'message',
    interruption_cause TEXT,
    agent_transition_json TEXT
);

CREATE TABLE agent_states (
    session_id TEXT PRIMARY KEY,
    state_json TEXT NOT NULL
);

CREATE TABLE sessions (
    session_id TEXT PRIMARY KEY,
    workspace TEXT NOT NULL
);

CREATE INDEX idx_messages_session_id ON messages(session_id);
