# Deploying Leep

Authentication is **off unless you give the server a tokens file**, and
`leep-server` never terminates TLS. For anything beyond localhost, enable
tokens (below) and put a TLS-terminating reverse proxy in front: bearer
tokens must not cross untrusted networks in cleartext. Without a tokens file
the server refuses to listen on anything but a loopback address unless
`LEEP_INSECURE_NO_AUTH=1` (`--insecure-no-auth`) is set. The image listens on
`0.0.0.0:7070`, so the local examples below set it and publish the port on the
host's loopback only.

The repo `Dockerfile` builds `leep-server`, `leep`, `leep-git` and `leep-mcp`
into one `debian:bookworm-slim` image. The entrypoint is `leep-server`; it runs as the
non-root user `leep` (uid 10001) and keeps state under `/var/lib/leep`.
The image also carries `git` and the ssh client, so the same image can run
the git mirror with `--entrypoint leep-git` and the arguments
`mirror run ...` ([OPERATIONS.md](OPERATIONS.md#git-mirror)).

```sh
docker build -t leep:dev .
```

To tell builds of the same version apart, label the build; every binary's
`--version` and the server's `leep_build_info{source}` then show it. Both are
optional, taken verbatim, and never computed by the build itself:

```sh
docker build -t leep:dev \
  --build-arg LEEP_BUILD_SOURCE="$(leep --json log -n 1 | jq -r '.entries[0].id')" \
  --build-arg LEEP_BUILD_DATE="$(date -u +%F)" .
docker run --rm leep:dev --version   # leep-server 0.0.1 (source f47f7c6806b9, built 2026-12-12)
```

Outside Docker, set the same variables for `cargo build`. A build you deploy
or hand to someone else is labelled with the checkout's own base, after
checking that the checkout holds nothing uncommitted, and is built in a
target directory of its own:

```sh
leep --json status | jq -e '.changes == [] and .merging == null and .picking == null'
# false: not clean, see below; build only after it prints true
src=$(leep --json status | jq -er .base)   # if this fails, stop: $src is then "null"
export CARGO_TARGET_DIR=$(mktemp -d)
LEEP_BUILD_SOURCE="$src" \
  cargo build --release --locked -p leep-server -p leep-cli -p leep-git -p leep-mcp
"$CARGO_TARGET_DIR/release/leep-server" --version   # leep-server 0.0.1 (source <the base>)
```

The binaries are in `$CARGO_TARGET_DIR/release`. Run the lines in one
shell, so that the later steps can find them there.

The label is the id of the changeset the checkout is based on, so it says
nothing about files changed on disk: a checkout that is not clean gives a
binary that the label misnames. Commit the changes, or put the files back
(`leep restore PATH...`, and `--force` for new files), and finish the merge
or pick in progress, then check again. Do not label such a build with the base
id. Take the id from the checkout you build. Neither `main` nor the id you
meant to check out will do, because the checkout may stand elsewhere.
Two checkouts that share one target directory share build output, which
cargo reuses by file times, so a build can carry output, and a label, made
for the other checkout. For a build you deploy or label, use one target
directory per checkout, or a new one per build as above. A shared directory
is fine for everyday builds and tests.

A `leep` or
`leep-server` built in a Leep checkout without `LEEP_BUILD_SOURCE` names the
checkout's base changeset instead in `--version`:
`leep 0.0.1 (checkout f47f7c6806b9)`,
`leep-server 0.0.1 (checkout f47f7c6806b9)`. Whether a build has
that label is settled when the build script first runs in a target
directory, not at each build: a target directory that first built the
sources without a `.leep` (an unpacked archive, another checkout) goes on
giving no label. Such a server's `leep_build_info`
still shows `source="unknown"`: a checkout is no source label. Nor does it say
whether the checkout had uncommitted changes, so label what you distribute.
`leep merge-base f47f7c6806b9 REV` tells whether the build holds changeset REV
(it prints REV's id when it does).

## Single container (SQLite + files)

```sh
docker run -d --name leep -p 127.0.0.1:7070:7070 \
  -e LEEP_INSECURE_NO_AUTH=1 -e LEEP_PROTECT_REFS=main -v leep-data:/var/lib/leep leep:dev
curl -s localhost:7070/v1/health      # "ok": the process is up
curl -s localhost:7070/v1/ready       # {"status":"ready","features":[...]}: it can reach its stores
docker exec leep leep-server index-reviews         # once, on a new store ("Subcommands and a first client")
docker exec leep leep-server index-squash-holds    # once
```

Drive it with the CLI from the host or from the same image:

```sh
export LEEP_SERVER=http://127.0.0.1:7070
leep init && leep log
docker run --rm --network host -e LEEP_SERVER --entrypoint leep leep:dev log
```

## Compose stack (Postgres + blob volume)

`deploy/docker-compose.yml` runs Postgres 16 for metadata and `leep-server`
with blobs on a named volume, published on `127.0.0.1:7070` only, and
protects `main` ([Protected refs](#protected-refs)).

```sh
docker compose -f deploy/docker-compose.yml up -d --build
docker compose -f deploy/docker-compose.yml exec leep-server leep-server index-reviews       # once
docker compose -f deploy/docker-compose.yml exec leep-server leep-server index-squash-holds  # once
docker compose -f deploy/docker-compose.yml down       # keep data
docker compose -f deploy/docker-compose.yml down -v    # delete data
```

Both services have `restart: unless-stopped`: after a reboot of the host or
a restart of Docker they come back, the server trying again until Postgres
answers. One you stopped yourself stays stopped.

The database password in that file is a dev-only placeholder. Change it, and
move it out of the file (for example into an `.env` file or your secret
manager), before any shared use.

### Blobs in S3 or an S3-compatible store

To keep blobs in object storage instead of the volume, override `LEEP_BLOBS`
and the standard AWS credential variables on `leep-server`, for example in a
`docker-compose.override.yml`:

```yaml
services:
  leep-server:
    environment:
      LEEP_BLOBS: s3://my-bucket?region=eu-west-1
      # S3-compatible stores (Ceph RGW, Garage, SeaweedFS, ...):
      # LEEP_BLOBS: s3://leep?endpoint=http://s3.internal:9000&region=us-east-1&allow_http=true
      AWS_ACCESS_KEY_ID: ...
      AWS_SECRET_ACCESS_KEY: ...
```

The bucket must already exist. The stack does not bundle an object store,
so it depends only on the `postgres` image.

The image has no `curl`, so it declares no `HEALTHCHECK`, and the compose
file has no healthcheck for `leep-server`. Probe it from outside instead
(see [Probes](#probes)).

## Without Docker (binaries, Postgres, filesystem blobs)

Build only the shipped binaries, as the `Dockerfile` does (a plain `cargo
build --release` also builds the soak, benchmark and test tools a server does
not need), then put them on the `PATH`:

```sh
cargo build --release --locked -p leep-server -p leep-cli -p leep-git -p leep-mcp
sudo install -m 0755 target/release/leep-server target/release/leep \
  target/release/leep-git target/release/leep-mcp /usr/local/bin/
```

For a labelled build, build as the top of this page says, then, in the same
shell, install from `$CARGO_TARGET_DIR/release` instead of `target/release`.

Create a database and a role (Postgres 14 or newer, tested on 16; the server
creates its tables on first start), and issue tokens before the first start so
the server never runs open:

```sh
sudo -u postgres psql -c "CREATE USER leep PASSWORD 'change-me'" -c "CREATE DATABASE leep OWNER leep"

umask 077
leep-server gen-token --name alice --role write --kind human --author "Alice <alice@example.com>" > alice.out
leep-server gen-token --name bob --role write --kind human --author "Bob <bob@example.com>" > bob.out
leep-server gen-token --name agent-1 --role write --no-review --expires-in 30d > agent-1.out
echo "{\"tokens\":[$(sed -n 's/^entry: //p' alice.out),$(sed -n 's/^entry: //p' bob.out),$(sed -n 's/^entry: //p' agent-1.out)]}" > tokens.json
```

Each `.out` file holds the token on its `token:` line; hand it to its user and
delete the file. `--kind human` marks a token a person holds: their notes
are trusted as a person's, and their lands get the headroom kept for people
when agents fill a ref's queue ([Authentication](#authentication)).

Issue at least two people's tokens before you turn on review ([Review and
owners](#review-and-owners)): nobody may approve their own change, nor one
made by an agent they started, and agent tokens made with `--no-review`
cannot review at all.

The server's defaults differ from the image's: it listens on
`127.0.0.1:7070` and, without `LEEP_META`/`LEEP_BLOBS`, keeps SQLite and blobs
in `./leep-data` relative to the directory it starts in, so give it explicit
stores.

### Under systemd

[`deploy/systemd/leep-server.service`](../deploy/systemd/leep-server.service)
runs `/usr/local/bin/leep-server` as a dedicated `leep` user with its state in
`/var/lib/leep`, read-only access to the rest of the system, and restart on
failure. It reads its settings from `/etc/leep/leep-server.env`; start from
[`deploy/leep-server.env.example`](../deploy/leep-server.env.example), which
lists every `LEEP_` variable the server reads with its default, and set at
least `LEEP_META` (the password above), `LEEP_BLOBS` and `LEEP_TOKENS_FILE`:

```sh
sudo useradd --system --home-dir /var/lib/leep --shell /usr/sbin/nologin leep
sudo install -d -m 0750 -o root -g leep /etc/leep
sudo install -m 0640 -o root -g leep tokens.json /etc/leep/tokens.json && rm tokens.json
sudo install -m 0640 -o root -g leep deploy/leep-server.env.example /etc/leep/leep-server.env
sudoedit /etc/leep/leep-server.env                    # LEEP_META's password, stores, listen address
sudo install -m 0644 deploy/systemd/leep-server.service /etc/systemd/system/
sudo systemd-analyze verify /etc/systemd/system/leep-server.service
sudo systemctl daemon-reload
sudo systemctl enable --now leep-server
curl -s localhost:7070/v1/ready                       # {"status":"ready",...}
journalctl -u leep-server -f                          # logs (plain text, no colour codes)
```

`systemctl reload leep-server` sends SIGHUP, which re-reads the tokens, signing
keys and review policy files ([Reloading config](#reloading-config));
everything in the environment file is read only at start, so change it and
`systemctl restart leep-server`. The unit lets the server write only
`/var/lib/leep`: if `LEEP_BLOBS` names a directory elsewhere, add it to
`ReadWritePaths=` with `systemctl edit leep-server`. A stop waits for requests
in flight, up to `--request-timeout` (5 minutes by default); the unit's
`TimeoutStopSec` allows that.

### By hand

To try it in a shell instead, as an account that can write `/var/lib/leep`
and read `/etc/leep/tokens.json`:

```sh
export LEEP_META=postgres://leep:change-me@127.0.0.1:5432/leep
export LEEP_BLOBS=file:///var/lib/leep/blobs
export LEEP_TOKENS_FILE=/etc/leep/tokens.json
export LEEP_PROTECT_REFS=main                  # main only moves forward (Protected refs below)
export LEEP_METRICS_LISTEN=127.0.0.1:9187     # optional, see Monitoring below
leep-server &                                  # listens on 127.0.0.1:7070
curl -s localhost:7070/v1/ready                # {"status":"ready",...}
```

Postgres needs memory in proportion to history: about 2.4 KB per changeset,
about 4.2 KB once the indexes are warm, and blames and logs over a long
history slow sharply once the database no longer fits in memory. See
[OPERATIONS.md](OPERATIONS.md#sizing-postgres-memory) before a deep history
goes live.

### Subcommands and a first client

Every `leep-server` subcommand (`backup`, `restore`, `migrate`, `gc`, ...)
and `leep-git import` read the same `LEEP_META` and `LEEP_BLOBS`, so run them
with the server's environment file, as the server's user. Without the file they
stop with `LEEP_META and LEEP_BLOBS are not set`; run as root, they can leave files in the blob
store that the server cannot write. This small wrapper loads the file, and the
cron examples in these docs use it:

```sh
sudo tee /usr/local/bin/leep-env >/dev/null <<'EOF'
#!/bin/sh
# leep-env COMMAND [ARG...]: run COMMAND with leep-server's settings.
set -a
. "${LEEP_ENV_FILE:-/etc/leep/leep-server.env}" || exit 2
set +a
exec "$@"
EOF
sudo chmod 0755 /usr/local/bin/leep-env
sudo -u leep leep-env leep-server migrate --status
sudo -u leep leep-env leep-server index-reviews       # once; lands read only the reviews that exist
sudo -u leep leep-env leep-server index-squash-holds  # once; merges count what a squash holds
```

Both are instant on a new store. Without `index-squash-holds`, a merge
after a `land --squash` does not see that the squash holds the branch, and
says so (`note: this server's merges do not count what squashes hold yet`).
What they do to older servers is under [Upgrades](#upgrades).

From a client:

```sh
export LEEP_SERVER=http://127.0.0.1:7070 LEEP_TOKEN=<alice's token>
mkdir app && cd app && leep init
echo hello > README.md && leep commit -m "first commit" && leep land && leep log
```

## Importing from git

`leep-git import` copies a git repository's history into the stores directly
(no server or token involved), so run it as the operator, with the server's
`LEEP_META` and `LEEP_BLOBS`; the server may keep running.

```sh
leep-git import --git-dir /path/to/repo --rev main --set-ref main
```

`--git-dir` is a work tree, a `.git` directory or a bare repository; `--rev`
defaults to `HEAD`. Without `--set-ref` the changesets are stored but no ref
points at them. `--set-ref` only fast-forwards, so import into a fresh
repository (before anyone lands on `main`) or into a new ref name; a ref that
already holds other history is refused (`refusing non-fast-forward`). Run it
again after new git commits: commits already imported are skipped. Policies
(`--protect-ref`, signatures, review) do not apply to it.

Changesets are stored in batches of 512 commits (ADR 0123): one
transaction and about one pack of tree nodes per batch. `--batch-commits N`
changes the size; larger batches hold more tree nodes in memory. An import
that stops keeps every batch it stored, so running it again carries on.

Leep does not store git submodules. An import drops every gitlink (a
submodule's entry in a tree) and keeps the rest of the commit; it counts
them on stdout (`N submodules skipped`, one per commit that added or moved
one) and lists their distinct paths on stderr, up to 1,000 and then
`and N more`. Those paths are missing from the Leep snapshots, and an
export (`leep-git export`, the git mirror) will not contain them, so the
commits that had them do not come out the same; vendor the code or fetch
it in your build instead.

File modes can change ids too. Leep records a file as regular, executable or
a symlink, so the group-writable mode `100664` that early git versions wrote
comes back as `100644`. The files are the same, but such a tree, every
commit that holds it and every later commit get other git ids in an export.
Old repositories have some: in git's own history up to v1.7.0, 98 trees.
`git fsck` lists them as `badFilemode`; `git ls-tree` does not, because it
shows them as `100644`.

The import takes the whole ancestry of `--rev`; it has no option to take
part of it, and it refuses a shallow clone (`git clone --depth`), whose
history is incomplete. To start Leep's history at a later commit, cut the
git history into a new repository first, and import that:

```sh
cd /path/to/repo
git replace --graft <first-commit-to-keep>      # it becomes a root commit
git init -b main /path/to/cut
git fast-export main | git -C /path/to/cut fast-import
leep-git import --git-dir /path/to/cut --rev main --set-ref main
git replace -d <first-commit-to-keep>           # the original is unchanged
```

The commit you keep first holds its whole tree, so nothing at the head is
lost; the commits before it are. A merge whose other parent reaches
further back brings that line in too: graft each such parent as well.
The cut repository's commits have other git ids than the original's.

Right after an import, expect the blob store to be several times the size
of the git repository. The import writes whole packs; the automatic delta
repack (OPERATIONS.md, "Automatic delta repack") compresses them. It runs
inside `leep-server`, in the background, in batches a check interval
apart, and the packs it replaced are deleted only a fence later
(`--background-repack-fence`). So nothing shrinks until a server runs on
that store; with one running, the store comes down to its settled size
over some minutes after the import ends, without anyone doing anything.
Leave room for the import's full size, and expect a disk alert in that
window.

For a long history, see
[OPERATIONS.md](OPERATIONS.md#indexing-a-large-history); to keep a git remote
in step continuously, use the [git mirror](OPERATIONS.md#git-mirror).

## Probes

Two endpoints, both public (no token, never rate-limited, whatever the tokens
file says):

| Endpoint | Question | Checks | Answer |
|---|---|---|---|
| `GET /v1/health` | Is the process alive? (liveness) | nothing but that HTTP is served | 200 `"ok"` |
| `GET /v1/ready` | Can it serve right now? (readiness) | reads one ref from the metadata store and asks the blob store about one fixed hash, concurrently, each under `--ready-timeout` (default 2 s) | 200 `{"status":"ready","features":[...]}`, or 503 `{"status":"not ready","failed":[{"store":"meta","reason":"unavailable"}],"features":[...]}` (`features`: optional behaviours clients may check for, ADR 0057) |

`store` is `meta` or `blobs` (on the metrics port also `server`, below); `reason` is `unavailable`, `loading` (the blob
store's pack index is still loading after a start; no probe is made until it
ends, [OPERATIONS.md](OPERATIONS.md#readiness-while-a-pack-index-loads)) or
`timed out after 2000ms`, never the driver's message (it can carry a host name; the server logs
it as `readiness check failed`). Restart on liveness, and take a server out of
rotation on readiness. Do not use `/v1/ready` as a liveness probe: when a
shared database blips, every server would be restarted at once for no gain.
A check does two small store reads, and its answer is reused for one second,
so however many callers probe the public endpoint a server checks its stores
at most once a second; an outage or a recovery shows up to a second late. The checks are counted in
`leep_ready_checks_total{store,result}`, and the
[LeepNotReady](RUNBOOKS.md#leepnotready) alert fires on failures.

The `--metrics-listen` port answers both paths as well. On the main port they
wait with everyone else while every connection slot is in use
([Connections](OPERATIONS.md#connections)), and an orchestrator may then
restart a server that is busy, not broken: where thousands of agents can
arrive at once, probe the metrics port, bound to an address the prober
reaches and kept off Services and ingress, since its metrics need no token.
From the start of a shutdown until the process ends, `/v1/ready` there answers
503 with `{"store":"server","reason":"shutting down"}` in `failed`. It says so
first: the main port still takes connections, and says ready there, until the
server has ended its event reads and given up its leases, and stops taking
them shortly after.

`--max-connections`, `--header-read-timeout`, `--idle-timeout` and
`--body-idle-timeout` do not apply to the metrics port. It has the built-in
defaults, whatever the flags say: 10,000 connections of its own, 30 s, 2 min
and 60 s.

Kubernetes:

```yaml
livenessProbe:
  httpGet: {path: /v1/health, port: 7070}
  periodSeconds: 10
  failureThreshold: 3
readinessProbe:
  httpGet: {path: /v1/ready, port: 7070}
  periodSeconds: 5
  timeoutSeconds: 3        # above --ready-timeout, so the 503 body arrives
  failureThreshold: 2
startupProbe:              # optional: allow a slow first migration
  httpGet: {path: /v1/ready, port: 7070}
  periodSeconds: 5
  failureThreshold: 60
```

Docker or compose: the image has no `curl` or `wget`, so a `healthcheck:` needs
a command that exists in it or one you add (for example `curl -fsS
http://127.0.0.1:7070/v1/ready` after installing curl in a derived image).
Without one, probe from the host, a sidecar or your load balancer.

## Authentication

Generate tokens with the server binary and mount a tokens file holding only
their digests (see ADR 0007):

```sh
docker run --rm --entrypoint leep-server leep:dev gen-token --name ci --role write
# token: <shown once>          entry: {"name":"ci","role":"write","hash":"blake3:..."}
echo '{"tokens":[<entries, comma separated>]}' > tokens.json
docker run -d -p 127.0.0.1:7070:7070 -v leep-data:/var/lib/leep \
  -v "$PWD/tokens.json:/etc/leep/tokens.json:ro" \
  -e LEEP_TOKENS_FILE=/etc/leep/tokens.json -e LEEP_PROTECT_REFS=main leep:dev
```

In compose, add the same volume and `LEEP_TOKENS_FILE` to `leep-server`.
An entry may carry `"expires": "2027-01-31T00:00:00Z"` (an RFC 3339 time with
an offset; `gen-token --expires-in 30d` writes one), after which the token gets
401 with code `token_expired` (`token expired at ...`). Give agent tokens an expiry so a forgotten one ends
by itself, and rotate the ones still needed before then: the
`LeepTokensExpiringSoon` alert fires 7 days ahead
([OPERATIONS.md](OPERATIONS.md#metrics)). Changing `expires` takes effect on
SIGHUP like any other edit; a request admitted before the time passes finishes.
An entry may also carry `"author": "Name <email>"` (or `gen-token --author`).
When a client names no author itself (no `--author`, `LEEP_AUTHOR`,
`leep config author`, git `user.name` or login name, as in most containers;
see [CLI.md](CLI.md#author-of-new-changesets)), `leep` stamps that on its changesets, falling
back to the token's `name`. It is a default, not enforcement: a client that
sets `LEEP_AUTHOR` still wins.

An entry may also say who holds it: `"kind": "human"` for a person's
token (`gen-token --kind human`), `"kind": "agent"` or nothing for an
agent's. Notes written with a human token are trusted as a person's, and
only a person's token will be able to endorse a note (ADR 0098). No
request can claim the kind; mark only tokens people hold. Upgrade every
server before a tokens file uses `kind`: older servers refuse fields they
do not know ([OPERATIONS.md](OPERATIONS.md#upgrading)).

**Give every agent its own token**, named for the agent (`gen-token --name
agent-7 --role write --no-review --author "agent-7 <...>"`), rather than one
token shared by a fleet. The token's name is the only identity the server
can vouch for: it is the actor in the ref log, the requester and reviewer of
review requests, and, since ADR 0086, the creator recorded with every
changeset the token stores (`Created-by:` in `leep show`, `created_by` in
the API). Agents usually share an author string (the tool's own), so with
one shared token a reviewer cannot tell their changes apart. Set `author`
on each entry too, so agents that name no author stamp a distinct one.
Clients pass the token with `LEEP_TOKEN`, `leep --token` or
`leep init --token`. `GET /v1/health` and `GET /v1/ready` stay public for probes. The file is
re-read on SIGHUP, so tokens can be rotated and revoked without a restart
([Reloading config](#reloading-config)).

### Delegated agent identities

An orchestrator that starts many agents should not share its token with
them. Give it `"spawn": true` instead (role `write`; ADR 0112), and,
usually, a scope:

```json
{ "name": "orch", "role": "write", "hash": "blake3:...", "spawn": true,
  "expires": "2027-01-31T00:00:00Z",
  "refs": ["review/*"], "paths": ["crates", "docs"] }
```

It then makes one identity per worker with `POST /v1/agents`
(`{"name": "w17", "ttl": 7200, "paths": ["crates/leep-cli"]}`), which
returns the token of `orch/w17` once: a signed `leep1.` token (ADR 0119)
whose claims carry its grants, so the tokens file needs a `signed` section
with the signing key on the server that spawns, and the public key on every
server that should accept it. Workers authenticate with it like any token,
on every such server; nothing is written anywhere and nothing is reloaded. A
child never gets more than its parent: same or narrower role, ref patterns
(`refs`, exact names or a prefix ending in `*`) and path scopes (`paths`),
only checks the parent may post, review or spawn only if the parent may,
and an expiry no later than the parent's (default one hour). A request for
more is refused with the rule it broke. `GET /v1/whoami` shows `lineage`,
`grants` and `expires`. Nothing is stored, so `GET /v1/agents` and `DELETE
/v1/agents/{name}` answer 410: revoke by listing the name (it revokes
everything under it) or `jti:<id>` in `signed.revoked` and reloading.

What operators should know:

- The identities live in their tokens only (ADR 0119): every server with
  the public key accepts them, and a revocation in `signed.revoked` takes
  effect on each server when it reloads its tokens file. An entry no token
  can have, such as a `jti:` id with capitals or a stray space, is a warning
  in the log and counts in `leep_revocations_unmatchable`. A token id without
  its `jti:` is a warning too, unless the tokens file has that name, but is
  not counted, since an agent may really be called that. Any other
  well-formed name that nobody has is not reported: servers store no names.
  Copy it from `leep whoami` or the `agent.spawned` event.
- `jti:<id>` revokes one token and every token below it. A name revokes every
  token of that name and below. Upgrade every server that issues or verifies
  tokens before relying on an id to reach children, and list the name until
  then: a server from before this version issues children that do not record
  what is above them (they stay reachable by name only until they expire, a
  day by default, 30 at most), and when it verifies a token it ignores the
  record.
- For review verdicts already stored, the server holds one token for each
  name: of those the name has reviewed with, the one that expires last. An id
  ends the name's verdicts only when it is that token's, or the id of one
  above it. To be sure of ending a name's verdicts, list the name. Do so too
  while any server that stores or judges reviews is older than this version:
  it neither records nor reads what is above a token.
- Keep the signing key (`signing_key_file`) readable by the server's account
  only: `chmod 600`, or 640 for a mounted secret. The server warns at start
  and on reload when the file's permissions let other accounts read or write
  it. It does not look at the directory: whoever can write there can replace
  the file, so keep that to the server's account too.
- Removing the root entry from the tokens file, letting it expire, or
  taking away its `spawn` ends every identity below it on the next request
  (401 `token_revoked`); narrowing its `refs` or `paths` narrows them all.
- `refs` and `paths` on any entry, delegated or not, are enforced at land,
  ref moves and checks posts (403 `out_of_scope`). A path scope applies to
  changesets any identity under the same root created, and to merges among
  them, which must be clean outside the scope (ADR 0126). It does not apply
  to work of another root, or to what the target ref already holds. Unless a
  land policy applies to the target, it does not apply to what the default
  ref holds either.
- Give a release ref a land policy (`--protect-ref`) if a path scope is meant
  to hold on it: without one, what the default ref holds may be landed there.
- A child with `"review": true` (only if its parent may review) is a
  reviewer while it lives, provided its root entry may write, review and
  spawn. Tokens-file names may not contain `/`.
- Spawns are `agent.spawned` events on the repository asked. A name may
  be issued again; each token has its own `jti`.
- A tokens-file entry delegates only with `"spawn": true`, through either
  `POST /v1/agents` or `POST /v1/auth/agent`.
- Upgrade every server before a tokens file uses `spawn`, `refs` or
  `paths`: older servers refuse fields they do not know.

**Without a tokens file** the server serves only requests that look local:
their host (the `Host` header, or the HTTP/2 authority) must be `localhost`
or an IP address, and they must carry no `Origin` header; anything else is
403 `forbidden`. Leep's own clients pass both checks; a web page in a
browser does not. When other containers reach the server by a service name
(`http://leep-server:7070`), list that name with `--allow-host leep-server`
(`LEEP_ALLOW_HOSTS`); behind a proxy that authenticates, have the proxy
send the upstream's address as the host or list the public name. The
probes are exempt. With a tokens file neither check applies.

Every request body declares its type: `Content-Type: application/json` on
`POST`, `application/octet-stream` on blob uploads (`PUT`); another type is
415. A request without `Content-Type` is accepted only with an
`Authorization` header, so `leep` builds from before this check, which sent
blob uploads without one, keep working against a server with tokens; against
a server without tokens, upgrade them.

## Login with GitHub

People can log in with `leep auth login` instead of a token you hand out
(ADR 0117). Create a GitHub OAuth app with device flow enabled, make a key
with `leep-server gen-signing-key signing.key`, and add a `signed` section to
the tokens file:

```json
{ "signed": {
    "keys": { "k1": "<the public key it printed>" },
    "key_id": "k1", "signing_key_file": "signing.key",
    "github": { "client_id": "<your app's client id>", "org": "your-org" } } }
```

Who may log in: members of `org`, people with write access to `repo`
(`owner/name`), or the logins in `users`. Any one of these is enough.

- **Only your own app's tokens are accepted.** GitHub names the app a token
  was issued to in the `X-OAuth-Client-Id` header of its answers, and the
  server refuses a login when that is missing or is not `client_id`. So a
  personal access token cannot be exchanged. What is
  known of the header is one observation, on 2026-12-17, on the answer to
  `GET /user` for a token of one OAuth app, the GitHub CLI's; no token of
  Leep's own app, personal token or GitHub App's token was tried. So the real
  test is yours: after upgrading to a server with this check, log in once
  through your own app before relying on it. People with a Leep token are not
  affected.
- **Servers that share a signing key accept each other's logins.** A person
  admitted by one of them can use them all, so the most open `github` rule
  among them is the rule for all. Give a server its own key if it must admit
  fewer people.

## Request limits

Optional, and off unless set (ADR 0020). One runaway agent should not starve
the others, so the server can limit each token's request rate, requests in
flight and body size. Server-wide defaults apply to every token:

```sh
docker run -d -p 127.0.0.1:7070:7070 -v leep-data:/var/lib/leep \
  -v "$PWD/tokens.json:/etc/leep/tokens.json:ro" \
  -e LEEP_TOKENS_FILE=/etc/leep/tokens.json -e LEEP_PROTECT_REFS=main \
  -e LEEP_RATE_LIMIT=20 -e LEEP_RATE_BURST=40 \
  -e LEEP_MAX_CONCURRENT_PER_TOKEN=8 \
  -e LEEP_READ_MAX_BODY_BYTES=1048576 leep:dev
```

and any entry in the tokens file can override them, or opt out with
`"unlimited"`:

```json
{ "tokens": [
  { "name": "agent-7", "role": "write", "hash": "blake3:...", "rate": 5, "burst": 10 },
  { "name": "lander",  "role": "write", "hash": "blake3:...", "rate": "unlimited", "concurrency": 32 },
  { "name": "viewer",  "role": "read",  "hash": "blake3:...", "max_body": 4096 }
] }
```

| Setting | Flag / variable | Token field | Meaning |
|---|---|---|---|
| Rate | `--rate-limit` / `LEEP_RATE_LIMIT` | `rate` | Requests per second, as a decimal (`0.5` is one per two seconds). Reads and writes have separate buckets with these parameters. |
| Burst | `--rate-burst` / `LEEP_RATE_BURST` | `burst` | Requests allowed at once; default is the rate rounded up. Needs a rate. |
| Concurrency | `--max-concurrent-per-token` / `LEEP_MAX_CONCURRENT_PER_TOKEN` | `concurrency` | Requests in flight, reads and writes together. More are refused, not queued. |
| Body size | `--read-max-body-bytes` / `LEEP_READ_MAX_BODY_BYTES` (read tokens only; default 1 MiB) | `max_body` | Largest request body in bytes. `--max-body-bytes` still caps everyone. |

Signed tokens (GitHub logins, and the agents `leep agent spawn` makes) have no
entry of their own, so each one gets the server-wide defaults, in a budget of
its own: it does not share its parent's, and an entry's overrides do not pass
to the agents it spawns.

All agents below one root (a tokens-file entry or a GitHub login) also share a
second budget, so that a root cannot get around the limits by making more of
them: `--agents-limit-factor` / `LEEP_AGENTS_LIMIT_FACTOR` times the rate,
burst and concurrency above, 10 by default. With the example's 20 a second,
burst 40 and 8 at once, that is 200, 400 and 80. A request must fit both
budgets; the root's own requests do not count for the
shared one. `"agents_limit_factor": 30`
on an entry with `"spawn": true` sets it for that root, and `"unlimited"` lifts it. Upgrade every
server before a tokens file uses the field: older ones refuse it.

A token that sets `rate` but not `burst` uses `--rate-burst` if given, else its
rate rounded up. Bad values (zero, negative, a burst without a rate, a read body
limit without a tokens file) stop the server at startup with a message naming
the token or flag, and make a reload fail. Per-token fields reload on SIGHUP; the
flags need a restart. A request over the rate or concurrency limit gets `429` with
`Retry-After`; a body over the size limit gets `413`; both have a JSON error
body. `GET /v1/health` and `GET /v1/ready` are never limited. The `leep` CLI retries a throttled
`GET` a few times and then prints the server's message. Tuning and metrics are
in [OPERATIONS.md](OPERATIONS.md#request-limits).

### Login limits

Logging in with GitHub (`POST /v1/auth/github`, ADR 0117) needs no token, so
it has limits of its own, always on, for the whole server. Set them in the
tokens file, under `signed.github`; they reload with it:

| Field | Default | Meaning |
|---|---|---|
| `logins_per_minute` | 60 | Logins from all clients together, and how many may come at once after a quiet minute. |
| `logins_at_once` | 32 | Logins in progress together. |
| `client_address_header` | none | The header in which your proxy gives the client's address, such as `X-Forwarded-For`. Its last address is used. Name one only if every request passes a proxy that sets it; otherwise clients can write it themselves. |
| `logins_per_minute_per_address` | 20 | Logins from one address (for IPv6, from one /64). Needs `client_address_header`. People behind one office address share it. |

A login over a limit gets `429` with `Retry-After`. An attempt counts before
GitHub has said whether its token is good, so failed ones count too. Without
`client_address_header`, one client that sends enough of them keeps everyone
else's logins at `429` for as long as it goes on; tokens already issued keep
working. With the header set, such a client is held to its own address's
limit, so set it on a server that strangers can reach, or limit this endpoint
by address at the proxy.

A person logs in about once
a month (`human_ttl_days`), and agents do not use this endpoint. Servers from
before these fields refuse a tokens file that has them, so upgrade first.

### Body limits

These are always on, tokens file or not:

| Flag / variable | Default | Meaning |
|---|---|---|
| `--max-blob-bytes` / `LEEP_MAX_BLOB_BYTES` | 256 MiB | Largest blob upload (`PUT /v1/blobs/{hash}`): the largest file a commit can contain. |
| `--max-json-body-bytes` / `LEEP_MAX_JSON_BODY_BYTES` | 32 MiB | Largest body of every other request. The largest is a changeset: about 150 bytes per changed path, so some 200,000 paths. |
| `--max-inflight-bytes` / `LEEP_MAX_INFLIGHT_BYTES` | 1 GiB | Body bytes all requests in flight may hold together; a request that would go over gets `503` with `Retry-After: 1`. With a tokens file, one token may hold at most a quarter of it (or one largest request, if that is more, so below four times the largest cap a token's share grows, up to the whole budget); beyond that it gets `429`. |
| `--max-body-bytes` / `LEEP_MAX_BODY_BYTES` | 512 MiB | Ceiling on every body; the caps above apply first. |

A body over its cap gets `413` with a JSON error naming the flag; `leep` prints
it with a hint and does not retry. A request refused with `503` for a spent
budget, or with `429` for a token's share of it, is sent again by `leep` after
the `Retry-After`, for up to 5 minutes per request. That costs little when the
server sees the head of a request first, so let a proxy in front pass bodies on
as they come: nginx takes each body whole before it asks the server unless
`proxy_request_buffering off` is set, and then every refused try costs the
whole file. Cloudflare does so only with its Request Body Buffering set to
Full, by its documentation.

**Upgrading from a version without these limits:** blob uploads used to be
capped only by `--max-body-bytes` (512 MiB), so a file between 256 MiB and 512 MiB that committed before is now refused, by
`leep commit` and by the git mirror importing a push. Raise `--max-blob-bytes`
(and `--max-inflight-bytes`, which must be at least as large) if your
repositories hold such files. Bodies are held in memory while they are hashed
and stored, so size the budget with the container: memory use is about
`--cache-bytes` plus `--derive-cache-bytes` plus 1.35 times
`--batch-frame-cache-bytes` plus `--max-inflight-bytes` plus a few hundred MB. `leep-git import` writes the stores directly and is not
limited. Tuning and the alert are in
[OPERATIONS.md](OPERATIONS.md#body-limits-and-the-in-flight-budget).

### Expensive read limits

Also always on, and the same for every token (ADR 0060, ADR 0074):

| Flag / variable | Default | Meaning |
|---|---|---|
| `--read-concurrency CLASS=N\|off` / `LEEP_READ_CONCURRENCY` | `search` = half the cores, at least 1; `blame` = the cores, at least 2; `log_filtered` = twice `blame` | Searches, blames and filtered logs (a log with a path, author or extra filter, and last-change) this server runs at once, per class; one more is refused with `503`, `Retry-After` and `Leep-Refused: read-class`. Repeatable, or comma-separated in the variable, e.g. `search=1,blame=off`. Other classes (`land_check`, `diff_large`) take only `off`. |
| `--search-pool-permits N\|off` / `LEEP_SEARCH_POOL_PERMITS` | a quarter of `--meta-pool-size`, at least 1 | Directory opens of all searches reading the metadata store at once (two connections each), so searches leave at least half the pool to lands and ref reads. |

`leep` retries a refused search, blame or log a few times with jitter; a load balancer must
not count a `503` carrying `Leep-Refused` against the backend. Tuning, the
metrics and the alert are in
[OPERATIONS.md](OPERATIONS.md#expensive-read-limits).

### Land admission

On by default, at 15 seconds (ADR 0060, section 2; ADR 0068, ADR 0156):

| Flag / variable | Default | Meaning |
|---|---|---|
| `--land-queue-seconds D\|off` / `LEEP_LAND_QUEUE_SECONDS` | `15s` | How long a land may wait in its ref's queue (ADR 0068): the batches that fit in `D` at the ref's moving batch time, at least 2; a land past it is refused with `503`, `Retry-After` and `Leep-Refused: admission` before any work, and `leep land` sends it again. About half of the shortest land timeout among the clients (`leep` waits 300 s). Set `off` while clients older than #143 remain, since they do not resend a refused land. |
| `--land-queue-batches N\|off` / `LEEP_LAND_QUEUE_BATCHES` | unset | The same bound in batches (of up to `--land-max-batch` lands), instead of `--land-queue-seconds`; giving both is an error. Before ADR 0068 this was the bound, `4` by default. `N` full batches should take about half the clients' land timeout. `N = 1` is for tests only, since it collapses each batch to about one land. |
| `--land-max-batch N` / `LEEP_LAND_MAX_BATCH` | `64` | Lands one batch takes. |
| `--land-packs on\|off`, `--background-repack on\|off` and their tuning flags | `on` | Land batches write their new objects as one pack, merged in the background (ADR 0068); see OPERATIONS.md, "Packs written by land batches". |

Choosing `N`, the metrics and the alert are in
[OPERATIONS.md](OPERATIONS.md#land-admission).

Without a tokens file the rate and concurrency defaults apply per client IP
address (IPv6 per /64). Behind a reverse proxy every request arrives from the
proxy's address, so those limits become one bucket shared by everybody; use
tokens when you need fairness between agents, and keep the proxy's own limits
as the first line against anonymous floods. Limit state is per server process,
so with N servers behind a balancer a token can use up to N times its rate.

## Protected refs

Protect the refs everyone builds on, such as `main`, even when you require
neither signatures nor review. The compose file,
`deploy/leep-server.env.example` and the server examples on this page
protect `main`: with `LEEP_PROTECT_REFS`, or, in the signature and review
examples, through the policy that covers it. The server's own default
protects nothing, so a server started without them leaves `main` open to
`leep undo main` and to deletion by any write token:

```sh
docker run -d -p 127.0.0.1:7070:7070 -v leep-data:/var/lib/leep \
  -v "$PWD/tokens.json:/etc/leep/tokens.json:ro" \
  -e LEEP_TOKENS_FILE=/etc/leep/tokens.json \
  -e LEEP_PROTECT_REFS=main,release leep:dev
```

`--protect-ref REF` (repeatable; `LEEP_PROTECT_REFS` is comma-separated) makes
`REF` move only forward and refuses to delete it: `land` works as before and
`POST /v1/refs/{name}` may fast-forward it (the git mirror's imports do), but a
rewind (a raw compare-and-swap, or `leep undo` of a land), a sideways move or a
delete (`leep branch -d`) is a 400. Any write token can still land on it; add `--require-signatures` or
`--require-review` for that. Refs listed there, or in a review policy's
`refs`, are protected the same way already, so `--protect-ref` is for refs
without such a policy. Without it, a write token could reset `main` to an old
changeset or delete it with one raw compare-and-swap.

The names are exact and checked at startup like the other policy flags: a name
that is not a valid ref name stops the server, and one with no ref yet is
logged as a warning. The flag is read once; changing it needs a restart.
`leep-git import` writes the stores directly and is not covered. To take a
change back on a protected ref, `leep revert` it and land the revert.

## Signed changesets

Optional. Authors sign changesets with Ed25519 keys; the server trusts only the
keys you list, and can refuse to land unsigned work on chosen refs (ADR 0010).

```sh
leep keygen --out ~/.config/leep/alice.key --name alice   # prints the keys-file entry
echo '{"keys":[<entries, comma separated>]}' > signing-keys.json
docker run -d -p 127.0.0.1:7070:7070 -v leep-data:/var/lib/leep \
  -v "$PWD/tokens.json:/etc/leep/tokens.json:ro" \
  -v "$PWD/signing-keys.json:/etc/leep/signing-keys.json:ro" \
  -e LEEP_TOKENS_FILE=/etc/leep/tokens.json \
  -e LEEP_SIGNING_KEYS_FILE=/etc/leep/signing-keys.json \
  -e LEEP_REQUIRE_SIGNATURES=main leep:dev
```

`--signing-keys-file` enables `POST /v1/changesets/{id}/signatures`, which
needs a write token when auth is on. `--require-signatures REF` (repeatable;
the environment variable is comma-separated) makes `land` onto `REF` fail
with 422 unless every changeset it adds is signed by a listed key, and needs
the keys file. The keys file is re-read on SIGHUP; the `--require-signatures`
refs are flags and need a restart ([Reloading config](#reloading-config)). Authors
commit with `leep commit --sign KEYFILE` or `LEEP_SIGNING_KEY=KEYFILE`; the key
file must be mode 0600. Raw ref updates (`POST /v1/refs/{name}`) are checked
the same way. `leep-git` import writes to the stores directly and is not
covered, so run it only as an operator. The git mirror (`leep-git mirror run
--import`) lands pushes from git through those raw ref updates, so it is
covered: an unsigned push to a protected ref is refused and reported
([OPERATIONS.md](OPERATIONS.md#git-mirror)).

## Review and owners

Optional, and it needs authentication: reviewers are the write-role tokens, so
`OWNERS` files name token names (ADR 0011). Put `OWNERS` files in the tree
(`alice`, one name per line, `#` comments, `noparent`), then protect refs:

```sh
cat > review-policy.json <<'JSON'
{ "refs": ["main"],
  "auto_approve": ["comment_only", "whitespace_only", "docs_only"],
  "docs_globs": ["**/*.md", "docs/**"] }
JSON
docker run -d -p 127.0.0.1:7070:7070 -v leep-data:/var/lib/leep \
  -v "$PWD/tokens.json:/etc/leep/tokens.json:ro" \
  -v "$PWD/review-policy.json:/etc/leep/review-policy.json:ro" \
  -e LEEP_TOKENS_FILE=/etc/leep/tokens.json \
  -e LEEP_REVIEW_POLICY_FILE=/etc/leep/review-policy.json leep:dev
```

`--review-policy-file` sets the auto-approval rules, optional
`identical_only_globs` (paths whose verdicts carry only to identical
changes, ADR 0092; an `OWNERS` line `carry identical` does the same per
directory), optional `"lineage": {"siblings": true}` (ADR 0113: also refuse
verdicts from siblings of a changeset's creator; the creator, its ancestors
and its descendants are always refused), and lists `refs` that require review; `--require-review REF` (repeatable; the environment variable is
comma-separated) adds more refs with the same rules. Both need the tokens file.
The policy file is re-read on SIGHUP, so its `refs` and rules change without a
restart; `--require-review` refs are flags and need one. `land` onto a protected ref fails with 400 unless
every changeset it adds is approved: each changed path needs an approval from
an owner of that path as listed in the ref's current head (any one approval
from anyone where no `OWNERS` file applies), or an enabled auto rule, and no
owner may have rejected it. Reviewers use `leep review approve|reject REV`;
`leep review status REV` shows what is missing. It composes with
`--require-signatures` (both must pass), and raw ref updates are checked too.
A changeset made from others (`leep.rebased_from`, which every rebase by the
server writes) is judged with the reviews of those origins: at most 64 of
them, theirs in turn included, and at most 16 that others reviewed. With more,
the land is refused, because a rejection of one could be missed, and
`review status` says so too (ADR 0085). A ref whose changes were rebased more
than 64 times meets this even if nobody reviewed the copies. Its author then
lands the change as a new changeset, which names no origins, with
`leep land --squash --ref main` from the ref, and has that one reviewed:
earlier reviews do not count for it. `leep reset` and `leep commit` do not
do it: after a conflicted land the new commit names the origins again. Merging `main` into a review ref instead
of rebasing it adds no origins. A rejection or withdrawal takes back the same
reviewer's approvals of up to 1,024 origins; on a changeset that names more
it is refused, and the reviewer gives it on the changesets they approved.
Review endpoints answer 400 on a server without a tokens file. Reviews are
looked up once per write token, so removing a token drops its reviews.

Every write token is a reviewer unless its entry says `"review": false`
(`gen-token --no-review` writes it). **Give agent tokens `"review": false`**,
and keep review for the tokens of people who own code: otherwise one agent can
approve another agent's change, or its own wherever no `OWNERS` file applies,
and the policy checks nothing. Such a token can still commit, land and
move refs like any write token; posting a review is a 403 (`token may not
review`), and reviews it posted before are ignored from the next request on
(the field reloads on SIGHUP).

A token entry may also say `"review_for": true` (default `false`). Such a token
may post a review with a body `reviewer` naming the principal it is for, and a
`source` string; the review is stored under that principal and a
`review-source-v1` row records which token posted it (ADR 0063). It is for the
git mirror's GitHub approvals and nothing else: it can write a review as anyone
it names, so keep it off every other token. It is independent of `"review"`,
which governs only reviews the token posts as itself; a mirror token is usually
`"review": false, "review_for": true`. A body naming a `reviewer` from any other
token is a 403, never taken as that token's own review. The field reloads on
SIGHUP. A review can be withdrawn with verdict `withdrawn` (`leep review
withdraw REV`); it then counts as no review.

Agents ask for a review through the server: `leep review request REV`
records a request for the owners of the paths still pending (or `--to NAME`),
and reviewers list what waits for them with `leep review inbox` (ADR 0086).
Reviewer names must be tokens that may review. A request closes when its
change lands. No configuration is needed beyond the tokens file; without
one the endpoints answer 400.

## CI checks and known-good refs

CI can tell the server which changesets pass, and the server then keeps a
known-good ref `green/<ref>` for each ref you name (ADR 0091). Give each CI
job its own write token with a `checks` allow-list of the check names it may
post, ideally **one token per check name**, so a promotion needs every
check's token:

```json
{ "name": "ci-test", "role": "write", "review": false, "checks": ["test"], "hash": "..." }
```

Agent tokens get no `checks`; a token may also never post a result for a
changeset it created. Name the required checks per ref in a checks policy
file, `--checks-policy-file` (`LEEP_CHECKS_POLICY_FILE`):

```json
{ "refs": { "main": { "required": ["test", "lint"] } },
  "patterns": { "review/*": { "required": ["test", "lint"] } } }
```

`patterns` (optional) require checks of every ref whose name starts with
the text before the trailing `*`; they only report what is missing (see
[OPERATIONS.md](OPERATIONS.md#requiring-checks-on-review-refs)) and change
nothing about landing. Both reload on SIGHUP. Every ref in `refs` becomes
forward-only and undeletable, as a review ref is, so it cannot be a
`rebase-onto` target. A
git-primary mirror ref (`--primary git`) therefore cannot have a checks
policy. CI setup, the recovery procedure and what to watch are in
[OPERATIONS.md](OPERATIONS.md#ci-checks-and-known-good-refs).

## Reloading config

Send SIGHUP to the server to re-read the tokens file, the signing keys file,
the review policy file and the checks policy file without a restart (ADR 0024):

```sh
pkill -HUP -x leep-server               # a host (every leep-server on it)
docker kill --signal=HUP leep           # a container
docker compose kill -s HUP leep-server  # compose
```

In the image the server is PID 1, so any way of delivering SIGHUP to the
container works. The slim image has no shell tooling you can rely on, so under
Kubernetes signal the container from the node (or with a tool your cluster
provides) rather than `kubectl exec ... kill`. Without SIGHUP, restart.

All configured files are read and validated first. If any is invalid, the whole
reload is refused, the server keeps its previous config and logs an `ERROR`
naming the file and the reason; otherwise the new config takes effect for the
next request and the log says what changed (counts and names, never tokens or
digests). A request already running finishes under the config it started with.
SIGHUP is the only trigger: there is no reload endpoint and no file watcher.

What a reload covers:

| Reloaded | Not reloaded (restart) |
|---|---|
| Tokens: added, revoked, rotated, role changes, `expires` | Listen and metrics addresses, stores, cache size |
| Per-token limits (`rate`, `burst`, `concurrency`, `max_body`) | `--request-timeout`, the body limits (`--max-body-bytes`, `--max-blob-bytes`, `--max-json-body-bytes`, `--max-inflight-bytes`), and the server-wide limit defaults |
| Trusted signing keys | `--require-signatures`, `--require-review` and `--protect-ref` refs |
| Review policy: `refs`, auto-approval rules, docs globs | Which files are configured at all (a server started without `--tokens-file` stays open) |
| Checks policy: refs, patterns and their required checks; tokens' `checks` | |

Write each file atomically (save beside it, then `mv` over it) so a reload never
reads half a file; a half-written file fails safely, but nothing changes until
the next SIGHUP. In containers, mount the *directory* holding the files: a
single-file bind mount keeps pointing at the old file after a rename. A
Kubernetes ConfigMap volume updates the files by itself after a short delay;
send SIGHUP after the change shows up.

Rotating a token without downtime: `gen-token`, add the new entry (or replace
the digest of the existing name), SIGHUP, roll the new token out to the agent,
then remove the old entry and SIGHUP again. To revoke at once, remove the entry
and SIGHUP; requests that were already admitted finish, up to
`--request-timeout`. Limiter state is kept for tokens whose limits did not
change, so a rotation does not give anyone a fresh rate-limit bucket. Rotating
signing keys works the same way: add the new key, SIGHUP, switch authors over,
then remove the old one. Removing a key makes changesets signed only by it
unsigned again, including for `land`.

With several servers behind a balancer, signal every instance and compare
`leep_config_info{fingerprint}` across them (the fingerprint hashes the loaded
config, so identical config gives the same value on every server whatever its
uptime; `leep_config_generation` is a per-process counter and is not
comparable between servers). See
[OPERATIONS.md](OPERATIONS.md#config-reload) for metrics and alerts, and
[LeepConfigReloadFailed](RUNBOOKS.md#leepconfigreloadfailed) for what to do when
a reload is refused.

## Environment variables

The main ones are below; `leep-server --help` describes every flag, and
[`deploy/leep-server.env.example`](../deploy/leep-server.env.example) lists
every variable with its default (a test keeps it in step with the flags).

| Variable | Default in image | Meaning |
|---|---|---|
| `LEEP_LISTEN` | `0.0.0.0:7070` | Listen address. |
| `LEEP_META` | `sqlite:///var/lib/leep/meta.db?mode=rwc` | Metadata store: `sqlite:`, `postgres://`, `mem://`. |
| `LEEP_BLOBS` | `file:///var/lib/leep/blobs` | Blob store: `file://`, `s3://bucket?endpoint=URL&region=R&allow_http=true`, `mem://`. |
| `LEEP_TOKENS_FILE` | none | Tokens file; enables authentication. |
| `LEEP_INSECURE_NO_AUTH` | off | `1` lets the server run without a tokens file on a non-loopback address (the image's default listen address). Only for a port published on loopback or behind a proxy that authenticates. |
| `LEEP_ALLOW_HOSTS` | none | Without a tokens file, requests must name `localhost` or an IP address as their host and carry no `Origin` header; this comma-separated list accepts other host names too, such as the service name other containers use. See [Authentication](#authentication). |
| `LEEP_SIGNING_KEYS_FILE` | none | Trusted author keys file; enables signature submission. |
| `LEEP_REQUIRE_SIGNATURES` | none | Comma-separated refs that only accept signed lands; needs the keys file. |
| `LEEP_REVIEW_POLICY_FILE` | none | Review policy JSON (auto-approval rules, refs that require review); needs the tokens file. |
| `LEEP_CHECKS_POLICY_FILE` | none | Checks policy JSON: per ref, the CI checks that must all pass before the server moves `green/<ref>` (ADR 0091); needs the tokens file, and makes each listed ref forward-only. |
| `LEEP_REQUIRE_REVIEW` | none | Comma-separated refs that only accept reviewed lands; needs the tokens file. |
| `LEEP_PROTECT_REFS` | none | Comma-separated refs that only move forward and cannot be deleted; see [Protected refs](#protected-refs). |
| `LEEP_SERVER` | none | CLI only: server URL. |
| `LEEP_SIGNING_KEY` | none | CLI only: private key file for `leep commit --sign`. |
| `LEEP_TOKEN` | none | CLI only: bearer token. |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` | none | S3 credentials (standard AWS variables). |
| `LEEP_RATE_LIMIT`, `LEEP_RATE_BURST` | none | Per-token request rate and burst; see [Request limits](#request-limits). |
| `LEEP_MAX_CONCURRENT_PER_TOKEN` | none | Requests in flight per token. |
| `LEEP_AGENTS_LIMIT_FACTOR` | 10 | What all agents below one root may use together, in multiples of the three limits above, or `unlimited`. |
| `LEEP_READ_MAX_BODY_BYTES` | 1 MiB with a tokens file | Body size cap for read tokens; needs the tokens file. |
| `LEEP_MAX_BLOB_BYTES` | 256 MiB | Largest blob upload; see [Body limits](#body-limits). |
| `LEEP_MAX_JSON_BODY_BYTES` | 32 MiB | Largest body of any other request. |
| `LEEP_MAX_INFLIGHT_BYTES` | 1 GiB | Body bytes all requests in flight may hold together. |
| `LEEP_MAX_BODY_BYTES` | 512 MiB | Ceiling on every request body. |
| `LEEP_NO_MIGRATE` | off | `1` makes the server (and `gc`, `derive-search`) refuse to start while metadata schema migrations are pending instead of applying them; see [Upgrades](#upgrades). |
| `LEEP_META_STATEMENT_TIMEOUT` | `--request-timeout` + 5s | Bound on each statement the server sends to Postgres (`statement_timeout`), so a query whose request timed out does not run on in the database; `0` turns it off. Not applied to lease calls or migrations; SQLite ignores it. |
| `LEEP_REQUEST_TIMEOUT` | `5m` | Abort any request that runs longer (`90s`, `5m`; `0` disables). `leep-server gc --fence` must exceed it; see [OPERATIONS.md](OPERATIONS.md#blob-garbage-collection). |
| `LEEP_WARM_INTERVAL` | `250ms` | How often the background warmer reads the ref log for moved refs and derives their path-history, log-filter and search indexes (ADR 0028, ADR 0058); every ref is also listed every 5 s. Accepts `ms`. `0` turns it off. With several servers on one metadata store, set `0` on all but one (see OPERATIONS.md, "Indexing a large history"). |
| `LEEP_WARM_SEARCH` | `true` | Whether the warmer also derives the code-search index of each ref head. |
| `LEEP_DERIVE_JOBS` | the cores, up to 8 | Changesets the warmer's catch-up, or a query over un-derived history, derives at once (ADR 0050). Lower it to leave cores for requests while a large import is being indexed. |
| `LEEP_META_POOL_SIZE` | 16 | Most connections to a Postgres metadata store per process; keep the sum over every server and tool under `max_connections` (OPERATIONS.md, "Connection pool and caches"). |
| `LEEP_META_LAND_POOL_SIZE` | an eighth of `LEEP_META_POOL_SIZE`, at least 4 | Further Postgres connections reserved for land batch leaders (ADR 0067), opened on first use; count them in the same sum. `0` reserves none. |
| `LEEP_META_INDEX_POOL_SIZE` | a sixteenth of `LEEP_META_POOL_SIZE`, at least 4 | Further Postgres connections reserved for the index warmer (ADR 0073), opened on first use by a server that warms; count them in the same sum. `0` reserves none. |
| `LEEP_META_POOL_MIN` | `4` | Postgres connections the server opens at startup and keeps open even when idle (ADR 0084): this many of the pool and of the land reserve, one each of the index and lease pools, 10 at the default. Each server holds them all the time; count them against `max_connections`. `0` opens connections on first use; commands such as `gc` always do. |
| `LEEP_DERIVE_CACHE_BYTES` | 516 MiB | Budget of the in-memory derived-index caches (path history, trees, unstored trees derived on read, search's directory filters, skiplists read by blame and filtered logs, filtered log, derived segment blocks and data blobs); separate from `--cache-bytes`, the blob cache. |
| `LEEP_BATCH_FRAME_CACHE_BYTES` | 128 MiB | Bytes of zstd frames kept for blob batches, so clones after the first are not compressed again (ADR 0148); `0` turns it off. |
| `LEEP_HEADER_READ_TIMEOUT` | `30s` | Time a client has to send a complete request head, from when its connection opens and, on HTTP/1.1, from the end of its previous request (so it also closes idle keep-alive connections); `0` turns it off. See [OPERATIONS.md](OPERATIONS.md#connections). |
| `LEEP_IDLE_TIMEOUT` | `2m` | Close a connection with no request in progress for this long; `0` turns it off. |
| `LEEP_BODY_IDLE_TIMEOUT` | `60s` | A request body that delivers nothing, or a response the client reads nothing of, for this long fails and its connection closes, freeing the permits the request holds; `0` turns it off. |
| `LEEP_MAX_CONNECTIONS` | `10000` | Most connections served at once, or `off`. A further one takes the slot of a connection idle for 5 s, or waits in the listen backlog. See [OPERATIONS.md](OPERATIONS.md#connections). |
| `MALLOC_ARENA_MAX` | `2` (set by the server on Linux/glibc when unset) | Cap on glibc malloc arenas, which the C libraries the server links still use and which otherwise retain much freed memory. Set it to override ([Malloc arenas](OPERATIONS.md#malloc-arenas)). |
| `_RJEM_MALLOC_CONF` | `narenas:4` (built in) | Settings of jemalloc, which allocates the server's own memory on Linux (ADR 0159), in jemalloc's `MALLOC_CONF` syntax. Read after the built-in setting, so it wins ([Malloc arenas](OPERATIONS.md#malloc-arenas)). |
| `LEEP_READY_TIMEOUT` | `2s` | Bound on each store check behind `GET /v1/ready` (`500ms`, `2s`; not zero). See [Probes](#probes). |
| `LEEP_METRICS_LISTEN` | off | Address for a separate, unauthenticated listener for `GET /metrics` and the health checks ([Probes](#probes)); keep it private: its labels include token names, and the server warns at startup when the address is not loopback. See [OPERATIONS.md](OPERATIONS.md#metrics). |
| `LEEP_LOG_FORMAT` | `text` | `text` or `json` (one object per line). |
| `RUST_LOG` | `info` | Log filter. |

On Windows, write the drive letter after the third slash as in any `file://`
URL: `LEEP_META=sqlite:///C:/leep/data/meta.db?mode=rwc` and
`LEEP_BLOBS=file:///C:/leep/data/blobs` (`file://C:/...` is accepted too).
A Windows working copy cannot store the executable bit, so `leep` keeps
each file's stored kind there and never reports an executable-bit change
from Windows, as git does with `core.filemode=false`.

`leep-server gc` takes `--meta`/`--blobs` (or their variables) plus `--grace`,
`--fence`, `--dry-run` and `--unsafe-no-fence`, all flags only; see
[OPERATIONS.md](OPERATIONS.md#blob-garbage-collection).

`leep-server migrate [--dry-run|--status]` applies or previews metadata schema
migrations (`--meta` or `LEEP_META`); see [Upgrades](#upgrades).

`--cache-bytes` is a flag only; pass it after the image name, e.g.
`docker run leep:dev --cache-bytes 0`.

## Persistence and backup

State lives in two places, plus your configuration:

- SQLite + files: metadata is `meta.db` and blobs are files, both under the
  `/var/lib/leep` volume.
- Postgres + blobs: metadata is the database, blobs are a volume or an S3
  bucket.
- Configuration the stores do not hold: the tokens file, the signing keys file
  and the review policy. Keep them with your other deployment configuration.

`leep-server backup` copies metadata and blobs consistently **while the server
runs**, and `leep-server restore` puts them back into empty stores (ADR 0026).
It reads the metadata in one transaction first, copies the blobs the backup
lacks second, then checks that every blob the snapshot needs was copied; no
downtime, no pause of GC. It uses the same `--meta`/`--blobs` (or
`LEEP_META`/`LEEP_BLOBS`) as the server.

```sh
# Single container: run it beside the server, mounting the same volume and a backup volume.
docker run --rm -v leep-data:/var/lib/leep -v /backups/leep:/backups leep:dev \
  backup --out /backups

# Compose stack (Postgres + blob volume): the compose file's leep-server service has the right LEEP_META and LEEP_BLOBS.
docker compose -f deploy/docker-compose.yml run --rm -v /backups/leep:/backups leep-server backup --out /backups
```

The image's `LEEP_META` and `LEEP_BLOBS` point at the volume in the single
container; in the compose stack they point at Postgres and the blob volume. The
container runs as the unprivileged user `leep` (uid 10001), so the backup
directory must be writable by it (or pass `--user`).

Installed from binaries ([Without Docker](#without-docker-binaries-postgres-filesystem-blobs)),
make the directory once, then run the backup as the server's user:

```sh
sudo install -d -m 0700 -o leep -g leep /backups/leep
sudo -u leep leep-env leep-server backup --out /backups/leep
```

A backup directory holds one shared blob pool and one snapshot per run
(`snapshots/<UTC time>/`), so repeating it is incremental.

Restore into fresh stores, then start the server on them:

```sh
docker run --rm -v leep-data-new:/var/lib/leep -v /backups/leep:/backups leep:dev \
  restore --from /backups
```

Postgres native tooling is still supported for the metadata half when it is
too large to stream: take `pg_dump -Fc` or base backups with WAL archiving, run
`leep-server backup --no-blobs` for the manifest, and prove the pair with
`leep-server backup-verify`. Blobs in S3 can be protected by bucket versioning
or replication instead of copying (`--no-blobs`); `backup-verify --blobs-from
URL` checks the copy.

Take a backup before every upgrade, schedule one daily, check it with
`backup-verify`, and run the restore drill on a schedule: an untested backup is
not a backup. The procedure, retention, RPO and RTO, the drill and the alerts
are in [OPERATIONS.md](OPERATIONS.md#backup-and-restore); what to do when a
backup alert fires is in [RUNBOOKS.md](RUNBOOKS.md#leepbackupstale).

## Upgrades

Metadata schema migrations (ADR 0023) run automatically when the server
connects to the metadata store, in one transaction under a lock, so several
servers starting together migrate once. Rebuild the image, then recreate the
container (`docker compose up -d --build`). Take a backup first
(`leep-server backup`, above): there is no
automatic downgrade, and a server refuses a database that a newer release has
migrated. Servers are stateless, so several can share one Postgres and bucket.

To migrate on your own schedule instead, set `LEEP_NO_MIGRATE=1` on the
servers (they refuse to start while anything is pending), then run, with the
new image and the same `LEEP_META`:

```sh
docker compose -f deploy/docker-compose.yml run --rm leep-server migrate --status   # what is pending
docker compose -f deploy/docker-compose.yml run --rm leep-server migrate --dry-run  # the SQL
docker compose -f deploy/docker-compose.yml run --rm leep-server migrate            # apply it, then start the servers
```

Installed from binaries, an update is a full stop: writes are off from the
old server's stop to the new one's start (about two minutes in a rehearsal on
22,000 changesets, most of it the backup), and nothing runs beside a server of
another version. Build the new binaries on another machine with the same OS
release and architecture, copy them to the host and compare `sha256sum` on
both: a release build on the host competes with the running server for CPU,
memory and disk. If it must be built on the host, use
`nice -n 19 ionice -c 3 cargo build --release --locked -j 2 ...` with the
target dir on a disk the store does not use. Then, on the host, in tmux (so a
dropped login does not end the check server), stopping at the first command
that does not give what it says:

```sh
cargo build --release --locked -p leep-server -p leep-cli -p leep-git -p leep-mcp   # elsewhere, in the new version's source
sudo install -D -m 0755 -t /usr/local/lib/leep-old /usr/local/bin/{leep,leep-server,leep-git,leep-mcp}   # the way back
sudo install -D -m 0755 -t /usr/local/lib/leep-new leep leep-server leep-git leep-mcp                   # the copied build
sudo systemctl stop <the git mirror> <leep timers>                    # every other writer
sudo systemctl stop leep-server                                       # waits for requests in flight
sudo -u leep leep-env leep-server backup --out /backups/leep          # with the old binary
sudo -u leep leep-env leep-server backup-verify --from /backups/leep
jq -r '.refs | to_entries[] | "\(.key) \(.value)"' \
  "$(ls -d /backups/leep/snapshots/*/ | sort | tail -1)manifest.json" | sort > ~/heads.txt
sudo -u leep leep-env /usr/local/lib/leep-new/leep-server migrate --status   # what is pending
sudo -u leep leep-env /usr/local/lib/leep-new/leep-server migrate
sudo -u leep leep-env /usr/local/lib/leep-new/leep-server --listen 127.0.0.1:7071 --metrics-listen 127.0.0.1:9171 &
curl -s 127.0.0.1:7071/v1/ready                                       # {"status":"ready",...}
env -u LEEP_EXTRA_HEADERS LEEP_SERVER=http://127.0.0.1:7071 leep refs | sort | diff - ~/heads.txt   # prints nothing
sudo -u leep leep-env /usr/local/lib/leep-new/leep-server verify      # exits 0
kill %1; wait %1                                                      # end the check server
pgrep -u leep -x leep-server; ss -Hltn 'sport = :7071'               # both print nothing
sudo install -m 0755 /usr/local/lib/leep-new/* /usr/local/bin/
sudo systemctl start leep-server                                      # writes are on again
curl -s localhost:7070/v1/ready
sudo systemctl start <the git mirror> <leep timers>                   # the mirror catches up by itself
sudo -u leep leep-env leep-server upgrade-index                       # the plan: builds nothing, exits 1 if there is work
sudo -u leep leep-env leep-server upgrade-index --yes                 # only if the plan exited 1: builds it
sudo -u leep leep-env leep-server index-squash-holds
sudo -u leep leep-env leep-server index-reviews                       # lands read only the reviews that exist
```

The check server of port 7071 uses the same store and settings as the
service, on a port only the host reaches. `leep refs` there needs a
`LEEP_TOKEN` it accepts (any valid token lists every ref) and none of the
headers a gateway in front wants. If `wait` has not returned after
`--request-timeout` and a few seconds, interrupt it and end the server with
`sudo pkill -KILL -u leep -x leep-server` (the service is stopped, so it is
the only one); start the service only once `pgrep` and `ss` print nothing.
Index commands (`upgrade-index --yes`, `index-squash-holds`,
`index-reviews`) run after the start, with lands going on, so the stop stays
short and the old build can start on the store for as long as possible.

The way back depends on what the old binary accepts. Stop the new server and
keep the store as it is, then:

- Before `migrate`, or when the old binary starts on the migrated store:
  if the index commands have run, first undo what the old build does not
  keep up, with the new binary. `index-squash-holds --undo` when the old
  build does not write `squash-held-v1` (ADR 0129), as OPERATIONS.md
  "Upgrading" step 6 asks, so that the marker is not left set over squashes
  the old build stores. `index-reviews --undo` when the old build lacks the
  review index (ADR 0128): without it, the old build refuses the store
  ("format features this server cannot read (review-by-changeset)").

  ```sh
  sudo -u leep leep-env /usr/local/lib/leep-new/leep-server index-squash-holds --undo
  sudo -u leep leep-env /usr/local/lib/leep-new/leep-server index-reviews --undo
  sudo install -m 0755 /usr/local/lib/leep-old/* /usr/local/bin/
  sudo systemctl start leep-server
  ```

  Nothing is lost, also after the new server opened: in a rehearsal,
  lands, squash lands, stack lands, review refs, reviews and notes made
  through the new server were all there through the old one, `verify` with
  the old binary exited 0, and it went on landing. A squash the old build
  stores has no squash row, also after the next update: a branch stacked on
  it merges against the squash's parent (CLI.md, "A branch stacked on a
  squashed branch"). The next update forward runs the index commands again.
- After a migration the old build refuses (it says the database schema is
  newer than it), the way back is a restore of the backup into a new
  database and blob location ([Persistence and backup](#persistence-and-backup),
  OPERATIONS.md "Restoring"), with the old binary. Set `LEEP_META` and
  `LEEP_BLOBS` in the server's environment file to the new database and
  blob location before the old server starts. Every write after the new
  server opened is lost, and working copies based on one need a new
  `leep init`. `migrate --status` before `migrate` shows which migrations
  are pending; OPERATIONS.md says which ones older servers refuse.

While the server is stopped, clients fail at once with exit 3: `cannot
reach`, or, behind a proxy or gateway, its own error page (502, 503 or 530)
as a server error. A land whose answer was lost, because the server
stopped after carrying it out, is sent again under its land id a few times,
then fails with exit 3. The working copy keeps that id: `leep land` run
again from the same working copy, for the same commit and ref, once the
server is back, sends it again, and a server that records land ids
(`land-id` in `GET /v1/ready`) answers with the changeset the first one
made, so it lands once. From another working copy, after a new commit, or
against a server without land ids, it is a new land: look at
`leep reflog <ref>` first.

Once every server runs the new version, also run this once (the last line of
the block above), on a new install too (there it is instant):

```sh
sudo -u leep leep-env leep-server index-reviews                       # lands read only the reviews that exist
```

It indexes the reviews by changeset (ADR 0128), so a land's cost no longer grows
with the number of reviewers. Not running it costs speed only. It is safe
beside servers of this version and safe to repeat. **From then on servers
without the review index are locked out**: one that checks store features (ADR
0055 and later) refuses to start; one still running, or older than that, cannot
post a review on Postgres, and on SQLite cannot store a commit either. A server
that already has the review index, even one older than this version, reads it
and goes on. Keep this version installed until `leep-server index-reviews
--undo` has run: that is the only way back to a version without the review
index, short of a restore.

It exits 1 when it cannot finish. Then the completeness marker, the store
feature and the guard against older servers are as they were before the run
(one left by an earlier interrupted run stays), and the index rows it wrote
stay; nothing reads them without the marker. Fix the cause and run it again,
or run `--undo`. The causes:

- The database is neither Postgres nor SQLite, so it cannot refuse an older
  server's review: stop every older server, then run it with
  `--old-servers-stopped`. Nothing was written.
- More than 64 reviews are of changesets that are no longer stored: restore
  those changesets from a backup and run it again, or leave it; lands then go
  on looking every reviewer up.
- A review row does not decode: it has no index row, so the index is not
  marked complete, and a marker an earlier run left is taken away. Lands go
  on looking every reviewer up, and one that meets the row is refused with a
  message naming the reviewer. That reviewer gives the verdict again, which
  rewrites the row; then run it again.

**After upgrading to a version from 2026-12-25 or later, run
`index-reviews` once more.** An older build skipped a review row that does
not decode and marked the index complete anyway; until this version's
`index-reviews` runs, decisions trust that marker and do not see such a
review.

Exit 2 means it could not run; the feature may be recorded and the guard set.
Run it again, or run `--undo`.
A run that is killed is left the same way: in a rehearsal, one killed
halfway had added rows and set the guard, so servers without the review index
were locked out, but not the marker. Run it again.

`upgrade-index` without `--yes` changes nothing and exits 1 when it has work to
suggest. Read the release notes before `migrate`: they say when the old servers
must be stopped first.

The full procedure, rolling upgrades and the newer-schema refusal are in
[OPERATIONS.md](OPERATIONS.md#upgrading).

### Running commands on the server from GitHub Actions

`.github/workflows/remote.yml` runs one shell command on a server over SSH,
from a manual dispatch on `main` (Actions > Remote > Run workflow, or
`gh workflow run remote.yml -f command='...'`). It needs four repository
secrets: `DEPLOY_HOST`, `DEPLOY_USER`, `DEPLOY_SSH_KEY` (a key made only for
this and added to that user's `~/.ssh/authorized_keys`) and
`DEPLOY_KNOWN_HOSTS` (the server's host key line, so a changed host key fails
the run). Anyone who can dispatch workflows can run any command as that user,
so give the user only the rights deploys need. Revoke by deleting the key's
line from `authorized_keys`. The job runs in the GitHub environment
`production`: have a repository admin give it required reviewers, limit it
to `main` and keep the four secrets there
([OPERATIONS.md](OPERATIONS.md#the-production-environment)).

## Monitoring and runbooks

Start the server with `--metrics-listen` (the compose stack does not set it) and
load the rules in
[`deploy/prometheus/leep-alerts.yml`](../deploy/prometheus/leep-alerts.yml) into
Prometheus (`rule_files`). Every rule has a `runbook_url` pointing at its
section of [RUNBOOKS.md](RUNBOOKS.md): what fired, the impact, how to
diagnose, the likely causes and the safe fix. Set the base URL in the rules to
wherever you publish that file, then check them with
`promtool check rules`; [OPERATIONS.md](OPERATIONS.md#suggested-alerts) says
what each group needs and shows both steps.

`GET /v1/health` only says the process is serving HTTP; it does not
check the stores. `GET /v1/ready` does (see [Probes](#probes)). Alert on the
metrics, not on a probe alone.
