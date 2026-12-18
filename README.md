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

Prebuilt `leep` and `leep-mcp` for macOS, Linux and Windows, checked
against the release's SHA-256 and installed into your user directory (no
`sudo`):

```sh
# macOS, Linux: into ~/.local/bin
export LEEP_TOKEN=...   # your Leep token, while the release site is private
curl -fsSL -H "Authorization: Bearer $LEEP_TOKEN" \
  https://leep.sidian.dev/dl/v1/releases/install.sh | sh
```

```powershell
# Windows (PowerShell): into %LOCALAPPDATA%\Programs\leep\bin
$env:LEEP_TOKEN = '...'   # your Leep token, while the release site is private
irm https://leep.sidian.dev/dl/v1/releases/install.ps1 -Headers @{ Authorization = "Bearer $env:LEEP_TOKEN" } | iex
```

While the release site is private, the script itself needs the token
header (without it the site answers `404` and nothing is installed), and
the installers read `LEEP_TOKEN` for the archives: they send it to the
release site's own host and nowhere else. `LEEP_INSTALL_DIR`
picks another directory, `LEEP_VERSION` a given release. Then
`leep upgrade` keeps both binaries current (`leep upgrade --check` only
looks), and `leep` says, at most once a day, when it is older than the
server it talks to. Where no prebuilt exists, the installers print the
build-from-source command:

```sh
cargo install --locked --git <leep repository URL> leep-cli leep-mcp
```

How releases are built and published: [docs/RELEASING.md](docs/RELEASING.md).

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
