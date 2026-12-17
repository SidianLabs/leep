### CI tests Windows and macOS
- **Added.** `.github/workflows/platforms.yml` runs the unit and integration
  tests on Windows and macOS, and the end-to-end tests except the crash test
  on macOS. It also builds both release archives and installs them with
  `install.ps1` and `install.sh`. It runs nightly, by hand and on
  `review/platforms-*`.
