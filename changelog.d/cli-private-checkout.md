### A checkout can be marked private
- **Added.** `leep private on` marks a checkout so that every command that
  would write to the server (commit, land, `switch -c`, branch and tag
  changes, reviews, notes, sessions and the rest) refuses there before it
  sends anything; `leep private off` clears it, and `leep status` shows it.
  Reads still work. It guards against a slip in that checkout, not against
  another client, and is the stopgap private review refs (ADR 0130) replace.
