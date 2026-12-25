### A server answers whether a land would land
- **Added.** `POST /v1/land/check` answers what `POST /v1/land` would
  answer now (would land, as which copy; conflicts; refused), landing,
  storing and moving nothing (ADR 0060 section 3). It takes a land's body,
  and optionally an unstored squash for `leep land --squash --check`.
  Servers list `land-check` in `/v1/ready`.
- **Added.** The `land_check` read class is limited: half the cores by
  default (`--read-concurrency land_check=N|off`); a full class answers
  503 with `Retry-After`.
