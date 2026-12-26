### Conflicts name where a deleted file went
- **Added.** When one side moved or deleted a file and the other changed
  it, the conflict from a merge, rebase or land names where the deleting
  side moved it (`renamed`: `to`, `similarity`, `exact`, `also`), as
  `leep diff --renames` pairs it, or says the search did not finish
  (`rename_unsearched`); `/v1/ready` lists `conflict-renames`
  (ADR 0147). The conflict line says it ("renamed to b.txt on your side;
  main (landed) changed it, and that change is not in b.txt") for merge,
  land, sync, restack, cherry-pick and stash, and the MCP conflict report
  carries the field with guidance to put the change into `renamed.to`.
- **Changed.** `leep resolve PATH` without `--ours` or `--theirs` refuses
  such a conflict (exit 5) while the path still holds what the operation
  left there, since that drops one side's change; anything written,
  deleted or brought back there since goes through as before. A refusal
  marks none of the paths named.
- **Fixed.** `leep_resolve_and_land` takes `delete: true` for a
  conflicting path the ref has already deleted or moved, instead of
  failing with "delete of absent path"; a delete of any other path `onto`
  lacks is refused by name. When only such deletes were left and no
  clean change remains, nothing lands and the answer is
  `status: "unchanged"`.
