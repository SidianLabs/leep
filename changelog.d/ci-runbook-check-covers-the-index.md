### The runbook check covers the alert index
- **Tests.** `scripts/check-runbooks.sh` now fails if it finds no alert rules
  or no runbook sections at all. It also fails if the alert index in
  `docs/RUNBOOKS.md` does not have exactly one row per alert, linking to the
  alert's section and giving its rule's severity. It reads the severity
  without PyYAML. New tests break copies of the files and check each failure.
