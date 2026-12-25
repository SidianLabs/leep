### Merges and squashes name what landed elsewhere
- **Added.** `leep merge` says when it counted a squash (ADR 0129) that
  the other side has since reverted. The note names the squash and the
  revert, says the merged files lack the squash's changes, and gives
  `leep revert ID` to bring them back. `--json` adds
  `reverted_squash`. A conflicted merge on a server whose merges do not
  count squashes yet says so in one line (`squashes_counted: false`).
  `leep land --squash` names the changesets it lands that belong to
  another review ref and are not on the target (`other_refs`). It finds
  only refs whose head is among them. None of these notes stops anything, and their lookups share a 5 s limit.
