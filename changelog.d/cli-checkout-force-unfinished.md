### A forced checkout after a killed one removes the files that one wrote
- **Fixed.** After a `leep checkout` killed part way (a crash, `kill -9`),
  `leep checkout --force` or `leep reset --hard --force` of another
  changeset kept the files the killed run had written of its own target
  and the new one lacks, as untracked files the next commit would add. It
  now removes each that holds what that target has, content and kind, and
  names them with the changeset to read them back from; one that differs is
  kept and named (twenty in the text; `--json` lists every one in
  `cut_off_removed` and `cut_off_kept`). If that target cannot be listed
  any more, a warning says its files may still be there.
  On a disk that ignores case (macOS, Windows), a file it wrote under
  another spelling of one of the new target's files goes too, and the new
  target's file is written under its own spelling, so the next commit
  records no rename; a folder that still holds other files keeps the
  spelling it has, as after any checkout.
