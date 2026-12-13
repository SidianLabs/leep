### Log in with GitHub; signed tokens for people and agents

Added
- `leep auth login` opens GitHub's device page in the browser; the server checks organization membership and issues a signed token that every server listing its public key accepts (ADR 0117). `--with-token` and `--paste` remain for CI and servers without GitHub login.
- `leep auth agent <name> [--ttl 12h] [--role read] [--review]` issues a narrower, short-lived child token `<you>/<name>` for an agent.
- Server: `GET /v1/auth/config` and `POST /v1/auth/github` (public), `POST /v1/auth/agent`, and a `signed` section in the tokens file (public keys, signing key file, revocations, GitHub app).
