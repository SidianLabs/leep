### `leep land REV` lands a revision with no working copy
- **Added.** `leep land REV --ref REF` lands a revision the server has,
  from anywhere a server and token are set: a CI job or an agent on
  another machine that holds only an id. As any land, the server replays
  it onto the head if the head moved, and a conflict lands nothing (exit
  5). It leaves any working copy alone. Before anything is sent it lists
  what lands with REV (the changesets below it that REF does not have, at
  most 20 by name), and it refuses a REV that shares no history with REF.
- **Added.** `--land-id ID` sends the land under an id the caller keeps
  for the retries of that one land: sent again, it gets the land's
  answer and lands once. When an answer is lost, the error names the
  run's land id; `--json` names it on success too, with `stack`.
