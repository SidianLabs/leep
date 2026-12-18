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
- **Fixed.** These messages now print a URL with its userinfo replaced by
  `***@`, its query values by `***` (keys kept: `?sslmode=***`) and its
  fragment by `#***` (`leep_core::redact`): unsupported or malformed meta
  and blob store URLs (`leep-meta`, `leep-store`, restore and `repack`),
  object store errors, the server's readiness log line, the CLI's login,
  `auth` and token hints, `leep upgrade`'s download messages, the URL of a
  database `leep-soak` keeps, and `leep-mcp`'s start line. A password that
  holds a raw `/`, `?`, `#` or `@` is redacted too. Postgres connection
  errors for a bad port, a closed port, an unknown host or a bad option
  were checked and do not repeat the URL.
- **Docs.** ADR 0131: `leep-core` gets an optional `clap` dependency and a
  `test-support` feature, enabled only by dev-dependencies;
  `scripts/check-test-support.sh` in CI enforces that.
- **Tests.** Each binary's help is read at every depth with `-h` and
  `--help`, every variable any page names (and the CLI's hidden ones) set
  to a sentinel, failing if one is printed. The URL redaction has a
  property test over random passwords, and the store errors are checked
  with a sentinel password.
