### MCP says why a review was rejected and what to do next
- **MCP.** `leep_review_status` adds `rejections`, which says for each
  reviewer who rejected whether a reason was given, could not be read, or
  stands for a stored review the server cannot read. The reasons come under
  `untrusted.rejection_reasons` and in a fenced block, cut to 2 KiB each,
  and `next_step` says what to do: change the code and ask again, ask the
  reviewer to withdraw it, or ask them to review again. A land refused for
  review names the changeset and the tools to ask with and to land it
  afterwards; one refused by a rejection points to `leep_review_status`.
  A conflict report has `sides`, which says in words that `ours` is the ref
  and `theirs` your change. The initialize instructions now say that
  `leep_session_start` keeps the fields it is not given after a land, and
  that `leep_task_start` needs its ref again.
