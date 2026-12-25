### `leep diff` prints what `git diff` prints
- **Changed.** `leep diff`, `leep show -p` and `leep review show --diff`
  print every file as `git diff -M` does (ADR 0142): a `diff --git` line,
  git's header lines (`old mode`/`new mode`, `new file mode`, `deleted file
  mode`, `similarity index`, `rename from`/`rename to`) and an `index` line
  of git blob ids, so `git apply` takes the patch. The `renamed:` and `mode
  change` lines are gone from diff text; `leep apply` still reads patches
  that have them. A file that became a symbolic link, or back, is a delete
  and an add; `--binary` writes full ids on its binary blocks.
- **Added.** `leep diff --json --patch` adds the patch text as `patch`, for
  a revision (beside the server's answer) and for the working copy.
- **Changed.** An exact rename or a change of mode only downloads no
  content to print.
- **Changed.** A quoted path in a patch header writes the bell, backspace,
  vertical tab and form feed as git does (`\a`, `\b`, `\v`, `\f`), not in
  octal.
