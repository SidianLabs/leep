### Version check and fuzz job fail on an empty list
- **Fixed.** `scripts/check-version.sh` reads `cargo metadata | jq` before
  its loop, so a failing manifest read or a missing `jq` fails the check
  instead of printing "ok", and an empty crate list fails too.
- **Fixed.** The fuzz workflow fails when it has no target to run, where
  it passed having fuzzed nothing. A `targets` input of only spaces now
  means every target, as an empty one does.
