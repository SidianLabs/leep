### Copies made while a changeset sweep runs keep their chains
- **Tests.** Two tests show that a copy made while the changeset sweep
  runs keeps its rebase chain once it is put on a ref: a copy made by
  `/v1/rebase` and then moved onto a ref, as `leep restack` does, and a
  git import whose ref move brings a copy into the ref's landed-copy
  window.
- **Docs.** The roadmap's self-hosting item on copies made inside the
  sweep's fence is ticked, and the M5 clock's last result names the
  2026-12-21 soak and the 2026-12-24 fault sweep and fuzz runs.
