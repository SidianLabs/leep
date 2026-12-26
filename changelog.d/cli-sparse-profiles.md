### Named sparse profiles
- **Added.** `leep init --profile NAME`, `leep checkout REV --profile NAME`
  and `leep workspace add --profile NAME` hold a named list of paths from
  `.leepprofiles`, a tracked file at the root (`[group]`, `@group`, paths).
  The copy follows the profile: each move that checks out a changeset reads
  the file at the target, writes the paths it adds and removes those it
  drops, and says so in files and bytes, naming the untracked files a drop
  leaves behind. When the file is missing or wrong
  there, the copy keeps its list and warns. `--full` holds the whole
  repository again. A profile is not access control.
- **Added.** Leep's own `.leepprofiles`, with `cli` and `store` profiles
  that build and test with `--locked`, and a test that checks the file
  against the crates' manifests.
