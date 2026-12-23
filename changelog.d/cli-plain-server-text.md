### Text from the server is shown plainly
- **Changed.** Text the CLI shows from the server, such as error messages,
  ref, review and identity names, authors and one-line commit subjects,
  shows control characters and the bidirectional overrides and isolates
  escaped (`\u{1b}`, `\r`, `\u{202e}`), so it stays on its line and reads
  in order. A server error of several lines, such as a proxy's page, has its
  lines after the first indented, and a page that is not Leep's own error
  shows at most 20 lines and 4 KiB, then says how much was left out.
  Commit subjects, comments and search results keep the marks ordinary
  Hebrew and Arabic text uses (U+200E, U+200F, U+061C); names show them
  escaped, so two names cannot look alike. Multi-line comments keep their line
  breaks and tabs. `leep search` shows its matched lines the same way,
  keeping one carriage return at the end of a line, and `leep upgrade`
  the release manifest's names, the download's address and checksum, and
  what a downloaded binary printed.
  File contents, diffs and `--json` data are unchanged,
  except that a `--json` error's `message` shows such characters escaped.
  Ordinary text in any language prints as before.
- **Docs.** `LEEP_GITHUB_URL` is in the table of environment variables.
