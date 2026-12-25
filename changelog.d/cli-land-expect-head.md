### `leep land` can land only on the head you checked
- **Added.** `leep land REV --ref REF --expect-head ID` lands REV only if
  REF's head is ID, compared by the server in the same step as the land
  (ADR 0141); `--expect-parent` expects REV's first parent, so the land is
  a fast-forward of exactly what was checked, and `--expect-head absent`
  (with `--create`) only a missing ref. It works outside a working copy
  and never touches one. A head that moved exits 5 with `server_code`
  `head_moved` in `--json`; a server without the route is exit 1, and the
  land is never sent to `POST /v1/land` instead.
- **Added.** `leep land --squash` takes `--expect-head` and
  `--expect-parent` too, and `--check` checks them.
  A squash whose answer was lost is sent again under its kept land id,
  and says so when the land it sent earlier had not named the head.
  After an attempt that got no answer, a refused redirect, a 503 refusal
  or a server without the route says the outcome is unknown and keeps the
  land id, instead of saying nothing landed.
