### A killed sync or land is finished by running it again
- **Changed.** A `leep sync` or `leep land` killed while it carries
  uncommitted changes onto a new base records where it was going, so
  running the same command again finishes the write instead of refusing.
  Every file it listed must hold what it held before or what it was
  writing; one changed since is kept with `leep saved` first, and any other
  change made since stays uncommitted. A rerun `land` sends nothing.
- **Added.** `leep sync --abort` goes back to the old base with the
  uncommitted changes as they were, under the same rule.
- **Changed.** A sync of a clean copy, or a land's move of one, cut off
  part way is finished by running it again too.
- **Changed.** A file changed after the kill (bytes, exec bit, a link) is
  kept before it is written; one deleted since is written again and named;
  a folder in its place stops the rerun before any write. With `--json`
  the sync's answer says what was finished and kept (`cut_off`).
- **Changed.** The refusal and a `checkout --force` that drops the record
  name the snapshot. When the server no longer has it, the rerun and
  `--abort` say so and write nothing.
- **Changed.** The refusal after a cut-off write names at most ten files
  and how many more, and says that `checkout --force` keeps a copy of what
  it drops (`leep saved`).
- **Tests.** Kills at the first, a middle and the last file of a 20-file
  sync with changes carried; files changed after the kill; the ref moving
  before the rerun; abort, and an abort killed; a state without the record;
  a sparse copy; a clean copy; a land's move, landed once; an edit between
  the rerun's look and its write; a rerun killed; an exec bit, a link, a
  folder and a deletion after the kill; the JSON answer; a snapshot the
  server no longer has.
