### Switch and init point reviewers at `leep checkout`
- **Changed.** `leep switch <changeset id>` (full or short) no longer
  suggests creating a branch named after the hash. It says the name is a
  changeset, points at `leep checkout <id>` (which keeps your target ref,
  so a land would go there) and names the branch already at it, if any.
  The exit code stays 4.
- **Changed.** `leep switch` prints its "not in <ref>'s history" note only
  when no branch still reaches the changeset it leaves, so switching
  between two refs' heads is quiet.
- **Fixed.** `leep init --ref <changeset id>` no longer makes an empty
  checkout that would land on a ref named after the hash: it fails (exit 1)
  without creating `.leep` and points at `leep checkout`.
