ALTER TABLE subagents ADD COLUMN continuation_of_id TEXT REFERENCES subagents(id);
ALTER TABLE subagents ADD COLUMN history_start_message_id INTEGER NOT NULL DEFAULT 0;

CREATE INDEX idx_subagents_child_session
    ON subagents(child_session_id, ordinal);

CREATE UNIQUE INDEX idx_subagents_one_active_run_per_child_session
    ON subagents(child_session_id)
 WHERE status IN ('running', 'cancelling', 'finalization_failed');
