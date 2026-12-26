# 0146. Keep a copy of the work a command discards
Status: Accepted
Date: 2026-12-26

## Context
Several commands throw away uncommitted work that is in no commit and no
stash: `restore PATH` and `restore --source`, the aborts of `merge`,
`cherry-pick`, `revert` and `restack`, `resolve --ours|--theirs`,
`checkout --force`, `reset --hard --force` and `workspace remove --force`.
Since "Discarded work is named" they say which paths go, but the bytes are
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
  stops before it writes anything, naming `leep saved delete` in its
  hint. There is no general `--no-keep`; only `workspace remove --force`
  gets one, because people run it to free a full disk.
- Folders are 0700 and files 0600 on Unix (on Windows they inherit
  `.leep`'s ACL), so a kept file is never more readable than the working
  copy that held it.
- Limits: 50 entries, 512 MiB together, 64 MiB a file, 30 days. A file
  over 64 MiB is named as not kept before the first write. Past a limit
  the oldest entries go, but only after the new one is in place and never
  the one just made; an entry alone over 512 MiB leaves out its largest
  files, each named. Numbers are never reused (`.leep/saved/last`).
- The older `<seconds>-<pid>/` folders exist because an apply or a
  rollback failed and may be the only copy. They are listed, shown and
  deleted, but never aged out or counted, and `saved restore` refuses
  them with a hint to copy the files back by hand.
- The file is read through one open handle and its size, mtime and hash
  recorded. Just before the command writes a path, it compares the file
  on disk with what was kept and stops if it differs. The window left is
  the time between that check and the write itself, a few system calls;
  an edit made in it is lost as it was before this change. A link is kept
  as its target text and never followed.
- `leep saved` lists entries newest first; `show N` lists the files;
  `restore N [PATH...]` writes files back where the path is missing,
  clean or already holds the copy, and refuses on a path holding other
  uncommitted work unless `--force`, which keeps that work as a new entry
  first. It is as careful as a checkout: a manifest from disk is not
  trusted (an absolute path, `..`, `.leep` or `.git` is refused), nothing
  is written through a link or outside the root, and every copy is
  checked against its hash. `delete N|--all` removes entries.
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
- The store and `leep saved` land first; the hooks in the discarding
  commands follow, and the one in `workspace remove` last.
