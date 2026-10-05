-- Summarizing-compaction checkpoints.
--
-- A `summary` entry replaces a span of conversation in the *assembled request*
-- while the rows it covers stay in this table untouched. `covers_through_id`
-- names the newest row the summary consumed, which is the only thing that makes
-- a checkpoint reconstructible: `entry_kind` alone says an entry is a summary
-- without saying what it stands in for, and the loader that flattens history
-- discards row ids.
--
-- Nullable because it is meaningful only for `entry_kind = 'summary'`; every
-- other row leaves it NULL. A CHECK constraint tying the two together was
-- considered and rejected: SQLite cannot add one to an existing table without
-- rewriting it, and a rewrite of the history table is a worse trade than a
-- column whose meaning is scoped by `entry_kind` exactly as
-- `interruption_cause` and `agent_transition_json` already are.
--
-- Covered rows are never deleted. That is what makes publishing a checkpoint a
-- single INSERT, so a crash leaves either the previous checkpoint or the new
-- one and no interleaving produces a third state.
ALTER TABLE messages ADD COLUMN covers_through_id INTEGER;

-- Checkpoint selection reads `entry_kind = 'summary'` ordered by coverage, and
-- the uncovered tail reads `id > ?` with summaries excluded. Both are per
-- session and both run on every assembled request once compaction is enabled.
CREATE INDEX idx_messages_session_kind ON messages(session_id, entry_kind, id);
