### The coordination demo test says where it stops
- **Tests.** `twenty_agents_coordinate_through_the_real_binaries` no
  longer waits for ever when an agent's thread stops early: rex and sol
  meet at points that end when the other side panicked, where a barrier
  left the run waiting with nothing said. The run also has a limit of its
  own (five minutes): past it the test prints what each agent did last
  and the end of the server's log, which now has each request, kills the
  processes it started and fails, instead of running until the CI job is
  cut off.
