### The derived segment fault sweep no longer fails on one leftover row
- **Tests.** The sweep checks that no keyframe row is left after its clean
  passes, but those passes never seal a single row on its own. Depending on
  timing one could remain, and a sweep failed now and then. They now seal it.
