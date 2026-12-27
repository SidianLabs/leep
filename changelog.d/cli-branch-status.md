### Which branches landed
- **Added.** `leep branch --status` lists every branch with how the target
  ref holds it (landed as an ancestor, a squash or a landed copy; partly;
  reverted; maybe, when its changed files match; open), its newest review
  request and its last move, in one request per 256 branches, against
  `main` unless `--target` says otherwise. Branches the server's time
  limit cut are asked once more. It only reads; `leep branch -d NAME`
  checks again before it deletes.
- **Added.** `POST /v1/ref-status` answers that for up to 256 refs, judging
  squashes and copies for reverts as `branch -d` does. A read token may
  call it; landed copies are looked up only for write access. It has its
  own read class, `ref_status`, and a time limit of half the request
  timeout, at most 5 s (ADR 0153).
