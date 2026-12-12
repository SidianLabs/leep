# 0114. Native GitHub sync: pull requests, checks and identity logins
Status: Proposed
Date: 2026-12-12

## Context
An organisation that puts its agents on Leep keeps its people on GitHub.
The mirror already pushes and imports refs (ADR 0046, 0049, 0062), mirrors
review refs as branches (ADR 0061) and counts GitHub reviews in Leep's
review gate (ADR 0063). Three gaps remained, each closed by hand today:

- Someone has to run `gh pr create` for every review ref an agent lands,
  and close the pull request when the work lands in Leep. With hundreds of
  agents, nobody does, and GitHub shows no work in flight.
- CI runs on GitHub against the pushed commit, but Leep's checks gate
  (ADR 0091) only sees results a CI token posts directly, so GitHub CI
  cannot gate a Leep land without a bespoke poster.
- `--github-users` is a file the operator edits and redeploys. ADR 0112
  gives Leep delegated identities that an orchestrating token creates at
  run time; the login map should be able to come from those.

## Decision
All three are opt-in flags on `leep-git mirror run`, read and written over
the same GitHub client as ADR 0063, after each remote poll, keeping no
record between runs (each poll compares the two sides and acts on the
difference, so a crash anywhere is mended by the next poll).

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
  posted: a Leep check has no pending state, and a missing required check
  already holds a land.
- Each is posted with `POST /v1/changesets/{id}/checks` on the changeset
  the commit is, named `--github-check-prefix` (default `github.`) plus
  the GitHub name lowercased with every character Leep's check names do
  not allow turned into `-`. Only results that differ from Leep's newest
  (outcome or URL) are posted.
- Distinct GitHub names can map to one Leep name (`Lint` and `lint`, or
  long names cut to the same 64 bytes). They are grouped before posting:
  the Leep check fails if any of them failed, passes only when all passed,
  and waits while any is unfinished, so its result cannot flip between
  polls and let a land through on whichever passed last. The collision is
  logged once.
- The mirror's Leep token needs a `checks` grant naming each check (ADR
  0091, and ADR 0112 for a delegated token: a child's grant is never wider
  than its parent's). A refusal is counted
  (`leep_mirror_github_checks_total{result="refused"}`), logged with the
  fix, and that name is not tried again for ten minutes.

### Logins from identities (`--github-users-from-identities`)
- The mirror reads `GET /v1/agents` with its token (its descendants, ADR
  0112) and maps each live identity's optional `github` login to the
  identity's name. Revoked and expired identities are skipped.
- `--github-users` stays the trust root where both speak: a login the file
  maps is never taken from an identity. A login two identities claim maps
  to neither. Logins are compared lowercased, as GitHub compares them.
- The `github` field is read leniently (`#[serde(default)]`), so the
  mirror works against a server whose identities do not carry it yet: no
  login is mapped from them, and the file still counts.

## Consequences
- A review ref an agent lands shows up on GitHub as a pull request with no
  person involved, and disappears when it lands or is dropped.
- GitHub CI can be a required Leep check: list `github.<name>` in the
  checks policy for the ref and in the mirror token's `checks` grant.
- The mirror token now holds two capabilities worth guarding (`review_for`
  and a `checks` grant). Give it to the mirror and nothing else; with ADR
  0112, a delegated child of the operator with exactly those grants.
- Identities spawned under the mirror token for people on GitHub are the
  mirror's descendants, so ADR 0113's lineage rule refuses their approval
  of a changeset the mirror itself authored (an import of a person's
  push). Approvals of agents' changesets are unaffected.
- Every pushed ref costs two more GitHub calls per poll with
  `--github-checks` and one or two with `--github-pulls`; the poll
  interval (`--git-poll`) bounds the rate.
- Not done: comments on pull requests are not brought into Leep notes,
  and GitHub check runs are not written back from Leep checks.
