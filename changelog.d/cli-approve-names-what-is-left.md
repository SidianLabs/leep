### Approving a tip alone says what is left below it
- **Changed.** `leep review approve ID` without `--ref` or a request
  approves that changeset alone. When a land of it would add changesets
  below it that are not approved, it now names them (five at most) and
  the command with `--ref` that approves them too. It says that the tip
  itself is approved only when its status says so; otherwise it keeps
  the usual lines about the tip. Changesets no approval clears, rejected
  by another reviewer or refused by the ref, are named apart. The look
  takes at most a few seconds; past that it says they were not checked.
  `--json` adds `unapproved_below`.
- **Changed.** A `leep land --squash` refused for review names the
  branch's changesets that are not approved, the author's `leep review
  request HEAD --ref REF` and the reviewer's `leep review approve HEAD
  --ref REF`, after which the squash lands on the branch's reviews, and
  apart those no approval clears (the squash then waits for them too). `--json` adds `branch_unapproved` to
  the error.
- **Tests.** One and three commits; with `--ref`, with a request, on a
  ref that needs no review, with a failed lookup, a tip still waiting for
  an owner, a failed review status, rejected and refused changesets, and
  a slow server; at server level the squash of a branch main moved past,
  with all or only the tip approved; end to end, the three-commit branch
  with its tip approved alone and the printed commands run as printed.
