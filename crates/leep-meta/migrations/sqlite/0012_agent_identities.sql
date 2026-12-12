-- Delegated agent identities (ADR 0112): one row per identity a token with
-- the `spawn` grant made, named `<parent>/<name>`. Only the token's blake3
-- digest is kept. Rows are never deleted: a revoked or expired row is the
-- record of who spawned it (`parent`, at `created`) and who revoked it
-- (`revoked_by`, at `revoked`), so names are never reused. Grants are
-- columns: `refs`, `paths` and `checks` hold newline-separated lists (no
-- item may contain a newline). Descendants of `x` are the names between
-- `x/` and `x0` ('0' follows '/'), a range scan on the primary key. v11
-- servers never read the table, so they keep working beside the migration
-- (ADR 0023).
CREATE TABLE agent_identities (
    name TEXT PRIMARY KEY,
    repo_id INTEGER NOT NULL DEFAULT 1,
    parent TEXT NOT NULL,
    root TEXT NOT NULL,
    digest BLOB NOT NULL UNIQUE,
    role TEXT NOT NULL,
    refs TEXT NOT NULL DEFAULT '',
    paths TEXT NOT NULL DEFAULT '',
    checks TEXT NOT NULL DEFAULT '',
    review INTEGER NOT NULL DEFAULT 0,
    spawn INTEGER NOT NULL DEFAULT 0,
    review_for INTEGER NOT NULL DEFAULT 0,
    author TEXT,
    github TEXT,
    created INTEGER NOT NULL,
    expires INTEGER NOT NULL,
    revoked INTEGER,
    revoked_by TEXT
);
CREATE INDEX agent_identities_parent ON agent_identities (parent, expires);
