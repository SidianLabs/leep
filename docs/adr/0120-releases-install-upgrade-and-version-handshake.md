# 0120. Releases, install, upgrade and the version handshake
Status: Accepted (hosting: proposed, needs the owner's go-ahead)
Date: 2026-12-13

Builds on 0057 (the `features` list of `GET /v1/ready`).

## Context
The only way to get the CLI was `cargo install --git` from a private
repository: a Rust toolchain (on Windows also the Visual Studio C++ tools)
and a 10 to 20 minute build. Nothing told a user, or an agent, that the
binary it ran was older than its server: in wave 8 agents ran CLIs that
lacked features the server had and found out only when a command failed or
behaved oddly. `leep --version` printed `0.0.1` for every build until
build labels were added, and still does when a build is not labelled.

## Decision

### 1. Version handshake
Every server answer carries two headers, set by the outermost layer, so
refusals and errors carry them too:

- `Leep-Version`: the server's workspace version, `MAJOR.MINOR.PATCH`;
- `Leep-Features`: the names in `leep_core::version::FEATURES`,
  comma-separated.

`FEATURES` is the one list of optional behaviours: `GET /v1/ready` lists
the same names (0057), and the client reads it as "what I know about". A
change that gives the server something an older client cannot use adds a
name; names are never renamed or reused. `version-headers` names this
handshake.

The client reads the headers off answers it gets anyway, so the check costs
no request. After a command (`leep`, on stderr) or a tool call (`leep-mcp`,
appended to the tool result, where the agent reads it) it compares them
with its own build. When the server's version is higher, or the server
names a feature the client does not know, it prints one short note naming
`leep upgrade`. The note is shown at most once a day per program, and again
sooner only when the skew changes; the state is
`$XDG_STATE_HOME/leep/version-check.json` (`~/.local/state/leep`, or
`%LOCALAPPDATA%\leep` on Windows). `LEEP_NO_VERSION_CHECK=1` silences it.
Nothing ever fails over it: an unreadable state file means the note may
repeat, no more. A client newer than its server says nothing; it already
probes for the features it needs (0057, 0111).

Extending `GET /v1/health` with a body was rejected: its `"ok"` is a
liveness contract that probes and tests compare byte for byte. A new
endpoint would cost a request per command, or a cache, for what headers
give for free. Headers also reach the client through the gateway, which
passes them unchanged.

### 2. Release layout
`scripts/release.sh` builds `leep` and `leep-mcp` in release mode for each
target it can (default: the host's; a target without its toolchain is
skipped with a warning), labels them (`LEEP_BUILD_SOURCE`, `LEEP_BUILD_DATE`,
and `LEEP_BUILD_TARGET`, which `leep upgrade` reads to pick its own
archive), and writes:

    dist/manifest.json                        the latest release
    dist/install.sh, dist/install.ps1
    dist/<version>/manifest.json              this release, pinned
    dist/<version>/leep-<version>-<target>.tar.gz
    dist/<version>/SHA256SUMS

Every archive is a `.tar.gz` holding a `leep-<version>-<target>/` folder
with `leep`, `leep-mcp` (`.exe` on Windows), `LICENSE` and `README.md`.
One format everywhere keeps one extraction path in `leep upgrade`; Windows
10 1803 and later ship `tar.exe` for `install.ps1`. The manifest:

    {
      "schema": 1,
      "version": "0.0.1",
      "source": "6cc099e67204",
      "date": "2026-12-13",
      "targets": {
        "x86_64-unknown-linux-gnu": {"url": "0.0.1/leep-0.0.1-x86_64-unknown-linux-gnu.tar.gz", "sha256": "…", "size": 12345678}
      }
    }

URLs are relative to the manifest (or absolute). `release.sh` writes one
target per line so `install.sh` reads it without a JSON parser; `leep
upgrade` and `install.ps1` parse it as JSON and ignore unknown fields. A
reader refuses a schema other than 1. Run with `--manifest-only`, the
script rewrites the manifests over every archive present, so archives built
on several machines can be gathered into one directory.

Linux builds are `*-unknown-linux-gnu`, linked against glibc 2.28 (Debian
10, Ubuntu 20.04, RHEL 8 and newer) with `cargo zigbuild` when it is
installed (`--glibc` picks another floor). A plain `cargo build` links
against the build machine's glibc: built on Ubuntu 24.04 (2.39), the binary
failed to start on Debian 12 (2.36) in the first install test, which is
why the floor is set explicitly. Static `*-musl` builds are a later step:
the TLS stack (aws-lc) needs a musl C toolchain. Both installers already
accept a musl archive when there is no gnu one.

### 3. Installers and `leep upgrade`
`install.sh` (macOS, Linux) and `install.ps1` (Windows) download the
manifest, pick this machine's target, download its archive, refuse it
unless its SHA-256 matches the manifest, run each new binary with
`--version` (so a build this machine cannot run replaces nothing), and
install both binaries into a
user directory (`~/.local/bin`; `%LOCALAPPDATA%\Programs\leep\bin`) without
`sudo`, then print PATH advice when it is not on PATH. Without a prebuilt
archive for the machine they print the `cargo install` command instead.

`leep upgrade` reads the same manifest, picks the same archive, checks its
size and SHA-256, and replaces `leep` and `leep-mcp` in the directory of the
running `leep` (symlinks resolved): both new files are written and flushed
beside the old ones and each is run with `--version`, then they are renamed
into place. On Unix a rename replaces a
running binary atomically. Windows cannot overwrite a running `.exe`, so the
old one is renamed aside to `<name>.old` first and removed by the next
upgrade. If a rename fails, the ones already done are put back. `--check`
only reports (`--json` for scripts). A release is newer when its version is
higher, or when it is the same version built from another known source:
while the version stays `0.0.1`, the source label is what moves. Going back
to an older release needs `--force`.

### 4. Hosting (proposal)
The release site is a base URL: `--from`, else `LEEP_RELEASES_URL`, else
`https://leep.sidian.dev/dl/v1/releases`. Proposed: serve `dist/` as static
files from the gateway (Caddy `file_server`) at that path.

- It sits under `leep.sidian.dev/*/v1`, which Cloudflare Access already
  lets through for the CLI. While Leep is private, the gateway's rule that a
  request carries a token covers it too: the installers send `LEEP_TOKEN`
  and `leep upgrade` sends the token it would use for the server, but only
  to the server's own origin over HTTPS. Opening it to the public later is
  one gateway rule exempting `GET /dl/v1/releases/*`, with no client change.
- The same origin serves the API, so a user who can reach their server can
  reach its releases, from cloud sandboxes too.

Rejected: GitHub releases on `SidianLabs/leep`. The repository is private,
so downloads need a GitHub token, and making the assets public is the
owner's decision to take separately (they can mirror this layout later: the
manifest's URLs may be absolute). A download endpoint in `leep-server`:
every repository runs its own server, a release would ship with a deploy,
and binaries do not belong in the API's limits and metrics.

## Consequences
- A client older than its server says so within a day, with the fix.
  Adding a feature name is now part of shipping a server behaviour older
  clients cannot use.
- `leep` gains `sha2` (already in the lockfile), `flate2` and `tar`.
- Publishing a release means running `release.sh` per target and copying
  `dist/` to the site. CI jobs for macOS, Windows and Linux arm64 are a
  proposal (`docs/RELEASING.md`); nothing in CI changes here.
- Nothing is signed beyond the checksums, which protect against broken
  downloads, not a compromised site. Signing the manifest with a release key
  the CLI pins is the next step before public releases.
