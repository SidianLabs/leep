### `leep workspace`: a folder per agent
- **Added.** `leep workspace add [PATH] [-c NAME | -b NAME]` makes another
  working copy of the repository beside the one you are in, on its own
  branch and with its own agent session key, sharing the object cache. It
  carries over the server, the sparse paths, the author and the private
  mark, never a token, and says when the new folder will fall back to
  `LEEP_TOKEN` or your login. `leep workspace list` shows them;
  `leep workspace remove PATH` deletes one, refusing while it holds
  uncommitted changes, ignored or untracked files, stashes or commits that
  have not landed, and never touching a folder `add` did not make.
