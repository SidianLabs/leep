### A checkout can be marked private
- **Added.** `leep private on` marks a checkout so that every command that
  would write to the server (commit, land, `switch -c`, branch and tag
  changes, reviews, notes, sessions and the rest) refuses there before it
  sends anything; `leep private off` clears it, and `leep status` shows it.
  The client also refuses any request that writes from a process started
  inside the checkout, so `leep-mcp` and `leep-git` started there are
  stopped too (`leep-soak` is not); under cargo, a write to a server on
  loopback is let through so tests run. Reads still work. It does not stop
  a program started elsewhere or another client, and is the stopgap
  private review refs (ADR 0130) replace.
