### `leep auth`: log in once per machine

Added
- `leep auth login` checks a token with the server and stores it for this user in `hosts.json` beside the user config file (owner-only). A login covers every repository on the host; `--exact` stores it for one repository. `--with-token` reads the token from stdin; otherwise it is prompted for without echo.
- `leep auth status`, `leep auth logout` and `leep auth token` (prints the stored token for scripts).

Changed
- Every command, `leep init` included, and `leep-mcp` falls back to the stored login when there is no `--token`, no `LEEP_TOKEN` and no token in the working copy. ADR 0116 describes this and the phases after it: browser login, a key pair per identity, and an offline org root key.
