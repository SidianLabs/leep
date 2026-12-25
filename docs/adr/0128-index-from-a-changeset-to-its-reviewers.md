# 0128. An index from a changeset to its reviewers
Status: Proposed. The trigger, the undo, the command and the order of the limits
were decided by the coordinating agent in the owner's absence, and are open to
his word.
Date: 2026-12-17

Amends:
- [0119](0119-agent-identities-as-signed-tokens.md): with the marker below, a
  decision no longer reads the roster whole, only the rows of the names that
  reviewed. Which verdicts count does not change.
- [0055](0055-store-format-features.md): a tool may remove a feature in one
  case (below).
- [0023](0023-schema-migrations.md): the write guards below are made and
  removed at run time, outside the versioned migrations, and are not part of
  the schema version.
- The costs given in
  [0085](0085-review-verdicts-carry-across-identical-rebases.md). Its limits, as
  amended on 2026-12-17, stay: raising them is proposed here and not decided.

## Context
A review is a `review-v1` row keyed by a hash of the changeset and the
reviewer's name. Nothing lists a changeset's reviews, so every reader looks
up every possible reviewer on every changeset: the write tokens, and since
ADR 0119 each live delegated reviewer. A land that compares 16 reviewed
origins does 160,000 lookups with 10,000 live reviewers, nearly all of them
misses. That is why a land reads at most 64 origins, 16 of them reviewed (ADR
0085), and why listing 100 review requests takes two seconds.

## Decision
**One row per review, saying that it exists and who posted it.** Kind
`review-by-changeset-v1`:

- key: the first 16 bytes of the changeset id, then the first 16 bytes of the
  review's own `review-v1` key;
- value: postcard `ReviewRef { changeset: ChangesetId, reviewer: String,
  review: Hash, posted: Posted }`.

`review` is `Hash::of_object("review-row", value)` of the `review-v1` value the
row was written with. It ties the two together: if it is not the hash of the
stored review, `posted` is about another verdict and is read as `Unknown`. The
review itself still counts as found. `posted` records which token the verdict
was posted with, so a decision can use it:

- `Unknown`: the row does not say;
- `Listed`: a tokens-file entry, for itself or for another reviewer;
- `Signed { jti: String, expires: i64, ancestors: Vec<String> }`: a signed
  token (ADR 0117), a login's or a delegated identity's (ADR 0119), with the
  token's id and expiry and the ids of the tokens above it, root first (none
  for a login).

This ADR only records it. Decisions judge a verdict as ADR 0119 says.

`posted` is kept as long as its review, which is for good: nothing removes a
review (below). The roster rows of delegated identities go a day after their
token expires (ADR 0119), but which token posted which verdict stays. That is
a choice: a later decision can judge a verdict by the token that gave it,
however old. A reader of the database or of a backup learns from it a
token's id, its expiry and the ids of the tokens above it, the same as the
roster rows already said while they lasted. Nothing in it lets anyone use or
forge a token: a token's id is not the token, and no hash or part of a token is
stored.

The rows of one changeset are neighbours, so one range read lists its
reviewers. The verdict is not in the row. It stays in `review-v1`, so there is
one copy of it and nothing can disagree with it.

`put_review` writes both rows with the declared write below, the index row
first. The trait promises only that after an error some first part of the rows
is stored, and that is enough: a reader can meet an index row with no review,
which counts as no review, or one whose `review` is of the verdict before, but
never a review with no row. The order is part of the new method's contract, and
its contract check stops a write half way to prove it. The database backends
write both at once.

**How a decision reads.** (1) The marker below. (2) One range read per
changeset. (3) For the delegated names found, and only those, their roster rows
and the rows of the tokens above theirs (ADR 0119), to drop expired and revoked
tokens; a delegated name with no roster row does not count, and any other name
counts only if the tokens file lets it review, both as now. (4) The `review-v1`
rows of the names left. Steps 3 and 4 are batched lookups for all the origins
together. The roster is no longer read whole. A row that does not decode could
hide a name, so that changeset is read the old way.

The range read is `MetaStore::list_derived(kind, after, limit)`, which every
backend has and the contract test covers. It returns keys strictly greater than
`after`, so `after` is the key just before the prefix followed by 16 zero bytes:
the prefix less one, as a number, followed by 16 bytes of `ff`. An all-zero
prefix has no key before it and passes `None`. Pages hold 64 rows; the read goes
on from the last key while a page is full and all of it has the prefix, so a
changeset with more than 64 reviewers takes more than one. No new read method is
needed.

**Two changesets with the same first 16 bytes** share a range. The value holds
the whole changeset id, and a reader skips rows of another one. The value
check alone is not enough: if the second half of the key were a hash of the
name alone, the same reviewer's rows for the two would have one key, and the
later would replace the earlier, whose rejection would then be missed. Such a
pair costs some 2^64 hashes to make on purpose. Taking the second half from
the `review-v1` key, which hashes the whole changeset id with the name, keeps
the two rows apart.

## How a decision knows the rows are complete
A marker row (`review-by-changeset-complete-v1`, one fixed key) says every
review has its row. Every decision reads it. Without it the old lookup is
used, with the same answer as today at today's cost. It is read each time and
not remembered, so a restore or an undo counts from the next decision.

`leep-server index-reviews` writes it, once, in this order:

1. Record the store feature `review-by-changeset` (ADR 0055), so a server that
   checks features and does not know this one no longer starts on the store.
2. Set the guard below. The method answers whether the backend has one. If not,
   the command prints the operator rule (stop every older server first) and
   stops, unless it was given `--old-servers-stopped`.
3. Fill. A `review-v1` row names its reviewer but not its changeset, so hash
   each stored changeset with each name that occurs, as `verify --full` does.
   Review requests name changesets, so those are tried first, and it stops when
   no review is left over. For each match it reads the index row, then the
   review, and:
   - no row: writes one with `posted` as `Unknown`;
   - a row whose `review` is not the stored review's hash: replaces it the same
     way;
   - any other row: leaves it, since it may know more.

   Both writes are `cas_derived`, expecting no row or the row it read, so a
   review posted meanwhile keeps its own row.
   A review that does not decode names nobody and is skipped and reported; the
   old lookup does not count it either. (Amended 2026-12-25, below: such a
   review keeps the marker from being written.)
4. Read back that the guard is set, and refuse to go on if it is not, unless the
   backend has none and step 2 was let through. So a store handle that does not
   pass the guard on cannot end in success.
5. Write the marker.

**Reviews of changesets that are not stored.** `verify --full` reports such
reviews today, so they exist. If the changeset is stored again, the old lookup
finds the review and the range read would not. So the marker's value lists them:
the `review-v1` key and the reviewer's name of each, 64 at most. A decision
hashes each changeset it reads with each of those names, and a hash that equals
the key is a reviewer found, as if by a row that says `Unknown`. That is no
extra read, and at the most 64 names for 256 changesets is 16,384 hashes, about
2.4 ms; with none it is nothing. Running the command again gives a row to those
whose changeset is back and takes them off the list.

With more than 64 the command writes no marker, lists the first 64 by key
and counts the rest. The index rows it wrote stay, unused without the marker.
The store stays correct on the old lookup, at today's cost. The operator either restores the
missing changesets and runs it again, or runs `--undo`, so that older servers
are not locked out for nothing. There is no tool that deletes a review, and this
ADR does not add one.

It prints how many reviews are left as it goes. Killed anywhere, it leaves no
marker, and running it again finishes. It runs beside servers of this version:
they use the old lookup until the marker exists, and already write the rows of
new reviews.

**A new store** starts without the three, as with the features there are
already: each is recorded just before the first row that needs it, none when the
store is created (ADR 0055, 0103, 0104). So a fresh store can still be opened by
an older server. The install steps in `docs/DEPLOY.md` include `index-reviews`,
which is instant on an empty store and records the feature. Until it runs, a
server of this version already writes each new review's index row, without the
feature: the rows are not trusted without the marker, which only
`index-reviews` writes after the feature.

**The in-memory store** (`leep_core::memory`) starts with the marker and answers
that its guard is set: no older process can write to it, so it needs none. Tests
on it, which is most of them, then use the index, and those of the old lookup
remove the marker first. The trait's default stays "has none", so a store that
wraps another and does not pass the methods on fails safe.

**What the fill costs.** At worst a hash for each changeset and name. One takes
146 ns, so a million changesets with 10,000 names take about 24 minutes on one
core, or 3 on eight. That is calculated from the one hash, not run at that size;
until the marker is written the servers use the old lookup. It drops a name once
all its reviews are matched, so the usual case is far below that. Each match
then costs two reads, which go in batches, and one `cas_derived`, a round trip,
8 at a time: for a million reviews at 2 ms each some 4 minutes, not measured. In
memory it holds the 32-byte key of each review not yet matched, in a hash set
for each name. A set is between 44% and 88% full, so a key takes 38 to 75 bytes,
and a million reviews up to 75 MB plus the names. Changesets are read in pages
of ids, never whole.

## Servers of mixed versions
Before the command runs, versions mix freely. Older servers ignore the rows
and read and write `review-v1` as always. A review they store has no row,
which is harmless without the marker, and the command adds it. Rolling back is
safe.

After it, an older server that stores a review would leave one that no newer
server sees, and a rejection would be missed. The feature does not prevent that:
it stops only servers that check features (ADR 0055 and later), and only when
they start. The guard is in the database, so it also stops one that is already
running and one from before ADR 0055.

In `MetaStore` that is three methods:

- set or remove the guard of a kind. It answers whether the backend has one; the
  default does nothing and answers that it has none;
- say whether the guard is set, or that the backend has none, which is the
  default;
- write rows in order, having declared the kind. The default writes them through
  `put_derived_many`: a backend without a guard has nothing to declare, and the
  rows must never be dropped.

Both database backends implement all three, with a contract check, and a store
that wraps another passes them on. Only `index-reviews`, its undo and `restore`
set or remove the guard, never a migration. That departs from ADR 0023, which
puts every schema change in a versioned migration: a migration raises the
schema version, and a server older than it refuses to start, while the guard
exists to work beside older servers until they are stopped, and goes again with
`--undo`. So the triggers are in no checksum, and `migrate --status` prints
each guard's state after the history.

The guard stops servers, not the operator. On Postgres a role or database
setting of `leep.review_index` (`ALTER ROLE ... SET`, or `-c` options in the
connection URL), `session_replication_role = replica`, or `ALTER TABLE derived
DISABLE TRIGGER` lets every write through; `write_guard` reports the last as
unset, and the others not at all. On SQLite any process that registers the
collation passes.

- **Postgres.** A trigger on `derived`, `WHEN (NEW.kind = 'review-v1')`, raises
  unless the setting `leep.review_index` is on. `put_review` turns it on for
  its own transaction only, in the statement that writes the two rows
  (`set_config(..., true)` in a `WITH` the insert reads from). Nothing is set on
  the connection, so a pooler in transaction mode changes nothing. `CREATE
  TRIGGER` waits for writes in progress, so the list in step 3 includes the
  last review any older server stored. An older server goes on reading and
  judging correctly, since `review-v1` still holds everything; posting a review
  there fails with a server error.
- **SQLite.** A trigger for the same kind does nothing but compare with the
  collation `leep_review_index`, which this version registers on each connection
  (the driver has a call for it). SQLite compiles a table's triggers into every
  insert when it prepares it: a connection that has the collation passes, and
  one without it fails with "no such collation sequence". So an older process
  fails on *any* insert into `derived`, not only a review: it can store no
  commit either. `docs/DEPLOY.md` names this as the effect. Reads and deletes
  still work. Unlike on Postgres, the guard stops older processes only, not code
  of this version that forgets to declare; the contract check on Postgres and
  `put_review` being the only writer cover that.

A server does not try a declared write when it starts. The write is one
statement, proved by the contract check, and a trial would need a method of its
own in `MetaStore` to find nothing that the first review would not say.

**What the operator does.** Upgrade every server; then run `leep-server
index-reviews` once. Not running it costs speed only.

From step 2 on, an older server that is still running cannot post a review: each
fails with a server error, and on SQLite every commit too. That holds while the
command runs, after one that was killed or refused the marker, and until it is
undone. In that state (the feature and the guard, no marker) servers of this
version work as before the command, on the old lookup. `verify` reports the
state and names the two ways out: run the command again, or undo it.

To go back to an older version, run `leep-server index-reviews --undo`, which
removes the marker, then the guard, then the feature. Rows left behind may then
be incomplete, or be about a verdict an older server has since replaced.
Nothing reads them without the marker, and the next `index-reviews` mends both.

`upgrade-index` prints one line saying the command is there and what it gains,
and never runs it, because it locks older servers out of the store.

**ADR 0055 is amended:** a tool may remove a feature when everything the
feature added is derived from rows that older versions still write in full.
Here that is `review-v1`.

**Backups** copy `derived` whole, so the marker and the rows travel together.
A backup from before has neither, and its restore uses the old lookup until
the command is run. Copying a store, for
a backup as for a restore, first removes the guard of the one it writes, since
clearing a store with `--force` does not drop a trigger and the rows go in with
plain inserts. After them it sets the guard if the feature is among the rows,
whichever backend they came from, before it commits. A backup without the
feature leaves none, so older servers can post to the restored store. Both
backends that can be restored into have a guard.

## Verify, repair and gc
- `verify --full` already matches every `review-v1` row with its changeset. It
  now also looks for the index row. With the marker present, a missing one is
  an error: "review of X by N has no review-by-changeset row, so a land would
  not see it; run `leep-server index-reviews`". Without the marker it is only
  counted. A marker without the guard, on a backend that has one, is an error
  too. Only `--full` can find a missing row: a review row alone does not say
  its changeset. A review of a changeset that is not stored must be in the
  marker's list. Rows that do not decode, or whose key is not the one their
  value makes, are errors in either mode, and so is a row whose review is not
  stored (`stale_review_index`): both backends write a row and its review in
  one transaction, and nothing removes a review. Such a row only costs a read.
  One whose `review` is not the hash of the stored review is counted, not an
  error.
- `index-reviews` can be run again at any time and adds what is missing.
  `repair` writes no index row: `repair drop --kind review-by-changeset-v1`
  removes the marker first, then the rows, and `index-reviews` writes them
  again. Each verify message names the one to run. `drop` is refused for the
  marker alone, since `--undo` does that.
- `gc` keeps every changeset that has a review, and no clean-up removes a
  `review-v1` row: the one for expired reviewers (ADR 0119) removes their
  roster rows only. So an index row always has its review, and nothing has to
  find index rows to remove.
- The kind is not one of the sweep's per-changeset kinds
  (`PER_CHANGESET_KINDS`), on purpose. `delete_changesets` and the tombstone
  pass delete those rows under the changeset's id, and an index row's key is a
  part of the id followed by a part of the review's key, so the list could not
  reach it. Nor does it need to: the sweep never deletes a changeset that has a
  review (ADR 0059 root 4), and an index row whose review is gone is reported by
  `verify` (above).

## Consequences
- A decision's cost follows the reviews that exist, not the reviewers who
  could have written one.
- One more row per review, some 90 bytes of value and the key, and for a
  delegated identity about 40 more and 33 for each token above its own.
- One trigger on `derived`, whose condition is checked on every insert.
  The limit set for it was 2% of a land or of a bulk insert. Wall time could not
  resolve that (Postgres 16, medians of paired runs): a commit took 2.52 ms with
  it and 2.41 without, a land 1.99 and 1.96, 5,000 rows in one statement 35.8
  and 35.7, with the middle half of the ratios 5 to 10% either side of 1. The CPU
  time of the Postgres backend process does (`/proc/<pid>/schedstat`, medians of
  12 pairs): 20,000 inserts of one row took about 2 µs more each, and 200,000
  rows in one statement no more than without it. 2 µs is 0.1% of a land.
- Without the marker but with the rows (after an undo, or a restore of an older
  backup) a decision costs what it does today and one more read.
- **256 range reads.** Release build, local Postgres 16, a table of a million
  rows with two per changeset, medians of 15 in ms (one server, no network):

  | changesets | one after another | 8 at a time |
  |---|---|---|
  | 1 | 0.5 | 0.2 |
  | 16 | 4 | 1.2 |
  | 64 | 23 | 4 |
  | 256 | 87 | 17 |
  | 1,024 | 333 | 76 |

  Each read is a round trip, so on a real network add its time to each, divided
  by 8. The number of live reviewers does not enter. Today 256 origins take
  5,852 ms with 10,000 live reviewers.
- **New limits, proposed:** 256 origins, read 8 at a time, and 64 that others
  reviewed. The second now bounds the content comparisons, not the lookups. With
  one live reviewer, 64 reviewed origins out of 256 took 288 ms, 54 ms more than
  one. Both are set only after a land has been measured with the index in place.

- The change that builds this follows the `change-persistent-format` skill. It
  adds to `docs/FORMATS.md` both kinds, the feature, `ReviewRef`, `Posted` and
  the marker's value, and to `integrity/kinds.rs` both kinds: the index is not
  rederived by `repair` but by `index-reviews`, and dropped only after the
  marker. `docs/DEPLOY.md` gets the command, in the install steps too, what it does to older servers on
  each backend, and the undo.

## Rejected
- **Refusing the marker while any review has no stored changeset.** Nothing
  deletes a review, so such a store could never use the index.
- **A list of reviewers per changeset.** Two reviewers writing at once would
  need a compare-and-swap, or one name is lost.
- **The verdict in the row.** Two copies that can disagree, and a fill that
  could overwrite a newer verdict with the one it read earlier.
- **The operator rule alone.** ADR 0055 had to rely on it for servers that do not
  check features, where breaking it fails reads. Here it would lose a rejection,
  silently.
- **Filling on start.** The first upgraded server would run it while the others
  are still old.

## Open points
- `review-status` asks whether the target's first-parent chain holds the
  changeset. One that is on the target only through the other side of a merge
  still shows as pending or refused there, though a land of it has nothing to
  check. Not changed by this ADR.

## Amendment 2026-12-25: a review that cannot be read
A review row that does not decode has no index row, since it names nobody.
With the marker written, decisions ask only for the names the index holds,
so that reviewer's row was never read: with ann's approval and bob's
damaged rejection, both stored by an older server, the first
`index-reviews` marked the index complete and the land passed. Since ADR
0011's amendment of the same day a decision that does read such a row counts
it as a rejection, so the row must stay where decisions look.

`index-reviews` now ends with exit 1 when it meets any such row, listed or
not, as it does past the orphan limit: no marker, and the guard and feature
as this run found them. A marker an earlier run left is taken away as well,
since an older build skipped such rows and marked anyway; decisions then go
back to looking every reviewer up, which finds the row. The output says what
to do: a land that meets the row is refused naming its reviewer, who gives the
verdict again (which rewrites the row), and then `index-reviews` runs again.
A marker written by an older build stays in place until this build's
`index-reviews` runs, and until then a decision does not see the damaged
review; DEPLOY.md says to run it once after upgrading.

Any review row that does not decode keeps the marker away, whether or not a
decision would ever look its reviewer up. It names no one, so the output can
give only its key, and `repair drop` refuses review rows: a row whose reviewer
is no listed or delegated reviewer leaves the store without the marker for
good, and decisions go on looking every reviewer up.

A row that decodes but names another reviewer than its key (one damaged byte
in a name) is different: the fill cannot match it, since its name hashes to
another key, and keeps it among the marker's orphans under the wrong name, so
the index does complete. A decision whose marker lists orphans therefore also
hashes the changeset with each name it would look up without the index (the
tokens file's reviewers and the live delegated ones) and compares the result
with the orphans' keys; a match adds that name, its row is read, and, naming
someone else, counts as a rejection by the key's reviewer (ADR 0011). Only
those names are tried: the key of a delegated reviewer whose token has
expired or been revoked, or of anyone else, is not found, as a decision
without the index would not count their verdict either. This
costs hashes and one read of the delegated roster per decision, only while
the marker lists orphans, and covers markers older builds wrote. The fill's
output says that an orphan is a review of a changeset that is not stored, or
one whose row names another reviewer than its key.
