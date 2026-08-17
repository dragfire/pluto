-- Host-execution approvals the user chose to keep beyond one call.
--
-- Scoped to a workspace, never global: a grant is a statement about a project
-- the user trusts, and a table shared across every directory would let a repo
-- inherit an approval given somewhere else.
--
-- `key_kind` is stored beside `key_json` rather than being inferred from the
-- payload's shape. The two key kinds mean different things — an argv prefix is
-- compared positionally, an exact command only by equality — and a decoder
-- that guessed from the JSON would be one ambiguity away from comparing an
-- exact command as a prefix.
--
-- `expires_at` is Unix seconds and NOT NULL: every persisted grant has an end.
-- A nullable column here would make "until revoked" the easy default, and an
-- approval nobody remembers giving is the failure mode this table exists to
-- avoid.
CREATE TABLE permission_grants (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    workspace  TEXT    NOT NULL,
    tool       TEXT    NOT NULL,
    reason     TEXT    NOT NULL,
    key_kind   TEXT    NOT NULL,
    key_json   TEXT    NOT NULL,
    expires_at INTEGER NOT NULL
);

CREATE INDEX idx_permission_grants_workspace ON permission_grants(workspace);
