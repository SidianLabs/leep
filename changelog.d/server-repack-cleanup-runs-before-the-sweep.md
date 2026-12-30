### The background repack finishes its cleanups before it sweeps
- **Fixed.** In a tick of the background repack, the sweep of retired
  packs ran before the cleanups that were due. When a consolidation had
  merged a delta run's new pack, the sweep could delete that pack first;
  the delta run's cleanup, its pack gone, then kept every loose copy it
  had packed, and the next run packed them again. That repeated the work
  and, when the next run left the consolidated pack alone, kept the same
  objects in two packs. The cleanups that are due now run first (a cleanup
  is due as soon as the sweep would delete what it replaced), the sweep
  waits a tick while a due cleanup is held up by another repack's lock,
  and a cleanup that fails does not hold the sweep up. The cleanup's debug
  line also gives the loose copies and packs it kept.
