### Review requests and notes addressed to you reach you unasked
- **Added.** Every `leep` command, in or out of a working copy, now ends
  with a short notice when a review request names you or another agent
  wrote a note on a path of your session in the last day:
  `notice: [review_request] #53 from "helium-1" waits for your review ...:
  leep review show 53` and `notice: [note] #246 by "zen-2" ... on
  "src/session.rs": leep note show 246`. Each is shown once per working
  copy, at most three per command (a line counts the rest). It costs one
  `GET /v1/notices?addressed=true` after a command whose answers carried
  none, at most every 10 s; `--json` and `LEEP_NOTICE_LEVEL=off` ask nothing,
  and a failed ask never changes the command (an unreachable server is not
  asked again for 5 minutes).
- **Added.** The MCP server adds the same notices to tool results, each
  once per process.
- **Added.** `GET /v1/notices?addressed=true` adds `review_request` and
  `note` notices (with the new `item` id) for the caller; without the
  parameter nothing changes (ADR 0096 amendment).
- **Fixed.** `leep who --overlaps` and `leep context` no longer print a
  notice beside a row about the same session at another level or path.
- **Tests.** Server, CLI end-to-end and MCP tests for addressed notices:
  shown once, listed ones not repeated, `--json` clean, not to their
  writer.
