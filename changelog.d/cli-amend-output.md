### `leep amend` prints one line on a terminal
- **Fixed.** `leep amend` no longer prints the bare 64-hex changeset id on
  a terminal before `amended OLD -> NEW (N files)`. Like `leep commit`, it
  prints the id on stdout only when stdout is not a terminal, so
  `id=$(leep amend ...)` keeps working; `--json` output is unchanged.
