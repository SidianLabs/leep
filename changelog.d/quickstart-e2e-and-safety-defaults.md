### Quickstart end-to-end test, `main` protected in the deployment examples, secret-file warning
- **Added.** `leep commit` warns on stderr, and commits anyway, when it
  records a file named like a secret: `.env` and `.env.*` (not
  `.env.example`, `.env.sample`, `.env.template` or `.env.dist`), `*.pem`,
  `*.key`, `id_rsa`, `id_dsa`, `id_ecdsa`, `id_ed25519`. The hint says the
  server already has it (replace the secret) and how to keep it out of the
  land (move it out, `.leepignore`, `leep amend`);
  `--allow-secrets` silences it.
- **Changed.** `deploy/docker-compose.yml`, `deploy/leep-server.env.example`
  and the server examples in `docs/DEPLOY.md` set `LEEP_PROTECT_REFS=main`,
  so a new deployment's `main` only moves forward: `leep undo main` and
  deleting it are refused. The server's default is unchanged (no refs).
- **Tests.** `leep-e2e` runs the flow of `docs/QUICKSTART.md` (human tokens
  from `gen-token`, `auth login --with-token`, init on an empty repository,
  commit, land, a review request, inbox, approve, notes, sessions, the
  logged-out hint) against a `leep-server` with its default flags, and
  checks that a protected `main` is created by its first land and refuses
  `leep undo`.
