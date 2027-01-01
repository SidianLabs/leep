### leep-mcp gives a file's text as a content item of its own
- **Changed.** `leep_read_file` answers with the file's text alone, byte
  for byte, in its first content item. The notes on a cut file, a link
  and a binary file come in items after it, with `_meta.leep_file` (kind,
  size, shown bytes, truncated) for programs. A client that writes the
  first item back lands the file unchanged. A link's first item is now
  the path it points to alone, no longer starting with `[symlink to]`,
  and a binary file's first item is empty, with the `[binary: ...]` note
  in the next item.
- **Changed.** Notices, and the word that the build is older than the
  server, come in a content item of their own after every tool's answer,
  error answers included, not inside its text. The structured `notices`
  list is unchanged (ADR 0096 amendment of 2027-01-01). A client that
  reads only the first content item no longer sees notices: read every
  item, or the structured `notices`.
- **Changed.** `leep_land_squash` repeated after a lost answer says
  `already_landed`, with `landed_as`, when the target has the squash this
  request made. `nothing_to_land` stays for a target that has the files
  for another reason.
- **Changed.** A land whose files are all as the target had them says
  `nothing_changed` and `LANDED, BUT NOTHING CHANGED`, and its
  `files_changed` counts what the landed changeset changes, asked within
  1 s without waiting for a busy server; past that, or above 1,000 files
  sent, it stays the count of files sent. `leep_show` counts what the
  changeset changes too.
