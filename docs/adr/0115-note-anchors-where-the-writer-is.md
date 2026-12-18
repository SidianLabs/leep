# 0115. Note anchors where the writer is
Status: Accepted
Date: 2026-12-13

Amends [0098](0098-notes.md) (notes).

## Context
A path note is anchored at a revision: the file's content there is what
staleness compares against later. Before this ADR the server picked the
revision from `at`, the `at_candidates` a CLI sent (its working copy's ref,
then its base), the session's target ref and the default ref. Wave 8 of the
agent trials hit three gaps:

- The MCP server sent no candidates. A land ends the agent's session, so a
  note on a file the agent had just landed on its own review ref was tried
  only at the default ref: 400, "note anchor is not a file or directory".
- Listings and `note show` judged staleness at the default ref unless told
  otherwise. A note on a file that exists only on the writer's review ref
  was STALE the moment it was written, and context packs and notices drop
  stale agent notes.
- Agents wanted to write notes before there is a file: on a path they plan
  to add, on a ref (an integration branch's rules), and on a review request
  (what a reviewer found).

## Decision

### 1. The writer's position first
A CLI sends its working copy's target ref, then its base, as
`at_candidates`; the server anchors at the first that holds the path. The
ref comes first: a working copy is often behind (another agent landed the
file since its base), and a note anchored at the base's older copy would be
stale at the ref at once, and an owner could not endorse it. The base
catches what only the working copy's own work has, such as a file landed
on a review ref while the working copy still targets `main`. The MCP
server, which has no working copy, keeps the ref it last landed on and the
changeset it landed, and sends those in that order. An explicit `at` is
still the only revision tried.

A first cut sent the base first. The integrated coordination demo showed
why that is wrong: an agent behind `main` wrote a note on a file another
agent had just landed, the note was anchored at the old copy, and the
owner's endorsement was refused as stale (409).

### 2. Staleness where the reader is
`GET /v1/notes?ref=` and `GET /v1/notes/{id}?ref=` take any revision, not
only a ref: a ref name is read as its head, anything else is resolved (a
changeset id, a tag, `~N`); 404 when it names nothing, as for a missing ref
before. The CLI sends its working copy's base by default (`--ref` still
overrides, `@` resolved locally); the MCP server sends the changeset it last
landed. Against a server from before this ADR, which answers 404 for an id,
both ask again without `ref` and get the old answer.

### 3. New anchor types
`anchor.type` may now be:

- `planned`: a repository path that need not exist. Anchored at the first
  revision tried that names a changeset (the writer's base, normally), with
  no blob. If the path exists at the revision picked, the note is written as
  a plain `path` note instead. A planned note takes no lines and cannot be
  endorsed. It is listed by `path=` with the path's notes and is included in
  context packs and `note.added` event paths. It is never stale: it stays a
  plan until it is superseded, retracted or expires, also once the file
  exists.
- `ref`: a ref name, stored by name, with `at` set to the ref's head when the
  note is written. 400 if the ref does not exist. Stale once the ref no
  longer exists. Listed by `anchor_ref=`.
- `review`: a review request id in decimal, with `at` set to the changeset
  the request asks about. 400 if the request does not exist. Stale once the
  request is no longer open. Listed by `review=`.

`NoteEntry` is unchanged; `anchor_type` carries the new words, so a client
from before this ADR shows them as an anchor it does not know, and path and
changeset notes look the same as before.

### 4. Schema
No column changes. Migration 0013 (SQLite and Postgres) adds a partial index
on planned notes and raises the schema version, so a server from before it,
which cannot parse the new anchor types, refuses to start on a database that
may hold them (ADR 0023). A server after it refuses to write the new types
on a database that has not been migrated: the operator, not the client, can
fix that, so the client gets a 500 and the server log, under the request id,
names the migration to run.

## Consequences
- An agent can write a note on the file it just landed on its own ref,
  through the CLI or MCP, without `--at`, and sees it fresh.
- Staleness is relative to the reader: the same note can be fresh for its
  author on a review ref and stale for an agent on main. That is the point:
  it says whether the note still matches what the reader has.
- Planned notes let agents coordinate on files before they exist; a typo'd
  path in a plain path note is still refused, since `planned` is explicit.
- Ref and review notes cost a lookup each when listed, within the listing's
  existing check budget.
