### Squashes of reviewed branches land, whole-stack inbox files, OWNERS lint, token authors
- **Changed.** On a ref that requires reviews, `leep land --squash` of a
  branch whose every changeset is approved lands without a second review
  of the squash. The server approves the squash from its checked squash
  claim when it has the branch head's tree, its parent is in the branch's
  history, and each of the branch's changesets (at most 64) passes the land
  policy itself. A reject or withdrawal on the squash still stops it.
  `leep review status` says `squash` on the paths approved this way
  (ADR 0129, amendment of 2026-12-20).
- **Changed.** `leep review inbox` and the review request listings show
  the files of every changeset that landing the request would add (the
  stack `leep review approve` approves), not only the tip's.
- **Added.** A land onto a review-protected ref that writes an `OWNERS`
  line shaped like a CODEOWNERS rule (`* alice bob`, `/docs/ @team`, a
  lone `*`) is refused with a hint to write one owner per line. Such a line
  read as one owner name nobody has, so the directory could never be
  approved. Files already on a ref read as before (ADR 0092, amendment of
  2026-12-20).
- **Changed.** A commit with no author set on purpose (`--author`,
  `LEEP_AUTHOR`, the configs, git) takes the token's author or name from
  the server before the login name, so agents and people sharing a
  machine or a container no longer all commit as its login (`user`). The
  login name is used when the server names no author.
- **Changed.** An expired or revoked token of a spawned identity
  (`parent/name`) now says to ask its spawner for a new one with
  `leep agent spawn`, in the server's message and the CLI's hint, instead
  of `leep auth login`, which would log in as someone else.
