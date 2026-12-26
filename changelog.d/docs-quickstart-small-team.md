### The quickstart covers one person with agents
- **Docs.** The quickstart says who may review an agent's work (the review
  lineage rule of ADR 0113: not its creator's line; another person, or a
  sibling reviewer agent where the policy allows), how a second agent gets
  its own folder with `leep workspace add` and keeps that folder's session
  key, and how a whole branch is approved for `main` and then lands as one
  squash, within the limits of ADR 0129. "Try it on your own machine" says
  how to install `leep-server` and `leep-git`, builds the tokens file with
  the signing key and `"spawn": true` for `leep auth agent` without
  printing a token, and says that `leep-git import` is an operator's tool
  that review and protected refs do not apply to. DEPLOY.md cites ADR 0113
  for `"lineage": {"siblings": true}`.
