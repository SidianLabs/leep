### The git mirror can open pull requests and show GitHub CI in Leep
- **Added.** `leep-git mirror run --github-pulls` opens a pull request into
  `--github-pull-base` (default `main`) for each prefix ref it pushes, keeps
  its title and body in step with the ref, and closes it when the ref is
  landed or deleted in Leep. Only pull requests carrying the mirror's marker
  are edited (ADR 0114). Off by default.
- **Added.** `--github-checks` posts the finished GitHub check runs and
  commit statuses of each pushed commit as Leep checks named `github.<name>`
  (`--github-check-prefix`). The mirror's token needs a `checks` grant naming
  them. Off by default.
- **Added.** `--github-calls-per-hour` (default 3000) caps the mirror's
  requests to GitHub, including those of `--github-reviews`, and the mirror
  stops asking while GitHub says its own limit is spent.
- **Added.** Metrics `leep_mirror_github_pulls_total` and
  `leep_mirror_github_checks_total`; `github_pulls` and `github_checks`
  counts per ref in `mirror status --json`.
