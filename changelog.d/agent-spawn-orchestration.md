### Orchestrators can give each worker its own identity
- **Added.** `leep init --token-file F` keeps the token from `F` (as
  `leep agent spawn --token-file` writes it) in `.leep/config.json`, mode
  0600, so a worker's identity survives harnesses that start a new shell
  per command. Init and every later command there warn while `LEEP_TOKEN`
  holds a different token, which still wins.
- **Added.** MCP tools `leep_agent_spawn`, `leep_agent_revoke`,
  `leep_agents` and `leep_whoami` (ADR 0112). `leep_agent_spawn` can write
  the one-time token to a new mode-0600 `token_file`, or an `env_file` a
  worker sources in every shell, so the token stays out of the transcript.
- **Docs.** `docs/CLOUD-AGENTS.md` section 7: a lead agent spawns one child
  identity per worker, passes it into the worker's sandbox, has it check
  `whoami`, routes review between siblings and revokes everything at the
  end.
- **Tests.** An end-to-end test where one orchestrator spawns 20 workers
  that land on their own review refs, review each other under the lineage
  rule and are locked out once revoked.
