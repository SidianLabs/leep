### GitHub logins need a token of the server's own app
- **Changed.** `POST /v1/auth/github` accepts only a GitHub token issued to
  the OAuth app in `signed.github.client_id`, as `leep auth login` gets. A
  personal access token, or another app's token, is refused with 401.
- **Docs.** DEPLOY.md has a section on GitHub login, including that servers
  sharing a signing key accept each other's logins.
