### `--help` hides environment values; URLs in errors lose their credentials
- **Fixed.** clap shows an option's environment value in its help unless
  told not to, so `leep-server --help` printed the caller's `LEEP_META`
  (with the password, on a Postgres deployment whose URL carries one),
  `leep-git mirror run --help` its `LEEP_SERVER`, `leep-git import --help`
  and `export --help` their `LEEP_META` and `LEEP_BLOBS`, and
  `leep-soak --help` its `LEEP_TOKEN` and `LEEP_SOAK_POSTGRES_URL`. Every
  clap binary (`leep`, `leep-server`, `leep-git`, `leep-soak`,
  `leep-swarm`, `leep-land-bench`, `leep-perf-compare`) now hides every
  option's environment value, in every subcommand; help shows the
  variable's name only. Guessing which names are secret missed some, so
  none is shown.
- **Fixed.** URLs in these messages are printed with their userinfo
  replaced by `***@`, query values by `***` (keys kept: `?sslmode=***`)
  and the fragment by `#***` (`leep_core::redact`): unsupported or
  malformed meta and blob store URLs (`leep-meta`, `leep-store`, snapshot,
  restore and `repack`), object store errors, the server's readiness log
  line, every error the CLI's HTTP client reports (the server address is
  redacted once, where the client is made, and reqwest's text is
  redacted), the CLI's `auth` and login messages, `leep upgrade`'s
  download messages and file names, the URL of a database `leep-soak`
  keeps, and `leep-mcp`'s start line and the CLI errors it passes on.
  `leep auth login`, `status` and `logout --json` print server addresses
  with the userinfo removed, which still work as `--server` when the
  credential is not in the URL, and `status`'s error states redacted. A
  password holding a raw `/`, `?`, `#` or `@` is redacted in all of these;
  one holding a space is too, except when a URL inside a longer message
  has also lost its `@`, and a space or `&` inside a query value still
  ends what is masked. Postgres connection errors for a bad port and a bad
  option are tested not to repeat the URL; a closed port and an unknown
  host were checked by hand on 2026-12-18 and are not kept as tests (the
  pool retries a refused connection for 30 s, and the DNS lookup can take
  a minute on a CI runner).
- **Docs.** ADR 0131: `leep-core` gets an optional `clap` dependency and a
  `test-support` feature, enabled only by dev-dependencies;
  `scripts/check-test-support.sh` in CI enforces that.
- **Tests.** Each binary's help is read at every depth with `-h` and
  `--help`, every variable any page names (and the CLI's hidden ones) set
  to a sentinel, failing if one is printed. The URL redaction has a
  property test over random passwords, and the store errors are checked
  with a sentinel password.
