### Carried approvals follow the lineage rule
- **Changed.** An approval carried to a rebased changeset (ADR 0085) is now
  judged as if it were posted on that changeset: one from the changeset's
  creator or its lineage (ADR 0113) does not count there, and review status
  says so when nothing else of that origin counts. Rejections carry as
  before, until their reviewer replaces them with a withdrawal or a newer
  review.
