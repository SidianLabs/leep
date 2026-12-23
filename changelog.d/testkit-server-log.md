### A failing e2e test prints its server's log
- **Tests.** When an e2e test fails, the server helper printed the log
  only if the test's folder still existed, and a test that holds its
  folder in a struct field before the server lost it ("cannot read it:
  No such file or directory"). The helper now keeps the log open and
  reads it from there, and says whether the server was still running
  or had exited, with its exit status or signal.
