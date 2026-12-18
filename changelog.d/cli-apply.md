### `leep apply` takes a patch into the working files
- **Added.** `leep apply FILE` (or `-`) applies a patch from `leep diff` or
  git (`git diff`, `git format-patch`, with binary files as `GIT binary
  patch` blocks) to the working copy, without the server. A hunk that does
  not fit where it says is looked for nearby, and otherwise written between
  conflict markers that hold the file's text, the patch's expected text and
  its new text; `--check` writes nothing. Any other problem applies nothing.
  The patch is treated as untrusted: paths stay inside the working copy and
  never pass through a symbolic link, and binary content is unpacked only
  up to `--max-binary-mib` (256 by default).
- **Added.** `leep diff --binary` carries binary files whole and names each
  new or deleted file's mode, so its output applies with `leep apply`.
