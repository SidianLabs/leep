# Releasing Leep

How prebuilt `leep` and `leep-mcp` binaries are made and published, and the
proposed CI jobs that would make them on every platform. The design is
[ADR 0120](adr/0120-releases-install-upgrade-and-version-handshake.md).

## By hand (today)

On each build machine, from a clean checkout of the source to release:

    scripts/release.sh --source <changeset id or commit> [--target <triple>]...

Install `cargo-zigbuild` and `zig` first (`cargo install --locked
cargo-zigbuild`; zig from ziglang.org): Linux binaries are then linked
against glibc 2.28 and run on Debian 10 / Ubuntu 20.04 / RHEL 8 and newer.
Without them they need the build machine's glibc or newer, and the script
says which.

It builds the host's target unless `--target` names others whose Rust
target is installed (`rustup target add ...`) and whose linker works; a
target it cannot build is skipped with a warning. It writes `dist/` (see
the ADR for the layout): one `.tar.gz` per target, `SHA256SUMS`, a pinned
`dist/<version>/manifest.json`, the latest `dist/manifest.json`, and the two
installers.

Gathering targets built on several machines: copy every
`dist/<version>/leep-*.tar.gz` into one `dist/<version>/`, then run
`scripts/release.sh --manifest-only` there to write the manifests over all
of them. Check before publishing:

    (cd dist/<version> && sha256sum -c SHA256SUMS)
    LEEP_RELEASES_URL=file-or-http-url-of-dist sh dist/install.sh --dir /tmp/leep-check

Publish by copying `dist/` to the release site (proposed:
`https://leep.sidian.dev/dl/v1/releases/`, a static directory on the
gateway). Copy `<version>/` first and `manifest.json` last, so nobody reads
a manifest naming archives that are not there yet.

Until the version is bumped, every release is `0.0.1` and `leep upgrade`
tells releases apart by their `source` label: always pass `--source`.

`.github/workflows/platforms.yml` builds the Windows and Apple silicon
archives nightly and installs them with the real installers, so a broken
release build shows before release day. It publishes nothing.

## Proposed CI jobs (not applied: CI changes need the owner's go-ahead)

A `release.yml` workflow, run by hand (`workflow_dispatch`) or on a
`v*` tag, with one build job per target and one job that gathers them:

| Job | Runner | Target | Notes |
|---|---|---|---|
| linux-x64 | `ubuntu-22.04` | `x86_64-unknown-linux-gnu` | with cargo-zigbuild + zig: glibc 2.28 floor |
| linux-arm64 | `ubuntu-22.04-arm` | `aarch64-unknown-linux-gnu` | native arm runner; cargo-zigbuild as above |
| macos-arm64 | `macos-15` | `aarch64-apple-darwin` | |
| macos-x64 | `macos-15-intel` | `x86_64-apple-darwin` | or cross from macos-15 with `rustup target add x86_64-apple-darwin` |
| windows-x64 | `windows-2022` | `x86_64-pc-windows-msvc` | run release.sh under Git Bash (`shell: bash`) |
| publish | `ubuntu-latest` | – | needs all of the above |

Each build job:

    - uses: actions/checkout@v4
    - run: rustup target add ${{ matrix.target }}
    - run: scripts/release.sh --source ${GITHUB_SHA::12} --target ${{ matrix.target }}
      shell: bash
    - run: cargo test --release --locked -p leep-cli --test upgrade
      shell: bash
    - uses: actions/upload-artifact@v4
      with: { name: leep-${{ matrix.target }}, path: dist/*/leep-*.tar.gz }

The publish job downloads every artifact into one `dist/<version>/`, runs
`scripts/release.sh --manifest-only --source ${GITHUB_SHA::12}`, checks
`SHA256SUMS`, and then either attaches `dist/` to a GitHub release (if the
owner chooses GitHub hosting) or uploads it to the gateway's release
directory over the existing deploy SSH key (if the owner keeps the
gateway). An install smoke test closes the run: on each OS runner,
`install.sh` / `install.ps1` from the published site into a temporary
directory, then `leep --version` must name the released source.

Later, in this order: sign `manifest.json` with a release key that the CLI
pins (checksums alone do not protect against a compromised site); static
`*-unknown-linux-musl` builds (needs a musl C toolchain for aws-lc);
Homebrew, winget and Scoop manifests generated from `manifest.json`.
