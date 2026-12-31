### leep-mcp answers say what to do next
- **Changed.** A notice a land was forced past no longer stops the next
  land of the same agent session. The land goes on and its answer lists the
  notices it passed over, in one line and in `passed_over`. A new notice,
  or one about another file, session or change, still stops (ADR 0096
  amendment of 2026-12-31).
- **Fixed.** `leep_session_start` without `title` keeps the declared title,
  as its description said, instead of failing with "missing field title".
  A session not declared yet still needs one, and the refusal says so.
- **Fixed.** A repeat of a `leep_resolve_and_land` that landed answers
  `already_landed` with where it landed, while the process remembers it.
  A merge's `conflict_id` begins `merge-`, so after a restart the answer
  says to call `leep_merge` again, not `leep_commit_and_land`.
- **Fixed.** A rev that cannot be resolved because the server does not
  answer no longer gets advice on how to name a revision.
- **Changed.** A land without `base` remembers the last sixteen versions
  read per path, so reads of the path on other refs do not push out the
  one read at the head; the changesets waiting for their answer are
  bounded by paths too (65,536).
- **Tests.** A request the submit tests' gateway lets through and the
  server refuses now fails the test.
