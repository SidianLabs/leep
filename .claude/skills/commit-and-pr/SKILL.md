---
name: commit-and-pr
description: How to name branches, write commit messages, and open pull requests in Leep. Use before every commit, branch, or PR — including commits made by AI agents.
---

# Commits, branches and pull requests

## Attribution: credit the agent

Leep records who made every change, human or agent, and its own history
is no exception. When an AI agent writes or co-writes a commit:
- set `LEEP_AGENT_MODEL` (and `LEEP_AGENT_SESSION` if you have one) so
  `leep commit` records `agent.model` on the changeset;
- end the commit message with a `Co-Authored-By:` trailer naming the agent,
  e.g. `Co-Authored-By: Claude <noreply@anthropic.com>`;
- keep the tool's own PR footer ("Generated with Claude Code") if it adds one.

The human who reviews and lands the change stays the author.

## Commit messages

```
<area>: <imperative summary, lowercase, no trailing period>

<body: why this change, and anything a reviewer can't see from the diff.
Wrap at 72 columns.>
```

- **area** is one of: `core`, `store`, `meta`, `derive`, `server`, `cli`, `git`,
  `mcp`, `test` (the end-to-end suite), `docs`, `ci`, `build`. Use the area of the
  main change. A change spanning areas should usually be split; if it can't
  be, use the dominant one.
- **Subject:** 72 characters at most, imperative mood ("add", "fix", "rename",
  not "added" or "adds"), and specific.
  - Good: `derive: walk ancestry iteratively to avoid stack overflow`
  - Bad: `fix bug`, `updates`, `WIP`, `misc changes`
- **Body:** required unless the subject says everything. Explain *why* and
  any trade-offs. Don't narrate the diff line by line.
- **One logical change per commit.** Formatting-only changes go in their own
  commit. Every commit must build and pass tests, so history stays bisectable.
- **Persisted or wire formats:** say so in the body and reference the ADR
  (`See ADR 0007.`).
- Reference issues in the body: `Fixes #12` or `Refs #12`.

## Review refs (branches)

Work goes on a Leep ref `review/<area>-<short-kebab-description>`, for
example `review/derive-blame-cache`, `review/server-land-endpoint`,
`review/docs-adr-0007-auth`. Create it from the current `main` with
`leep switch -c`, commit, and `leep land` onto it. The git mirror pushes it
to the GitHub branch of the same name; never push to GitHub yourself. No
personal names, ticket-only names or tool-generated names.

## Pull requests

Every change is reviewed on its review ref before it lands, and you land it
yourself once the coordinator says "land it" (`docs/PRODUCT.md`, "How work is
reviewed"). A pull request is optional, for GitHub's CI. Without one, use the
same sections in the commit body where they help. Changes from outside
contributors always get a maintainer review.

- **Open it** from the review branch into `main` once the mirror has pushed
  it: `gh pr create --head review/<area>-<desc> --base main`.
- **Title:** same format as a commit subject (`server: add /v1/land endpoint`).
  The PR title becomes the subject of the squashed changeset on `main`.
- **Body:**
  ```
  ## Summary
  What changes, in two or three sentences.

  ## Why
  The problem or goal. Link issues and ADRs.

  ## Changes
  - Bullet per notable change, grouped by crate.

  ## Testing
  Commands run and their results (fmt, clippy, tests; Postgres if touched).
  Manual verification steps if any.

  ## Compatibility
  "None" or: format/API/schema changes, and the migration and versioning
  plan (see docs/FORMATS.md).
  ```
- Keep PRs small and single-purpose. Split refactors from behavior changes.
- For any change a user or operator would notice, add a changelog
  fragment, `changelog.d/<area>-<desc>.md` (the review ref's name without
  `review/`): one `### Title` line, then bullets led by `**Added.**`,
  `**Changed.**`, `**Fixed.**` and so on (`changelog.d/README.md`,
  ADR 0088). Never edit `CHANGELOG.md` itself: everyone's entries go at
  the same place there, so every concurrent land would conflict on it.
  The maintainer moves fragments in with `scripts/changelog-assemble.sh`
  at a release. Check yours with `scripts/changelog-assemble.sh --check`
  (`cargo test` runs the same check). Answering review, edit your
  fragment rather than adding another.
- The checks (fmt, clippy `-D warnings`, tests) must pass before you ask for
  a review.
- **Ask for the review** by reporting to the coordinator: the ref, the full
  tip id, what ran and on which tree with cargo's own totals, what did not
  run, and `df -h /`. Do not move the ref until you have an answer.
- Answer the review by landing more commits on the review ref, then report
  the new tip.
- The description of a problem that is not public yet never reaches the
  server before the fix lands: not in a changeset, ref name, note, message or
  test name. Mail the fix to the coordinator as a diff, unless they say it may
  sit on a review ref under neutral wording.
- **Squash and land**, never merge on GitHub. Once the coordinator says
  "land it" for the tip you reported:
  1. `leep switch review/<area>-<desc>`, then
     `leep land --squash --ref main -F message.txt` (or `-m "<PR title>"
     -m "<why>"`). Co-author trailers of the branch's commits are copied.
     Use `--exact` for any change to gc, land, a store backend or the ref
     log; the server's rebase is fine for the rest.
     If it notes that `main` had moved, run the checks for what you touched
     again on the landed changeset; on exit 5 nothing landed, so
     `leep merge main`, land on the review ref, run the checks and try
     again, and tell the coordinator which paths the merge brought in.
     Then go to step 4.
  2. Only with a `leep` that has no `--squash`, do it by hand. Switch to the
     review ref's tip and require a clean status. Check that the stack's base (the newest `main` changeset in the review
     ref's history) is the current `main` head, capturing that id. If
     it is not, `leep merge main`, land on the review ref, wait for
     green CI again, and start over. `leep reset` keeps the working files,
     so a squash on a moved base silently reverts other work.
  3. Reset to the captured id (never the name `main`, which would be
     resolved again), commit, require an empty diff between the review ref
     and the squash, then land:
     ```sh
     x=review/<area>-<desc>
     leep switch "$x"        # the review ref's tip, not whatever is on disk
     leep --json status | jq -e '.changes == [] and .merging == null and .picking == null'
     head=$(leep --json log -n 1 main | jq -r '.entries[0].id')
     leep --json log -n 1000 "$x" | jq -e --arg h "$head" 'any(.entries[]; .id == $h)'
     leep reset "$head"      # the id checked above, never the name main
     squash=$(leep commit -m "<PR title>")
     leep --json diff "$x" "$squash" | jq -e '.entries == []'
     leep land --ref main
     ```

     If `main` moved after the check, the server rebases the single
     squash commit (its diff is only the review's changes) or refuses on a
     conflict (exit 5); on a conflict, `leep reset --hard --force "$x"`
     and start over from the merge.
  4. Report the changeset id to the coordinator. Close the PR, if there is
     one, with the comment `Landed as <sha>`, the commit the mirror pushed to GitHub `main`.
  5. Once the maintainer agrees, delete the review ref (`leep branch -D review/<area>-<desc>`); the
     mirror deletes the GitHub branch.
- Agent-written PRs carry the attribution described at the top of this skill.
