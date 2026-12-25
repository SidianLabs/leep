### The `leep diff` format has one section
- **Docs.** docs/CLI.md, "The diff format", describes what `leep diff`,
  `leep show -p` and `leep review show --diff` print, line by line, with
  an example of each kind of change, what may change between versions,
  and what `--json` and `--stat` hold. A test checks each example against
  what `leep diff` prints, `git apply --check` and `leep apply`.
