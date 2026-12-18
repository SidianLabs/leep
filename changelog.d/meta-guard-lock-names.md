### The write guard's timeout names the lock it waited for
- **Fixed.** When setting or removing a Postgres write guard times out, the
  error names the lock it waited for: on its trigger function, on `derived`
  behind a long write when setting it, or on `derived` behind any long
  transaction, a read included, when removing it. It used to blame a long
  write every time.
- **Tests.** The test of guards in two schemas lets the first store's wait
  end before it asserts anything.
- **Tests.** The HTTP API reference test fails on a table row that is not a
  header, an error code, or a method with its path in backticks, instead of
  leaving it out of the route check.
