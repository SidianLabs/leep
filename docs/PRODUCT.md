# Product direction

The maintainer agreed these decisions on 2026-10-15. They guide what goes on
[the roadmap](ROADMAP.md) and how it is ordered. Changing one is a maintainer
decision: record the new decision and its date here.

## Who Leep is for first

**Teams that run many coding agents against one codebase.** A platform or
developer-productivity team at a company where dozens of agents, alongside
people, propose and land changes to the same repository every day. GitHub
stays their human-facing mirror for now.

This is where git hurts most and where Leep is already strongest:

- **Landing:** `land` with no merge queue holds up under many concurrent
  writers.
- **Provenance:** every change records which agent, model and session made it.
- **Policy:** signed changesets, owner review and semantic auto-approval are
  enforced by the server.
- **Agent access:** the MCP server, plus server-side search and history, let
  agents work without a checkout.

Monorepo-scale companies outgrowing git are the second market. Leep's
architecture serves them too, but they adopt more slowly, so features are not
prioritised for them before the first market is served.

### Not goals for now

- Replacing GitHub's or GitLab's human code-review UI. Leep mirrors to them.
- A desktop GUI client.
- Supporting every git workflow. The git bridge exists for import, export and
  mirroring, not as a git server.

## Business model

**Open-source core, with a hosted service later.**

- The server, CLI, MCP server, git bridge, storage backends and every format
  are open source and stay that way. Anyone can self-host Leep, and the
  formats are documented so nobody is locked in.
- Sidian Labs may later run Leep as a hosted service, and may sell what large
  teams need on top of the core, such as SSO, audit logs, a multi-tenant
  control plane, regional caches and support.
- Multi-repository support and real identity (M7) are prerequisites for a
  hosted service. That is why they come before scale-out on the roadmap.

## License and contributions

- **License:** Apache-2.0, for the widest adoption and the easiest approval
  inside companies.
- **Contributor License Agreement:** every outside contributor signs one
  before their first contribution is merged (see [CLA.md](../CLA.md)). This
  keeps the option to change licensing terms later, for example if another
  company resells Leep as a hosted service.

## Proving it on ourselves

Leep's own development moves onto a Leep server early in M5, with GitHub as a
mirror, instead of waiting for M7. Every problem found this way is one a
design partner won't hit, and it is the most convincing demo there is.

## Design partners

Before M7, find two or three teams from the first market to run Leep for real
work. M5 and M6 (hardening and operations) can proceed on our own judgement.
M7 (identity, the web view, integrations) is shaped by what those teams need.

## How work is reviewed

The maintainer changed this section on 2026-12-17: every change is read by
somebody else before it lands on `main`. (Earlier that day agents landed
their finished work without a review, and before that the maintainer reviewed
and merged every pull request.)

- Nothing lands on `main` before the **coordinator** says "land it". The
  coordinator is whoever directs the work for the maintainer: the maintainer,
  or an agent they put in charge. Agents that write changes are **workers**.
- The steps:
  1. The worker finishes the change on its review ref and runs the checks.
  2. The worker reports the ref, the full tip id, what ran and on which tree
     with cargo's own totals, what did not run, and the free disk space
     (`df -h /`). It does not move the ref until it has an answer.
  3. The coordinator checks the ref's status and that the mirrored tip is the
     reported one. A reviewer agent that did not write the change reads the
     diff. A change to gc, land, a store backend, the ref log or anything
     about auth or tokens is also read by a worker who did not write it,
     before or right after it lands, as the coordinator says.
  4. The worker fixes the findings on the same ref, runs the checks again and
     reports the new tip.
  5. The coordinator says "land it". The worker squashes and lands, with
     `--exact` for gc, land, a store backend or the ref log, and reports the
     changeset id.
- A worker does not wait idle for an answer; it goes on with its next task.
  It does not end its turn while a run is going or while it waits.
- The description of a problem that is not public yet never reaches the
  server before the fix lands: no changeset text, ref name, note, message or
  test name says what is wrong, because review refs are mirrored to public
  GitHub within seconds. The fix itself goes to the coordinator by mail, as a
  diff, unless the coordinator says it may sit on a review ref under neutral
  wording.
- GitHub is a mirror, and nothing is merged there. A pull request is
  optional: it is a place to run CI. It does not replace the steps above.
- The maintainer reviews every change from an outside contributor before it
  lands.
- These stay with the maintainer, and an agent asks first: releases and
  version changes, closing milestones, server settings and required checks,
  anything that touches auth, credentials or tokens, and deleting refs.
- Every change is small enough to review in one sitting.
