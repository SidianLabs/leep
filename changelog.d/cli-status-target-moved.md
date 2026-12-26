### Status says when the target moved on
- **Fixed.** `leep status` in a copy whose target ref moved on since its
  checkout said nothing, as if the base were the head, and `--json` had no
  `behind`. It now says ``base is N commits behind main; `leep sync` moves
  it to the head``, and `behind` is N (`on_target` stays `true`: the base is
  in the target's history). The count costs two small requests, sent
  together and given 0.3 s; past that the line has no number. While a
  merge, cherry-pick, revert, restack or bisect is unfinished, the line
  leaves out the advice to sync.
