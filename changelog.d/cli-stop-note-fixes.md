### Clearer notes after a stop and in auth status, and a check of the file mode before a write
- **Fixed.** When a commit takes in a file that an ignore rule matches, and
  the file was changed after the merge, cherry-pick, revert or restack
  wrote it, the note now says so instead of saying only that the operation
  added it. Paths in the note are printed on one line.
- **Fixed.** Just before a checkout, merge or pick writes a file, it checks
  the file again. A file that has the target's content counts as unchanged
  only if it also has the target's kind, so an exec bit set in the meantime
  is no longer overwritten.
- **Fixed.** When a saved login's server refuses it, `leep auth status`
  names the server `LEEP_EXTRA_HEADERS` were held back for and why
  (`LEEP_SERVER`, this folder's server or the server named), or says that
  they are for no server named. Before, it always said that `LEEP_SERVER`
  named the server, even when it was unset.
