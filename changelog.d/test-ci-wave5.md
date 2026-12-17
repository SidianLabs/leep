### CI agents can ask what is left to check
- **Added.** `leep checks pending [--ref PATTERN] [--check NAME]` lists the
  ref heads still missing a result for the checks the token may post,
  grouping refs that share a head, so a CI agent knows what to run next.
- **Added.** `GET /v1/whoami` reports `checks`, the check names the token
  may post (omitted when none).
