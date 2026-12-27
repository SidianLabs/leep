### resolve --into and diffs download as a checkout does
- **Fixed.** `resolve --into`, and the diffs that print files' content
  (`diff`, `show -p` and `--stat`, `review show --diff`), read each file
  with one try, so a server that failed once stopped them. They now
  download it with the tries, the wait through an outage and the error of
  a checkout, which names the file. A diff of revisions downloads its
  files together, up to `LEEP_DOWNLOAD_JOBS` at a time, and a server that
  is away costs it one wait, not one per file; it no longer holds the
  working copy's lock while it downloads. When `resolve --into` cannot
  read a side, nothing in the working copy changes and the conflict stays
  open.
- **Fixed.** A 404 from a proxy in front of the server, rather than from
  the server itself, no longer names a file as missing from the server.
