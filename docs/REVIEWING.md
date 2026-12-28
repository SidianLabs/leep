# How work is reviewed

Since 2026-12-17 every change is read by somebody else before it lands on
`main`.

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
