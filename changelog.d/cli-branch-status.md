### What a target holds of many refs
- **Added.** `POST /v1/ref-status` answers, for up to 256 refs, how a target
  ref holds each one: as an ancestor, a standing squash, a landed copy, up
  to an earlier commit, reverted, or not known, and for a ref nothing holds,
  whether the target has its content at every path it changed. A read
  token may call it; landed copies are looked up only for write access.
  It has its own read class, `ref_status` (ADR 0153).
