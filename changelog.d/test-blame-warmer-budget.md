### Blame warmer tests do not depend on the pass budget
- **Tests.** The tests that expect one blame warmer pass to extend every
  land give it a budget a stalled machine cannot spend; one failed on a
  Windows runner when a pass stopped after 200 ms, as it is meant to. A new
  test covers the budget: a pass with none extends nothing, and the next
  one with time extends every land in order.
