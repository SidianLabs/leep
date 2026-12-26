### A folder leep cannot read no longer counts its files as deleted
- **Fixed.** When a folder in the working copy could not be listed (for
  example after `chmod 000`), `leep status` showed every tracked file in
  it as deleted, without a warning, and `leep commit` recorded those
  deletions along with the change you meant to commit. A tracked file
  that could not be read stopped the command with an error that did not
  name it. Now any path leep cannot look at stops `status`, `commit`,
  `land` and the other commands that scan the working copy, naming up to
  twenty such paths and how to make them readable. An untracked folder
  that cannot be listed gets a warning naming it, an untracked file that
  cannot be read is listed by `status` and refused by `commit`, and
  ignored ones are not mentioned. If you committed while a folder was
  unreadable, check those commits: `leep show ID` marks each deleted file
  with `D`. The files are still on disk, so once the folder is readable
  again `leep status` lists them as new (`A`), and a commit records them
  again.
