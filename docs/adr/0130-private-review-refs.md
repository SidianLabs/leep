# 0130. Private review refs
Status: Proposed
Date: 2026-12-17

Nothing here is built. It would build on
[0007](0007-token-authentication.md) (tokens),
[0011](0011-review-service.md) (reviews),
[0059](0059-unreachable-changeset-gc.md) (changeset gc) and
[0112](0112-delegated-agent-identities.md) (agent identities), and borrow its
shape from [0054](0054-multiple-repositories-per-server.md).

## Context
Every token that may read a Leep server may read all of it. For Leep's own
server there is a second audience: the mirror copies each `review/` ref to
public GitHub within seconds.

Some changes must not be read by everyone before they land. Today such a
change never touches the server. Its author mails a diff to the coordinator,
who applies it by hand. The change then has no history, no review on the
server and no record of who read it, and a second version is a second mail.

We want a review ref that the mirror skips and only named identities can read.

## Decision

### 1. Private state is kept apart, not filtered
**A private ref, and everything made on it, lives in tables and blob keys of
its own.** The server answers an ordinary request from the same tables as
today, so it cannot show what is in the others. Nothing has to remember to
hide anything.

The alternative is a mark on the row and a check in each of some sixty
routes. There, one forgotten check is a leak, and so is every new route whose
author did not think of it. Here a forgotten case is a missing feature: a
reader gets a 404.

| Today | Private |
|---|---|
| `refs`, `ref_log` | `private_refs`, `private_ref_log` |
| `changesets` | `private_changesets`, keyed by ref and id |
| `derived`, with reviews, checks and signatures | `private_derived`, keyed by ref, kind and key |
| blobs by hash | blobs by hash under `private/<ref id>/` |

A `PrivateView` store puts one private ref's tables on top of the ordinary
ones: it reads its own first and then the ordinary ones, and it writes only
its own. `Repo` runs on it unchanged, as ADR 0054 plans for a scoped store.
The ordinary store never knows that the view exists.

Two rules follow from this:

- A private changeset may have ordinary parents. An ordinary changeset never
  has a private parent, because the ordinary store does not know the id and
  refuses it as unknown, as it does now.
- Each private ref stands alone. One private ref cannot be stacked on another.

Requests for a private ref go to `/v1/private/{ref id}/...`, with the same
tail, body and answer as today. The ref id is random and means nothing. The
CLI finds it from the name.

### 2. Who may read, and who decides

- **Who may make one:** an identity whose tokens-file entry says
  `"private": true`. The operator gives it. A spawned child gets it only if
  its parent has it and asks for it.
- **Who may read one:** its owner, the readers its owner named, and the
  readers the operator set for the whole server (`--private-readers`). Names
  are exact. `alice` does not stand for `alice/worker-1`.
- **Who may change it:** the owner, and those readers the owner named as
  writers.
- **Who decides:** the owner, for their own ref. The server-wide readers exist
  so that nobody can hide work from the maintainer. They are shown on every
  private ref, and the owner cannot remove them.
- The owner may add or remove a reader at any time. Removal stops later reads.
  It does not take back what was read.
- Each change of readers, and each reader's first read, is a row in
  `private_ref_log`. Every reader can see it.

A server without authentication has no identities to name, so it refuses to
make a private ref.

### 3. What everyone else sees

| Where | What it shows of a private ref |
|---|---|
| The mirror | Nothing. Its identity is not a reader, and it asks only the ordinary routes. It also refuses a `--ref` or `--ref-prefix` under `private/`, so a mirror given a reader's token by mistake still skips them. |
| Ref list, ref log, `resolve`, short ids | Nothing. The private log does not use the ordinary log's sequence, so there is no gap to notice. A short id is never ambiguous because of a private changeset. |
| Event feed | Nothing is emitted, not even a bare "something moved". An event carries paths, and paths can say enough. |
| Sessions, `who`, overlap notices | Nothing. A create on a private ref does not update the caller's session, or its paths would show which files it is in. The cost: nobody is warned that they are editing the same file. |
| Notes | None can be left on a private changeset. Reviews do that job. A note on a path stays an ordinary note, and everyone reads it. |
| Context packs | Nothing. For a reader who asks about the private ref, the pack is made through the view. |
| Search, log, blame, diff, files | Nothing. A reader asks through the view and gets the private tree. |
| Review requests | Nothing. A reader lists the private refs they may read with `leep private list`. |
| A web UI | Leep has none today. One would be an HTTP client with a person's token and would see what that person may see. It must mark a private ref clearly. |
| Server logs | The operator sees the random ref id and the caller, never the ref's name. |
| Metrics | One count of private refs, with no names. |

### 4. Before it lands: can anyone learn that an id exists?
**No.** For anyone who is not a reader, a private ref, a private changeset and
an id that was never used give the same 404. An ordinary route never looks in
the private tables, so the time an answer takes says nothing either. Under
`/v1/private/`, an unknown ref id and one the caller may not read also give
the same 404, from the same lookup.

Two places need care:

- **Files.** `POST /v1/blobs/missing` tells whether the server holds a file
  with a given hash, so a person who guesses the content could test the guess.
  It does not see private blobs. A private upload stores its own copy even
  when the ordinary store has the file, and never says so.
- **Names.** The name `private/x` might be taken. Only identities that may
  make private refs can try it, and they would learn that the name is in use.
  Keep names neutral.

### 5. When it lands
**A private changeset never becomes public. A copy does.**
`leep land --squash --ref main` makes a new ordinary changeset from the
working files, uploads its files the ordinary way and lands it. The private
commits, their messages, the reviews and the ref's name stay private.
`leep land` without `--squash` from a private ref to an ordinary one is
refused.

From that moment the change is public. Its diff shows what was fixed, and the
mirror has it on GitHub within seconds. Everything that should happen first,
such as updating a server, has to happen before the land.

The new changeset exists for a moment before `main` moves. Nothing lists it,
and its id cannot be guessed. Creating it must not update the caller's
session, as in section 3, or the event feed would name its files early.

- **Reviews.** A review belongs to the private changeset, and the land policy
  judges the ordinary one. A reader whose approval is required has to give it
  on the new changeset, which then exists before it lands. So the server
  carries an approval over if the two have the same files and the same base.
  It shows the reviewer and the verdict, not the text and not where it came
  from.
- **Checks.** They carry over under the same rule. CI that runs on the mirror
  never sees a private ref, so a reader has to run the checks and post them.
- **The link back.** The private ref's log records the id it landed as. The
  landed changeset records nothing about the private ref. The row that
  [0129](0129-merges-know-what-a-squash-holds.md) proposes for a squash would
  name private ids, so such a land writes none. A branch stacked on the
  private ref can then meet the conflicts that ADR 0129 describes.

### 6. Garbage collection and backup

- **Garbage collection** treats the ordinary parents of every private
  changeset as roots, or the base of a private ref could be swept away. The
  operator's gc therefore reads the private tables. Its report gives a count,
  not ids.
- A private ref's own data is not collected piece by piece. It goes as a
  whole, with the ref: its rows, then its blobs. Deleting one is the owner's
  act, and follows the same rule as deleting any ref.
- A private ref nobody has touched for 90 days is reported to its readers by
  `leep private list`. It is never deleted by itself.
- **Backups** hold private refs, because losing one can lose the only copy of
  a fix. Whoever can read the backup can read them. `--without-private` leaves
  them out, for a copy that goes elsewhere. `leep-server verify` checks them
  like the rest.

### 7. A reviewer who is not the author
1. The owner names them: `leep private share private/x --reader bob`. The
   server tells nobody. The owner says it through a channel they trust.
2. Bob runs `leep switch private/x`, reads the diff, builds and tests.
3. Bob runs `leep review approve` or `reject`, with text only readers see.
4. A reviewer who should only look cannot write, so the branch stays what the
   owner made.

A reviewer agent needs an identity of its own. If it runs with the owner's
token, the log cannot tell who read what.

### 8. What it does not protect against

- **The operator**, and anyone who can read the database, the blob store or a
  backup. Nothing is encrypted for the readers.
- **A reader who passes it on**, by intent or not. An agent that puts it into
  a session title, a note on a path, a commit message elsewhere or a public CI
  run has published it.
- **The model provider** of an agent that reads it.
- **A stolen token** of a reader, until it is revoked.
- **The working copy.** The files are plain files on the reader's disk.
- **The land itself.** The diff tells an attentive person what was wrong, and
  it is public before others have updated.
- **Guesses from outside.** A person who can see disk use, database size or
  traffic can tell that something private is being worked on.

## `leep apply` is its own small change
`leep apply FILE` would take a diff into the working files and leave conflict
markers where it does not fit. It belongs outside this ADR. It needs no server
change, it is useful for any diff that arrives by mail or from a git user, and
it makes today's way bearable: the coordinator applies a mailed fix with one
command. It needs a diff that carries whole files for new and binary files,
which is the part to design.

**Build it first.** If fixes of this kind stay rare, it may be enough.

## Alternatives considered

- **A mark on ordinary rows and a check in every route.** Less storage code,
  and fewer new tables. But it fails open, for the reason in section 1. During
  a rolling upgrade, an old server would also show everything.
- **Only tell the mirror to skip a prefix.** A few lines, and it keeps a change
  off GitHub. But every token on the server still reads it. It also hangs on
  one setting of one process.
- **A second server for private work.** Works today with nothing built but
  `leep apply`, and it separates more strongly than tables do. It has its own
  tokens, backups and upgrades, and the change is carried over as a diff. This
  is the right answer for a team that needs to keep the operator of the main
  server out.
- **A private repository on the same server (ADR 0054).** Fits larger work. It
  needs all of ADR 0054 first, and it shares blobs through membership rows,
  where this design copies them. If ADR 0054 is built first, a private ref
  should be a small fork under it, and sections 2 to 8 still hold.
- **Encrypting the content for its readers.** Also keeps the operator out. But
  the server could then not merge, search, check or diff it.

## Consequences

- A fix can have history, review and a list of who read it before it is
  public.
- Ordinary requests cost what they cost today. Gc reads one more table.
- It is a large change for a rare need: four tables on two databases, a second
  layer in the blob store, a route prefix, a grant, and work in gc, backup,
  verify and the CLI. It touches sign-in and stores, so the maintainer agrees
  first and two people read it.
- The contract tests must prove the separation: after a random history on a
  private ref, every ordinary route gives the same bytes as on a server that
  never had it. That test is written first.
- Files changed on a private ref are stored twice until the ref is deleted.

## Open questions for the maintainer

1. Is `leep apply` with mail enough for now?
2. Who are the server-wide readers of Leep's own server?
3. Should an approval carry from the private changeset to the landed one, as
   section 5 says, or should the reviewer look at the final changeset again?
   Looking again is safer and means the change is on the server, unlisted, for
   as long as that takes.
