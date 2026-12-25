### One fault seed can be replayed on its own
- **Tests.** `LEEP_FAULT_SEED=<n>` runs one fault seed, but several fault
  tests also asserted that the sweep as a whole hit a fault or refused a
  land, which one seed often does not, so replaying a failing seed could
  fail for an unrelated reason. Those sweep-wide asserts now apply only
  when ten or more seeds run (`fault_tests::sweeping`); each seed's own
  checks run as before.
