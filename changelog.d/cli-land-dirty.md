### Land while other files are uncommitted
- **Changed.** `leep land` no longer refuses a working copy with uncommitted
  changes. It lands the commits, names the files it leaves out, and carries
  them along when the server rebases the land. A land that conflicts is
  refused before any file changes, and so is one where the only changes are
  uncommitted. `--json` reports them in `uncommitted`.
