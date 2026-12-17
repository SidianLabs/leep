### GitHub logins are capped per server
- **Added.** A server accepts 60 GitHub logins a minute and 32 at once, then
  answers 429 with `Retry-After`. `logins_per_minute` and `logins_at_once`
  under `signed.github` in the tokens file change that, and
  `client_address_header` adds a limit per address behind a proxy
  (DEPLOY.md, "Login limits").
