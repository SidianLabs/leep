### Postgres lock diagnostics name the holders beside many waiters
- **Tests.** The lock list a test prints when it fails on a lock wait (and
  `postgres_a_lock_holder_is_named_with_its_schema`) bounds held advisory
  locks (200), other held locks (40) and waiting locks (40) apart. With one
  bound of 40, waiters first, 40 backends waiting on one row (an
  `upgrade_from_v9` test running beside it) pushed every holder out of the
  list, and the test failed.
- **Tests.** `postgres_old_leftover_test_databases_are_dropped` no longer
  fails when another test process's sweep drops its old database first.
