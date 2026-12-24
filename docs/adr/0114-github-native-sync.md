# 0114. Native GitHub sync: pull requests and checks
Status: Accepted (built: `--github-pulls`, `--github-checks` and `--github-calls-per-hour`; see OPERATIONS.md "GitHub pull requests and checks"). The logins from identities of the first draft were dropped
Date: 2026-12-12

## Context
An organisation that puts its agents on Leep keeps its people on GitHub.
The mirror already pushes and imports refs (ADR 0046, 0049, 0062), mirrors
review refs as branches (ADR 0061) and counts GitHub reviews in Leep's
review gate (ADR 0063). Two gaps remained, each closed by hand:

- Someone has to run `gh pr create` for every review ref an agent lands,
  and close the pull request when the work lands in Leep. With hundreds of
  agents, nobody does, and GitHub shows no work in flight.
- CI runs on GitHub against the pushed commit, but Leep's checks
  (ADR 0091) only hold results a CI token posts directly, so Leep does not
  show GitHub CI without a bespoke poster.

## Decision
Both are flags on `leep-git mirror run`, off unless given. They use the
GitHub client of ADR 0063 and keep no record between runs: each look
compares the two sides and acts on the difference, so a crash anywhere is
mended by the next one.

### Pull requests (`--github-pulls`)
- For each prefix ref (ADR 0061) whose branch holds exactly Leep's head,
  the mirror opens a pull request into `--github-pull-base` (default
  `main`) if none is open. Title: the subject of the oldest changeset of
  the ref's unlanded stack (its first-parent chain down to the base ref,
  when the base is a mirrored ref). Body: that changeset's message body,
  the stack oldest first (short id, subject, author; at most 50), a line
  saying to land in Leep, and a marker `<!-- leep-mirror ref=NAME -->`.
- The marker is ownership: the mirror edits and closes only pull requests
  carrying it. One a person opened for the branch is left alone.
- When the ref moves, title and body are rewritten if they differ.
- When the ref's head is in a configured ref's history, or a rebased copy
  of it is (the rule ADR 0061 uses for remote deletions), the pull request
  is closed with a "Landed in Leep" comment. When the ref is deleted in
  Leep, it is closed with a comment saying whether the work landed, right
  after the mirror deletes the branch.
- A pull request closed at the branch's current commit (by a person, or by
  the mirror on landing) is not opened again until the ref moves. Only the
  mirror's own (marked) closed pull requests count: if a person opened and
  closed one by hand, the mirror opens its own.
- The GitHub token needs `pull_requests: write`. The mirror never merges.

### Checks (`--github-checks`)
- For each mirrored ref whose remote commit is the mirror's export of the
  Leep head, the mirror reads the commit's check runs (latest per name, by
  id, so a re-run wins) and commit statuses (newest per context); a name
  used by both is the check run's.
- Completed runs map `success`, `neutral`, `skipped` to `pass` (as
  GitHub's required checks do) and `failure`, `cancelled`, `timed_out`,
  `action_required`, `startup_failure` to `fail`; statuses map `success`
  to `pass` and `failure`, `error` to `fail`. Anything unfinished is not
  posted: a Leep check has no pending state. Checks report and never hold
  back a land (ADR 0091), so a missing one shows as missing and no more.
- Each is posted with `POST /v1/changesets/{id}/checks` on the changeset
  the commit is, named `--github-check-prefix` (default `github.`) plus
  the GitHub name lowercased with every character Leep's check names do
  not allow turned into `-`. Only results that differ from Leep's newest
  (outcome or URL) are posted.
- Distinct GitHub names can map to one Leep name (`Lint` and `lint`, or
  long names cut to the same 64 bytes). They are grouped before posting:
  the Leep check fails if any of them failed, passes only when all passed,
  and waits while any is unfinished, so its result cannot flip
  from one look to the next. The collision is logged once.
- The mirror's Leep token needs a `checks` grant naming each check (ADR
  0091, and ADR 0112 for a delegated token: a child's grant is never wider
  than its parent's). A refusal is counted
  (`leep_mirror_github_checks_total{result="refused"}`), logged with the
  server's reason, and not tried again for ten minutes. A refusal counts
  for one changeset: the server takes no check from the token that made the
  changeset (an import), which says nothing about the other refs.

### How often GitHub is asked
GitHub allows a token 5,000 requests an hour, shared with everything else
that uses the token. Asking about the checks of 75 refs at every 15-second
poll would be 36,000.

- A ref's checks are first read 30 s after its commit changes. While any is
  unfinished the wait doubles up to 15 minutes; once all are finished it
  goes on doubling up to an hour, to notice one run again. A result can
  therefore arrive late by about as long as the checks have been running, at
  most 15 minutes.
- A ref's pull request is looked at when the ref moves, when its work lands,
  and otherwise once an hour.
- `--github-calls-per-hour` (default 3000) caps the requests in any hour,
  for `--github-reviews` too. It is enforced where requests are sent, so no
  path around it exists. When it is spent nothing is asked until the oldest
  request is an hour old, and the refs that waited longest go first.
- An answer that says GitHub's own limit is spent stops all requests until
  the time it names.
- Both are in memory: a restarted mirror starts a new hour and reads each
  ref once more.

### Logins from identities: dropped
An earlier draft also mapped logins from the `github` field of the mirror
token's delegated identities. It needed `GET /v1/agents`, which answers 410
since ADR 0119 made identities signed tokens that no server stores. The
`--github-users` file stays the only map.

## Consequences
- A review ref an agent lands shows up on GitHub as a pull request with no
  person involved, and disappears when it lands or is dropped.
- GitHub CI can decide where a known-good ref moves (ADR 0091): list
  `github.<name>` in its checks policy and in the mirror token's `checks`
  grant. It does not hold back a land.
- The mirror token now holds two capabilities worth guarding (`review_for`
  and a `checks` grant). Give it to the mirror and nothing else; with ADR
  0112, a delegated child of the operator with exactly those grants.
- With 75 refs and both flags, quiet refs cost a few hundred requests an
  hour, and 75 refs with checks that never finish about 1,200.
- `--github-reviews` is unchanged and still asks about every ref at every
  poll, so with many refs it is what reaches the cap. Pull requests and
  checks go first in each round. Pacing reviews would delay approvals, so
  that is left for its own decision.
- Not done: comments on pull requests are not brought into Leep notes,
  and GitHub check runs are not written back from Leep checks.

## Amendment: only runs whose jobs ran decide a check

Several workflow runs can cover one commit: main's push, a review ref made
at that commit (the mirror pushes every new ref), a pull request whose run
skips the jobs its push run already ran, a re-run. Taking the newest run
per name let a skipped or cancelled copy decide. On one main commit, two
push runs passed and a third, for a review ref, was cancelled by that ref's
next push. Its check runs were the newest, so the commit read as failed. A
skipped copy read as passed with no test run, which could also hide a
failure.

- Among a name's runs whose job ran or is still running (`success`,
  `neutral`, `failure`, `timed_out`, `action_required`, `startup_failure`,
  unfinished, or a conclusion GitHub adds later), the newest decides, as
  before. A `skipped` or `cancelled` run never replaces one of them.
- With none, `cancelled` runs are `fail`, as before. `skipped` runs alone
  are no check: nothing is posted. This departs from GitHub's required
  checks, which count a skipped job as passing. A Leep check says that a
  test ran and passed.
- A result posted under the old rule is put right at the next look at the
  commit, while it is a mirrored ref's head (after a restart, and up to
  hourly once finished). A pass posted for skipped runs alone is not taken
  back, because there is nothing to post instead. `green/<ref>` never moves
  back.
- A checks policy that requires a check whose job is skipped on a ref's
  push waits until a run of that job exists for the commit (an open pull
  request runs `docker` and `perf`, which a review ref's push skips),
  instead of seeing it pass.
- A commit status with the same name as a check whose runs were all
  skipped decides it; before, the skipped run did.
