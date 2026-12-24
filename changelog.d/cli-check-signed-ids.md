### What `--sign` signs is checked first
- **Fixed.** Before `--sign` signs a changeset, leep checks the id it signs.
  For a commit, amend or new squash, the id must be the one leep computes
  from the changeset it sent. A merge that the server made is fetched and
  hashed again, and must have the parents, author, time, message and
  metadata that were sent. A cherry-pick or revert must keep the author,
  time, message and metadata of what it copies, adding only the name of
  what it copies, and change no other path. A squash sent again must hold
  the branch's changes, with this command's author and message. Otherwise
  nothing is signed. `docs/CLI.md`, "Signing changesets", says what is not
  checked.
