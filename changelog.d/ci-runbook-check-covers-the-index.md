### The runbook check covers the alert index
- **Tests.** `scripts/check-runbooks.sh` now fails if it finds no alert rules
  or no runbook sections at all, or an `alert:` it cannot read (quoted, or in
  braces). It also fails if the alert index in `docs/RUNBOOKS.md` does not
  have exactly one row per alert, linking to the alert's section and giving
  its rule's severity, which it reads without PyYAML. It uses PyYAML only if
  `python3 -I` can import it. New tests break copies of the files: no alert
  lines, no sections, an alert in another shape, a missing, doubled,
  unlinked or unknown index row, a wrong link, a wrong or missing severity,
  and no index; a quoted severity and one named in a summary pass.
