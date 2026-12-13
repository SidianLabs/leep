### The search retention's clock skew is a flag
- **Added.** `--search-retention-skew` / `LEEP_SEARCH_RETENTION_SKEW`
  (default `5m`): how far early a ref log entry may be stamped and still
  count, for search row retention and the `content-v1` segment seal (ADR
  0102, ADR 0106). Keep it above the real clock skew between servers;
  lower it only for tests. The hidden `--debug-search-retention-skew`
  still works as an alias, and the default behaviour is unchanged.
