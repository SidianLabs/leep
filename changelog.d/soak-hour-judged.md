### Soak: a run of one hour is judged on memory growth per hour
- **Fixed.** `leep-soak --duration 1h` never judged `--max-held-mib-h`: the
  limit needs half an hour of samples, and those of such a run's second half
  span some seconds less. Up to a sample interval at each end no longer
  counts as missing.
