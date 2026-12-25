### MCP says why a review was rejected and what to do next
- **MCP.** `leep_review_status` adds `rejections`, each reviewer who rejected
  with the reason their review gave, and its `next_step` says to change the
  code, land it and ask again. A land refused for review names the changeset
  and says to ask with `leep_review_request` and to land it afterwards with
  `leep_commit_and_land` and `changeset`. Each conflict in a conflict report
  has `sides`, which says in words that `ours` is the ref and `theirs` your
  change. The initialize instructions now say that a session declared again
  after a land keeps every field the call does not give.
