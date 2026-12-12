### Notes take `@` and other revisions for a changeset, and list bodies
- **Fixed.** `leep note add --changeset REV` and `leep note list
  --changeset REV` resolve `REV` in the CLI as `show` and `review` do, so
  `@` (the working copy's base), `@~N`, short ids and ref names work; `@`
  used to fail with `server: not found: revision "@"` (exit 4).
- **Added.** `leep note list --long` (alias `--bodies`, `-l`) shows each
  note's body, model, session and expiry, so agents read a path's notes in
  one call instead of one `note show` per id.
