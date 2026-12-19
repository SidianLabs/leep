### `leep apply` takes a patch into the working files
- **Added.** `leep apply FILE` (or `-`) applies a patch from `leep diff` or
  git (`git diff`, `git format-patch`, with binary files as `GIT binary
  patch` blocks) to the working copy, without the server. A hunk that does
  not fit where it says is looked for nearby, and otherwise written between
  conflict markers that hold the file's text, the patch's expected text and
  its new text; `--check` writes nothing. Any other problem applies nothing.
  The patch is treated as untrusted: paths stay inside the working copy and
  never pass through a symbolic link, and binary content is unpacked only
  up to `--max-binary-mib` (256 by default), the patch read up to
  `--max-patch-mib` (512). Where the file system ignores case, paths that
  differ only in case are refused as one file. The patch is read strictly:
  a line that can be read two ways is refused and named, never guessed,
  and the lines of a block that name its paths, modes and whether a side
  exists must agree (docs/CLI.md, "Applying a patch", lists the cases); a
  hunk whose text is at more than one place other than its own line is a
  conflict, not moved; at most 8,000,000 lines are read. A binary part's
  reverse block must give back the file on disk, a binary delta is checked
  against the file's git blob id from the `index` line, renames that swap or
  cycle files apply, and a deletion kept as it is keeps the file another
  block would add in its place (and the other way round). `--check` refuses
  what the write would, an ignored file or an empty directory in the way
  included.
- **Changed.** A command that writes files (apply, merge, rebase,
  cherry-pick, revert, stash apply, sync, land) and is killed while writing
  now leaves the working copy refusing status, commit, a checkout without
  `--force` and every command that writes files, naming the files, until
  `leep checkout --force BASE` (which discards every uncommitted edit, not
  only those files); before, a killed merge could be committed with one
  parent. The record is written before the first file by every command that
  writes through the same path, not only apply. A killed `leep sync` that
  had snapshotted your edits does not name the snapshot.
- **Changed.** `leep diff` quotes a path with a tab, newline, quote,
  backslash or other control character the way git does, and the paths of
  a `renamed:` line that hold ` -> ` (`leep status` too).
- **Fixed.** `leep diff` no longer ends a line at a lone carriage return,
  so a file holding one diffs and applies line for line as git does.
- **Added.** `leep diff --binary` carries binary files whole and names each
  new or deleted file's mode, so its output applies with `leep apply`.
- **Fixed.** Plain `leep diff` now shows an empty file that is added or
  deleted (it printed nothing for one), and the mode of an executable or
  symbolic link added or deleted, with git's `diff --git` and
  `new file mode`/`deleted file mode` lines; a patch with such a block has
  the header on every block.
