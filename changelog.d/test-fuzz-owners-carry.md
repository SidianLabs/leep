### The nightly owners fuzzer no longer fails on carry lines
- **Tests.** The `owners` fuzz target writes `carry` lines back when it
  checks that an `OWNERS` file reads the same twice. It dropped them, so it
  reported a failure for valid files every night. The parser was right.
