### `log`, `show` and `status` keep every name and message on its own line
- **Changed.** `leep log`, `leep show` and `leep status` print control
  characters in file names, commit messages, authors and metadata escaped
  (`\n`, `\u{1b}`), and indent the later lines of a metadata value.
  `--json` output is unchanged.
