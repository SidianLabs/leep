### The auth_tokens fuzzer accepts a tokens file with only signed keys
- **Tests.** The `auth_tokens` fuzz target asserted that a valid tokens
  file lists at least one token. Since ADR 0119 a file may hold only a
  `signed` section.
