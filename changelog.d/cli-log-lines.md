### The history of a range of lines
- **Added.** `leep log -L START,END:FILE` (or `START,+N:FILE`, or
  `:NAME:FILE` for a Rust item by name) lists the changesets that changed
  those lines, newest first, across renames and merged branches, each with
  `leep log`'s header and the range's part of its diff in the `leep diff`
  format. `-n` counts entries, `--json` gives each entry's ranges and
  patch, and a server without the feature is refused (ADR 0144).
