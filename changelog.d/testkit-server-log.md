### A failing e2e test prints its server's log
- **Tests.** When an e2e test fails, the server helper printed the log
  only if the test's folder still existed, and a test that holds its
  folder in a struct field before the server lost it ("cannot read it:
  No such file or directory"). The helper now keeps the log open and
  reads it from there, and says whether the server was still running
  or had exited, with its exit status or signal.
- **Tests.** The e2e helper picked a free port, closed it and told the
  server to listen there; another test's server could take the port
  first, and the helper then took that server's `/v1/health` answer for
  its own. Servers now listen on port 0 (`--metrics-listen` too) and the
  helper reads the address from its own child's log before asking
  `/v1/health`. A restart binds the same address again and fails with the
  bind error if it is taken. `leep-soak` does the same.
  `scripts/perf-ratio.sh`, which also runs an older base server, keeps
  picking its ports, but takes a start as its own only once its server's
  pid owns both sockets, and tries the next ports if one was taken.
- **Server.** The two "listening" log lines have the target
  `leep_server::listening`, so `RUST_LOG=warn,leep_server::listening=info`
  shows just them. A `leep_server=info` filter still shows them.
