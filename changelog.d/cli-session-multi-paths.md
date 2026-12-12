### Session scope and claims take several paths, and drop one at a time
- **Changed.** `leep session start|update` and `leep work start` take
  several paths per `--scope` and `--claim` (`--scope src docs`);
  repeating the flag still works. Before, a second path failed with
  `unexpected argument` (exit 2).
- **Added.** `leep session update --unscope PATH...` and
  `--unclaim PATH...` drop just those paths from the declared scope or
  claims and keep the rest. A path that is not declared is an error
  (exit 1) naming what is.
