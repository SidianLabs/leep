### The nightly lazy-read sweep builds without debug info
- **Tests.** The Lazy-read sweep workflow built with line tables, which
  name functions without their paths, so every site it logged was
  reported as not in `allow.txt`. It now builds without debug info, which
  takes the frames from the symbol table with their paths. The script
  stops with a message naming the debug setting when the frames carry no
  paths, checked on one test before the passes.
