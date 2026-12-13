### The full test run takes half as long
- **Tests.** The crash tests no longer wait out the 60 s lease that a
  SIGKILLed `gc` or server leaves behind before the next run may take it:
  they mark that dead process's gc or derived-segments lease expired, the
  state a real lapse leaves, and the next run takes it the same way. Every
  kill point is still exercised, on SQLite and Postgres. `crash.rs` drops
  from about 57 to 18 minutes and the whole `scripts/test-all.sh` run from
  about 71 to 31. `LEEP_CRASH_REAL_LEASE=1` restores the real waits for a
  nightly soak run (docs/OPERATIONS.md).
- **Fixed.** The crash tests' store check under live traffic could fail a
  sound store: it read `main`, then the lands clients had been told
  succeeded, so a land confirmed in between was "not in main's history".
  It now takes the confirmed lands before reading any ref. Seen once, in
  `killed_land_leader_is_replaced_postgres`.
- **Fixed.** leep-store's `a_second_store_sees_a_pack_the_first_published`
  asked for a foreign pack's objects at once, though ADR 0070 makes them
  visible to `get` within 100 ms on an unconfirmed view; it failed about
  one run in five on a 4-core runner. It now waits out that window.
