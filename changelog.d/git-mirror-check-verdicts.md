### The mirror's GitHub checks count only runs whose jobs ran
- **Fixed.** A skipped or cancelled check run no longer replaces the result
  of another run of the same check on the same commit. A review ref made at
  main's head, or a pull request, ran its own copy of `test`; when that copy
  was skipped or cancelled after main's run passed, the mirror posted the
  newest one, so a commit that passed could show `fail`, and one that
  failed could show `pass`. Among runs whose jobs ran, the newest still
  decides, and a run still going makes the check wait.
- **Changed.** A check whose only runs on a commit were skipped is no
  longer posted as `pass`: no test ran. A checks policy that requires a
  check whose job is skipped on a ref's push (`docker` and `perf` on review
  refs, in this repository's workflow) now waits until a run of that job
  exists for the commit, such as an open pull request's, instead of
  passing. A commit status with the same name as such a check now decides
  it, where the skipped run did before. Only cancelled runs are still
  `fail`. A pass already posted for skipped runs alone is not taken back.
