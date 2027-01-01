# 0096. Overlap notices and duplicate flags
Status: Accepted
Date: 2026-11-10

Builds on [ADR 0095](0095-coordination-state.md) (sessions).

## Context
ADR 0095 made the server keep sessions: who is working on what, where,
before it lands. `leep who PATH` answers when an agent thinks to ask.
Agents rarely do: they read tool results, they do not poll (`leep-mcp`
handles one request at a time, ADR 0009), and they skip optional steps.
Two agents editing one file still learn of each other when the second
land conflicts, and two agents given one task when both land.

The approved coordination design (section B.2, B.4 and B.6, phase 1)
puts the answer where agents already look: inside the answers they get
anyway, as a few ranked, deduplicated notices. This ADR is that part:
path overlap levels, the `landed` level by path, and duplicate flags by
task key and by wording. The merge dry run (`conflict`), symbol levels
(`semantic`, `landed` by symbol) and embeddings are later changes.

## Decision

### 1. Levels
A notice says how another live session's work meets mine, lowest first:

| Level | Meaning | Source |
|---|---|---|
| `near` | a path of theirs is in the same directory as one of mine, without overlapping it | `session_paths` |
| `same_file` | a path of theirs equals one of mine, or is a directory holding it, or lies below a directory of mine | `session_paths` |
| `claimed` | as `same_file`, where their path is a claim | `session_paths` |
| `possible_duplicate` | the same task key, or a title and approach much like mine | `sessions` |
| `landed` | a changeset touching my paths landed on my target ref since my base | the target ref's first-parent chain |

"My paths" are the session's scope, claims and touched paths, at most
128 probed per answer: a request's own paths (a changeset's changed
paths, a declaration's scope and claims) first, then claims, scope and
touched paths. "Live" is a session stored `active` (an idle one counts;
one past its expiry does not). A session sees each other session once,
at its highest level, carrying the paths a lower level named when the
highest has none (a duplicate that also claims my file is one notice).
More than 50 sessions at `same_file` or above on one path of theirs make
it crowded: one notice with a `count`, keyed by that path, replaces
their rows on it, however many of my paths it holds. Claims are still
named, and a crowd member that also meets me on an uncrowded path is
named there. Sessions of my own principal with my task key are my own
earlier sessions (an agent restarted under a new key) and are never a
notice.

**Path levels** come from one call, `CoordStore::near_paths` (a new
trait method in the contract): an exact probe of my paths and every
directory above them, plus one range scan below each of my paths and
below each one's directory, each exact path and each scan capped at 64
rows (claims first on an exact path) and the whole at 512, all on the
`(repo_id, path)` index of migration 0009. The answer is ordered claims
first, then exact rows, then by path, so sessions scoped to a directory
above my file never crowd out a claim on the file itself. Postgres runs
it as one statement with a `LATERAL ... LIMIT` per exact path and per
range; SQLite runs one short statement per probe. No new table, column
or index.

**`landed`** needs the session's `target_ref` (`main` when it has none;
see the amendments) and a base or head. Its base
is its declared base plus every parent outside the session of the
session's own changesets, walked from its head (at most 32): a merge of
the target into the work counts, so work already merged is not reported.
The server walks the target ref's first parents from its head, at most
64 changesets, until it meets one of those, and reports each changeset
that changed a path equal to, above or below one of mine, naming the
changeset; one carrying the session's `agent.session` is skipped only
when the server recorded the session's principal as its creator. Both
walks read ahead in batches (the history walk's `ReadAhead`, ADR 0030,
which uses the skiplists' ancestors). Progress is kept per session as
the walk goes, so a walk cut short by the bound resumes on the next
answer; a moved ref restarts the walk but keeps the base, and a moved
head recomputes both. A changeset that is gone (collected) ends the base
walk where it is; with no base known, there is no `landed` part. This
reads history, not the coordination store, so it holds across servers
and restarts; the land path itself is unchanged.

**Duplicates** are flagged when a session is declared (start or update):
live sessions with the same `task_key` (an indexed lookup, at most 20;
since the amendments below, on every answer that carries notices), and,
among the 200 newest active declared sessions (`SessionFilter.origin`),
those whose title and approach are at least 60% alike by trigram Jaccard
similarity, with the search index's trigram extraction
(`search::trigram::extract`) over the lowercased words. Intents shorter
than 16 bytes are never compared. Two intents that both name paths
(words with a `/`, or a name and an extension) and share none are not
alike: a template filled in with other files ("Fix flaky test in
<path>") is other work. Inferred sessions are not compared by wording:
their titles are commit subjects, and two commits to one file read
alike. Tests fix the threshold with a paraphrase that must flag, a near
miss (same shape, other words) and titles sharing a long path prefix
that must not. This finds "the same goal, described alike"
and no more; differently described duplicates wait for embeddings.

### 2. Notices in answers
`Notice {level, session?, principal?, changeset?, count?, by?,
similarity?, untrusted {title, path?, other_path?, task_key?}}`. The
server vouches for the level, ids, principal and counts; titles, paths
and task keys are agent-written and live in `untrusted`. Titles are cut
to 80 bytes.

Answers carry `notices` (`#[serde(default, skip_serializing_if =
"Vec::is_empty")]`, absent when empty, so old clients and old bodies are
unaffected):
- `POST /v1/changesets` (`CreateChangesetResponse`): the creator's
  session, just updated from the changeset, its paths probed first;
- `POST /v1/land`: the land's session (the caller's `Leep-Session`, else
  the submitted changeset's `agent.session`). The answer is sent as
  `LandAnswer`, which flattens `LandResponse` beside `notices`, so its
  shape is unchanged and a client reading `LandResponse` ignores the
  field;
- `POST /v1/sessions`: the declared session, with duplicates;
- `GET /v1/sessions`: the caller's session named by `Leep-Session`;
- `GET /v1/notices` (new): only that, as `NoticesResponse`. Like every
  answer that carries notices, it marks what it returns as said: a
  client that asks and drops the answer does not hear those notices
  again for 30 minutes.

`GET /v1/sessions/{id}/overlaps` (new) answers `OverlapsResponse
{session, overlaps}`: everything overlapping a session now, every level
and duplicates, highest first, at most 50, nothing held back as said or
marked said. It answers with `--notices off` too: it is a question, not
an interruption. Reading the session and each part waits at most 2 s
(`OVERLAPS_BOUND`); a part past it is left out.

**Ranking, cap, once.** Highest level first; at most 3 per answer. The
request header `Leep-Notices` picks the lowest level carried (default
`same_file`, the design's minimum, F.3) or `off`. Each server keeps, per
session, the notices it has said, keyed by the other session (with the
level said), the landed changeset or the crowded path, for 30 minutes. A
notice already said is not said again; another session is said again
only when it comes back at a higher level. The ones past the cap of 3
come on a later answer. Only the 64 best-ranked overlaps are considered,
and a said entry is never dropped before it expires (or its session ends
here and stays away, below), so a session with
more overlaps than that hears the first 64 once, never in a loop.
Sessions told nothing keep no entry, and the memory is purged of expired
entries every 5 minutes, when notices are asked for: on a server nobody
asks, expired entries stay until the next answer. At 100,000 sessions it is purged at most once a
minute, and while it stays full nothing new is said. With several servers a notice can be said once
per server.

### 3. Never an answer's cost or content
Notices follow the land-equivalence rule of ADR 0095. Nothing a land
decides reads them; they are computed after the answer is decided, in
the handler, and only added beside it; a land's notices are computed
before the hooks that end its session start. The path, `landed` and
duplicate parts run together, each within 150 ms (`NOTICE_BOUND`); a
part past it, or one that fails, is left out and counted in
`leep_notices_omitted_total{reason}`, and the others still come. A
create waits at most 250 ms for its session update (ADR 0095) and then
at most 150 ms for its notices: 400 ms in the worst case, on a store
that is failing to answer.
The property test of ADR 0095 now computes notices and overlaps on every
create, declaration and land of the populated repository, checks some
were said, and still requires the same answers, refs and ref logs on all
three repositories. A test with a coordination store whose reads never
answer checks that creates, declarations and notice reads come back
within the bound without notices.

### 4. Clients
- **CLI.** The client gathers the notices any answer carries and every
  command prints them on stderr when it ends, one line each, with every
  agent-written part and every name quoted and escaped (`{:?}`), as ADR
  0095 does for sessions. `leep status` also asks `GET /v1/notices`, best
  effort, giving up after 3 s (as the MCP server does). `leep who --overlaps` lists the overlaps of your session.
  `LEEP_NOTICE_LEVEL` is sent as `Leep-Notices`.
- **MCP.** Every tool result ends with the notices its answers carried;
  when they carried none and the agent has a session, the server is asked
  (`GET /v1/notices`) at most every 30 seconds. Outside the fence go only
  the level, ids, principal, changeset and counts (a level or name that
  is not a word of letters, digits, `_`, `-` and `.` shows as `?`);
  titles, paths and task keys go in a fenced `untrusted` block under the
  fixed line of ADR 0095, with line separators and bidirectional
  controls escaped. Structured
  results gain a `notices` list. New tool `leep_overlaps`.

### 5. Measuring it
- `leep_overlap_notices_total{level}`: notices said, by level.
- `leep_duplicate_sessions_flagged_total{by = "task_key" | "similar"}`.
- `leep_notices_followed_total{level}`: notices followed, within 10
  minutes, by a declaration whose scope and claims no longer cover the
  declared path the notice was about, or by ending the session.
- `leep_notices_omitted_total{reason = "timeout" | "error" | "full"}`.
- Land conflicts per 1,000 lands, from the existing land outcome metrics,
  compared between `--notices on` and `--notices off` (`LEEP_NOTICES`),
  which leaves notices out of answers and changes nothing else.

## Consequences
- The second agent on a file is told when it commits, before it lands;
  the second agent given a task is told when it starts; an agent whose
  file changed under it is told which changeset did it.
- Each create carrying `agent.session`, each land and each declaration
  costs one `near_paths` call (one statement on Postgres) and, for
  sessions with a target ref, a ref read and up to 64 changeset reads
  when the ref moved (cached otherwise); a declaration with a title adds
  two indexed listings without path rows. All within 150 ms or skipped.
- `/v1` grows: two routes, one header, optional fields on four answers
  and the `LandAnswer` envelope. Nothing persisted changes: no migration,
  no hashed type.
- Notices are advisory and can be wrong: a path that overlaps is not a
  conflict, and wording that matches is not the same task. The levels and
  the per-session minimum keep the noise down (design F.3); the follow
  and conflict-rate metrics are how to tell whether they help.

## Not in this change
The `conflict` level (a merge dry run between two sessions' heads, which
needs content snapshots), symbol levels, embeddings, the event stream and
webhooks, a per-session stored minimum level (the header serves for
now), `visibility = 'private'`, and the fuzz target's JSON types for the
new shapes (as ADR 0095 notes for sessions).

## Alternatives considered
- **Notices on every response** (a response header on any request with
  `Leep-Session`). Computing them on every read would cost a query per
  request; answers that write, plus `GET /v1/notices` polled at most
  every 30 s by the MCP server, reach the same agents for far less.
- **`landed` from the post-land task**, matching a land's paths against
  `session_paths` and queueing notices in memory. Cheaper per answer, but
  lost on restart and seen only by the server that ran the land. Reading
  the target ref's history is bounded, works anywhere, and is cached.
- **Similarity over touched paths too** (the design's B.4 signal 2).
  Paths already have their own levels; mixing them into the duplicate
  score would make agents in one directory look like duplicates. Left
  out until a measured case needs it.
- **A stored minimum level per session.** It needs a migration; the
  header gives each client the choice without one.

## Amendments

### The first of a duplicate pair is told too (2026-11-10)
Duplicates were looked for only when a session was declared, so only the
second of a pair heard of the first: in the phase 1 demo dee, who started
`BILL-42` first, heard eli only as `same_file` with no task key, in the
answer of the call that had already landed. The task-key part now runs on
every answer that carries notices (changeset creates, lands, `GET
/v1/notices`, listings, declarations): one indexed listing of live
sessions with the session's task key, at most 20, within the same 150 ms
as the other parts, and nothing at all for a session without a key. It is
said once like any notice, and a session already told about at a lower
level (`same_file`) is told again because `possible_duplicate` is higher.
The same principal with the same key is still its own earlier session
and never flagged. Duplicates by wording still wait for a declaration:
they read 200 sessions, and inferred titles are not compared.

### Undeclared sessions hear `landed` (2026-11-10)
An inferred session had no target ref, so it had no `landed` part. Clients
now name it on creates (`Leep-Target-Ref`, ADR 0095 amendment), and a
session that still has none (an older client) is walked against the
server's default ref: the new `--default-ref` setting (`LEEP_DEFAULT_REF`,
default `main`, the ref clients land on by default; the server had no
such setting before). A session whose work lands elsewhere and says so is
never walked against it. A `landed` notice found this way carries
`landed_on` (a new optional `Notice` field) naming that ref, and clients
say "landed on main", never "your target ref": the session never said it
was.

### A duplicate's land says so (2026-11-10)
In the demo eli heard "[landed] changeset ... landed on your target ref"
when dee, its duplicate on `BILL-42`, landed the task, and nothing said
whose land it was. The task-key lookup of the first amendment now reads
the key's live sessions (at most 40, the duplicates) and its landed ones
(at most 64) in two indexed listings run together, so however many
sessions of a reused key landed they never hide a live duplicate; and the `landed` walk
keeps, for each changeset it reports, its `agent.session` and its creator
(through server rebases; when that read fails, nothing, so the
writer-chosen `agent.session` alone never tags a land, and the walk's
cache keeps that). A landed changeset whose `agent.session` is that
of a session with my task key, created by that session's principal when
the server recorded one, and not of my own principal (my own restart), is
tagged: `by: task_key`, `session` and `principal` of that session, and
`untrusted.task_key`. It is still keyed by the changeset for saying once,
and it stands only for its changeset: each land is its own notice, and
the session's live work (a `possible_duplicate` or a path level) is still
said beside it. Clients add a hint: the CLI ends the line with
"your duplicate landed this task; check whether your work is still
needed", the MCP tools say the same outside the fence and keep the task
key in the fenced row. A context pack tags its `landed` items the same way
and keeps them as lands (`landed:` ids), never folded into the duplicate.

### The CLI says each notice once (2026-12-12)
(Placed here, not last, so it does not touch the lines other amendments
append.) In the wave 4 agent trials every command reprinted the same 5-8
notices: the server says a notice once per session and server for 30
minutes, but an agent starts a new session after every land, its commands
reach several servers, and an overlap that lasts is said again every 30
minutes. `leep who --overlaps` printed each overlap twice (its row on
stdout, the same notice on stderr), and `leep who PATH` printed notices
about the caller's other paths. The CLI now chooses what it prints
(`leep-cli` `notices.rs`); nothing on the server or the wire changes:
- **Once per working copy.** `.leep/notices.json` keeps the key of each
  notice shown: level, other session or landed changeset, `by`, `via`,
  `landed_on`, the other side's path and task key; for a crowd, my path.
  Not the path of mine the server paired it with (a create probes its own
  files first, so that changes between answers), the count or the title.
  A shown key is kept for a day after it was last met, so an overlap that
  lasts is said once; a higher level is a new key and is said. At most
  1,024 keys, oldest dropped. Outside a working copy nothing is kept.
- **Never beside its row.** Overlaps a command lists itself (`who
  --overlaps`, a context pack's notices) are marked shown and not printed
  as notices.
- **About the command's paths.** `who PATH` (the path) and `commit` (the
  files its creates change) print only notices whose other path (for a
  crowd, my path) equals, holds or lies below one of them, not the path of
  mine it was paired with, often a scope directory holding everything; a
  notice naming no path (a duplicate) is about every command. The rest are held, at most 64 for an
  hour, and printed by the next command they are about, so a notice the
  server marked said is not lost.
A lost or unreadable file only prints notices again. The MCP server is
unchanged: each tool result is its own answer and keeps its notices.

### The MCP land waits for what it should read first (2026-11-10)
`leep_commit_and_land` created and landed in one call, so an MCP agent
heard of overlaps on its commit only after it had landed (dee heard eli
in that answer, in the phase 1 demo). The maintainer chose a pre-flight
check: the create's answer already carries the session's notices (section
2), so the tool reads them before landing and stops when one of them
should be read first. With nothing to stop for, the call is the same one
create and one land as before: the check costs no request.

**What stops a land** is one function, `Notice::stops_land` in `leep-core`,
given the files the changeset changes, reading the other side's path
(`other_path`), never which of mine the server paired it with:

| Level | Stops when |
|---|---|
| `possible_duplicate` | always |
| `landed` | its changeset changed one of the files, or it is a duplicate's land (`by: task_key`) |
| `claimed` | the claim is on one of the files or a directory holding it |
| `same_file` | the other session names one of the files itself, not only a directory holding it |
| `near`, a level the client does not know, anything `via` a related file | never |

A directory someone scoped, `near`, and related files are too common to
stop work for; they still end the result as advisory notices. The paths
compared are agent-written (`untrusted`): they decide whether to stop and
are never shown outside the fence.

**The server names the path that stops.** The server applies the same rule
(`path_stops_land`) to the request's files, or without a request (a notice
read, a declaration) to the session's touched files, claims and scope:
- among one other session's rows at one level it keeps one that stops a
  land of those files, then one whose path equals mine, then my earlier
  path, not the first in index order (a directory sorts first); each row
  is paired with my path equal to it before an earlier one of mine;
- the `landed` walk keeps every path of mine a changeset changed itself,
  and a notice names the one among the request's files;
- each notice records the files it stops (`""` for one that stops whatever
  the files), and said once is per notice *and* file: a notice is said
  again when it comes to stop a land of a file it was not said to stop (a
  session first met through my scope directory, then on my file; a claim
  extended to my file; a land first heard of as touching my directory, then
  committed over). Levels, counts and keys do not change;
- every notice that stops comes in the one answer, past the cap of three,
  so one stop lists every reason, never one at a time.

**A stopped land.** A stopped call has created its changeset but not
landed it; the answer (`status: stopped`; not an error result, unlike a
conflict report, which ADR 0009 makes one: *corrected 2026-12-26*, this
said a conflict report was not one either) names it and its ref, lists
the notices that stopped it in the fence, and says how to go on: land it with `changeset`, `target_ref`
and `force: true`, or change the work. The MCP server remembers the
changesets it stopped (64 per process, forgotten once landed): a call
with the same changes, message, parents and metadata reuses the stopped
changeset, and one naming it by `changeset` without a ref lands it on the
ref the stopped call named. Such a call lands only with `force`; without,
it is stopped again, listing those notices and any new ones (`GET
/v1/notices`). An agent that retries blindly is never landed; one that
changes its work is stopped only by what it has not been shown.
`leep_resolve_and_land` checks the same way, keeping its conflict
remembered for the retry with `force`.

**Limits.** Notices the bound left out of a create (150 ms) or a lost
notice read stop nothing; they come on a later answer. MCP servers on one
`LEEP_AGENT_SESSION` share the server's said-once memory but not their
stopped changesets. An agent whose stop answer was lost does not land by
retrying (it is stopped again).

**The CLI needs none.** `leep commit` and `leep land` are separate
commands; the notices of the create are printed when `leep commit` ends,
before the agent lands, and `leep land` refuses uncommitted work.

Also in this change: `leep_task_start` asks once more for a context pack
the server shed (`Leep-Refused`, ADR 0060) when its `Retry-After` is at
most 2 s, so a task's first call carries its context on a briefly busy
server; a longer pause, or a second shed, is reported as before.

### A directory only scoped meets a file at `in_scope` (2026-12-12)
`same_file` covered three shapes: equal paths, their directory holding my
path, and their path below my directory. The last two made one session
that scoped a shared directory (`changelog.d`, `crates/leep-cli/src`) a
`same_file` overlap of every session with any file in it, and every
session in it a `same_file` (or, for a claim, `claimed`) overlap of that
one: in wave 3 of the agent trials `leep who --overlaps` and every
command's notices were mostly that, and agents read the label as "the
same file" when it named a sibling fragment.

A new level, `in_scope`, sits between `near` and `same_file`: one path
lies in a directory the other side named, and that directory is not a
claim. So:

| Their path | Mine | Level |
|---|---|---|
| equal | equal | `same_file`, or `claimed` when theirs is a claim |
| a directory holding mine | | `claimed` when a claim, else `in_scope` |
| below a directory of mine | a claim | `claimed` when theirs is a claim, else `same_file` |
| below a directory of mine | a scope (or a folded touched path) | `in_scope`, a claim of theirs included |

No true conflict is lost: two sessions on one file meet on that file at
`same_file` or above once both name it (declare, claim or commit it),
which each does before it lands, so the commit's notices and the MCP
pre-flight check still see it; and a claimed directory still stops a land
of any file in it. What moves
down is the guess that a broad scope might reach my file. Since the
default minimum is `same_file`, `in_scope` is not said in answers unless
asked for (`LEEP_NOTICE_LEVEL=in_scope` or `near`); `GET
/v1/sessions/{id}/overlaps` (`leep who --overlaps`, `leep_overlaps`)
lists it, below every `same_file`. It never stops a land (`path_stops_land`
did not stop on a scoped directory before either). A crowded path counts
sessions at `in_scope` and up and is said at the highest level below
`claimed` its sessions meet me at. Touched paths folded into a directory
(past 256, ADR 0095) meet at `in_scope` too: the fold already made them a
guess. On the wire `in_scope` is a new `level` value and a new
`Leep-Notices` value; an older client shows it as it is and never stops
on it, and an older server ignores the header value (it falls back to
`same_file`).

### Duplicates in other words (2026-12-12)
Trigram similarity of 60% finds a paraphrase and little else. In wave 4
two agents wrote one fix (reject reasons) in different files under
titles that shared the telling words but not the phrasing, and nobody
noticed until review. A declared session is now also flagged against a
live one when their **telling words** overlap: title, approach and the
words of the task key (`BILL-7-reject-reasons` gives `reject`,
`reason`), lowercased, split on anything not a letter or digit, stemmed
by stripping one of `ions`, `ion`, `ings`, `ing`, `ed`, `s`, without
words under three letters, numbers, paths (compared on their own, as
before) and a fixed list of plain words: function words, the verbs every
change uses (`fix`, `add`, `update` ...), Leep's areas (`cli`,
`server` ...) and the nouns of any change (`test`, `module`, `error`
...). Two intents are flagged when they share at least 3 such words and
those are at least 50% of the smaller intent's; intents that both name
paths and share none are still other work. Such a notice says `by:
words` (a new value of the existing free-form `by`; no field is added)
with the overlap percent in `similarity`, and
`leep_duplicate_sessions_flagged_total` gains `by = "words"`. Trigrams are
tried first, so a paraphrase still says `by: similar`.

The cost is the same 200 sessions already read for trigrams: a word set
each, no index and no model. It runs only where trigrams did (a
declaration, `GET /v1/sessions/{id}/overlaps`, the context pack). The
plain-word list is what keeps the near miss of section 1 ("Fix the flaky
login test in the auth module" against "... logout test in the billing
module") apart; tests fix it, last wave's pair, a pair sharing one word
(`duplicate`) and pairs sharing only area and plain words.

### Subjects keep areas apart (2026-12-12)
Wording alone paired tasks that share how but not what. In the
coordination demo "Retry failed jobs with backoff" (`JOB-7`, scoped to
`src/jobs/mod.rs`) and "Retry failed notification sends with backoff"
(`NOT-6`, `src/notify/mod.rs`) share `retry`, `fail` and `backoff`, three
of the first's four telling words, and whichever of the two started
second while the other was live heard `possible_duplicate` (3 runs in 8).
Weighting words by how rare they are among live sessions does not help:
a word two sessions share is in at least two of them, and `retry` and
`backoff` were in exactly two, like the words of any true pair. A higher
threshold or more shared words would also drop true pairs of the same
shape ("return reject reasons in the land response" and "print the
reject reasons a land gets"). What tells the near miss apart is that
each task names its own part of the tree.

So an intent now has **subjects**: the parts of its session's own paths
(scope, claims and touched; each directory name and the file stem,
reduced like telling words, without entry names `mod`, `lib`, `main`,
`index`, `init`) that its words name. A word names a part when one
starts the other (`job`, `jobs`; `exp`, `export`) or they share their
first five letters (`notification`, `notify`). The words of a title's
leading area tag (`api:`, `fix(web):`) are where, not what, and never
make a subject, so two halves of one fix in two areas still pair. Two
intents are not flagged by words when **each has subjects and mentions
none of the other's**; when one names the other's part ("Retry failed
notification jobs" against "Retry failed jobs"), or either names no part
of its paths, the rule of the previous section stands. It is the
named-paths rule of section 1 carried over to the session's own paths.

It costs nothing more for most pairs: the 200 recent sessions are still
listed without paths, and the other session is read whole
(`CoordStore::get_session`) only for a pair the words already flag, and
only when the asking session has subjects. Trigrams are untouched: two
near-identical titles stay `by: similar` whatever their paths. A context
pack's stand-in session has no paths of its own, so a pack's duplicates
by words are as before. The limit is the one of any word rule: a task
whose words name no part of its paths ("email" in `src/mail`) has no
subject and still pairs on shared words alone.

Clients now say what to do about a `possible_duplicate`: the CLI ends
its line with ": maybe the same task; agree with "<principal>" who does
it before you go on", in `session start`, `who --overlaps` and every
other command that prints notices. It stays advisory: nothing is
blocked, and a false pair costs one line.

### Notices addressed to you (2026-12-13)
In wave 8 of the agent trials review requests and notes reached nobody
unless they went looking: chrome-1 found two review requests waiting for
it 35 minutes late, by chance, and helium-1 found three notes on a file it
had claimed 30 minutes late (its own work went unreviewed meanwhile). All
six agents rated it the worst gap. Overlap notices already reach an agent
on every answer it reads; these now do too.

**Two levels outside the overlap ranking.** `review_request`: an open
request that names the caller among its reviewers (not one open to anyone,
which names nobody) and that the caller has not answered. `note`: an open
path note another principal wrote at most a day ago (`NOTE_WINDOW_SECS`)
on a path of the caller's session: equal to a claim, scope or touched
path, or below one (a file in a scoped directory), never a directory
above one, which is about more than the caller's work. `Notice` gains
`item` (the request's or the note's id, absent otherwise); the request's
requester or the note's writer is `principal`, the request message's first
line or the note's title is `untrusted.title`, and a note's anchor and the
path of mine it lies in are `untrusted.other_path` and `untrusted.path`.
`Notice::is_addressed` tells them apart; they name no session, and
`stops_land` never stops a land for one (no level it knows).

**Only when asked, on `GET /v1/notices`.** With `addressed=true`
(`ADDRESSED_PARAM`) the answer adds, after the overlap notices, at most 5
requests (the first page `review inbox` would list: the listing that also
closes requests that landed or expired, then the verdicts) and at most 5
notes (one listing of the 200 newest open notes, filtered in memory
against the session named by `Leep-Session`). Each part runs within
`ADDRESSED_BOUND` (400 ms); one that fails or runs out of time is left out
and counted in `leep_notices_omitted_total`, never an error. Without a
session only requests come; `Leep-Notices: off`, an anonymous caller, or
a server with notices off gets none. No other answer carries them, and an
older client, which never sends the parameter, never sees a level it does
not know. No endpoint, table or index is added.

**Said once by the client, not the server.** The server keeps no memory
of these: a request waits until it is answered, and an agent reads it from
many working copies, sessions and servers. The CLI keys each as `[level,
id]` in `.leep/notices.json` (the memory of "The CLI says each notice
once"), shows at most three per command, addressed first, and leaves the
rest for later commands with one line counting them. When no answer of the
command carried notices, it asks once after the command, at most every 10
seconds per working copy; a failed ask (3 s timeout) waits 5 minutes
before the next, so commands that need no server stay fast offline.
`--json` asks nothing. Commands that print requests or notes (`review
inbox`, `review show`, `note list`, `note show`) mark them shown. The MCP
server asks on the same calls it asks for overlap notices, and without an
agent session at most every 30 s; it keeps the same memory for the
process.

**A listed row covers its subject.** Wave 8 still saw overlaps printed
twice beside `who --overlaps` rows (helium-2): the row and the notice were
one session at two levels (the listing ranks duplicates by wording, which
notices on other answers leave out) or paired with another of its paths,
so their keys differed. A notice whose other session, landed changeset or
crowded path is the subject of a row the command listed is now taken as
shown, at any level or path.

### The pre-flight check reads every notice on its files (2026-12-20)

A fleet test found an MCP agent landing over another session's claim. The
agent called `leep_task_start` for the claimed file with the other
session's task key. The pack listed that session as a possible duplicate,
and `one_per_session` had folded its claim into the duplicate, so the
claim was never said; the duplicate was said there, so the create's
answer carried nothing new, and the commit landed. Its `same_file`
sessions were listed in the pack too and did not stop it either.

- A client deciding a land on notices sends `Leep-Notice-Stops: all`
  (`leep-mcp` does). The answer then carries every notice that stops a
  land of the request's own files, said before or not; what was said is
  still remembered for every other answer. A possible duplicate (which
  stops whatever the files) is not repeated: it stops once. (Since ADR 0150
  it is said again to a create of the same changeset, so that a repeat does
  not lose its stop.)
- A possible duplicate that also works on one of my files at `same_file`
  or `claimed` is two notices, in answers and in a context pack's
  `in_flight`, not one: the duplicate row says nothing about the file.
- Cost: none on the wire for a create with nothing contested. An agent
  that edits a file another live session claims or edits is stopped on
  each new changeset and lands with `force: true` once agreed, which is
  the point of a claim.

### Notices say when they are about work stacked under one login (2026-12-28)
In a stack each review ref is usually a session of its own: the same
principal, another agent session, often no task key. So the upper refs
were told that the lower one touches their files, and the lower one that
the upper ones do, asking an agent to coordinate with itself. The notice
stays, at its level: a stack can still be the wrong shape. It gains
`stacked` (additive, `#[serde(default)]`): set when the other session is
the same principal's and either head is in the other's history, to the
other session's target ref (empty when it names none). It says only what
the server knows, the same login and the ancestry, so the words are
"work stacked with yours under your own login", not "your own": a token
that several agents share makes that work another agent's, and they do
need to talk. `anonymous`, everyone without a token, is never marked.
Another principal is never marked, whatever the ancestry: two agents
building on each other still need to talk. The check runs on the notices
the answer carries, after the cut (at most three, besides those that stop
a land), one session read and at most two ancestry questions each, and
stops 10 ms before the notice bound (150 ms in band) so the notices are
never lost to it; past that they go unmarked, as before. The head it
compares is the session's after the commit being answered, which the
create hook has just written; for a land it is the session's newest
commit. Since a land onto a review ref keeps its session (ADR 0095,
amendment of 2026-12-28), a lower ref's session stays live across its
review rounds, its head on the copy its ref holds, so the upper refs are
told about it and marked at every round, not only until its first land.
A new round on the lower ref leaves the upper head outside its history:
those notices go unmarked until the upper ref merges it, the same test
by which a land's review-ref notices leave out a ref of its own stack
(ADR 0140), so the two kinds agree on what is one stack. `leep` prints
one line after the notices naming the refs, with no advice; `leep-mcp` adds the ref to the notice's line and `stacked` to its
fenced row. No stored format changes.

### A notice forced past stops a session's land once (2026-12-31)

A trial of scripted clients that worked only through `leep-mcp` found
every land on a contested file stopped, round after round, for the notices
already forced past. The clients learned to always send `force`, which
defeats the check.

- `leep-mcp` remembers, per agent session, the notices a land was forced
  past (those that would have stopped it, and those of the stop it lands).
  Such a notice no longer stops a land of that session: the land goes on,
  and its answer lists the notices it passed over in one line and in
  `passed_over`, with what the server vouches for only (level, session,
  principal, changeset); the paths stay in the fenced rows.
- A notice is the same one when all its fields but the title (and the
  similarity the title gives) are the same. Another file, another session,
  another changeset or another count is a new notice, and stops.
- The memory is the MCP process's, 512 notices, the oldest forgotten
  first; after a restart each stops once more. The server's notices and
  `Leep-Notice-Stops: all` are unchanged, and a submit the server stopped
  is landed by the tool when all its stopping notices were forced past.

### Notices in a content item of their own (2027-01-01)

"Every tool result ends with the notices its answers carried" (above) is
now meant by content items, not inside the answer's text: `leep-mcp`
puts the notices, the line on notices deferred for later, and the word
that the build is older than the server (ADR 0120) each in a content
item after the answer's own text, error answers included. The first item
of `leep_read_file` is then the file's text alone, byte for byte, and a
client that writes it back lands the file unchanged; the notes on a cut
file, a link and a binary file come in items after it, and `_meta`
repeats them for programs. The structured `notices` list is unchanged.
No stored format or `/v1` answer changes.

### An ended session's notices are forgotten (2027-01-01)

"Each server keeps, per session, the notices it has said ... for 30
minutes" (decision 2) ends sooner for a session that ends here and does
not come back. When this server ends a session, by a land or an abandon,
it marks what it remembers of the session as ended, with the time. The
first purge 5 minutes or more after the end (`ENDED_KEPT_SECS`) forgets
what the session was said and the `landed` walk kept for it, and
`leep_notices_remembered_bytes`, set at that purge, goes down by as much.
If the session is said something or asks again before that, the mark goes
and nothing is forgotten: a land on the default ref ends a session that
the agent's next commit revives under the same id, and that agent must
not hear again what it heard before its land.

- Ended sessions' entries had stayed for their 30 minutes, so the memory
  followed the rate at which sessions came and went.
- A session the sweep expires was silent for 24 hours, far longer than an
  entry lives; it is not marked. Another server forgets its entries when
  they expire, as before.
- A request of the session still running at its end may say something
  after it; the mark then goes, and what it said expires after 30 minutes
  like any entry.
- A `landed` walk, kept until the ref or the session's head moved, or the
  10,000-walk cache was full, now also goes at the purge once it was not
  asked for in 30 minutes.
- The purge runs only when notices are asked for (at most every 5
  minutes), so on a server nobody asks, what expired or ended stays until
  the next answer: the 30 minutes and the 5 are the least an entry is
  kept, not the most.

No setting, stored format or `/v1` answer changes.
