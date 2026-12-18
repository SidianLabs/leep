# 0130. Private review refs
Status: Proposed
Date: 2026-12-17

Only the stopgap, the private checkout (below), is built; the rest of this
record is proposed. It would build on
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

**Each private ref is served by a `Repo` of its own, which shares nothing
with the ordinary one:** not its caches (tree nodes, history, ancestry,
search filters, blobs), not its blob store layer, and it has no coordination
store. That is the single guard for what is not a table:

- **Hooks.** A create or a land runs hooks that write ordinary state:
  sessions and their notices, events, notes, review requests. All of them
  hang off the coordination store, and today's code already skips them where
  there is none. The private `Repo` has none, so none of them runs. What a
  hook writes as a derived row, such as `created-by-v1`, goes to
  `private_derived` like every other derived row.
- **Caches keyed by a hash.** The ordinary `Repo` never reads a private
  object, so none of its caches can hold one, and an ordinary
  `GET /v1/blobs/{hash}` cannot be answered from one. Changeset ids are
  content hashes, so an id names the same changeset on both sides; shared
  ancestry caches would be correct, but nothing is shared anyway.
- **Derived segments** belong to the ordinary store. The view writes derived
  rows only to `private_derived`, never to `derived`, so no segment pass,
  merge or retirement sees them, including rows keyed by content (trigrams,
  history nodes, log-filter names). A private read of an ordinary key reads
  the ordinary rows and segments; a row derived anew is written to
  `private_derived`.
- **Gc's own rows** (claims, dooms, condemned blobs) only ever name ordinary
  blobs (section 6).

A contract test proves it, beside the one in Consequences: after random
private creates, lands, reviews and reads, every ordinary table and every
blob key outside `private/` is byte for byte what it was.

Two rules follow from this:

- A private changeset may have ordinary parents. An ordinary changeset never
  has a private parent, because the ordinary store does not know the id and
  refuses it as unknown, as it does now.
- Each private ref stands alone. One private ref cannot be stacked on another.

Requests for a private ref go to `/v1/private/{ref id}/...`, with the same
tail, body and answer as today. The ref id is random and means nothing. The
CLI finds it from the name.

### 2. Who may read, and who decides

- **Who may make one:** an identity whose grants include `private`. It is a
  new field of the grants of ADR 0112: in the tokens file, in the spawn
  request and in the identity table, `false` when absent. The table is
  persisted, so the change follows the `change-persistent-format` skill. The
  operator gives it to a root. A spawned child gets it only if it asks and its
  parent has it, and the intersection narrows it like `spawn`, so a root that
  loses it takes it from its whole lineage.
- **Who may read one:** its owner, the readers its owner named, and the
  readers the operator set for the whole server (`--private-readers`).
- **Names are exact,** on purpose, unlike the review lineage rule, where
  `alice` stands for her descendants. Reading is given to one identity at a
  time. An agent that needs it is named itself, and revoking it changes
  nothing else. With the lineage relation, naming a person would also open
  the ref to every agent they spawn later.
- **Who may change it:** the owner, and those readers the owner named as
  writers.
- **Who decides:** the owner, for their own ref. The server-wide readers exist
  so that nobody can hide work from the maintainer. They are shown on every
  private ref, and the owner cannot remove them.
- The owner may add or remove a reader at any time. Removal stops later reads.
  It does not take back what was read.
- Each change of readers, and each reader's first read, is a row in
  `private_ref_log`. Every reader can see it.
- **When the owner goes:** if the owner's identity is revoked or expires, or
  its entry leaves the tokens file (a spawned owner goes with its root), the
  ref keeps its data and becomes read-only. Readers go on reading, and nobody
  writes. Only the server-wide readers may then change readers or delete it,
  with the maintainer's agreement. A tokens-file entry added again under the
  same name gets the ref back, as it gets back everything else that name has.
- **Upgrade order.** A server too old for the field refuses the tokens file at
  start (`deny_unknown_fields`) and, on SIGHUP, keeps its old tokens without a
  word. So `private` goes into the tokens file only when every server reads
  it. The store feature in section 6 keeps older servers off the store anyway.

A server without authentication has no identities to name, so it refuses to
make a private ref.

### 3. What everyone else sees

| Where | What it shows of a private ref |
|---|---|
| The mirror | Nothing. Its identity is not a reader, and it asks only the ordinary routes. It also refuses a `--ref` or `--ref-prefix` under `private/`, so a mirror given a reader's token by mistake still skips them. |
| Ref list, ref log, `resolve`, short ids | Nothing. The private log does not use the ordinary log's sequence, so there is no gap to notice. A short id is never ambiguous because of a private changeset. |
| Event feed | Nothing is emitted, not even a bare "something moved". An event carries paths, and paths can say enough. |
| Sessions, `who`, overlap notices | Nothing. A create on a private ref does not update the caller's session, or its paths would show which files it is in. The cost: nobody is warned that they are editing the same file. |
| Notes | None can be left on a private changeset. Reviews do that job. A note on a path stays an ordinary note, and everyone reads it, so a reader can publish private content in one, as in any ordinary write. That channel is open. |
| Context packs | Nothing. For a reader who asks about the private ref, the pack is made through the view. |
| Search, log, blame, diff, files | Nothing. A reader asks through the view and gets the private tree. |
| Review requests | Nothing. A reader lists the private refs they may read with `leep private list`. |
| A web UI | Leep has none today. One would be an HTTP client with a person's token and would see what that person may see. It must mark a private ref clearly. |
| Server logs | The operator sees the random ref id and the caller, never the ref's name. |
| Metrics | One count of private refs, with no names. |
| Limits | A private route takes the class of its tail (the prefix is stripped before `limits.rs` classifies a path), so a search under a private ref takes a search permit. |

### 4. Before it lands: can anyone learn that an id exists?
**Not from the private tables.** For anyone who is not a reader, a private
ref, a private changeset and an id that was never used give the same 404. An
ordinary route never looks in the private tables, so the time an answer takes
says nothing either. Under `/v1/private/`, an unknown ref id and one the
caller may not read also give the same 404, from the same lookup.

Two places need care:

- **Files.** `POST /v1/blobs/missing` tells whether the server holds a file
  with a given hash, so a person who guesses the content could test the guess.
  It does not see private blobs. A private upload stores its own copy even
  when the ordinary store has the file, and never says so.
- **Names.** The name `private/x` might be taken. Only identities that may
  make private refs can try it, and they would learn that the name is in use.
  Keep names neutral.

The copy that lands is another matter (section 5).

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

- **Reviews do not carry.** The landed copy is reviewed on its own. Its
  creator is the identity that made it, recorded by `POST /v1/changesets` as
  for any create, and the lineage rule judges every verdict on it against
  that identity. The reviewer who approved the private changeset looks at the
  copy again before it lands. A carry would need the copy to name the private
  changeset in `leep.rebased_from`, which would publish the private id.
- **Checks** are posted on the copy too. CI that runs on the mirror never sees
  a private ref, so a reader runs them and posts them.
- **The copy before it lands.** It is an ordinary changeset from its create.
  Any read token can read it by id, and ids are not secret:
  `GET /v1/resolve-prefix` answers four hex digits with up to ten ids, so
  65,536 requests list every changeset on the server. So the change is
  readable from the copy's create until the land, and the mirror publishes it
  at the land. Keep that time short: make the copy when its reviewer is
  ready, and land it when the verdict is in. Creating it must not update the
  caller's session, as in section 3, or the event feed would name its files.
- **The link back.** The private ref's log records the id it landed as. The
  landed changeset records nothing about the private ref. The row that
  [0129](0129-merges-know-what-a-squash-holds.md) proposes for a squash would
  name private ids, so such a land writes none. A branch stacked on the
  private ref can then meet the conflicts that ADR 0129 describes.

### 6. Garbage collection and backup

- **A store feature.** The first private ref records the store feature
  `private-refs` ([0055](0055-store-format-features.md)). A binary that knows
  ADR 0055 but not this feature refuses the store, so an older gc, backup,
  verify or server never runs on it. Binaries from before ADR 0055 do not
  check features, and the operator rule of ADR 0055 applies: none of them
  runs against the store once it is upgraded.
- **Roots.** Garbage collection takes the ordinary parents of every private
  changeset as roots, beside refs and the ref log, so the base of a private
  ref is never swept, however old. Its report gives a count, not ids.
- **Private blobs are not ordinary blobs.** Gc lists, marks and deletes only
  blobs outside `private/`, and its claim, doom and condemned rows never name
  a private one. A private changeset names ordinary blobs only in the trees it
  inherits from its ordinary parents, which those roots keep live, because a
  private upload always stores its own copy (section 4). So private writers
  take no part in the fence.
- **Packs.** The ordinary repack never reads `private/`. A private object is
  never packed with ordinary ones, nor stored as a delta of one: it stays
  loose, or is packed only under its own prefix. Deleting the ref then
  deletes one prefix, and a backup without private refs skips one prefix.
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
  it is public before others have updated. The copy can be read from its
  create (section 5).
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

## The private checkout is the stopgap this replaces
`leep private on` marks a checkout so that every command that would write
to the server refuses there before it sends anything, and the client
refuses any request that writes from a process started inside it, so it
stops `leep-mcp` and `leep-git` there too (not `leep-soak`, which has a
client of its own; and under cargo a write to a server on loopback passes,
so tests run in a marked checkout). It guards against a slip in that
checkout, not against a program started elsewhere or another client, and
it was built so that today's way (no commit, diffs by mail) is safer until
private refs exist. Once they do, the mark can become "this checkout lands
only on a private ref".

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
  Private reads derive again what ordinary rows already hold for ordinary
  keys they miss in the private cache, and a private `Repo` has caches of its
  own, which a server's memory plan has to allow for.
- Limits: at most 16 private refs per owner and 64 readers per ref, and
  `--private-max-bytes` per ref (1 GiB by default), counted on upload. The
  private ref log is never pruned; it holds a row per reader change and per
  first read.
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
