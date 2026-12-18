### CI tests Windows and macOS, and runs on review refs
- **Added.** `.github/workflows/platforms.yml` runs the unit and integration
  tests on Windows and macOS, and the end-to-end tests except the crash test
  on macOS. It also builds both release archives and installs them with
  `install.ps1` and `install.sh`. It runs nightly, by hand and on
  `review/platforms-*`.
- **Changed.** The Linux workflow's `test` and `crash` jobs also run on
  pushes to `review/**`, and a newer push to a review ref cancels its older
  run. A pull request from a review ref is tested by that push run only.
  A failed test job names the failed tests in an annotation, which needs no
  sign-in to read.
