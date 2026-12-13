### Faster checkouts and plain Windows paths
- **Changed.** `leep init` lists the target's files once instead of twice:
  one request fewer on every fresh checkout.
- **Fixed.** On Windows, working-copy paths are shown as typed
  (`C:\work\repo`, `\\server\share\repo`) instead of the `\\?\` form, in
  messages, errors and JSON; long paths keep working. Path arguments to
  `diff`, `restore` and `resolve` may use `\` and may be absolute.
- **Fixed.** On a file system that ignores case (Windows, macOS),
  `leep status` no longer reports a delete and an add for files whose
  directory a checkout spelled in another case (`Docs/a.md` and
  `docs/b.md`), and a checkout warns about repository files that differ
  only in case, which such a file system keeps as one.
- **Tests.** Blob batch auth matches a single blob GET; cached blobs are
  never asked for; `init` lists once; Windows path simplification; case
  folding; line endings never read as a change.
