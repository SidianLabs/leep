### Idle strangers give way before idle clients at work
- **Changed.** At `--max-connections`, idle connections that sent no request
  give way first. Those that only got answers that need no token (health
  checks, sign-in, `401`, `413`) now rank with them, so an idle caller without
  a token gives way before an idle client at work.
