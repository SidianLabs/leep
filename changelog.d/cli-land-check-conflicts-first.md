### A land refused for review says first when it would also conflict
- **Changed.** On a server that lists `land-check-conflicts-first`, a
  `leep land` or `leep land --squash` refused for review asks once, within
  8 seconds, whether the land would also conflict. If it would, the land
  exits 5 and says both: the conflicts, and the refusal for review. It
  says how to fix the conflicts before asking for a review, which would
  not cover the fix (`leep sync` onto the working copy's own target,
  `leep merge REF` onto another), and writes nothing to the working copy.
  If the check fails, is refused as busy or gets no answer, the refusal is
  as before, with one line saying the conflicts were not checked.
  `leep land --check` and `leep land --squash --check` ask for the
  conflicts first too. The leep-mcp tools that land do the same, each with
  its own way to fix the conflicts (a merge is merged again, keeping both
  parents; `leep_land_squash` merges the target into the review ref
  first), and with at most 50 paths and the server's words in a JSON
  object only.
- **Changed.** The server decides that a refusal waits for an approval
  where the review policy makes it, not from its words, which quote paths
  and `OWNERS` lines (ADR 0060, amendment of 2026-12-27).
