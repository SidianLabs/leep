### The ratio bench and the docker build run on main too
- **Changed.** The `perf` and `docker` CI jobs run on each push to `main` as
  well as on pull requests. On `main` the ratio bench compares the new head
  with the `main` it moved from (`HEAD^`), so a change that landed without a
  pull request is still measured.
