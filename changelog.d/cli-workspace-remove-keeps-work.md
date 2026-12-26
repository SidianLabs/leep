### A removed workspace's work is kept
- **Added.** `leep workspace remove --force` keeps a copy of the
  workspace's uncommitted edits, new files and small ignored files (up to
  64 KiB, at most 1000) in the working copy it runs in before anything
  goes, names what it leaves out, and says `kept a copy of N files of
  PATH: leep saved restore N --to DIR`. `--no-keep` keeps none.
- **Added.** `leep saved restore N --to DIR` writes a saved copy into a new
  or empty folder instead of the working copy.
- **Fixed.** A saved copy that cannot be removed whole (a file it may not
  delete) is no longer left half there, without its manifest: `leep saved
  delete` and aging out rename it to a `tmp-` folder first, which the next
  command removes once it may.
