### Review a change in a scratch checkout
- **Added.** `leep review show ID --checkout DIR` checks the changeset under
  review out into a new or empty directory outside any working copy, using
  the same checkout code and blob cache as `leep init`, and prints how to run
  its tests there. The reviewer's working copy, its base and every ref are
  left alone.
