### The agents below one root share a request budget
- **Added.** On a server with request limits, all agents delegated below one
  tokens-file entry or GitHub login together may use 10 times the default
  rate, burst and concurrency. `--agents-limit-factor` changes the factor,
  and `agents_limit_factor` on an entry sets it for one root (a number or
  `"unlimited"`).
