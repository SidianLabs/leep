### `leep diff --functions` lists the functions a change touches
- **Added.** `leep diff --functions` prints, for each changed file, the
  items (functions, impl blocks, types, modules) its changed lines fall in,
  as `added`, `deleted` or `changed`, with their path
  (`impl Client > fn run`); with `--stat` under each file's line, and with
  `--json` as `functions`, with each hunk's items beside its `@@` numbers.
  Rust only, read with a parser: every other file, and one too large or too
  deeply nested to read safely, says `unknown` and why (ADR 0143).
