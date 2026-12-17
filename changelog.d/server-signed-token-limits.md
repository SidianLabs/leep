### Signed tokens get the server's default request limits
- **Changed.** On a server that sets `--rate-limit`,
  `--max-concurrent-per-token` or `--read-max-body-bytes`, each signed token
  (a GitHub login or a spawned agent) is now held to those defaults, in a
  budget of its own. Signed `read` tokens also get the read body limit that is on
  by default (1 MiB). Refusals are counted under `token="signed"`.
