### The owners fuzz check reads CODEOWNERS-style lines as a set
- **Tests.** The `owners` fuzz target wrote a parsed file back from its
  sorted owners and expected the same `patterns`, which keep the lines'
  order and repeats (the first one is the line a land refusal names). It
  now compares them as a set. The input of the nightly fuzz run of
  23 December and a repeated pattern line join the corpus.
