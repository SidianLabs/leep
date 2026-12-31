### Paging stops on a stuck cursor, and `sync --json` always says `kept`
- **Fixed.** The CLI asked again with whatever cursor a page answered, so
  a server answering the cursor it was asked with kept `log`, `files`,
  `diff`, `search` and `reflog` asking for ever. They now stop with an
  error. An empty page with a new cursor is still followed.
- **Docs.** The exit code table in `docs/CLI.md` says that `search --json`
  exits 0 with an empty `matches`, as ADR 0034 has it.
