UPDATE subagents
   SET notice_id = 'notice_' || id
 WHERE mode = 'detached' AND notice_id IS NULL;

CREATE UNIQUE INDEX idx_subagents_notice_id
    ON subagents(notice_id)
 WHERE notice_id IS NOT NULL;

CREATE INDEX idx_subagents_pending_notices
    ON subagents(parent_session_id, ordinal)
 WHERE notified_at IS NULL
   AND (mode = 'detached' OR notice_id IS NOT NULL)
   AND status NOT IN ('running', 'cancelling', 'finalization_failed');
