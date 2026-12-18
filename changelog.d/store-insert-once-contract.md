### Every metadata store must prove that it records a changeset's creator
- **Changed.** `check_meta_store_contract` now checks
  `put_changeset_with_derived_if_new`. A `MetaStore` that does not implement it
  refuses the rows it cannot write instead of dropping them without a word. The
  stores that come with Leep already implement it.
