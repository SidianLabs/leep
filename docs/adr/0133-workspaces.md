# 0133. Workspaces: more working copies of one repository
Status: Accepted
Date: 2026-12-23

## Context
Several agents on one machine each need their own files on their own
branch. One working copy shared between them mixes their edits even with
the working copy lock (ADR 0132), and a fresh `leep init` or `leep clone`
per agent has to be told the server, the sparse paths and the settings
again, and starts no session of its own.

## Decision
`leep workspace add [PATH] [-c NAME [--at REV] | -b NAME]` makes a new
working copy from the one it runs in.

- **Branch.** `-c` creates the branch on the server (at this working
  copy's base, or `--at`); `-b` takes an existing one; with neither, the
  same ref as this working copy (agents landing on `main` from their own
  folders is normal). The branch is always printed.
- **Folder.** PATH must not exist, and must not be inside a working copy
  (whose status would list it). The default is beside the origin,
  `<origin>-<branch with / as ->`. The folder is filled in a staging
  folder beside it (`clone::make_stage`) and renamed into place, so a
  failure leaves no folder and no link; a branch `-c` already created
  stays, and the error says so.
- **Carried over:** the server URL (refused, without printing it, when it
  holds a user name or password), the sparse prefixes (`--prefix`
  replaces them, `--full` drops them), `author`, the `commit` and `land`
  settings, and the private mark (`leep private on`), written before the
  folder is renamed into place, so no command ever runs there unmarked.
  In a private checkout `-c` is refused, as it writes to the server.
- **Never carried over:** a token. Not one kept in `.leep/config.json`, and
  not the agent environment's token file (`.leep/agent.json`), so the new
  folder never shares another agent's identity. When the origin has an
  agent token, `add` says (and `--json` says, `agent_token_not_copied`,
  `token_source`) that the new folder falls back to `LEEP_TOKEN` or the
  stored login, which may be a person's with wider access. How a token is
  chosen does not change.
- **Session.** Every new folder gets a fresh session key (`--session KEY`
  gives one) in its `.leep/agent.json`, which every `leep` command run
  there reads (the agent environment, `leep env`). A child process cannot set
  `LEEP_AGENT_SESSION` in its parent's shell, and it need not: the folder
  carries the key. An exported `LEEP_AGENT_SESSION` still wins over the
  file, so `add` warns when the caller's differs. `--json` returns the key
  for an orchestrator to pass to the agent it starts.
- **Links.** The new folder's `.leep/workspace.json` names the origin, and
  the origin's `.leep/workspaces.json` lists it. They are local files
  beside `state.json`; nothing on the server, and no persisted format of
  the repository, changes. A workspace made from a workspace links to the
  same origin. The list is changed under the origin's working copy lock;
  no command holds two working copy locks at once. Each entry records the
  ref `add` made the folder on (`made_for`, optional: lists written
  before it lack it), so `workspace list` can say when a squash land has
  moved a folder named for its branch onto `main`.

`leep workspace list` shows the origin and its workspaces: path, ref, base,
and whether each has uncommitted changes, without waiting for a command at
work in one (`busy`). It makes no request.

`leep workspace remove PATH` deletes a workspace, in this order:

1. It refuses, even with `--force`, a folder that is not linked both ways
   (its link names an origin whose list holds it, both resolved through
   symbolic links), the origin, and the folder it runs in.
2. It takes the folder's lock exclusive. Where locks do not work it
   refuses without `--force`: a deletion must not run beside a command.
   Then it checks the links again, as they may have changed while it
   waited.
3. It lists every file in the folder, with size and mtime, not following
   links. A working copy nested inside (`.leep` in a subfolder) or a folder
   on another device (a mounted file system; Unix compares `st_dev`) is
   refused, even with `--force`, and named. A bind mount of the same file
   system is not detected; on Windows a volume mounted in a folder is a
   reparse point, which is not followed, like a junction or a link.
4. Without `--force` it refuses while the folder holds work that exists
   nowhere else: uncommitted changes, conflicts or an operation in
   progress, a bisect, stashes, commits a switch left on no branch, files
   leep does not track (ignored or outside its paths, such as `.env`; a
   few are named), or a base that has not landed on its branch or on the
   origin's ref (also when that branch is gone from the server, or the
   server cannot be asked).
5. It renames the folder to a hidden name beside it, holding the lock. If
   that fails (Windows will not move a folder with a file open in it) it
   lets go of the lock and tries once more; if that fails too, it refuses
   and the folder is as it was. Nothing is ever deleted in place.
6. It lists the files again in the hidden folder. Without `--force`, any
   difference from step 3 (an editor's save while the server was asked)
   puts the folder back and refuses, naming the files; a nested working
   copy or mount puts it back even with `--force`.
7. It removes the folder from the origin's list; if the origin is busy, it
   puts the folder back and refuses.
8. It deletes the hidden folder. If that stops part way, the message names
   the hidden folder's full path. If the folder cannot be put back in
   steps 6 or 7, the message says where it is, and nothing is deleted.
9. It ends the folder's session on the server only if `add` made its key
   (kept in `workspace.json` as `generated_session`); a key given with
   `--session` may be another folder's too. Never from or for a private
   checkout. It never deletes a server ref.

## Consequences
- An orchestrator starts N agents with `leep workspace add --json` N
  times, no token handling and no shell environment needed.
- The workspaces share the object cache, so a new one downloads only what
  the cache lacks.
- A workspace moved or deleted by hand shows as `missing` in the list; the
  origin's list keeps it until removed by hand from `workspaces.json`.
