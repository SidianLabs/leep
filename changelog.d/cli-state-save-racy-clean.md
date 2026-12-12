### Same-size edits right after a land, sync, switch or reset are no longer missed
- **Fixed.** A command that writes files and then saves `.leep/state.json`
  more than once (`land` after the checkout it runs, `land` and `sync` with
  conflicts) could drop the "racily clean" marks of the first save, so a
  same-size edit made in the same timestamp tick as the CLI's write still
  went unseen by `status` and `commit`. The marks are now kept by every
  save.
- **Fixed.** `reset --soft` and a `sync` or `land` that rewrites files
  recorded them with mtime 0 to force a rehash, which a file whose mtime is
  the epoch (archives built with `SOURCE_DATE_EPOCH=0`) matched, hiding a
  same-size difference. They now use the same mark as the racy-clean check,
  which no file can carry.
