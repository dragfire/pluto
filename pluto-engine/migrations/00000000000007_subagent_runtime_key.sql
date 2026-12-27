-- Rows written before this migration keep a NULL key: they are excluded from
-- operation-page collection but remain reachable by explicit subagent id.
ALTER TABLE subagents ADD COLUMN runtime_key TEXT;
