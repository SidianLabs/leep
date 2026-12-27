### A tool that panics in leep-mcp answers an error
- **MCP.** A bug that panics inside one call is now answered with a
  JSON-RPC internal error (-32603) naming the tool, instead of ending
  `leep-mcp` and every call after it. The panic's message goes to
  `leep-mcp`'s stderr. The answer says that what the call did before it
  failed is not known: a call with a `request_id` or `conflict_id` is
  called again with the same one, which lands at most once, and after
  any other the agent reads the ref first. Locks the panic held are
  released for the calls after it.
