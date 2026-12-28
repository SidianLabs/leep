### Health checks on the metrics port
- **Added.** The `--metrics-listen` port also answers `GET /v1/health` and
  `GET /v1/ready`. A crowd that takes every connection slot of the main port
  does not hold them up there, and `/v1/ready` says 503 from the start of a
  shutdown.
