### Branch commands say the ref is on the server
- **Changed.** `leep branch NAME` and `leep switch -c NAME` say on stderr,
  in a line of their own, that the branch is a ref on the server, seen by
  everyone. `leep branch -d`/`-D` says it is deleted on the server for
  everyone and names `leep branch NAME ID`, with the head it had, to make
  it again. A name a shell would act on is quoted in those commands.
  `switch -c` says it before it writes any file, and with `--json` a
  failure after the create says in its message that the branch was made.
  `--json` of `switch` adds `created`. Exit codes and prompts are
  unchanged.
