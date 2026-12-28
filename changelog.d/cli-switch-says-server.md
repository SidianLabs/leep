### Cut-off restore and resolve tested, conflict report item ticked
- **Tests.** A `leep restore` or `leep resolve --ours|--theirs` that fails
  after its first write is tested to name what it had already thrown away,
  and only that, on stderr and in the `--json` error, as a forced
  checkout was.
- **Docs.** The roadmap item for a bounded conflict report from
  `leep-mcp` is ticked: a report holds at most 128 KiB of file text and
  1,000 named paths.
