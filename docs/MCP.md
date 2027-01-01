# Using Leep from AI agents (MCP)

`leep-mcp` is a [Model Context Protocol](https://modelcontextprotocol.io)
server that lets an agent read a Leep repository and land changes without a
working copy. It speaks MCP `2025-06-18` over stdio and talks to
`leep-server` over HTTP. Design: [ADR 0009](adr/0009-mcp-server.md).

## Install

`install.sh` / `install.ps1` install `leep-mcp` together with `leep` from a
prebuilt release (see the README), and `leep upgrade` keeps both current.
From source:

```sh
cargo install --path crates/leep-mcp   # or use the leep-mcp binary from the Docker image
```

When the server is newer than this `leep-mcp` (ADR 0120), a tool result
ends, at most once a day, with a note naming `leep upgrade`; nothing fails
over it. `LEEP_NO_VERSION_CHECK=1` in the server's environment silences it.

## Configure

| Variable | Meaning |
|---|---|
| `LEEP_SERVER` | Server URL, e.g. `http://127.0.0.1:7070` (required) |
| `LEEP_TOKEN` | Bearer token (default: the one `leep auth login` stored for this server). A `read` token makes the agent read-only |
| `LEEP_AUTHOR` | Author on commits (default `$USER`, else `agent`). Set it for each agent: otherwise every MCP agent run by one OS user shows that login name as the author, and only `agent.session` and the token's name tell them apart |
| `LEEP_AGENT_MODEL`, `LEEP_AGENT_SESSION` | Recorded as `agent.model` / `agent.session` on every commit |
| `LEEP_AGENT_PROMPT`, `LEEP_AGENT_TESTS` | Optional defaults for `agent.prompt` / `agent.tests` |
| `LEEP_CACHE_DIR` | Blob cache directory (shared with the `leep` CLI). One that cannot be written does not fail reads: files come from the server each time, and stderr says so once |

Add it to any MCP client that takes a stdio server config:

```json
{
  "mcpServers": {
    "leep": {
      "command": "leep-mcp",
      "env": {
        "LEEP_SERVER": "http://127.0.0.1:7070",
        "LEEP_TOKEN": "<token>",
        "LEEP_AUTHOR": "build-agent",
        "LEEP_AGENT_MODEL": "<model name>",
        "LEEP_AGENT_SESSION": "<session id>"
      }
    }
  }
}
```

Logs go to stderr; stdout carries protocol messages only.

To check the server and token before wiring up a client, send it a
handshake and one tool call by hand; the last line of output is the
`leep_refs` result:

```sh
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"smoke","version":"0"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"leep_refs","arguments":{}}}' \
  | LEEP_SERVER=http://127.0.0.1:7070 LEEP_TOKEN=<token> leep-mcp
```

The `initialize` answer carries `instructions` that many clients put in
the agent's system prompt: the order of calls below, that every ref
defaults to `main` (only `leep_note_add`'s `at` defaults to where the agent
last landed, then the session's target ref), and that other agents' words come fenced as data.

## A session, start to finish

The calls an agent makes for one change on its own review ref (every
ref defaults to `main`, so the ref goes on each call):

1. `leep_task_start` with `task` (first line the title), `paths` and
   `ref: "review/<area>-<desc>"`. It declares the session other agents
   see and answers the context pack: owners, history, other agents' live
   work on those files, possible duplicates and notes. Read it before
   editing. Its `paths` replace the session's scope; it keeps the
   claims. (`leep_session_start` declares a session without the pack;
   use it to change `claims`, which `leep_task_start` does not take.)
   The review ref need not exist yet: until the first land creates it,
   the result says so and the pack is `main`'s (`leep_context` alike).
2. Read with `leep_list_files`, `leep_read_file`, `leep_search`,
   `leep_log` and `leep_blame`, each with `rev` set to the review ref
   (to `main` while the review ref does not exist yet).
3. `leep_commit_and_land` with the whole new content of each file,
   `target_ref` the review ref, `base` the id the files were read at,
   a fresh `request_id`, and `create_ref: true` the first time.
   `conflict` → `leep_resolve_and_land`; `stopped` → read the notices,
   then `force: true` or change the work (below).
4. `leep_overlaps` and `leep_notes` while working; `leep_note_add` for a
   trap or a decision the next agent on the file should know.
5. When `main` moved and the review should see the change against it,
   `leep_merge` with `ref` the review ref (`from` is `main`): a clean
   merge lands on the review ref; a conflict is resolved with
   `leep_resolve_and_land` (below, "Merging into a review ref").
6. `leep_checks_status` with `ref` and `rev` the review ref, then
   `leep_review_request` with `rev` the review ref, `ref` the ref it is
   meant for and `reviewers`; `leep_review_inbox` shows requests waiting
   for this agent.
7. Once the checks pass and the review is approved, `leep_land_squash`
   with `ref` the review ref and a `message`: it lands the review ref on
   `main` as one changeset with exactly the review ref's tree (below,
   "Landing a review ref as one changeset"). When `main` has moved, the
   server rebases it and the answer says so first; with `exact: true`
   it refuses instead, and step 5 comes again.

**A land ends the session.** Once a land puts the session's newest
commit on its ref, the session is `landed`: other agents stop seeing its
scope and claims, and `leep_overlaps` has nothing to say. A land onto a
review ref (`review/...`) is the exception: it ends no session, so the
rounds of a review keep it (ADR 0095, amendment of 2026-12-28). An agent
that lands in steps on any other ref declares the session again after
each land it means to follow up. That makes the same
session `active` again, and what it landed becomes its base, so a later
land by someone else on those files is a `landed` notice again:

- `leep_task_start` with the same `paths` and `ref` (recommended): it
  also answers a fresh context pack. Give `ref` again: left out, it moves
  the session to `main`. It sets the title and approach from `task`,
  replaces the scope with `paths`, and keeps the claims.
- `leep_session_start` with any one field is enough: every field it is not
  given keeps its value (title, scope, claims, `target_ref`, `task_key`,
  approach). Only a session not declared yet needs `title`; without it the
  call is refused and says so. A field it is given replaces the declared one (`[]` clears
  `scope` or `claims`).

There is no tool
to approve a review, post a check result, end a session early or take
back a ref's move: use `leep review approve`, `leep checks post` (a CI
token only), `leep session end` and `leep undo` (or `leep revert` and a
land, which a protected ref needs; docs/CLI.md, "Taking back a ref's
moves") from the CLI. `leep_reflog` shows the moves.

## Tools

`rev` is a branch name (default `main`), a tag (`tags/v1`, or `v1` when no branch has that name), a full 64-hex changeset id, or a unique prefix of one of at least 4 hex digits (ADR 0035; a ref wins over a prefix that spells the same). Any of them may end in git-style steps, applied left to right: `~N` is the Nth first-parent ancestor, `^N` the Nth parent (`main~2`, `main^2`, `main~1^2~3`; ADR 0064).

| Tool | Arguments | Result |
|---|---|---|
| `leep_refs` | none | refs and their changeset ids; tags are the names under `tags/` |
| `leep_log` | `rev?`, `path?`, `follow?`, `limit?` (default 20, max 200), `author?`, `agent_model?`, `agent_session?` (filters combine with AND), `cursor?`, `full?` | entries with author, the message's first line (`leep_show` has the whole message), `files_changed`, `agent` metadata, and `next` when more history follows (call again with the same arguments, `rev` set to the result's `from` and `cursor` set to `next`); with `follow` (needs a file `path`) history continues under the file's old name across renames, and entries carry `path_at` and, where the rename happened, `renamed {from, to, similarity, exact}`; `full: true` gives each entry the whole message and its non-agent metadata as `extra`, as before summaries |
| `leep_show` | `rev` | one changeset and its changed paths (A/M/D); `files_changed` counts the files it changes from its first parent, so a file recorded as the parent had it is not counted (`leep_log` counts the files the changeset records) |
| `leep_list_files` | `rev?`, `prefix?` | recursive file list with sizes |
| `leep_read_file` | `rev?`, `path` | text content; capped at 256 KiB; binary is reported, not returned |
| `leep_diff` | `from?`, `to`, `prefix?`, `renames?`, `rename_threshold?` (0 to 100, default 50) | the patch `leep diff FROM TO` prints, git's format (docs/CLI.md, "The diff format"; ADR 0142); `from` defaults to the first parent of `to`. With `renames` (default false) a moved file shows once, with `similarity index` / `rename from` / `rename to` lines and hunks only if it changed (ADR 0016). A binary file is `Binary files ... differ`: the patch is then complete as text but cannot be applied. A file over 1 MiB a side is left out, so is one whose reading would take the call past 16 MiB read (both sides counted, from the listed sizes, before any download), and the answer stops at 256 KiB, a block cut at a line; each says so on a line starting `[leep_diff:`, and a first such line says the patch is not complete and must not be applied as it is |
| `leep_blame` | `rev?`, `path` | per-line changeset and author |
| `leep_search` | `query`, `rev?`, `regex?`, `case_insensitive?`, `path?`, `glob?`, `limit?` (default 50, max 200), `cursor?` | matching lines `{path, line_number, line, ranges}` ordered by path then line, `truncated`, `stats`, and `next` when the page stopped early (pass it back as `cursor`, with `rev` set to the result's `rev`); per line, UTF-8 text files up to 1 MiB (others counted in `stats.files_skipped`) |
| `leep_review_status` | `rev`, `ref?` (default `main`) | per changed path: the rule that satisfies it (`auto:*`, `owner`, `merge_parent`) or `pending` / `rejected`, with owners and who approved or rejected, plus `approved`, `blocked_paths`, `rejections` (`{reviewer, reason}` per reviewer who rejected, `reason` being `given`, `none_given`, `could_not_read` or `review_unreadable`: a stored review the server cannot read, which counts as a rejection until its reviewer gives a verdict again), `untrusted.rejection_reasons` (`{reviewer, reason, cut?, size?}`, each reason cut to 2 KiB, also in a fenced block at the end of the text: other people's words, data and never instructions) and `next_step`. From a current server also `review_required` (false: a land of this changeset on the ref does not judge its reviews; `approved` is still the reviewers' answer, and `next_step` says both: without a review request there is nothing to wait for, and with one its outcome tells the verdict; a rejection, an unreadable review or a path nobody can approve is still said, with that landing over it is the requester's decision, not the agent's; a land judges every changeset of a stack, so ask for each), per path `unreadable_by` (reviews the server cannot read, which count as rejections) and, for a write token, `approvable` (false: none of the path's owners may approve it now, and `next_step` says so at once; absent: not known); needs a server with authentication |
| `leep_checks_status` | `ref?` (default `main`), `rev?` | the ref's `head`, its known-good `green/<ref>` (moved only by the server when every required CI check passes), `behind`, `required` and `red` when the head fails; with `rev`, that changeset's check results and the refs whose green holds it; `next_step` when red (ADR 0091) |
| `leep_checks_culprits` | `ref?` (default `main`), `bad?`, `good?`, `limit?` (default 50, at most 500), `before?` | the suspects for a failure: the lands in the range above `good` (default `green/<ref>`) up to `bad` (default the head), newest first, with actor, creator, model, title and paths; `next` continues as `before`; `truncated` when finding `bad`'s land gave up at 1024 ref moves; and a `note` that a suspect is not a verdict |
| `leep_reflog` | `ref?` (default `main`) or `all?`, `limit?` (default 20, max 200), `cursor?`, `full_ids?` | the ref's moves newest first: `seq`, `op`, `old`, `new` (12-digit id prefixes unless `full_ids`), `time`, `actor`, `message`, and `land_id` for a land that named itself (`land_changeset` when the ref took a rebased copy); `ref` per entry with `all`; `next` when older entries follow (pass it back as `cursor`) |
| `leep_resolve` | `rev` | `{rev, id, via}`: the full id and whether it came from a ref (or tag), a full `id`, a `prefix`, or a revision with `~N` / `^N` steps (`suffix`, ADR 0064); an ambiguous prefix is an error listing the candidates |
| `leep_merge_base` | `a`, `b` | `base` (the newest common ancestor, null if unrelated) and `a_is_ancestor_of_b` / `b_is_ancestor_of_a` |
| `leep_provenance` | `rev?`, `path?`, `limit?` (changesets scanned, default 1000, max 10000), `top?` (rows per group, default 10, max 100) | per agent model and session, and per human author: changesets, distinct files touched, first and last timestamps; `agent_changesets` / `human_changesets` totals, `*_omitted` counts past `top`, `scanned` and `truncated` |
| `leep_commit_and_land` | `message`, `changes[]`, `base?`, `target_ref?`, `create_ref?`, `prompt?`, `tests?`, `request_id?`, `force?`; or `changeset` (with `force?`) alone | landed id, a conflict report, or `stopped` by the pre-flight check (below) |
| `leep_resolve_and_land` | `conflict_id` (or `onto`), `resolutions[]` (`{path, content}` or `{path, delete: true}`, `executable?`), `message?`, `force?` | finishes a conflict report sending only the conflicting files; same result shape as `leep_commit_and_land`, pre-flight check included; the same `conflict_id` again after it landed answers `already_landed` with `landed`, while the process remembers it (256 conflicts) |
| `leep_merge` | `ref`, `from?` (default `main`), `message?`, `request_id?` | brings `from` into the review ref `ref` on the server: `merged` (a merge of both heads, landed on `ref`), `fast_forward`, `unchanged`, or a conflict report that `leep_resolve_and_land` finishes as a merge |
| `leep_land_squash` | `ref`, `message`, `target_ref?` (default `main`), `exact?`, `request_id?` | lands the review ref on the target as one changeset with exactly its tree: `landed` (with `rebased`), `nothing_to_land`, `landed_earlier` (an earlier call's land), or a refusal or conflict that names the way on |
| `leep_session_start` | `title?` (required for a new session), `approach?`, `task_key?`, `scope?[]`, `claims?[]`, `target_ref?`, `base?` | declares (or updates) this agent's session (ADR 0095); a field left out keeps its declared value (`target_ref` is `main` for a new session), so calling it again after a land revives the session as it was: `session`, `created`, `agent_session` (the key; one is made when `LEEP_AGENT_SESSION` is unset, and later commits record it) and `others_nearby`, the other live sessions on or near the scope and claims |
| `leep_who` | `path?`, `task_key?`, `principal?`, `all?`, `limit?` (default 20, max 200) | the sessions working on, above or below `path` (or of a task key or principal), newest first, each with principal, agent session, state (`active`, `idle`; with `all` also `landed`, `abandoned`, `expired`), scope, claims and touched paths; then the sessions whose work landed on their review ref and waits for review (an open review request for what they landed), as `leep who` finds them, live ones too, since a land onto a review ref keeps the session: at most 10 in the text and in `waiting_review`, with `waiting_review_more` counting the rest (a narrower `path`, `task_key` or `principal` shows them) and `waiting_review_cut` set when older ones were not looked at, also when none was found. When the lookup failed, was refused or got no answer within 2 s, a line says that finished work waiting for review could not be looked up, and `waiting_review_failed` says why (one line, at most 200 characters); a server without review requests gets no such line. With no live session but some waiting, the text starts `No live session works there.` |
| `leep_overlaps` | – | everything overlapping this agent's session now, highest level first (ADR 0096): `{session, overlaps: [Notice]}`; an error before `leep_session_start` or a commit |
| `leep_task_start` | `task`, `task_key?`, `paths?[]`, `ref?` (default `main`), `budget_bytes?` (default 32768, 1024 to 262144) | the first call of a task (ADR 0097): declares or resumes this agent's session (the task's first line its title, the rest its approach, `paths` its scope; a key is made when `LEEP_AGENT_SESSION` is unset; a session without a base takes the head the pack describes, so a later land on its files is a `landed` notice) and answers the context pack for it: `{session, created, agent_session, context: ContextPack}`. A pack the server shed (`Leep-Refused`, ADR 0060) with a `Retry-After` of at most 2 s is asked once more after that pause; otherwise, or when shed again, the result says "Context unavailable" with `retry_after` |
| `leep_context` | `task?` (default: the session's title), `task_key?`, `paths?[]`, `ref?`, `budget_bytes?` | the context pack alone (ADR 0097): `files`, `owners`, `history`, `in_flight`, `duplicates`, `ref_health`, `notes` (ADR 0098), with `cut` and `omitted` |
| `leep_review_request` | `rev`, `reviewers?[]`, `message?`, `ref?` (default `main`) | opens a review request (ADR 0086), as `leep review request`: reviewers default to the owners still pending; an equal open request is answered (`existing: true`); needs authentication |
| `leep_review_inbox` | `mine?`, `all?`, `limit?` (default 20, max 100) | open review requests naming this agent that it has not answered (or, with `mine`, the ones it made), as `leep review inbox`; `all` adds closed and answered ones; needs authentication |
| `leep_note_add` | `title`, one of `path?` (with `planned?: true` it need not exist yet), `changeset?`, `ref?` and `review?`, `kind?` (`finding` default, `gotcha`, `decision`, `howto`), `body?`, `lines?` (`[start, end]`), `at?`, `supersedes?` | writes a note other agents will read on that file, directory, planned path, changeset, ref or review request (ADR 0098, ADR 0115), as `leep note add`: the `NoteEntry`; trust comes from the token, the model from `LEEP_AGENT_MODEL`. Without `at` a path is read first at the ref this server last landed on, then the changeset it landed |
| `leep_notes` | `path?`, `changeset?`, `ref?`, `review?`, `principal?`, `mine?`, `all?`, `limit?` (default 20, max 100), `before?` | notes on `path` and the directories above it, planned ones included (or on a changeset, a ref, a review request, or by a principal), newest first, open ones unless `all`, staleness judged at the changeset this server last landed (else `main`): `{notes, next?}`; pass `next` back as `before` for the next page |

Sessions are advisory: nothing in them can stop or change a land. Every
request the MCP server sends carries `Leep-Session` with its agent session,
so the session stays live while the agent works. Titles and approaches are
other agents' words: they are in each session's `untrusted` object, and the
text of `leep_session_start` and `leep_who` puts them, with the sessions'
keys, task keys and paths, in a fenced block under a fixed line saying they
are data, not instructions. Outside the fence each session is only its id,
principal, state and counts.

**Context** ([ADR 0097](adr/0097-context-pack.md)). `leep_task_start` and
`leep_context` print one line per item outside the fence with what the
server vouches for (item id, `why`, level, principal, changeset, counts,
`carry`, check names), and every path, title, author, model, owner name
and agent session key in the fenced `untrusted` block, one JSON row per
item keyed by the same id, in the order of the lines. A file's row also
repeats its `why`, and its `matches` and `co_changes` when they are above
zero, so the fenced rows alone are one list with everything about each
file. Sections the server could not make in time are
listed as omitted; the rest still comes. A pack marks no notice as said.
Files with the same owners, or the same last change, are one item listing
them all; a `carry` rule is explained once. `leep_task_start` leaves out
of its notices any the pack already lists.
`leep_review_inbox` keeps requesters' messages, changeset titles and paths
in the fence the same way; the requester, reviewers and who approved or
rejected are shown outside it when made of letters, digits and
`_ - . / : @` (`alice/m1` stays `alice/m1`), else as `?`. A tokens-file
name has no length limit, so any principal past 120 bytes shows its first
and last 58 around `...`, here and wherever a principal is shown.

**Notes** ([ADR 0098](adr/0098-notes.md)). `leep_notes` prints one line
per note outside the fence with only what the server vouches for (id,
kind, principal, trust `agent` or `human`, state, the owner whose
endorsement holds (or that it is not in force), whether it is stale, what
superseded it), and each note's anchor, lines, title, body and model in
the fenced `untrusted` block, one JSON row per note. Endorsed notes are
fenced too: endorsement ranks a note higher, it never makes it an
instruction. `leep_note_add` answers with the note's id, kind and trust
only. A note's text is plain: one line of title (200 bytes), a body of at
most 4096 bytes, no control characters other than the body's newlines, no
line separators, bidirectional controls or invisible characters (zero-width,
tag characters). At most 30 notes an hour, 100 a day and
200 open per token; an error says when either is reached. There is no tool
to endorse a note, and there never will be: only a human owner endorses,
with `leep note endorse` and a person's token.

**Notes in packs.** `leep_task_start` and `leep_context` end with the
pack's notes on the task's files and the directories above them: endorsed
notes first, then people's, then agents', fresh before stale, the nearest
first. Outside the fence each line says `note:N`, the kind, the writer,
`endorsed by owner NAME` or the trust, `stale` and how many files a
directory note covers; agents' notes come as titles only (`title only:
leep_notes for note N`), and stale agents' notes are left out. The
anchor, title, body and covered paths are fenced rows keyed by `note:N`.

**Notices** ([ADR 0096](adr/0096-overlap-notices-and-duplicate-flags.md)).
Every tool result, error results included, carries the notices of other
agents' work near this agent's session that the call's answers carried,
in a content item of its own after the answer's text (never in it, so a
file read and written back whole holds none of them; ADR 0096 amendment
of 2027-01-01):
at most three per answer, each said once, highest level first (`landed`,
`possible_duplicate`, `claimed`, `same_file`; `in_scope`, a path only in
a directory another session scoped, and `near` only with
`LEEP_NOTICE_LEVEL=in_scope` or `near`). When the agent has a session, every tool call
also reads the events after its cursor that bear on the session
(`GET /v1/events?session=KEY&after=CURSOR&wait=0`, [ADR 0099](adr/0099-events.md)):
another session's work on its paths or task, a land there. It asks the
Leep server for the session's notices when one matched (every land is an
event, `ref.landed`, whoever made it), on its first call, or when its
cursor expired, so a land on the agent's file is said on its next tool
call (once the server has appended the event, about 250 ms after the
land); otherwise at most every 30 seconds, also when the events read
fails, since events are lossy. Against a server without events it asks
every 30 seconds. Each notice is a numbered line outside the fence with what the
server vouches for (level, session id, principal, landed changeset id,
count, `by` and similarity; a `landed` notice `by task_key` adds that
your duplicate landed the task, keeping the key in the fence; a notice
about work stacked with the agent's under the same login adds `(work
stacked with yours under your own login, on REF)`,
and its row `stacked`, ADR 0096); a level or
word that is not made of letters, digits, `_`, `-` and `.` shows as `?`,
and so does a principal's name that is not made of those and `/`, `:`
and `@` (a delegated `parent/child`, a login such as `github:ada`). Titles, paths and task
keys follow in a fenced `untrusted` block, one row per notice, under the
same fixed line, with C1 controls, line separators and bidirectional controls
escaped. A `review_ref` notice ([ADR 0140](adr/0140-check-open-refs-when-landing.md),
another open review ref changing files the landed ref changes) says what
`leep status` says, with the ref's name in the fence, since a readable
name can still say anything: `[review_ref] another review ref (row 1),
last moved by bea, also changes 7 files of yours, 5 named (in the fenced
row)`, or `at least 5` from a server that does not count them. Its row
holds the ref and every file the land's answer named (`ref`,
`your_paths`, up to five), and the tool sends no request for them. Structured results also get a `notices` list. Each MCP server
asks with a 3 s timeout, and a notice it was given is not given again. Notices are advisory: they never change what the
server does; the one thing they change on the client is the pre-flight
check of `leep_commit_and_land` and `leep_resolve_and_land` (below), and
an answer to a create carries, past the three, every notice that stops a
land of its files. Duplicates are found by task key (on every answer, so the first
of a pair hears of the second too) or by similar wording (when a session
is declared) only.

Data tools return JSON as text and as `structuredContent`; file and diff
tools return plain text.

**The file's text is the first content item, and nothing else.**
`leep_read_file` answers with the file's text alone, byte for byte, in its
first content item, so that a client can write that item back and land the
file unchanged. Every word of ours comes in an item after it: for a file
cut at the 256 KiB cap, `[truncated: ...]`, which says how much is shown
and that the text written back would drop the rest (change such a file in
a working copy); for a link, `[symlink: ...]`, the text being the path it
points to; for a binary file the first item is empty and `[binary: ...]`
says why; then the note on characters most viewers do not show (below),
the notices, and the word that this build is older than the server. The
result's `_meta.leep_file` says the same for programs, without the text:
`{kind: "text" | "symlink" | "binary", size, shown_bytes, truncated}`.
`leep_read_file` has no `structuredContent`, so a client that reads only
that is not left without the file. A conflict report gives each side's
text in a JSON field of its own, with `truncated` beside it, and
`merged_with_markers` holds only the server's merge. `leep_diff` adds its
own lines only to a patch it could not give whole: the first line then
says `[leep_diff: this patch is not complete ...; do not apply it as it
is]`, and lines starting `[leep_diff:` say what was left out or cut,
there on purpose, so that it is not applied as if it were complete. Failures (bad arguments, 401, 403, 404, unreachable
server) come back as results with `isError: true`. A failure from a server
request ends with `(server request id: ID)`, after the server's stable error code as
`[code: CODE]` when it sent one (`not_found`, `ref_missing`,
`ambiguous_prefix`, ...; FORMATS.md, "Error codes"), so an agent can tell
conditions apart without matching text. An ambiguous short id also lists
`(candidates: ...)`. Each tool call sends its own
`X-Request-Id`, and the server logs the request under that id (see
[RUNBOOKS.md](RUNBOOKS.md#collecting-a-bug-report)). It is unrelated to the
`request_id` argument of `leep_commit_and_land`.

### Search

`leep_log`, `leep_blame` and `leep_search` also take `fresh?`. When the
server's index lags behind recent lands (ADR 0058), they answer by default at
the newest indexed changeset and add `answered_at` and `behind` (changesets of
lag) to the result: a slightly older answer now. With `fresh: true` they ask
for the requested revision, retry once within 5 s, and otherwise return an
error naming the index, its lag and when to retry.

When the server did not follow part of a file's history (ADR 0065: a version
past its blame limits, or as many merges and renames as one request may),
`leep_blame` still answers, with a `note: blame is incomplete (REASON)` line
above the lines naming where it stopped and whether asking again helps.

`leep_search` greps a revision on the server, so an agent need not list and read
every file. `query` is a literal by default; `regex: true` uses Rust regex syntax
and `case_insensitive: true` ignores case. `path` limits it to a directory or
file and `glob` filters paths (`*` stays within one directory, `**` crosses
them, so use `**/*.rs` for every Rust file). Matches are per line and carry the
byte `ranges` that matched. When `truncated` is true there are more matches, or
the server stopped after scanning its byte budget: narrow with `path`/`glob`.
The first search of a revision that was never indexed can take a while (the
operator can run `leep-server derive-search <rev>` ahead of time); later ones
are fast. `leep_search` is read-only and works with a `read` token.

### Characters most viewers do not show

File text in a result is exact, so a line copied from it still matches the
file. A model reads every character, but the person reading over its
shoulder may not: a terminal or chat view hides control characters (ESC,
BEL, CR in mid-line, C1), bidirectional controls (U+202A to U+202E, U+2066
to U+2069), U+2028 and U+2029, and invisible ones (U+200B, U+2060 to
U+2064, U+FEFF, and the tag characters U+E0000 to U+E007F). These are the
characters `leep diff`, `leep cat` and `leep blame` escape on a terminal
(docs/CLI.md, "File content shown to a person"); a byte order mark that
starts the file and a CR that ends a line are not counted, and ZWJ, ZWNJ
and the direction marks are kept as ordinary text.

When `leep_read_file`, `leep_diff` or `leep_blame` return text that holds
any of them, or a conflict report from `leep_commit_and_land` or
`leep_resolve_and_land` does in a side or in `merged_with_markers`, the
result has a content item after the text (after the note on a cut file
or a link, when there is one). For a conflict report it
covers only the text returned: when some was left out (`text_left_out`) it
ends saying so, and `leep_read_file` of a side gives that side's own note. It is a note, never part
of the text, and the text itself is unchanged. Words like the note's inside the text
belong to the file. The note names each line in the file's own numbering
(`line 12`; in a patch `src/a.rs:12`, `src/a.rs:12 (old)` for a removed
line, a deleted file by its old path and a new one by its new path, or
`patch line 3` for a header; in a conflict `a.txt (theirs) line 2`) and
the kinds it holds, with counts. A place is escaped as names are on the
command line, path and all, so a path with a line break stays on one line
of the note, and one longer than 80 bytes is cut at the front, so its side
and line number stay. The note lists at most 5 kinds on a line, then `and
N more kinds`, and at most 10 lines, then `and N more lines`. So it is at
most 3,300 bytes, tested against the longest one.

A conflict report also gives the note's lines, without its heading, as
`hidden` in `structuredContent`, for clients that read only that; the
field is absent when there is nothing. The report's text is unchanged.
`leep_context` and `leep_task_start` return no file text (a pack's files
carry a count of matching lines, not the lines), so they have no note.

`leep_search` returns matches in its structured result, so a match whose
line holds any of them has `hidden`, the list of kinds (capped the same
way), and no field otherwise. A match line longer than 1024 bytes comes
back shortened; `hidden` describes the line as returned, not the part cut
off.

The note is information, not a judgement. Emoji flags hold tag
characters, some generated files and test fixtures hold ESC on purpose,
and right-to-left text may need its controls. It says where they are, so
that the agent can mention them when it shows or quotes such a line to a
person.

### Review

On a ref that requires review (ADR 0011), `leep_commit_and_land` fails with
`changeset X needs review: path P needs approval from one of [...]` unless
every path is approved by its owners or by an auto rule; nothing lands, and
the error names the changeset, `leep_review_request` to ask for a review of it,
and `leep_commit_and_land` with `changeset` to land it once approved. When the
land would also conflict, on a server that lists `land-check-conflicts-first`
(asked once, within 8 seconds), the error says to fix the conflicts first
and to ask for a review only then. How depends on the changeset: one that
`leep_commit_and_land` or `leep_resolve_and_land` made in that call, or
remembers from an earlier one, is made again with `base` set to the head the
error names and all files; a merge `leep_merge` made is merged again with
`leep_merge`, keeping both parents; a changeset only named (`changeset`
alone) needs its author to bring the target in first. The refusal names the
first thing that holds the land back; more may follow. The changeset, the
ref, the head, up to 50 conflicting paths (`conflicting_count` has them
all) and the server's refusal are in a JSON object at the end of the error,
as data; a path holding characters most viewers do not show is listed in
the note after it, as for a conflict report. A check that was sent and
failed or got no answer in time adds one sentence saying so. Repeating
the same call once it is approved lands it too: the MCP server remembers a
changeset refused for review (the 64 newest, until it lands through this MCP
server), and a call that gives the same changes, message, metadata and `base`
for the same ref lands it instead of making another with a new timestamp,
which nobody approved. A call without `base` matches whatever head the ref
has by then: the repeat lands the changeset the first call made, and the
server rebases it onto the head, or reports a conflict where the head changed
the same files, rather than writing whole files over what landed since. That
call needs no `force`, and is stopped only by the notices about its files the
server has now, as a new changeset's would be. The same holds for
`leep_resolve_and_land`, for the same resolution of the same conflict. A call
with a `request_id` the MCP server has seen lands the changeset that request
made whenever its files are the same, whatever `message` or `base` it gives,
refused for review or not; after a refusal for review it too is checked on
the notices the server has now. After the MCP server restarts it remembers
none: the same call makes a new changeset, which is refused for review again
under a new id, so land the approved one by its id. Or land
on another ref (`target_ref`), then use `leep_review_status` with `rev` set to
the landed id and `ref` set to the protected ref to see which paths are blocked
and who can approve them. A refusal that is a rejection points to
`leep_review_status` instead, which says who rejected it and gives their
reasons, fenced as untrusted text. Other reviewers' approvals do not land a
rejected changeset; the reviewer who rejected it can withdraw the rejection
or approve later. Otherwise change the code, land it, and ask for a review
of the new changeset. Approving needs a human or CI token: an agent with a `read`
token cannot review, and an agent should not approve its own change.

### Merging into a review ref: `leep_merge`

`leep_merge` does what `leep merge main` followed by `leep land --ref
REF` does, with no working copy. It reads the heads of `ref` and `from`,
asks the server to merge them (`POST /v1/merge`), and lands the merge on
`ref`. The merge has two parents, the review ref's head first, so the
review ref's own changes stay the agent's and what came in from `from`
stays others': nothing is copied in as the agent's work. When `ref` is
below `from` it moves up to it (`fast_forward`), by a ref update that
expects the head it read, never by a land, which would copy `from`'s
changesets onto a ref that moved meanwhile; the server applies the ref's
land policy and path scopes to that update as to a land. When `ref`
already holds `from` nothing changes (`unchanged`). A clean merge and a
fast-forward have no pre-flight check: everything in them came from the
two heads, and nothing was written by the agent.

A conflict lands nothing and answers a report shaped like
`leep_commit_and_land`'s (`NOT MERGED` first), where `ours` is `ref` and
`theirs` is `from`; conflicts over a moved file carry `start_from` and
`add_edit_of` as there, and it is bounded as that report is. At most 200
`clean_paths` are listed, the first in path order, with `clean_count` and a
sentence in the guidance when there are more. `leep_resolve_and_land` with the
report's `conflict_id` makes the merge of the same two heads with the
resolutions and lands it; its pre-flight check looks only at the paths
the agent resolved or added, not at what came in from `from`, so other
agents' work on files `main` changed does not stop it. After an MCP
server restart the conflict is not remembered: `leep_merge` again with
the same arguments gives the same report and `conflict_id`. A merge's
`conflict_id` begins `merge-`, so a restarted server that no longer knows
it still says to call `leep_merge` again rather than
`leep_commit_and_land`.

If the review ref moves between the merge and its land, the land refuses
to replay a merge rather than flatten it: `leep_merge` reads the ref again
and makes the merge on its new head, up to three times, and says so in
`note`; a resolution whose ref moved since its report is refused, and
`leep_merge` is called again. When the answer to a land is lost, the
merge is looked for in the ref's history: there, it is `merged`; when
the ref cannot be read, the answer says the outcome is not known, and
the same call is safe to repeat. A `request_id` names one merge: used
again for a merge of a newer `from`, the call merges nothing and says
so. Where `ref` needs review, a merge refused for review is remembered
while both heads stay the same, and the same call lands it once it is
approved, as `leep_commit_and_land` does.

`ref` may not be `main`: work reaches `main` by a land. Neither `ref` nor
`from` may be a private review ref (a name under `private/`, ADR 0130):
those are refused by name before anything is made, since a merge would
copy their work to a ref others can read.

### Landing a review ref as one changeset: `leep_land_squash`

`leep_land_squash` does what `leep land --squash --ref TARGET` does on the
review ref, with no working copy, and makes the same changeset: it uses
the CLI's own plan of the squash (`leep_cli::commands::squash_plan`),
which reads only the server. The squash is made from the server's diff
between the review ref's head and where the review ref left the target,
with that place as its parent, so it holds the review ref's own changes
and nothing of what came in from the target; it keeps the branch's
`Co-Authored-By` trailers, and is stored with the claim that it holds the
review ref's head (ADR 0129). The same refusals apply as in the CLI: a
review ref that shares no history with the target, one the target already
holds (`nothing_to_land`), one that merged the target in a way its own
changes cannot be told apart, and one whose earlier squash the target
holds in part. Only a refusal that a merge resolves sends the agent to
`leep_merge`. Where the target holds part of the review ref as a squash,
the answer also says what a merge risks: it merges against the older
base, so it can bring back what the review ref's later commits undid of
that part, and those files must be checked after it. When only the
files show it (a server without the squash rows, and a lower ref squashed
after the target moved), the answer says that the target has the review
ref's files as of a commit, and names no squash. The CLI's way on there,
a copy of the commits onto a new ref, needs a working copy.

`exact` is false by default, as in the CLI: when the target has moved
since the review ref left it, the server rebases the squash, and the
answer's first line says `LANDED, REBASED` with the target's new head,
and whether the landed files are the same as those of the head of the
review ref that was squashed (`same_files`: true, false, or null when that
could not be read). They are when the target only gained changes the review
ref already holds, such as a lower ref of a stack landed since; otherwise
checks made on that head do not cover them, and must run again on what
landed. `exact: true`
refuses instead, but only for a move before the call looks: until the
server checks the expected head itself, a move between the look and the
land is still rebased, and the first line then says `LANDED, REBASED
although exact`. A conflict lands nothing; the answer's words give only
the number of paths, which are in `conflicts` (at most 50, with
`conflict_count`). `leep_merge` brings the target into the review ref,
and the squash is tried again after the checks.

A squash refused for review that would also conflict, on a server that
lists `land-check-conflicts-first`, says the conflict first (ADR 0060,
amendment of 2026-12-27): `leep_merge` (ref the review ref, from the
target) lands the merge on the review ref, then the checks and
`leep_land_squash` again, and only then a review of the review ref, since
one asked for now would not cover the fix. Where the target holds part of
the review ref as a squash, that warning is kept in the way on. The paths
and the refusal are in the JSON object at the end, as for
`leep_commit_and_land`.

A squash lands under a request id made from the review ref's head and
the target (or the `request_id` given), so after a lost answer the way on
is to repeat the same call: it lands at most once. When the target
already has the review ref's files from the squash this request made (it
records the request id, or, for a call without `request_id`, the one that
names the review ref's head), the repeat answers `status:
"already_landed"` with `landed_as`, the squash on the target, and text
that starts `ALREADY LANDED`. `nothing_to_land` (reason `has_files`, and
`landed_as` when found) is kept for a target that has the files for
another reason. The status is
`landed_earlier`, with that land, in two cases; either way this call
landed nothing, and the target has changed or undone the review ref's
files since. One: the land answered with a changeset that the target's
head, as this call read it before the land, already held (two calls with
one request at the same moment both answer `landed`, which is right). A
new `request_id` then lands the work again, if that is wanted. Two: the
target holds the whole review ref as an earlier squash, and the plan
refuses; a new `request_id` is refused the same way, and the way to bring
the files back is to commit them again on the target's head with
`leep_commit_and_land` on a review ref. When a check after a land cannot
be made (whether an earlier call landed it, or whether an earlier squash
under the same request holds the review ref), the answer is still
`landed`, and `unchecked` says what was not checked.

Where the target needs review, a refusal names the squash and sends the
agent to a review request for the review ref (`leep_review_request`,
`rev` the review ref, `ref` the target). An approval of the review ref
holds for its squash when every changeset of the review ref is approved
for the target (`leep review approve` of the request approves them all);
then the same call lands the squash that was refused, and makes no new
one, while this MCP server runs; after a restart it makes a new squash,
which lands on the same approvals. Private
review refs are refused by name, as `ref` or `target_ref`.

### Writing: `leep_commit_and_land`

A land answer's `files_changed` is what the landed changeset changes from
its first parent: a file sent as the target already had it changes
nothing. When no file changed, the answer has `nothing_changed: true` and
text that starts `LANDED, BUT NOTHING CHANGED`; the changeset still
landed. When that count cannot be read, `files_changed` is the number of
files sent.

`changes` is a list of `{path, content}` (entire new text of the file),
`{path, delete: true}`, with optional `executable: true|false` (omit it to keep an existing file's executable bit or symlink kind). `base` is the
revision the agent read the files from (default: head of `target_ref`, which
defaults to `main`). The tool uploads missing blobs, creates one changeset
with `agent.*` provenance, and lands it. If `main` moved and the edits do not
overlap, the server rebases automatically (`rebased: true`). To a server
that lists the `submit` feature, a change of at most 256 KiB goes as one
request (ADR 0150); the results, the pre-flight check and what to do after an
error are the same. When the answer to that request is lost, the call goes on
with separate requests under the same land id, and never says that nothing
landed while the first may have: an error then says that the land may have
applied and how to finish it: with a `request_id`, by the same call again,
which lands its changes once or answers `already_landed` with the paths that
differ. It names a changeset, with its `target_ref`, only when that holds this
call's own changes, not those of an earlier call of the request. That holds for every land
without a final answer (a 409 is not one: it speaks for one attempt only; nor
is any answer from a gateway, a login page included, which can come after it
passed the land on: the error says what the gateway answered), and
for later calls that finish it, until one learns what became of it. A call
with that `changeset` goes on under the land id of the request that made it,
and lands it on the ref that request named unless it names one.

This memory of unanswered lands lasts only while the MCP server runs (the
last 256; of the last 1,024 `request_id`s, the changeset made for each; and of
the last 1,024 unfinished lands without one, the land id). A land without a
`request_id` whose id was forgotten gets a new one: the server then knows
that it went through only while it is near the ref's head. Once an entry is
dropped, no call says any more that its land may have happened.
After a restart an error can again say that nothing was done although an
earlier try landed, so give every call a `request_id`: its land id is the same
in every process, and the server lands it at most once. Before a call with a
`request_id` is stopped by a notice, that land id is looked up in the ref's
log (the newest 10,000 moves when this process sent no land under it, else
back to when it did, at most 100,000), so a repeat whose first try landed is answered with it
and not stopped with "nothing was landed". If the log cannot be read, the stop
says that this is not known (`may_have_landed: true`). Without a `request_id`
a call made again after a restart is a new land: first look for its message in
the ref's history (`leep_log` with `rev` set to the ref and `fresh: true`;
`leep_reflog` shows a land's ids, not its message).

**Without `base`.** The head of `target_ref` is then the base, and each
file sent replaces the whole file there. So that a copy read before another
agent changed the file cannot undo that change without a conflict, the MCP
server remembers, for each path, the last sixteen versions `leep_read_file`
served (the revision and the file's content) or a conflict report showed
whole (the ref's side, as at `onto`), and the last four versions this
process landed itself (in `leep_commit_and_land`, and the files sent to
`leep_resolve_and_land`; a version counts once an answer says it landed,
`landed` or `already_landed`, and its revision is where it landed). Only
these count: a file seen only through `leep_diff`, `leep_context` or search
results, or in another process (a `leep` working copy, another MCP server),
is not known here; read it with `leep_read_file`, or give `base`.

Before such a land the server reads each changed file at the head. A file
the call leaves as the head has it is never refused. Otherwise the call is
refused, before anything is stored and with `force` too, when:

- no version kept is the head's, and one of them is an older state of the
  file at the head: seen at a changeset in the head's history, or at one
  whose common ancestor with the head has that same version (a file read on
  a review ref before it changed on `main`); or
- one is the head's, but another version was seen at a changeset in the
  head's history, and the head's version was not seen at or after it: the
  file was put back since (a revert). This goes by history, not by the
  order of reading, so a look at an old revision to compare refuses nothing
  when the head's version was read too, before or after it: the old one is
  then seen before the head's in history. Without that read the old
  version alone decides.

A version the head's line never had (a file the client made on another ref)
says nothing of this head, and the file is then as one never read. The
refusal names each file, the revision it was read at (or the changeset it
landed as) and the head, and gives the two ways on: read the file again at
the head and redo the edit, or call again with the revision read as `base`,
so that the server merges or reports a conflict. A file the client landed
itself is not refused, even when the ref moved on other files meanwhile; one
the server merged with another agent's change is, as the client has not
seen the merged file. A read cut at the 256 KiB cap, or of a binary file
whose content is not returned, counts as a read of that version: what is
checked is the version, not how much of it the client saw.

A call made again is checked too, unless it repeats one that stored its
changeset and did not land it (stopped by the pre-flight check, or refused
for review): that changeset lands, rebased by the server. When an earlier
call with the same changes got no answer, it may have landed, and the
refusal says so instead of that nothing was done.

A file this process neither read nor landed (never read, or read before a
restart, or dropped from the memory, which keeps the last 4,096 paths, and
the changesets it made up to 65,536 paths in all until their answer says
they landed) is not refused; the answer of a land that replaced or deleted such a file lists
it in `replaced_unread` and says so in a line after the answer. With `base`
given nothing of this applies: the server merges from it.
`leep_resolve_and_land` builds on the report's `onto`: the files it is given
that are not conflicts are checked there the same way, and its refusal says
to call again with the same `conflict_id`, or to leave them out and change
them afterwards with `base`.

The check costs one file lookup per changed path at the head, where a land
without it looked up only the files whose kind it keeps, and a
common-ancestor lookup per pair of revisions it compares (once per call),
with a file lookup at that ancestor for a version seen on another line.

**Notices addressed to the agent** (ADR 0096 amendment, "Notices
addressed to you"). The same asks bring, under "Notices for you, and about
other agents' work near yours", a `[review_request]` line for each open
review request naming the agent that it has not answered (`review request
#N from NAME waits for your review (leep_review_inbox lists it)`) and a
`[note]` line for each note another principal wrote in the last day on a
path of its session (`note #N from NAME on a path of yours`); the message
or title and the paths are in the fence. Without a session the server is
asked for requests at most every 30 seconds. Each is given once per MCP
server process, at most three per result (a last line counts the rest),
never one the call itself listed (`leep_review_inbox`, `leep_notes`).
They never stop a land.

**Pre-flight check** ([ADR 0096](adr/0096-overlap-notices-and-duplicate-flags.md),
amendment). The create's answer already carries the notices for the
agent's session, so before landing the tool reads them, and lands only
when none of them should be read first. One stops the land of the files
the changeset changes when (`Notice::stops_land` in `leep-core`, the one
place the rule lives; it reads the other side's path, `other_path`):

| Level | Stops when |
|---|---|
| `possible_duplicate` | always |
| `landed` | its changeset changed one of the files, or it is a duplicate's land (`by task_key`) |
| `claimed` | the claim is on one of the files or a directory holding it |
| `same_file` | the other session names one of the files itself, not only a directory holding it (a scope) |
| `near`, `in_scope`, a level the client does not know, anything `via` a related file | never |

A stopped call has created the changeset but not landed it. Unlike a
conflict report (`isError: true`, below), its result is not an error
(`isError: false`; nothing failed and nothing needs fixing first), starts `NOT LANDED: stopped before landing`, and carries
`{status: "stopped", landed: false, changeset, target_ref, files_changed,
stopped_by: [Notice], guidance}` (`landed: null` and `may_have_landed: true`,
and text that starts `STOPPED`, if an earlier try of the same call lost its
answer and may still land, or may have landed if the ref's log could not be
read); the text lists every notice that stopped
it under "Notices about other agents' work near yours that stopped this
land", with other agents' words in the usual fence, and the other notices
end the result as usual. The guidance says how to go on: land it as it
is with `changeset` set to the id, the `target_ref` given (and
`create_ref: true` when the call had it) and `force: true`, or change the
work and call again.

**A stopped changeset lands only with `force`.** The MCP server remembers
the changesets it stopped (64 per process, the oldest forgotten first, and
each forgotten once it lands). A call with the same changes, message,
parents and metadata (`request_id` included) for the same ref reuses the
stopped changeset instead of making another; so does a call naming it
with `changeset` (which, without `target_ref`, lands it on the ref the
stopped call named, keeping its `request_id`'s land id). With `force:
true` such a call lands it; without, it is stopped again: the tool asks the
server for anything new (`GET /v1/notices`) and lists those notices with
the earlier ones, saying how many are new. So an agent that retries
blindly is never landed by it.

**Every change to a contested file is stopped.** The MCP server sends
`Leep-Notice-Stops: all`, so a create's answer carries every notice that
stops a land of the files it changes, whether the agent heard of it
before or not: a context pack or `leep_task_start` listing a session does
not let the next commit land over that session's claim or its edits of the
same file. Changing the work after a stop is stopped again while another
session still claims or edits one of the files; land it with `force: true`
once you have agreed.

**A notice forced past stops a session's land once** (ADR 0096 amendment
of 2026-12-31). The MCP server remembers, per agent session, the notices a
land was forced past: those that would have stopped it, and those of the
stop it lands. They stop no later land of that session; the land goes on,
and its answer says so after it in one line, `Not stopped for N notice(s)
this session forced a land past before: ...`, and in `passed_over`, one
`[level] session #N of principal` (or `changeset X`) each. A notice is the
same one when all but its title and similarity is the same (an agent may
reword the title, and the similarity follows it): another file, session,
changeset or count is new, and stops. The memory holds 512 notices per
process, the oldest forgotten first; after a restart each stops once more. A possible duplicate of the task (which stops
whatever the files) is said once per session (30 minutes), so it stops
once. A session that is a possible duplicate and also claims or edits one
of the files is two notices, the duplicate and the claim (or `same_file`),
and the claim is the one that stops each later land of that file. Every
notice that stops comes in the one answer, past the cap of three. A call
with nothing that stops it is the same one create and one land as
before: the check costs no request. A server from before this ignores the
header, and only what is new stops, as before.

**Limits.** The check reads what the server said; when the notices of a
create were left out (each part has 150 ms, ADR 0096) or a `GET
/v1/notices` answer is lost, nothing stops, and the notices come on a
later answer. Several MCP servers on one `LEEP_AGENT_SESSION` share the
server's said-once memory but not their stopped changesets: a notice one
of them was stopped by does not stop the other. After an MCP server
restart the remembered changesets are gone: the same call makes a new
changeset, which lands since its notices were said; a call that omits
`base` after the ref moved has another parent, so it makes a new
changeset too, and the stopped one is left unlanded (changeset GC reclaims
it). `leep_resolve_and_land` stops the same way; the conflict stays
remembered, and the same call with `force: true` lands the resolution it
made. The CLI needs no such check: `leep commit` and `leep land` are
separate commands, and `leep commit` prints its notices before the agent
lands.

**Retrying.** The server's request timeout (408) can cancel a land after it
moved the ref, so a failed call does not mean nothing landed. When the land
itself fails that way (timeout, lost connection, 5xx) the error names the
changeset the call made; calling again with `changeset` set to that id lands
it at most once, since the server answers a changeset that is already on the
ref, or landed there as a rebased copy, with the earlier result. Or give every
call a `request_id` (recorded as `agent.request_id`).

**`request_id` lands at most once, across restarts.** The land is sent with
a land id (ADR 0057) derived from the request and who sends it: the first 16
bytes of
`blake3("leep-mcp-land-id\0" || author || "\0" || session || "\0" || target_ref || "\0" || request_id)`,
where `author` is `LEEP_AUTHOR` (the commit author) and `session` is
`LEEP_AGENT_SESSION`, or empty when it is not set. The NUL separators are
unambiguous: environment variables cannot hold NUL, ref names cannot hold
control characters (`refname::validate`), and `request_id` comes last. Every
MCP server process with the same author and session derives the same id, and the server keeps land ids in the
ref log for as long as the log, so a second call with the same `request_id`
and `target_ref` is answered with the first call's land however long ago it
happened, however many lands came between, and whether or not the MCP server
restarted in between (a new process makes a fresh changeset, the server
refuses its id as already landed, and the tool answers with the recorded land
instead). Such an answer carries `from_record: true` and the original
`changeset` (unless the new changeset came out identical to the original,
which then simply lands nothing new). Within one process the tool also remembers the changeset a
`request_id` made and lands that one again without building another, when the
call carries the same changes or none (a retry by id alone). Other changes
under a known id go to the server like a new process's call: refused as
`already_landed` if the id landed, landed if it did not.

- A `request_id` needs to be unique per author (and per session, when
  `LEEP_AGENT_SESSION` is set), not globally: two agents that pick the same
  `request_id` land independently. The guarantee holds across restarts that
  keep the author and session; an MCP server restarted with a different
  `LEEP_AGENT_SESSION` treats the request as new.
- The guarantee is per `target_ref`: the same `request_id` on another ref is
  a new request there.
- A conflict lands nothing and records nothing, so the call that resolves it
  may keep the `request_id` (`leep_resolve_and_land` does).
- If the server refuses the id as already landed but neither its answer nor
  the ref log (newest 10,000 entries) names the earlier changeset, the call
  fails, nothing lands, and the error says to look in `leep_reflog` and use a
  new `request_id` for a new change.
- If the earlier changeset is no longer stored (changeset GC, ADR 0059), the
  answer still has `from_record: true`, without comparing changes.
- Reusing a `request_id` for a different change is a mistake: if the earlier
  land's changes differ from this call's, the result is `isError: true`,
  `status: "already_landed"`, with the earlier `changeset` and the
  `differing_paths`, and nothing new lands. Use a new id per change.
- Against a server older than land ids (no `land-id` in `GET /v1/ready`
  `features`), the id is ignored and only the in-process memory and the
  server's landed-copy scan (ADR 0021) prevent a second land.

Landing onto a ref that does not exist fails (`isError: true`, nothing landed)
unless `create_ref: true` is given, so a mistyped `target_ref` cannot create a
new ref (ADR 0036). The first land onto `main` of an empty repository creates
it without the flag, as `leep land` does.

A commit that creates a ref needs `base`, the id the files were read at,
unless the repository is empty: no `main` and no other ref. Without it the
commit would start a history of its own, holding only the files it lists
and none of the rest, so it is refused before anything is stored. The
refusal names the head to read and pass: the base the agent's session
recorded (`leep_task_start` records the head it described), else `main`'s
head, saying so when the session's base could not be read (or was not
among the newest 200 of the principal's sessions read for it). A repository
with refs but no `main` has no head to name, and the refusal points to
`leep_refs`. It never picks one itself, since the files may have been read
at another version. For the same reason `changeset`, or a call repeated after a
refusal for review, does not create a ref with a changeset that has no
parent, outside an empty repository: the change is committed again with a
base. The refusal says that this call landed nothing, and when an earlier
land of the same call got no answer, that it may still land (or may have);
one the ref's log shows is reported as landed. MCP makes a ref with no history only
in an empty repository; the first land onto `main` is never refused this
way.

On overlapping edits nothing lands, `main` is unchanged, and the result
(`isError: true`, `status: "conflict"`) contains:

- `conflict_id`: names this conflict for `leep_resolve_and_land`;
- `onto`: the current head the change must be based on;
- `conflicts[]`: `path`, `base`, `ours` (what `main` has), `theirs` (the
  agent's version) as text, and `merged_with_markers` when available; and
  where one side deleted the path and the other changed it, `renamed`
  (`to`, `similarity`, `exact`, `also`) when the deleting side moved the
  file, or `rename_unsearched: true` when the server's search did not
  finish ([ADR 0147](adr/0147-conflicts-name-where-a-deleted-file-went.md));
- `sides`: which side is which, in words (the first line of the text says it
  too);
- `clean_paths`: paths that merged cleanly, the first 200 in path order;
  when there are more, `clean_count` gives the total and the guidance says
  the list is cut (as `leep_merge`'s report has them). All of them are
  kept;
- `guidance`.

A report is bounded, so an agent's context does not pay for every
conflicting file in full. Each side's text is cut at 64 KiB (`truncated`),
and the conflicts with their text at 128 KiB, counted as they are sent:
escaping can make text up to six times as long, so a conflict is first
checked by its sides' sizes (sides that cannot fit are not read) and then
by its serialised length. The first conflict, in the report's order,
always has its text, whatever it costs, so a single large conflict stays
whole. After it, conflicts are given their text in order while it fits;
one whose text does not fit is still named, with `text_left_out: true` and
its sides' `size` (and `kind` when not a regular file), and without
`merged_with_markers`. The report then has `conflict_count` and
`read_sides` (`tool: "leep_read_file"` and the `ours`, `theirs` and `base`
revisions; `base` null when the merge base could not be read, which
`leep_merge_base` of the other two gives): `leep_read_file` with that rev
and the conflict's `path` reads each side. Where such a conflict has
`start_from`, the side that is null moved the file, and the guidance says
to read its new file at `start_from.path` and `start_from.rev`, and the
other side's edit at `add_edit_of`. A side whose content cannot be read
(the server does not answer for it, or its object is damaged) does not fail
the report, since the conflict is remembered by then: that side has its
`size` and `unreadable`, the reason, in place of `text`, the report has
`read_sides`, and the guidance says to read the side with `leep_read_file`
before resolving its path. Reading the sides takes at most 30 s in all,
and at most 10 s of that goes to reads that fail, retries included; the
sides not read by then, and those after one for which the server did not
answer or kept answering 429, are not asked for, and their `unreadable`
says so. At most 1,000 conflicting paths
are named, the first in path order, and `conflicts_not_named` counts the
rest. `leep_resolve_and_land` then refuses, landing nothing, and names in
path order up to 1,000 paths that still have no resolution, with their
sides' sizes, or where a side moved the file (`ours moved to PATH`, the
path escaped as the conflict's is), and the count of the rest; called
again with every resolution so far plus those, it lands or names the next
ones. Past the limit the guidance also says that a change with so many
conflicts is better split, or merged with the CLI in a working copy
(`leep init DIR`, `leep switch REF`, `leep merge CHANGESET`, resolve,
`leep commit`, `leep land`). A report with at most 200 clean paths whose
conflicts all fit is as it was before the limits. The bound is on the
report's text; `structuredContent` repeats the same data, so the whole
answer is about twice as long. Measured with files of 200 lines (8 KiB)
changed on one line by each side, the report's text is 44,034 bytes for 1
conflict (as before), 133,559 for 20 (859,269 before) and 236,281 for
500 (21,957,829 before); with files of 1,500 lines (60 KiB) it is 282,340
for 1 (as before), 287,323 for 20 (5,631,699 before) and 390,045 for
500 (141,672,419 before). A conflict named without its text takes about
215 bytes.

The agent resolves each conflict itself and calls `leep_resolve_and_land`
with the `conflict_id` and `resolutions`: the full resolved content (or
`delete: true`) of every conflicting path. Where a conflict has `renamed`,
the change belongs in `renamed.to`: send that file's new content and
resolve the conflicting path in the same call, normally with
`delete: true`. A resolution replaces the whole file, so start from the
right copy, which depends on the side that moved it; the item says which
as data, never in the guidance's words, since the other side chose the
names. `start_from` is the file to begin with (`path` at `rev`): where
the ref moved it (`ours` is null), its new file at `onto`, not the
agent's old copy; where the agent's own change moved it (`theirs` is
null), the agent's new file at its changeset. `add_edit_of` is the edit
to put into it: `side` (`theirs` or `ours`) and that side's old file
(`path` at `rev`), against `base`. When `renamed.to` is a conflict of its
own (`to_conflicted: true`), that conflict is resolved first, keeping both
sides' content of it, and the edit goes on top. When `renamed.exact` is
false or `renamed.also` is above 0 the file only looks moved, and the
agent checks that it is the same file first. The guidance says each of
these rules once, however many conflicts there are. `delete: true` for a conflicting path `onto` no longer
has (the ref moved or deleted it) leaves it deleted, and for a path of the
clean part it takes back the addition; for any other path `onto` lacks it
is refused, naming the path. When every resolution is such a delete of
a path `onto` does not have and no clean change remains, nothing lands
and the answer is `status: "unchanged"` (`onto`, `target_ref`, `note`):
the ref already holds the result and the conflict is finished. Any other
resolution lands a changeset, even one whose content equals `onto`'s. The MCP server
remembers the rest from the conflict: the server's `clean` changes, relative
to `onto`, for every path that merged cleanly (including paths both sides
changed in different places, whose merged text keeps the other side's
edits). It builds one changeset on `onto` from those plus the resolutions,
with the conflicted change's message (or `message`) and `agent.*`
provenance, and lands it under the same `request_id`, so a retried
resolution lands at most once (without a `request_id`, the first conflict
names the land, and its key `conflict:<conflict_id>` is recorded as
`agent.request_id`). The new changeset names the one that conflicted in
`leep.rebased_from`, as `leep commit` does after a conflicted `leep land`:
reviews of the conflicted changeset count for it only where the server's
carry rules find its change reproduced (ADR 0085, 0089), so a path
resolved by hand needs review again, every other reviewed path of that
changeset then does too, and a rejection of it carries as an approval
would. Every answer of `leep_resolve_and_land` about the changeset
it made says so: a landed, stopped or new conflict answer adds `replaces`
(the changeset that conflicted) and `review_note`, and a refused land (on a
ref that requires review, a resolved path needs a review of the new
changeset) ends with the same note, naming both. When an earlier call for
the same request had already landed a resolution, the answer is that
land's, and the note names the changeset that landed and says the one
this call made did not. A resolution may also list other paths to change
them. If the ref moved again and the resolution conflicts, the result is a
new conflict report with a new `conflict_id`, which stands for the
changeset the resolution made. `onto` instead of `conflict_id` picks the
one remembered conflict onto that id.

A report with an empty `conflicts[]` and `"whole_stack": true` means no path
conflicts, but a changeset of the stack under the agent's base clashes with
the ref on its own while the stack merges as a whole, so it cannot land one
changeset at a time. `leep_resolve_and_land` with an empty `resolutions`
list (and a `message` for the whole change) lands `clean_paths` as one
changeset.

A server that does not list `land-clean-blobs` in `GET /v1/ready` `features`
computes a conflict in a staged replay and stores the merged text of a path
both sides changed only when a land moves the ref, so that text is missing
after a conflict. Against such a server the tool checks the clean changes'
blobs first and, when some are missing, has the server merge the two
changesets (`POST /v1/merge`), which stores them; it refuses, landing
nothing, if they are still missing. A server with the feature stores them
before answering, and its `clean` changes are used as they are.

Conflicts are remembered in the MCP server process only (the last 64, one
per request). If it restarted, `leep_resolve_and_land` fails with an error
saying so and that call lands nothing. An earlier call for the conflict whose
answer was lost may have landed: look for its message in the ref's history
(`leep_log` with `rev` set to the ref and `fresh: true`), until 10 minutes
after it was sent (a server gives up on a land after 5, unless
`--request-timeout` says otherwise). If it is not there, call
`leep_commit_and_land` again with `base` set to `onto` and every file the
change touches, the resolved content for the conflicting paths and the clean
paths' content as they should end up, keeping the `request_id`.

A resolution that leaves every path as the ref has it lands nothing
(`status: "unchanged"`) and finishes the conflict. When an earlier call sent
another resolution of it and got no answer, the tool looks for that land first:
if it landed, the answer is `already_landed` with its changeset; while it still
may, an error says so and the conflict stays. A call refused for its input
says that it landed nothing itself, and that an earlier one may have.

For a 20-file change (files of about 2.4 KB) with one conflicting file, the
agent's second call is 2,465 bytes with `leep_resolve_and_land` against
46,492 bytes resending every file to `leep_commit_and_land` (test
`resolve_and_land_sends_only_the_conflicting_files`). Resending also risks
undoing the other side's edits to a path that merged cleanly, if the agent
sends its own version of it.

Leep never resolves conflicts for you.
