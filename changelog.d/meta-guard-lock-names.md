### The write guard's timeout names the lock it waited for
- **Fixed.** When setting or removing a Postgres write guard times out on
  its trigger function, the error now says so; it used to blame the lock on
  `derived` for every statement.
- **Tests.** The test of guards in two schemas lets the first store's wait
  end before it asserts anything.
