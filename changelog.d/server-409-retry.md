### A 409 says whether sending it again can succeed
- **Added.** A 409 error body carries `retry`: `true` when a
  concurrent update won (or a forward failed) and the same request may
  succeed if sent again, `false` when the state it was made against has
  changed (a note no longer open or stale, a rebase's expected base that
  moved, a git style already chosen, an agent name used before), so sending
  it again does not help until something else changes: read the new state
  first. Text and code are unchanged; older servers leave the field out.
- **Changed.** The CLI and its land resend loop treat a 409 with
  `retry: false` as final: not resent, and `retryable: false` in `--json`.
  A 409 without the field is handled as before.
