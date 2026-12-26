### A folder leep cannot read no longer counts its files as deleted
- **Fixed.** When a folder in the working copy could not be listed (for
  example after `chmod 000`), `leep status` showed every tracked file in
  it as deleted, without a warning, and `leep commit` recorded those
  deletions along with the change you meant to commit. A tracked file
  that could not be read stopped the command with an error that did not
  name it, and a root `.gitignore` or `.leepignore` that could not be read
  was skipped, so the files it keeps out (a `.env`, say) counted as new.
  Now a tracked path that cannot be looked at, or an ignore file that
  cannot be read, stops every command that scans the working copy, naming
  up to twenty such paths and the ways out: make them readable, or
  rename them aside and run `leep restore PATH` (on macOS, for a folder,
  only the first: macOS does not rename a folder you cannot write to). An untracked folder that cannot be
  listed gets a warning naming it; an untracked file that cannot be read
  is listed by `status` and refused by `commit`, `amend` and `stash`;
  ignored ones are not mentioned. If you committed while a folder was
  unreadable, check those commits: `leep show ID` marks each deleted file
  with `D`. The files are still on disk, so once the folder is readable
  again `leep status` lists them as new (`A`), and a commit records them
  again.
