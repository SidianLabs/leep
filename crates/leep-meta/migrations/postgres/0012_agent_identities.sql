-- Delegated agent identities (ADR 0112): one row per identity a token with
-- the `spawn` grant made, named `<parent>/<name>`. Only the token's blake3
-- digest is kept. Rows are never deleted: a revoked or expired row is the
-- record of who spawned it (`parent`, at `created`) and who revoked it
-- (`revoked_by`, at `revoked`), so names are never reused. Grants are
-- columns: `refs`, `paths` and `checks` hold newline-separated lists (no
-- item may contain a newline). Descendants of `x` are the names between
-- `x/` and `x0` ('0' follows '/'): `name` sorts bytewise (COLLATE "C"), so
-- that is a range scan on the primary key whatever the database's
-- collation. v11 servers never read the table, so they keep working beside
-- the migration (ADR 0023).
CREATE TABLE agent_identities (
    name TEXT COLLATE "C" PRIMARY KEY,
    repo_id BIGINT NOT NULL DEFAULT 1,
    parent TEXT COLLATE "C" NOT NULL,
    root TEXT NOT NULL,
    digest BYTEA NOT NULL UNIQUE,
    role TEXT NOT NULL,
    refs TEXT NOT NULL DEFAULT '',
    paths TEXT NOT NULL DEFAULT '',
    checks TEXT NOT NULL DEFAULT '',
    review BOOLEAN NOT NULL DEFAULT FALSE,
    spawn BOOLEAN NOT NULL DEFAULT FALSE,
    review_for BOOLEAN NOT NULL DEFAULT FALSE,
    author TEXT,
    github TEXT,
    created BIGINT NOT NULL,
    expires BIGINT NOT NULL,
    revoked BIGINT,
    revoked_by TEXT
);
CREATE INDEX agent_identities_parent ON agent_identities (parent, expires);
