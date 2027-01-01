### leep-mcp gives a file's text as a content item of its own
- **Changed.** `leep_read_file` answers with the file's text alone, byte
  for byte, in its first content item. The notes on a cut file, a link
  and a binary file come in items after it, with `_meta.leep_file` (kind,
  size, shown bytes, truncated) for programs. A client that writes the
  first item back lands the file unchanged.
- **Changed.** Notices, and the word that the build is older than the
  server, come in a content item of their own after every tool's answer,
  error answers included, not inside its text. The structured `notices`
  list is unchanged (ADR 0096 amendment of 2027-01-01).
- **Changed.** `leep_land_squash` repeated after a lost answer says
  `already_landed`, with `landed_as`, when the target has the squash this
  request made. `nothing_to_land` stays for a target that has the files
  for another reason.
- **Changed.** A land whose files are all as the target had them says
  `nothing_changed` and `LANDED, BUT NOTHING CHANGED`, and its
  `files_changed` counts what the landed changeset changes. `leep_show`
  counts the same way.
