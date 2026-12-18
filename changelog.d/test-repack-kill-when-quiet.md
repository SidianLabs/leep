### The repack restart e2e test no longer fails at random
- **Tests.** `background_merges_killed_inside_the_fence_do_not_grow_the_pack_dir`
  killed the server as soon as one background merge had retired packs, and
  could hit another merge between publishing its pack and retiring the ones
  it replaced, a window ADR 0080 accepts. It then found the same objects in
  two searched packs. It now waits until the packs directory is unchanged
  for three merge intervals before each kill. Under load it failed 5 of 30
  runs before and passed 30 of 30 after. The store test
  `a_merge_stopped_anywhere_after_publishing_leaves_one_copy_after_a_restart`
  still kills a merge in that window and checks that later merges fold the
  copies in.
