### Agent identities on the command line
- **Added.** `leep whoami` prints the principal, its lineage, role, grants
  and expiry (`--json` for the raw answer).
- **Added.** `leep agent spawn NAME` makes a child identity `<you>/NAME` with
  grants no wider than yours and prints its token once, or writes it to a
  new mode-0600 file with `--token-file`; `leep agent list` and
  `leep agent revoke NAME` list and revoke them (ADR 0112).
- **Added.** `leep session list [--all]`: sessions as a table of principal,
  session key, state, age and idle time.
- **Changed.** `leep session start` prints `as principal NAME` on a line of
  its own. `leep who` and `who --overlaps` name the principal and session
  key of your principal's other sessions, and no longer offer to end an
  active one (it may be another agent sharing your token).
  `leep review request --to NAME` says which live sessions of `NAME` will
  see the request, or that it has none.
