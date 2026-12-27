### leep-mcp merges main into a review ref
- **Added.** `leep_merge {ref, from?}` brings another ref (by default
  `main`) into an agent's review ref on the server, as `leep merge` and a
  land on the review ref do: a clean merge of both heads lands at once, a
  ref below `from` moves up to it by a ref update that expects its head,
  and a conflict is reported like a land's and finished with
  `leep_resolve_and_land`, which makes the two-parent merge with the
  resolutions. The resolution's pre-flight check looks only at what the
  agent resolved. A review ref that moves before the merge lands gets the
  merge made again on its new head (a merge is never replayed as a copy).
  A land whose answer was lost is found in the ref's history, a
  `request_id` names one merge only, and a merge refused for review lands
  when the same call comes again after an approval. `main` and private
  review refs are refused by name, and so is a conflict from a server
  that does not report the clean changes with it.
