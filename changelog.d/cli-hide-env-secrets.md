### `--help` no longer prints credentials from the environment
- **Fixed.** clap shows an option's environment value in its help unless
  told not to, so `leep-server --help` printed the caller's own
  `LEEP_META` (a Postgres URL with its password on every Postgres
  deployment), `leep-git --help` its `LEEP_META`, `LEEP_BLOBS` and
  `LEEP_SERVER`, and `leep-soak --help` its `LEEP_TOKEN` and
  `LEEP_SOAK_POSTGRES_URL`. Every option whose variable can hold a
  credential (a token, or a URL that can carry one) now shows the
  variable's name and not its value; `leep-server`'s `LEEP_BLOBS`,
  `LEEP_ADVERTISE_URL` and `LEEP_PEER_URL_PREFIX` and the CLI's hidden
  `LEEP_SERVER` too.
- **Tests.** Each binary walks its clap command and fails on an option
  whose variable can hold a credential and does not hide its value; and
  reads every help page, subcommands included, with each such variable
  set to a sentinel, failing if one is printed.
