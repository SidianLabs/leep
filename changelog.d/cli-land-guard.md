### A land no longer goes to the wrong ref after a failed switch
- **Added.** After a `leep switch` that failed, `leep commit` warns that it
  commits on the old target, and a plain `leep land` is refused until a
  switch succeeds or the land names its ref with `--ref`.
- **Added.** `leep config land.require-ref true`, or
  `LEEP_LAND_REQUIRE_REF=1`, refuses every `leep land` without `--ref`. Off
  by default; recommended for agents.
- **Added.** `leep land` says `landing ID on REF` on stderr before it sends
  anything, and `leep --json land` names the ref in `target_ref`.
