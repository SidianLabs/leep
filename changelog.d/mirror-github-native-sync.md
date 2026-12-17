### The git mirror opens pull requests and brings GitHub CI into Leep checks
- **Added.** `leep-git mirror run --github-pulls` opens a pull request into
  `--github-pull-base` (default `main`) for each prefix ref it pushes, keeps
  its title and body in step with the ref's changesets, and closes it when
  the ref is landed or deleted in Leep. Only pull requests carrying the
  mirror's marker are edited (ADR 0114).
- **Added.** `--github-checks` posts the finished GitHub check runs and
  commit statuses of each pushed commit as Leep checks named
  `github.<name>` (`--github-check-prefix`) on its changeset, so a Leep
  checks policy can require GitHub CI. The mirror token needs a `checks`
  grant naming them.
- **Added.** `--github-users-from-identities` maps GitHub logins to Leep
  principals from the `github` field of the mirror token's delegated
  identities (`GET /v1/agents`, ADR 0112), beside `--github-users`, which
  wins on a clash.
- **Added.** Metrics `leep_mirror_github_pulls_total` and
  `leep_mirror_github_checks_total`; `github_pulls` and `github_checks`
  counts per ref in `mirror status --json`.
