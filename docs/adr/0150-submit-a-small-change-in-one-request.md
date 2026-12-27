# 0150. Submit a small change in one request
Status: Accepted
Date: 2026-12-27

## Context
An agent that lands one small change sends five requests, one after the
other: read the ref, ask which files are missing, upload them, create the
changeset, land it. Each waits for the one before.

What each costs (measured with mimalloc), 2,560 agents, 64 at once, PostgreSQL and the client on one
machine (per request; the last column adds a 40 ms round trip through a
relay, since the kernel had no `netem`):

| step | server CPU | PostgreSQL CPU | statements | WAL syncs | p50 | p50 at 40 ms |
|---|---|---|---|---|---|---|
| read the ref | 0.26 ms | 0.15 ms | 1.1 | 0.15 | 2.7 ms | 45 ms |
| missing files | 0.35 ms | 0.12 ms | 1.1 | 0.02 | 3.4 ms | 46 ms |
| upload | 0.81 ms | 0.47 ms | 2.1 | 0.16 | 13 ms | 57 ms |
| create | 0.91 ms | 0.66 ms | 3.0 | 0.17 | 13 ms | 54 ms |
| land | 1.17 ms | 0.52 ms | 2.8 | 0.30 | 47 ms | 93 ms |
| a bare request (`/v1/health`) | 0.12 ms | | | | 0.8 ms | 44 ms |

The work of upload, create and land is needed whatever carries it: the
files must be durable before the changeset names them, and the changeset
before the ref does. What can go is the round trips, the request that asks
what is missing, and the middleware of three requests: little beside a
server on the same machine, most of the time over a network.

Endpoints that go part of the way: `POST /v1/blobs/upload` takes many files,
`POST /v1/land/check` takes a changeset in its body, a land creates its ref.
None takes a change whole.

## Decision
`POST /v1/submit` takes a change's files, its changeset and its land in one
body, and answers with the land's result. Feature `submit`.

1. **The body** (FORMATS.md, "Submit") is the three bodies the separate
   requests take, each unchanged, behind a version byte and two lengths.
   Files travel raw, not as base64 in JSON. The land may be left out: the
   change is then stored, which is what `leep commit` does.
2. **The server runs the handlers of the separate requests**, one after the
   other, with the same principal and headers. So the checks, scopes,
   policy, protection, forwarding to the ref's leader, admission, hooks,
   notices, metrics and order of durability are theirs, and a change to one
   of them holds here too. A faster path that joined the writes would need
   its own copy of those rules, and would save flushes that batching
   already shares between agents.
3. **What is wrong with the request is refused first**, before anything is
   stored: framing, JSON, a land of another changeset, a file the
   changeset does not name (one request is one change, not a way to store
   something beside it), a ref outside the token's scope, bytes that do not
   match their hash.
4. **A refusal after that says what was stored.** It is the refusal of the
   step that gave it, status, code and headers unchanged, with
   `submitted { files, changeset, notices }` beside the error. A client
   whose changeset is stored has only the land left to send. Without
   `submitted` some of it may still be stored: the request timeout is one
   for all three requests' work and its 408 says nothing of them, and an
   upload can fail part of the way.
5. **Retries.** Files and changesets are content-addressed and the land has
   its `land_id` (ADR 0057), so the whole request can be sent again. A land
   without one is known again only while it is near the ref's head (ADR
   0021), so clients should set it. A crash leaves what a crash between
   separate requests leaves.
6. **Limits.** The body is capped at 1 MiB, and at `--max-blob-bytes` and
   `--max-json-body-bytes` if lower, as its own class (`submit`) of the body
   limits. Its share of `--max-inflight-bytes` is given back when the files
   and the changeset are stored, so a land waiting in the queue holds
   none. It counts as three writes against a token's rate, so a rate
   bounds lands a second as it did. It goes once one write is there and owes
   the rest: waiting for three at once, it would starve in a bucket other
   requests keep near empty.
7. **`stop_on_notices`** keeps the MCP pre-flight check (ADR 0096
   amendment), which decides between the create and the land: the server
   applies the same rule (`Notice::stops_land`) to the create's notices and
   answers `stopped` without landing. The flag alone decides: the server
   asks for the notices that stop, whatever the notice headers say. A stop
   stays one: a notice is said again to the changeset it stopped, a
   duplicate included, so the same request again (its answer was lost, say)
   does not land. The way on is the same request without the flag, or a land
   of the stored changeset, under the same land id, which a stop does not
   use up. A repeat whose land id has landed by then is not stopped: it is
   answered with that land; if the lookup fails it can be told `stopped`,
   which speaks for that request only. Like every notice this is best effort:
   where none can be looked up, nothing stops; a duplicate the session has
   heard of already (from its declaration, its notices, a land's answer or an
   earlier create of another changeset) does not stop a later submit; and a
   duplicate by task key is gone once the session that declared the task has
   landed other work.
8. **Clients** use it by default on a server that names the feature, for
   files of at most 256 KiB in all: `leep_commit_and_land` for the whole
   change, `leep commit` for files and changeset. Anything that keeps the
   answer from settling the change (an older server behind a balancer, a
   proxy's refusal, a 5xx, a lost connection) falls back to the separate
   requests under the same land id. No answer from something in front of
   the server says that the server did not get the request, not even a 404,
   405 or 413: nginx gives those for a request it passed on when its page for
   a failed upstream is missing, takes no POST or has a smaller limit. After
   such a 404 or 405 a client leaves the path alone for a minute, for twice as
   long each time up to an hour, and as before once the server answers there.
   Nor does the 404 of an older leep-server: in a rolling update a proxy may
   have asked a newer one first. A server that never named the feature is not
   asked at all. Nor does a gateway's answer to a land of its own request say
   that the server did not get it. A land that may have been carried out
   already is said to be so in whatever the call then answers, a refusal of
   the resent land or a new notice included, and in the answers of later calls
   under its land id until one settles it. Every 409 counts as such a land: it
   speaks for one attempt, and a server that gave up on the one coordinating
   the ref may have forwarded the land before (ADR 0056, 0059).
   `LEEP_SUBMIT=0` turns it off.

`leep land`, `leep_resolve_and_land`, merges, squash claims and signatures
keep their own requests.

## Alternatives
- *Sending the requests in parallel.* The create needs the files and the land
  needs the changeset; the server would have to hold requests waiting for
  others that may never come.
- *Asking for the missing files first, then submitting.* A round trip to save
  at most 256 KiB, which for a new change are nearly always missing.
- *JSON with base64 files.* A third more bytes, and a second decoder for
  what `blob_batch` already checks.
- *One database transaction for changeset and ref.* The changeset must be
  readable to the server that replays the land, which may be another one.

## Consequences
- Measured on one 8-CPU machine holding the agents, the server and
  PostgreSQL, separate requests and this in turn, three runs each, every
  change landed and read back. The round trip is a relay in front of the
  server's port.

  | agents | at once | round trip | separate | one request |
  |---|---|---|---|---|
  | 20,000 | 256 | none | 39.7, 42.0, 42.1 s | 38.1, 38.5, 36.8 s |
  | 4,000 | 64 | none | 7.0, 6.9, 6.8 s | 5.9, 5.9, 6.3 s |
  | 8,000 | 256 | 40 ms | 14.6, 14.7, 15.2 s | 14.4, 13.6, 12.9 s |
  | 4,000 | 64 | 40 ms | 15.6, 16.0, 15.9 s | 9.2, 9.3, 9.2 s |

  The gain is the round trips: large while agents wait for the network,
  small (server CPU per change falls from 6.9 to 5.8 ms) once the server
  is busy all the time. With a faster allocator the first row was 20 s
  both ways: then the land queue is the limit, which this does not change.
  On SQLite, 2,000 agents took 7.1 to 8.0 s and 6.7 to 7.3 s, within the
  noise.
- A change the server refuses to land has sent its files with the refusal
  still to come; the cap bounds that.
- A token with a tight write rate pays three for a commit that stores and
  does not land, where the separate requests cost two.
- A proxy that allows, refuses or routes paths must treat `/v1/submit` as it
  treats `/v1/land`, above all a balancer that sends lands to one instance
  (OPERATIONS.md, "Several servers on one ref"). A server flag to turn it off
  would add nothing: a 404 for the path at that same balancer sends clients
  back to the separate requests, and one that keeps running soon tries the
  path only once an hour. Alerts on the land route now count both.
- Additive only: nothing stored and no existing endpoint or field changed.
