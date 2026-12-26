### Two unsteady checks made steady
- **Tests.** Two blame memory tests hold the replay just after it reserves
  memory instead of polling for it, and the one that is dropped mid-replay
  no longer blames a history that fails at its root.
- **Tests.** The release archive jobs wait until their local web server
  answers, at most 60 s, instead of a fixed three seconds.
