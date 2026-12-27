### Approving a tip alone says what is left below it
- **Changed.** `leep review approve ID` without `--ref` or a request
  approves that changeset alone. When a land of it would add changesets
  below it that are not approved, it now says that it approved the tip
  and not the branch, names those changesets (five at most) and the
  command with `--ref` that approves them too, instead of "now approved".
  `--json` adds `unapproved_below`.
- **Changed.** A `leep land --squash` refused for review names the
  branch's changesets that are not approved and `leep review approve HEAD
  --ref REF`, after which the squash lands on the branch's reviews.
  `--json` adds `branch_unapproved` to the error.
- **Tests.** One and three commits; with `--ref`, with a request, on a
  ref that needs no review, and with a failed lookup; at server level the
  squash of a branch main moved past, with all or only the tip approved;
  end to end, the three-commit branch with its tip approved alone.
