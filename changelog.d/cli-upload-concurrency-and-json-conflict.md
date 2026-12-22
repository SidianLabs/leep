### Commits upload 32 files at once, and a conflicted land prints one document
- **Changed.** `commit`, `amend`, `sync` and `stash` upload new files 32 at
  a time by default (`LEEP_UPLOAD_JOBS`, was 8), as checkouts download them:
  a 500-file commit over a 50 ms round trip took 1.2 s instead of 3.9 s. A
  server that caps a token's requests in flight lower answers some uploads
  with `429`. Each round of those halves the number, and the refused file is
  sent again after the stated pause (up to 8 tries), where it used to fail
  the commit.
- **Fixed.** A `leep land` answered with conflicts writes them into the
  working copy before printing. If it cannot, as when the connection drops
  while fetching the files, `--json` prints one document (the error, exit 3)
  instead of the conflict answer followed by the error. Every file is now
  fetched before the first write, so the working copy stays as it was, and
  the hint says that nothing landed and to run `leep land` again.
- **Tests.** `the_earliest_failure_wins_and_later_items_do_not_start` failed
  about 5 runs in 100: the other threads could finish all 1,000 instant items
  before the failing one set its stop flag. Each item now takes 0.5 ms.
