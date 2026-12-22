# Fresh review, 2026-12-22

An independent review by `leep-reviewer`, who had not worked on Leep before.
Tree: `2cecbeafd1d6`; `main` moved to `d86f4391378c` during the review.
Machine: 8 cores, 8 GB, one Linux VM with server, database and clients
together. All servers were throwaway local ones; the live server was only
used for ordinary commits and lands on review refs.

**In one paragraph.** The storage and landing core is in very good shape: no
test found a lost or doubled land, and one server carried 1,500 simulated
agents. The edges a new team meets first are weaker. On today's `main` a
person cannot land on a fresh server at all (item 1), and the suite does not
notice. Sizes: S is under a day, M is days, L is weeks.

## What ran

| What | Result |
|---|---|
| `cargo build --workspace` | passes, 1m57s |
| Full suite, `cargo test --workspace`'s 150 test binaries in five parallel shards, Postgres 15 (CI uses 16) | 3,277 passed, 0 failed, 13 ignored, 11m03s |
| Doc tests, clippy `-D warnings`, fmt, the four `check-*.sh`, changelog check | pass |

Not run: Windows and macOS, S3, the git mirror against a real GitHub, GitHub
login, several servers behind a balancer, the soak, the fuzzers, the Docker
image, and histories beyond 531 commits.

## Solid

- **Landing survives crashes.** Eight `leep` agents landing while the server
  was killed with SIGKILL four times: 1,425 lands reported, 1,425 on `main`,
  0 lost, 0 doubled.
- **One server goes a long way.** `leep-swarm`, 25 s, 2 s think time, Postgres:

  | Agents | Lands/s | Land p50 / p99 | Lost or doubled | Searches shed |
  |---|---|---|---|---|
  | 500 | 38.5 | 13 / 27 ms | 0 | 0 |
  | 1,500 | 112.2 | 97 / 458 ms | 0 | 372 of 1,229 |

- **Checkouts survive bad links.** 1,500 files arrived complete with 30% of
  connections dropped.
- **Large trees.** At 60,000 files: `status` 0.4 s, a one-file commit 0.9 s,
  a land 0.8 s, blame 0.3 s, a cold checkout 8 s (on a busy machine).
- **Git import.** This repository's 531 commits in 4.0 s.
- **Backup and restore.** A live backup, a restore, `verify --full --rehash`
  and serving the copy all worked first time from the docs.
- **Error messages.** `push`, `pull`, `clone`, `add` and `HEAD` each answer
  with the Leep command to use. Conflicts explain every next step.

## Ranked findings

### 1. A person cannot land on a ref until an agent has (broken, S)
With default settings, a land sent with a `human` token is refused on every
ref where this server process has not finished a land batch: every fresh
server, and every ref again after each restart. An agent's land unblocks it.

    "main" is busy, so the land was not admitted (nothing was done); trying again in 1.5s (0.0s of 60s waited)
    ... 49 of these, then exit 3 after 59.5 s
    leep: server: land not admitted: the land queue of "main" holds 0 batches, more than 5 s of them
    (--land-queue-seconds, 18446744073709551615 batches now)

The quickstart's "Try it on your own machine" uses two human tokens, so it
stops at the first `leep land`. Cause: `crates/leep-derive/src/land.rs`, where
the person's headroom is added to a bound of `usize::MAX`, which wraps to 0
(and panics in a debug build). It came with `33f768dd7d05` on 2026-12-20.
**Do not deploy a build from `33f768dd7d05` or later without the fix**, on
`review/derive-land-bound-saturating`.

### 2. No test starts where a new user starts (missing, S to M)
3,277 tests passed with item 1 present. Run the quickstart's commands as a
test, against the release binaries, with human tokens and default flags. It
is the cheapest guard against the next item 1.

### 3. Nothing removes a secret from history (missing, L, needs a design)
A committed `.env` was deleted in the next land, and `leep cat main~1 .env`
still printed it to a read-only token. The docs and ADRs have no purge
procedure. `leep commit` also takes `.env` without a word when no ignore file
names it, and uploads it at once. Teams will ask on day one. A first step (S):
warn on well-known secret file names at commit.

### 4. Whoever can read, reads everything (missing, L)
There are write scopes (`refs`, `paths`) but no read scopes. A read-only token
opened another user's commit that had never been landed, from four digits of
its id. ADR 0130 describes this and proposes private refs; it is not built.
With one repository per server (item 5), the only wall between two teams is a
second server.

### 5. One repository per server (missing, L)
ADR 0054 is accepted and not built. The roadmap says so, but the quickstart
tells users their URL is `https://leep.sidian.dev/<repo>`. A company of a few
thousand people has many repositories.

### 6. `main` is unprotected unless the operator asks (risky, S)
On a default server, an agent's `leep undo main` took back another user's
approved land. `--protect-ref main` prevents it, but the first-run steps in
DEPLOY.md do not set it. Set it there, in the compose file and in the example
environment file; consider making it the default.

### 7. A land could be reported as failed after it landed (broken, S)
If the server rebased the land and the connection then dropped, `leep land`
exited 3 with "cannot reach". With `--json` it printed two documents, against
the contract in CLI.md. Found by restarting a server under load. An agent that
trusts the exit code does its work twice. Fixed on
`review/cli-land-working-copy-warning`.

### 8. One dropped connection failed a command (broken, S)
Lands were resent, but reads and uploads were not. With 10% of connections
dropped, 10 of 178 commands failed; with the fix, 0 of 180. Fixed on
`review/cli-retry-dropped-requests`.

### 9. The first commit of a large tree is slow (slow, M)
Each new file is one request, eight at a time. Downloads are batched
(ADR 0111); uploads are not.

| Case | `leep commit` | For comparison |
|---|---|---|
| 60,000 small files, same machine | 60.3 s | git `add` and `commit`: 4.7 s |
| 1,500 files, 50 ms round trip | 11.9 s | 2.4 s with `LEEP_UPLOAD_JOBS=64` |

Add a batched upload. Until then, raise the default of 8 towards the 32 that
downloads use (S; check `--max-concurrent-per-token` first).

### 10. Install and upgrade defaults point at a 404 (broken, S, owner's call)
`leep upgrade`, `scripts/install.sh` and `scripts/install.ps1` default to
`https://leep.sidian.dev/dl/v1/releases`, which answers 404. The working site is
`https://sidian.dev/leep/releases`, so every user must set
`LEEP_RELEASES_URL` first. The published `install.sh` is an edited copy that
is not in the repository. Also:

- Every build is `0.0.1`. The `leep` installed here has no `merge-base` or
  `apply`, which the docs use, and nothing said it was old.
- Releases have checksums but no signature (RELEASING.md lists this as later).

### 11. Smaller items

| Finding | Evidence | Size |
|---|---|---|
| Stale docs: land admission "off by default" or "4", a wrong example default, a commit called "local", a dead ADR link | Fixed on `review/docs-admission-defaults-and-commit-reach` | S |
| `leep status` prints file names raw, so a name with a line break looks like two entries; `leep diff` quotes them | `A new` / `line.txt` for one file | S |
| A file over 256 MiB can fail as "cannot reach the server" instead of naming the limit | 1 of 14 tries, on a busy machine | S |
| `leep diff nosuch` says revision not found, never that it is no path either | exit 4 | S |
| `leep sync` on a working copy that shares no history says to use `leep checkout`, though `leep land` works | first land of a second user | S |
| Test builds with CI's `line-tables-only` filled a 22 GB disk; with no debug info they need 4.8 GB | OPERATIONS.md advises no debug info on small machines; link it from CONTRIBUTING.md | S |
| Searches are the first thing shed: 30% at 1,500 agents | swarm above | M |

## What to do next

1. Land item 1's fix before any deploy, then add item 2's test.
2. Land items 7, 8 and 11's docs: small, tested, ready to read.
3. Protect `main` by default (6), and settle the release address (10).
4. Decide the secret-removal design (3): it touches gc, backups, the mirror
   and every cache, so it gets harder with each user.
5. Build batched uploads (9).
6. Order the large ones for the first design partner: repositories (5), then
   read access (4). OIDC, already on the roadmap, belongs beside them.
