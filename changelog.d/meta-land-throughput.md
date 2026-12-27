### Steadier, faster lands on Postgres
- **Fixed.** Every Postgres connection now sets `plan_cache_mode` to
  `force_custom_plan`, unless the `--meta` URL's `options` set it. Under a
  cached generic plan some statements read whole tables, and lands slowed
  down as a repository's history grew.
- **Fixed.** The ref log is read with one statement per filter instead of
  `$1 IS NULL OR name = $1`, so reading one ref's log uses its index under
  a generic plan too.
