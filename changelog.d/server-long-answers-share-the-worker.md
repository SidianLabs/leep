### Long answers share the server's workers
- **Changed.** Listings and diffs give their worker back every 98,304
  steps as they walk, so a page never does and a listing or diff without a
  limit over a large tree does, and a merge or land of many small files
  every 256 KiB of merged text. Answers of 4,096 entries or more (files,
  diff, tree, a changeset) are encoded, `PUT /v1/blobs/{hash}` bodies of 1
  MiB or more hashed, changeset bodies of 1 MiB or more parsed, large
  changesets hashed and compressed, and changeset rows that decode to 1
  MiB or more decoded (in parts of about 4 MiB) on blocking threads, so
  other requests on the same worker keep being answered meanwhile. These
  steps share one set of permits, half the cores; small requests run where
  they are and never wait for one, and the steps a land waits on wait at
  most 50 ms for a permit before they run without one. Three-way merges
  keep a set of their own. `POST /v1/blobs/upload` hashes on a blocking
  thread without a permit, as before. Answers are unchanged.
