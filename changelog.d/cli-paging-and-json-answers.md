### Paging stops on a stuck cursor, and `sync --json` always says `kept`
- **Fixed.** The CLI asked again with whatever cursor a page answered, so
  a server answering the cursor it was asked with kept `log`, `files`,
  `diff`, `search` and `reflog` asking for ever. They now stop with an
  error. An empty page with a new cursor is still followed.
- **Fixed.** `leep --json sync` said `kept` (how many uncommitted
  changes it kept) only for a working copy already at the head. Every
  `sync` answer now has it.
- **Docs.** The exit code table in `docs/CLI.md` says that `search --json`
  exits 0 with an empty `matches`, as ADR 0034 has it.
