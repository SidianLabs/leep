# 0146. Keep a copy of the work a command discards
Status: Accepted
Date: 2026-12-26

## Context
Several commands throw away uncommitted work that is in no commit and no
stash: `restore PATH` and `restore --source`, the aborts of `merge`,
`cherry-pick`, `revert` and `restack`, `resolve --ours|--theirs`,
`checkout --force`, `reset --hard --force` and `workspace remove --force`,
which throws away a whole working copy. Since "Discarded work is named" they say which paths go, but the bytes are
gone. `restore PATH` and the aborts need no flag, and agents run them
freely. Only `apply` and overlay rollbacks kept anything, in
`.leep/saved/<seconds>-<pid>/`, and `apply` deletes those copies when it
succeeds.

The copies must never leave the machine: a kept `.env` is a secret. Stash
uploads to the server. The blob cache is machine-wide, written readable to
others, shared across working copies and pruned by its own rules, so a
copy there could not be promised private or really deleted.

## Decision
- A command about to discard a file's uncommitted content keeps a copy
  first, in `.leep/saved/<N>/`: `manifest.json` and `files/0001`, ...
  (FORMATS.md, "Saved copies"). Files are numbered, not named by path, so
  case folding, long paths and names Windows reserves never matter. The
  manifest holds the command's name (never its arguments, which can hold
  a message), the base and target, and each file's path, kind, mode,
  size, hash and whether it was overwritten or deleted.
- The entry is written in `tmp-<pid>-<n>/`, each file synced, the manifest
  last, then renamed to `<N>`; only then does the command make its first
  write. If the copy cannot be made (a full disk, permissions, a link
  where a folder should be), the temporary folder goes and the command
  stops before it writes anything; its hint names `leep saved delete`
  only when space ran out. Only `workspace remove --force` has a
  `--no-keep`, named in that hint, because people run it to free a full
  disk.
- A command that fails after its copy (a refused write, a full disk, a
  state it cannot save) names the copy with its error, on stderr and as
  `saved` in the `--json` error, next to `discarded`: whatever it fails
  on, the entry was written, and only the error says where.
- Folders are 0700 and files 0600 on Unix (on Windows they inherit
  `.leep`'s ACL), so a kept file is never more readable than the working
  copy that held it.
- Limits: 50 entries, 512 MiB together, 64 MiB a file, 30 days. A file
  over 64 MiB is named as not kept before the first write. `restore`,
  `resolve` and the four aborts, which need no `--force`, then stop unless
  given `--discard-unkept`; `checkout --force` and `reset --hard --force`
  go on. Past a limit
  the oldest entries go, but only after the new one is in place, never
  the one just made and never one the command reads from (`saved restore
  N --force` keeps N); the command says which went, in one line and as
  `aged_out` in `saved`. An entry alone over 512 MiB leaves out its
  largest files, each named. Numbers are never reused
  (`.leep/saved/last`).
- The older `<seconds>-<pid>/` folders exist because an apply or a
  rollback failed and may be the only copy. They are listed, shown and
  deleted, but never aged out or counted, and `saved restore` refuses
  them with a hint to copy the files back by hand.
- What is kept is decided from sizes (lstat, never through a link)
  before anything is read, so a refusal costs nothing. Each file is then
  copied in pieces from one handle opened without following a link,
  hashing as it goes; one that grows past 64 MiB meanwhile fails the keep.
  The copies are synced eight at a time before the manifest: one by one,
  5,000 small files took 2.3 s in a debug build on Linux, and 0.75 s eight
  at a time (on macOS each sync is a full flush, so the gain is larger).
- Each path's size, mtime, hash and executable bit (or that nothing was
  there) are recorded with the copy. Just before the command writes a path, it looks
  again and stops if the path differs, naming what it already wrote. The
  window left is the time between that look and the write itself, a few
  system calls; an edit made in it is lost as it was before this change.
  A link is kept as its target and never followed; one whose target is
  not UTF-8 is named as not kept.
- An entry that cannot be read (a manifest that does not parse, another
  version, a copy missing or not the size the manifest gives) is never
  aged out or pushed out and is not counted: it may be the only copy.
  Sizes for the limits are taken from the files on disk. `.leep/saved`
  itself is never used through a link.
- `leep saved` lists entries newest first; `show N` lists the files;
  `restore N [PATH...]` writes files back where the path is missing,
  clean or already holds the copy, and refuses on a path holding other
  uncommitted work unless `--force`, which keeps that work as a new entry
  first. It is as careful as a checkout: a manifest from disk is not
  trusted (an absolute path, `..`, `.leep` or `.git` is refused), nothing
  is written through a link or outside the root, and every copy is
  checked against its hash. `delete N...|--all` removes entries, each
  named one looked up before any is deleted.
- Each discarding command ends with one line, `kept a copy of N
  discarded file(s): leep saved restore N`, and its `--json` gains one
  `saved` field with the entry and the paths not kept.

## Consequences
- Nothing is sent to the server: status never walks `.leep`, so a kept
  file cannot be committed, uploaded or cached.
- A discarding command costs reading and writing the files it discards
  and one sync per entry; status already ran and holds the hashes.
- `delete` unlinks; on a copy-on-write file system or an SSD that does not
  overwrite the blocks, as with any `rm`.
- An older leep in the same working copy ignores the numbered entries and
  keeps nothing; its `apply` still deletes only its own folder.
- `stash` keeps no copy (its work is on the server already); a new
  caller of `restore::discard` must say whether it keeps one.
- The store and `leep saved` land first, then the hooks in the
  discarding commands.

## `workspace remove`, a later step
`workspace remove --force` deletes a whole working copy, so it keeps
what exists only there before anything goes, in the working copy it runs
in (under that one's lock, which the command otherwise does not take):
the uncommitted edits and new files, and the files leep does not track
(ignored, or outside a sparse copy's prefixes) up to 64 KiB, at most
1,000, shallowest first. Build output and dependency folders are what that
leaves out. What is not kept (larger or later untracked files, names that
are not UTF-8, files over 64 MiB) is named on stderr before anything is
removed, and the entry lists up to 1,000 of them. The manifest records the
folder (FORMATS.md, `folder`), and `leep saved restore N --to DIR` writes
the files into DIR, a new or empty folder outside `.leep` (inside a
working copy they are new files there), never over a file. A manifest
naming one path below another of the copy (a link `x` and a file `x/y`)
is refused. Names are compared exactly, since `Build` beside `build/` is
an honest copy where the disk keeps case; where it ignores case, `--to`
makes links after files, so such a link fails as already there.
- After the copy, the folder is moved out of sight and looked at again,
  as without `--force`: a file changed since it was looked at puts the
  folder back, naming the file and the entry already kept; run it again.
  With `--no-keep` nothing is compared. The copies the removed workspace kept
of its own work go with it: one line on stderr counts them before
anything goes and says to bring them out with `--to` from inside it.

## Amendment, 2026-12-28: an abort keeps only what the user wrote
The aborts of `merge`, `cherry-pick` and `revert` kept a copy of every path
they put back, and named each as discarded. The operation's own writes went
the same way: an abort with no edit of the user's said that two changes were
discarded and filled `leep saved` with the conflict markers it had written
itself, which reads as lost work. The operation records each path it writes,
with the content and kind, before its first write (`wrote`, `wrote_kinds`).
So the abort now tells the two apart. A path that holds exactly what the
operation recorded writing there is the operation's own: the abort puts it back
without a copy and names it on a line of its own (`undone_paths` in `--json`).
Any other path it puts back holds something the user wrote since: the abort
names that path as discarded and keeps a copy of it, as before. A rerun after a
cut-off abort takes the first run's list. That list is saved before the first
run's first write, and now holds only the user's paths. A stop recorded by an
older leep has no record of what it wrote, so every path counts as the user's,
as before: the abort never drops a copy when it cannot be sure. For the same
reason a path whose kind was not recorded (`wrote` without `wrote_kinds`)
counts as the user's, as a mode change cannot be told from the operation's
write, and so does a file found, on a disk that ignores case, only under
another spelling: the rename is the user's. A path the user deleted is named
as discarded and has nothing to copy.
