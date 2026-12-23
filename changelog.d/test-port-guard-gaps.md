### Soak retirement judged only where a process lived long enough
- **Tests.** A soak with `--chaos` asked for deleted derived segment rows
  from 240 s of run time, but a row retires only once one server process
  has seen its segment live for 120 s, and each restart starts that clock
  again: a 5-minute chaos soak could never pass. The check now asks for
  them only when one incarnation lived 240 s, and otherwise says
  "retirement NOT JUDGED" with the longest incarnation. With the default
  4 restarts a chaos soak counts from 22 minutes; CI's 30-minute soak
  does at any jitter. Live derived segments come from the newest server
  incarnation that finished a pass, with a note when that is not the
  last one; a last incarnation 90 s old without a finished pass, or
  without an answered scrape, still fails. `scripts/perf-ratio.sh` takes
  a server's start as its own only once ss or lsof shows its pid on both
  ports, and stops where neither can show an owner. The e2e guard against new `free_port`
  users also catches it as a value or under another name, in `common/`
  and `harness.rs` too, and in functions with any prefix.
