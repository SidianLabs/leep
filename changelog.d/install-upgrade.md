### Prebuilt releases, `leep upgrade`, and a note when the CLI is older than its server
- **Added.** Every server answer carries `Leep-Version` and `Leep-Features`
  (the `GET /v1/ready` feature names, now one list in
  `leep_core::version::FEATURES`, plus `version-headers`). When the server
  is newer than the client (a higher version, or a feature the client does
  not know), `leep` prints one note on stderr after the command and `leep-mcp`
  appends it to a tool result, naming `leep upgrade`; at most once a
  day per program, never failing a command. `LEEP_NO_VERSION_CHECK=1`
  silences it (ADR 0120).
- **Added.** `scripts/release.sh` builds `leep` and `leep-mcp` for the
  targets it can and writes checksummed `.tar.gz` archives, `SHA256SUMS` and
  a `manifest.json` (version, source, per-target URL, SHA-256, size). Linux
  builds link against glibc 2.28 when `cargo zigbuild` is available.
  `scripts/install.sh` (macOS, Linux) and `scripts/install.ps1` (Windows)
  install from it into a user directory after checking the SHA-256 and that
  the binaries run on the machine, print PATH advice, and fall back to
  `cargo install` instructions.
- **Added.** `leep upgrade` replaces both binaries from the same manifest,
  checksum-verified and test-run first, by rename (Windows: renames the
  running `.exe` aside); `--check` only reports, `--to`, `--from`,
  `--force`, `--dir`. The release site is `--from`, `LEEP_RELEASES_URL`, or
  `https://leep.sidian.dev/dl/v1/releases` (proposed hosting, ADR 0120).
- **Added.** `docs/RELEASING.md`: releasing by hand, and proposed CI release
  jobs for macOS arm64/x64, Windows x64 and Linux arm64/x64 (not applied).
- **Tests.** Manifest parsing and refusals, checksum mismatch refused with
  nothing installed, a binary that does not run here refused, both binaries
  swapped, the note shown once a day and again on a new skew, version
  headers on answered, refused and unknown routes.
