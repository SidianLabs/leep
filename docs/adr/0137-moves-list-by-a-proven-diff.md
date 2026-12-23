# 0137. A move builds the target's files from a proven diff
Status: Proposed
Date: 2026-12-23

## Context
Every move of a working copy to another changeset (switch, checkout, sync,
the checkout after a land, reset) started by listing every file of the
target (`GET /v1/files/{id}`, 10,000 paths a page), even when a few files
differed. In a 100,000-file tree that is 10 pages and 15 MB, most of a
switch's 1.4 s locally, and a sync or land that carries uncommitted
changes listed twice (the new base, then the rebased snapshot): 22 pages
for a one-file change (docs/PERFORMANCE.md, "Moves by diff").

The working copy already holds the base's files in `state.json`, and
`GET /v1/diff` gives what changed between two changesets, paged, skipping
equal subtrees, with each side's content, kind and size. The record plus
the diff is the target's listing, if the record is right.

## Decision
- `materialize::target_files(ctx, to)` stands in for the listing wherever
  the working copy's base is known: materialize, reset, `overlay::plan`
  and `move_to`, and the conflict paths of merge, cherry-pick, revert and
  land. It takes the record as a listing, applies
  `GET /v1/diff?from=BASE&to=TO` (one page at most), and uses the result
  only if its root tree, computed by the client (`tree_hash::root_of`,
  `TreeNode` with folders pruned when empty, as the server builds trees),
  equals `to`'s `root_tree` from `GET /v1/log/{to}?limit=1&fields=summary`.
  Otherwise it lists, as before, and says nothing.
- A map that is not a tree, a file beside a folder of the same name at
  any depth, is not proven: built as nodes, the folder's entry would
  replace the file's and hash as the tree without it (`root_of` gives
  `None`).
- The proof covers the whole map, so a record that drifted at any path,
  one the diff touches or not, and a diff answer missing or adding an
  entry, all lead to the listing. The root tree comes from the server's
  record of `to`, never from the diff's answer or from local state.
- `overlay::plan` builds the rebased snapshot's files from the new base's
  (`files_from`), proven against the snapshot's root tree the same way.
- It falls back to the listing without asking when the checkout is
  sparse (its files are not a whole tree, so they cannot be proven) or
  `LEEP_LIST_BY_DIFF=0`. `target_files` also does when there is no base,
  when a checkout or overlay was cut off (`materializing`, `overlaying`)
  and when a merge or pick waits for its commit; `files_from` starts from
  a map just listed or proven, not the record, so it has no such checks.
- It falls back after asking when: the diff or the log entry fails (any
  status, an "indexing" 503 included, or no answer); the diff runs past
  one page (over 10,000 entries, where listing is no longer the main
  cost); an entry's path on either side is not the entry's own; an
  entry's old side is not what the map holds (an early exit before
  hashing); the map is not a tree; the trees differ.
- The proof never waits. Its two requests are each sent once, without the
  client's retries or its wait for a lagging index, and share one limit
  of 10 s, after which it lists. Both are small (14 ms and 67 ms for a
  few files in a 100,000-file tree, localhost and a 50 ms round trip,
  against 1.6 s and 2.4 s for the listing), and a full page of 10,000
  entries, about 3 MB, still fits at about 300 KB/s. A plain log and the
  diff use no index on the server, so an "indexing" answer is not
  expected; were one to come, it lists at once and prints nothing.
- Nothing after the listing changes: the checks for untracked files in
  the way, case collisions, the re-check of every path after the download,
  and the journalled overlay run on the map as they ran on a listing.
- Client only. No API, server or `state.json` change.

## Consequences
- In the 100,000-file tree a switch a few files away, a land on a moved
  branch and a sync with local changes each list nothing; see
  docs/PERFORMANCE.md for the numbers. Hashing the whole map costs about
  60-80 ms per 100,000 paths in a release build.
- A move by diff makes two small requests (the diff and one log entry)
  instead of the listing's pages; a move that falls back makes them too,
  then lists. A proof that fails slowly costs at most 10 s before the
  listing.
- The guards on state are now defence in depth: a record a cut-off run
  left is not the base's tree, so the proof would already refuse it.
- A sparse checkout still lists. Proving it would need the server to
  give a prefix's subtree hash.
- A mismatch is silent. The CLI has no verbose output yet; when it gets
  one, `target_files` is where the fallback would be reported.

## Not chosen
- *Trusting the record without a proof, checking only the diff's old
  sides.* It misses drift at paths the diff does not touch, which today's
  listing repairs.
- *Hashing only the folders on the changed paths.* That proves nothing
  about the rest of the record.
- *A new endpoint.* The diff and the log already give everything needed.
