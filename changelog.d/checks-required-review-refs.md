### Required checks for refs by pattern
- **Added.** The checks policy file takes `"patterns"`, such as
  `{"review/*": {"required": ["test", "clippy"]}}`: every ref matching a
  pattern (a ref name prefix ending in `*`; an exact `refs` entry wins, then
  the longest pattern) requires those checks. Patterns only report: they
  keep no `green/<ref>`, protect nothing and never refuse a land.
- **Added.** `leep checks ref` says which required checks have no result on
  the head (`missing on the head: ...`, `RefChecksResponse.missing` and
  `pattern`), and `leep checks status [--ref REF]` says what the target ref
  requires and which of those the changeset still lacks
  (`GET /v1/changesets/{id}/checks?ref=`, new optional `required_for`,
  `pattern`, `required` and `missing` fields).
