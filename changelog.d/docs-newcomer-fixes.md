### Setup and first-branch docs say what a newcomer needs
- **Docs.** A new server's setup steps (DEPLOY.md, with and without Docker,
  QUICKSTART.md's local server and the `run-leep-locally` skill) run
  `leep-server index-squash-holds` beside `index-reviews`, so merges count
  what a squash holds from the first day. DEPLOY.md's tokens add a second
  person and mark people's tokens `--kind human`, and say why review needs
  two people. QUICKSTART.md shows how to work on a branch and land it with
  `leep land --squash`. MCP.md now says what `leep_session_start` really
  does after a land: a field it is not given keeps its value.
