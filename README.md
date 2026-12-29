# Leep

An open-source, server-centric version control system built for repositories
where most commits come from AI agents and CI. Inspired by Anthropic's Scion,
Meta's Mononoke and Zed's DeltaDB. Git-compatible through an import/export
bridge. Agent provenance (`agent.model`, `agent.session`) is queryable:
`leep log --agent-model M`, `leep blame --who`, `leep provenance`. Code is
searchable on the server without a checkout: `leep search -i -E 'fn\s+main'`.

Status: early development (v0.0.1).

- [Architecture](docs/ARCHITECTURE.md)
- [Formats and compatibility](docs/FORMATS.md)
- [HTTP API reference](docs/HTTP-API.md)
- [Decision records](docs/adr/)
- [Roadmap](docs/ROADMAP.md)
- [Deploying with Docker](docs/DEPLOY.md)
- [Operating: logs and metrics](docs/OPERATIONS.md)
- [Runbooks: what to do when an alert fires](docs/RUNBOOKS.md)
- [The `leep` command line: exit codes and the agent contract](docs/CLI.md)
- [Using Leep from AI agents (MCP)](docs/MCP.md)
- [Releasing: building and publishing the binaries](docs/RELEASING.md)
- [The coordination demo: twenty agents on one repository](docs/DEMO-COORDINATION.md)
- [Contributing](CONTRIBUTING.md) and the [agent guide](CLAUDE.md)

## Install

Prebuilt `leep` and `leep-mcp` for macOS and Linux, checked against the
release's SHA-256 and installed into `~/.local/bin` (no account, no token,
no `sudo`):

```sh
curl -fsSL https://sidian.dev/leep/install.sh | sh
```

For this installer, `LEEP_INSTALL_DIR` picks another directory and
`LEEP_VERSION` a given release.

On Windows, or where no prebuilt exists, build them with
[Rust](https://rustup.rs):

```sh
cargo install --locked --git https://github.com/SidianLabs/leep leep-cli leep-mcp
```

To upgrade both binaries later (add `--check` to only look):

```sh
export LEEP_RELEASES_URL=https://sidian.dev/leep/releases   # once, in your shell profile
leep upgrade
```

`leep` says, at most once a day, when it is older than the server it talks
to.

How releases are built and published: [docs/RELEASING.md](docs/RELEASING.md).

## Quick start

```sh
leep clone https://leep.example.com/acme      # every file at main, into ./acme
cd acme
leep status && leep log                        # history is read from the server
leep commit -m "docs: fix a typo" && leep land
```

`leep clone` downloads all the files at one ref; history stays on the
server, so `log`, `commit` and `land` need it (only `status`, `diff` of
your own changes and `restore` work without it). A first run on your own
machine, server included: [docs/QUICKSTART.md](docs/QUICKSTART.md).

When a server has no room for a request, `leep` waits and sends it again, for
up to 5 minutes per request (about 30 seconds for a search refused because too
many run). That does nothing twice: such a refusal says that nothing was
started, a file is stored under the hash of its contents, so the same file
sent again is the file that is already there, and a land carries an id the
server knows it by. A request over a token's rate or concurrency limit (`429`)
is sent again only if it reads.

Agents that share one token also share that token's part of the server's room
for requests, a quarter of it by default. Past it `leep` waits in the same way, but an older `leep` does not:
there `leep commit` can fail with a `429`. Update it on such a fleet, or give
each agent a token of its own.

## Layout

- `crates/leep-core`: data model, storage traits, HTTP API types
- `crates/leep-store`: blob storage backends (filesystem, S3/MinIO, LRU cache)
- `crates/leep-meta`: metadata backends (SQLite, Postgres)
- `crates/leep-derive`: derived data and repository operations
- `crates/leep-server`: the `leep-server` HTTP server
- `crates/leep-cli`: the `leep` command-line client
- `crates/leep-mcp`: the `leep-mcp` MCP server for AI agents ([docs/MCP.md](docs/MCP.md))
- `crates/leep-git`: git import/export and the live git mirror (`leep-git mirror`)
- `crates/leep-fuzz-targets` and `fuzz/`: fuzz targets ([docs/FUZZING.md](docs/FUZZING.md))

## Build

```sh
cargo build --release     # every crate, including test and benchmark tools
cargo test
```

To run a server without Docker, build only the shipped binaries and follow
[DEPLOY.md, "Without Docker"](docs/DEPLOY.md#without-docker-binaries-postgres-filesystem-blobs).

## Docker

```sh
docker build -t leep:dev .
docker run -p 127.0.0.1:7070:7070 -e LEEP_INSECURE_NO_AUTH=1 -v leep-data:/var/lib/leep leep:dev
```

See [docs/DEPLOY.md](docs/DEPLOY.md) for the Postgres compose stack and S3 storage.

## License

Apache-2.0; see [LICENSE](LICENSE). To report a security problem, see
[SECURITY.md](SECURITY.md). Changes are recorded in
[CHANGELOG.md](CHANGELOG.md).
