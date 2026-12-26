### MCP results say where characters most viewers do not show are
- **Added.** When `leep_read_file`, `leep_diff`, `leep_blame` or a
  conflict report return file text holding control, bidirectional or
  invisible characters, a second content item after the text names the
  lines and the kinds of character, so an agent can mention them when it
  shows such a line to a person. The text itself is unchanged.
  `leep_search` marks such matches with `hidden`, and a conflict report
  gives the note's lines as `hidden` too. The note is at most
  3,300 bytes (docs/MCP.md, "Characters most viewers do not show").
