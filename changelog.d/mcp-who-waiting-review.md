### leep_who lists work waiting for review
- **Added.** The MCP server's `leep_who` lists, after the sessions, the
  work that landed on its review ref and waits for review, as `leep who`
  does and from the same code: at most 10, each with its open request,
  target, reviewers and state, and the agent's own marked. Their titles
  stay in the fenced untrusted block. `waiting_review`,
  `waiting_review_more` and `waiting_review_cut` say what was left out.
