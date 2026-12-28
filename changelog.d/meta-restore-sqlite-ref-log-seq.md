### A restore into SQLite never lowers the ref log's counter
- **Fixed.** A forced restore into SQLite over a store with a longer ref log
  set the log's counter to the snapshot's, so the next ref move took a
  sequence number the old store had given out already. It is now only
  raised, as on PostgreSQL.
- **Fixed.** A restore whose TMPDIR names a folder that does not exist makes
  it again before making its scratch folder, as it did before each restore
  got a scratch folder of its own.
- **Tests.** `sqlite_a_forced_restore_never_lowers_the_ref_log_sequence`,
  `a_missing_parent_is_made`, `a_parent_that_cannot_be_made_is_named`.
