### A land refused for review says first when it would also conflict
- **Changed.** On a server that lists `land-check-conflicts-first`, a
  `leep land` or `leep land --squash` refused for review asks once, within
  8 seconds, whether the land would also conflict. If it would, the land
  exits 5 and says both: the conflicts, and the refusal for review. It
  says how to fix the conflicts before asking for a review, which would
  not cover the fix, and writes nothing to the working copy. With no
  answer, the refusal is as before, with one line saying the conflicts
  were not checked. `leep land --check` and `leep land --squash --check`
  ask for the conflicts first too. `leep_commit_and_land` in leep-mcp does
  the same, with paths and the server's words in a JSON object only.
- **Changed.** The server decides that a refusal waits for an approval
  where the review policy makes it, not from its words, which quote paths
  and `OWNERS` lines (ADR 0060, amendment of 2026-12-27).
