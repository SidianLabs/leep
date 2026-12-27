### leep_who lists work waiting for review
- **Added.** The MCP server's `leep_who` lists, after the sessions, the
  work that landed on its review ref and waits for review, as `leep who`
  does and from the same code: at most 10, each with its open request,
  target, reviewers and state, and the agent's own marked. Their titles
  stay in the fenced untrusted block. `waiting_review`,
  `waiting_review_more` and `waiting_review_cut` say what was left out.
  When the lookup fails, is refused or gets no answer within 2 s,
  `leep_who` says so in a line and in `waiting_review_failed`, and
  `leep who` in a note on stderr and in `waiting_review_failed` of
  `--json`; a page cut short is said also when it
  held none that waits. With no live session but some waiting, the text
  starts `No live session works there.`
