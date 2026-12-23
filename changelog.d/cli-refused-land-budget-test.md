### Retry-wait tests no longer depend on the machine's speed
- **Tests.** `refused_lands_have_a_budget_of_their_own` and three other
  client tests bounded a retry's wait by the wall clock, which slow CI
  machines stretched past the bound (macOS runners took 1.6 to 2.1 s for a
  1.0 s budget). In unit tests the client now records its pauses instead
  of sleeping, and the tests check what each wait was set to: the budget
  test checks the real 60 s land budget against `Retry-After: 1`, at once.
  One test still sleeps for real, with only a lower bound.
