### Agents that share a token wait for their share of the body budget
- **Fixed.** A token past its share of the body budget gets a `429` that now
  says `Leep-Refused: body-budget`, and `leep` waits for room for up to 5
  minutes, as it does on a busy server. Many agents on one token no longer see
  `leep commit` fail at the first refusal. Other `429`s are unchanged. The
  share is as before: a quarter of `--max-inflight-bytes`, or
  `--max-blob-bytes` or `--max-json-body-bytes` if one of them is more. What is
  left of the budget stays free for other tokens; nothing is left when one of
  those two caps is as large as the budget.
- **Changed.** `leep-mcp` tells an agent whose request is refused for that share
  that nothing was done and that the same call can be repeated. Before, it
  passed on the bare `429`, which left open whether a land had happened. It
  still does not wait.
