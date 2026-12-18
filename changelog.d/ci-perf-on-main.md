### The ratio bench and the docker build run on main too
- **Changed.** The `perf` and `docker` CI jobs run on each push to `main` as
  well as on pull requests. On `main` the ratio bench compares the new head
  with the `main` the push moved from (`HEAD^` when that is unknown), so
  the changes landed without a pull request are still measured, those of
  one push together.
