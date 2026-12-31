### Paging stops on a stuck cursor, and `sync --json` always says `kept`
- **Fixed.** The CLI asked again with whatever cursor a page answered, so
  a server answering the cursor it was asked with kept `log`, `files`,
  `diff`, `search` and `reflog` asking for ever. They now stop with an
  error. An empty page with a new cursor is still followed. `restack`'s
  walk down a stack now counts the entries it is sent, not the distinct
  ones, so pages that repeat no longer keep it asking, and the review
  request listings stop when the next cursor is not an older request.
- **Fixed.** `leep --json sync` said `kept` (how many uncommitted
  changes it kept) only for a working copy already at the head. Every
  `sync` answer for a sync that ran now has it. The answer of a sync that
  stops at the conflicts of an earlier, cut-off sync it finished does
  not: that one says what the finished sync wrote and kept by path.
- **Docs.** The exit code table in `docs/CLI.md` says that `search --json`
  exits 0 with an empty `matches`, as ADR 0034 has it.
