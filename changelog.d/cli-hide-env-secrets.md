### `--help` and store URL errors no longer print credentials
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
- **Fixed.** An unsupported or malformed store URL is named in its error
  with its userinfo and query replaced (`postgres://***@host/db?***`), in
  `leep-meta`, `leep-store` and the CLI's login (`leep_core::redact::url`).
  Postgres connection errors for a bad port, an unknown host or a closed
  port were checked and do not repeat the URL.
- **Tests.** Each binary's help is read at every depth with `-h` and
  `--help`, every variable any page names (and the CLI's hidden ones) set
  to a sentinel, failing if one is printed. The store errors are checked
  with a sentinel password.
